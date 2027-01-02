//! The event archive's selection and delete (roadmap B3; docs/backup-and-recovery.md, "Event
//! retention").
//!
//! The two are separate calls so the archive job writes the selected events out, compressed,
//! encrypted and synced, before it deletes them. Both work from one cut-off,
//! [`event_archive_cutoff`] of `musterd`'s clock, and both leave up to five of every task's
//! events in the database, whatever their age: its newest (the highest
//! `(task_rev, task_seq)`), and its newest that records its status
//! ([`muster_core::EventVerb::records_status`]), its procedure run (`records_run`), its
//! decisions (`records_decisions`) and its place in the plan (`records_place`), which `verify`
//! compares the task with ([`Kept`]).
//!
//! **No statement asks for each event whether a later one is there.** SurrealDB 4.0.1 answers
//! such a subquery by reading the whole table, for each event (docs/data-model.md, "The archive's
//! later events migration"). So the selection reads the events in the order of `event_task`, in
//! which each task's come together, and judges a task once it has all of them ([`walk`]). It goes
//! task by task, and not by age, and says where it stopped.
//!
//! The delete writes the cut-off to `event_archive:run`, and beside it, for each task, which of
//! its events stay. It deletes the events and removes those records again, in one transaction.
//! The guard allows a delete only below that record's cut-off, and only while that cut-off is
//! past the 365-day retention by SurrealDB's own clock too, by less than a minute, so no other
//! delete of an event gets through. It doesn't take the archive's word for what stays: it reads
//! the events named, by their ids, and allows a delete only if they show a later event of each
//! kind (`schema/migrations/0021_event_archive_later.surql`). Before it writes the records, the
//! delete checks the clocks, the rule, and that no such record is left committed, so that each
//! ends in an error of its own and not as the guard's `THROW`.

use core::num::NonZeroU32;
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{EventId, EventTask, EventVerb, HistoryEntry, HistoryPosition, Revision, TaskId};
use serde::Deserialize;
use surrealdb::types::{Array, Datetime, Object, RecordId, RecordIdKey, SurrealValue as _, Value};
use tokio::time::Instant;

use crate::read::{BadRecord, stored_actor, task_id, task_record};
use crate::request::CountOverflow;
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, page_budget, to_datetime};
use crate::{ArchivableEvents, StoreError, StoreResult, event_archive_cutoff};

const CUTOFF: Param = Param::new("cutoff");
const IDS: Param = Param::new("ids");
const LIMIT: Param = Param::new("limit");
const FROM_TASK: Param = Param::new("from_task");
const SKIP: Param = Param::new("skip");
const TASKS: Param = Param::new("tasks");
const LATER: Param = Param::new("later");

/// The most events one batch takes, whatever larger limit was asked for.
const SELECT_BATCH: u32 = 1000;
/// The most candidates one statement sizes.
const SIZE_BATCH: usize = 16;
/// Covers the columns outside the snapshots, including the projected event and task keys.
const ROW_OVERHEAD: u64 = 1024;

/// How long the archive's selection may take, all its statements included: under the 30
/// seconds `musterd admin` waits for a reply on the admin socket.
pub const ARCHIVE_SELECT_TIMEOUT: Duration = Duration::from_secs(24);
/// How long each of the selection's statements may take, rather than the store's
/// [`crate::ConnectOptions::transaction_timeout`] for all of them: a page of the walk reads its
/// events whole, so a run of events of tens of megabytes makes it slow (16 of 58 MB: 1.5 to
/// 1.8 s; GitHub #530).
const SELECT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(8);
/// How long each transaction of the archive's delete may take, its retries included: the check
/// of every id, then each batch's delete. More than a store call's
/// [`crate::ConnectOptions::transaction_timeout`], since both read the events whole, and an
/// event of 58 MB has taken a delete past it on a stalled machine (GitHub #530).
pub const ARCHIVE_DELETE_TIMEOUT: Duration = Duration::from_secs(8);

/// How the selection walks the events: how many a page has, and after how long it begins no
/// other page but says where to go on from. It always judges a task first, so a walk that is
/// sent on comes to its end.
#[derive(Debug, Clone, Copy)]
struct Pace {
    page: usize,
    time: Duration,
}

/// Well inside [`ARCHIVE_SELECT_TIMEOUT`], which also has to hold the sizing and the full read.
const PACE: Pace = Pace {
    page: 5000,
    time: Duration::from_secs(8),
};

/// How many bytes the selection reads in one reply, from
/// [`crate::ConnectOptions::max_reply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Budgets {
    /// Of several events together: 8 MiB at the default 64 MiB limit, as a page of the change
    /// feed ([`page_budget`]).
    page: u64,
    /// Of one event in a batch of its own: fifteen sixteenths of the limit, 60 MiB at 64 MiB.
    /// The rest is headroom for the CBOR envelope and the extra tags the SDK's CBOR variant
    /// can use for typed numbers.
    single_event: u64,
}

impl Budgets {
    fn new(max_reply: u64) -> Self {
        Self {
            page: page_budget(max_reply),
            single_event: max_reply - max_reply / 16,
        }
    }
}

/// The most tasks whose events one statement seeks. SurrealDB 4.0.1 seeks each value of an `IN`
/// only up to 32 of them (`MAX_IN_EXPANSION_SIZE`), and reads the whole table for more.
pub(crate) const SOUGHT: usize = 32;

/// How many events one delete transaction takes, well inside [`ARCHIVE_DELETE_TIMEOUT`].
const DELETE_BATCH: usize = 500;

/// The kinds of event of which a task keeps its newest: any event, and those that record its
/// status, its run, its decisions and its place.
const KINDS: [fn(EventVerb) -> bool; 5] = [
    |_| true,
    EventVerb::records_status,
    EventVerb::records_run,
    EventVerb::records_decisions,
    EventVerb::records_place,
];

/// Whether a record of the archive's is already there, committed by some other write, and
/// whether `$cutoff` is past the retention by SurrealDB's clock, by less than the guard's minute.
const MARKER: &str = "RETURN [(SELECT VALUE id FROM event_archive LIMIT 1) != [], \
    $cutoff <= time::now() - 365d AND $cutoff > time::now() - 365d - 1m];";

/// What a [`Brief`] is read from.
macro_rules! brief {
    () => {
        "SELECT id, record::id(id) AS key, IF task != NONE { record::id(task) } ELSE { NONE } \
         AS task_key, task, task_rev, task_seq, verb, at FROM "
    };
}

/// The old events of no task, by `at`, then id. Nothing keeps them. `event_task` seeks them.
const NO_TASK: &str = concat!(
    brief!(),
    "event WHERE task = NONE AND at < $cutoff ORDER BY at, id LIMIT $limit"
);

/// A page of every task's events, whatever their age, in the order of `event_task`: from
/// `$from_task` on, past the `$skip` of its events already read.
const WALK: &str = concat!(
    brief!(),
    "event WHERE task >= $from_task ORDER BY task, task_rev, task_seq LIMIT $limit START $skip"
);

/// Those of `$ids` that are still there.
const NAMED: &str = concat!(brief!(), "$ids");

/// Every event of each of `$tasks`, at most [`SOUGHT`] of them, sought by `event_task`.
const HISTORIES: &str = concat!(brief!(), "event WHERE task IN $tasks");

/// The size of each of `$ids`, in their order: the two snapshots account for most of a row's
/// size on the SDK's CBOR connection. A subquery each, so that SurrealDB holds each event once,
/// though still all of `$ids` together: one `SELECT ... FROM $ids` held them several times over,
/// and 16 of 40 MB got it killed at its `MemoryMax=1536M` (GitHub #530). [`sized_prefix`] keeps
/// a run of large events to one a statement.
const SIZES: &str = "RETURN array::map($ids, |$id| \
     (SELECT VALUE bytes::len(encoding::cbor::encode([before, after])) FROM ONLY $id))";

/// Only the whole rows that fit the reply budget, by `at`, then id.
const SELECT: &str = "SELECT *, record::id(id) AS key, \
     IF task != NONE { record::id(task) } ELSE { NONE } AS task_key \
     FROM $ids ORDER BY at, id";

/// The archive's delete: the only `DELETE` of an event in the store. It answers each deleted
/// event's id and not the event, so that no list of ids, however large the events it names,
/// outgrows a reply. The guard reads the cut-off from `event_archive:run`, and from a record for
/// each task (`$later`) which of its events stay. None of them outlives the transaction. They are
/// a `CREATE` and an `INSERT`, so a record some other write left behind fails the archive loudly
/// instead of being reused.
const DELETE: &str = "CREATE event_archive:run SET cutoff = $cutoff RETURN NONE; \
    INSERT INTO event_archive $later RETURN NONE; \
    DELETE $ids RETURN VALUE record::id($before.id); \
    DELETE event_archive RETURN NONE;";

/// Where a stored event falls in its task's history. The schema's rule: it has such a place
/// exactly when it has a task.
fn place(
    task_key: Option<(String, u32)>,
    task_rev: Option<Revision>,
    task_seq: Option<u16>,
) -> Result<Option<EventTask>, BadRecord> {
    match (task_key, task_rev, task_seq) {
        (Some(key), Some(task_rev), Some(seq)) => Ok(Some(EventTask {
            id: task_id(key)?,
            position: HistoryPosition { task_rev, seq },
        })),
        (None, None, None) => Ok(None),
        _ => Err(BadRecord::Place),
    }
}

#[derive(Debug, Deserialize)]
struct BriefRow {
    key: String,
    task_key: Option<(String, u32)>,
    task_rev: Option<Revision>,
    task_seq: Option<u16>,
    verb: EventVerb,
    at: Timestamp,
}

/// What the archive judges an event by: all of it but what it says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Brief {
    id: EventId,
    task: Option<EventTask>,
    verb: EventVerb,
    at: Timestamp,
}

impl Brief {
    fn of(row: BriefRow) -> Result<Self, BadRecord> {
        Ok(Self {
            id: EventId::new(row.key).map_err(|_| BadRecord::Key("event"))?,
            task: place(row.task_key, row.task_rev, row.task_seq)?,
            verb: row.verb,
            at: row.at,
        })
    }

    fn task_id(&self) -> Option<&TaskId> {
        self.task.as_ref().map(|task| &task.id)
    }
}

/// The events of one task that stay, whatever their age: its newest of each of [`KINDS`].
#[derive(Debug, PartialEq, Eq)]
struct Kept(BTreeSet<EventId>);

impl Kept {
    /// Of all of a task's events.
    fn of(events: &[Brief]) -> Self {
        let newest = |records: fn(EventVerb) -> bool| {
            events
                .iter()
                .filter(|event| records(event.verb))
                .max_by_key(|event| event.task.as_ref().map(|task| task.position))
        };
        let kept = KINDS.into_iter().filter_map(newest);
        Self(kept.map(|event| event.id.clone()).collect())
    }

    fn holds(&self, event: &Brief) -> bool {
        self.0.contains(&event.id)
    }
}

#[derive(Debug, Deserialize)]
struct EventRow {
    key: String,
    task_key: Option<(String, u32)>,
    task_rev: Option<Revision>,
    task_seq: Option<u16>,
    actor: String,
    verb: EventVerb,
    before: Option<serde_json::Value>,
    after: Option<serde_json::Value>,
    at: Timestamp,
}

impl EventRow {
    fn entry(self) -> Result<HistoryEntry, Fail> {
        Ok(HistoryEntry {
            id: EventId::new(self.key).map_err(|_| BadRecord::Key("event"))?,
            task: place(self.task_key, self.task_rev, self.task_seq)?,
            actor: stored_actor(&self.actor).ok_or(BadRecord::Actor)?,
            verb: self.verb,
            before: self.before,
            after: self.after,
            at: self.at,
        })
    }
}

/// An event from a row of its fields, with `key` and `task_key` its own record's key and its
/// task's.
pub(crate) fn event_entry(row: serde_json::Value) -> Result<HistoryEntry, Fail> {
    let row: EventRow = serde_json::from_value(row).map_err(BadRecord::Fields)?;
    row.entry()
}

fn rows(res: &mut surrealdb::IndexedResults, index: usize) -> Result<Vec<serde_json::Value>, Fail> {
    Ok(res.take(index)?)
}

fn event_record(id: &EventId) -> RecordId {
    RecordId::new("event", id.as_str())
}

fn event_id(record: &RecordId) -> Result<EventId, BadRecord> {
    match &record.key {
        RecordIdKey::String(key) => EventId::new(key.clone()).ok(),
        _ => None,
    }
    .ok_or(BadRecord::Key("event"))
}

fn unavailable(error: impl core::error::Error + Send + Sync + 'static) -> StoreError {
    StoreError::Unavailable(Box::new(error))
}

/// What `stmt` reads, in its order.
async fn briefs(tx: &Tx, stmt: Stmt) -> Result<Vec<Brief>, Fail> {
    let mut res = tx.run(stmt).await?;
    rows(&mut res, 0)?
        .into_iter()
        .map(|row| {
            let row: BriefRow = serde_json::from_value(row).map_err(BadRecord::Fields)?;
            Ok(Brief::of(row)?)
        })
        .collect()
}

/// A count as SurrealDB takes it.
fn int(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Below every task: no project's key is empty.
fn before_tasks() -> RecordId {
    let key: Array = vec![Value::String(String::new()), 0_i64.into_value()].into();
    RecordId::new("task", key)
}

/// What a [`walk`] found.
#[derive(Debug, PartialEq, Eq)]
struct Found {
    /// The events the archive may take: first those of no task, by `at`, then id, then each
    /// task's, in the order of `event_task`.
    events: Vec<Brief>,
    /// The first task it didn't judge, if it stopped for the time.
    unread: Option<TaskId>,
}

/// Walks every task's events from `from` on, or from the start with those of no task, until it
/// has found more than `wanted` the archive may take, or there are no more, or its time is up.
async fn walk(
    tx: &Tx,
    cutoff: Timestamp,
    from: Option<&TaskId>,
    wanted: usize,
    pace: Pace,
) -> Result<Found, Fail> {
    let begun = Instant::now();
    let mut events = if from.is_none() {
        let old = Stmt::new(NO_TASK)
            .bind(CUTOFF, to_datetime(cutoff).map_err(unavailable)?)
            .bind(LIMIT, int(wanted + 1));
        tx.within(SELECT_STATEMENT_TIMEOUT, briefs(tx, old)).await?
    } else {
        Vec::new()
    };
    let mut start = from.map_or_else(before_tasks, task_record);
    // The events read so far of the task the walk is in: a page may end inside one.
    let mut task: Vec<Brief> = Vec::new();
    let mut judged = false;
    while events.len() <= wanted {
        let stmt = Stmt::new(WALK)
            .bind(FROM_TASK, start)
            .bind(SKIP, int(task.len()))
            .bind(LIMIT, int(pace.page));
        let read = tx
            .within(SELECT_STATEMENT_TIMEOUT, briefs(tx, stmt))
            .await?;
        let full = read.len() >= pace.page;
        for event in read {
            if task
                .last()
                .is_some_and(|last| last.task_id() != event.task_id())
            {
                events.extend(archivable(core::mem::take(&mut task), cutoff));
                judged = true;
            }
            task.push(event);
        }
        let Some(at) = task.last().and_then(Brief::task_id).filter(|_| full) else {
            events.extend(archivable(task, cutoff));
            break;
        };
        if judged && begun.elapsed() >= pace.time {
            let unread = Some(at.clone());
            return Ok(Found { events, unread });
        }
        start = task_record(at);
    }
    Ok(Found {
        events,
        unread: None,
    })
}

/// Those of a task's events that the archive may take; `task` holds all of them.
fn archivable(task: Vec<Brief>, cutoff: Timestamp) -> impl Iterator<Item = Brief> {
    let kept = Kept::of(&task);
    task.into_iter()
        .filter(move |event| event.at < cutoff && !kept.holds(event))
}

/// [`crate::Store::archivable_events`]: one snapshot, held for up to
/// [`ARCHIVE_SELECT_TIMEOUT`], each statement within [`SELECT_STATEMENT_TIMEOUT`].
pub(crate) async fn archivable_events(
    store: &SurrealStore,
    now: Timestamp,
    from: Option<&TaskId>,
    limit: NonZeroU32,
) -> StoreResult<ArchivableEvents> {
    select(store, now, from, limit, PACE).await
}

async fn select(
    store: &SurrealStore,
    now: Timestamp,
    from: Option<&TaskId>,
    limit: NonZeroU32,
    pace: Pace,
) -> StoreResult<ArchivableEvents> {
    let cutoff = event_archive_cutoff(now);
    let wanted = usize::try_from(limit.get().min(SELECT_BATCH))
        .map_err(|_| StoreError::Unavailable(Box::new(CountOverflow)))?;
    let budgets = Budgets::new(store.max_reply());
    store
        .read_snapshot(ARCHIVE_SELECT_TIMEOUT, |tx, _| async move {
            let result = async {
                let found = walk(&tx, cutoff, from, wanted, pace).await?;
                let mut ids: Vec<RecordId> =
                    found.events.iter().map(|e| event_record(&e.id)).collect();
                let candidates = &ids[..ids.len().min(wanted)];
                let keep = sized_prefix(candidates, budgets, |ids| sizes(&tx, ids)).await?;
                // The next batch starts with the task of the first event this one leaves.
                let (has_more, next) = match found.events.get(keep) {
                    Some(left) => (true, left.task_id().cloned()),
                    None => (found.unread.is_some(), found.unread),
                };
                ids.truncate(keep);
                let events = if ids.is_empty() {
                    Vec::new()
                } else {
                    let select = Stmt::new(SELECT).bind(IDS, ids);
                    let mut res = tx.within(SELECT_STATEMENT_TIMEOUT, tx.run(select)).await?;
                    rows(&mut res, 0)?
                        .into_iter()
                        .map(|row| {
                            let row: EventRow =
                                serde_json::from_value(row).map_err(BadRecord::Fields)?;
                            row.entry()
                        })
                        .collect::<Result<Vec<_>, Fail>>()?
                };
                Ok(ArchivableEvents {
                    cutoff,
                    events,
                    has_more,
                    next,
                })
            }
            .await;
            (tx, result)
        })
        .await
}

/// The size of each of `ids`' events, in their order ([`SIZES`]).
async fn sizes(tx: &Tx, ids: Vec<RecordId>) -> Result<Vec<u64>, Fail> {
    let sizes = Stmt::new(SIZES).bind(IDS, ids);
    let mut res = tx.within(SELECT_STATEMENT_TIMEOUT, tx.run(sizes)).await?;
    Ok(res.take(0)?)
}

/// How many of `ids`, the first candidates, fit `budgets`; `sizes` reads their sizes, in the
/// same snapshot as their full read.
///
/// Sizing an event reads it whole, so this sizes the first alone, then twice as many at a time,
/// up to [`SIZE_BATCH`], and none once the page is full: a run of large events is sized one a
/// call and not sixteen (GitHub #530).
async fn sized_prefix<F, Fut>(
    ids: &[RecordId],
    budgets: Budgets,
    mut sizes: F,
) -> Result<usize, Fail>
where
    F: FnMut(Vec<RecordId>) -> Fut,
    Fut: Future<Output = Result<Vec<u64>, Fail>>,
{
    let mut used = 0_u64;
    let mut keep = 0;
    let mut batch = 1;
    while used < budgets.page && keep < ids.len() {
        let asked = &ids[keep..ids.len().min(keep + batch)];
        for (size, id) in sizes(asked.to_vec()).await?.into_iter().zip(asked) {
            let bytes = size.saturating_add(ROW_OVERHEAD);
            let next = used.saturating_add(bytes);
            if keep != 0 && next > budgets.page {
                return Ok(keep);
            }
            if bytes > budgets.single_event {
                let id = event_id(id)?;
                return Err(StoreError::EventTooLarge { id, bytes }.into());
            }
            used = next;
            keep += 1;
        }
        batch = SIZE_BATCH.min(batch * 2);
    }
    Ok(keep)
}

/// [`crate::Store::delete_archived_events`]: checks every id in one read-only snapshot, then
/// deletes them [`DELETE_BATCH`] at a time, each transaction within
/// [`ARCHIVE_DELETE_TIMEOUT`]. Nothing but this delete removes an event and a
/// commit only adds later ones, so an id the check passed stays deletable; were it not, the
/// guard would refuse its batch whole.
pub(crate) async fn delete_archived_events(
    store: &SurrealStore,
    now: Timestamp,
    ids: &[EventId],
) -> StoreResult<u64> {
    // One cut-off, from `musterd`'s clock, taken before anything is deleted.
    let cutoff = event_archive_cutoff(now);
    let marker = to_datetime(cutoff).map_err(unavailable)?;
    let mut seen = BTreeSet::new();
    let batches: Vec<Vec<RecordId>> = ids
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .map(event_record)
        .collect::<Vec<_>>()
        .chunks(DELETE_BATCH)
        .map(<[RecordId]>::to_vec)
        .collect();
    if batches.is_empty() {
        return Ok(0);
    }

    let checked = &batches;
    store
        .read_within(ARCHIVE_DELETE_TIMEOUT, |tx| async move {
            let result = async {
                for batch in checked {
                    later(&tx, batch, cutoff).await?;
                }
                Ok(())
            }
            .await;
            (tx, result)
        })
        .await?;

    let mut deleted = 0_u64;
    for batch in &batches {
        let n = store
            .write_within(ARCHIVE_DELETE_TIMEOUT, |tx| async move {
                let result = async {
                    // The marker and the clocks, then the batch again, in the transaction
                    // that deletes it: a refusal here is typed, not the guard's `THROW`.
                    marker_free(&tx, marker).await?;
                    let later = later(&tx, batch, cutoff).await?;
                    let later: Vec<Value> = later
                        .iter()
                        .map(|(task, kept)| later_row(task, kept, marker))
                        .collect();
                    // The deletes are changes in `event`'s feed too.
                    tx.wrote_feed();
                    let mut res = tx
                        .run(
                            Stmt::new(DELETE)
                                .bind(CUTOFF, marker)
                                .bind(LATER, later)
                                .bind(IDS, batch.clone()),
                        )
                        .await?;
                    let gone = rows(&mut res, 2)?.len();
                    u64::try_from(gone)
                        .map_err(|_| Fail::Store(StoreError::Unavailable(Box::new(CountOverflow))))
                }
                .await;
                (tx, result)
            })
            .await?;
        deleted = deleted
            .checked_add(n)
            .ok_or_else(|| StoreError::Unavailable(Box::new(CountOverflow)))?;
    }
    Ok(deleted)
}

/// Refuses with [`StoreError::ArchiveMarkerLeft`] if a marker is left committed, and with
/// [`StoreError::ArchiveClock`] if the guard would refuse `cutoff` by SurrealDB's clock.
async fn marker_free(tx: &Tx, cutoff: Datetime) -> Result<(), Fail> {
    let mut res = tx.run(Stmt::new(MARKER).bind(CUTOFF, cutoff)).await?;
    let found: Vec<bool> = res.take(0)?;
    match found.as_slice() {
        [false, true] => Ok(()),
        [true, _] => Err(Fail::Store(StoreError::ArchiveMarkerLeft)),
        _ => Err(Fail::Store(StoreError::ArchiveClock)),
    }
}

/// Asks for every event of `tasks`, at most [`SOUGHT`] of them.
fn histories_of(tasks: &[RecordId]) -> Stmt {
    Stmt::new(HISTORIES).bind(TASKS, tasks.to_vec())
}

/// Which events of their tasks stay beside `ids`, for the guard. Refuses with
/// [`StoreError::Retained`] if `ids` holds one the archive may not delete: one no older than the
/// cut-off, or one of those that stay. An id no longer there is passed over.
async fn later(
    tx: &Tx,
    ids: &[RecordId],
    cutoff: Timestamp,
) -> Result<BTreeMap<TaskId, Kept>, Fail> {
    let named = briefs(tx, Stmt::new(NAMED).bind(IDS, ids.to_vec())).await?;
    let tasks: BTreeSet<&TaskId> = named.iter().filter_map(Brief::task_id).collect();
    let tasks: Vec<RecordId> = tasks.into_iter().map(task_record).collect();
    let mut histories: BTreeMap<TaskId, Vec<Brief>> = BTreeMap::new();
    for tasks in tasks.chunks(SOUGHT) {
        for event in briefs(tx, histories_of(tasks)).await? {
            if let Some(task) = event.task_id() {
                histories.entry(task.clone()).or_default().push(event);
            }
        }
    }
    let kept: BTreeMap<TaskId, Kept> = histories
        .into_iter()
        .map(|(task, events)| (task, Kept::of(&events)))
        .collect();
    let stays = |event: &Brief| {
        let kept = event.task_id().and_then(|task| kept.get(task));
        event.at >= cutoff || kept.is_some_and(|kept| kept.holds(event))
    };
    match named.into_iter().find(stays) {
        None => Ok(kept),
        Some(event) => Err(Fail::Store(StoreError::Retained(event.id))),
    }
}

/// The record that names, for the guard, the events of `task` that stay: its key is the task's.
fn later_row(task: &TaskId, kept: &Kept, cutoff: Datetime) -> Value {
    let later: Vec<RecordId> = kept.0.iter().map(event_record).collect();
    let mut row = Object::new();
    row.insert("id", RecordId::new("event_archive", task_record(task).key));
    row.insert("cutoff", cutoff);
    row.insert("later", later);
    Value::Object(row)
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU32;
    use core::time::Duration;
    use std::collections::BTreeSet;

    use jiff::Timestamp;
    use muster_core::{EventVerb, TaskId};
    use surrealdb::types::RecordId;

    use super::{
        Budgets, CUTOFF, FROM_TASK, KINDS, LIMIT, MARKER, NO_TASK, PACE, Pace, ROW_OVERHEAD,
        SIZE_BATCH, SKIP, SOUGHT, WALK, before_tasks, histories_of, select, sized_prefix,
    };
    use crate::read::task_record;
    use crate::surreal::tests::{mem_store, raw};
    use crate::surreal::{Stmt, to_datetime};
    use crate::test_runtime::run;

    #[test]
    fn budgets_match_production_defaults_and_scale_with_max_reply() {
        let budgets = |page, single_event| Budgets { page, single_event };
        let default = u64::try_from(crate::MAX_REPLY).unwrap();
        assert_eq!(Budgets::new(default), budgets(8 << 20, 60 << 20));
        assert_eq!(Budgets::new(1 << 20), budgets(128 << 10, 960 << 10));
        for cap in [0, 1, 15, 16, 4096, 1 << 20, default, u64::MAX] {
            let Budgets { page, single_event } = Budgets::new(cap);
            assert!(
                page <= single_event && single_event <= cap,
                "{cap}: ({page}, {single_event})"
            );
        }
    }

    /// How many of events of `sizes` bytes a batch keeps, and how many each call sized.
    async fn sized(sizes: &[u64]) -> (usize, Vec<usize>) {
        let ids: Vec<RecordId> = (0..sizes.len())
            .map(|n| RecordId::new("event", format!("{n}")))
            .collect();
        let budgets = Budgets::new(u64::try_from(crate::MAX_REPLY).unwrap());
        let mut calls = Vec::new();
        let mut read = sizes.iter().copied();
        let keep = sized_prefix(&ids, budgets, |asked| {
            // Or the loop never ends, and `calls` grows until memory runs out.
            assert!(!asked.is_empty(), "a call that sizes nothing");
            calls.push(asked.len());
            let sizes: Vec<u64> = read.by_ref().take(asked.len()).collect();
            async move { Ok(sizes) }
        })
        .await
        .unwrap();
        (keep, calls)
    }

    /// Each call reads the events it sizes whole, so of a run of large ones the first alone is
    /// sized, which fills its batch, and small ones are sized many a call (GitHub #530).
    #[tokio::test]
    async fn a_run_of_large_events_is_sized_one_at_a_time() {
        const MB: u64 = 1_000_000;
        assert_eq!(sized(&[58 * MB; 16]).await, (1, vec![1]));
        assert_eq!(sized(&[9 * MB; 16]).await, (1, vec![1]));
        assert_eq!(sized(&[3 * MB; 16]).await, (2, vec![1, 2]));
        // Exactly the page's budget: full, and nothing after it is sized.
        assert_eq!(sized(&[(8 << 20) - ROW_OVERHEAD; 2]).await, (1, vec![1]));
        // Exactly one event's budget, 60 MiB: a batch of its own, not too large.
        assert_eq!(sized(&[(60 << 20) - ROW_OVERHEAD]).await, (1, vec![1]));
        let (keep, calls) = sized(&[100; 100]).await;
        assert_eq!((keep, calls.iter().sum()), (100, 100));
        assert_eq!(calls[..5], [1, 2, 4, 8, SIZE_BATCH]);
        assert_eq!(sized(&[]).await, (0, vec![]));
    }

    /// Each statement that reads events by their tasks seeks or follows `event_task`, whether it is
    /// given one task, as for a large event's own delete, or as many as it may be: none scans the
    /// table, and the walk sorts nothing. One task more than [`SOUGHT`] would.
    #[test]
    fn the_archives_reads_follow_the_index() {
        run(|| async {
            let conn = raw(&mem_store().await);
            let uwb = |n: u32| task_record(&format!("uwb-{n}").parse().unwrap());
            let cutoff = to_datetime("2026-01-01T00:00:00Z".parse().unwrap()).unwrap();
            let walk = Stmt::new(WALK)
                .bind(FROM_TASK, before_tasks())
                .bind(SKIP, 2_i64)
                .bind(LIMIT, 10_i64);
            let no_task = Stmt::new(NO_TASK).bind(CUTOFF, cutoff).bind(LIMIT, 10_i64);
            let of = |tasks: usize| {
                let tasks: Vec<RecordId> = (1..).map(uwb).take(tasks).collect();
                histories_of(&tasks)
            };
            for (sql, stmt) in [
                (WALK, walk),
                (NO_TASK, no_task),
                ("many tasks", of(SOUGHT)),
                ("one task", of(1)),
            ] {
                let plan = conn.explain(stmt).await;
                assert!(plan.contains("index: event_task"), "{sql}\n{plan}");
                assert!(!plan.contains("TableScan"), "{sql}\n{plan}");
                let walks = sql == WALK;
                assert!(!(walks && plan.contains("Sort")), "{plan}");
                assert_eq!(plan.contains("offset: "), walks, "{sql}\n{plan}");
            }
            let plan = conn.explain(of(SOUGHT + 1)).await;
            assert!(plan.contains("TableScan"), "{plan}");
        });
    }

    /// Old events of `uwb-1` to `uwb-4`, each but its task's newest the archive's to take: none
    /// of the first's, then 6, 1 and 1.
    const HISTORY: &str = "FOR $task IN [[1, 1], [2, 7], [3, 2], [4, 2]] { \
        FOR $rev IN 1..=$task[1] { \
        CREATE event SET task = type::record('task', ['uwb', $task[0]]), task_rev = $rev, \
        task_seq = 0, actor = 'mac:a', machine = 'mac', verb = 'edited', \
        at = time::now() - 400d RETURN NONE; }; };";

    /// A selection that is out of time says from which task to go on, always a later one, so that
    /// going on as often as it takes finds what one call does. Here its time is up at once, and a
    /// page is shorter than one task's history.
    #[test]
    fn a_selection_out_of_time_goes_on_from_the_task_it_names() {
        run(|| async {
            let store = mem_store().await;
            raw(&store).run_text(HISTORY).await.unwrap();
            let now = Timestamp::now();
            let most = NonZeroU32::new(1000).unwrap();
            let hurried = Pace {
                page: 3,
                time: Duration::ZERO,
            };
            let mut batches = Vec::new();
            let mut found = BTreeSet::new();
            let mut from: Option<TaskId> = None;
            loop {
                let batch = select(&store, now, from.as_ref(), most, hurried)
                    .await
                    .unwrap();
                let next = batch.next.as_ref().map(ToString::to_string);
                assert_eq!(batch.has_more, next.is_some());
                batches.push((batch.events.len(), next));
                found.extend(batch.events.into_iter().map(|event| event.id));
                from = batch.next;
                if from.is_none() {
                    break;
                }
            }
            let next = |task: &str| Some(task.to_owned());
            assert_eq!(
                batches,
                [
                    (0, next("uwb-2")),
                    (6, next("uwb-3")),
                    (1, next("uwb-4")),
                    (1, None)
                ]
            );
            let whole = select(&store, now, None, most, PACE).await.unwrap();
            assert!(!whole.has_more);
            let whole: BTreeSet<_> = whole.events.into_iter().map(|event| event.id).collect();
            assert_eq!((whole.len(), &whole), (8, &found));

            // A batch that is full ends inside a task, and the next one starts with it again.
            let full = select(&store, now, None, NonZeroU32::new(4).unwrap(), PACE)
                .await
                .unwrap();
            assert_eq!((full.events.len(), full.has_more), (4, true));
            assert_eq!(full.next.unwrap().to_string(), "uwb-2");
        });
    }

    /// The guard as the last migration that defines it leaves it.
    const GUARD: &str = include_str!("../../../schema/migrations/0021_event_archive_later.surql");

    /// With its whitespace collapsed, so that SQL wrapped differently still compares.
    fn flat(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The verbs quoted in `sql` up to the end of the list it starts in.
    fn listed(sql: &str) -> BTreeSet<&str> {
        let list = sql.split(']').next().unwrap();
        list.split('\'').skip(1).step_by(2).collect()
    }

    /// The guard asks for a later event of each of [`KINDS`], by lists that are exactly the verbs
    /// that record it, and asks it of the events that the archive named, by their ids.
    #[test]
    fn the_guard_keeps_events_by_the_archives_rule() {
        let last = crate::schema::MIGRATIONS
            .iter()
            .rfind(|m| m.text().contains("append_only ON event"));
        assert_eq!(last.unwrap().text(), GUARD);
        let guard = flat(GUARD);
        for each in [
            "(type::record('event_archive', record::id($before.task)).later ?? []) \
             [WHERE task = $before.task AND ",
            "AND (task_rev > $before.task_rev OR (task_rev = $before.task_rev \
             AND task_seq > $before.task_seq))] != []",
        ] {
            assert_eq!(guard.matches(each).count(), KINDS.len(), "{each}");
        }
        let kinds: Vec<BTreeSet<&str>> = guard
            .split("$before.verb NOT IN [")
            .skip(1)
            .map(|kind| {
                let (_, later) = kind.split_once("AND verb IN [").unwrap();
                assert_eq!(listed(kind), listed(later));
                listed(kind)
            })
            .collect();
        let core = KINDS[1..].iter().map(|records| {
            let verbs = EventVerb::ALL.into_iter().filter(|verb| records(*verb));
            verbs.map(EventVerb::as_str).collect::<BTreeSet<&str>>()
        });
        assert_eq!(kinds, core.collect::<Vec<_>>());
    }

    /// The guard allows the cut-offs the delete checks for before it writes the marker.
    #[test]
    fn the_guard_bounds_the_cutoff_as_the_delete_checks_it() {
        let checked = MARKER
            .split_once(" != [], ")
            .and_then(|(_, rest)| rest.strip_suffix("];"))
            .unwrap()
            .replace("$cutoff", "event_archive:run.cutoff");
        assert!(flat(GUARD).contains(&flat(&checked)), "{checked}");
    }

    /// The schema's verbs are [`EventVerb::ALL`], so what is built from `ALL` misses none.
    #[test]
    fn the_schemas_verbs_are_the_cores() {
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../../../schema/expected.json")).unwrap();
        let field = expected["tables"]["event"]["fields"]["verb"]
            .as_str()
            .unwrap();
        let schema: BTreeSet<&str> = field.split('\'').skip(1).step_by(2).collect();
        let core: BTreeSet<&str> = EventVerb::ALL.iter().map(|v| v.as_str()).collect();
        assert_eq!(schema, core);
    }
}
