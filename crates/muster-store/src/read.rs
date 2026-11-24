//! Reads: `ready`, `task`, `tasks`, `links`, `notes`, `events` and `status` (roadmap **S2**).
//!
//! Every read runs in [`SurrealStore::read`], one `BEGIN READ ONLY` transaction, so what it
//! answers is one snapshot: a project's existence, the tasks, their blockers and their
//! parents' deferrals are read together. Every query that returns tasks, links or notes says
//! `ORDER BY id` (docs/data-model.md, "A range scan has no order"), led by the keys that
//! order the answer where the trait asks for another (`ready`'s priority and age, a note's
//! time, an event's place in its task's history).
//!
//! Rows come back as JSON, through `serde_json::Value`'s own [`SurrealValue`] impl, with each
//! record id projected to its key (`record::id(id) AS key`, `['uwb', 17]`), and are decoded
//! with the same types `muster-core` uses on the wire. A row the schema should have refused
//! is a bug, reported loudly: [`InvariantViolation`] for a task whose fields disagree
//! ([`StoreError::Invariant`], exit 9), [`BadRecord`] for anything else.
//!
//! `ready` is `muster_core::assess` over each candidate's facts, the store holding no
//! readiness rule of its own; the query only prunes what `assess` would refuse for free
//! (statuses other than `open` and `in_progress`, epics, tasks missing a label).

use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    Actor, AgentId, Blocked, Claim, ClaimEpoch, Closure, EventId, EventTask, EventVerb,
    HistoryEntry, HistoryPosition, InvariantViolation, LastClaim, Link, LinkKind, Note, NoteKind,
    Outcome, Priority, ProjectKey, Readiness, ReadinessFacts, Revision, Status, SystemActor, Task,
    TaskId, TaskKind, TaskNumber, TaskParts, TaskState, Title, assess,
};
use serde::Deserialize;
use surrealdb::types::{Array, RecordId, SurrealValue, Value};

use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx};
use crate::{
    DatabaseStatus, Missing, ReadyQuery, SchemaVersion, StoreError, StoreResult, TaskFilter,
};

const ID: Param = Param::new("id");
const IDS: Param = Param::new("ids");
const PROJECT: Param = Param::new("project");
const LABELS: Param = Param::new("labels");
const STATUSES: Param = Param::new("statuses");
const CLAIMED_BY: Param = Param::new("claimed_by");
const PAGE: Param = Param::new("page");
const START: Param = Param::new("start");

/// How many candidates one query of `ready` fetches: the loop stops at the first page that
/// fills the limit, so a project with plenty ready reads one page.
const READY_PAGE: i64 = 200;

// The queries. A task's id is projected to its key, `['uwb', 17]`, as `key`; the other fields
// come as stored (`SELECT *`).
const TASK: &str = "SELECT *, record::id(id) AS key FROM $id";
const EXISTS: &str = "SELECT VALUE id FROM $id";
const TASKS_IN_PROJECT: &str = "SELECT *, record::id(id) AS key FROM task \
    WHERE project = $project AND (array::len($statuses) = 0 OR status IN $statuses) \
    AND labels CONTAINSALL $labels AND ($claimed_by = NONE OR claim.agent = $claimed_by) \
    ORDER BY id";
const TASKS_EVERYWHERE: &str = "SELECT *, record::id(id) AS key FROM task \
    WHERE (array::len($statuses) = 0 OR status IN $statuses) \
    AND labels CONTAINSALL $labels AND ($claimed_by = NONE OR claim.agent = $claimed_by) \
    ORDER BY id";
// The candidates of `ready`: what `assess` could call ready, with the facts it needs beside
// each, so one query reads a task, its blockers' statuses and its parent's deferral together.
// `<-blocks<-task` is the tasks that block it, `<-parent_of<-task` its parent.
const READY_IN_PROJECT: &str = "SELECT *, record::id(id) AS key, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    FROM task WHERE project = $project AND status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    ORDER BY priority, created_at, id LIMIT $page START $start";
const READY_EVERYWHERE: &str = "SELECT *, record::id(id) AS key, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    FROM task WHERE status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    ORDER BY priority, created_at, id LIMIT $page START $start";
const NOTES: &str = "SELECT * FROM note WHERE task = $id ORDER BY created_at, id";
const EVENTS: &str = "SELECT *, record::id(id) AS key FROM event WHERE task = $id \
    ORDER BY task_rev, task_seq";
// One hop of `links`: every edge of each kind that leaves a task of `$ids` (`->`) or arrives at
// one (`<-`), `in` being the edge's `from` and `out` its `to` (docs/data-model.md). Graph
// traversal, so a hop reads the edges of those tasks and not the whole table.
const BLOCKS_AT: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids->blocks ORDER BY id; \
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids<-blocks ORDER BY id";
const PARENT_OF_AT: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids->parent_of \
    ORDER BY id; \
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids<-parent_of \
    ORDER BY id";
const RELATES_TO_AT: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids->relates_to \
    ORDER BY id; \
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids<-relates_to \
    ORDER BY id";
const DUPLICATES_AT: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids->duplicates \
    ORDER BY id; \
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids<-duplicates \
    ORDER BY id";
const SCHEMA_VERSION: &str = "SELECT VALUE record::id(id) FROM schema_migration \
    ORDER BY id DESC LIMIT 1";

/// A stored record that doesn't decode, or breaks a rule the schema should have kept: a bug,
/// reported as the source of [`StoreError::Unavailable`], never papered over.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BadRecord {
    /// A record's fields don't fit their types.
    #[error("a stored record doesn't decode")]
    Fields(#[source] serde_json::Error),
    /// A record's key isn't what its table's ids are.
    #[error("a record key that isn't a {0}'s")]
    Key(&'static str),
    /// An event about a task that has no place in its history, or a place with no task.
    #[error("an event whose task and place in its history disagree")]
    Place,
    /// A system actor's name that isn't the reaper's or `admin`.
    #[error("an event actor that is neither an agent nor the reaper or admin")]
    Actor,
    /// A database no migration was applied to.
    #[error("the database records no migration")]
    NoMigration,
}

impl From<BadRecord> for Fail {
    fn from(e: BadRecord) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}

impl From<InvariantViolation> for Fail {
    fn from(e: InvariantViolation) -> Self {
        Self::Store(StoreError::Invariant(e))
    }
}

fn not_found(missing: Missing) -> Fail {
    Fail::Store(StoreError::NotFound(missing))
}

/// The record `task:[project, number]`: the number an `int`, as every id is.
fn task_record(id: &TaskId) -> RecordId {
    let key: Array = vec![
        Value::String(id.project.to_string()),
        i64::from(id.number.get()).into_value(),
    ]
    .into();
    RecordId::new("task", key)
}

fn project_record(key: &ProjectKey) -> RecordId {
    RecordId::new("project", key.as_str())
}

/// The rows of statement `index` of a result, as JSON.
fn rows(res: &mut surrealdb::IndexedResults, index: usize) -> Result<Vec<serde_json::Value>, Fail> {
    Ok(res.take(index)?)
}

fn decode<T: for<'de> Deserialize<'de>>(row: serde_json::Value) -> Result<T, Fail> {
    serde_json::from_value(row).map_err(|e| BadRecord::Fields(e).into())
}

/// A task's id from its record key, `[project, number]`.
fn task_id(key: (String, u32)) -> Result<TaskId, Fail> {
    let (project, number) = key;
    Ok(TaskId {
        project: ProjectKey::new(project).map_err(|_| BadRecord::Key("task"))?,
        number: TaskNumber::new(NonZeroU32::new(number).ok_or(BadRecord::Key("task"))?),
    })
}

/// A project that must exist: [`Missing::Project`] otherwise, never an empty answer.
async fn known_project(tx: &Tx, key: &ProjectKey) -> Result<(), Fail> {
    let mut res = tx
        .run(Stmt::new(EXISTS).bind(ID, project_record(key)))
        .await?;
    let found: Vec<RecordId> = res.take(0)?;
    if found.is_empty() {
        return Err(not_found(Missing::Project(key.clone())));
    }
    Ok(())
}

/// A task that must exist: [`Missing::Task`] otherwise.
async fn known_task(tx: &Tx, id: &TaskId) -> Result<(), Fail> {
    let mut res = tx.run(Stmt::new(EXISTS).bind(ID, task_record(id))).await?;
    let found: Vec<RecordId> = res.take(0)?;
    if found.is_empty() {
        return Err(not_found(Missing::Task(id.clone())));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------------------------

/// A task record as stored, with the facts `ready` reads beside it.
#[derive(Debug, Deserialize)]
struct TaskRow {
    key: (String, u32),
    title: Title,
    body: String,
    kind: TaskKind,
    priority: Priority,
    status: Status,
    labels: BTreeSet<String>,
    acceptance: Vec<String>,
    files: Vec<String>,
    claim: Option<Claim>,
    last_claim: Option<LastClaim>,
    claim_epoch: ClaimEpoch,
    blocked: Option<Blocked>,
    defer_until: Option<Timestamp>,
    outcome: Option<Outcome>,
    report: Option<String>,
    rev: Revision,
    created_at: Timestamp,
    updated_at: Timestamp,
    /// The statuses of the tasks that block this one (only `ready`'s query reads them).
    #[serde(default)]
    blocker_statuses: Vec<Status>,
    /// The deferral of this task's parent: at most one parent, so at most one entry.
    #[serde(default)]
    parent_defer: Vec<Option<Timestamp>>,
}

/// A task and what `ready` needs to judge it.
struct Candidate {
    task: Task,
    blocker_statuses: Vec<Status>,
    parent_defer_until: Option<Timestamp>,
}

impl TaskRow {
    /// The task, checked as `muster_core`'s wire form checks it: status and claim, blocked
    /// reason and outcome agree, and the epochs are sound.
    fn into_candidate(self) -> Result<Candidate, Fail> {
        use InvariantViolation::{StatusAndBlocked, StatusAndClaim, StatusAndOutcome};
        let id = task_id(self.key)?;
        if self.status.holds_claim() != self.claim.is_some() {
            return Err(StatusAndClaim.into());
        }
        if (self.status == Status::Blocked) != self.blocked.is_some() {
            return Err(StatusAndBlocked.into());
        }
        let closed = self.status == Status::Closed;
        if closed != self.outcome.is_some() || (!closed && self.report.is_some()) {
            return Err(StatusAndOutcome.into());
        }
        let state = match (self.status, self.claim, self.blocked, self.outcome) {
            (Status::InProgress, Some(claim), _, _) => TaskState::InProgress(claim),
            (Status::Blocked, _, Some(blocked), _) => TaskState::Blocked(blocked),
            (Status::Closed, _, _, Some(outcome)) => TaskState::Closed(Closure {
                outcome,
                report: self.report,
            }),
            (Status::Open, ..) => TaskState::Open,
            _ => return Err(StatusAndClaim.into()),
        };
        let task = Task::new(TaskParts {
            id,
            title: self.title,
            body: self.body,
            kind: self.kind,
            priority: self.priority,
            state,
            labels: self.labels,
            acceptance: self.acceptance,
            files: self.files,
            last_claim: self.last_claim,
            claim_epoch: self.claim_epoch,
            defer_until: self.defer_until,
            rev: self.rev,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })?;
        Ok(Candidate {
            task,
            blocker_statuses: self.blocker_statuses,
            parent_defer_until: self.parent_defer.into_iter().flatten().next(),
        })
    }
}

fn task_from(row: serde_json::Value) -> Result<Task, Fail> {
    Ok(decode::<TaskRow>(row)?.into_candidate()?.task)
}

/// [`crate::Store::ready`]: the tasks `muster_core::assess` calls ready at `now`, by priority,
/// then age, then id, at most `limit`. Candidates are read a page at a time, in that order,
/// until the limit is full, all inside one snapshot.
pub(crate) async fn ready(
    store: &SurrealStore,
    query: &ReadyQuery,
    now: Timestamp,
) -> StoreResult<Vec<Task>> {
    let labels: Vec<String> = query.labels.iter().cloned().collect();
    let labels = &labels;
    let project = query.project.as_ref();
    let limit = usize::try_from(query.limit.get()).unwrap_or(usize::MAX);
    store
        .read(|tx| async move {
            let result = async {
                if let Some(project) = project {
                    known_project(&tx, project).await?;
                }
                let mut found = Vec::new();
                let mut start = 0_i64;
                loop {
                    let stmt = match project {
                        Some(project) => {
                            Stmt::new(READY_IN_PROJECT).bind(PROJECT, project_record(project))
                        }
                        None => Stmt::new(READY_EVERYWHERE),
                    }
                    .bind(LABELS, labels.clone())
                    .bind(PAGE, READY_PAGE)
                    .bind(START, start);
                    let mut res = tx.run(stmt).await?;
                    let page = rows(&mut res, 0)?;
                    let full = i64::try_from(page.len()).is_ok_and(|n| n >= READY_PAGE);
                    for row in page {
                        let key = row["key"].to_string();
                        let c = match decode::<TaskRow>(row)?.into_candidate() {
                            Ok(c) => c,
                            // `assess` never hands out a record that breaks an invariant
                            // (`NotReady::Inconsistent`): it is reported, and the rest of
                            // the list stands, so one bad record can't hide all the work.
                            Err(Fail::Store(StoreError::Invariant(violation))) => {
                                tracing::error!(%key, %violation, "a task record breaks an invariant; not ready");
                                continue;
                            }
                            Err(e) => return Err(e),
                        };
                        let facts = ReadinessFacts {
                            status: c.task.status(),
                            kind: c.task.kind,
                            claim: c.task.claim(),
                            blocker_statuses: &c.blocker_statuses,
                            defer_until: c.task.defer_until,
                            parent_defer_until: c.parent_defer_until,
                            now,
                        };
                        if matches!(assess(&facts), Readiness::Ready(_)) {
                            found.push(c.task);
                            if found.len() >= limit {
                                return Ok(found);
                            }
                        }
                    }
                    if !full {
                        return Ok(found);
                    }
                    start += READY_PAGE;
                }
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::task`].
pub(crate) async fn task(store: &SurrealStore, id: &TaskId) -> StoreResult<Task> {
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(TASK).bind(ID, task_record(id))).await?;
                let row = rows(&mut res, 0)?
                    .into_iter()
                    .next()
                    .ok_or_else(|| not_found(Missing::Task(id.clone())))?;
                task_from(row)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::tasks`]: the tasks a filter keeps, in id order.
pub(crate) async fn tasks(store: &SurrealStore, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
    let statuses: Vec<String> = filter.statuses.iter().map(ToString::to_string).collect();
    let labels: Vec<String> = filter.labels.iter().cloned().collect();
    let claimed_by: Option<String> = filter.claimed_by.as_ref().map(ToString::to_string);
    let (statuses, labels, claimed_by) = (&statuses, &labels, &claimed_by);
    let project = filter.project.as_ref();
    store
        .read(|tx| async move {
            let result = async {
                let stmt = match project {
                    Some(project) => {
                        known_project(&tx, project).await?;
                        Stmt::new(TASKS_IN_PROJECT).bind(PROJECT, project_record(project))
                    }
                    None => Stmt::new(TASKS_EVERYWHERE),
                }
                .bind(STATUSES, statuses.clone())
                .bind(LABELS, labels.clone())
                .bind(CLAIMED_BY, claimed_by.clone());
                let mut res = tx.run(stmt).await?;
                rows(&mut res, 0)?.into_iter().map(task_from).collect()
            }
            .await;
            (tx, result)
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// Links, notes, events
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct EdgeRow {
    from_key: (String, u32),
    to_key: (String, u32),
}

/// [`crate::Store::links`]: the edges with an end within `depth` hops of the task, each once,
/// in order of kind, then `from`, then `to`. One hop reads the edges touching the tasks the
/// last hop reached; the walk stops when a hop reaches nothing new.
pub(crate) async fn links(
    store: &SurrealStore,
    id: &TaskId,
    depth: NonZeroU32,
) -> StoreResult<Vec<Link>> {
    store
        .read(|tx| async move {
            let result = async {
                known_task(&tx, id).await?;
                let mut seen = BTreeSet::from([id.clone()]);
                let mut frontier = vec![id.clone()];
                let mut found: BTreeSet<(LinkKind, TaskId, TaskId)> = BTreeSet::new();
                for _ in 0..depth.get() {
                    let ids: Vec<RecordId> = frontier.iter().map(task_record).collect();
                    let mut next = Vec::new();
                    for (kind, sql) in [
                        (LinkKind::Blocks, BLOCKS_AT),
                        (LinkKind::ParentOf, PARENT_OF_AT),
                        (LinkKind::RelatesTo, RELATES_TO_AT),
                        (LinkKind::Duplicates, DUPLICATES_AT),
                    ] {
                        let mut res = tx.run(Stmt::new(sql).bind(IDS, ids.clone())).await?;
                        let edges = rows(&mut res, 0)?.into_iter().chain(rows(&mut res, 1)?);
                        for row in edges {
                            let edge: EdgeRow = decode(row)?;
                            let (from, to) = (task_id(edge.from_key)?, task_id(edge.to_key)?);
                            for end in [&from, &to] {
                                if seen.insert(end.clone()) {
                                    next.push(end.clone());
                                }
                            }
                            found.insert((kind, from, to));
                        }
                    }
                    if next.is_empty() {
                        break;
                    }
                    frontier = next;
                }
                found
                    .into_iter()
                    .map(|(kind, from, to)| {
                        Link::new(kind, from, to).map_err(|_| Fail::from(BadRecord::Key("link")))
                    })
                    .collect()
            }
            .await;
            (tx, result)
        })
        .await
}

#[derive(Debug, Deserialize)]
struct NoteRow {
    author: AgentId,
    kind: NoteKind,
    body: String,
    created_at: Timestamp,
}

/// [`crate::Store::notes`]: a task's notes, oldest first.
pub(crate) async fn notes(store: &SurrealStore, id: &TaskId) -> StoreResult<Vec<Note>> {
    store
        .read(|tx| async move {
            let result = async {
                known_task(&tx, id).await?;
                let mut res = tx.run(Stmt::new(NOTES).bind(ID, task_record(id))).await?;
                rows(&mut res, 0)?
                    .into_iter()
                    .map(|row| {
                        let n: NoteRow = decode(row)?;
                        Ok(Note {
                            task: id.clone(),
                            author: n.author,
                            kind: n.kind,
                            body: n.body,
                            created_at: n.created_at,
                        })
                    })
                    .collect()
            }
            .await;
            (tx, result)
        })
        .await
}

#[derive(Debug, Deserialize)]
struct EventRow {
    key: String,
    task_rev: Option<Revision>,
    task_seq: Option<u16>,
    actor: String,
    verb: EventVerb,
    before: Option<serde_json::Value>,
    after: Option<serde_json::Value>,
    at: Timestamp,
}

/// Who an event's `actor` names: an agent, or `musterd` itself.
fn actor(name: &str) -> Result<Actor, BadRecord> {
    match name {
        "reaper" => Ok(Actor::System(SystemActor::Reaper)),
        "admin" => Ok(Actor::System(SystemActor::Admin)),
        _ => name
            .parse::<AgentId>()
            .map(Actor::Agent)
            .map_err(|_| BadRecord::Actor),
    }
}

/// [`crate::Store::events`]: a task's events in commit order, `ORDER BY task_rev, task_seq`
/// through the `event_task` index.
pub(crate) async fn events(store: &SurrealStore, id: &TaskId) -> StoreResult<Vec<HistoryEntry>> {
    store
        .read(|tx| async move {
            let result = async {
                known_task(&tx, id).await?;
                let mut res = tx.run(Stmt::new(EVENTS).bind(ID, task_record(id))).await?;
                rows(&mut res, 0)?
                    .into_iter()
                    .map(|row| {
                        let e: EventRow = decode(row)?;
                        // The schema's rule: a place exactly when there is a task, and
                        // these rows were selected by their task.
                        let (Some(task_rev), Some(seq)) = (e.task_rev, e.task_seq) else {
                            return Err(BadRecord::Place.into());
                        };
                        Ok(HistoryEntry {
                            id: EventId::new(e.key).map_err(|_| BadRecord::Key("event"))?,
                            task: Some(EventTask {
                                id: id.clone(),
                                position: HistoryPosition { task_rev, seq },
                            }),
                            actor: actor(&e.actor)?,
                            verb: e.verb,
                            before: e.before,
                            after: e.after,
                            at: e.at,
                        })
                    })
                    .collect()
            }
            .await;
            (tx, result)
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------------------------

/// [`crate::Store::status`]: the server's version and the newest `schema_migration` record
/// (as [`crate::migrate::applied`] reads them), in one read-only transaction.
pub(crate) async fn status(store: &SurrealStore) -> StoreResult<DatabaseStatus> {
    store
        .read(|tx| async move {
            let result = async {
                let surrealdb_version = tx.server_version().await?;
                let mut res = tx.run(Stmt::new(SCHEMA_VERSION)).await?;
                let newest: Option<i64> = res.take(0)?;
                let schema_version = newest
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or(BadRecord::NoMigration)?;
                Ok(DatabaseStatus {
                    surrealdb_version,
                    schema_version: SchemaVersion(schema_version),
                })
            }
            .await;
            (tx, result)
        })
        .await
}
