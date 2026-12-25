//! The notifier and search keeper's compact feed. Normal events have their original ids
//! and commit stamps; an import has just its new project keys. The public stream continues
//! to read the original tables. All paging and the follower's overlap rules still apply.

use core::num::NonZeroU32;

use jiff::Timestamp;
use muster_core::{ProjectKey, Versionstamp};
use surrealdb::types::{Array, RecordId, SurrealValue, Value};

use crate::request::CountOverflow;
use crate::surreal::{Fail, FeedTable, Param, Stmt, SurrealStore, Tx, to_datetime};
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

/// How many copies [`purge_copies`] reads at a time, and deletes at most in one transaction.
const PURGE_PAGE: u32 = 500;

const AFTER: Param = Param::new("after_key");
const BEFORE: Param = Param::new("before_time");
const COPIES: Param = Param::new("copies");
const COPIES_PAGE: Param = Param::new("page");

/// The next copies of events after `$after_key`'s, in the order of the events' ids, which says
/// nothing of their age; `NONE` is below every id. No other record of the table is in the range.
const COPIES_AFTER: &str = "SELECT record::id(id)[1] AS key, entry.at < $before_time AS old \
    FROM background_change:['event', $after_key]>..['event', ..] LIMIT $page";
const DELETE_COPIES: &str = "DELETE $copies RETURN VALUE record::id($before.id)[1]";

/// [`crate::Store::purge_feed_copies`]: reads every copy's age, [`PURGE_PAGE`] at a time, each
/// page its own read, and deletes the old ones of each in a transaction of its own. No index
/// has their age, and this needs none: with a pass an hour, there are at most 30 days and an
/// hour of them.
///
/// The change feed holds what it recorded apart from the table's records, so a reader still
/// gets an event whose copy is gone. It gets each batch's delete too, as a commit with no entry.
pub(super) async fn purge(store: &SurrealStore, before: Timestamp) -> StoreResult<u64> {
    #[derive(Debug, SurrealValue)]
    struct Copy {
        key: Value,
        old: bool,
    }
    let before = to_datetime(before).map_err(|e| StoreError::Unavailable(Box::new(e)))?;
    let full = usize::try_from(PURGE_PAGE).unwrap_or(usize::MAX);
    let mut deleted = 0_u64;
    let mut after = Value::None;
    loop {
        let from = &after;
        let page: Vec<Copy> = store
            .read(|tx| async move {
                let copies = Stmt::new(COPIES_AFTER)
                    .bind(AFTER, from.clone())
                    .bind(BEFORE, before)
                    .bind(COPIES_PAGE, PURGE_PAGE);
                let result = async { Ok(tx.run(copies).await?.take(0)?) }.await;
                (tx, result)
            })
            .await?;
        let more = page.len() >= full;
        let last = page.last().map(|copy| copy.key.clone());
        let old: Vec<RecordId> = page
            .into_iter()
            .filter(|copy| copy.old)
            .map(|copy| {
                let id: Array = vec![Value::String("event".to_owned()), copy.key].into();
                RecordId::new("background_change", id)
            })
            .collect();
        if !old.is_empty() {
            let old = &old;
            let gone = store
                .write(|tx| async move {
                    let delete = Stmt::new(DELETE_COPIES).bind(COPIES, old.clone());
                    let result = async {
                        let gone: Vec<Value> = tx.run(delete).await?.take(0)?;
                        Ok(gone.len())
                    }
                    .await;
                    (tx, result)
                })
                .await?;
            deleted = u64::try_from(gone)
                .ok()
                .and_then(|gone| deleted.checked_add(gone))
                .ok_or_else(|| StoreError::Unavailable(Box::new(CountOverflow)))?;
        }
        match last {
            Some(last) if more => after = last,
            _ => return Ok(deleted),
        }
    }
}

/// [`compact`]'s rules for each kind of change, on change sets built by hand: SurrealDB 4.0.1
/// writes no kind but `update`, `delete` and `define_table`.
#[cfg(test)]
mod tests {
    use muster_core::ProjectKey;
    use surrealdb::types::{SurrealValue, Value};

    use super::{ChangeRow, compact};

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
