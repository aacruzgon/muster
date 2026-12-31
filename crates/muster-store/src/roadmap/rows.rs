//! How a plan's reads get a task and its links. No statement here has an order, a filter or a
//! condition where it needn't: SurrealDB 4.0.1 then keeps it compiled between calls, and a plan
//! is put in order in memory anyway.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{
    BlockedOn, DisplayStatus, InvariantViolation, Link, LinkKind, Outcome, PlanTask, Priority,
    ProjectKey, Rank, Revision, Status, TaskId, TaskKind, TaskNumber, Title,
};
use serde::Deserialize;
use serde_json::Value as Json;

use crate::read::{BadRecord, EdgeRow, decode, linked_task, page_of, records, rows, task_id};
use crate::surreal::{Fail, Param, Stmt, Tx};
use crate::{Missing, StoreError};

const IDS: Param = Param::new("ids");
const PAGE: Param = Param::new("page");

/// What a plan needs of a task that isn't judged: nothing here can be large.
const TASKS: &str = "SELECT record::id(id) AS key, title, kind, priority, status, outcome, rank, \
    created_at, updated_at, defer_until, serves.task AS serves, blocked.on AS blocked_on, rev \
    FROM $ids";

/// The projects' roots. A project is one of a few, and its record is small.
const ROOTS: &str = "SELECT record::id(id) AS key, next_number, roadmap FROM project";

/// Enrols each task of `$ids` in the commit's conflict check, as a write of it would
/// (docs/concurrency.md, "Why the walk's locks are enough").
const LOCK: &str = "FOR $reached IN $ids { SELECT VALUE id FROM $reached FOR UPDATE; }";

/// How many tasks one statement reads, or reads the links of.
const AT_ONCE: usize = 4096;

/// The links of `$ids` of one kind, one way.
#[derive(Debug, Clone, Copy)]
pub(super) enum Edges {
    /// What each is under.
    Above,
    /// What is directly under each.
    Under,
    /// What blocks each.
    BlockedBy,
    /// What each blocks.
    Blocks,
    RelatedFrom,
    RelatedTo,
    DuplicatedBy,
    Duplicates,
}

macro_rules! edges {
    ($path:literal) => {
        concat!(
            "SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids",
            $path,
            " LIMIT $page"
        )
    };
}

impl Edges {
    const fn sql(self) -> &'static str {
        match self {
            Self::Above => edges!("<-parent_of"),
            Self::Under => edges!("->parent_of"),
            Self::BlockedBy => edges!("<-blocks"),
            Self::Blocks => edges!("->blocks"),
            Self::RelatedFrom => edges!("<-relates_to"),
            Self::RelatedTo => edges!("->relates_to"),
            Self::DuplicatedBy => edges!("<-duplicates"),
            Self::Duplicates => edges!("->duplicates"),
        }
    }

    pub(super) const fn kind(self) -> LinkKind {
        match self {
            Self::Above | Self::Under => LinkKind::ParentOf,
            Self::BlockedBy | Self::Blocks => LinkKind::Blocks,
            Self::RelatedFrom | Self::RelatedTo => LinkKind::RelatesTo,
            Self::DuplicatedBy | Self::Duplicates => LinkKind::Duplicates,
        }
    }
}

/// `ids` in the parts one statement each reads.
pub(super) fn parts(ids: &BTreeSet<TaskId>) -> impl Iterator<Item = BTreeSet<TaskId>> {
    let ids: Vec<&TaskId> = ids.iter().collect();
    let parts: Vec<_> = ids
        .chunks(AT_ONCE)
        .map(|some| some.iter().copied().cloned().collect())
        .collect();
    parts.into_iter()
}

/// The links of `ids`, at most [`AT_ONCE`] tasks, as from and to: the first `limit` found.
pub(super) async fn some_edges(
    tx: &Tx,
    edges: Edges,
    ids: &BTreeSet<TaskId>,
    limit: usize,
) -> Result<Vec<(TaskId, TaskId)>, Fail> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let stmt = Stmt::new(edges.sql())
        .bind(IDS, records(ids))
        .bind(PAGE, page_of(limit));
    let found = rows(&mut tx.run(stmt).await?, 0)?;
    found
        .into_iter()
        .map(|row| {
            let row: EdgeRow = decode(row)?;
            Ok((task_id(row.from_key)?, task_id(row.to_key)?))
        })
        .collect()
}

/// Every link of `ids`, for a change, which can't be decided on some of them.
pub(super) async fn all_edges(
    tx: &Tx,
    edges: Edges,
    ids: &BTreeSet<TaskId>,
) -> Result<Vec<(TaskId, TaskId)>, Fail> {
    let mut found = Vec::new();
    // The largest `LIMIT` 4.0.1 takes.
    let every = usize::try_from(u32::MAX).unwrap_or(usize::MAX);
    for some in parts(ids) {
        found.extend(some_edges(tx, edges, &some, every).await?);
    }
    Ok(found)
}

pub(super) fn link(edges: Edges, from: TaskId, to: TaskId) -> Result<Link, Fail> {
    Link::new(edges.kind(), from, to).map_err(|_| BadRecord::Key("link").into())
}

/// Locks `ids` for the rest of the transaction.
pub(super) async fn lock(tx: &Tx, ids: &BTreeSet<TaskId>) -> Result<(), Fail> {
    if !ids.is_empty() {
        tx.run(Stmt::new(LOCK).bind(IDS, records(ids))).await?;
    }
    Ok(())
}

/// A row of [`TASKS`].
#[derive(Debug, Deserialize)]
struct Row {
    key: (String, u32),
    title: Title,
    kind: TaskKind,
    priority: Priority,
    status: Status,
    outcome: Option<Outcome>,
    rank: Option<Rank>,
    created_at: Timestamp,
    updated_at: Timestamp,
    defer_until: Option<Timestamp>,
    serves: Option<String>,
    blocked_on: Option<BlockedOn>,
    rev: Revision,
}

/// The tasks of `ids` that exist, under nothing yet, each with its revision. Without what is said
/// only of open work (a holder, a run, a question), which no closed task has, and with a display
/// status that says no more than the status does: an open one's is `waiting`, whatever it is.
pub(super) async fn tasks(
    tx: &Tx,
    ids: &BTreeSet<TaskId>,
) -> Result<Vec<(PlanTask, Revision)>, Fail> {
    let mut found = Vec::new();
    for some in parts(ids) {
        let stmt = Stmt::new(TASKS).bind(IDS, records(&some));
        for row in rows(&mut tx.run(stmt).await?, 0)? {
            found.push(plan_task(decode(row)?)?);
        }
    }
    Ok(found)
}

fn plan_task(row: Row) -> Result<(PlanTask, Revision), Fail> {
    if (row.status == Status::Closed) != row.outcome.is_some() {
        return Err(InvariantViolation::StatusAndOutcome.into());
    }
    let serves = row.serves.as_deref().map(|link| {
        let id = linked_task(link);
        id.ok_or(BadRecord::Key("serves.task"))
    });
    let task = PlanTask {
        id: task_id(row.key)?,
        title: row.title,
        kind: row.kind,
        priority: row.priority,
        created_at: row.created_at,
        updated_at: row.updated_at,
        parent: None,
        rank: row.rank,
        serves: serves.transpose()?,
        display: match (row.status, row.blocked_on) {
            (Status::Closed, _) => DisplayStatus::Closed,
            (Status::InProgress, _) => DisplayStatus::Claimed,
            (Status::Blocked, Some(BlockedOn::Person)) => DisplayStatus::OnPerson,
            (Status::Blocked, _) => DisplayStatus::Blocked,
            (Status::Open, _) => DisplayStatus::Waiting,
        },
        outcome: row.outcome,
        defer_until: row.defer_until,
        acceptance: Vec::new(),
        holder: None,
        blocked_on: row.blocked_on,
        run: None,
        asks_person: 0,
    };
    Ok((task, row.rev))
}

/// The roots of every project's roadmap.
pub(super) struct Roots {
    /// The project's own.
    pub(super) own: Option<TaskId>,
    /// The others'.
    pub(super) others: BTreeSet<TaskId>,
    /// The id the project's next task gets.
    pub(super) next: TaskId,
}

/// The roots, for `project`, which must exist.
pub(super) async fn roots(tx: &Tx, project: &ProjectKey) -> Result<Roots, Fail> {
    #[derive(Deserialize)]
    struct Row {
        key: String,
        next_number: TaskNumber,
        roadmap: Option<String>,
    }
    let mut found: BTreeMap<String, (TaskNumber, Option<TaskId>)> = BTreeMap::new();
    for row in rows(&mut tx.run(Stmt::new(ROOTS)).await?, 0)? {
        let row: Row = decode(row)?;
        let root = row.roadmap.as_deref().map(|link| {
            let id = linked_task(link);
            id.ok_or(BadRecord::Key("project.roadmap"))
        });
        found.insert(row.key, (row.next_number, root.transpose()?));
    }
    let missing = || StoreError::NotFound(Missing::Project(project.clone()));
    let (number, own) = found.remove(project.as_str()).ok_or_else(missing)?;
    Ok(Roots {
        own,
        others: found.into_values().filter_map(|(_, root)| root).collect(),
        next: TaskId {
            project: project.clone(),
            number,
        },
    })
}

/// The rows a statement gives, each with its task's key, by task.
pub(super) async fn by_task(tx: &Tx, stmt: Stmt) -> Result<BTreeMap<TaskId, Json>, Fail> {
    let found = rows(&mut tx.run(stmt).await?, 0)?;
    found
        .into_iter()
        .map(|row| Ok((task_id(decode(row["key"].clone())?)?, row)))
        .collect()
}
