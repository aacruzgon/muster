//! The notifier and search keeper's compact feed. Normal events have their original ids
//! and commit stamps; an import has just its new project keys. The public stream continues
//! to read the original tables. All paging and the follower's overlap rules still apply.

use core::num::NonZeroU32;
use core::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_core::{ProjectKey, Versionstamp};
use surrealdb::types::{Datetime, RecordId, RecordIdKey, SurrealValue, Value};

use crate::request::CountOverflow;
use crate::surreal::{Fail, FeedTable, Param, Stmt, SurrealStore, Tx, page_budget, to_datetime};
use crate::{ChangeSet, StoreError, StoreResult};

use super::{
    BadFeed, CallDeadline, ChangeRow, DEFINITIONS, EventRecord, FeedPaging, MAX_CHANGE_SETS,
    Prefix, TABLE_ENDED, entries, page, wire_size,
};

/// One compact record: either a normal event, or an import's new projects.
#[derive(Debug, SurrealValue)]
struct BackgroundRecord {
    entry: Option<EventRecord>,
    projects: Vec<String>,
    legacy: Option<bool>,
    task: Option<RecordId>,
}

fn compact(row: ChangeRow) -> Option<ChangeSet> {
    let stamp = row.versionstamp;
    let mut set = ChangeSet {
        versionstamp: Versionstamp::from_raw(stamp),
        entries: Vec::new(),
        projects: Vec::new(),
    };
    let mut boundary = false;
    for change in row.changes {
        // As `entries` does for the public feed: a change that doesn't decode is a bug,
        // logged and skipped, so it can't stop both readers at its commit for 30 days.
        if let Err(e) = compact_change(stamp, change, &mut set, &mut boundary) {
            boundary = true;
            tracing::error!(
                versionstamp = stamp,
                error = %e,
                "a change in the compact feed doesn't decode; skipped"
            );
        }
    }
    // The migration boundary lets a legacy cursor leave the old feed even when no new
    // event follows it. Otherwise an idle upgraded server would reread its legacy prefix.
    (boundary || !set.entries.is_empty() || !set.projects.is_empty()).then_some(set)
}

fn compact_change(
    stamp: u64,
    change: Value,
    set: &mut ChangeSet,
    boundary: &mut bool,
) -> Result<(), BadFeed> {
    let Value::Object(mut change) = change else {
        return Err(BadFeed::Change);
    };
    let Some(record) = change.remove("update") else {
        // An archived event's mirror is deleted too, and records no new event. Anything else
        // but a table's definition is a change of a kind the feed doesn't write.
        if change.contains_key("delete") {
            *boundary = true;
            return Ok(());
        }
        return if change.contains_key("define_table") {
            Ok(())
        } else {
            Err(BadFeed::Change)
        };
    };
    let record =
        BackgroundRecord::from_value(record).map_err(|_| BadFeed::Event("background record"))?;
    *boundary |= record.legacy == Some(true);
    *boundary |= record.task.is_some();
    if let Some(event) = record.entry {
        set.entries.push(event.entry()?);
    }
    // A key that doesn't decode costs only itself, as in the migrated prefix. Its commit is a
    // boundary, as for a change that doesn't: with every key bad it would otherwise return no
    // set, and a follower would read it again at each poll until the next commit.
    for project in record.projects {
        match ProjectKey::new(project) {
            Ok(key) => set.projects.push(key),
            Err(e) => {
                *boundary = true;
                tracing::error!(
                    versionstamp = stamp,
                    error = %e,
                    "a project in the compact feed doesn't decode; skipped"
                );
            }
        }
    }
    Ok(())
}

/// The end of the migrated prefix, retaining its source stamps even if the clock stepped
/// back before migration. A fresh database has no prefix. The metadata remains after GC.
async fn boundary(tx: &Tx, paging: &FeedPaging) -> Result<Option<u64>, Fail> {
    match paging.lock().background_start {
        Prefix::Empty => return Ok(None),
        Prefix::End(end) => return Ok(Some(end)),
        Prefix::Unread => {}
    }
    let mut result = tx
        .run(Stmt::new("RETURN background_change:legacy.prefix_end"))
        .await?;
    let start: Option<u64> = result.take(0)?;
    paging.lock().background_start = start.map_or(Prefix::Empty, Prefix::End);
    Ok(start)
}

/// Reads the migrated prefix, when a saved cursor precedes the migration, then the compact
/// feed. Neither path reads imported history or task records; original event stamps survive.
pub(super) async fn read(
    tx: &Tx,
    paging: &FeedPaging,
    budget: u64,
    deadline: CallDeadline,
    since: Versionstamp,
    limit: NonZeroU32,
) -> Result<Vec<ChangeSet>, Fail> {
    let limit = limit.min(MAX_CHANGE_SETS);
    let wanted = usize::try_from(limit.get()).unwrap_or(usize::MAX);
    let mut found = Vec::new();
    let mut from = since;
    paging.begin();
    if let Some(start) = boundary(tx, paging)
        .await?
        .filter(|start| since.get() < *start)
    {
        let [size, _] = paging.sizes(budget, limit, since);
        found = legacy(tx, paging, since, size).await?;
        if found.len() >= usize::try_from(size.get()).unwrap_or(usize::MAX) {
            paging.stopped_short();
            return Ok(found);
        }
        from = Versionstamp::from_raw(start);
    }
    paging.begin();
    loop {
        if !found.is_empty() && deadline.half_gone() {
            paging.stopped_short();
            return Ok(found);
        }
        let [size, _] = paging.sizes(
            budget,
            limit.saturating_add(DEFINITIONS).min(MAX_CHANGE_SETS),
            from,
        );
        let read = page(tx, FeedTable::Background, from, size);
        let rows = match paging.page(from, [size; 2], read).await {
            Ok(rows) => rows,
            Err(e) => {
                if found.is_empty() {
                    return Err(e);
                }
                paging.stopped_short();
                return Ok(found);
            }
        };
        paging.read_pages(&[&rows]);
        let full = rows.len() >= usize::try_from(size.get()).unwrap_or(usize::MAX);
        let last = rows
            .last()
            .map(|row| Versionstamp::from_raw(row.versionstamp));
        for row in rows {
            if !row.only_defines() {
                if let Some(set) = compact(row) {
                    found.push(set);
                }
                if found.len() == wanted {
                    return Ok(found);
                }
            }
        }
        match last.and_then(Versionstamp::next).filter(|_| full) {
            Some(next) => from = next,
            None => return Ok(found),
        }
    }
}

/// The migrated prefix is indexed by its original stamp. The database's clock applies the
/// same 30-day retention as SHOW CHANGES, so a long-lost cursor cannot revive expired events.
async fn legacy(
    tx: &Tx,
    paging: &FeedPaging,
    since: Versionstamp,
    limit: NonZeroU32,
) -> Result<Vec<ChangeSet>, Fail> {
    #[derive(Debug, SurrealValue)]
    struct Legacy {
        stamp: u64,
        changes: Vec<Value>,
        projects: Vec<String>,
    }
    let read = tx.run(
        Stmt::new(
            "SELECT stamp, changes, projects FROM background_legacy \
        WHERE stamp >= $since AND stamp >= time::millis(time::now() - 30d) * 65536 \
        ORDER BY stamp LIMIT $limit",
        )
        .bind(Param::new("since"), since.get())
        .bind(Param::new("limit"), limit.get()),
    );
    let mut result = paging.page(since, [limit; 2], read).await?;
    let rows: Vec<Legacy> = result.take(0)?;
    // An empty prefix (all of it expired) isn't the feed's end: the compact feed follows, and
    // the paging must not take this page for it, which would end a failed page's span there.
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let largest = |past| {
        rows.iter()
            .filter(|row| row.stamp >= past)
            .map(|row| {
                row.changes
                    .iter()
                    .map(wire_size)
                    .sum::<u64>()
                    .saturating_add(
                        row.projects
                            .iter()
                            .map(|key| u64::try_from(key.len()).unwrap_or(u64::MAX))
                            .sum::<u64>(),
                    )
                    .saturating_add(100)
            })
            .max()
    };
    let count = |past| {
        u32::try_from(rows.iter().filter(|row| row.stamp >= past).count()).unwrap_or(u32::MAX)
    };
    let past = paging.lock().careful.map(|careful| careful.from);
    paging.read(
        [largest(0), None],
        [count(0), 0],
        past.map(|past| ([count(past), TABLE_ENDED], [largest(past), None])),
    );
    if let Some(last) = rows.last() {
        paging.read_to(last.stamp);
    }
    Ok(rows
        .into_iter()
        .map(|row| ChangeSet {
            versionstamp: Versionstamp::from_raw(row.stamp),
            entries: entries(row.stamp, row.changes),
            // As `entries` does with a change: a key that doesn't decode is logged and
            // skipped, so it can't stop the readers at this commit.
            projects: row
                .projects
                .into_iter()
                .filter_map(|project| {
                    ProjectKey::new(project)
                        .inspect_err(|e| {
                            tracing::error!(
                                versionstamp = row.stamp,
                                error = %e,
                                "a project in the migrated feed doesn't decode; skipped"
                            );
                        })
                        .ok()
                })
                .collect(),
        })
        .collect())
}

/// How many copies' ids [`purge`] reads at a time. SurrealDB reads each of them from disk whole
/// ([`COPIES_AFTER`]), so a page takes as long as its copies are large: 32 of 40 MB took 1.7 s,
/// and 100 passed the store's 2 seconds (GitHub #987).
const PURGE_PAGE: usize = 32;
/// The most copies one transaction deletes.
const PURGE_BATCH: usize = 500;
/// How long each of the purge's transactions may take, its retries included. More than a store
/// call's [`crate::ConnectOptions::transaction_timeout`], since each reads copies whole: a page
/// of 32 copies of 40 MB took 1.7 s (GitHub #987).
const PURGE_TIMEOUT: Duration = Duration::from_secs(8);

const AFTER_TIME: Param = Param::new("after_time");
const AFTER_KEY: Param = Param::new("after_key");
const UNTIL: Param = Param::new("until");
const BEFORE: Param = Param::new("before_time");
const COPIES: Param = Param::new("copies");
const COPIES_PAGE: Param = Param::new("page");
const BUDGET: Param = Param::new("budget");

/// The ids of the next copies of events after `['event', $after_time, $after_key]`, and before
/// those of `$until`: `NONE` is below every id. A copy's id is `['event', at, id]`, or
/// `['event', id]` if it was made before migration 0017. A string sorts below every time, so
/// those come first, in the order of the events' ids and whatever their age, then the rest, the
/// oldest first. No other record of the table is in the range.
///
/// For a bare `id`, SurrealDB reads the range's values from disk one at a time and holds none of
/// them: its memory doesn't grow with their size, though its time does. Anything else here, even
/// `record::id(id)`, has it hold all the page's copies whole. So does a scan of an index on their
/// time, even for a bare `id`, and past its `LIMIT` (all tested on 4.0.1).
const COPIES_AFTER: &str = "SELECT VALUE id \
    FROM background_change:['event', $after_time, $after_key]>..['event', $until] LIMIT $page";
/// How far past the cut-off [`COPIES_AFTER`] reads. A time in a record's id sorts by its second,
/// but not always within it (4.0.1 writes it as text), so the range ends a second later, and
/// [`COPIES_AGES`] tells what is old.
const SORTED_WITHIN: SignedDuration = SignedDuration::from_secs(1);
/// Whether each of `$copies` is old, and its size, in their order; `NONE` for one no longer
/// there. It reads each whole, and SurrealDB holds them all until the transaction ends. So it
/// reads one after another and stops after the one that takes them past `$budget` bytes: its
/// answer is as long as the copies it read, one at least, and it holds no more than the budget
/// and one copy. No size is known before its copy is read: 16 of 62 MB, asked for after a run
/// of small ones, took SurrealDB to 1.4 GB (GitHub #992).
const COPIES_AGES: &str = "RETURN array::fold($copies, { ages: [], bytes: 0 }, |$read, $id| \
    IF $read.bytes > $budget { $read } ELSE { \
        LET $age = (SELECT entry.at < $before_time AS old, \
            bytes::len(encoding::cbor::encode(entry)) AS bytes FROM ONLY $id); \
        { ages: array::append($read.ages, $age), bytes: $read.bytes + ($age.bytes ?? 0) } \
    }).ages";
const DELETE_COPIES: &str = "DELETE $copies RETURN VALUE record::id($before.id)[1]";

/// [`crate::Store::purge_feed_copies`]: finds the old copies by the time in their ids
/// ([`COPIES_AFTER`]) and deletes them, up to [`PURGE_BATCH`] or a feed page's budget
/// ([`page_budget`]) of them in a transaction. The young ones aren't read, but for those made
/// before migration 0017, whose ids have no time: the last of them goes 30 days after it.
/// Each transaction has [`PURGE_TIMEOUT`].
///
/// A copy holds its event whole, and SurrealDB reads it whole for its age, its size or its
/// delete. So the pages are small and hold only ids, and a transaction that reads ages stops
/// once it has read a budget of them ([`COPIES_AGES`]). A page of 500 whole copies had no bound
/// in bytes, and 40 of 40 MB took SurrealDB near its `MemoryMax=1536M`.
///
/// A pass that fails still deletes the old copies it had found, so the next one starts after
/// them (GitHub #992). The exception is a full batch whose own delete failed: the next pass
/// finds it again.
///
/// The change feed holds what it recorded apart from the table's records, so a reader still
/// gets an event whose copy is gone. It gets each batch's delete too, as a commit with no entry.
pub(super) async fn purge(store: &SurrealStore, before: Timestamp) -> StoreResult<u64> {
    let until = before.checked_add(SORTED_WITHIN).unwrap_or(Timestamp::MAX);
    let [before, until] = [before, until].map(to_datetime);
    let before = before.map_err(|e| StoreError::Unavailable(Box::new(e)))?;
    let until = until.map_err(|e| StoreError::Unavailable(Box::new(e)))?;
    let mut old = OldCopies::new(page_budget(store.max_reply()));
    let found = purge_full_batches(store, before, until, &mut old).await;
    let rest = if old.ids.is_empty() {
        Ok(0)
    } else {
        delete_copies(store, &old.ids).await
    };
    // The first failure is the pass's: the last delete only keeps what was found before it.
    Ok(found?.saturating_add(rest?))
}

/// Finds every old copy, and deletes them a full batch at a time. Those of the last batch stay
/// in `old`, for [`purge`] to delete, and so do those found before a failure, but for a full
/// batch whose own delete failed.
async fn purge_full_batches(
    store: &SurrealStore,
    before: Datetime,
    until: Datetime,
    old: &mut OldCopies,
) -> StoreResult<u64> {
    let mut deleted = 0_u64;
    let mut after = [Value::None, Value::None];
    loop {
        let page = copies_after(store, &after, until).await?;
        let mut rest = page.as_slice();
        while !rest.is_empty() {
            let ages = copies_ages(store, rest, before, old.budget).await?;
            // An answer has one age at least, so the loop ends.
            let (read, later) = rest.split_at(ages.len().clamp(1, rest.len()));
            rest = later;
            for (copy, age) in read.iter().zip(ages) {
                // One no longer there went with its event, which the archive took meanwhile.
                let Some(age) = age.filter(|age| age.old) else {
                    continue;
                };
                if let Some(full) = old.push(copy.clone(), age.bytes) {
                    deleted = deleted.saturating_add(delete_copies(store, &full).await?);
                }
            }
        }
        match page.last() {
            Some(last) if page.len() >= PURGE_PAGE => after = copy_place(last),
            _ => return Ok(deleted),
        }
    }
}

/// One copy's age and size ([`COPIES_AGES`]).
#[derive(Debug, SurrealValue)]
struct CopyAge {
    old: bool,
    bytes: u64,
}

/// The old copies found and not yet deleted: at most [`PURGE_BATCH`], and `budget` bytes unless
/// it is one.
#[derive(Debug)]
struct OldCopies {
    ids: Vec<RecordId>,
    bytes: u64,
    budget: u64,
}

impl OldCopies {
    const fn new(budget: u64) -> Self {
        Self {
            ids: Vec::new(),
            bytes: 0,
            budget,
        }
    }

    /// Adds `copy`, of `bytes` bytes. If it doesn't fit beside those held, answers them, to be
    /// deleted now, and holds it alone.
    fn push(&mut self, copy: RecordId, bytes: u64) -> Option<Vec<RecordId>> {
        let full = !self.ids.is_empty()
            && (self.ids.len() >= PURGE_BATCH || self.bytes.saturating_add(bytes) > self.budget);
        let out = full.then(|| {
            self.bytes = 0;
            core::mem::take(&mut self.ids)
        });
        self.ids.push(copy);
        self.bytes = self.bytes.saturating_add(bytes);
        out
    }
}

/// What follows `'event'` in a copy's id: the event's time and key, or, in one made before
/// migration 0017, its key and `NONE`, which sorts just after it.
fn copy_place(copy: &RecordId) -> [Value; 2] {
    let RecordIdKey::Array(key) = &copy.key else {
        return [Value::None, Value::None];
    };
    [1, 2].map(|at| key.get(at).cloned().unwrap_or(Value::None))
}

/// The next [`PURGE_PAGE`] copies' ids from `after` ([`copy_place`]) to `until`.
async fn copies_after(
    store: &SurrealStore,
    after: &[Value; 2],
    until: Datetime,
) -> StoreResult<Vec<RecordId>> {
    let [at, key] = after;
    store
        .read_within(PURGE_TIMEOUT, |tx| async move {
            let copies = Stmt::new(COPIES_AFTER)
                .bind(AFTER_TIME, at.clone())
                .bind(AFTER_KEY, key.clone())
                .bind(UNTIL, until)
                .bind(COPIES_PAGE, i64::try_from(PURGE_PAGE).unwrap_or(i64::MAX));
            let result = async { Ok(tx.run(copies).await?.take(0)?) }.await;
            (tx, result)
        })
        .await
}

/// The age and size of the first of `copies`, in their order, in a transaction of their own: of
/// as many as `budget` bytes take, and one more ([`COPIES_AGES`]).
async fn copies_ages(
    store: &SurrealStore,
    copies: &[RecordId],
    before: Datetime,
    budget: u64,
) -> StoreResult<Vec<Option<CopyAge>>> {
    store
        .read_within(PURGE_TIMEOUT, |tx| async move {
            let ages = Stmt::new(COPIES_AGES)
                .bind(COPIES, copies.to_vec())
                .bind(BEFORE, before)
                .bind(BUDGET, budget);
            let result = async { Ok(tx.run(ages).await?.take(0)?) }.await;
            (tx, result)
        })
        .await
}

/// Deletes `copies` in one transaction, and answers how many were still there.
async fn delete_copies(store: &SurrealStore, copies: &[RecordId]) -> StoreResult<u64> {
    let gone = store
        .write_within(PURGE_TIMEOUT, |tx| async move {
            let delete = Stmt::new(DELETE_COPIES).bind(COPIES, copies.to_vec());
            let result = async {
                let gone: Vec<Value> = tx.run(delete).await?.take(0)?;
                Ok(gone.len())
            }
            .await;
            (tx, result)
        })
        .await?;
    u64::try_from(gone).map_err(|_| StoreError::Unavailable(Box::new(CountOverflow)))
}

/// [`compact`]'s rules for each kind of change, on change sets built by hand: SurrealDB 4.0.1
/// writes no kind but `update`, `delete` and `define_table`.
#[cfg(test)]
mod tests {
    use muster_core::ProjectKey;
    use surrealdb::types::{RecordId, SurrealValue, Value};

    use super::{COPIES_AFTER, ChangeRow, OldCopies, PURGE_BATCH, compact};

    /// The page of the purge names the bare `id`: with anything else, `record::id(id)` too,
    /// SurrealDB 4.0.1 holds all its copies whole, up to 60 MiB each (GitHub #956). Its plan is
    /// the same either way, so this pins the text (see [`COPIES_AFTER`]).
    #[test]
    fn the_purges_page_reads_only_ids() {
        assert!(
            COPIES_AFTER.starts_with("SELECT VALUE id FROM background_change:["),
            "{COPIES_AFTER}"
        );
    }

    /// A copy is deleted whole, so large ones go one a transaction, and small ones many.
    #[test]
    fn the_purge_deletes_large_copies_one_at_a_time() {
        const MB: u64 = 1_000_000;
        const BUDGET: u64 = 8 << 20;
        let batches = |sizes: &[u64]| {
            let mut old = OldCopies::new(BUDGET);
            let mut batches: Vec<usize> = sizes
                .iter()
                .filter_map(|bytes| old.push(RecordId::new("background_change", "x"), *bytes))
                .map(|batch| batch.len())
                .collect();
            batches.push(old.ids.len());
            batches
        };
        assert_eq!(batches(&[40 * MB; 3]), [1, 1, 1]);
        assert_eq!(batches(&[3 * MB; 5]), [2, 2, 1]);
        assert_eq!(batches(&[100, 40 * MB, 100]), [1, 1, 1]);
        assert_eq!(batches(&[100; PURGE_BATCH + 1]), [PURGE_BATCH, 1]);
    }

    fn row(changes: Vec<serde_json::Value>) -> ChangeRow {
        ChangeRow {
            versionstamp: 7 << 16,
            changes: changes.into_iter().map(SurrealValue::into_value).collect(),
        }
    }

    fn marker(project: &str) -> serde_json::Value {
        serde_json::json!({ "update": { "projects": [project] } })
    }

    fn key(project: &str) -> ProjectKey {
        ProjectKey::new(project.to_owned()).unwrap()
    }

    /// A change of a kind the feed doesn't write is skipped, and its commit is a boundary,
    /// so a follower's cursor moves past it as the public feed's does.
    #[test]
    fn an_unknown_change_kind_is_a_boundary() {
        let set = compact(row(vec![
            serde_json::json!({ "create": { "projects": [] } }),
        ]))
        .expect("the commit's set is returned");
        assert!(set.entries.is_empty() && set.projects.is_empty(), "{set:?}");
        let set = compact(ChangeRow {
            versionstamp: 7 << 16,
            changes: vec![Value::String("not a change".to_owned())],
        })
        .expect("a change that isn't an object is a boundary too");
        assert!(set.entries.is_empty() && set.projects.is_empty(), "{set:?}");
    }

    /// The commit's other changes stay, before and after the unknown one.
    #[test]
    fn an_unknown_change_kind_costs_only_itself() {
        let set = compact(row(vec![
            marker("alpha"),
            serde_json::json!({ "create": {} }),
            marker("beta"),
        ]))
        .unwrap();
        assert_eq!(set.projects, [key("alpha"), key("beta")]);
    }

    /// An import's marker with no key that decodes is a boundary too, so a follower doesn't
    /// read its commit again at every poll (GitHub #620).
    #[test]
    fn a_marker_whose_keys_are_all_bad_is_a_boundary() {
        let set = compact(row(vec![marker("NOT A KEY")])).expect("the commit's set is returned");
        assert!(set.entries.is_empty() && set.projects.is_empty(), "{set:?}");
    }

    /// A table's definition is no change and no boundary: alone it returns no set, and it
    /// leaves the commit's other changes as they are.
    #[test]
    fn a_table_definition_is_not_a_boundary() {
        let definition = serde_json::json!({ "define_table": { "name": "background_change" } });
        assert!(compact(row(vec![definition.clone()])).is_none());
        let set = compact(row(vec![definition, marker("alpha")])).unwrap();
        assert_eq!(set.projects, [key("alpha")]);
    }

    /// A delete, an old or archived event's copy, is a boundary with no entry.
    #[test]
    fn a_delete_is_a_boundary() {
        let set = compact(row(vec![serde_json::json!({ "delete": { "id": "x" } })])).unwrap();
        assert!(set.entries.is_empty() && set.projects.is_empty(), "{set:?}");
    }
}
