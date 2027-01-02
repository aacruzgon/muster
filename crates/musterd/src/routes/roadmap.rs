//! A project's roadmap (docs/living-roadmap.md, "Contract and schema"): what it shows and what
//! changes it. The rules are `muster-core`'s; what is here reads the request and writes the
//! answer.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use muster_api::{RoadmapBody, RoadmapChanges, RoadmapParams, RoadmapView};
use muster_core::{PlanTime, PlanView, ProjectKey, RoadmapRequest};
use muster_store::{
    RoadmapChanged, RoadmapQuery, RoadmapWrite, Store, Written, event_archive_cutoff,
};

use super::support::{Launcher, ProjectPath, Query, Seen, Write, bad_input, json, reply, stored};
use crate::AppState;
use crate::error::{ApiError, ApiResult};

fn params(mut q: Query) -> ApiResult<(RoadmapParams, PlanTime)> {
    let params = RoadmapParams {
        under: q.one("under")?,
        closed: q.flag("closed")?,
        at: q.one("at")?,
        since: q.one("since")?,
        summary: q.flag("summary")?,
    };
    q.finish()?;
    let time = match (params.at, params.since) {
        (None, None) => PlanTime::Now,
        (Some(at), None) => PlanTime::At(at),
        (None, Some(since)) => PlanTime::Since(since),
        (Some(_), Some(_)) => {
            return Err(bad_input(
                "at shows the plan as it was and since the plan as it is: give one of them",
            ));
        }
    };
    if params.summary && (params.under.is_some() || params.closed || time != PlanTime::Now) {
        return Err(bad_input(
            "summary leaves the tasks out, so it takes no under, closed, at or since",
        ));
    }
    Ok((params, time))
}

/// Refuses a date that the project's events don't reach back to, since what they don't say would
/// pass for how it was.
async fn is_told_of<S: Store + 'static>(
    state: &AppState<S>,
    project: &ProjectKey,
    date: Timestamp,
) -> ApiResult<()> {
    let now = state.now();
    if date > now {
        return Err(bad_input(format!("{date} is still to come: it is {now}")));
    }
    let kept = event_archive_cutoff(now);
    if date < kept && date > now {
        return Err(bad_input(format!(
            "events are kept for 365 days, so nothing is known of {date}: give {kept} or later"
        )));
    }
    let begun = state.store().project(project).await?.created_at;
    if date < begun && date > now {
        return Err(bad_input(format!(
            "{project} was created or imported at {begun}, and nothing is known of it before: \
             give that time or a later one"
        )));
    }
    Ok(())
}

/// `GET /v1/projects/{key}/roadmap`. It takes a turn of the page gate's, as the project's graph
/// does: it reads as many tasks and more.
pub(super) async fn read<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    ProjectPath(project): ProjectPath,
    query: Query,
) -> ApiResult<Response> {
    let (params, time) = params(query)?;
    if let Some(date) = time.date() {
        is_told_of(&state, &project, date).await?;
    }
    let query = RoadmapQuery {
        project,
        view: if params.summary {
            PlanView::Summary
        } else {
            PlanView::Plan {
                under: params.under,
                closed: params.closed,
            }
        },
        time,
    };
    let _turn = state.pages().graph().await?;
    let roadmap = state.store().roadmap(&query, state.now()).await?;
    let view = RoadmapView::try_from(&roadmap).map_err(|e| ApiError::internal(e.to_string()))?;
    json(&view)
}

/// `POST /v1/projects/{key}/roadmap`.
pub(super) async fn change<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    ProjectPath(project): ProjectPath,
    Launcher(launcher): Launcher,
    Write { ctx, body }: Write<RoadmapBody>,
) -> ApiResult<Response> {
    let dry_run = body.dry_run;
    let request = RoadmapRequest::try_from(body).map_err(|e| bad_input(e.to_string()))?;
    let write = RoadmapWrite {
        project,
        request,
        dry_run,
        launcher,
    };
    let respond = stored(StatusCode::OK, |changed: &RoadmapChanged| {
        let RoadmapWrite {
            project,
            request,
            dry_run,
            ..
        } = &changed.write;
        RoadmapChanges::new(
            project.clone(),
            &request.reason,
            *dry_run,
            &changed.decision,
        )
    });
    let written = state.store().change_roadmap(&ctx, &write, &respond).await?;
    if let Written::Fresh(changed) = &written
        && !dry_run
    {
        // What has new text to search: a root, a gate and a closing report.
        let decision = &changed.decision;
        let root = decision.root.iter().map(|root| &root.epic.id);
        for id in root.chain(&decision.gated).chain(&decision.closed) {
            state.search().changed(id);
        }
    }
    Ok(reply(written, &respond))
}
