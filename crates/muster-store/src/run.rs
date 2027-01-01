//! The transactions that move a task's procedure run (docs/procedures.md): starting, reporting,
//! detaching, raising and answering decisions, and what a claim, a close or a reopen has to
//! write because of a run.
//!
//! Each reads the task, its run's pinned definition and the spawned task a report is about in
//! its own transaction, asks `muster-core` ([`decide_step`], [`Run::start`],
//! [`muster_core::raise_decision`], [`muster_core::answer_decision`]) and writes what it says:
//! this module holds no rule of its own.
//!
//! - **One writer.** [`apply`] writes a change of a run whole: the spawned task, the run and
//!   the task's state in one statement, the events, the end's close and the void round.
//! - **Events.** Each says what changed of the run in `before` and `after`, and where the run
//!   stands (`step`, `round`, `ended`) in `after`, changed or not, which is what `verify`
//!   compares the run with. The run's report is only in the event of the pass that gave it.
//! - **Conflicts** (docs/procedures.md, "Concurrency"). A run is a field of its task, so two
//!   changes of it conflict on that record. What is about the task a step spawned writes both
//!   records: a claim, a close and a reopen of a task that `serves` a run bump the served
//!   task's `rev` ([`bump_served`]), and whatever voids a round closes the spawned task or
//!   bumps its `rev` ([`void_rounds`]).

use core::num::NonZeroU32;

use jiff::Timestamp;
use muster_core::{
    AgentId, Claim, Closure, Credential, Decision, DecisionError, EventVerb, GateActor, GateError,
    HolderAction, HolderDecision, LastClaim, Lease, LeaseLost, NotReady, NoteKind, Outcome,
    ProcedureDef, ProjectKey, Readiness, Run, RunEnd, SpawnRound, SpawnTask, Status, StepAction,
    StepChange, StepFacts, StepKind, Task, TaskId, TaskKind, TaskState, assess, check_gate,
    decide_holder_action, decide_step,
};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};
use surrealdb::types::RecordId;

use crate::commit::{
    Commit, Loaded, Place, changed, load, same_commit, state_json, task_record, write_task,
};
use crate::procedure::{ProcedureVersion, definition};
use crate::read::{BadRecord, known_project, task_id};
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx};
use crate::{
    DecisionAnswer, DecisionQuestion, LiveRun, Missing, NewTask, ProcedureStart, Respond,
    RunFilter, RunStanding, StepRequest, StoreError, StoreResult, WriteContext, Written,
};

const TASK: Param = Param::new("task");
const CLAIM_TOKEN: Param = Param::new("claim_token");
const PROJECT: Param = Param::new("project");
const NAME: Param = Param::new("name");
const STEP: Param = Param::new("step");

/// Only the task's `rev`.
const BUMP: &str = "UPDATE ONLY $task SET rev += 1 RETURN NONE";

/// The task spawned for a run of `$task`, in any round, whose claim has this token, or whose
/// last claim had it. `task_serves` finds the tasks: once a round is void, no run names its.
pub(super) const SPAWNED_BY_TOKEN: &str = "SELECT VALUE record::id(id) FROM task \
    WHERE serves.task = $task \
    AND (claim.token = $claim_token OR last_claim.token = $claim_token) LIMIT 1";

/// What the board shows of a live run.
macro_rules! live_run {
    () => {
        "SELECT record::id(id) AS key, procedure.name AS name, procedure.version AS version, \
         procedure.step AS step, procedure.round AS round, procedure.since AS since FROM task WHERE "
    };
}
macro_rules! live_run_filter {
    () => {
        " AND procedure != NONE AND procedure.ended = NONE \
         AND ($name = NONE OR procedure.name = $name) AND ($step = NONE OR procedure.step = $step)"
    };
}
/// The live runs of every project, and of one. A closed task's run has always ended, so the
/// status indexes bound these by the tasks that aren't closed. `task_run` would bound them by
/// every run there ever was.
pub(super) const RUNS_EVERYWHERE: &str = concat!(
    live_run!(),
    "(status = 'open' OR status = 'in_progress' OR status = 'blocked')",
    live_run_filter!()
);
pub(super) const RUNS_IN_PROJECT: &str = concat!(
    live_run!(),
    "((project = $project AND status = 'open') OR (project = $project AND status = 'in_progress') \
     OR (project = $project AND status = 'blocked'))",
    live_run_filter!()
);

// ---------------------------------------------------------------------------------------------
// The operations
// ---------------------------------------------------------------------------------------------

/// [`crate::Store::create_task_with_run`].
pub(crate) async fn create_task_with_run(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: NewTask,
    start: &ProcedureStart,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    let task = &task;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let (id, commit) = crate::write::create_with_links(&tx, ctx, task).await?;
                let loaded = load(&tx, &id).await?;
                start_run(&tx, ctx, &loaded, start, commit.place(&id)).await?;
                Ok(load(&tx, &id).await?.task)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::start_procedure`].
pub(crate) async fn start_procedure(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    start: &ProcedureStart,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let loaded = load(&tx, task).await?;
                start_run(&tx, ctx, &loaded, start, None).await?;
                Ok(load(&tx, task).await?.task)
            }
            .await;
            (tx, result)
        })
        .await
}

/// Starts a run on `loaded`. `place` is where the commit's next event about the task goes, if
/// the commit has written it already.
async fn start_run(
    tx: &Tx,
    ctx: &WriteContext,
    loaded: &Loaded,
    start: &ProcedureStart,
    place: Option<Place>,
) -> Result<(), Fail> {
    let old = &loaded.task;
    let latest = definition(tx, &old.id.project, &start.name, None).await?;
    let change = Run::start(
        old,
        &latest.definition,
        latest.version,
        start.evidence.clone(),
        &old.decisions,
        &ctx.agent,
        ctx.now,
    )
    .map_err(StoreError::from)?;
    let turn = Turn {
        // A run that had ended is replaced, not changed: the new one's first event has all of
        // it, and the old one is in the events before.
        before: None,
        change: Some(change),
        ..Turn::default()
    };
    apply(tx, &Commit::agent(ctx)?, old, turn, place).await
}

/// [`crate::Store::detach_procedure`].
pub(crate) async fn detach_procedure(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    reason: &str,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let loaded = load(&tx, task).await?;
                let pinned = pinned(&tx, &loaded.task).await?;
                let facts = facts(&loaded, &pinned, &loaded.task.decisions, None, ctx.now)?;
                let change = decide_step(&facts, bare(ctx), StepAction::Detach(reason))
                    .map_err(StoreError::from)?;
                let turn = Turn::of(&loaded.task, &pinned.definition, change);
                apply(&tx, &Commit::agent(ctx)?, &loaded.task, turn, None).await?;
                Ok(load(&tx, task).await?.task)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::report_step`].
pub(crate) async fn report_step(
    store: &SurrealStore,
    ctx: &WriteContext,
    request: StepRequest,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    let request = &request;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let loaded = load(&tx, &request.task).await?;
                let old = &loaded.task;
                let pinned = pinned(&tx, old).await?;
                let action = request
                    .action(&pinned.definition)
                    .map_err(StoreError::from)?;
                let spawned = spawned(&tx, old, &request.credential).await?;
                let facts = facts(&loaded, &pinned, &old.decisions, spawned.as_ref(), ctx.now)?;
                let actor = GateActor {
                    agent: &ctx.agent,
                    launcher: request.launcher.as_deref(),
                    credential: &request.credential,
                };
                let change = decide_step(&facts, actor, action).map_err(StoreError::from)?;
                let turn = Turn {
                    lease: Some(request.lease),
                    ..Turn::of(old, &pinned.definition, change)
                };
                apply(&tx, &Commit::agent(ctx)?, old, turn, None).await?;
                Ok(load(&tx, &request.task).await?.task)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::check_gate`].
pub(crate) async fn check_step_gate(
    store: &SurrealStore,
    agent: &AgentId,
    launcher: Option<&str>,
    task: &TaskId,
    step: &str,
) -> StoreResult<Result<(), GateError>> {
    store
        .read(|tx| async move {
            let result = async {
                let loaded = load(&tx, task).await?;
                if loaded.task.procedure.is_none() {
                    return Ok(Err(GateError::NoRun));
                }
                let pinned = pinned(&tx, &loaded.task).await?;
                // The gate is about the run alone, so the instant doesn't matter.
                let now = loaded.task.updated_at;
                let facts = facts(&loaded, &pinned, &loaded.task.decisions, None, now)?;
                Ok(check_gate(&facts, agent, launcher, step))
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::run_standing`].
pub(crate) async fn run_standing(store: &SurrealStore, task: &TaskId) -> StoreResult<RunStanding> {
    store
        .read(|tx| async move {
            let result = async {
                let loaded = load(&tx, task).await?;
                let facts = loaded.facts(loaded.task.updated_at);
                Ok(RunStanding {
                    step: facts.run_step,
                    void: matches!(facts.spawn_round, SpawnRound::Void),
                })
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::raise_decision`].
pub(crate) async fn raise_decision(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    question: &DecisionQuestion,
    respond: Respond<'_, Decision>,
) -> StoreResult<Written<Decision>> {
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let loaded = load(&tx, task).await?;
                let old = &loaded.task;
                let pinned = match live_run(old) {
                    Some(run) => Some((run, pinned(&tx, old).await?)),
                    None => None,
                };
                let decisions = muster_core::raise_decision(
                    &old.decisions,
                    pinned.as_ref().map(|(run, p)| (*run, &p.definition)),
                    &question.question,
                    &question.options,
                    &question.to,
                    &ctx.agent,
                    ctx.now,
                )
                .map_err(StoreError::Decision)?;
                // The new one is last.
                let raised = decisions
                    .last()
                    .cloned()
                    .ok_or(StoreError::Decision(DecisionError::TooMany))?;
                let turn = Turn {
                    decided: Some(Decided {
                        verb: EventVerb::DecisionRaised,
                        decision: raised.clone(),
                        decisions,
                        send_back: false,
                    }),
                    ..Turn::default()
                };
                apply(&tx, &Commit::agent(ctx)?, old, turn, None).await?;
                Ok(raised)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::answer_decision`].
pub(crate) async fn answer_decision(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    answer: &DecisionAnswer,
    respond: Respond<'_, Decision>,
) -> StoreResult<Written<Decision>> {
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let loaded = load(&tx, task).await?;
                let old = &loaded.task;
                let n = answer.number;
                let unknown = || {
                    StoreError::NotFound(Missing::Decision {
                        task: task.clone(),
                        n,
                    })
                };
                let decisions = muster_core::answer_decision(
                    &old.decisions,
                    n,
                    &answer.answer,
                    &ctx.agent,
                    answer.launcher.as_deref(),
                    ctx.now,
                )
                .map_err(|e| match e {
                    DecisionError::Unknown(_) => unknown(),
                    e => StoreError::Decision(e),
                })?;
                let answered = decisions
                    .iter()
                    .find(|d| d.n == n)
                    .cloned()
                    .ok_or_else(unknown)?;
                // What it does to the run: one that sends it back fails its `decision` step,
                // and is refused anywhere else; the last open one's answer passes it.
                let waiting = loaded.facts(ctx.now).run_step == Some(StepKind::Decision);
                let action = if answer.send_back {
                    Some(StepAction::SendBack(&answer.answer))
                } else if waiting && decisions.iter().all(|d| d.answer.is_some()) {
                    Some(StepAction::DecisionsAnswered)
                } else {
                    None
                };
                let mut turn = Turn::default();
                if let Some(action) = action {
                    let pinned = pinned(&tx, old).await?;
                    let facts = facts(&loaded, &pinned, &decisions, None, ctx.now)?;
                    let change =
                        decide_step(&facts, bare(ctx), action).map_err(StoreError::from)?;
                    turn = Turn::of(old, &pinned.definition, change);
                }
                turn.decided = Some(Decided {
                    verb: EventVerb::DecisionAnswered,
                    decision: answered.clone(),
                    decisions,
                    send_back: answer.send_back,
                });
                apply(&tx, &Commit::agent(ctx)?, old, turn, None).await?;
                Ok(answered)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::list_runs`]. A run that doesn't decode is logged and left out, as `ready`
/// leaves out its task.
pub(crate) async fn list_runs(
    store: &SurrealStore,
    filter: &RunFilter,
) -> StoreResult<Vec<LiveRun>> {
    #[derive(Deserialize)]
    struct Row {
        key: (String, u32),
        name: String,
        version: NonZeroU32,
        step: String,
        round: u32,
        since: Timestamp,
    }
    let rows: Vec<Json> = store
        .read(|tx| async move {
            let result = async {
                let stmt = match &filter.project {
                    Some(project) => {
                        known_project(&tx, project).await?;
                        Stmt::new(RUNS_IN_PROJECT).bind(PROJECT, project_record(project))
                    }
                    None => Stmt::new(RUNS_EVERYWHERE),
                };
                let stmt = stmt
                    .bind(NAME, filter.procedure.clone())
                    .bind(STEP, filter.step.clone());
                Ok(tx.run(stmt).await?.take(0)?)
            }
            .await;
            (tx, result)
        })
        .await?;
    let mut runs = Vec::with_capacity(rows.len());
    for row in rows {
        let key = row["key"].to_string();
        let read = serde_json::from_value::<Row>(row)
            .map_err(BadRecord::Fields)
            .and_then(|row| {
                Ok(LiveRun {
                    task: task_id(row.key)?,
                    name: row.name,
                    version: row.version,
                    step: row.step,
                    round: row.round,
                    since: row.since,
                })
            });
        match read {
            Ok(run) => runs.push(run),
            Err(bad) => {
                let error: &dyn core::error::Error = &bad;
                tracing::error!(%key, error, "a task's run doesn't decode; left off the board");
            }
        }
    }
    runs.sort_by(|a, b| (a.since, &a.task).cmp(&(b.since, &b.task)));
    Ok(runs)
}

fn project_record(key: &ProjectKey) -> RecordId {
    RecordId::new("project", key.as_str())
}

// ---------------------------------------------------------------------------------------------
// The facts
// ---------------------------------------------------------------------------------------------

/// The task's run, if it is live.
fn live_run(task: &Task) -> Option<&Run> {
    task.procedure.as_deref().filter(|run| run.ended.is_none())
}

/// The definition the task's run follows, at the version it pinned.
async fn pinned(tx: &Tx, task: &Task) -> Result<ProcedureVersion, Fail> {
    let run = task
        .procedure
        .as_deref()
        .ok_or(StoreError::Gate(GateError::NoRun))?;
    let version = NonZeroU32::new(run.version).ok_or(BadRecord::Key("procedure"))?;
    definition(tx, &task.id.project, &run.name, Some(version)).await
}

/// The spawned task a report with `credential` is about: the one with that claim token, in
/// whatever round, or else the one the run awaits.
async fn spawned(tx: &Tx, task: &Task, credential: &Credential) -> Result<Option<Loaded>, Fail> {
    let mut found = None;
    if let Credential::Token(token) = credential {
        let mut res = tx
            .run(
                Stmt::new(SPAWNED_BY_TOKEN)
                    .bind(TASK, task_record(&task.id))
                    .bind(CLAIM_TOKEN, token.expose().to_owned()),
            )
            .await?;
        let keys: Vec<Json> = res.take(0)?;
        if let Some(key) = keys.into_iter().next() {
            let key = serde_json::from_value(key).map_err(BadRecord::Fields)?;
            found = Some(task_id(key)?);
        }
    }
    let awaited = || task.procedure.as_deref().and_then(|run| run.awaits.clone());
    match found.or_else(awaited) {
        Some(id) => Ok(Some(load(tx, &id).await?)),
        None => Ok(None),
    }
}

fn facts<'a>(
    loaded: &'a Loaded,
    pinned: &'a ProcedureVersion,
    decisions: &'a [Decision],
    spawned: Option<&'a Loaded>,
    now: Timestamp,
) -> Result<StepFacts<'a>, Fail> {
    let definition: &ProcedureDef = &pinned.definition;
    Ok(StepFacts {
        task: &loaded.task,
        definition,
        run: loaded
            .task
            .procedure
            .as_deref()
            .ok_or(StoreError::Gate(GateError::NoRun))?,
        decisions,
        readiness: assess(&loaded.facts(now)),
        spawned: spawned.and_then(|s| {
            let serves = s.task.serves.as_ref()?;
            Some((&s.task, serves, assess(&s.facts(now))))
        }),
        now,
    })
}

/// The caller, presenting nothing.
fn bare(ctx: &WriteContext) -> GateActor<'_> {
    GateActor {
        agent: &ctx.agent,
        launcher: None,
        credential: &Credential::NoToken,
    }
}

// ---------------------------------------------------------------------------------------------
// The one writer
// ---------------------------------------------------------------------------------------------

/// What one commit does to a task's run and its decisions.
#[derive(Default)]
struct Turn<'a> {
    /// The run the change is of, or none for a run that starts.
    before: Option<&'a Run>,
    change: Option<StepChange>,
    decided: Option<Decided>,
    /// The lease of a claim the change revives.
    lease: Option<Lease>,
    /// Who gave the report the run ends with, if it ends.
    reporter: Option<AgentId>,
}

/// A decision raised or answered, and all the task holds with it.
struct Decided {
    verb: EventVerb,
    decision: Decision,
    decisions: Vec<Decision>,
    send_back: bool,
}

impl<'a> Turn<'a> {
    /// A change of the run `old` follows, by `definition`.
    fn of(old: &'a Task, definition: &ProcedureDef, change: StepChange) -> Self {
        let work = definition
            .step
            .iter()
            .filter(|step| step.kind == StepKind::Work);
        let reporter = work
            .filter_map(|step| change.run.evidence.get(&step.name))
            .max_by_key(|given| given.at)
            .map(|given| given.by.clone());
        Self {
            before: old.procedure.as_deref(),
            change: Some(change),
            decided: None,
            lease: None,
            reporter,
        }
    }
}

/// Writes `turn` over `old`, with every record it touches (this module's docs). A change with
/// no events is a repeat and writes nothing. `place` is where the commit's next event about the
/// task goes, if the commit has written the task already.
async fn apply(
    tx: &Tx,
    by: &Commit,
    old: &Task,
    turn: Turn<'_>,
    place: Option<Place>,
) -> Result<(), Fail> {
    let Turn {
        before,
        change,
        decided,
        lease,
        reporter,
    } = turn;
    let mut change = change.filter(|change| !change.events.is_empty());
    if change.is_none() && decided.is_none() {
        return Ok(());
    }
    if let Some(change) = &mut change
        && let Some(spawn) = change.spawn.take()
    {
        let id = spawn_task(tx, by, old, spawn).await?;
        change.spawned(&id);
    }
    let revive = change.as_mut().and_then(|change| change.revive.take());
    let revived = match (&revive, lease) {
        (Some(id), Some(lease)) if *id == old.id => Some(revived_claim(old, by.now, lease)?),
        _ => None,
    };
    let edit = |parts: &mut muster_core::TaskParts| {
        if let Some(change) = &change {
            parts.procedure = Some(Box::new(change.run.clone()));
        }
        if let Some(decided) = &decided {
            parts.decisions.clone_from(&decided.decisions);
        }
        if let Some(claim) = &revived {
            parts.state = TaskState::InProgress(claim.clone());
            parts.last_claim = None;
        }
    };
    let moved = if place.is_some() {
        same_commit(old, edit)?
    } else {
        changed(old, edit)?
    };
    let done = change
        .as_ref()
        .is_some_and(|change| change.run.ended == Some(RunEnd::Done));
    let closed = if done {
        Some(finished(&moved, by.now)?)
    } else {
        None
    };
    write_task(tx, closed.as_ref().unwrap_or(&moved)).await?;

    let mut place = place.unwrap_or_else(|| Place::of(&moved));
    if revived.is_some() {
        let (was, is) = (state_json(old), state_json(&moved));
        by.event(tx, &mut place, EventVerb::Revived, Some(was), Some(is))
            .await?;
    }
    if let Some(decided) = &decided {
        by.event(tx, &mut place, decided.verb, None, Some(decided.json()))
            .await?;
    }
    if let Some(change) = &change {
        run_events(tx, by, &mut place, before, change).await?;
    }
    if let (Some(closed), Some(change)) = (&closed, &change) {
        let (was, is) = (state_json(&moved), state_json(closed));
        by.event(tx, &mut place, EventVerb::Closed, Some(was), Some(is))
            .await?;
        // As any close's report, so it outlives a reopen. Its author is whoever gave it.
        if let Some(report) = &change.run.report
            && let Some(author) = &reporter
        {
            by.note(tx, &mut place, author, NoteKind::Report, report, None)
                .await?;
        }
        crate::lifecycle::bump_dependants(tx, &old.id).await?;
        bump_served(tx, old).await?;
    }
    if let Some(change) = change {
        let revive = revive.filter(|id| *id != old.id).and(lease);
        void_rounds(tx, by, change.void, revive).await?;
    }
    Ok(())
}

/// The task closed as `done` by its run's end, with the run's report. Whoever holds it loses
/// its claim, as when another agent closes it with `--force`.
fn finished(task: &Task, now: Timestamp) -> Result<Task, Fail> {
    let last_claim = taken_back(task, Outcome::Done, now)?;
    let report = task.procedure.as_deref().and_then(|run| run.report.clone());
    same_commit(task, |parts| {
        parts.state = TaskState::Closed(Closure {
            outcome: Outcome::Done,
            report,
        });
        parts.last_claim = last_claim;
    })
}

/// The task's `last_claim` once Muster closes it itself, whoever holds it.
fn taken_back(task: &Task, outcome: Outcome, now: Timestamp) -> Result<Option<LastClaim>, Fail> {
    let decision = decide_holder_action(
        HolderAction::Close(outcome),
        &Credential::Force,
        task,
        Readiness::NotReady(NotReady::ProcedureWaiting),
        now,
    )
    .map_err(StoreError::from)?;
    match decision {
        HolderDecision::Apply { last_claim, .. } => Ok(last_claim),
        HolderDecision::Force { last_claim, .. } => Ok(Some(last_claim)),
        _ => Err(StoreError::Unavailable(Box::new(RunFailure::Decision)).into()),
    }
}

/// The task's expired last claim, live again: the same token and epoch, as a renewal revives it.
fn revived_claim(task: &Task, now: Timestamp, lease: Lease) -> Result<Claim, Fail> {
    let last = task
        .last_claim()
        .ok_or(StoreError::LeaseLost(LeaseLost::UnknownToken))?;
    Ok(Claim {
        agent: last.agent.clone(),
        token: last.token.clone(),
        epoch: last.epoch,
        claimed_at: now,
        lease_until: now
            .checked_add(lease.get())
            .map_err(|_| StoreError::Unavailable(Box::new(RunFailure::Time)))?,
        lease: Some(lease),
    })
}

/// Creates the task a `task` step spawns, in the run's project and with the priority of the
/// task it serves, which waits for it. Its creator is the agent whose report made it.
async fn spawn_task(tx: &Tx, by: &Commit, of: &Task, spawn: SpawnTask) -> Result<TaskId, Fail> {
    let new = NewTask {
        project: of.id.project.clone(),
        title: spawn.title,
        body: spawn.body,
        kind: TaskKind::Task,
        priority: of.priority,
        labels: spawn.labels,
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    };
    let id = crate::write::insert(tx, &new, Some(&spawn.serves), by.agent.as_ref()).await?;
    let mut created = crate::write::created_json(&new);
    created["serves"] = json!(spawn.serves);
    let mut place = Place::created(&id);
    by.event(tx, &mut place, EventVerb::Created, None, Some(created))
        .await?;
    Ok(id)
}

// ---------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------

/// Every decision a task holds, as an event records them: its number, and whether it is
/// answered.
pub(crate) fn held(decisions: &[Decision]) -> Json {
    decisions
        .iter()
        .map(|d| json!({"n": d.n, "answered": d.answer.is_some()}))
        .collect()
}

impl Decided {
    /// The event's `after`: the decision, and the number of every one the task holds and
    /// whether it is answered.
    fn json(&self) -> Json {
        let mut after = json!({"decision": self.decision, "decisions": held(&self.decisions)});
        if self.send_back {
            after["send_back"] = json!(true);
        }
        after
    }
}

/// Writes an event for each change of the run, `before` being the run they start from.
pub(crate) async fn run_events(
    tx: &Tx,
    by: &Commit,
    place: &mut Place,
    before: Option<&Run>,
    change: &StepChange,
) -> Result<(), Fail> {
    let old_report = before.and_then(|run| run.report.as_ref());
    let mut report = change
        .run
        .report
        .as_ref()
        .filter(|report| Some(*report) != old_report);
    let mut was = before.map(without_report).transpose()?;
    for event in &change.events {
        let is = without_report(&event.after)?;
        let (mut from, mut to) = differences(was.as_ref(), &is);
        for stands in ["step", "round", "ended"] {
            let value = is.get(stands).cloned().unwrap_or_default();
            to.insert(stands.to_owned(), value);
        }
        if let Some(reason) = &event.reason {
            to.insert("reason".to_owned(), json!(reason));
        }
        // The pass of the `work` step that gave the report: a new head may have passed a
        // `decision` step before it.
        if event.gave_report
            && let Some(report) = report.take()
        {
            from.insert("report".to_owned(), json!(old_report));
            to.insert("report".to_owned(), json!(report));
        }
        let from = was.is_some().then_some(Json::Object(from));
        by.event(tx, place, event.verb, from, Some(Json::Object(to)))
            .await?;
        was = Some(is);
    }
    Ok(())
}

/// The run's fields as JSON, but for its report, which can be as large as a request.
fn without_report(run: &Run) -> Result<Map<String, Json>, Fail> {
    let mut bare = run.clone();
    bare.report = None;
    match serde_json::to_value(bare) {
        Ok(Json::Object(fields)) => Ok(fields),
        Ok(_) => Err(BadRecord::NotObject.into()),
        Err(e) => Err(BadRecord::Fields(e).into()),
    }
}

/// The fields in which `is` differs from `was`, in each: all of them if there was no run, and a
/// field one of the two lacks as `null` there.
fn differences(
    was: Option<&Map<String, Json>>,
    is: &Map<String, Json>,
) -> (Map<String, Json>, Map<String, Json>) {
    let Some(was) = was else {
        return (Map::new(), is.clone());
    };
    let (mut from, mut to) = (Map::new(), Map::new());
    let gone = was.keys().filter(|key| !is.contains_key(*key));
    for key in is.keys().chain(gone) {
        let (a, b) = (was.get(key), is.get(key));
        if a != b {
            from.insert(key.clone(), a.cloned().unwrap_or_default());
            to.insert(key.clone(), b.cloned().unwrap_or_default());
        }
    }
    (from, to)
}

// ---------------------------------------------------------------------------------------------
// What a run asks of other writes
// ---------------------------------------------------------------------------------------------

/// The task's run with `holder` among its authors, if the task's live run is at a `work` step
/// and doesn't have it: whoever comes to hold the task there is recorded in the commit that
/// gives it the claim ([`Run::add_author`]). A run that already has 64 others refuses it.
pub(crate) fn with_author(
    loaded: &Loaded,
    holder: &AgentId,
    now: Timestamp,
) -> Result<Option<Box<Run>>, GateError> {
    if loaded.facts(now).run_step != Some(StepKind::Work) {
        return Ok(None);
    }
    let Some(run) = &loaded.task.procedure else {
        return Ok(None);
    };
    if run.authors.contains(holder) {
        return Ok(None);
    }
    let mut run = run.clone();
    run.add_author(holder)?;
    Ok(Some(run))
}

/// Bumps the `rev` of the task whose run `task` serves, if it serves one. A claim, a close and
/// a reopen of a spawned task read that run, and this makes them conflict with a change of it.
pub(crate) async fn bump_served(tx: &Tx, task: &Task) -> Result<(), Fail> {
    if let Some(serves) = &task.serves {
        tx.run(Stmt::new(BUMP).bind(TASK, task_record(&serves.task)))
            .await?;
    }
    Ok(())
}

/// Writes the task of a round that is void, `first`, in the transaction that voids it: closed
/// as `superseded` if nobody holds it, and its `rev` bumped if somebody does. So a claim, a
/// release or an expiry of it that read the round as live conflicts, and its retry sees it
/// void. A task closed here may follow a run of its own, whose awaited round is then void too.
///
/// With `revive`, the verdict that voided the round presented an expired claim nobody took
/// over: it is live again, for its holder to close the task.
pub(crate) async fn void_rounds(
    tx: &Tx,
    by: &Commit,
    first: Option<TaskId>,
    mut revive: Option<Lease>,
) -> Result<(), Fail> {
    let mut next = first;
    while let Some(id) = next.take() {
        let loaded = load(tx, &id).await?;
        let old = &loaded.task;
        if let Some(lease) = revive.take() {
            let claim = revived_claim(old, by.now, lease)?;
            // The task may be at a `work` step of its own run.
            let run = with_author(&loaded, &claim.agent, by.now).map_err(StoreError::from)?;
            let new = changed(old, |parts| {
                parts.state = TaskState::InProgress(claim);
                parts.last_claim = None;
                parts.procedure = run.or(parts.procedure.take());
            })?;
            write_task(tx, &new).await?;
            let (was, is) = (state_json(old), state_json(&new));
            by.event(
                tx,
                &mut Place::of(&new),
                EventVerb::Revived,
                Some(was),
                Some(is),
            )
            .await?;
        } else if old.claim().is_some() {
            tx.run(Stmt::new(BUMP).bind(TASK, task_record(&id))).await?;
        } else if old.status() != Status::Closed {
            let last_claim = taken_back(old, Outcome::Superseded, by.now)?;
            next = crate::lifecycle::supersede(tx, by, old, last_claim)
                .await?
                .1;
        }
    }
    Ok(())
}

/// What can't happen unless a decision disagrees with its action, or time ran out: the source
/// of a [`StoreError::Unavailable`], never a refusal of the request.
#[derive(Debug, thiserror::Error)]
enum RunFailure {
    /// Closing a task by force was decided as something else.
    #[error("a close by force that was decided as something else")]
    Decision,
    /// A lease past the last instant there is.
    #[error("time ran out")]
    Time,
}
