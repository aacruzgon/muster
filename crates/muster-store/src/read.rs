//! Reads: `ready`, `task`, `tasks`, `show`, `links`, `notes`, `events` and `status` (roadmap
//! **S2**, with `show` and the notes' order from **K8**).
//!
//! Every read runs in [`SurrealStore::read`], one `BEGIN READ ONLY` transaction, so what it
//! answers is one snapshot: a project's existence, the tasks, their blockers and their
//! parents' deferrals are read together, and `show` reads a task with its edges, notes and
//! events together. Queries that return tasks, links or notes say `ORDER BY id`
//! (docs/data-model.md, "A range scan has no order"), led by the keys that order the answer
//! where the trait asks for another (`ready`'s priority and age, a note's or an event's place
//! in its task's history). The exceptions are a project's page of `tasks`
//! ([`TASKS_IN_PROJECT`]), a paged read of the project's record range whose order the plan
//! gives (docs/testing.md, "A project's page is read in key order"), a page of `show`'s
//! notes ([`NOTES_SIZED`], [`NOTES_IN_PAGE`]), whose order by place in the task's history is
//! already total, the edges projected on `show`'s single task row, ordered in Rust, the rows a
//! lookup of similar tasks reads by id ([`HEADS_BY_ID`]), sorted in Rust by id, and the rows
//! `ready` reads by id ([`READY_BY_ID`]), put in Rust in the order of the ids its first query
//! answered.
//!
//! Rows come back as JSON, through `serde_json::Value`'s own [`SurrealValue`] impl, with each
//! record id projected to its key (`record::id(id) AS key`, `['uwb', 17]`). A task row goes
//! through [`stored_task`], the one task reader `write.rs` uses too: it decodes into
//! `muster-core`'s [`TaskRecord`] and converts that to a [`Task`]. A row the schema should have
//! refused is a bug, reported loudly: [`InvariantViolation`] for a task whose fields disagree
//! ([`StoreError::Invariant`], exit 9), [`BadRecord`] for a row that doesn't decode
//! ([`StoreError::Unavailable`]). `ready` alone skips and logs either, so one bad record can't
//! hide the rest of the work.
//!
//! `ready` is `muster_core::assess` over each candidate's facts, the store holding no
//! readiness rule of its own; the query only prunes what `assess` would refuse for free
//! (statuses other than `open` and `in_progress`, epics, tasks missing a label, tasks deferred
//! past `now`).

use core::num::{NonZeroU32, NonZeroU64};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{
    Actor, AgentId, BlockedOn, DisplayStatus, EventId, EventTask, EventVerb, HistoryEntry,
    HistoryPosition, InvariantViolation, Link, LinkKind, Note, NoteKind, NoteSource, Outcome,
    ProjectKey, Readiness, Revision, Status, SystemActor, Task, TaskId, TaskKind, TaskNumber,
    TaskRecord, Title, assess,
};
use serde::Deserialize;
use surrealdb::types::{Array, Datetime, RecordId, SurrealValue, ToSql as _, Value};
use tokio::time::Instant;

use crate::surreal::{EXPORT_TIMEOUT, Fail, Param, Stmt, SurrealStore, Tx, to_datetime};
use crate::{
    DatabaseStatus, HistoryRequest, Missing, ReadyQuery, SchemaVersion, ShowRequest, StoreError,
    StoreResult, TaskFilter, TaskHead, TaskPage, TaskSnapshot, history_cut,
};

const ID: Param = Param::new("id");
const SOURCE: Param = Param::new("source");
const IDS: Param = Param::new("ids");
const UP: Param = Param::new("up");
const DOWN: Param = Param::new("down");
const PROJECT: Param = Param::new("project");
const PROJECT_KEY: Param = Param::new("project_key");
const FROM_NUMBER: Param = Param::new("from_number");
const LABELS: Param = Param::new("labels");
const STATUSES: Param = Param::new("statuses");
const STATUS: Param = Param::new("status");
const CLAIMED_BY: Param = Param::new("claimed_by");
const PAGE: Param = Param::new("page");
const AFTER: Param = Param::new("cursor");
const START: Param = Param::new("start");
/// The priority and the creation of a [`LiveCursor`]'s task; its id is [`AFTER`].
const AFTER_PRIORITY: Param = Param::new("after_priority");
const AFTER_CREATED_AT: Param = Param::new("after_created_at");
const NOW: Param = Param::new("now");
/// A history page's cursor, and the place of its last entry.
const REV: Param = Param::new("rev");
const SEQ: Param = Param::new("seq");
const TO_REV: Param = Param::new("to_rev");
const TO_SEQ: Param = Param::new("to_seq");

/// How many candidates one query of `ready` fetches: the loop stops at the first page that
/// fills the limit, so a project with plenty ready reads one page.
const READY_PAGE: i64 = 200;

/// [`Task::text_len`] of a task row, in SurrealQL: `string::len` counts characters, as
/// `text_len` does. `labels` is a set, which `array::join` takes only as an array.
/// `encoding::json::encode` writes the compact JSON `text_len` counts of a run, as it does of an
/// event's snapshots, and takes a value of any type, so a malformed run fails its own decode and
/// not the page. No closures (`array::map`): 4.0.1 spends time on one for every row. No `IF`
/// block: 4.0.1 compiles a statement that has one on every call (muster-871), so a condition is
/// `(condition AND value) || otherwise`, where `AND` and `||` give an operand and don't read the
/// one they don't need. A macro, so that `concat!` splices it into the queries' literals.
macro_rules! text_len {
    () => {
        "string::len(title) + string::len(body) + string::len(array::join(<array> labels, '')) \
        + string::len(array::join(acceptance, '')) + string::len(array::join(files, '')) \
        + string::len(blocked.reason ?? '') + string::len(report ?? '') \
        + ((procedure != NONE AND string::len(encoding::json::encode( \
            [procedure.report, procedure.start, (type::is_object(procedure.evidence) \
                AND object::values(procedure.evidence).fields) || []]))) || 0) \
        + ((decisions != NONE AND (string::len(array::join(decisions.question, '')) \
            + string::len(array::join(array::flatten(decisions.options), '')) \
            + string::len(array::join(decisions[WHERE answer != NONE].answer, '')))) || 0)"
    };
}
pub(crate) use text_len;

// The queries. A task's id is projected to its key, `['uwb', 17]`, as `key`; the other fields
// come as stored (`SELECT *`).
const TASK: &str = "SELECT *, record::id(id) AS key FROM $id";
// Read the incident edges themselves, in both directions, without fetching the other tasks.
// The table names are LinkKind's wire names. Keeping $id solely in FROM and sorting the
// edges in Rust lets SurrealDB 4.0.1 reuse the compiled statement.
const SHOW: &str = "SELECT *, record::id(id) AS key, \
    <->(blocks, parent_of, relates_to, duplicates).{kind: record::tb(id), \
    from_key: record::id(in), to_key: record::id(out)} AS edges FROM $id";
const EXISTS: &str = "SELECT VALUE id FROM $id";
// A page of one project: its record range after `$from_number`, `task:[p, n]>..[p, ..]`, which
// holds only that project's tasks (P0.1: prefix keys don't leak). 0 is below every number, so
// `$from_number = 0` reads the project from its first task. The only task query without
// `ORDER BY id` (docs/testing.md, "A project's page is read in key order"): with it, 4.0.1
// sorts the rest of the project for every page; without it, the range scan stops at the page.
// The `LIMIT` keeps the first rows of the scan, so the page is the right rows only if the scan
// comes in key order, and it does because the statement pages: 4.0.1 never cuts a paged read of a
// record range into morsels (a `LIMIT` over a `RecordScan` is no paging a merge replays,
// `paging_replayable` in `exec/ir/phys/facts.rs`), so the range is read serially, in key order.
// An unpaged range may be cut, and its morsels merged as they finish (`MergeOrder::Free`), which
// is how a range comes back out of order. So `LIMIT $page` is always there, `u32::MAX` when the
// filter sets no limit. `tasks` still sorts the rows it gets by id.
// `tasks_in_project_is_a_paged_range_scan` (`status_index_tests.rs`) fails if the plan gains a
// `Sort` or loses the range or the `Limit`.
//
// Each of the three `tasks` queries has a twin, `SIZED_`, with the same `FROM`, `WHERE`,
// order and `LIMIT` and only the key and the task's size projected, which `task_page` reads
// first to choose its page before it reads the page's rows whole (`TASKS_BY_ID`), so a page
// of large tasks is never read past its byte budget (GitHub #393). `sized_queries_are_twins`
// keeps each the same query as its twin but for the projection.
const TASKS_IN_PROJECT: &str = "SELECT *, record::id(id) AS key \
    FROM task:[$project_key, $from_number]>..[$project_key, ..] \
    WHERE (array::len($statuses) = 0 OR status IN $statuses) \
    AND labels CONTAINSALL $labels AND ($claimed_by = NONE OR claim.agent = $claimed_by) \
    LIMIT $page";
const SIZED_IN_PROJECT: &str = concat!(
    "SELECT record::id(id) AS key, ",
    text_len!(),
    " AS size \
    FROM task:[$project_key, $from_number]>..[$project_key, ..] \
    WHERE (array::len($statuses) = 0 OR status IN $statuses) \
    AND labels CONTAINSALL $labels AND ($claimed_by = NONE OR claim.agent = $claimed_by) \
    LIMIT $page"
);
const TASKS_EVERYWHERE: &str = "SELECT *, record::id(id) AS key FROM task \
    WHERE labels CONTAINSALL $labels AND ($claimed_by = NONE OR claim.agent = $claimed_by) \
    AND ($cursor = NONE OR id > $cursor) ORDER BY id LIMIT $page";
const SIZED_EVERYWHERE: &str = concat!(
    "SELECT record::id(id) AS key, ",
    text_len!(),
    " AS size FROM task \
    WHERE labels CONTAINSALL $labels AND ($claimed_by = NONE OR claim.agent = $claimed_by) \
    AND ($cursor = NONE OR id > $cursor) ORDER BY id LIMIT $page"
);
// One status of `TASKS_EVERYWHERE`. SurrealDB 4.0.1 seeks `task_status_first` only for a plain
// `status = $status` conjunct, never for the OR-with-parameter `array::len($statuses) = 0 OR
// status IN $statuses`, which is a table scan (GitHub #237), so `tasks` runs this once per
// status and merges the rows by id.
const TASKS_EVERYWHERE_WITH_STATUS: &str = "SELECT *, record::id(id) AS key FROM task \
    WHERE status = $status \
    AND labels CONTAINSALL $labels AND ($claimed_by = NONE OR claim.agent = $claimed_by) \
    AND ($cursor = NONE OR id > $cursor) ORDER BY id LIMIT $page";
const SIZED_EVERYWHERE_WITH_STATUS: &str = concat!(
    "SELECT record::id(id) AS key, ",
    text_len!(),
    " AS size FROM task \
    WHERE status = $status \
    AND labels CONTAINSALL $labels AND ($claimed_by = NONE OR claim.agent = $claimed_by) \
    AND ($cursor = NONE OR id > $cursor) ORDER BY id LIMIT $page"
);
// The tasks of `$ids`, in that order; an id with no record gives no row.
const TASKS_BY_ID: &str = "SELECT *, record::id(id) AS key FROM $ids";
// The sizes of the tasks of `$ids`, in that order.
const SIZED_BY_ID: &str = concat!(
    "SELECT record::id(id) AS key, ",
    text_len!(),
    " AS size FROM $ids"
);
// The tasks of `$ids` without their large fields, and those the `duplicates` edges of `$ids` lead
// to: what a lookup of similar tasks reads (docs/duplicate-tasks.md).
const HEADS_BY_ID: &str = "SELECT record::id(id) AS key, title, labels, status, outcome, \
    (serves != NONE) AS serves FROM $ids";
const DUPLICATE_TARGETS: &str = "SELECT record::id(in) AS from_key, record::id(out) AS key, \
    out.title AS title, out.labels AS labels, out.status AS status, out.outcome AS outcome, \
    (out.serves != NONE) AS serves FROM $ids->duplicates ORDER BY id";
// The candidates of `ready`: what `assess` could call ready. A task deferred past `$now` is
// pruned here, since `assess` refuses it anyway, so each page carries only tasks it could hand
// out. `ready` reads a page in two queries, in one snapshot: its candidates' ids, in order
// (`READY_IN_PROJECT` or `READY_EVERYWHERE`), then by those ids what it judges them by
// (`READY_BY_ID`). SurrealDB 4.0.1 compiles a statement with a variable in its `WHERE` or
// `LIMIT` on every call, and keeps the compiled form of one whose variables are only its
// source and which has no `ORDER BY`, filter, subquery or `IF` block. So the long projection
// (`text_len!` alone is most of it) is in the statement that is kept, and the statement
// compiled on every call selects ids only (muster-871).
// SurrealDB 4.0.1 seeks both columns of `task_status` only with grouped equality pairs
// (docs/spikes/gate-1-latency.md#where-readys-time-goes-now).
const READY_IN_PROJECT: &str = "SELECT VALUE id \
    FROM task WHERE ((project = $project AND status = 'open') OR (project = $project AND status = 'in_progress')) \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    AND (defer_until = NONE OR defer_until <= $now) \
    ORDER BY priority, created_at, id LIMIT $page START $start";
// Each candidate of `$ids` with the facts `assess` needs beside it, so one query reads a task,
// its blockers' statuses and its parent's deferral together. `<-blocks<-task` is the tasks that
// block it, `<-parent_of<-task` its parent. A candidate comes without its large fields
// (`OMIT`), with its size in their place, and only the tasks `ready` lists are read whole
// (`TASKS_BY_ID`): a page of 200 candidates with large bodies cost `musterd` 200 bodies
// (GitHub #393). The graph fields are read for the page's rows only (GitHub #345). It has no
// `ORDER BY`, which would stop it being kept: the rows are put in the order of `$ids` by
// `in_order_of`.
const READY_BY_ID: &str = concat!(
    "SELECT *, ",
    crate::procedure::procedure_fields!(),
    "record::id(id) AS key, ",
    text_len!(),
    " AS size, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    OMIT ",
    crate::procedure::large_fields!(),
    " FROM $ids"
);
// Across every project, a page is read from a cursor ([`LiveCursor`]), the last candidate of the
// page before, so it costs the same however far in it is (GitHub #353): with `START`, a page read
// every row before it again. `task_status_first` holds a status's tasks by priority, then
// `created_at`, then id (migration 0008), so what follows the cursor in a status is two ranges of
// it: the rest of the cursor's priority, and the priorities after it. Each is read on its own, as
// a `FROM` target, for both live statuses: SurrealDB 4.0.1 seeks the range in the index's order
// and stops after `$page` rows that pass the filter, with no `Sort`. The four are merged and cut
// to the page, which loses nothing: a row of the page has fewer than `$page` rows of its own range
// before it. The index can't seek the id, so a page reads again the tasks created at the cursor's
// very instant with its priority and status: at most the 256 an import writes in one statement.
// One query over `status IN ['open', 'in_progress']` read and sorted every live task of every
// project for each page: 137 ms at N4's scale (GitHub #102).
// The ranges are the query's `FROM` targets, which 4.0.1 plans as a `Union`, and not the
// arguments of an array function such as `array::concat`, whose output 4.0.1 refuses past 1 MiB.
// `status_index_tests.rs` checks each range's plan.
/// One range of one live status, up to a page of it: `$range` is what follows the cursor,
/// `$select` what the caller reads of each row, and `$filter` what it asks besides.
macro_rules! live_range {
    ($status:literal, $range:literal, $select:expr, $filter:expr) => {
        concat!(
            "(SELECT ",
            $select,
            " FROM task WHERE status = '",
            $status,
            "' AND ",
            $range,
            " AND kind != 'epic' AND labels CONTAINSALL $labels",
            $filter,
            " ORDER BY priority, created_at, id LIMIT $page)"
        )
    };
}
pub(crate) use live_range;
/// The rest of the cursor's own priority.
macro_rules! same_priority {
    ($status:literal, $select:expr, $filter:expr) => {
        crate::read::live_range!(
            $status,
            "priority = $after_priority AND created_at >= $after_created_at \
             AND (created_at > $after_created_at OR id > $cursor)",
            $select,
            $filter
        )
    };
}
pub(crate) use same_priority;
/// The priorities after the cursor's.
macro_rules! later_priorities {
    ($status:literal, $select:expr, $filter:expr) => {
        crate::read::live_range!($status, "priority > $after_priority", $select, $filter)
    };
}
pub(crate) use later_priorities;
/// The four ranges that follow a [`LiveCursor`], as one `FROM`'s targets.
macro_rules! live_ranges {
    ($select:expr, $filter:expr) => {
        concat!(
            crate::read::same_priority!("open", $select, $filter),
            ", ",
            crate::read::later_priorities!("open", $select, $filter),
            ", ",
            crate::read::same_priority!("in_progress", $select, $filter),
            ", ",
            crate::read::later_priorities!("in_progress", $select, $filter)
        )
    };
}
pub(crate) use live_ranges;
const READY_EVERYWHERE: &str = concat!(
    "SELECT VALUE id FROM ",
    live_ranges!(
        "id, priority, created_at",
        " AND (defer_until = NONE OR defer_until <= $now)"
    ),
    " ORDER BY priority, created_at, id LIMIT $page"
);

/// How many records [`MalformedTaskKeys`] names.
const NAMED_KEYS: usize = 5;
/// The most characters of a key it writes: a key written by hand can be any length.
const KEY_CHARS: usize = 80;

/// A whole page of the candidates across every project (200 for `ready`, 50 for a claim of the
/// next ready task) on which no record's key is a project and a number, so there is nowhere to
/// start the next page. Only SQL run by hand can write such a record. The source of
/// [`StoreError::Unavailable`], which `musterd` answers as 503, exit 6, with this as its detail.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{count} task records in a row have keys that aren't a project and a number, too many to \
     page past; the first {}: {}; docs/malformed-task-keys.md says how to find and remove them",
    .first.len(),
    .first.join(", ")
)]
pub struct MalformedTaskKeys {
    /// How many records the page held.
    pub count: usize,
    /// The first of them in `ready`'s order, each by its id as SurrealQL writes it,
    /// `task:['uwb', 'x']`, with control characters as `\u{1b}`; a very long one is cut short,
    /// ending `…`.
    pub first: Vec<String>,
}

impl MalformedTaskKeys {
    fn of(page: &[serde_json::Value]) -> Self {
        let name = |row: &serde_json::Value| {
            // The record's id, not its `key`: JSON has no UUID, decimal, datetime or NONE, so a
            // name built from it would find nothing.
            let mut id = String::new();
            for c in row["id"].as_str().unwrap_or_default().chars() {
                if c.is_control() {
                    id.extend(c.escape_unicode());
                } else {
                    id.push(c);
                }
            }
            if let Some((end, _)) = id.char_indices().nth(KEY_CHARS) {
                id.truncate(end);
                id.push('…');
            }
            id
        };
        Self {
            count: page.len(),
            first: page.iter().take(NAMED_KEYS).map(name).collect(),
        }
    }
}

/// Where a page of the candidates across every project starts: after the last one of the page
/// before, by its place in `ready`'s order.
#[derive(Debug, Clone)]
pub(crate) struct LiveCursor {
    priority: i64,
    created_at: Datetime,
    id: Option<RecordId>,
}

impl LiveCursor {
    /// Before every candidate: no task has a priority below 0.
    pub(crate) fn start() -> Result<Self, Fail> {
        Ok(Self {
            priority: -1,
            created_at: to_datetime(Timestamp::UNIX_EPOCH)?,
            id: None,
        })
    }

    /// After the candidate of `row`, which needn't decode as a task: a bad record is passed
    /// over, and the pages go on after it.
    pub(crate) fn after(row: &serde_json::Value) -> Result<Self, Fail> {
        let place = Place::deserialize(row).map_err(BadRecord::Fields)?;
        // The key as stored, not as a `TaskId`, which refuses a project key that isn't one.
        let key: Array = vec![Value::String(place.key.0), place.key.1.into_value()].into();
        let id = RecordId::new("task", key);
        // JSON writes some keys alike: `[project:uwb, 3]` reads as `['project:uwb', 3]`, which
        // sorts before it, so a cursor there would read the record again without end.
        if row["id"].as_str() != Some(id.to_sql().as_str()) {
            return Err(BadRecord::Key("task").into());
        }
        Ok(Self {
            priority: place.priority,
            created_at: to_datetime(place.created_at)?,
            id: Some(id),
        })
    }

    /// After the last candidate of `page` that has a place. A record whose key isn't a project and
    /// a number, which only SQL run by hand can write, has none: the next page reads it again, and
    /// passes it over again. Only a whole page of them, one after another, is an error,
    /// [`MalformedTaskKeys`], which names them.
    pub(crate) fn after_page(page: &[serde_json::Value]) -> Result<Self, Fail> {
        if let Some(after) = page.iter().rev().find_map(|row| Self::after(row).ok()) {
            return Ok(after);
        }
        if page.is_empty() {
            return Self::start();
        }
        let bad = MalformedTaskKeys::of(page);
        // Here, since the notifier logs no more of its scan's error than "database unavailable".
        tracing::error!(error = %bad, "a page of task candidates has nowhere to go on from");
        Err(Fail::Store(StoreError::Unavailable(Box::new(bad))))
    }

    pub(crate) fn bind(&self, stmt: Stmt) -> Stmt {
        stmt.bind(AFTER_PRIORITY, self.priority)
            .bind(AFTER_CREATED_AT, self.created_at)
            .bind(AFTER, self.id.clone())
    }
}

/// The columns of a candidate's row that place it in `ready`'s order.
#[derive(Deserialize)]
struct Place {
    priority: i64,
    created_at: Timestamp,
    key: (String, i64),
}

// A note's place is its `note_added` event's, so notes come back in commit order.
const NOTES: &str = "SELECT * FROM note WHERE task = $id ORDER BY task_rev, task_seq, id";
/// The task's note of one source, through `note_source`, which holds at most one.
const NOTE_OF_SOURCE: &str =
    "SELECT * FROM note WHERE source = $source AND record::id(task) = record::id($id) ORDER BY id";
const EVENTS: &str = "SELECT *, record::id(id) AS key FROM event WHERE task = $id \
    ORDER BY task_rev, task_seq";
// A page of a task's notes or events (GitHub #443): first each entry's place and size, from
// the cursor `($rev, $seq)`, which `(0, 0)` puts before everything, since a task's first
// revision is 1; then the entries up to the last the page keeps, `($to_rev, $to_seq)`, whole.
// Both queries run in one transaction, so they see the same entries. Each bound on `task_rev`
// is written apart from its `OR`, so 4.0.1 reads the index's range from the cursor (and to the
// page's last entry), and not every entry of the task through a filter, for every page again
// (`history_page_tests`). The notes' two don't end their order in `id`: `note_task` is
// `UNIQUE` on `(task, task_rev, task_seq)`, so `id` never breaks a tie, and with it 4.0.1
// sorts every note from the cursor for each page instead of reading the index in order.
/// Whether a row comes after the cursor in its task's history.
macro_rules! after_cursor {
    () => {
        "task_rev >= $rev AND (task_rev > $rev OR task_seq > $seq)"
    };
}
/// [`after_cursor`], up to and with the page's last entry.
macro_rules! in_page {
    () => {
        concat!(
            after_cursor!(),
            " AND task_rev <= $to_rev AND (task_rev < $to_rev OR task_seq <= $to_seq)"
        )
    };
}
/// [`Note::text_len`](muster_core::Note::text_len) of a note row.
const NOTES_SIZED: &str = concat!(
    "SELECT id, task_rev, task_seq, string::len(body) AS size FROM note WHERE task = $id AND ",
    after_cursor!(),
    " ORDER BY task_rev, task_seq LIMIT $page"
);
const NOTES_IN_PAGE: &str = concat!(
    "SELECT * FROM note WHERE task = $id AND ",
    in_page!(),
    " ORDER BY task_rev, task_seq"
);
/// [`HistoryEntry::text_len`] of an event row: `encoding::json::encode` writes the compact
/// JSON that `text_len` counts.
const EVENTS_SIZED: &str = concat!(
    "SELECT task_rev, task_seq, \
    (IF before = NONE THEN 0 ELSE string::len(encoding::json::encode(before)) END) \
    + (IF after = NONE THEN 0 ELSE string::len(encoding::json::encode(after)) END) AS size \
    FROM event WHERE task = $id AND ",
    after_cursor!(),
    " ORDER BY task_rev, task_seq LIMIT $page"
);
const EVENTS_IN_PAGE: &str = concat!(
    "SELECT *, record::id(id) AS key FROM event WHERE task = $id AND ",
    in_page!(),
    " ORDER BY task_rev, task_seq"
);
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
// One hop of `graph`: the links that arrive at a task of `$up` and those that leave one of
// `$down`. Each statement is ordered as `GraphWalk` orders links before it is limited.
const GRAPH_HOP: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $up<-blocks \
    ORDER BY from_key, to_key, id LIMIT $page; \
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $down->blocks \
    ORDER BY from_key, to_key, id LIMIT $page; \
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $up<-parent_of \
    ORDER BY from_key, to_key, id LIMIT $page; \
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $down->parent_of \
    ORDER BY from_key, to_key, id LIMIT $page";
// What `graph` says of each task, without its large fields.
const GRAPH_TASKS: &str = "SELECT record::id(id) AS key, title, kind, status, \
    claim.agent AS claimed_by, blocked.on AS blocked_on FROM $ids";

/// A task with what its display status is judged from but the statuses of its blockers, only how
/// many it has ([`BLOCKERS`]): without its large fields, a blocked one's reason among them.
macro_rules! judged {
    ($from:expr) => {
        crate::read::judged!("", $from)
    };
    // With more columns, each with the comma after it.
    ($more:literal, $from:expr) => {
        concat!(
            "SELECT *, ",
            $more,
            crate::procedure::procedure_fields!(),
            "record::id(id) AS key, count(<-blocks) AS blockers, \
             <-parent_of<-task.defer_until AS parent_defer OMIT blocked.reason, ",
            crate::procedure::large_fields!(),
            " FROM ",
            $from
        )
    };
}
pub(crate) use judged;
/// The project's tasks of one status, in `ready`'s order: `task_status` seeks the pair.
const JUDGED_IN_PROJECT: &str = judged!(
    "task WHERE project = $project AND status = $status \
     ORDER BY priority, created_at, id LIMIT $page"
);
const JUDGED_BY_ID: &str = judged!("$ids");
/// The statuses of what blocks each task, once each. It reads every blocker of every task.
const BLOCKERS: &str = "\
    SELECT record::id(id) AS key, array::distinct(<-blocks<-task.status) AS statuses FROM $ids";
/// How many tasks' blockers are read at once, and how many blockers those may have: no one task
/// has more, since what blocks one with more than a graph holds isn't read. Tests have fewer.
const BLOCKED_AT_ONCE: usize = 256;
const BLOCKERS_AT_ONCE: usize = if cfg!(test) {
    8
} else {
    crate::project_graph::READABLE
};
// The links' own records aren't read to count them.
const LINK_COUNTS: &str = "\
    SELECT record::id(id) AS key, count(<-blocks) AS arriving, count(->blocks) AS leaving \
    FROM $ids";
// The `blocks` links that arrive at `$ids` or leave them, by whether the task at the other end is
// open. Ordered, by the task of `$ids` first, before they are cut.
const OPEN_ARRIVING: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key \
    FROM $ids<-blocks WHERE in.status != 'closed' \
    ORDER BY to_key, from_key, id LIMIT $page";
const OPEN_LEAVING: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key \
    FROM $ids->blocks WHERE out.status != 'closed' \
    ORDER BY from_key, to_key, id LIMIT $page";
const CLOSED_ARRIVING: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key, in.updated_at AS changed \
    FROM $ids<-blocks WHERE in.status = 'closed' \
    ORDER BY to_key, from_key, id LIMIT $page";
const CLOSED_LEAVING: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key, out.updated_at AS changed \
    FROM $ids->blocks WHERE out.status = 'closed' \
    ORDER BY from_key, to_key, id LIMIT $page";
// `one_parent` holds each task to one row.
const PARENTS: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key FROM $ids<-parent_of \
    ORDER BY id";
const SUBTASK_TOTALS: &str = "\
    SELECT record::id(id) AS key, count(->parent_of) AS total FROM $ids \
    WHERE count(->parent_of) > 0";
// Read only for parents whose totals fit what is left to read.
const SUBTASKS: &str = "\
    SELECT record::id(in) AS from_key, record::id(out) AS to_key, \
    out.kind = 'epic' AS epic, out.status = 'closed' AS closed FROM $ids->parent_of \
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
    /// A live run names a step absent from its definition.
    #[error("missing pinned procedure step")]
    ProcedureStep,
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
    /// A row that isn't an object.
    #[error("a stored row that isn't an object")]
    NotObject,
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

pub(crate) fn not_found(missing: Missing) -> Fail {
    Fail::Store(StoreError::NotFound(missing))
}

/// The record `task:[project, number]`: the number an `int`, as every id is.
pub(crate) fn task_record(id: &TaskId) -> RecordId {
    let key: Array = vec![
        Value::String(id.project.to_string()),
        i64::from(id.number.get()).into_value(),
    ]
    .into();
    RecordId::new("task", key)
}

pub(crate) fn project_record(key: &ProjectKey) -> RecordId {
    RecordId::new("project", key.as_str())
}

/// The rows of statement `index` of a result, as JSON.
pub(crate) fn rows(
    res: &mut surrealdb::IndexedResults,
    index: usize,
) -> Result<Vec<serde_json::Value>, Fail> {
    Ok(res.take(index)?)
}

pub(crate) fn decode<T: for<'de> Deserialize<'de>>(row: serde_json::Value) -> Result<T, Fail> {
    serde_json::from_value(row).map_err(|e| BadRecord::Fields(e).into())
}

/// A task's id from its record key, `[project, number]`.
pub(crate) fn task_id(key: (String, u32)) -> Result<TaskId, BadRecord> {
    let (project, number) = key;
    Ok(TaskId {
        project: ProjectKey::new(project).map_err(|_| BadRecord::Key("task"))?,
        number: TaskNumber::new(NonZeroU32::new(number).ok_or(BadRecord::Key("task"))?),
    })
}

/// A project that must exist: [`Missing::Project`] otherwise, never an empty answer.
pub(crate) async fn known_project(tx: &Tx, key: &ProjectKey) -> Result<(), Fail> {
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

/// Why a stored task row isn't a [`Task`]: it doesn't decode, or it decodes into a
/// [`TaskRecord`] whose fields disagree. Only the row is judged, never the transport, so
/// `ready` can skip such a row and stop on anything else.
#[derive(Debug)]
pub(crate) enum BadTask {
    /// The row doesn't fit [`TaskRecord`]'s types ([`StoreError::Unavailable`]).
    Decode(BadRecord),
    /// The row decodes, and breaks an invariant ([`StoreError::Invariant`], exit 9).
    Invariant(InvariantViolation),
}

impl From<BadTask> for Fail {
    fn from(e: BadTask) -> Self {
        match e {
            BadTask::Decode(e) => e.into(),
            BadTask::Invariant(e) => e.into(),
        }
    }
}

impl From<BadRecord> for BadTask {
    fn from(e: BadRecord) -> Self {
        Self::Decode(e)
    }
}

/// The task a record link names, from the SQL the SDK renders it as in JSON:
/// `task:['uwb', 17]`.
pub(crate) fn linked_task(link: &str) -> Option<TaskId> {
    let key = link.strip_prefix("task:['")?.strip_suffix(']')?;
    let (project, number) = key.split_once("',")?;
    task_id((project.to_owned(), number.trim().parse().ok()?)).ok()
}

/// The store's one task reader, for its reads and its writes alike: a row selected as
/// `SELECT *, record::id(id) AS key`, decoded into `muster-core`'s flat [`TaskRecord`] (the
/// key becomes its id; `project`, which the id holds, is dropped), then checked by
/// `Task::try_from`. A row that doesn't decode is [`BadTask::Decode`]; one whose fields
/// disagree is [`BadTask::Invariant`].
pub(crate) fn stored_task(row: serde_json::Value) -> Result<Task, BadTask> {
    let serde_json::Value::Object(mut fields) = row else {
        return Err(BadRecord::NotObject.into());
    };
    let key = fields.remove("key").ok_or(BadRecord::Key("task"))?;
    let id = task_id(serde_json::from_value(key).map_err(BadRecord::Fields)?)?;
    fields.remove("project");
    fields.insert("id".to_owned(), serde_json::Value::String(id.to_string()));
    // A task key contains only a project slug (which needs no string escapes) and a positive
    // integer.
    if let Some(parent) = fields.get_mut("serves").and_then(|v| v.get_mut("task")) {
        let id = parent.as_str().and_then(linked_task);
        let id = id.ok_or(BadRecord::Key("serves.task"))?;
        *parent = serde_json::Value::String(id.to_string());
    }
    let record: TaskRecord =
        serde_json::from_value(serde_json::Value::Object(fields)).map_err(BadRecord::Fields)?;
    Task::try_from(record).map_err(BadTask::Invariant)
}

/// A task and what `ready` needs to judge it. The task comes without its large fields
/// ([`READY_BY_ID`]'s `OMIT`), so it is never handed out: `size` is what they held.
struct Candidate {
    loaded: crate::commit::Loaded,
    size: u64,
}

/// Splits a candidate row into the task and the facts read beside it. The fields the query
/// leaves out are put back empty, for the decode; the task is read whole if it is listed.
fn candidate(row: serde_json::Value) -> Result<Candidate, BadTask> {
    let serde_json::Value::Object(mut fields) = row else {
        return Err(BadRecord::NotObject.into());
    };
    let size: u64 = serde_json::from_value(fields.remove("size").unwrap_or_default())
        .map_err(BadRecord::Fields)?;
    crate::procedure::without_large_fields(&mut fields);
    Ok(Candidate {
        loaded: crate::commit::decode_loaded(serde_json::Value::Object(fields))?,
        size,
    })
}

/// [`crate::Store::ready`] and [`crate::Store::ready_within`]: the tasks `muster_core::assess`
/// calls ready at `now`, by priority, then age, then id, at most `limit`, and with `bytes`
/// cut by their text as well ([`crate::within_bytes`]). Candidates are read a page at a time,
/// in that order and without their large fields, until the list is full; then the listed
/// tasks are read whole. All of it is one snapshot.
pub(crate) async fn ready(
    store: &SurrealStore,
    query: &ReadyQuery,
    now: Timestamp,
    bytes: Option<NonZeroU64>,
) -> StoreResult<Vec<Task>> {
    let labels: Vec<String> = query.labels.iter().cloned().collect();
    let labels = &labels;
    let project = query.project.as_ref();
    let limit = usize::try_from(query.limit.get()).unwrap_or(usize::MAX);
    let bytes = bytes.map_or(u64::MAX, NonZeroU64::get);
    store
        .read(|tx| async move {
            let result = async {
                if let Some(project) = project {
                    known_project(&tx, project).await?;
                }
                // A record that is wrong only in a field the candidates leave out is found
                // here, when it is read whole: the list is made again without it.
                let mut broken = BTreeSet::new();
                loop {
                    let until = Until {
                        limit,
                        bytes,
                        page_time: None,
                    };
                    let found = ready_listed(&tx, project, labels, now, until, &broken).await?;
                    let ids: Vec<TaskId> = found.into_iter().map(|t| t.id).collect();
                    let known = broken.len();
                    let mut tasks = Vec::new();
                    for (id, task) in decoded_by_id(&tx, &ids).await? {
                        match task {
                            Ok(task) => tasks.push(task),
                            Err(bad) => {
                                log_not_ready(&id.to_string(), &bad);
                                broken.insert(id);
                            }
                        }
                    }
                    if broken.len() == known {
                        return Ok(tasks);
                    }
                }
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::ready_revisions`]: the open tasks `ready` lists at `now` in every project,
/// with their revisions, in id order. Only the candidates are read, without their large
/// fields, never the tasks whole, so the reply is small whatever their text (GitHub #459).
/// It reads every candidate there is, so like the export it holds one snapshot and gives each
/// page a call's time, not all of them together: at N4's scale 137 pages never came through in
/// one call's 2 seconds on a loaded PC, and the notifier, which waits for this scan, never
/// started (GitHub #353).
pub(crate) async fn ready_revisions(
    store: &SurrealStore,
    now: Timestamp,
) -> StoreResult<Vec<(TaskId, Revision)>> {
    store
        .read_snapshot(EXPORT_TIMEOUT, |tx, bound| async move {
            let result = async {
                let every = Until {
                    limit: usize::MAX,
                    bytes: u64::MAX,
                    page_time: Some(bound),
                };
                let found = ready_listed(&tx, None, &[], now, every, &BTreeSet::new()).await?;
                let mut ready: Vec<(TaskId, Revision)> = found
                    .into_iter()
                    .filter(|t| t.status() == Status::Open)
                    .map(|t| (t.id, t.rev))
                    .collect();
                ready.sort_by(|a, b| a.0.cmp(&b.0));
                Ok(ready)
            }
            .await;
            (tx, result)
        })
        .await
}

/// How far [`ready_listed`] reads.
#[derive(Debug, Clone, Copy)]
struct Until {
    /// Until this many tasks are ready,
    limit: usize,
    /// or their sizes reach this.
    bytes: u64,
    /// How long one page may take, where the call as a whole has no deadline that short.
    page_time: Option<Duration>,
}

/// The tasks `ready` lists, in its order, without their large fields
/// ([`crate::procedure::large_fields`] read as empty: never to be handed out): candidates are
/// judged as far as `until` says. The tasks of `broken` are passed over.
async fn ready_listed(
    tx: &Tx,
    project: Option<&ProjectKey>,
    labels: &[String],
    now: Timestamp,
    until: Until,
    broken: &BTreeSet<TaskId>,
) -> Result<Vec<Task>, Fail> {
    let at = to_datetime(now)?;
    let mut found = Vec::new();
    let mut total = 0_u64;
    let mut start = 0_i64;
    let mut after = LiveCursor::start()?;
    loop {
        let stmt = match project {
            Some(project) => Stmt::new(READY_IN_PROJECT)
                .bind(PROJECT, project_record(project))
                .bind(START, start),
            None => after.bind(Stmt::new(READY_EVERYWHERE)),
        }
        .bind(LABELS, labels.to_vec())
        .bind(NOW, at)
        .bind(PAGE, READY_PAGE);
        let read = async {
            let ids: Vec<RecordId> = tx.run(stmt).await?.take(0)?;
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let by_id = Stmt::new(READY_BY_ID).bind(IDS, ids.clone());
            Ok(in_order_of(&ids, rows(&mut tx.run(by_id).await?, 0)?))
        };
        let page = match until.page_time {
            Some(bound) => tx.within(bound, read).await?,
            None => read.await?,
        };
        let full = i64::try_from(page.len()).is_ok_and(|n| n >= READY_PAGE);
        if project.is_none() && full {
            after = LiveCursor::after_page(&page)?;
        }
        for row in page {
            let key = row["key"].to_string();
            // A record that breaks an invariant, or doesn't decode, is never
            // handed out (`NotReady::Inconsistent`): it is logged, and the rest
            // of the list stands, so one bad record can't hide all the work.
            let c = match candidate(row) {
                Ok(c) => c,
                Err(bad) => {
                    log_not_ready(&key, &bad);
                    continue;
                }
            };
            if broken.contains(&c.loaded.task.id) {
                continue;
            }
            if matches!(assess(&c.loaded.facts(now)), Readiness::Ready(_)) {
                found.push(c.loaded.task);
                total = total.saturating_add(c.size);
                if found.len() >= until.limit || total >= until.bytes {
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

/// `rows` of [`READY_BY_ID`], in the order of `ids`: 4.0.1 reads `FROM $ids` in that order and
/// doesn't promise to. A row is placed by its `id` as JSON writes it, which
/// [`LiveCursor::after`] compares too. One that is none of them as written, a key only SQL run
/// by hand can write, goes last: it decodes as no task and is no cursor. None is dropped.
fn in_order_of(ids: &[RecordId], mut rows: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let place: BTreeMap<String, usize> = ids.iter().map(RecordId::to_sql).zip(0..).collect();
    rows.sort_by_cached_key(|row| {
        let at = row["id"].as_str().and_then(|id| place.get(id));
        at.copied().unwrap_or(usize::MAX)
    });
    rows
}

/// Logs why `ready` passes a record over.
fn log_not_ready(key: &str, bad: &BadTask) {
    match bad {
        BadTask::Invariant(violation) => {
            tracing::error!(%key, %violation, "a task record breaks an invariant; not ready");
        }
        BadTask::Decode(bad) => {
            let error: &dyn core::error::Error = bad;
            tracing::error!(%key, error, "a task record doesn't decode; not ready");
        }
    }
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
                Ok(stored_task(row)?)
            }
            .await;
            (tx, result)
        })
        .await
}

/// The tasks of `ids`, read whole, in that order. They were found in the same snapshot, so
/// one missing is [`Missing::Task`] as for [`task`].
async fn tasks_by_id(tx: &Tx, ids: &[TaskId]) -> Result<Vec<Task>, Fail> {
    decoded_by_id(tx, ids)
        .await?
        .into_iter()
        .map(|(_, task)| task.map_err(Fail::from))
        .collect()
}

/// A task found by its id, or why its record isn't one.
type Decoded = (TaskId, Result<Task, BadTask>);

/// As [`tasks_by_id`], a record that doesn't decode or breaks an invariant in its place.
async fn decoded_by_id(tx: &Tx, ids: &[TaskId]) -> Result<Vec<Decoded>, Fail> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let records: Vec<RecordId> = ids.iter().map(task_record).collect();
    let mut res = tx.run(Stmt::new(TASKS_BY_ID).bind(IDS, records)).await?;
    let mut read = std::collections::BTreeMap::new();
    for row in rows(&mut res, 0)? {
        let id = task_id(decode(row["key"].clone())?)?;
        read.insert(id, stored_task(row));
    }
    ids.iter()
        .map(|id| {
            read.remove(id)
                .map(|task| (id.clone(), task))
                .ok_or_else(|| not_found(Missing::Task(id.clone())))
        })
        .collect()
}

/// A task row's key and its size ([`SIZED_IN_PROJECT`] and the other `SIZED_` queries).
#[derive(Debug, Deserialize)]
struct SizedRow {
    key: (String, u32),
    size: u64,
}

impl SizedRow {
    fn id(self) -> Result<(TaskId, u64), Fail> {
        Ok((task_id(self.key)?, self.size))
    }
}

/// [`crate::Store::text_lens`]: one query of the tasks' sizes, in the order of `ids`.
pub(crate) async fn text_lens(store: &SurrealStore, ids: &[TaskId]) -> StoreResult<Vec<u64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let records: Vec<RecordId> = ids.iter().map(task_record).collect();
    let records = &records;
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(Stmt::new(SIZED_BY_ID).bind(IDS, records.clone()))
                    .await?;
                let mut sizes = std::collections::BTreeMap::new();
                for row in rows(&mut res, 0)? {
                    let (id, size) = decode::<SizedRow>(row)?.id()?;
                    sizes.insert(id, size);
                }
                ids.iter()
                    .map(|id| {
                        sizes
                            .get(id)
                            .copied()
                            .ok_or_else(|| not_found(Missing::Task(id.clone())))
                    })
                    .collect()
            }
            .await;
            (tx, result)
        })
        .await
}

/// A row of [`HEADS_BY_ID`], or of [`DUPLICATE_TARGETS`] beside its `from_key`.
#[derive(Debug, Deserialize)]
struct HeadRow {
    key: (String, u32),
    title: Title,
    labels: BTreeSet<String>,
    status: Status,
    #[serde(default)]
    outcome: Option<Outcome>,
    serves: bool,
}

impl HeadRow {
    fn head(self) -> Result<TaskHead, BadRecord> {
        Ok(TaskHead {
            id: task_id(self.key)?,
            title: self.title,
            labels: self.labels,
            status: self.status,
            outcome: self.outcome,
            serves: self.serves,
        })
    }
}

/// [`crate::Store::task_heads`]: one query of the tasks, without their large fields.
pub(crate) async fn task_heads(store: &SurrealStore, ids: &[TaskId]) -> StoreResult<Vec<TaskHead>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let records: Vec<RecordId> = ids.iter().map(task_record).collect();
    let records = &records;
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(Stmt::new(HEADS_BY_ID).bind(IDS, records.clone()))
                    .await?;
                let mut heads = rows(&mut res, 0)?
                    .into_iter()
                    .map(|row| Ok(decode::<HeadRow>(row)?.head()?))
                    .collect::<Result<Vec<_>, Fail>>()?;
                heads.sort_by(|a, b| a.id.cmp(&b.id));
                Ok(heads)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::duplicate_targets`]: one query of the edges and the tasks they lead to.
pub(crate) async fn duplicate_targets(
    store: &SurrealStore,
    ids: &[TaskId],
) -> StoreResult<Vec<(TaskId, TaskHead)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let records: Vec<RecordId> = ids.iter().map(task_record).collect();
    let records = &records;
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(Stmt::new(DUPLICATE_TARGETS).bind(IDS, records.clone()))
                    .await?;
                let mut targets = Vec::new();
                for mut row in rows(&mut res, 0)? {
                    let from = task_id(decode(row["from_key"].take())?)?;
                    targets.push((from, decode::<HeadRow>(row)?.head()?));
                }
                targets.sort_by(|a, b| (&a.0, &a.1.id).cmp(&(&b.0, &b.1.id)));
                Ok(targets)
            }
            .await;
            (tx, result)
        })
        .await
}

/// Which projection a page's queries read: whole rows, or keys and sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rows {
    Whole,
    Sized,
}

/// The queries that read tasks across projects: one per status given (each seeks
/// `task_status_first`), or the one that reads every status. The index test explains exactly
/// these, so `tasks` cannot go back to the table scan unseen.
fn everywhere_stmts(statuses: &[String], rows: Rows) -> Vec<Stmt> {
    let (all, one) = match rows {
        Rows::Whole => (TASKS_EVERYWHERE, TASKS_EVERYWHERE_WITH_STATUS),
        Rows::Sized => (SIZED_EVERYWHERE, SIZED_EVERYWHERE_WITH_STATUS),
    };
    if statuses.is_empty() {
        return vec![Stmt::new(all)];
    }
    statuses
        .iter()
        .map(|status| Stmt::new(one).bind(STATUS, status.clone()))
        .collect()
}

/// Where a project's page starts, for a cursor read as a place in id order: after the
/// cursor's number when the cursor is in the project, at the project's first task (0, below
/// every number) when it is before the project or there is none, and `None`, nothing left, when
/// it is after the project. `TaskId`'s order is the one `ORDER BY id` gives across projects.
fn range_start(project: &ProjectKey, cursor: Option<&TaskId>) -> Option<i64> {
    match cursor.map(|c| (c.project.cmp(project), c)) {
        None | Some((core::cmp::Ordering::Less, _)) => Some(0),
        Some((core::cmp::Ordering::Equal, c)) => Some(i64::from(c.number.get())),
        Some((core::cmp::Ordering::Greater, _)) => None,
    }
}

/// The page of `project` after number `from` ([`TASKS_IN_PROJECT`]), with the statuses bound;
/// the labels, the claimer and the page size are bound by the caller.
fn in_project_stmt(project: &ProjectKey, from: i64, statuses: &[String], rows: Rows) -> Stmt {
    let sql = match rows {
        Rows::Whole => TASKS_IN_PROJECT,
        Rows::Sized => SIZED_IN_PROJECT,
    };
    Stmt::new(sql)
        .bind(PROJECT_KEY, project.as_str().to_owned())
        .bind(FROM_NUMBER, from)
        .bind(STATUSES, statuses.to_vec())
}

/// The rows a filter keeps, `rows` of them, at most `page` in id order: every query
/// [`page_stmts`] gives, merged by id. (A task has one status, so no id repeats.)
async fn page_rows(
    tx: &Tx,
    filter: &TaskFilter,
    rows_of: Rows,
    page: i64,
) -> Result<Vec<serde_json::Value>, Fail> {
    let statuses: Vec<String> = filter.statuses.iter().map(ToString::to_string).collect();
    let labels: Vec<String> = filter.labels.iter().cloned().collect();
    let claimed_by: Option<String> = filter.claimed_by.as_ref().map(ToString::to_string);
    let after: Option<RecordId> = filter.after.as_ref().map(task_record);
    let stmts: Vec<Stmt> = match filter.project.as_ref() {
        Some(project) => {
            known_project(tx, project).await?;
            range_start(project, filter.after.as_ref())
                .map(|from| in_project_stmt(project, from, &statuses, rows_of))
                .into_iter()
                .collect()
        }
        None => everywhere_stmts(&statuses, rows_of)
            .into_iter()
            .map(|stmt| stmt.bind(AFTER, after.clone()))
            .collect(),
    };
    let mut found = Vec::new();
    for stmt in stmts {
        let mut res = tx
            .run(
                stmt.bind(LABELS, labels.clone())
                    .bind(CLAIMED_BY, claimed_by.clone())
                    .bind(PAGE, page),
            )
            .await?;
        found.extend(rows(&mut res, 0)?);
    }
    Ok(found)
}

/// [`crate::Store::tasks`]: the tasks a filter keeps, in id order.
pub(crate) async fn tasks(store: &SurrealStore, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
    let page = filter
        .limit
        .map_or(i64::from(u32::MAX), |n| i64::from(n.get()));
    let keep = filter.limit.map_or(usize::MAX, |n| {
        usize::try_from(n.get()).unwrap_or(usize::MAX)
    });
    store
        .read(|tx| async move {
            let result = async {
                let mut tasks = Vec::new();
                for row in page_rows(&tx, filter, Rows::Whole, page).await? {
                    tasks.push(stored_task(row).map_err(Fail::from)?);
                }
                // One status per query comes back in id order each, a page at most; merge
                // them and keep the first page. (A task has one status, so no id repeats.)
                tasks.sort_by(|a, b| a.id.cmp(&b.id));
                tasks.truncate(keep);
                Ok(tasks)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::task_page`]: the keys and sizes of the filter's first `limit + 1` tasks,
/// then the page they make ([`crate::within_bytes`]) read whole, in one snapshot.
pub(crate) async fn task_page(
    store: &SurrealStore,
    filter: &TaskFilter,
    bytes: NonZeroU64,
) -> StoreResult<TaskPage> {
    let keep = filter.limit.map_or(usize::MAX, |n| {
        usize::try_from(n.get()).unwrap_or(usize::MAX)
    });
    // One more than the page, to know whether another follows.
    let page = filter
        .limit
        .map_or(i64::from(u32::MAX), |n| i64::from(n.get()) + 1);
    store
        .read(|tx| async move {
            let result = async {
                let mut sized = Vec::new();
                for row in page_rows(&tx, filter, Rows::Sized, page).await? {
                    sized.push(decode::<SizedRow>(row)?.id()?);
                }
                sized.sort_by(|a, b| a.0.cmp(&b.0));
                let fit = crate::within_bytes(sized.iter().map(|(_, size)| *size), bytes).min(keep);
                let more = sized.len() > fit;
                let ids: Vec<TaskId> = sized.into_iter().take(fit).map(|(id, _)| id).collect();
                Ok(TaskPage {
                    tasks: tasks_by_id(&tx, &ids).await?,
                    more,
                })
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
pub(crate) struct EdgeRow {
    pub(crate) from_key: (String, u32),
    pub(crate) to_key: (String, u32),
}

impl EdgeRow {
    fn ends(self) -> Result<(TaskId, TaskId), Fail> {
        Ok((task_id(self.from_key)?, task_id(self.to_key)?))
    }
}

/// The edge's table supplies its kind when all four tables are read together.
#[derive(Deserialize)]
struct ShowEdge {
    kind: LinkKind,
    #[serde(flatten)]
    edge: EdgeRow,
}

fn links_from(found: BTreeSet<(LinkKind, TaskId, TaskId)>) -> Result<Vec<Link>, Fail> {
    found
        .into_iter()
        .map(|(kind, from, to)| {
            Link::new(kind, from, to).map_err(|_| Fail::from(BadRecord::Key("link")))
        })
        .collect()
}

/// [`crate::Store::links`]: the edges with an end within `depth` hops of the task, each once,
/// in order of kind, then `from`, then `to`.
pub(crate) async fn links(
    store: &SurrealStore,
    id: &TaskId,
    depth: NonZeroU32,
) -> StoreResult<Vec<Link>> {
    store
        .read(|tx| async move {
            let result = async {
                known_task(&tx, id).await?;
                links_in(&tx, id, depth).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// The edges around a task that exists, in `tx`'s snapshot. One hop reads the edges touching
/// the tasks the last hop reached; the walk stops when a hop reaches nothing new.
async fn links_in(tx: &Tx, id: &TaskId, depth: NonZeroU32) -> Result<Vec<Link>, Fail> {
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
                let (from, to) = edge.ends()?;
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
    links_from(found)
}

/// [`crate::Store::graph`]: only dependency links, with bounded results even for one hop.
pub(crate) async fn graph(
    store: &SurrealStore,
    id: &TaskId,
    depth: NonZeroU32,
) -> StoreResult<crate::DependencyGraph> {
    store
        .read(|tx| async move {
            let result = graph_in(&tx, id, depth).await;
            (tx, result)
        })
        .await
}

async fn graph_in(tx: &Tx, id: &TaskId, depth: NonZeroU32) -> Result<crate::DependencyGraph, Fail> {
    known_task(tx, id).await?;
    let mut walk = crate::GraphWalk::new(id);
    for _ in 0..depth.get() {
        let up: Vec<_> = walk.up().iter().map(task_record).collect();
        let down: Vec<_> = walk.down().iter().map(task_record).collect();
        let mut res = tx
            .run(
                Stmt::new(GRAPH_HOP)
                    .bind(UP, up)
                    .bind(DOWN, down)
                    .bind(PAGE, crate::graph::HOP_ROWS),
            )
            .await?;
        for (index, kind) in [
            LinkKind::Blocks,
            LinkKind::Blocks,
            LinkKind::ParentOf,
            LinkKind::ParentOf,
        ]
        .into_iter()
        .enumerate()
        {
            for row in rows(&mut res, index)? {
                let edge: EdgeRow = decode(row)?;
                let link = Link::new(kind, task_id(edge.from_key)?, task_id(edge.to_key)?)
                    .map_err(|_| BadRecord::Key("link"))?;
                walk.visit(&link);
            }
        }
        if !walk.advance() {
            break;
        }
    }
    let walked = walk.finish();
    let tasks = dependency_tasks(tx, &walked.tasks).await?;
    Ok(crate::DependencyGraph {
        tasks,
        links: walked.links,
        truncated: walked.truncated,
    })
}

/// What a graph says of each of `ids`.
async fn dependency_tasks(
    tx: &Tx,
    ids: &BTreeSet<TaskId>,
) -> Result<Vec<crate::DependencyTask>, Fail> {
    let mut res = tx
        .run(Stmt::new(GRAPH_TASKS).bind(IDS, records(ids)))
        .await?;
    rows(&mut res, 0)?
        .into_iter()
        .map(|row| {
            let row: GraphTaskRow = decode(row)?;
            Ok(crate::DependencyTask {
                id: task_id(row.key)?,
                title: row.title,
                kind: row.kind,
                status: row.status,
                claimed_by: row.claimed_by,
                blocked_on: row.blocked_on,
            })
        })
        .collect()
}

/// [`crate::Store::project_graph`]: every read in one transaction, so in one snapshot and
/// within one call's deadline.
pub(crate) async fn project_graph(
    store: &SurrealStore,
    query: &crate::ProjectGraphQuery,
    now: Timestamp,
) -> StoreResult<crate::ProjectGraph> {
    // The rest of the call's time is for the links being read then, and for the reads of the
    // graph's own tasks: a quarter of it for the statuses of what blocks them and for the
    // epics' subtasks, since a read begun just before then can take long.
    let time = store.transaction_timeout();
    let links_until = Instant::now() + time / 2;
    let tasks_until = links_until + time / 8;
    store
        .read(|tx| async move {
            let result = async {
                known_project(&tx, &query.project).await?;
                let reads = ProjectReads {
                    tx: &tx,
                    project: &query.project,
                    now,
                    links_until,
                    tasks_until,
                };
                crate::project_graph(&reads, query).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// The reads of [`crate::project_graph`] in one transaction, with display statuses at `now`.
struct ProjectReads<'a> {
    tx: &'a Tx,
    project: &'a ProjectKey,
    now: Timestamp,
    /// When to read no more links, nor what blocks the project's tasks, so that a graph too
    /// large to read in time is cut short rather than refused.
    links_until: Instant,
    /// When to read no more of what blocks the graph's other tasks, nor of its epics' subtasks.
    tasks_until: Instant,
}

impl ProjectReads<'_> {
    /// What the graph says of the tasks of `found` ([`judge`]).
    async fn judge_all(
        &self,
        found: Vec<serde_json::Value>,
        until: Instant,
    ) -> Result<crate::JudgedTasks, Fail> {
        let (tasks, cut) = judge(self.tx, found, self.now, until).await?;
        let of = |(task, display): (Task, DisplayStatus)| {
            let of = crate::DependencyTask {
                kind: task.kind,
                status: task.status(),
                claimed_by: task.claim().map(|c| c.agent.clone()),
                blocked_on: task.state().blocked().map(|b| b.on),
                id: task.id,
                title: task.title,
            };
            (of, display)
        };
        let tasks = tasks.into_iter().map(of).collect();
        Ok(crate::JudgedTasks { tasks, cut })
    }
}

/// The tasks of `found`, rows of [`judged`], without their large fields and with their display
/// statuses at `now`, in the same order: those of open tasks that something blocks for as long as
/// there is time, a few tasks at once, and none that more blocks than can be read. Says whether
/// some were left out.
pub(crate) async fn judge(
    tx: &Tx,
    found: Vec<serde_json::Value>,
    now: Timestamp,
    until: Instant,
) -> Result<(Vec<(Task, DisplayStatus)>, bool), Fail> {
    // Each with its place in `found`.
    let mut tasks = Vec::new();
    let mut blocked = Vec::new();
    let mut cut = false;
    for (place, mut row) in found.into_iter().enumerate() {
        let blockers = row
            .as_object_mut()
            .and_then(|fields| fields.remove("blockers"));
        let blockers: usize = decode(blockers.unwrap_or_default())?;
        row["blocker_statuses"] = serde_json::Value::Array(Vec::new());
        if blockers == 0 || row["status"] != Status::Open.to_string() {
            tasks.push((place, judged_row(row, now)?));
        } else if blockers > BLOCKERS_AT_ONCE {
            cut = true;
        } else {
            let id = task_id(decode(row["key"].clone())?)?;
            blocked.push(((id, (place, row)), blockers));
        }
    }
    for some in crate::project_graph::parts(blocked, BLOCKED_AT_ONCE, BLOCKERS_AT_ONCE) {
        if Instant::now() >= until {
            cut = true;
            break;
        }
        let mut some: BTreeMap<TaskId, (usize, serde_json::Value)> = some.into_iter().collect();
        let ids: Vec<RecordId> = some.keys().map(task_record).collect();
        let stmt = Stmt::new(BLOCKERS).bind(IDS, ids);
        for row in rows(&mut tx.run(stmt).await?, 0)? {
            let row: BlockersRow = decode(row)?;
            if let Some((_, task)) = some.get_mut(&task_id(row.key)?) {
                task["blocker_statuses"] = row.statuses;
            }
        }
        for (place, row) in some.into_values() {
            tasks.push((place, judged_row(row, now)?));
        }
    }
    tasks.sort_by_key(|(place, _)| *place);
    Ok((tasks.into_iter().map(|(_, task)| task).collect(), cut))
}

/// A row of [`judged`], and its display status.
fn judged_row(row: serde_json::Value, now: Timestamp) -> Result<(Task, DisplayStatus), Fail> {
    let serde_json::Value::Object(mut fields) = row else {
        return Err(BadRecord::NotObject.into());
    };
    crate::procedure::without_large_fields(&mut fields);
    if let Some(serde_json::Value::Object(blocked)) = fields.get_mut("blocked") {
        blocked.insert(
            "reason".to_owned(),
            serde_json::Value::String(String::new()),
        );
    }
    let loaded = crate::commit::decode_loaded(serde_json::Value::Object(fields))?;
    let blocked_on = loaded.task.state().blocked().map(|b| b.on);
    let display = DisplayStatus::of(&loaded.facts(now), blocked_on);
    Ok((loaded.task, display))
}

pub(crate) fn records(ids: &BTreeSet<TaskId>) -> Vec<RecordId> {
    ids.iter().map(task_record).collect()
}

pub(crate) fn page_of(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn edge(kind: LinkKind, from: (String, u32), to: (String, u32)) -> Result<Link, Fail> {
    Link::new(kind, task_id(from)?, task_id(to)?).map_err(|_| BadRecord::Key("link").into())
}

impl crate::ProjectGraphReads for ProjectReads<'_> {
    type Error = Fail;

    async fn open_tasks(&self, limit: usize) -> Result<crate::JudgedTasks, Fail> {
        let mut found = Vec::new();
        for status in [Status::InProgress, Status::Blocked, Status::Open] {
            let left = limit - found.len();
            if left == 0 {
                break;
            }
            let stmt = Stmt::new(JUDGED_IN_PROJECT)
                .bind(PROJECT, project_record(self.project))
                .bind(STATUS, status.to_string())
                .bind(PAGE, page_of(left));
            found.extend(rows(&mut self.tx.run(stmt).await?, 0)?);
        }
        self.judge_all(found, self.links_until).await
    }

    fn time_is_up(&self) -> bool {
        Instant::now() >= self.links_until
    }

    fn counting_time_is_up(&self) -> bool {
        Instant::now() >= self.tasks_until
    }

    async fn link_counts(
        &self,
        ids: &BTreeSet<TaskId>,
    ) -> Result<BTreeMap<TaskId, crate::LinkCounts>, Fail> {
        let stmt = Stmt::new(LINK_COUNTS).bind(IDS, records(ids));
        rows(&mut self.tx.run(stmt).await?, 0)?
            .into_iter()
            .map(|row| {
                let row: LinkCountsRow = decode(row)?;
                let counts = crate::LinkCounts {
                    arriving: row.arriving,
                    leaving: row.leaving,
                };
                Ok((task_id(row.key)?, counts))
            })
            .collect()
    }

    async fn open_neighbours(
        &self,
        ids: &BTreeSet<TaskId>,
        direction: crate::Direction,
        limit: usize,
    ) -> Result<Vec<Link>, Fail> {
        let sql = match direction {
            crate::Direction::Arriving => OPEN_ARRIVING,
            crate::Direction::Leaving => OPEN_LEAVING,
        };
        let stmt = Stmt::new(sql)
            .bind(IDS, records(ids))
            .bind(PAGE, page_of(limit));
        rows(&mut self.tx.run(stmt).await?, 0)?
            .into_iter()
            .map(|row| {
                let row: EdgeRow = decode(row)?;
                edge(LinkKind::Blocks, row.from_key, row.to_key)
            })
            .collect()
    }

    async fn closed_neighbours(
        &self,
        ids: &BTreeSet<TaskId>,
        direction: crate::Direction,
        limit: usize,
    ) -> Result<Vec<(Link, Timestamp)>, Fail> {
        let sql = match direction {
            crate::Direction::Arriving => CLOSED_ARRIVING,
            crate::Direction::Leaving => CLOSED_LEAVING,
        };
        let stmt = Stmt::new(sql)
            .bind(IDS, records(ids))
            .bind(PAGE, page_of(limit));
        rows(&mut self.tx.run(stmt).await?, 0)?
            .into_iter()
            .map(|row| {
                let row: ClosedEdgeRow = decode(row)?;
                let link = edge(LinkKind::Blocks, row.from_key, row.to_key)?;
                Ok((link, row.changed))
            })
            .collect()
    }

    async fn parents(&self, ids: &BTreeSet<TaskId>) -> Result<Vec<Link>, Fail> {
        let stmt = Stmt::new(PARENTS).bind(IDS, records(ids));
        rows(&mut self.tx.run(stmt).await?, 0)?
            .into_iter()
            .map(|row| {
                let row: EdgeRow = decode(row)?;
                edge(LinkKind::ParentOf, row.from_key, row.to_key)
            })
            .collect()
    }

    async fn subtask_totals(&self, ids: &BTreeSet<TaskId>) -> Result<Vec<(TaskId, usize)>, Fail> {
        let stmt = Stmt::new(SUBTASK_TOTALS).bind(IDS, records(ids));
        rows(&mut self.tx.run(stmt).await?, 0)?
            .into_iter()
            .map(|row| {
                let row: TotalRow = decode(row)?;
                Ok((task_id(row.key)?, row.total))
            })
            .collect()
    }

    async fn subtasks(&self, ids: &BTreeSet<TaskId>) -> Result<Vec<crate::Subtask>, Fail> {
        let stmt = Stmt::new(SUBTASKS).bind(IDS, records(ids));
        rows(&mut self.tx.run(stmt).await?, 0)?
            .into_iter()
            .map(|row| {
                let row: SubtaskRow = decode(row)?;
                Ok(crate::Subtask {
                    parent: task_id(row.from_key)?,
                    task: task_id(row.to_key)?,
                    epic: row.epic,
                    closed: row.closed,
                })
            })
            .collect()
    }

    /// The closed ones need no judging, so what would judge them isn't read.
    async fn tasks(&self, ids: &BTreeSet<TaskId>) -> Result<crate::JudgedTasks, Fail> {
        let mut found = Vec::new();
        let mut open = Vec::new();
        for task in dependency_tasks(self.tx, ids).await? {
            if task.status == Status::Closed {
                found.push((task, DisplayStatus::Closed));
            } else {
                open.push(task_record(&task.id));
            }
        }
        let mut judged = crate::JudgedTasks::default();
        if !open.is_empty() {
            let stmt = Stmt::new(JUDGED_BY_ID).bind(IDS, open);
            let open = rows(&mut self.tx.run(stmt).await?, 0)?;
            judged = self.judge_all(open, self.tasks_until).await?;
        }
        judged.tasks.extend(found);
        Ok(judged)
    }
}

/// A row of [`BLOCKERS`].
#[derive(Debug, Deserialize)]
struct BlockersRow {
    key: (String, u32),
    statuses: serde_json::Value,
}

/// A row of [`LINK_COUNTS`].
#[derive(Debug, Deserialize)]
struct LinkCountsRow {
    key: (String, u32),
    arriving: usize,
    leaving: usize,
}

/// A row of [`CLOSED_ARRIVING`] or [`CLOSED_LEAVING`].
#[derive(Debug, Deserialize)]
struct ClosedEdgeRow {
    from_key: (String, u32),
    to_key: (String, u32),
    changed: Timestamp,
}

/// A row of [`SUBTASK_TOTALS`].
#[derive(Debug, Deserialize)]
struct TotalRow {
    key: (String, u32),
    total: usize,
}

/// A row of [`SUBTASKS`].
#[derive(Debug, Deserialize)]
struct SubtaskRow {
    from_key: (String, u32),
    to_key: (String, u32),
    epic: bool,
    closed: bool,
}

/// A row of [`GRAPH_TASKS`].
#[derive(Debug, Deserialize)]
struct GraphTaskRow {
    key: (String, u32),
    title: Title,
    kind: TaskKind,
    status: Status,
    #[serde(default)]
    claimed_by: Option<AgentId>,
    #[serde(default)]
    blocked_on: Option<BlockedOn>,
}

#[derive(Debug, Deserialize)]
struct NoteRow {
    author: AgentId,
    kind: NoteKind,
    body: String,
    created_at: Timestamp,
    #[serde(default)]
    source: Option<NoteSource>,
}

/// [`crate::Store::notes`]: a task's notes in commit order.
pub(crate) async fn notes(store: &SurrealStore, id: &TaskId) -> StoreResult<Vec<Note>> {
    store
        .read(|tx| async move {
            let result = async {
                known_task(&tx, id).await?;
                notes_in(&tx, id).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// A task's notes in `tx`'s snapshot, `ORDER BY task_rev, task_seq, id`: each note's place
/// is its `note_added` event's, so the order is the commit order whatever the clock did.
async fn notes_in(tx: &Tx, id: &TaskId) -> Result<Vec<Note>, Fail> {
    let mut res = tx.run(Stmt::new(NOTES).bind(ID, task_record(id))).await?;
    notes_from(id, rows(&mut res, 0)?)
}

fn notes_from(id: &TaskId, rows: Vec<serde_json::Value>) -> Result<Vec<Note>, Fail> {
    rows.into_iter()
        .map(|row| {
            let n: NoteRow = decode(row)?;
            Ok(Note {
                task: id.clone(),
                author: n.author,
                kind: n.kind,
                body: n.body,
                created_at: n.created_at,
                source: n.source,
            })
        })
        .collect()
}

/// The note of task `id` made from `source`, if it has one.
pub(crate) async fn note_of_source(
    tx: &Tx,
    id: &TaskId,
    source: &NoteSource,
) -> Result<Option<Note>, Fail> {
    let stmt = Stmt::new(NOTE_OF_SOURCE)
        .bind(ID, task_record(id))
        .bind(SOURCE, source.to_string());
    let mut res = tx.run(stmt).await?;
    Ok(notes_from(id, rows(&mut res, 0)?)?.pop())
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

/// Who an event's stored `actor` names: an agent, or `musterd` itself; `None` for text that is
/// neither. The one decoder, for `events` and the change feed.
pub(crate) fn stored_actor(name: &str) -> Option<Actor> {
    match name {
        "reaper" => Some(Actor::System(SystemActor::Reaper)),
        "admin" => Some(Actor::System(SystemActor::Admin)),
        _ => name.parse::<AgentId>().ok().map(Actor::Agent),
    }
}

/// [`crate::Store::events`]: a task's events in commit order.
pub(crate) async fn events(store: &SurrealStore, id: &TaskId) -> StoreResult<Vec<HistoryEntry>> {
    store
        .read(|tx| async move {
            let result = async {
                known_task(&tx, id).await?;
                events_in(&tx, id).await
            }
            .await;
            (tx, result)
        })
        .await
}

/// A task's events in `tx`'s snapshot, `ORDER BY task_rev, task_seq` through the
/// `event_task` index.
async fn events_in(tx: &Tx, id: &TaskId) -> Result<Vec<HistoryEntry>, Fail> {
    let mut res = tx.run(Stmt::new(EVENTS).bind(ID, task_record(id))).await?;
    events_from(id, rows(&mut res, 0)?)
}

fn events_from(id: &TaskId, rows: Vec<serde_json::Value>) -> Result<Vec<HistoryEntry>, Fail> {
    rows.into_iter()
        .map(|row| {
            let e: EventRow = decode(row)?;
            // The schema's rule: a place exactly when there is a task, and these rows were
            // selected by their task.
            let (Some(task_rev), Some(seq)) = (e.task_rev, e.task_seq) else {
                return Err(BadRecord::Place.into());
            };
            Ok(HistoryEntry {
                id: EventId::new(e.key).map_err(|_| BadRecord::Key("event"))?,
                task: Some(EventTask {
                    id: id.clone(),
                    position: HistoryPosition { task_rev, seq },
                }),
                actor: stored_actor(&e.actor).ok_or(BadRecord::Actor)?,
                verb: e.verb,
                before: e.before,
                after: e.after,
                at: e.at,
            })
        })
        .collect()
}

/// An entry's place and size ([`NOTES_SIZED`], [`EVENTS_SIZED`]).
#[derive(Debug, Deserialize)]
struct SizedPlace {
    task_rev: Revision,
    task_seq: u16,
    size: u64,
}

/// The rows of one page of a task's history: `sized` for the places and sizes after the
/// cursor, then `in_page` for the rows [`history_cut`] keeps, and where the next starts.
async fn history_rows(
    tx: &Tx,
    id: &TaskId,
    page: HistoryRequest,
    bytes: NonZeroU64,
    sized: &'static str,
    in_page: &'static str,
) -> Result<(Vec<serde_json::Value>, Option<HistoryPosition>), Fail> {
    let (rev, seq) = page.after.map_or((0, 0), |at| (at.task_rev.get(), at.seq));
    let bound = |sql: &'static str| {
        Stmt::new(sql)
            .bind(ID, task_record(id))
            .bind(REV, i64::from(rev))
            .bind(SEQ, i64::from(seq))
    };
    // One past the limit, so that a full page knows whether another follows. 4.0.1 takes a
    // `LIMIT` of at most `u32::MAX`, more entries than a task can have.
    let one_more = i64::from(page.limit.get().saturating_add(1));
    let mut res = tx.run(bound(sized).bind(PAGE, one_more)).await?;
    let entries = rows(&mut res, 0)?
        .into_iter()
        .map(|row| {
            let e: SizedPlace = decode(row)?;
            let position = HistoryPosition {
                task_rev: e.task_rev,
                seq: e.task_seq,
            };
            Ok((position, e.size))
        })
        .collect::<Result<Vec<_>, Fail>>()?;
    let (keep, next) = history_cut(&entries, page.limit, bytes);
    let Some((last, _)) = entries.get(..keep).and_then(<[_]>::last) else {
        return Ok((Vec::new(), next));
    };
    let stmt = bound(in_page)
        .bind(TO_REV, i64::from(last.task_rev.get()))
        .bind(TO_SEQ, i64::from(last.seq));
    let mut res = tx.run(stmt).await?;
    Ok((rows(&mut res, 0)?, next))
}

/// [`crate::Store::show`]: the task, its edges one hop out, and the pages of its notes and
/// events that `request` asks for, in one read-only transaction, so they are one snapshot: a
/// write between them can't make the notes or events disagree with the task's `rev`.
pub(crate) async fn show(
    store: &SurrealStore,
    id: &TaskId,
    request: &ShowRequest,
) -> StoreResult<TaskSnapshot> {
    let request = *request;
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(SHOW).bind(ID, task_record(id))).await?;
                let mut row = rows(&mut res, 0)?
                    .into_iter()
                    .next()
                    .ok_or_else(|| not_found(Missing::Task(id.clone())))?;
                let edges = row
                    .as_object_mut()
                    .ok_or(BadRecord::NotObject)?
                    .remove("edges")
                    .ok_or(BadRecord::Key("link"))?;
                let task = stored_task(row)?;
                let mut found = BTreeSet::new();
                for ShowEdge { kind, edge } in decode::<Vec<ShowEdge>>(edges)? {
                    let (from, to) = edge.ends()?;
                    found.insert((kind, from, to));
                }
                let links = links_from(found)?;
                let bytes = request.bytes;
                let (notes, notes_next) = match request.notes {
                    Some(page) => {
                        let (rows, next) =
                            history_rows(&tx, id, page, bytes, NOTES_SIZED, NOTES_IN_PAGE).await?;
                        (notes_from(id, rows)?, next)
                    }
                    None => (Vec::new(), None),
                };
                let (events, events_next) = match request.events {
                    Some(page) => {
                        let (rows, next) =
                            history_rows(&tx, id, page, bytes, EVENTS_SIZED, EVENTS_IN_PAGE)
                                .await?;
                        (events_from(id, rows)?, next)
                    }
                    None => (Vec::new(), None),
                };
                let place = crate::roadmap::place(&tx, id, &links).await?;
                Ok(TaskSnapshot {
                    task,
                    links,
                    notes,
                    notes_next,
                    events,
                    events_next,
                    place,
                })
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

// After the queries' macros, which the tests use too.
#[cfg(test)]
#[path = "status_index_tests.rs"]
mod status_index_tests;

#[cfg(test)]
#[path = "history_page_tests.rs"]
mod history_page_tests;

#[cfg(test)]
#[path = "project_graph_read_tests.rs"]
mod project_graph_read_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_malformed_key_is_cut_short_on_a_character_boundary() {
        let page = [serde_json::json!({ "id": format!("task:{}", "é".repeat(1000)) })];
        let bad = MalformedTaskKeys::of(&page);
        let cut = format!("task:{}…", "é".repeat(KEY_CHARS - "task:".len()));
        assert_eq!((bad.count, bad.first), (1, vec![cut]));
    }
}
