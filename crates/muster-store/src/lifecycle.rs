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
//! The helpers for the task's facts, its revision and its events follow `claim.rs`'s, which
//! S4 owns and keeps private; they are repeated here rather than shared, so neither task edits
//! the other's file.

use jiff::Timestamp;
use muster_core::{
    Action, AgentId, Blocked, BlockedOn, Closure, Credential, EventVerb, HolderAction,
    HolderDecision, InvariantViolation, LastClaim, LeaseLost, Note, NoteKind, Outcome,
    ReadinessFacts, Status, Task, TaskId, TaskState, assess, decide_holder_action, transition,
};
use serde_json::{Map, Value as Json, json};
use surrealdb::types::{Array, Datetime, Object, RecordId, SurrealValue, Value};

use crate::read::{BadRecord, BadTask, stored_task};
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
const TASK_REV: Param = Param::new("task_rev");
const TASK_SEQ: Param = Param::new("task_seq");
const ACTOR: Param = Param::new("actor");
const MACHINE: Param = Param::new("machine");
const VERB: Param = Param::new("verb");
const BEFORE_FIELDS: Param = Param::new("before_fields");
const AFTER_FIELDS: Param = Param::new("after_fields");
const AT: Param = Param::new("at");
const AUTHOR: Param = Param::new("author");
const KIND: Param = Param::new("kind");
const BODY: Param = Param::new("body");

/// A task with the facts readiness needs beside it, for a close or a block, whose decision
/// judges whether a stale token's claim could be revived: the statuses of the tasks that block
/// it and its parent's deferral, read in the same statement, so in the same snapshot.
const LOAD: &str = "SELECT *, record::id(id) AS key, <-blocks<-task.status AS blocker_statuses, \
    <-parent_of<-task.defer_until AS parent_defer FROM ONLY $task";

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

const EVENT: &str = "CREATE event SET task = $task, task_rev = $task_rev, task_seq = $task_seq, \
    actor = $actor, machine = $machine, verb = $verb, before = $before_fields, \
    after = $after_fields, at = $at RETURN NONE";

/// A note, at its `note_added` event's place in the task's history (`task_rev`, `task_seq`),
/// which orders a task's notes.
const NOTE: &str = "CREATE note SET task = $task, author = $author, kind = $kind, body = $body, \
    created_at = $at, task_rev = $task_rev, task_seq = $task_seq RETURN NONE";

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
                let op = HolderOp::Close {
                    outcome: request.outcome,
                    report: request.report.clone(),
                };
                let mut place = holder_action(&tx, &by, &loaded, &op, &request.credential).await?;
                if let Some(report) = &request.report {
                    let _ = write_note(&tx, &by, &mut place, NoteKind::Report, report).await?;
                }
                read(&tx, &request.task).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::block`]: decided by [`decide_holder_action`]; each direct dependant's and
/// child's `rev` is bumped.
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
                let _ = holder_action(&tx, &by, &loaded, &op, &request.credential).await?;
                read(&tx, &request.task).await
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
                let old = read(&tx, task).await?;
                let mut place =
                    reopen_as(&tx, &by, &old, Action::Reopen, EventVerb::Reopened).await?;
                let _ = write_note(&tx, &by, &mut place, NoteKind::Progress, why).await?;
                Bump::DependantsAndChildren.run(&tx, task).await?;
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
/// the task's `rev` bumped.
pub(crate) async fn add_note(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: &TaskId,
    kind: NoteKind,
    body: String,
    respond: Respond<'_, Note>,
) -> StoreResult<Written<Note>> {
    let body = &body;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let by = Commit::agent(ctx)?;
                let old = read(&tx, task).await?;
                let new = changed(&old, |_| {})?;
                tx.run(
                    Stmt::new(TOUCH)
                        .bind(TASK, task_record(task))
                        .bind(REV, new.rev.get()),
                )
                .await?;
                let mut place = Place::of(&new);
                write_note(&tx, &by, &mut place, kind, body).await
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
enum HolderOp {
    Close {
        outcome: Outcome,
        report: Option<String>,
    },
    Block {
        on: BlockedOn,
        reason: String,
    },
}

impl HolderOp {
    const fn action(&self) -> HolderAction {
        match self {
            Self::Close { outcome, .. } => HolderAction::Close(*outcome),
            Self::Block { .. } => HolderAction::Block,
        }
    }

    const fn verb(&self) -> EventVerb {
        match self {
            Self::Close { .. } => EventVerb::Closed,
            Self::Block { .. } => EventVerb::Blocked,
        }
    }

    /// Whose `rev` the action bumps beside the task's.
    const fn bump(&self) -> Bump {
        match self {
            Self::Close { .. } => Bump::Dependants,
            Self::Block { .. } => Bump::DependantsAndChildren,
        }
    }

    /// The state the action leaves, once its decision says the task moves to `to`.
    fn state(&self, to: Status, now: Timestamp) -> Result<TaskState, Fail> {
        match (self, to) {
            (Self::Close { outcome, report }, Status::Closed) => Ok(TaskState::Closed(Closure {
                outcome: *outcome,
                report: report.clone(),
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
    op: &HolderOp,
    credential: &Credential,
) -> Result<Place, Fail> {
    let old = &loaded.task;
    let readiness = assess(&loaded.facts(by.now));
    let decision = decide_holder_action(op.action(), credential, old, readiness, by.now)
        .map_err(StoreError::from)?;
    if matches!(
        op,
        HolderOp::Close {
            outcome: Outcome::Duplicate,
            ..
        }
    ) && !has_duplicate_edge(tx, &old.id).await?
    {
        return Err(StoreError::DuplicateWithoutEdge.into());
    }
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
            let revived = json!({
                "status": Status::InProgress,
                "claim": {"agent": last.agent, "epoch": last.epoch},
            });
            (revived.clone(), to, last_claim, Some(revived))
        }
        // Only a release ends a claim the reaper already ended without acting.
        HolderDecision::ReleaseExpired { .. } => return Err(LifecycleFailure::Decision.into()),
    };
    let state = op.state(to, by.now)?;
    let new = changed(old, |p| {
        p.state = state;
        p.last_claim = last_claim;
    })?;
    settle(tx, &new).await?;
    let mut place = Place::of(&new);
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
    by.event(
        tx,
        &mut place,
        op.verb(),
        Some(before),
        Some(state_json(&new)),
    )
    .await?;
    op.bump().run(tx, &old.id).await?;
    Ok(place)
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
    settle(tx, &new).await?;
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

/// Attaches a note by the commit's agent to the task `place` is about, with its `note_added`
/// event, in the commit that wrote the task. The note takes the event's place: the next one in
/// `place`.
async fn write_note(
    tx: &Tx,
    by: &Commit,
    place: &mut Place,
    kind: NoteKind,
    body: &str,
) -> Result<Note, Fail> {
    tx.run(
        Stmt::new(NOTE)
            .bind(TASK, task_record(&place.task))
            .bind(AUTHOR, by.agent.to_string())
            .bind(KIND, wire(&kind)?)
            .bind(BODY, body.to_owned())
            .bind(AT, by.at)
            .bind(TASK_REV, place.rev)
            .bind(TASK_SEQ, place.seq),
    )
    .await?;
    by.event(
        tx,
        place,
        EventVerb::NoteAdded,
        None,
        Some(json!({"kind": kind, "author": by.agent})),
    )
    .await?;
    Ok(Note {
        task: place.task.clone(),
        author: by.agent.clone(),
        kind,
        body: body.to_owned(),
        created_at: by.now,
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

/// A task as stored, with the facts readiness needs, read in one snapshot.
struct Loaded {
    task: Task,
    blocker_statuses: Vec<Status>,
    parent_defer_until: Option<Timestamp>,
}

impl Loaded {
    /// The facts [`assess`] judges, at `now`.
    fn facts(&self, now: Timestamp) -> ReadinessFacts<'_> {
        ReadinessFacts {
            status: self.task.status(),
            kind: self.task.kind,
            claim: self.task.claim(),
            blocker_statuses: &self.blocker_statuses,
            defer_until: self.task.defer_until,
            parent_defer_until: self.parent_defer_until,
            now,
        }
    }
}

/// Reads `id` and its facts in the write's transaction; [`Missing::Task`] if it doesn't exist.
async fn load(tx: &Tx, id: &TaskId) -> Result<Loaded, Fail> {
    let mut res = tx.run(Stmt::new(LOAD).bind(TASK, task_record(id))).await?;
    let row: Option<Json> = res.take(0)?;
    let row = row.ok_or_else(|| not_found(id))?;
    Ok(decode_loaded(row)?)
}

/// Reads `id` in the write's transaction; [`Missing::Task`] if it doesn't exist.
async fn read(tx: &Tx, id: &TaskId) -> Result<Task, Fail> {
    let mut res = tx.run(Stmt::new(READ).bind(TASK, task_record(id))).await?;
    let row: Option<Json> = res.take(0)?;
    let row = row.ok_or_else(|| not_found(id))?;
    Ok(stored_task(row)?)
}

/// A row of [`LOAD`] as a task and its facts: the facts beside it are taken off, and the rest
/// is read by [`stored_task`].
fn decode_loaded(row: Json) -> Result<Loaded, BadTask> {
    let Json::Object(mut fields) = row else {
        return Err(BadRecord::NotObject.into());
    };
    let mut extra = |name: &str| {
        fields
            .remove(name)
            .unwrap_or_else(|| Json::Array(Vec::new()))
    };
    let blocker_statuses: Vec<Status> =
        serde_json::from_value(extra("blocker_statuses")).map_err(BadRecord::Fields)?;
    let parent_defer: Vec<Option<Timestamp>> =
        serde_json::from_value(extra("parent_defer")).map_err(BadRecord::Fields)?;
    Ok(Loaded {
        task: stored_task(Json::Object(fields))?,
        blocker_statuses,
        parent_defer_until: parent_defer.into_iter().flatten().next(),
    })
}

fn not_found(id: &TaskId) -> Fail {
    Fail::Store(StoreError::NotFound(Missing::Task(id.clone())))
}

// ---------------------------------------------------------------------------------------------
// Writing the task
// ---------------------------------------------------------------------------------------------

/// `old` changed by `change`, at its next revision, checked by [`Task::new`], so a decision
/// applied wrongly is refused before anything is written.
fn changed(old: &Task, change: impl FnOnce(&mut muster_core::TaskParts)) -> Result<Task, Fail> {
    let mut parts = old.clone().into_parts();
    change(&mut parts);
    parts.rev = parts
        .rev
        .next()
        .ok_or(LifecycleFailure::Exhausted("revisions"))?;
    Ok(Task::new(parts)?)
}

/// Writes `new`'s status and what it carries, its `last_claim` and its `rev`. `new` holds no
/// claim; `updated_at` is the schema's `VALUE time::now()`.
async fn settle(tx: &Tx, new: &Task) -> Result<(), Fail> {
    if new.claim().is_some() {
        return Err(StoreError::Invariant(InvariantViolation::StatusAndClaim).into());
    }
    let blocked = match new.state().blocked() {
        Some(b) => {
            let mut o = Object::new();
            o.insert("reason", b.reason.clone());
            o.insert("on", wire(&b.on)?);
            o.insert("since", to_datetime(b.since)?);
            Value::Object(o)
        }
        None => Value::None,
    };
    let (outcome, report) = match new.state().closure() {
        Some(c) => (
            wire(&c.outcome)?.into_value(),
            c.report
                .clone()
                .map_or(Value::None, SurrealValue::into_value),
        ),
        None => (Value::None, Value::None),
    };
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

/// `last_claim` as the schema's object, or `NONE` when there is none, so the field is absent.
fn last_claim_value(last: Option<&LastClaim>) -> Result<Value, Fail> {
    let Some(last) = last else {
        return Ok(Value::None);
    };
    let mut o = Object::new();
    o.insert("agent", last.agent.to_string());
    o.insert("token", last.token.expose().to_owned());
    o.insert("epoch", last.epoch.get());
    o.insert("ended", wire(&last.ended)?);
    Ok(Value::Object(o))
}

// ---------------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------------

/// Who a commit's events name, and when: the requesting agent, at the request's `now`.
struct Commit {
    agent: AgentId,
    now: Timestamp,
    at: Datetime,
}

impl Commit {
    fn agent(ctx: &WriteContext) -> Result<Self, Fail> {
        Ok(Self {
            agent: ctx.agent.clone(),
            now: ctx.now,
            at: to_datetime(ctx.now)?,
        })
    }

    /// Records an event about the task `place` is about, at its next place in the commit.
    /// `before` and `after` are bound whole, so a `null` inside is stored as `NULL`.
    async fn event(
        &self,
        tx: &Tx,
        place: &mut Place,
        verb: EventVerb,
        before: Option<Json>,
        after: Option<Json>,
    ) -> Result<(), Fail> {
        let seq = place.seq;
        place.seq = seq
            .checked_add(1)
            .ok_or(LifecycleFailure::Exhausted("event places"))?;
        let whole = |v: Option<Json>| v.map_or(Value::None, SurrealValue::into_value);
        tx.run(
            Stmt::new(EVENT)
                .bind(TASK, task_record(&place.task))
                .bind(TASK_REV, place.rev)
                .bind(TASK_SEQ, seq)
                .bind(ACTOR, self.agent.to_string())
                .bind(MACHINE, self.agent.machine().to_string())
                .bind(VERB, wire(&verb)?)
                .bind(BEFORE_FIELDS, whole(before))
                .bind(AFTER_FIELDS, whole(after))
                .bind(AT, self.at),
        )
        .await?;
        Ok(())
    }
}

/// Where a commit's next event about a task goes: the task's `rev` after the commit, and the
/// next `task_seq`.
struct Place {
    task: TaskId,
    rev: u32,
    seq: u16,
}

impl Place {
    /// The first place in the commit that wrote `task`.
    fn of(task: &Task) -> Self {
        Self {
            task: task.id.clone(),
            rev: task.rev.get(),
            seq: 0,
        }
    }
}

/// A task's status and what the status carries, for an event: a claim by its agent, epoch
/// and lease end, never its token. The same shape as `claim.rs`'s and `MemStore`'s.
fn state_json(task: &Task) -> Json {
    let mut m = Map::new();
    m.insert("status".into(), json!(task.status()));
    if let Some(c) = task.claim() {
        m.insert(
            "claim".into(),
            json!({"agent": c.agent, "epoch": c.epoch, "lease_until": c.lease_until}),
        );
    }
    if let Some(b) = task.state().blocked() {
        m.insert(
            "blocked".into(),
            json!({"reason": b.reason, "on": b.on, "since": b.since}),
        );
    }
    if let Some(c) = task.state().closure() {
        m.insert("outcome".into(), json!(c.outcome));
        if let Some(report) = &c.report {
            m.insert("report".into(), json!(report));
        }
    }
    Json::Object(m)
}

// ---------------------------------------------------------------------------------------------
// Small pieces
// ---------------------------------------------------------------------------------------------

/// `task:[project, number]`, the number an `int`.
fn task_record(id: &TaskId) -> RecordId {
    let key: Array = vec![
        Value::String(id.project.as_str().to_owned()),
        i64::from(id.number.get()).into_value(),
    ]
    .into();
    RecordId::new("task", key)
}

/// A closed-set value (a status, a verb, a kind, an outcome) in its wire spelling, the one the
/// schema's literal types hold.
fn wire<T: serde::Serialize>(value: &T) -> Result<Json, Fail> {
    serde_json::to_value(value).map_err(|e| LifecycleFailure::Encode(e).into())
}

/// What can't happen unless the database or a type disagrees with the schema, or a decision
/// disagrees with its action: the source of a [`StoreError::Unavailable`], never a refusal of
/// the request.
#[derive(Debug, thiserror::Error)]
enum LifecycleFailure {
    /// A counter ran past its type: revisions or event places.
    #[error("{0} ran out")]
    Exhausted(&'static str),
    /// A decision that doesn't fit its action, such as a close that leaves a task open.
    #[error("a lifecycle decision that doesn't fit its action")]
    Decision,
    /// A value that doesn't serialize.
    #[error("a value didn't encode")]
    Encode(#[source] serde_json::Error),
}

impl From<LifecycleFailure> for Fail {
    fn from(e: LifecycleFailure) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}
