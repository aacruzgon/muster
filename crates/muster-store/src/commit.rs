//! What one commit writes about a task, shared by the claims (`claim.rs`, S4) and the lifecycle
//! (`lifecycle.rs`, S5): the task read with the facts readiness needs, its next revision, its
//! `last_claim`, and its events and notes at their places in its history.
//!
//! - **The task and its facts** ([`load`]) are read in one statement, so in one snapshot, and
//!   decoded by the store's one task reader, [`stored_task`], so a record that breaks an
//!   invariant is [`StoreError::Invariant`] (exit 9).
//! - **Events.** Each commit's events about a task carry the task's new `rev` as `task_rev` and
//!   count from 0 as `task_seq` ([`Place`]). `before` and `after` are each built as one
//!   `serde_json::Value` and bound whole, so a JSON `null` is stored as `NULL` and keeps its
//!   key ([`Commit::event`]); a snapshot names a claim by its agent, epoch and lease end, never
//!   its token ([`state_json`]).
//! - **Notes** take their `note_added` event's place, the same `task_rev` and `task_seq`, so a
//!   task's notes read back in commit order whatever the clock did ([`Commit::note`]).

use jiff::Timestamp;
use muster_core::{
    AgentId, Decision, EventVerb, LastClaim, NoteKind, NoteSource, ReadinessFacts, Revision,
    SpawnExclusion, Status, SystemActor, Task, TaskId, TaskParts,
};
use serde_json::{Map, Value as Json, json};
use surrealdb::types::{Array, Datetime, Object, RecordId, SurrealValue, Value};

use crate::read::{BadRecord, BadTask, stored_task};
use crate::surreal::{Fail, Param, SERVER_MACHINE, Stmt, Tx, to_datetime};
use crate::{Missing, StoreError, WriteContext};

const TASK: Param = Param::new("task");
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
const SOURCE: Param = Param::new("source");
const STATUS: Param = Param::new("status");
const CLAIM: Param = Param::new("claim");
const BLOCKED: Param = Param::new("blocked");
const OUTCOME: Param = Param::new("outcome");
const REPORT: Param = Param::new("report");
const LAST_CLAIM: Param = Param::new("last_claim");
const CLAIM_EPOCH: Param = Param::new("claim_epoch");
const RUN: Param = Param::new("run");
const DECISIONS: Param = Param::new("decisions");
const REV: Param = Param::new("rev");

/// A task with the facts readiness needs beside it: the statuses of the tasks that block it
/// (`<-blocks<-task`) and its parent's deferral (`<-parent_of<-task`, at most one), read in
/// the same statement, so in the same snapshot.
const LOAD: &str = concat!(
    "SELECT *, ",
    crate::procedure::procedure_fields!(),
    "record::id(id) AS key, <-blocks<-task.status AS blocker_statuses, \
    <-parent_of<-task.defer_until AS parent_defer FROM ONLY $task"
);

const EVENT: &str = "CREATE event SET task = $task, task_rev = $task_rev, task_seq = $task_seq, \
    actor = $actor, machine = $machine, verb = $verb, before = $before_fields, \
    after = $after_fields, at = $at RETURN NONE";

/// A note, at its `note_added` event's place in the task's history (`task_rev`, `task_seq`),
/// which orders a task's notes.
const NOTE: &str = "CREATE note SET task = $task, author = $author, kind = $kind, body = $body, \
    source = $source, created_at = $at, task_rev = $task_rev, task_seq = $task_seq RETURN NONE";

// ---------------------------------------------------------------------------------------------
// Reading the task and its facts
// ---------------------------------------------------------------------------------------------

/// A task as stored, with the facts readiness needs, read in one snapshot.
pub(crate) struct Loaded {
    pub(crate) task: Task,
    run_step: Option<muster_core::StepKind>,
    excluded_authors: Option<std::collections::BTreeSet<AgentId>>,
    live_spawn: bool,
    pub(crate) blocker_statuses: Vec<Status>,
    pub(crate) parent_defer_until: Option<Timestamp>,
}

impl Loaded {
    /// The facts [`muster_core::assess`] and [`muster_core::decide_claim`] judge, at `now`.
    pub(crate) fn facts(&self, now: Timestamp) -> ReadinessFacts<'_> {
        ReadinessFacts {
            run_step: self.run_step,
            spawn_round: if self.task.serves.is_none() {
                muster_core::SpawnRound::None
            } else if self.live_spawn {
                muster_core::SpawnRound::Live {
                    excluded_authors: self.excluded_authors.as_ref(),
                }
            } else {
                muster_core::SpawnRound::Void
            },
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
pub(crate) async fn load(tx: &Tx, id: &TaskId) -> Result<Loaded, Fail> {
    Ok(load_decoded(tx, id).await??)
}

/// Like [`load`], with a record that doesn't decode or breaks an invariant handed back as its
/// [`BadTask`], for a caller that passes such a record over.
pub(crate) async fn load_decoded(tx: &Tx, id: &TaskId) -> Result<Result<Loaded, BadTask>, Fail> {
    let mut res = tx.run(Stmt::new(LOAD).bind(TASK, task_record(id))).await?;
    let row: Option<Json> = res.take(0)?;
    let row = row.ok_or_else(|| Fail::Store(StoreError::NotFound(Missing::Task(id.clone()))))?;
    Ok(decode_loaded(row))
}

/// A row that carries a task's facts beside it ([`LOAD`], or a query that reads them the same
/// way) as a task and its facts: the facts are taken off, and the rest is read by the store's
/// one task reader, [`stored_task`], so a row that doesn't decode is [`BadTask::Decode`] and
/// one that breaks an invariant [`BadTask::Invariant`] (exit 9). A row without the facts reads
/// as a task with no blockers and no parent's deferral.
pub(crate) fn decode_loaded(row: Json) -> Result<Loaded, BadTask> {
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
    let parent_run = fields
        .remove("parent_run")
        .map_or(Ok(None), parent_run)
        .map_err(BadRecord::Fields)?;
    let own_steps = fields.remove("run_steps");
    let parent_steps = fields.remove("parent_steps");
    let task = stored_task(Json::Object(fields))?;
    let run_step = task
        .procedure
        .as_deref()
        .filter(|r| r.ended.is_none())
        .map(|r| pinned_step(own_steps, r).map(|step| step.kind))
        .transpose()?;
    let live_parent = task
        .serves
        .as_ref()
        .zip(parent_run)
        .and_then(|(serves, run)| serves.is_live(&task.id, &run).then_some(run));
    let live_spawn = live_parent.is_some();
    let excluded_authors = if let Some(run) = live_parent {
        pinned_step(parent_steps, &run)?
            .exclude
            .map(|SpawnExclusion::Authors| run.authors)
    } else {
        None
    };
    Ok(Loaded {
        task,
        run_step,
        live_spawn,
        excluded_authors,
        blocker_statuses,
        parent_defer_until: parent_defer.into_iter().flatten().next(),
    })
}

/// The run a task serves, from the fields the rules read of it
/// ([`crate::procedure::procedure_fields`]): the rest is put back empty, for the decode. It is
/// judged, never written or handed out.
fn parent_run(mut row: Json) -> Result<Option<muster_core::Run>, serde_json::Error> {
    if let Json::Object(run) = &mut row {
        for map in ["rounds", "start", "evidence"] {
            run.insert(map.to_owned(), json!({}));
        }
        run.insert("heads".to_owned(), json!([]));
        run.insert("breaches".to_owned(), json!(0));
    }
    serde_json::from_value(row)
}

/// What the rules read of a step of a pinned definition
/// ([`crate::procedure::procedure_fields`]).
#[derive(serde::Deserialize)]
struct PinnedStep {
    name: String,
    kind: muster_core::StepKind,
    exclude: Option<SpawnExclusion>,
}

/// Resolve the current step against the run's immutable version.
fn pinned_step(steps: Option<Json>, run: &muster_core::Run) -> Result<PinnedStep, BadRecord> {
    let steps: Vec<PinnedStep> =
        serde_json::from_value(steps.unwrap_or_default()).map_err(BadRecord::Fields)?;
    steps
        .into_iter()
        .find(|s| s.name == run.step)
        .ok_or(BadRecord::ProcedureStep)
}

// ---------------------------------------------------------------------------------------------
// Writing the task
// ---------------------------------------------------------------------------------------------

/// `old` changed by `change`, at its next revision, checked by [`Task::new`], so a decision
/// applied wrongly is refused before anything is written.
pub(crate) fn changed(old: &Task, change: impl FnOnce(&mut TaskParts)) -> Result<Task, Fail> {
    let mut parts = old.clone().into_parts();
    change(&mut parts);
    parts.rev = parts
        .rev
        .next()
        .ok_or(CommitFailure::Exhausted("revisions"))?;
    Ok(Task::new(parts)?)
}

/// `old` changed by `change` in the commit that has already bumped its revision.
pub(crate) fn same_commit(old: &Task, change: impl FnOnce(&mut TaskParts)) -> Result<Task, Fail> {
    let mut parts = old.clone().into_parts();
    change(&mut parts);
    Ok(Task::new(parts)?)
}

/// What a task's life changes of it, in one statement: its status and what that carries, its
/// claims, its run and its decisions. `updated_at` is the schema's `VALUE time::now()`.
const WRITE: &str = "UPDATE ONLY $task SET status = $status, claim = $claim, blocked = $blocked, \
    outcome = $outcome, report = $report, last_claim = $last_claim, claim_epoch = $claim_epoch, \
    procedure = $run, decisions = $decisions, rev = $rev RETURN NONE";

/// Writes all of [`WRITE`] over a task whose run or decisions changed. It is one statement, so
/// the run's report is written once however much else the commit changes.
pub(crate) async fn write_task(tx: &Tx, new: &Task) -> Result<(), Fail> {
    let claim = match new.claim() {
        Some(c) => {
            let mut o = Object::new();
            o.insert("agent", c.agent.to_string());
            o.insert("token", c.token.expose().to_owned());
            o.insert("epoch", c.epoch.get());
            o.insert("claimed_at", to_datetime(c.claimed_at)?);
            o.insert("lease_until", to_datetime(c.lease_until)?);
            if let Some(lease) = c.lease {
                o.insert("lease", String::from(lease));
            }
            Value::Object(o)
        }
        None => Value::None,
    };
    let (blocked, outcome, report) = settled(new)?;
    let run = match &new.procedure {
        Some(run) => wire(run)?.into_value(),
        None => Value::None,
    };
    tx.wrote_feed();
    tx.run(
        Stmt::new(WRITE)
            .bind(TASK, task_record(&new.id))
            .bind(STATUS, wire(&new.status())?)
            .bind(CLAIM, claim)
            .bind(BLOCKED, blocked)
            .bind(OUTCOME, outcome)
            .bind(REPORT, report)
            .bind(LAST_CLAIM, last_claim_value(new.last_claim())?)
            .bind(CLAIM_EPOCH, new.claim_epoch().get())
            .bind(RUN, run)
            .bind(DECISIONS, decisions_value(&new.decisions)?)
            .bind(REV, new.rev.get()),
    )
    .await?;
    Ok(())
}

/// A task's `blocked`, `outcome` and `report` as the schema holds them, `NONE` where its status
/// carries none.
pub(crate) fn settled(task: &Task) -> Result<(Value, Value, Value), Fail> {
    let blocked = match task.state().blocked() {
        Some(b) => {
            let mut o = Object::new();
            o.insert("reason", b.reason.clone());
            o.insert("on", wire(&b.on)?);
            o.insert("since", to_datetime(b.since)?);
            Value::Object(o)
        }
        None => Value::None,
    };
    let (outcome, report) = match task.state().closure() {
        Some(c) => (
            wire(&c.outcome)?.into_value(),
            c.report
                .clone()
                .map_or(Value::None, SurrealValue::into_value),
        ),
        None => (Value::None, Value::None),
    };
    Ok((blocked, outcome, report))
}

/// `decisions` as the schema's array, whose instants are datetimes, or `NONE` when there are
/// none.
pub(crate) fn decisions_value(decisions: &[Decision]) -> Result<Value, Fail> {
    if decisions.is_empty() {
        return Ok(Value::None);
    }
    let rows = decisions
        .iter()
        .map(|d| {
            let mut o = Object::new();
            o.insert("n", i64::from(d.n));
            o.insert("question", d.question.clone());
            o.insert("options", d.options.clone());
            o.insert("to", String::from(d.to.clone()));
            o.insert("by", d.by.to_string());
            o.insert("at", to_datetime(d.at)?);
            if let Some(answer) = &d.answer {
                o.insert("answer", answer.clone());
            }
            if let Some(by) = &d.answered_by {
                o.insert("answered_by", by.to_string());
            }
            if let Some(at) = d.answered_at {
                o.insert("answered_at", to_datetime(at)?);
            }
            Ok(Value::Object(o))
        })
        .collect::<Result<Vec<Value>, Fail>>()?;
    Ok(rows.into_value())
}

/// `last_claim` as the schema's object, or `NONE` when there is none, so the field is absent.
pub(crate) fn last_claim_value(last: Option<&LastClaim>) -> Result<Value, Fail> {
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
// Events and notes
// ---------------------------------------------------------------------------------------------

/// Who a commit's events name, and when.
pub(crate) struct Commit {
    actor: String,
    machine: String,
    /// The requesting agent; none for a commit `musterd` makes itself.
    pub(crate) agent: Option<AgentId>,
    pub(crate) now: Timestamp,
    pub(crate) at: Datetime,
}

impl Commit {
    /// The requesting agent's commit, at the request's `now`.
    pub(crate) fn agent(ctx: &WriteContext) -> Result<Self, Fail> {
        Ok(Self {
            actor: ctx.agent.to_string(),
            machine: ctx.agent.machine().to_string(),
            agent: Some(ctx.agent.clone()),
            now: ctx.now,
            at: to_datetime(ctx.now)?,
        })
    }

    /// A commit `musterd` makes itself, as `actor`, on the machine [`SERVER_MACHINE`].
    pub(crate) fn system(actor: SystemActor, now: Timestamp) -> Result<Self, Fail> {
        let Json::String(actor) = wire(&actor)? else {
            return Err(CommitFailure::Actor.into());
        };
        Ok(Self {
            actor,
            machine: SERVER_MACHINE.to_owned(),
            agent: None,
            now,
            at: to_datetime(now)?,
        })
    }

    /// Records an event about the task `place` is about, at its next place in the commit.
    /// `before` and `after` are bound whole, so a `null` inside is stored as `NULL`.
    pub(crate) async fn event(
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
            .ok_or(CommitFailure::Exhausted("event places"))?;
        let whole = |v: Option<Json>| v.map_or(Value::None, SurrealValue::into_value);
        tx.wrote_feed();
        tx.run(
            Stmt::new(EVENT)
                .bind(TASK, task_record(&place.task))
                .bind(TASK_REV, place.rev)
                .bind(TASK_SEQ, seq)
                .bind(ACTOR, self.actor.clone())
                .bind(MACHINE, self.machine.clone())
                .bind(VERB, wire(&verb)?)
                .bind(BEFORE_FIELDS, whole(before))
                .bind(AFTER_FIELDS, whole(after))
                .bind(AT, self.at),
        )
        .await?;
        Ok(())
    }

    /// Attaches a note by `author` to the task `place` is about, with its `note_added` event,
    /// in the commit that wrote the task. The note takes the event's place: the next one in
    /// `place`.
    pub(crate) async fn note(
        &self,
        tx: &Tx,
        place: &mut Place,
        author: &AgentId,
        kind: NoteKind,
        body: &str,
        source: Option<&NoteSource>,
    ) -> Result<(), Fail> {
        tx.run(
            Stmt::new(NOTE)
                .bind(TASK, task_record(&place.task))
                .bind(AUTHOR, author.to_string())
                .bind(KIND, wire(&kind)?)
                .bind(BODY, body.to_owned())
                .bind(SOURCE, source.map(ToString::to_string))
                .bind(AT, self.at)
                .bind(TASK_REV, place.rev)
                .bind(TASK_SEQ, place.seq),
        )
        .await?;
        self.event(
            tx,
            place,
            EventVerb::NoteAdded,
            None,
            Some(json!({"kind": kind, "author": author, "body": body})),
        )
        .await
    }
}

/// Where a commit's next event about a task goes: the task's `rev` after the commit, and the
/// next `task_seq`.
pub(crate) struct Place {
    pub(crate) task: TaskId,
    pub(crate) rev: u32,
    pub(crate) seq: u16,
}

impl Place {
    /// The first place in the commit that created `id`.
    pub(crate) fn created(id: &TaskId) -> Self {
        Self {
            task: id.clone(),
            rev: Revision::FIRST.get(),
            seq: 0,
        }
    }

    /// The first place in the commit that wrote `task`.
    pub(crate) fn of(task: &Task) -> Self {
        Self {
            task: task.id.clone(),
            rev: task.rev.get(),
            seq: 0,
        }
    }
}

/// A task's status and what the status carries, for an event: a claim by its agent, epoch
/// and lease end, never its token. The same shape as `MemStore`'s.
pub(crate) fn state_json(task: &Task) -> Json {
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
pub(crate) fn task_record(id: &TaskId) -> RecordId {
    let key: Array = vec![
        Value::String(id.project.as_str().to_owned()),
        i64::from(id.number.get()).into_value(),
    ]
    .into();
    RecordId::new("task", key)
}

/// A closed-set value (a status, a verb, a kind, an outcome, how a claim ended) in its wire
/// spelling, the one the schema's literal types hold.
pub(crate) fn wire<T: serde::Serialize>(value: &T) -> Result<Json, Fail> {
    serde_json::to_value(value).map_err(|e| CommitFailure::Encode(e).into())
}

/// What can't happen unless the database or a type disagrees with the schema: the source of
/// a [`StoreError::Unavailable`], never a refusal of the request.
#[derive(Debug, thiserror::Error)]
enum CommitFailure {
    /// A counter ran past its type: revisions or event places.
    #[error("{0} ran out")]
    Exhausted(&'static str),
    /// A system actor with no wire name.
    #[error("a system actor with no name")]
    Actor,
    /// A value that doesn't serialize.
    #[error("a value didn't encode")]
    Encode(#[source] serde_json::Error),
}

impl From<CommitFailure> for Fail {
    fn from(e: CommitFailure) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}
