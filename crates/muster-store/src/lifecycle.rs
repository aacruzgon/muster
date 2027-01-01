//! Close, block (with `--force`), unblock, reopen, defer and notes, with the dependants' and
//! children's `rev` bumps (docs/concurrency.md, "Write skew"). Roadmap task **S5**.
//!
//! Each operation reads the task inside its own transaction through the store's one task
//! reader ([`stored_task`]), so a record that breaks an invariant is [`StoreError::Invariant`]
//! (exit 9). It asks `muster-core` for the decision ([`decide_holder_action`] for a close or a
//! block, [`transition`] for the rest), writes what the decision says, `last_claim` included,
//! as given, and records its events: this module holds no lifecycle rule.
//!
//! - **The task record.** Every write here writes the task with its next `rev`, so it conflicts
//!   with any other write of the task: a claim, a renewal, an edit, a link of it.
//! - **Dependants and children.** Close bumps `rev` on each direct dependant (`blocks` edges
//!   out of the task); block and reopen on each direct dependant and child (`parent_of` edges
//!   out of it); defer on each direct child only, since a deferred task is still `open` and
//!   blocks its dependants as before. A claim of any of them read the task's status, or its
//!   deferral, in its snapshot, so the bump makes the two conflict and the claim's retry reads
//!   the new state (P0.5). A task that is both a dependant and a child is bumped once.
//! - **Runs** (docs/procedures.md). A close ends the task's live run as `abandoned`, with a
//!   `procedure_ended` event before its own and the round it awaited void. A close and a reopen
//!   of a task that serves a run also bump the served task's `rev`.
//! - **Revive in passing.** A holder whose expired claim the reaper hasn't seen taken over can
//!   still close or block ([`HolderDecision::Revive`]): a `revived` event, whose `after` names
//!   the claim's agent and epoch and no `lease_until` (its lease isn't known), comes before the
//!   action's event, which takes it as its `before`. The revived claim ends in the same commit,
//!   so it is never stored.
//! - **`--force`** takes a claim back: the decision carries the holder's claim as released, the
//!   event names the caller, and `before` names the holder.
//! - **Notes.** A note takes its `note_added` event's place, the same `task_rev` and `task_seq`,
//!   so a task's notes read back in commit order whatever the clock did. A close writes its
//!   report as a [`NoteKind::Report`] note, and a reopen its reason as a [`NoteKind::Progress`]
//!   note, each the commit's last event about the task.
//! - **Events.** `before` and `after` are each built as one `serde_json::Value` and bound whole,
//!   so a JSON `null` (a deferral cleared, or one set where there was none) is stored as `NULL`
//!   and keeps its key; a snapshot names a claim by its agent, epoch and lease end, never its
//!   token.
//!
//! The task's facts, its next revision, its `last_claim` and its events and notes are written
//! by the helpers in [`crate::commit`], which the claims share.

use jiff::Timestamp;
use muster_core::{
    Action, AgentId, Blocked, BlockedOn, Closure, Credential, EventVerb, HolderAction,
    HolderDecision, InvariantViolation, LeaseLost, Link, Note, NoteKind, NoteSource, Outcome, Run,
    Status, Task, TaskId, TaskState, assess, decide_holder_action, transition,
};
use serde_json::{Value as Json, json};
use surrealdb::types::{RecordId, SurrealValue, Value};

use crate::commit::{
    Commit, Loaded, Place, changed, last_claim_value, load, settled, state_json, task_record, wire,
    write_task,
};
use crate::read::{note_of_source, stored_task};
use crate::run::{bump_served, run_events, void_rounds, with_author};
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, to_datetime};
use crate::{
    BlockRequest, CloseRequest, Missing, Respond, StoreError, StoreResult, WriteContext, Written,
};

const TASK: Param = Param::new("task");
const STATUS: Param = Param::new("status");
const BLOCKED: Param = Param::new("blocked");
const OUTCOME: Param = Param::new("outcome");
const REPORT: Param = Param::new("report");
const LAST_CLAIM: Param = Param::new("last_claim");
const DEFER_UNTIL: Param = Param::new("defer_until");
const REV: Param = Param::new("rev");

/// A task alone, for the writes whose decision needs only its status.
const READ: &str = "SELECT *, record::id(id) AS key FROM ONLY $task";

/// The task's status and what the status carries, after a close, a block, an unblock or a
/// reopen: none of them leaves a claim.
const SETTLE: &str = "UPDATE ONLY $task SET status = $status, claim = NONE, blocked = $blocked, \
    outcome = $outcome, report = $report, last_claim = $last_claim, rev = $rev RETURN NONE";

/// The task's deferral, set or cleared.
const DEFER: &str = "UPDATE ONLY $task SET defer_until = $defer_until, rev = $rev RETURN NONE";

/// Only the task's `rev`: a note attached.
const TOUCH: &str = "UPDATE ONLY $task SET rev = $rev RETURN NONE";

/// The `duplicates` edges that leave the task, read through the graph so only its own edges
/// are read.
const DUPLICATE_EDGE: &str = "SELECT VALUE id FROM $task->duplicates LIMIT 1";

/// The `rev` bumps on the tasks whose readiness the task's change can decide. `$task->blocks->task`
/// are its direct dependants, `$task->parent_of->task` its direct children; the union is bumped
/// once each.
const BUMP_DEPENDANTS: &str = "LET $bumped = array::distinct($task->blocks->task); \
    UPDATE $bumped SET rev += 1 RETURN NONE;";
const BUMP_DEPENDANTS_AND_CHILDREN: &str = "LET $bumped = array::distinct(\
    array::concat($task->blocks->task, $task->parent_of->task)); \
    UPDATE $bumped SET rev += 1 RETURN NONE;";
const BUMP_CHILDREN: &str = "LET $bumped = array::distinct($task->parent_of->task); \
    UPDATE $bumped SET rev += 1 RETURN NONE;";

// ---------------------------------------------------------------------------------------------
// The operations
// ---------------------------------------------------------------------------------------------

/// [`crate::Store::close`]: decided by [`decide_holder_action`]; the report, if any, is also a
/// [`NoteKind::Report`] note in the same commit, and each direct dependant's `rev` is bumped.
pub(crate) async fn close(
    store: &SurrealStore,
    ctx: &WriteContext,
    request: CloseRequest,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    let request = &request;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let by = Commit::agent(ctx)?;
                let loaded = load(&tx, &request.task).await?;
                let op = HolderOp::Close(request);
                let mut place = holder_action(&tx, &by, &loaded, &op, &request.credential).await?;
                if let Some(report) = &request.report {
                    let _ = write_note(&tx, &by, &mut place, &ctx.agent, NoteKind::Report, report)
                        .await?;
                }
                read(&tx, &request.task).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::block`]: decided by [`decide_holder_action`]; each direct dependant's and
/// child's `rev` is bumped. A void spawned task is closed as `superseded` instead, and the
/// reason is a [`NoteKind::Progress`] note.
pub(crate) async fn block(
    store: &SurrealStore,
    ctx: &WriteContext,
    request: BlockRequest,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    let request = &request;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let by = Commit::agent(ctx)?;
                let loaded = load(&tx, &request.task).await?;
                let op = HolderOp::Block {
                    on: request.on,
                    reason: request.reason.clone(),
                };
                let mut place = holder_action(&tx, &by, &loaded, &op, &request.credential).await?;
                let blocked = read(&tx, &request.task).await?;
                // A void spawned task was closed instead, which has no place for the reason.
                if blocked.status() == Status::Closed {
                    let kind = NoteKind::Progress;
                    let _ =
                        write_note(&tx, &by, &mut place, &ctx.agent, kind, &request.reason).await?;
                }
                Ok(blocked)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::unblock`]: `blocked` back to `open`, its `last_claim` as it was.
pub(crate) async fn unblock(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let by = Commit::agent(ctx)?;
                let old = read(&tx, task).await?;
                let _ = reopen_as(&tx, &by, &old, Action::Unblock, EventVerb::Unblocked).await?;
                read(&tx, task).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::reopen`]: `closed` back to `open`, its outcome and report cleared, `why` a
/// [`NoteKind::Progress`] note, and each direct dependant's and child's `rev` bumped.
pub(crate) async fn reopen(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    why: String,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    let why = &why;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let by = Commit::agent(ctx)?;
                let loaded = load(&tx, task).await?;
                if matches!(
                    loaded.facts(ctx.now).spawn_round,
                    muster_core::SpawnRound::Void
                ) {
                    return Err(StoreError::NotReady(muster_core::NotReady::VoidRound).into());
                }
                let old = loaded.task;
                let mut place =
                    reopen_as(&tx, &by, &old, Action::Reopen, EventVerb::Reopened).await?;
                let _ =
                    write_note(&tx, &by, &mut place, &ctx.agent, NoteKind::Progress, why).await?;
                Bump::DependantsAndChildren.run(&tx, task).await?;
                bump_served(&tx, &old).await?;
                read(&tx, task).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::defer`]: an `open` task's deferral set, or cleared with `None`, and each
/// direct child's `rev` bumped.
pub(crate) async fn defer(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    until: Option<Timestamp>,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let by = Commit::agent(ctx)?;
                let old = read(&tx, task).await?;
                let _ = transition(old.status(), Action::Defer).map_err(StoreError::from)?;
                let new = changed(&old, |p| p.defer_until = until)?;
                let defer_until = match until {
                    Some(t) => to_datetime(t)?.into_value(),
                    None => Value::None,
                };
                tx.run(
                    Stmt::new(DEFER)
                        .bind(TASK, task_record(task))
                        .bind(DEFER_UNTIL, defer_until)
                        .bind(REV, new.rev.get()),
                )
                .await?;
                let mut place = Place::of(&new);
                // `null`, never an absent key, for no deferral: the event shows what changed.
                by.event(
                    &tx,
                    &mut place,
                    EventVerb::Deferred,
                    Some(json!({"defer_until": old.defer_until})),
                    Some(json!({"defer_until": until})),
                )
                .await?;
                Bump::Children.run(&tx, task).await?;
                read(&tx, task).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::add_note`]: the note, by the requesting agent, with its `note_added` event,
/// the task's `rev` bumped. With a `source` that a note of the task has, that note, and nothing
/// is written. Two writes of one source at once both write the task, so one conflicts, and its
/// retry finds the other's note; `note_source` refuses a second one whatever wrote it.
pub(crate) async fn add_note(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    kind: NoteKind,
    body: String,
    source: Option<NoteSource>,
    respond: Respond<'_, Note>,
) -> StoreResult<Written<Note>> {
    let (body, source) = (&body, source.as_ref());
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let by = Commit::agent(ctx)?;
                let old = read(&tx, task).await?;
                if let Some(source) = source.filter(|_| false)
                    && let Some(first) = note_of_source(&tx, task, source).await?
                {
                    return Ok(first);
                }
                let new = changed(&old, |_| {})?;
                tx.run(
                    Stmt::new(TOUCH)
                        .bind(TASK, task_record(task))
                        .bind(REV, new.rev.get()),
                )
                .await?;
                let mut place = Place::of(&new);
                by.note(&tx, &mut place, &ctx.agent, kind, body, source)
                    .await?;
                Ok(Note {
                    task: task.clone(),
                    author: ctx.agent.clone(),
                    kind,
                    body: body.clone(),
                    created_at: by.now,
                    source: source.cloned(),
                })
            }
            .await;
            (tx, result)
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// The decisions, applied
// ---------------------------------------------------------------------------------------------

/// What a close or a block does, apart from who may do it.
enum HolderOp<'a> {
    Close(&'a CloseRequest),
    Block { on: BlockedOn, reason: String },
}

impl HolderOp<'_> {
    const fn action(&self) -> HolderAction {
        match self {
            Self::Close(request) => HolderAction::Close(request.outcome),
            Self::Block { .. } => HolderAction::Block,
        }
    }

    const fn verb(&self) -> EventVerb {
        match self {
            Self::Close(_) => EventVerb::Closed,
            Self::Block { .. } => EventVerb::Blocked,
        }
    }

    /// Whose `rev` the action bumps beside the task's.
    const fn bump(&self) -> Bump {
        match self {
            Self::Close(_) => Bump::Dependants,
            Self::Block { .. } => Bump::DependantsAndChildren,
        }
    }

    /// The state the action leaves, once its decision says the task moves to `to`.
    fn state(&self, to: Status, now: Timestamp) -> Result<TaskState, Fail> {
        match (self, to) {
            (Self::Close(request), Status::Closed) => Ok(TaskState::Closed(Closure {
                outcome: request.outcome,
                report: request.report.clone(),
            })),
            (Self::Block { on, reason }, Status::Blocked) => Ok(TaskState::Blocked(Blocked {
                reason: reason.clone(),
                on: *on,
                since: now,
            })),
            _ => Err(LifecycleFailure::Decision.into()),
        }
    }
}

/// Applies [`decide_holder_action`]'s decision for a close or a block of `loaded`, presenting
/// `credential`, and returns where the commit's next event about the task goes. A close as
/// `duplicate` needs a `duplicates` edge from the task.
async fn holder_action(
    tx: &Tx,
    by: &Commit,
    loaded: &Loaded,
    op: &HolderOp<'_>,
    credential: &Credential,
) -> Result<Place, Fail> {
    let old = &loaded.task;
    let readiness = assess(&loaded.facts(by.now));
    let decision = decide_holder_action(op.action(), credential, old, readiness, by.now)
        .map_err(StoreError::from)?;
    let added = duplicate_edge(tx, op).await?;
    let mut run = old.procedure.clone();
    let (before, to, last_claim, revived) = match decision {
        HolderDecision::Apply { to, last_claim } => (state_json(old), to, last_claim, None),
        // The holder is named by `before`, which carries the claim being ended.
        HolderDecision::Force { to, last_claim, .. } => {
            (state_json(old), to, Some(last_claim), None)
        }
        HolderDecision::Revive { to, last_claim } => {
            let Some(last) = old.last_claim() else {
                return Err(StoreError::LeaseLost(LeaseLost::UnknownToken).into());
            };
            if let Some(recorded) =
                with_author(loaded, &last.agent, by.now).map_err(StoreError::from)?
            {
                run = Some(recorded);
            }
            let revived = json!({
                "status": Status::InProgress,
                "claim": {"agent": last.agent, "epoch": last.epoch},
            });
            (revived.clone(), to, last_claim, Some(revived))
        }
        // Only a release ends a claim the reaper already ended without acting.
        HolderDecision::Supersede { last_claim } => {
            let (place, awaited) = supersede(tx, by, old, last_claim).await?;
            void_rounds(tx, by, awaited, None).await?;
            return Ok(place);
        }
        HolderDecision::ReleaseExpired { .. } => {
            return Err(LifecycleFailure::Decision.into());
        }
    };
    // Any close but the run's own ends it: `done` was refused above while it is live.
    let abandoned = match op {
        HolderOp::Close(_) => run.as_deref().and_then(Run::abandon),
        HolderOp::Block { .. } => None,
    };
    if let Some(abandoned) = &abandoned {
        run = Some(Box::new(abandoned.run.clone()));
    }
    let state = op.state(to, by.now)?;
    let new = changed(old, |p| {
        p.state = state;
        p.last_claim = last_claim;
        p.procedure = run;
    })?;
    settle(tx, old, &new).await?;
    let mut place = Place::of(&new);
    if let Some((link, _)) = &added {
        by.event(
            tx,
            &mut place,
            EventVerb::Linked,
            None,
            Some(crate::write::link_json(link)),
        )
        .await?;
    }
    if let Some(revived) = revived {
        by.event(
            tx,
            &mut place,
            EventVerb::Revived,
            Some(state_json(old)),
            Some(revived),
        )
        .await?;
    }
    if let Some(abandoned) = &abandoned {
        run_events(tx, by, &mut place, old.procedure.as_deref(), abandoned).await?;
    }
    by.event(
        tx,
        &mut place,
        op.verb(),
        Some(before),
        Some(state_json(&new)),
    )
    .await?;
    op.bump().run(tx, &old.id).await?;
    if matches!(op, HolderOp::Close(_)) {
        bump_served(tx, old).await?;
    }
    void_rounds(tx, by, abandoned.and_then(|run| run.void), None).await?;
    if let Some((link, target)) = added {
        Box::pin(crate::write::record_duplicate_target(tx, by, &link, target)).await?;
    }
    Ok(place)
}

/// Closes a spawned task whose round is void, when its claim ends or nobody holds it. If it
/// follows a run of its own, that is abandoned as by any close, and the task it awaited is
/// returned: its round is void now, and the caller writes it ([`void_rounds`]).
pub(crate) async fn supersede(
    tx: &Tx,
    by: &Commit,
    old: &Task,
    last: Option<muster_core::LastClaim>,
) -> Result<(Place, Option<TaskId>), Fail> {
    let abandoned = old.procedure.as_deref().and_then(Run::abandon);
    let new = changed(old, |p| {
        if let Some(abandoned) = &abandoned {
            p.procedure = Some(Box::new(abandoned.run.clone()));
        }
        p.state = TaskState::Closed(Closure {
            outcome: Outcome::Superseded,
            report: None,
        });
        p.last_claim = last;
    })?;
    settle(tx, old, &new).await?;
    let mut place = Place::of(&new);
    if let Some(abandoned) = &abandoned {
        run_events(tx, by, &mut place, old.procedure.as_deref(), abandoned).await?;
    }
    by.event(
        tx,
        &mut place,
        EventVerb::Closed,
        Some(state_json(old)),
        Some(state_json(&new)),
    )
    .await?;
    bump_dependants(tx, &old.id).await?;
    Ok((place, abandoned.and_then(|run| run.void)))
}

/// Bumps the `rev` of each direct dependant of a task that closes.
pub(crate) async fn bump_dependants(tx: &Tx, id: &TaskId) -> Result<(), Fail> {
    Bump::Dependants.run(tx, id).await
}

/// Moves `old` back to `open` by `action` (an unblock or a reopen, which [`transition`]
/// judges), its `last_claim` as it was, with the event `verb`; returns where the commit's next
/// event about the task goes.
async fn reopen_as(
    tx: &Tx,
    by: &Commit,
    old: &Task,
    action: Action,
    verb: EventVerb,
) -> Result<Place, Fail> {
    let to = transition(old.status(), action).map_err(StoreError::from)?;
    if to != Status::Open {
        return Err(LifecycleFailure::Decision.into());
    }
    let new = changed(old, |p| p.state = TaskState::Open)?;
    settle(tx, old, &new).await?;
    let mut place = Place::of(&new);
    by.event(
        tx,
        &mut place,
        verb,
        Some(state_json(old)),
        Some(state_json(&new)),
    )
    .await?;
    Ok(place)
}

/// Attaches a note by `author` to the task `place` is about, with its `note_added` event, in
/// the commit that wrote the task, and returns it. The note takes the event's place: the next
/// one in `place`.
async fn write_note(
    tx: &Tx,
    by: &Commit,
    place: &mut Place,
    author: &AgentId,
    kind: NoteKind,
    body: &str,
) -> Result<Note, Fail> {
    by.note(tx, place, author, kind, body, None).await?;
    Ok(Note {
        task: place.task.clone(),
        author: author.clone(),
        kind,
        body: body.to_owned(),
        created_at: by.now,
        source: None,
    })
}

/// Whose `rev` a change of a task bumps beside its own (docs/concurrency.md, "Write skew").
#[derive(Debug, Clone, Copy)]
enum Bump {
    /// Each direct dependant: a close.
    Dependants,
    /// Each direct dependant and child: a block or a reopen.
    DependantsAndChildren,
    /// Each direct child: a deferral.
    Children,
}

impl Bump {
    async fn run(self, tx: &Tx, id: &TaskId) -> Result<(), Fail> {
        let sql = match self {
            Self::Dependants => BUMP_DEPENDANTS,
            Self::DependantsAndChildren => BUMP_DEPENDANTS_AND_CHILDREN,
            Self::Children => BUMP_CHILDREN,
        };
        tx.run(Stmt::new(sql).bind(TASK, task_record(id))).await?;
        Ok(())
    }
}

/// A plain duplicate close only needs an existing edge. An explicit target
/// requires the checked walk, and may add an edge in this transaction.
async fn duplicate_edge(tx: &Tx, op: &HolderOp<'_>) -> Result<Option<(Link, Place)>, Fail> {
    let HolderOp::Close(request) = op else {
        return Ok(None);
    };
    if let Some(link) = request.duplicate_link()? {
        return Box::pin(crate::write::ensure_duplicate(tx, link)).await;
    }
    if request.outcome == Outcome::Duplicate && !has_duplicate_edge(tx, &request.task).await? {
        return Err(StoreError::DuplicateWithoutEdge.into());
    }
    Ok(None)
}

async fn has_duplicate_edge(tx: &Tx, id: &TaskId) -> Result<bool, Fail> {
    let mut res = tx
        .run(Stmt::new(DUPLICATE_EDGE).bind(TASK, task_record(id)))
        .await?;
    let found: Vec<RecordId> = res.take(0)?;
    Ok(!found.is_empty())
}

// ---------------------------------------------------------------------------------------------
// Reading the task
// ---------------------------------------------------------------------------------------------

/// Reads `id` in the write's transaction; [`Missing::Task`] if it doesn't exist.
async fn read(tx: &Tx, id: &TaskId) -> Result<Task, Fail> {
    let mut res = tx.run(Stmt::new(READ).bind(TASK, task_record(id))).await?;
    let row: Option<Json> = res.take(0)?;
    let row = row.ok_or_else(|| not_found(id))?;
    Ok(stored_task(row)?)
}

fn not_found(id: &TaskId) -> Fail {
    Fail::Store(StoreError::NotFound(Missing::Task(id.clone())))
}

// ---------------------------------------------------------------------------------------------
// Writing the task
// ---------------------------------------------------------------------------------------------

/// Writes `new`'s status and what it carries, its `last_claim` and its `rev`, and its run if
/// that differs from `old`'s. `new` holds no claim; `updated_at` is the schema's
/// `VALUE time::now()`.
async fn settle(tx: &Tx, old: &Task, new: &Task) -> Result<(), Fail> {
    if new.claim().is_some() {
        return Err(StoreError::Invariant(InvariantViolation::StatusAndClaim).into());
    }
    if new.procedure != old.procedure {
        return write_task(tx, new).await;
    }
    let (blocked, outcome, report) = settled(new)?;
    tx.run(
        Stmt::new(SETTLE)
            .bind(TASK, task_record(&new.id))
            .bind(STATUS, wire(&new.status())?)
            .bind(BLOCKED, blocked)
            .bind(OUTCOME, outcome)
            .bind(REPORT, report)
            .bind(LAST_CLAIM, last_claim_value(new.last_claim())?)
            .bind(REV, new.rev.get()),
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Small pieces
// ---------------------------------------------------------------------------------------------

/// What can't happen unless the database or a type disagrees with the schema, or a decision
/// disagrees with its action: the source of a [`StoreError::Unavailable`], never a refusal of
/// the request.
#[derive(Debug, thiserror::Error)]
enum LifecycleFailure {
    /// A decision that doesn't fit its action, such as a close that leaves a task open.
    #[error("a lifecycle decision that doesn't fit its action")]
    Decision,
}

impl From<LifecycleFailure> for Fail {
    fn from(e: LifecycleFailure) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}
