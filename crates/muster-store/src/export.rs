//! Export: every project, task, edge and note from one read-only snapshot, read and handed
//! out a page at a time (roadmap **B1**; GitHub #392).
//!
//! Runs in [`SurrealStore::read_snapshot`], one `BEGIN READ ONLY` transaction held for up to
//! [`EXPORT_TIMEOUT`], so projects, tasks, edges and notes come from one snapshot: a concurrent
//! write can't leave a note or edge without its task, or a task without its project. Each page
//! is one statement bounded by the call deadline ([`Tx::within`]), and each is sent to the
//! reader ([`ExportPages`]) before the next is read, so memory holds a few pages, never the
//! database: at N4's scale (500,000 tasks) the whole export was refused by the 2-second
//! deadline and would have held the database in `musterd`'s memory.
//!
//! A page of tasks or notes is cut by its records' text as well as by their count (GitHub
//! #444), so that large records cost a page of about `bytes`, not `page` of them: the sizes
//! of the next `page` records are read first, then the records themselves, whole, in runs
//! that each end with the record that takes it to `bytes` or past it ([`within_bytes`]).
//! Every record is sized once and read whole once. Edges hold two ids, and the projects are
//! one page, so neither is cut.
//!
//! Every page is read in key order without a sort, so a page costs the same at the end of a
//! table as at its start (docs/data-model.md, "A range scan has no order"):
//!
//! - **tasks** from their record range after the last task sent, `task:[p, n]>..`, with a
//!   `LIMIT`: a paged range scan comes back in key order, as a project's page of `list` does
//!   ([`crate::read`]'s `TASKS_IN_PROJECT`);
//! - **edges**, one table at a time, from their pair index (`in`, `out`), and **notes** from
//!   `note_task` (`task`, `task_rev`, `task_seq`), each from the last row's task on (`>=`),
//!   skipping the rows of that task already sent (`START`). Both indexes are `UNIQUE`, so the
//!   order has no ties, and the skip is never more than one task's edges or notes.
//!
//! `export_pages_are_ordered_index_and_range_scans` (`export_tests.rs`) fails if a plan
//! gains a `Sort` or loses its range, index or `Limit`.
//!
//! Records that fail to decode or break a core invariant end the export with an error, just as
//! [`crate::Store::tasks`] and [`crate::Store::projects`] fail: an export never silently drops
//! broken data.

use core::future::Future;
use core::num::{NonZeroU32, NonZeroU64};
use core::time::Duration;

use jiff::Timestamp;
use muster_core::{AgentId, Link, LinkKind, Note, NoteKind, Task, TaskId};
use serde::Deserialize;
use surrealdb::types::{Array, RecordId, SurrealValue, Value};

use crate::meta::projects_in;
use crate::read::{BadRecord, stored_task, task_id, text_len};
use crate::surreal::{EXPORT_TIMEOUT, Fail, Param, Stmt, SurrealStore, Tx};
use crate::{ExportPage, ExportPages, ExportSender, within_bytes};

const AFTER_PROJECT: Param = Param::new("after_project");
const AFTER_NUMBER: Param = Param::new("after_number");
const FROM_TASK: Param = Param::new("from_task");
const SKIP: Param = Param::new("skip");
const PAGE: Param = Param::new("page");

/// The next page of tasks after `[$after_project, $after_number]`; `['', 0]` is below every
/// task's key, since no project key is empty.
pub(crate) const TASK_PAGE: &str = "SELECT *, record::id(id) AS key \
    FROM task:[$after_project, $after_number]>.. LIMIT $page";
/// The sizes of [`TASK_PAGE`]'s tasks, in its order.
pub(crate) const TASK_SIZES: &str = concat!(
    "SELECT ",
    text_len!(),
    " AS size FROM task:[$after_project, $after_number]>.. LIMIT $page"
);
pub(crate) const BLOCKS_PAGE: &str = "SELECT record::id(in) AS from_key, \
    record::id(out) AS to_key FROM blocks WHERE in >= $from_task \
    ORDER BY in, out LIMIT $page START $skip";
pub(crate) const PARENT_OF_PAGE: &str = "SELECT record::id(in) AS from_key, \
    record::id(out) AS to_key FROM parent_of WHERE in >= $from_task \
    ORDER BY in, out LIMIT $page START $skip";
pub(crate) const RELATES_TO_PAGE: &str = "SELECT record::id(in) AS from_key, \
    record::id(out) AS to_key FROM relates_to WHERE in >= $from_task \
    ORDER BY in, out LIMIT $page START $skip";
pub(crate) const DUPLICATES_PAGE: &str = "SELECT record::id(in) AS from_key, \
    record::id(out) AS to_key FROM duplicates WHERE in >= $from_task \
    ORDER BY in, out LIMIT $page START $skip";
pub(crate) const NOTE_PAGE: &str = "SELECT *, record::id(task) AS task_key FROM note \
    WHERE task >= $from_task ORDER BY task, task_rev, task_seq LIMIT $page START $skip";
/// The sizes of [`NOTE_PAGE`]'s notes ([`Note::text_len`]), in its order.
pub(crate) const NOTE_SIZES: &str = "SELECT string::len(body) AS size FROM note \
    WHERE task >= $from_task ORDER BY task, task_rev, task_seq LIMIT $page START $skip";

/// Each link table's page, in the order the export sends them: [`LinkKind`]'s.
const LINK_PAGES: [(LinkKind, &str); 4] = [
    (LinkKind::Blocks, BLOCKS_PAGE),
    (LinkKind::ParentOf, PARENT_OF_PAGE),
    (LinkKind::RelatesTo, RELATES_TO_PAGE),
    (LinkKind::Duplicates, DUPLICATES_PAGE),
];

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

/// `task:[project, number]`, the record a page starts from.
fn task_record(project: &str, number: i64) -> RecordId {
    let key: Array = vec![Value::String(project.to_owned()), number.into_value()].into();
    RecordId::new("task", key)
}

/// Where the next page of an index read by task starts: at `from`, past the `skip` rows of
/// `from` already sent.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cursor {
    from: (String, i64),
    skip: u64,
}

impl Cursor {
    /// Below every task.
    fn start() -> Self {
        Self {
            from: (String::new(), 0),
            skip: 0,
        }
    }

    /// The cursor after a page whose rows belong to `tasks`, in order. A page of rows that
    /// are all still `from`'s skips them too; otherwise the next page starts at the page's
    /// last task, past its rows in this page.
    fn after(&mut self, tasks: &[&TaskId]) {
        let Some(last) = tasks.last() else {
            return;
        };
        let last_key = (last.project.to_string(), i64::from(last.number.get()));
        let tail = tasks.iter().rev().take_while(|t| **t == *last).count();
        let tail = u64::try_from(tail).unwrap_or(u64::MAX);
        if last_key == self.from {
            self.skip += tail;
        } else {
            self.from = last_key;
            self.skip = tail;
        }
    }

    fn bind(&self, stmt: Stmt, page: NonZeroU32) -> Stmt {
        stmt.bind(FROM_TASK, task_record(&self.from.0, self.from.1))
            .bind(SKIP, i64::try_from(self.skip).unwrap_or(i64::MAX))
            .bind(PAGE, i64::from(page.get()))
    }
}

/// One page's rows, read within `bound`.
async fn page_rows(tx: &Tx, bound: Duration, stmt: Stmt) -> Result<Vec<serde_json::Value>, Fail> {
    tx.within(bound, async {
        let mut res = tx.run(stmt).await?;
        Ok(res.take(0)?)
    })
    .await
}

/// Whether a page of `got` rows, asked for `page`, may have more after it.
fn more(got: usize, page: NonZeroU32) -> bool {
    u32::try_from(got).is_ok_and(|got| got >= page.get())
}

/// A row of [`TASK_SIZES`] or [`NOTE_SIZES`].
#[derive(Debug, Deserialize)]
struct SizeRow {
    size: u64,
}

/// The sizes `stmt` reads, within `bound`.
async fn sizes(tx: &Tx, bound: Duration, stmt: Stmt) -> Result<Vec<u64>, Fail> {
    page_rows(tx, bound, stmt)
        .await?
        .into_iter()
        .map(|row| Ok(decode::<SizeRow>(row)?.size))
        .collect()
}

/// How many of the records with these sizes, not empty, the next page holds: at least one.
fn run_of(sizes: &[u64], bytes: NonZeroU64) -> NonZeroU32 {
    u32::try_from(within_bytes(sizes.iter().copied(), bytes))
        .ok()
        .and_then(NonZeroU32::new)
        .unwrap_or(NonZeroU32::MIN)
}

/// How much one page of tasks or notes holds.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// Records.
    page: NonZeroU32,
    /// Characters of text, reached by the page's last record.
    bytes: NonZeroU64,
}

/// What a step of the export ends in: `Ok(false)` when the reader has gone, so the export
/// stops.
type Sent = Result<bool, Fail>;

/// [`TASK_PAGE`] or [`TASK_SIZES`], after the task `after`.
fn after_task(sql: &'static str, after: &(String, i64), limit: NonZeroU32) -> Stmt {
    Stmt::new(sql)
        .bind(AFTER_PROJECT, after.0.clone())
        .bind(AFTER_NUMBER, after.1)
        .bind(PAGE, i64::from(limit.get()))
}

async fn send_tasks(tx: &Tx, bound: Duration, limits: Limits, out: &ExportSender) -> Sent {
    let mut after = (String::new(), 0_i64);
    loop {
        let stmt = after_task(TASK_SIZES, &after, limits.page);
        let sized = sizes(tx, bound, stmt).await?;
        let mut left = sized.as_slice();
        while !left.is_empty() {
            let run = run_of(left, limits.bytes);
            let rows = page_rows(tx, bound, after_task(TASK_PAGE, &after, run)).await?;
            let tasks = rows
                .into_iter()
                .map(|row| stored_task(row).map_err(Fail::from))
                .collect::<Result<Vec<Task>, Fail>>()?;
            left = left.get(tasks.len()..).unwrap_or_default();
            let Some(last) = tasks.last() else {
                break;
            };
            after = (last.id.project.to_string(), i64::from(last.id.number.get()));
            if !out.send(Ok(ExportPage::Tasks(tasks))).await {
                return Ok(false);
            }
        }
        if !more(sized.len(), limits.page) {
            return Ok(true);
        }
    }
}

async fn send_links(tx: &Tx, bound: Duration, page: NonZeroU32, out: &ExportSender) -> Sent {
    for (kind, sql) in LINK_PAGES {
        let mut cursor = Cursor::start();
        loop {
            let rows = page_rows(tx, bound, cursor.bind(Stmt::new(sql), page)).await?;
            let got = rows.len();
            let links = rows
                .into_iter()
                .map(|row| {
                    let edge: EdgeRow = decode(row)?;
                    let from = task_id(edge.from_key)?;
                    let to = task_id(edge.to_key)?;
                    Link::new(kind, from, to).map_err(|_| Fail::from(BadRecord::Key("link")))
                })
                .collect::<Result<Vec<Link>, Fail>>()?;
            cursor.after(&links.iter().map(Link::from).collect::<Vec<_>>());
            if !links.is_empty() && !out.send(Ok(ExportPage::Links(links))).await {
                return Ok(false);
            }
            if !more(got, page) {
                break;
            }
        }
    }
    Ok(true)
}

/// A [`NOTE_PAGE`] row.
fn exported_note(row: serde_json::Value) -> Result<Note, Fail> {
    let n: ExportNoteRow = decode(row)?;
    Ok(Note {
        task: task_id(n.task_key)?,
        author: n.author,
        kind: n.kind,
        body: n.body,
        created_at: n.created_at,
    })
}

async fn send_notes(tx: &Tx, bound: Duration, limits: Limits, out: &ExportSender) -> Sent {
    let mut cursor = Cursor::start();
    loop {
        let stmt = cursor.bind(Stmt::new(NOTE_SIZES), limits.page);
        let sized = sizes(tx, bound, stmt).await?;
        let mut left = sized.as_slice();
        while !left.is_empty() {
            let run = run_of(left, limits.bytes);
            let stmt = cursor.bind(Stmt::new(NOTE_PAGE), run);
            let notes = page_rows(tx, bound, stmt)
                .await?
                .into_iter()
                .map(exported_note)
                .collect::<Result<Vec<Note>, Fail>>()?;
            left = left.get(notes.len()..).unwrap_or_default();
            if notes.is_empty() {
                break;
            }
            cursor.after(&notes.iter().map(|n| &n.task).collect::<Vec<_>>());
            if !out.send(Ok(ExportPage::Notes(notes))).await {
                return Ok(false);
            }
        }
        if !more(sized.len(), limits.page) {
            return Ok(true);
        }
    }
}

/// Every page of the export, in order, sent to `out` as each is read.
async fn send_all(tx: &Tx, bound: Duration, limits: Limits, out: &ExportSender) -> Sent {
    let projects = tx.within(bound, projects_in(tx)).await?;
    if !out.send(Ok(ExportPage::Projects(projects))).await {
        return Ok(false);
    }
    Ok(send_tasks(tx, bound, limits, out).await?
        && send_links(tx, bound, limits.page, out).await?
        && send_notes(tx, bound, limits, out).await?)
}

/// Reads the export into `out`, ending in an error page if it fails. `whole` bounds the
/// snapshot ([`EXPORT_TIMEOUT`] in production).
pub(crate) fn read_into(
    store: &SurrealStore,
    page: NonZeroU32,
    bytes: NonZeroU64,
    whole: Duration,
    out: ExportSender,
) -> impl Future<Output = ()> + Send + 'static {
    let store = store.clone();
    let limits = Limits { page, bytes };
    async move {
        let sent = store
            .read_snapshot(whole, |tx, bound| {
                let out = out.clone();
                async move {
                    let result = send_all(&tx, bound, limits, &out).await;
                    (tx, result)
                }
            })
            .await;
        if let Err(e) = sent {
            tracing::warn!(error = %e, "an export failed");
            let _ = out.send(Err(e)).await;
        }
    }
}

/// [`crate::Store::export`]: the export's pages, read on a task of their own.
pub(crate) fn export(store: &SurrealStore, page: NonZeroU32, bytes: NonZeroU64) -> ExportPages {
    let (out, pages) = ExportPages::channel();
    tokio::spawn(read_into(store, page, bytes, EXPORT_TIMEOUT, out));
    pages
}

/// [`StoreResult`] of a whole export with a `whole` bound of its own, for the store's tests.
#[cfg(test)]
pub(crate) async fn export_within(
    store: &SurrealStore,
    page: NonZeroU32,
    bytes: NonZeroU64,
    whole: Duration,
) -> crate::StoreResult<crate::ExportSnapshot> {
    let (out, pages) = ExportPages::channel();
    tokio::spawn(read_into(store, page, bytes, whole, out));
    pages.collect().await
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;
