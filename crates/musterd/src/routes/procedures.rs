//! Procedures and decisions (docs/procedures.md): a project's definitions, a task's run and the
//! reports that move it, the board of live runs, and the questions raised on a task.
//!
//! The claim token comes in the request's body, as for a close, and is never logged. Who a
//! `person` is depends on the launcher the caller names (`Muster-Agent-Launcher`), so the
//! reports, the gate and the answers pass it on.

use core::num::NonZeroU32;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{
    AnswerDecisionBody, DecisionView, DefinitionView, DetachProcedureBody, GateView, ProcedureBody,
    ProcedureList, ProcedureParams, ProcedureView, RaiseDecisionBody, ReportOutcome,
    ReportStepBody, RunList, RunSummary, RunsParams, StartProcedureBody,
};
use muster_core::{Decision, Task};
use muster_store::{
    DecisionAnswer, DecisionQuestion, ProcedureStart, ProcedureVersion, RunFilter, StepOutcome,
    StepRequest, Store, Written,
};

use super::claims::lease_of;
use super::support::{
    DecisionPath, Launcher, ProcedurePath, ProjectPath, Query, Seen, StepPath, TaskPath, Write,
    bad_input, json, reply, stored, task_view,
};
use crate::AppState;
use crate::error::ApiResult;

pub(super) fn view(p: &ProcedureVersion) -> ProcedureView {
    ProcedureView {
        project: p.project.clone(),
        name: p.definition.name.clone(),
        version: p.version,
        definition: DefinitionView::from(&p.definition),
        defined_by: p.defined_by.clone(),
        defined_at: p.defined_at,
    }
}

/// `POST /v1/projects/{key}/procedures`: the name's next version.
pub(super) async fn define<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    ProjectPath(project): ProjectPath,
    Write { ctx, body }: Write<ProcedureBody>,
) -> ApiResult<Response> {
    let definition = body.into();
    let respond = stored(StatusCode::OK, view);
    let written = state
        .store()
        .define_procedure(&ctx, &project, &definition, &respond)
        .await?;
    Ok(reply(written, &respond))
}

/// `GET /v1/projects/{key}/procedures`: the latest version of each.
pub(super) async fn list<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    ProjectPath(project): ProjectPath,
) -> ApiResult<Response> {
    let procedures = state.store().list_procedures(&project).await?;
    let procedures = procedures.iter().map(view).collect();
    json(&ProcedureList { procedures })
}

/// `GET /v1/projects/{key}/procedures/{name}`: a version, or the latest.
pub(super) async fn show<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    ProcedurePath(project, name): ProcedurePath,
    mut query: Query,
) -> ApiResult<Response> {
    let params = ProcedureParams {
        version: query.count("version")?,
    };
    query.finish()?;
    let found = state
        .store()
        .get_procedure(&project, &name, params.version)
        .await?;
    json(&view(&found))
}

/// Hands the search index what a change of a run wrote: the task, whose close or note may
/// carry the run's report, and the task its step spawned.
fn indexed<S: Store + 'static>(state: &AppState<S>, written: &Written<Task>) {
    if let Written::Fresh(task) = written {
        state.search().changed(&task.id);
        if let Some(spawned) = task.procedure.as_deref().and_then(|r| r.awaits.as_ref()) {
            state.search().changed(spawned);
        }
    }
}

/// `POST /v1/tasks/{id}/procedure`.
pub(super) async fn start<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<StartProcedureBody>,
) -> ApiResult<Response> {
    let start = ProcedureStart {
        name: body.name,
        evidence: body.evidence,
    };
    let respond = stored(StatusCode::OK, task_view);
    let written = state
        .store()
        .start_procedure(&ctx, &id, &start, &respond)
        .await?;
    indexed(&state, &written);
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/procedure/detach`.
pub(super) async fn detach<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<DetachProcedureBody>,
) -> ApiResult<Response> {
    let respond = stored(StatusCode::OK, task_view);
    let written = state
        .store()
        .detach_procedure(&ctx, &id, &body.reason, &respond)
        .await?;
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/procedure/steps/{step}`: a pass, a failure, a retry, or a new head,
/// which isn't about a step, so its step isn't read.
pub(super) async fn report<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    StepPath(task, step): StepPath,
    Launcher(launcher): Launcher,
    Write { ctx, body }: Write<ReportStepBody>,
) -> ApiResult<Response> {
    let credential = body.credential().map_err(|e| bad_input(e.to_string()))?;
    let request = StepRequest {
        task,
        step,
        outcome: match body.outcome {
            ReportOutcome::Pass => StepOutcome::Pass,
            ReportOutcome::Fail => StepOutcome::Fail,
            ReportOutcome::Head => StepOutcome::Head,
            ReportOutcome::Retry => StepOutcome::Retry,
        },
        evidence: body.evidence,
        report: body.report,
        reason: body.reason,
        credential,
        launcher,
        lease: lease_of(&state, None)?,
    };
    let respond = stored(StatusCode::OK, task_view);
    let written = state.store().report_step(&ctx, request, &respond).await?;
    indexed(&state, &written);
    Ok(reply(written, &respond))
}

/// `GET /v1/tasks/{id}/procedure/gate/{step}`: whether the caller could pass it now, and why not.
pub(super) async fn gate<S: Store + 'static>(
    State(state): State<AppState<S>>,
    Seen(agent): Seen,
    Launcher(launcher): Launcher,
    StepPath(task, step): StepPath,
) -> ApiResult<Response> {
    let refused = state
        .store()
        .check_gate(&agent, launcher.as_deref(), &task, &step)
        .await?
        .err();
    json(&GateView {
        allowed: refused.is_none(),
        reason: refused.map(|why| why.to_string()),
    })
}

/// `GET /v1/runs`: the live runs, for the board.
pub(super) async fn runs<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    mut query: Query,
) -> ApiResult<Response> {
    let params = RunsParams {
        project: query.one("project")?,
        procedure: query.one("procedure")?,
        step: query.one("step")?,
    };
    query.finish()?;
    let filter = RunFilter {
        project: params.project,
        procedure: params.procedure,
        step: params.step,
    };
    let runs = state.store().list_runs(&filter).await?;
    let runs = runs
        .into_iter()
        .map(|run| RunSummary {
            task: run.task,
            name: run.name,
            step: run.step,
            round: run.round,
            since: run.since,
        })
        .collect();
    json(&RunList { runs })
}

/// `POST /v1/tasks/{id}/decisions`.
pub(super) async fn raise<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<RaiseDecisionBody>,
) -> ApiResult<Response> {
    let question = DecisionQuestion {
        question: body.question,
        options: body.options,
        to: body.to,
    };
    let respond = stored(StatusCode::OK, |d: &Decision| DecisionView::from(d));
    let written = state
        .store()
        .raise_decision(&ctx, &id, &question, &respond)
        .await?;
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/decisions/{n}`.
pub(super) async fn answer<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    DecisionPath(id, number): DecisionPath,
    Launcher(launcher): Launcher,
    Write { ctx, body }: Write<AnswerDecisionBody>,
) -> ApiResult<Response> {
    let answer = DecisionAnswer {
        number: NonZeroU32::get(number),
        answer: body.answer,
        send_back: body.send_back,
        launcher,
    };
    let respond = stored(StatusCode::OK, |d: &Decision| DecisionView::from(d));
    let written = state
        .store()
        .answer_decision(&ctx, &id, &answer, &respond)
        .await?;
    // The last answer may end the run, which closes the task with the run's report, and may
    // enter a `task` step, whose task is new text to search.
    if let Written::Fresh(_) = &written {
        state.search().changed(&id);
        if let Ok(task) = state.store().task(&id).await
            && let Some(spawned) = task.procedure.as_deref().and_then(|r| r.awaits.as_ref())
        {
            state.search().changed(spawned);
        }
    }
    Ok(reply(written, &respond))
}
