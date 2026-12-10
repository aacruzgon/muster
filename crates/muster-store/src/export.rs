//! Export: every project, task, edge and note in one read-only snapshot (roadmap **B1**).
//!
//! Runs in [`SurrealStore::read`], one `BEGIN READ ONLY` transaction, so projects, tasks,
//! edges and notes come from one snapshot: a concurrent write can't leave a note or edge
//! without its task, or a task without its project. Every query orders by `id` at the end
//! (docs/data-model.md, "A range scan has no order").
//!
//! Records that fail to decode or break a core invariant fail the whole call, just as
//! [`crate::Store::tasks`] and [`crate::Store::projects`] do: an export never silently drops
//! broken data.

use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{AgentId, Link, LinkKind, Note, NoteKind, Task, TaskId};
use serde::Deserialize;

use crate::meta::projects_in;
use crate::read::{BadRecord, stored_task, task_id};
use crate::surreal::{Fail, Stmt, SurrealStore, Tx};
use crate::{ExportSnapshot, StoreResult};

const ALL_TASKS: &str = "SELECT *, record::id(id) AS key FROM task ORDER BY id";
const ALL_BLOCKS: &str =
    "SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM blocks ORDER BY id";
const ALL_PARENT_OF: &str =
    "SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM parent_of ORDER BY id";
const ALL_RELATES_TO: &str =
    "SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM relates_to ORDER BY id";
const ALL_DUPLICATES: &str =
    "SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM duplicates ORDER BY id";
const ALL_NOTES: &str =
    "SELECT *, record::id(task) AS task_key FROM note ORDER BY task, task_rev, task_seq, id";

#[derive(Debug, Deserialize)]
struct EdgeRow {
    from_key: (String, u32),
    to_key: (String, u32),
}

#[derive(Debug, Deserialize)]
struct ExportNoteRow {
    task_key: (String, u32),
    author: AgentId,
    kind: NoteKind,
    body: String,
    created_at: Timestamp,
}

fn decode<T: for<'de> Deserialize<'de>>(row: serde_json::Value) -> Result<T, Fail> {
    serde_json::from_value(row).map_err(|e| BadRecord::Fields(e).into())
}

async fn all_tasks(tx: &Tx) -> Result<Vec<Task>, Fail> {
    let mut res = tx.run(Stmt::new(ALL_TASKS)).await?;
    let rows: Vec<serde_json::Value> = res.take(0)?;
    rows.into_iter()
        .map(|row| stored_task(row).map_err(Fail::from))
        .collect()
}

async fn all_links(tx: &Tx) -> Result<Vec<Link>, Fail> {
    let mut found: BTreeSet<(LinkKind, TaskId, TaskId)> = BTreeSet::new();
    for (kind, sql) in [
        (LinkKind::Blocks, ALL_BLOCKS),
        (LinkKind::ParentOf, ALL_PARENT_OF),
        (LinkKind::RelatesTo, ALL_RELATES_TO),
        (LinkKind::Duplicates, ALL_DUPLICATES),
    ] {
        let mut res = tx.run(Stmt::new(sql)).await?;
        let rows: Vec<serde_json::Value> = res.take(0)?;
        for row in rows {
            let edge: EdgeRow = decode(row)?;
            let from = task_id(edge.from_key)?;
            let to = task_id(edge.to_key)?;
            found.insert((kind, from, to));
        }
    }
    found
        .into_iter()
        .map(|(kind, from, to)| {
            Link::new(kind, from, to).map_err(|_| Fail::from(BadRecord::Key("link")))
        })
        .collect()
}

async fn all_notes(tx: &Tx) -> Result<Vec<Note>, Fail> {
    let mut res = tx.run(Stmt::new(ALL_NOTES)).await?;
    let rows: Vec<serde_json::Value> = res.take(0)?;
    rows.into_iter()
        .map(|row| {
            let n: ExportNoteRow = decode(row)?;
            Ok(Note {
                task: task_id(n.task_key)?,
                author: n.author,
                kind: n.kind,
                body: n.body,
                created_at: n.created_at,
            })
        })
        .collect()
}

/// [`crate::Store::export`]: every project, task, edge and note in one read-only snapshot.
pub(crate) async fn export(store: &SurrealStore) -> StoreResult<ExportSnapshot> {
    store
        .read(|tx| async move {
            let result = async {
                let projects = projects_in(&tx).await?;
                let tasks = all_tasks(&tx).await?;
                let links = all_links(&tx).await?;
                let notes = all_notes(&tx).await?;
                Ok(ExportSnapshot {
                    projects,
                    tasks,
                    links,
                    notes,
                })
            }
            .await;
            (tx, result)
        })
        .await
}
