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
    Prefix, entries, page, wire_size,
};

/// One compact record: either a normal event, or an import's new projects.
#[derive(Debug, SurrealValue)]
struct BackgroundRecord {
    entry: Option<EventRecord>,
    projects: Vec<String>,
    legacy: Option<bool>,
    task: Option<RecordId>,
}

fn compact(row: ChangeRow) -> Result<Option<ChangeSet>, Fail> {
    let mut set = ChangeSet {
        versionstamp: Versionstamp::from_raw(row.versionstamp),
        entries: Vec::new(),
        projects: Vec::new(),
    };
    let mut boundary = false;
    for change in row.changes {
        let Value::Object(mut change) = change else {
            return Err(BadFeed::Change.into());
        };
        let Some(record) = change.remove("update") else {
            // An archived event's mirror is deleted too, and records no new event.
            boundary |= change.contains_key("delete");
            continue;
        };
        let record = BackgroundRecord::from_value(record)
            .map_err(|_| BadFeed::Event("background record"))?;
        boundary |= record.legacy == Some(true);
        boundary |= record.task.is_some();
        if let Some(event) = record.entry {
            set.entries.push(event.entry()?);
        }
        for project in record.projects {
            set.projects
                .push(ProjectKey::new(project).map_err(|_| BadFeed::TaskKey)?);
        }
    }
    // The migration boundary lets a legacy cursor leave the old feed even when no new
    // event follows it. Otherwise an idle upgraded server would reread its legacy prefix.
    Ok((boundary || !set.entries.is_empty() || !set.projects.is_empty()).then_some(set))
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
        let size = paging.size(budget, limit);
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
        let size = paging.size(
            budget,
            limit.saturating_add(DEFINITIONS).min(MAX_CHANGE_SETS),
        );
        let rows = match page(tx, FeedTable::Background, from, size).await {
            Ok(rows) => rows,
            Err(e) => {
                paging.failed(from, size);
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
                if let Some(set) = compact(row)? {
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
    let result = tx
        .run(
            Stmt::new(
                "SELECT stamp, changes, projects FROM background_legacy \
        WHERE stamp >= $since AND stamp >= time::millis(time::now() - 30d) * 65536 \
        ORDER BY stamp LIMIT $limit",
            )
            .bind(Param::new("since"), since.get())
            .bind(Param::new("limit"), limit.get()),
        )
        .await;
    let mut result = match result {
        Ok(result) => result,
        Err(error) => {
            paging.failed(since, limit);
            return Err(error);
        }
    };
    let rows: Vec<Legacy> = result.take(0)?;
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
        largest(0),
        count(0),
        past.map(|past| (count(past), largest(past))),
    );
    rows.into_iter()
        .map(|row| {
            Ok(ChangeSet {
                versionstamp: Versionstamp::from_raw(row.stamp),
                entries: entries(row.stamp, row.changes),
                projects: row
                    .projects
                    .into_iter()
                    .map(|project| ProjectKey::new(project).map_err(|_| BadFeed::TaskKey.into()))
                    .collect::<Result<_, Fail>>()?,
            })
        })
        .collect()
}
