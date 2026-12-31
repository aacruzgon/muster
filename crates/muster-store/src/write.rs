//! Creates, edits and links: numbering from `project.next_number` in one query with the
//! `CREATE`, the cycle check, and both ends' `rev`. Roadmap task **S3**.
//!
//! Every write goes through [`SurrealStore::write_once`], which stores the idempotency record
//! with it, and every one follows the trait's rules for the SurrealDB implementation
//! ([`crate::Store`]):
//!
//! - **Numbering.** A create reads the project's `next_number`, issues it, increments it and
//!   creates the task in **one query** ([`NUMBER_AND_CREATE`]), so a failed create leaves the
//!   counter as it was (P0.1), and two creates in one project both write the project record,
//!   so one conflicts and retries. The id is `task:[project, int]`, always an `int`, and the
//!   task is written with `CREATE`, which refuses an id that exists; nothing here deletes or
//!   upserts a task.
//! - **Links.** A `blocks` or `parent_of` edge that would close a cycle is refused: before
//!   relating `from->to`, the store walks the edges of that kind from `to`, one hop per query,
//!   and refuses if it reaches `from`. The walk reads each task it reaches `FOR UPDATE`, so a
//!   link conflicts with any that committed an edge out of one of them since it began, and its
//!   retry's walk sees that edge (docs/concurrency.md, "Write skew"; P0.5's racing links). Every
//!   link and unlink bumps `rev` on both ends, and writes one event about each, `from`'s first.
//! - **Events.** Each write records its events with the task's new `rev` as `task_rev` and
//!   `task_seq` counting that commit's events about the task from 0 ([`Commit`]). A task's `rev`
//!   moves once per commit, however many times the commit touches it.
//!
//! The inputs are already `muster-core`'s validated types, so nothing is checked again here.

use std::collections::{BTreeMap, BTreeSet};

use muster_core::{
    AgentId, EventVerb, Link, LinkKind, Outcome, ParentChange, Rank, Revision, RoadmapError,
    Serves, Status, Task, TaskId, TaskNumber, decide_edit,
};
use serde_json::{Map, Value as Json, json};
use surrealdb::types::{Array, Datetime, Object, RecordId, SurrealValue, Value};

use crate::commit::Place;
use crate::read::{stored_task, task_id};
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, to_datetime};
use crate::{
    EditGuard, Missing, NewTask, Respond, StoreError, StoreResult, TaskPatch, WriteContext, Written,
};

const TASK: Param = Param::new("task");
const PROJECT: Param = Param::new("project");
const KEY: Param = Param::new("key");
const FROM_TASK: Param = Param::new("from_task");
const TO_TASK: Param = Param::new("to_task");
const ROWS: Param = Param::new("rows");
const FRONTIER: Param = Param::new("frontier");
const TITLE: Param = Param::new("title");
const BODY: Param = Param::new("body");
const KIND: Param = Param::new("kind");
const PRIORITY: Param = Param::new("priority");
const LABELS: Param = Param::new("labels");
const ACCEPTANCE: Param = Param::new("acceptance");
const FILES: Param = Param::new("files");
const TASK_REV: Param = Param::new("task_rev");
const TASK_SEQ: Param = Param::new("task_seq");
const ACTOR: Param = Param::new("actor");
const MACHINE: Param = Param::new("machine");
const VERB: Param = Param::new("verb");
const BEFORE_FIELDS: Param = Param::new("before_fields");
const AFTER_FIELDS: Param = Param::new("after_fields");
const AT: Param = Param::new("at");
const SERVES: Param = Param::new("serves");
const CREATED_BY: Param = Param::new("created_by");

/// The create's one query: the project's counter is read, issued and incremented, and the task
/// created under the number issued, the value **before** the increment. Sent as one request,
/// so the increment never outlives a failed `CREATE` (P0.1 saw `next_number` stick at 2 when
/// the two were separate statements). `<int>` keeps the number an `int`, never a `u32` or a
/// float: `['uwb', 1u32]` is another record than `['uwb', 1]` (docs/data-model.md). Its third
/// result is the number.
const NUMBER_AND_CREATE: &str = "\
    LET $n = (UPDATE ONLY $project SET next_number += 1 RETURN BEFORE).next_number; \
    CREATE ONLY type::record('task', [$key, <int> $n]) SET project = $project, \
        title = $title, body = $body, kind = $kind, priority = $priority, labels = $labels, \
        acceptance = $acceptance, files = $files, serves = $serves, \
        created_by = $created_by RETURN NONE; \
    RETURN $n;";

/// The project whose roadmap's root a task is. There are few projects, so it reads them all.
const ROOT_OF: &str = "SELECT VALUE id FROM project WHERE roadmap = $task LIMIT 1";

/// [`crate::Store::create_task`]: numbers the task from its project, creates it, records a
/// `created` event, then adds its `blocks` and `parent` edges by [`crate::Store::link`]'s
/// rules, all in one commit.
pub(crate) async fn create_task(
    store: &SurrealStore,
    ctx: &WriteContext,
    task: NewTask,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    let task = &task;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = create(&tx, ctx, task).await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::edit_task`]: decided by [`muster_core::decide_edit`]; writes the patched
/// fields and an `edited` event whose `before` and `after` hold the fields the patch names.
pub(crate) async fn edit_task(
    store: &SurrealStore,
    ctx: &WriteContext,
    id: &TaskId,
    patch: TaskPatch,
    guard: EditGuard,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    let patch = &patch;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = edit(&tx, ctx, id, patch, guard).await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::link`].
pub(crate) async fn link(
    store: &SurrealStore,
    ctx: &WriteContext,
    link: Link,
    respond: Respond<'_, Link>,
) -> StoreResult<Written<Link>> {
    let link = &link;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let mut commit = Commit::new(ctx)?;
                add_link(&tx, &mut commit, link).await?;
                if link.kind() == LinkKind::ParentOf {
                    let change = ParentChange::Linked(link.from());
                    commit.placed(&tx, link.to(), change).await?;
                }
                Ok(link.clone())
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::unlink`].
pub(crate) async fn unlink(
    store: &SurrealStore,
    ctx: &WriteContext,
    link: Link,
    respond: Respond<'_, ()>,
) -> StoreResult<Written<()>> {
    let link = &link;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let mut commit = Commit::new(ctx)?;
                remove_link(&tx, &mut commit, link).await
            }
            .await;
            (tx, result)
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// The writes
// ---------------------------------------------------------------------------------------------

async fn create(tx: &Tx, ctx: &WriteContext, new: &NewTask) -> Result<Task, Fail> {
    let (id, _) = create_with_links(tx, ctx, new).await?;
    load(tx, &id).await?.ok_or_else(|| not_found(&id))
}

/// Creates the task, its `created` event and its links, and returns its id with the commit so
/// far, for what else the same commit writes about it.
pub(crate) async fn create_with_links<'c>(
    tx: &Tx,
    ctx: &'c WriteContext,
    new: &NewTask,
) -> Result<(TaskId, Commit<'c>), Fail> {
    let project = project_record(&new.project);
    let mut res = tx
        .run(Stmt::new("SELECT VALUE id FROM ONLY $project").bind(PROJECT, project.clone()))
        .await?;
    let found: Option<RecordId> = res.take(0)?;
    if found.is_none() {
        return Err(StoreError::NotFound(Missing::Project(new.project.clone())).into());
    }
    let id = insert(tx, new, None, Some(&ctx.agent)).await?;

    let mut commit = Commit::new(ctx)?;
    commit.created(&id);
    commit
        .event(tx, &id, EventVerb::Created, None, Some(created_json(new)))
        .await?;
    for to in &new.blocks {
        let link = Link::new(LinkKind::Blocks, id.clone(), to.clone()).map_err(StoreError::from)?;
        add_link(tx, &mut commit, &link).await?;
    }
    if let Some(parent) = &new.parent {
        let link =
            Link::new(LinkKind::ParentOf, parent.clone(), id.clone()).map_err(StoreError::from)?;
        add_link(tx, &mut commit, &link).await?;
        let change = ParentChange::Created(parent);
        commit.placed(tx, &id, change).await?;
    }
    Ok((id, commit))
}

/// `serves` as the schema's object, whose task is a record.
pub(crate) fn serves_value(serves: &Serves) -> Value {
    let mut o = Object::new();
    o.insert("task", task_record(&serves.task));
    o.insert("step", serves.step.clone());
    o.insert("round", i64::from(serves.round));
    Value::Object(o)
}

/// Numbers the task from its project and creates it as `by`, serving `serves` if a run spawned
/// it.
pub(crate) async fn insert(
    tx: &Tx,
    new: &NewTask,
    serves: Option<&Serves>,
    by: Option<&AgentId>,
) -> Result<TaskId, Fail> {
    let serves = serves.map_or(Value::None, serves_value);
    let by = by.map_or(Value::None, |agent| agent.to_string().into_value());
    let mut res = tx
        .run(
            Stmt::new(NUMBER_AND_CREATE)
                .bind(PROJECT, project_record(&new.project))
                .bind(KEY, new.project.as_str().to_owned())
                .bind(TITLE, new.title.as_str().to_owned())
                .bind(BODY, new.body.clone())
                .bind(KIND, wire(&new.kind)?)
                .bind(PRIORITY, new.priority.get())
                .bind(LABELS, new.labels.iter().cloned().collect::<Vec<_>>())
                .bind(ACCEPTANCE, new.acceptance.clone())
                .bind(FILES, new.files.clone())
                .bind(SERVES, serves)
                .bind(CREATED_BY, by),
        )
        .await?;
    let issued: Option<i64> = res.take(2)?;
    let number = issued
        .and_then(|n| u32::try_from(n).ok())
        .and_then(core::num::NonZeroU32::new)
        .map(TaskNumber::new)
        .ok_or(Fail::Store(StoreError::Unavailable(Box::new(
            WriteFailure::BadNumber(issued),
        ))))?;
    Ok(TaskId {
        project: new.project.clone(),
        number,
    })
}

/// A created task as its `created` event records it.
pub(crate) fn created_json(new: &NewTask) -> Json {
    json!({
        "status": Status::Open,
        "title": new.title,
        "kind": new.kind,
        "priority": new.priority,
        "labels": new.labels,
    })
}

async fn edit(
    tx: &Tx,
    ctx: &WriteContext,
    id: &TaskId,
    patch: &TaskPatch,
    guard: EditGuard,
) -> Result<Task, Fail> {
    let old = load(tx, id).await?.ok_or_else(|| not_found(id))?;
    decide_edit(&ctx.agent, guard, &old).map_err(StoreError::from)?;

    let mut parts = old.into_parts();
    let mut before = Map::new();
    let mut after = Map::new();
    if let Some(title) = &patch.title {
        before.insert("title".into(), json!(parts.title));
        after.insert("title".into(), json!(title));
        parts.title = title.clone();
    }
    if let Some(body) = &patch.body {
        before.insert("body".into(), json!(parts.body));
        after.insert("body".into(), json!(body));
        parts.body.clone_from(body);
    }
    if let Some(priority) = patch.priority {
        before.insert("priority".into(), json!(parts.priority));
        after.insert("priority".into(), json!(priority));
        parts.priority = priority;
    }
    if !patch.add_labels.is_empty() || !patch.remove_labels.is_empty() {
        before.insert("labels".into(), json!(parts.labels));
        parts.labels.extend(patch.add_labels.iter().cloned());
        for gone in &patch.remove_labels {
            parts.labels.remove(gone);
        }
        after.insert("labels".into(), json!(parts.labels));
    }
    if let Some(acceptance) = &patch.acceptance {
        before.insert("acceptance".into(), json!(parts.acceptance));
        after.insert("acceptance".into(), json!(acceptance));
        parts.acceptance.clone_from(acceptance);
    }
    if let Some(files) = &patch.files {
        before.insert("files".into(), json!(parts.files));
        after.insert("files".into(), json!(files));
        parts.files.clone_from(files);
    }

    tx.run(
        Stmt::new(
            "UPDATE ONLY $task SET title = $title, body = $body, priority = $priority, \
             labels = $labels, acceptance = $acceptance, files = $files RETURN NONE",
        )
        .bind(TASK, task_record(id))
        .bind(TITLE, parts.title.as_str().to_owned())
        .bind(BODY, parts.body)
        .bind(PRIORITY, parts.priority.get())
        .bind(LABELS, parts.labels.into_iter().collect::<Vec<_>>())
        .bind(ACCEPTANCE, parts.acceptance)
        .bind(FILES, parts.files),
    )
    .await?;
    let mut commit = Commit::new(ctx)?;
    commit
        .event(
            tx,
            id,
            EventVerb::Edited,
            Some(Json::Object(before)),
            Some(Json::Object(after)),
        )
        .await?;
    load(tx, id).await?.ok_or_else(|| not_found(id))
}

/// Adds an edge by the rules of [`crate::Store::link`]: both ends exist, the edge doesn't, a
/// task gets one parent and a roadmap's root none, and a `blocks` or `parent_of` edge closes no
/// cycle. Naming a root writes the root's task, as this does, so the two conflict. Then it
/// relates them, bumps both ends' `rev`, and writes a `linked` event about each end, `from`'s
/// first.
pub(crate) async fn add_link(tx: &Tx, commit: &mut Commit<'_>, link: &Link) -> Result<(), Fail> {
    let edge = Edge::of(link.kind())?;
    let (from, to) = (task_record(link.from()), task_record(link.to()));
    exists(tx, link.from()).await?;
    exists(tx, link.to()).await?;
    if edge.find(tx, &from, &to).await? {
        return Err(StoreError::LinkExists.into());
    }
    // A task that this commit created is no root yet.
    if link.kind() == LinkKind::ParentOf && !commit.has_created(link.to()) {
        let mut res = tx.run(Stmt::new(ROOT_OF).bind(TASK, to.clone())).await?;
        let of: Vec<RecordId> = res.take(0)?;
        if !of.is_empty() && !crate::planted("root_of") {
            return Err(StoreError::from(RoadmapError::IsRoot(link.to().clone())).into());
        }
    }
    if link.kind() == LinkKind::ParentOf {
        let mut res = tx
            .run(
                Stmt::new("SELECT VALUE id FROM parent_of WHERE out = $to_task LIMIT 1")
                    .bind(TO_TASK, to.clone()),
            )
            .await?;
        let parents: Vec<RecordId> = res.take(0)?;
        if !parents.is_empty() {
            return Err(StoreError::SecondParent.into());
        }
    }
    if let Some(next) = edge.next
        && reaches(tx, next, &to, &from).await?
    {
        return Err(StoreError::Cycle.into());
    }
    edge.relate(tx, from, to).await?;
    let described = link_json(link);
    commit
        .event(
            tx,
            link.from(),
            EventVerb::Linked,
            None,
            Some(described.clone()),
        )
        .await?;
    commit
        .event(tx, link.to(), EventVerb::Linked, None, Some(described))
        .await
}

/// [`Edge::next`] over one table. 4.0.1's `FOR UPDATE` takes a record, never an array of them,
/// so the hop's tasks are locked one by one, in the one request.
macro_rules! next_hop {
    ($table:literal) => {
        concat!(
            "FOR $reached IN $frontier { SELECT VALUE id FROM $reached FOR UPDATE; }; \
             RETURN array::flatten($frontier->",
            $table,
            "->task);"
        )
    };
}

/// Check the target and walk even for an existing edge. Only the close needs these
/// checks: a plain link can make a loop. Return the new edge and the target's place
/// before the close's other writes, for the two linked events.
pub(crate) async fn ensure_duplicate(tx: &Tx, link: Link) -> Result<Option<(Link, Place)>, Fail> {
    let id = link.to();
    let target = load(tx, id).await?.ok_or_else(|| not_found(id))?;
    let from = task_record(link.from());
    let to = task_record(id);
    if target.state().closure().map(|c| c.outcome) == Some(Outcome::Duplicate) {
        let mut res = tx
            .run(Stmt::new("SELECT VALUE record::id(out) FROM $task->duplicates").bind(TASK, to))
            .await?;
        let keys: Vec<(String, u32)> = res.take(0)?;
        let Some(key) = keys.into_iter().min() else {
            return Err(StoreError::DuplicateTargetWithoutEdge(id.clone()).into());
        };
        return Err(StoreError::DuplicateTarget {
            target: id.clone(),
            original: task_id(key)?,
        }
        .into());
    }
    if reaches(tx, next_hop!("duplicates"), &to, &from).await? {
        return Err(StoreError::DuplicateCycle.into());
    }
    let edge = Edge::of(LinkKind::Duplicates)?;
    if edge.find(tx, &from, &to).await? {
        return Ok(None);
    }
    edge.relate(tx, from, to).await?;
    Ok(Some((link, Place::of(&target))))
}

/// The close may already have bumped the target, e.g. a dependant, or closed it
/// as a void round. Share that revision and continue its event sequence.
pub(crate) async fn record_duplicate_target(
    tx: &Tx,
    by: &crate::commit::Commit,
    link: &Link,
    mut place: Place,
) -> Result<(), Fail> {
    let task = task_record(&place.task);
    let mut res = tx
        .run(
            Stmt::new("UPDATE ONLY $task SET rev += 1 WHERE rev = $task_rev RETURN VALUE rev")
                .bind(TASK, task.clone())
                .bind(TASK_REV, place.rev),
        )
        .await?;
    if let Some(rev) = res.take::<Option<u32>>(0)? {
        place.rev = rev;
    } else {
        let mut res = tx
            .run(
                Stmt::new(
                    "SELECT VALUE rev FROM ONLY $task; \
                SELECT VALUE task_seq FROM event WHERE task = $task AND task_rev = $task.rev \
                ORDER BY task_seq DESC LIMIT 1",
                )
                .bind(TASK, task),
            )
            .await?;
        place.rev = res
            .take::<Option<u32>>(0)?
            .ok_or_else(|| not_found(&place.task))?;
        let seqs: Vec<u16> = res.take(1)?;
        if let Some(seq) = seqs.first() {
            place.seq = seq
                .checked_add(1)
                .ok_or(Fail::Store(StoreError::Unavailable(Box::new(
                    WriteFailure::EventPlaces,
                ))))?;
        }
    }
    by.event(
        tx,
        &mut place,
        EventVerb::Linked,
        None,
        Some(link_json(link)),
    )
    .await
}

/// Relates many pairs of one kind in one statement, for import, which has checked the
/// graph rules over them; the schema's unique indexes still hold.
pub(crate) async fn relate_all(tx: &Tx, kind: LinkKind, links: &[&Link]) -> Result<(), Fail> {
    if links.is_empty() {
        return Ok(());
    }
    let rows: Vec<Object> = links
        .iter()
        .map(|link| {
            let mut row = Object::new();
            row.insert("in", task_record(link.from()));
            row.insert("out", task_record(link.to()));
            row
        })
        .collect();
    tx.run(Stmt::new(Edge::of(kind)?.relate_all).bind(ROWS, rows))
        .await?;
    Ok(())
}

/// Removes an edge by the rules of [`crate::Store::unlink`]: both ends and the edge exist, and
/// it isn't the `duplicates` edge of a task closed as `duplicate`. Then it
/// deletes the edge, bumps both ends' `rev`, and writes an `unlinked` event about each end,
/// `from`'s first. A task taken out from under its parent loses its rank there, and has a
/// `placed` event. It can close no cycle, so it needs to conflict with no other link.
async fn remove_link(tx: &Tx, commit: &mut Commit<'_>, link: &Link) -> Result<(), Fail> {
    let edge = Edge::of(link.kind())?;
    let (from, to) = (task_record(link.from()), task_record(link.to()));
    let source = load(tx, link.from())
        .await?
        .ok_or_else(|| not_found(link.from()))?;
    exists(tx, link.to()).await?;
    if !edge.find(tx, &from, &to).await? {
        return Err(StoreError::NotFound(Missing::Link(link.clone())).into());
    }
    if link.kind() == LinkKind::Duplicates
        && source.state().closure().map(|c| c.outcome) == Some(Outcome::Duplicate)
    {
        return Err(StoreError::DuplicateEdgeKept.into());
    }
    tx.run(
        Stmt::new(edge.delete)
            .bind(FROM_TASK, from)
            .bind(TO_TASK, to.clone()),
    )
    .await?;
    let is_child = link.kind() == LinkKind::ParentOf;
    let rank: Option<Rank> = if is_child {
        let stmt = Stmt::new("SELECT VALUE rank FROM ONLY $task").bind(TASK, to);
        let rank: Option<String> = tx.run(stmt).await?.take(0)?;
        let rank = rank.map(Rank::new).transpose();
        rank.map_err(|e| StoreError::Unavailable(Box::new(e)))?
    } else {
        None
    };
    if rank.is_some() && !crate::planted("rank") {
        commit.take_rank(tx, link.to()).await?;
    }
    let described = link_json(link);
    commit
        .event(
            tx,
            link.from(),
            EventVerb::Unlinked,
            Some(described.clone()),
            None,
        )
        .await?;
    commit
        .event(tx, link.to(), EventVerb::Unlinked, Some(described), None)
        .await?;
    if is_child {
        let change = ParentChange::Unlinked(link.from(), rank.as_ref());
        commit.placed(tx, link.to(), change).await?;
    }
    Ok(())
}

/// Whether following edges of one kind (`next`, [`Edge::next`]) from `start` reaches `goal`:
/// a breadth-first walk, one query per hop, each task visited once.
///
/// `next` also reads each task of the hop `FOR UPDATE`, which enrols it in the commit's conflict
/// check as a write would, without writing it. That keeps two links from closing a cycle
/// together (docs/concurrency.md, "Write skew"): were this link the last to commit of a cycle's
/// edges, the first edge on the way from `start` that this walk couldn't see leaves a task it did
/// reach, and the link that added it wrote that task's `rev`.
#[expect(
    clippy::mutable_key_type,
    reason = "a task's `RecordId` holds only a string and an int; the interior mutability \
              clippy sees is a regex value's cache, which no task id has"
)]
async fn reaches(
    tx: &Tx,
    next: &'static str,
    start: &RecordId,
    goal: &RecordId,
) -> Result<bool, Fail> {
    let mut seen = BTreeSet::new();
    let mut frontier = vec![start.clone()];
    while !frontier.is_empty() {
        if frontier.contains(goal) {
            return Ok(true);
        }
        seen.extend(frontier.iter().cloned());
        let mut res = tx.run(Stmt::new(next).bind(FRONTIER, frontier)).await?;
        let found: Vec<RecordId> = res.take(1)?;
        let fresh: BTreeSet<RecordId> = found.into_iter().filter(|r| !seen.contains(r)).collect();
        frontier = fresh.into_iter().collect();
    }
    Ok(false)
}

// ---------------------------------------------------------------------------------------------
// Edges
// ---------------------------------------------------------------------------------------------

/// The queries for one edge table. SurrealQL takes a table name in `RELATE` and `FROM` as
/// text, not a parameter, so each kind has its own literals.
#[derive(Debug, Clone, Copy)]
struct Edge {
    /// The edge from `$from_task` to `$to_task`, if it exists.
    find: &'static str,
    /// Relates `$from_task` to `$to_task`.
    relate: &'static str,
    /// Relates each `{ in, out }` of `$rows`.
    relate_all: &'static str,
    /// Deletes the edge from `$from_task` to `$to_task`.
    delete: &'static str,
    /// For a kind that must stay acyclic, the tasks one hop on from each task in
    /// `$frontier`, which it locks ([`reaches`]). Its second result is the tasks.
    next: Option<&'static str>,
}

impl Edge {
    fn of(kind: LinkKind) -> Result<Self, Fail> {
        Ok(match kind {
            LinkKind::Blocks => Self {
                find: "SELECT VALUE id FROM blocks WHERE in = $from_task AND out = $to_task LIMIT 1",
                relate: "RELATE $from_task->blocks->$to_task RETURN NONE",
                relate_all: "INSERT RELATION INTO blocks $rows RETURN NONE",
                delete: "DELETE blocks WHERE in = $from_task AND out = $to_task RETURN NONE",
                next: Some(next_hop!("blocks")),
            },
            LinkKind::ParentOf => Self {
                find: "SELECT VALUE id FROM parent_of WHERE in = $from_task AND out = $to_task LIMIT 1",
                relate: "RELATE $from_task->parent_of->$to_task RETURN NONE",
                relate_all: "INSERT RELATION INTO parent_of $rows RETURN NONE",
                delete: "DELETE parent_of WHERE in = $from_task AND out = $to_task RETURN NONE",
                next: Some(next_hop!("parent_of")),
            },
            LinkKind::RelatesTo => Self {
                find: "SELECT VALUE id FROM relates_to WHERE in = $from_task AND out = $to_task LIMIT 1",
                relate: "RELATE $from_task->relates_to->$to_task RETURN NONE",
                relate_all: "INSERT RELATION INTO relates_to $rows RETURN NONE",
                delete: "DELETE relates_to WHERE in = $from_task AND out = $to_task RETURN NONE",
                next: None,
            },
            LinkKind::Duplicates => Self {
                find: "SELECT VALUE id FROM duplicates WHERE in = $from_task AND out = $to_task LIMIT 1",
                relate: "RELATE $from_task->duplicates->$to_task RETURN NONE",
                relate_all: "INSERT RELATION INTO duplicates $rows RETURN NONE",
                delete: "DELETE duplicates WHERE in = $from_task AND out = $to_task RETURN NONE",
                next: None,
            },
            // `LinkKind` is non_exhaustive: a kind with no table can't be written.
            _ => {
                return Err(
                    StoreError::Unavailable(Box::new(WriteFailure::NoEdgeTable(kind))).into(),
                );
            }
        })
    }

    async fn relate(self, tx: &Tx, from: RecordId, to: RecordId) -> Result<(), Fail> {
        tx.run(
            Stmt::new(self.relate)
                .bind(FROM_TASK, from)
                .bind(TO_TASK, to),
        )
        .await?;
        Ok(())
    }

    async fn find(self, tx: &Tx, from: &RecordId, to: &RecordId) -> Result<bool, Fail> {
        let mut res = tx
            .run(
                Stmt::new(self.find)
                    .bind(FROM_TASK, from.clone())
                    .bind(TO_TASK, to.clone()),
            )
            .await?;
        let found: Vec<RecordId> = res.take(0)?;
        Ok(!found.is_empty())
    }
}

/// An edge as its events describe it: `{ kind, from, to }`, the ids written `uwb-17`.
pub(crate) fn link_json(link: &Link) -> Json {
    json!({"kind": link.kind(), "from": link.from(), "to": link.to()})
}

// ---------------------------------------------------------------------------------------------
// One commit's revisions and events
// ---------------------------------------------------------------------------------------------

/// What one commit has done so far: which tasks it bumped, to which `rev`, and how many events
/// it recorded about each, so every event gets its place (`task_rev`, `task_seq`).
pub(crate) struct Commit<'c> {
    imported: bool,
    ctx: &'c WriteContext,
    at: Datetime,
    /// Each task this commit wrote, with its `rev` afterwards.
    revs: BTreeMap<TaskId, u32>,
    /// The next `task_seq` for each task.
    seqs: BTreeMap<TaskId, u16>,
}

impl<'c> Commit<'c> {
    fn new(ctx: &'c WriteContext) -> Result<Self, Fail> {
        Ok(Self {
            ctx,
            imported: false,
            at: to_datetime(ctx.now)?,
            revs: BTreeMap::new(),
            seqs: BTreeMap::new(),
        })
    }

    /// Continue the imported tasks' histories with any linked events.
    pub(crate) fn imported(
        ctx: &'c WriteContext,
        revs: BTreeMap<TaskId, u32>,
        seqs: BTreeMap<TaskId, u16>,
    ) -> Result<Self, Fail> {
        Ok(Self {
            ctx,
            at: to_datetime(ctx.now)?,
            revs,
            seqs,
            imported: true,
        })
    }

    /// Records that this commit created `id`, at its first revision.
    fn created(&mut self, id: &TaskId) {
        self.revs.insert(id.clone(), Revision::FIRST.get());
    }

    /// Where the commit's next event about `id`, a task it has written, goes.
    pub(crate) fn place(&self, id: &TaskId) -> Option<Place> {
        Some(Place {
            task: id.clone(),
            rev: *self.revs.get(id)?,
            seq: self.seqs.get(id).copied().unwrap_or(0),
        })
    }

    /// Whether this commit created `id`.
    fn has_created(&self, id: &TaskId) -> bool {
        // Any other task it wrote is past its first revision.
        !self.imported && self.revs.get(id) == Some(&Revision::FIRST.get())
    }

    /// Records what `create`, `link` or `unlink` did to a task's place, in the plan's words.
    async fn placed(&mut self, tx: &Tx, id: &TaskId, change: ParentChange<'_>) -> Result<(), Fail> {
        let (before, after) = change.event();
        self.event(tx, id, EventVerb::Placed, Some(before), Some(after))
            .await
    }

    /// Bumps `id`'s `rev`, once per commit, and returns it.
    async fn touch(&mut self, tx: &Tx, id: &TaskId) -> Result<u32, Fail> {
        self.bump(tx, id, "UPDATE ONLY $task SET rev += 1 RETURN VALUE rev")
            .await
    }

    /// Bumps `id`'s `rev`, which this commit hasn't, and clears its rank in the same statement.
    async fn take_rank(&mut self, tx: &Tx, id: &TaskId) -> Result<u32, Fail> {
        let sql = "UPDATE ONLY $task SET rev += 1, rank = NONE RETURN VALUE rev";
        self.bump(tx, id, sql).await
    }

    async fn bump(&mut self, tx: &Tx, id: &TaskId, sql: &'static str) -> Result<u32, Fail> {
        if let Some(rev) = self.revs.get(id) {
            return Ok(*rev);
        }
        let mut res = tx.run(Stmt::new(sql).bind(TASK, task_record(id))).await?;
        let rev: Option<u32> = res.take(0)?;
        let rev = rev.ok_or_else(|| not_found(id))?;
        self.revs.insert(id.clone(), rev);
        Ok(rev)
    }

    /// Records an event about `id`, bumping its `rev` first if this commit hasn't.
    async fn event(
        &mut self,
        tx: &Tx,
        id: &TaskId,
        verb: EventVerb,
        before: Option<Json>,
        after: Option<Json>,
    ) -> Result<(), Fail> {
        let mut after = after;
        if self.imported
            && let Some(fields) = &mut after
        {
            fields["imported"] = true.into();
        }
        let rev = self.touch(tx, id).await?;
        let next = self.seqs.entry(id.clone()).or_insert(0);
        let seq = *next;
        *next = seq
            .checked_add(1)
            .ok_or(Fail::Store(StoreError::Unavailable(Box::new(
                WriteFailure::EventPlaces,
            ))))?;
        tx.wrote_feed();
        tx.run(
            Stmt::new(
                "CREATE event SET task = $task, task_rev = $task_rev, task_seq = $task_seq, \
                 actor = $actor, machine = $machine, verb = $verb, before = $before_fields, \
                 after = $after_fields, at = $at RETURN NONE",
            )
            .bind(TASK, task_record(id))
            .bind(TASK_REV, rev)
            .bind(TASK_SEQ, seq)
            .bind(ACTOR, self.ctx.agent.to_string())
            .bind(MACHINE, self.ctx.agent.machine().to_string())
            .bind(VERB, wire(&verb)?)
            .bind(BEFORE_FIELDS, before)
            .bind(AFTER_FIELDS, after)
            .bind(AT, self.at),
        )
        .await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Records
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

/// `project:<key>`.
fn project_record(key: &muster_core::ProjectKey) -> RecordId {
    RecordId::new("project", key.as_str().to_owned())
}

fn not_found(id: &TaskId) -> Fail {
    Fail::Store(StoreError::NotFound(Missing::Task(id.clone())))
}

/// Refuses a task that doesn't exist.
pub(crate) async fn exists(tx: &Tx, id: &TaskId) -> Result<(), Fail> {
    let mut res = tx
        .run(Stmt::new("SELECT VALUE id FROM ONLY $task").bind(TASK, task_record(id)))
        .await?;
    let found: Option<RecordId> = res.take(0)?;
    found.map(drop).ok_or_else(|| not_found(id))
}

/// Reads a task in the write's transaction through the store's one task reader
/// ([`crate::read::stored_task`]): a row that doesn't decode is [`StoreError::Unavailable`],
/// one that breaks an invariant [`StoreError::Invariant`] (exit 9), as for every read.
async fn load(tx: &Tx, id: &TaskId) -> Result<Option<Task>, Fail> {
    let mut res = tx
        .run(
            Stmt::new("SELECT *, record::id(id) AS key FROM ONLY $task")
                .bind(TASK, task_record(id)),
        )
        .await?;
    let row: Option<Json> = res.take(0)?;
    row.map(|row| stored_task(row).map_err(Fail::from))
        .transpose()
}

/// A closed-set value (a kind, a verb) in its wire spelling, the one the schema's literal
/// types hold.
fn wire<T: serde::Serialize>(value: &T) -> Result<Json, Fail> {
    serde_json::to_value(value)
        .map_err(|e| Fail::Store(StoreError::Unavailable(Box::new(WriteFailure::Encode(e)))))
}

/// What can't happen unless the database or a type disagrees with the schema: the source of a
/// [`StoreError::Unavailable`], never a refusal of the request.
#[derive(Debug, thiserror::Error)]
enum WriteFailure {
    /// The create's query issued no number, or one that isn't a task number.
    #[error("the project counter issued {0:?}, not a task number")]
    BadNumber(Option<i64>),
    /// A commit recorded more events about one task than `task_seq` holds.
    #[error("a commit's events about one task outran task_seq")]
    EventPlaces,
    /// A link kind with no edge table.
    #[error("no edge table for {0}")]
    NoEdgeTable(LinkKind),
    /// A value that doesn't serialize.
    #[error("a value didn't encode")]
    Encode(#[source] serde_json::Error),
}
