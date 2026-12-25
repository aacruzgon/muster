//! The notifier and search keeper's compact feed. Normal events have their original ids
//! and commit stamps; an import has just its new project keys. The public stream continues
//! to read the original tables. All paging and the follower's overlap rules still apply.

use core::num::NonZeroU32;

use muster_core::{ProjectKey, Versionstamp};
use surrealdb::types::{RecordId, SurrealValue, Value};

use crate::ChangeSet;
use crate::surreal::{Fail, FeedTable, Param, Stmt, Tx};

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
    // A key that doesn't decode costs only itself, as in the migrated prefix.
    for project in record.projects {
        match ProjectKey::new(project) {
            Ok(key) => set.projects.push(key),
            Err(e) => tracing::error!(
                versionstamp = stamp,
                error = %e,
                "a project in the compact feed doesn't decode; skipped"
            ),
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
