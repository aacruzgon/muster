//! The event archive's selection and delete (roadmap B3; docs/backup-and-recovery.md, "Event
//! retention").
//!
//! The two are separate calls so the archive job writes the selected events out, compressed,
//! encrypted and synced, before it deletes them. Both work from one cut-off,
//! [`event_archive_cutoff`] of `musterd`'s clock, and both leave every task's newest event
//! (its highest `(task_rev, task_seq)`) in the database, whatever its age, by the predicate
//! the schema's `append_only` guard also checks (`newer_event!`).
//!
//! The delete writes the cut-off to `event_archive:run`, deletes the events and removes that
//! record again, in one transaction: the guard allows a delete only below that record's
//! cut-off, and only while that cut-off is past the 365-day retention by SurrealDB's own
//! clock too, so no other delete of an event gets through
//! (`schema/migrations/0003_event_archive.surql`).

use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{EventId, EventTask, EventVerb, HistoryEntry, HistoryPosition, Revision};
use serde::Deserialize;
use surrealdb::types::{Datetime, RecordId};

use crate::read::{BadRecord, stored_actor, task_id};
use crate::request::CountOverflow;
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, to_datetime};
use crate::{ArchivableEvents, StoreError, StoreResult, event_archive_cutoff};

const CUTOFF: Param = Param::new("cutoff");
const IDS: Param = Param::new("ids");
const LIMIT: Param = Param::new("limit");

/// How many events one delete transaction takes, well inside the transaction timeout.
const DELETE_BATCH: usize = 500;

/// Whether the event in `$parent` has a later event about its task: the same test as the
/// `append_only` guard's, which reads `$before` where this reads `$parent`. A task-less
/// event has no task to keep it, and is archived like any other once it is old.
macro_rules! newer_event {
    () => {
        "(SELECT VALUE id FROM event WHERE task = $parent.task \
         AND (task_rev > $parent.task_rev \
         OR (task_rev = $parent.task_rev AND task_seq > $parent.task_seq)) LIMIT 1) != []"
    };
}

/// [`newer_event!`] as a constant, for the test that finds it in the guard.
#[cfg(test)]
const NEWER_EVENT: &str = newer_event!();

/// The oldest archivable events, one more than the limit to tell whether more are left.
const SELECT: &str = concat!(
    "SELECT *, record::id(id) AS key, \
     IF task != NONE { record::id(task) } ELSE { NONE } AS task_key \
     FROM event WHERE at < $cutoff AND (task = NONE OR ",
    newer_event!(),
    ") ORDER BY at, id LIMIT $limit"
);

/// The first of `$ids` the archive may not delete: one no older than the cut-off, or its
/// task's newest event. An id no longer there isn't selected.
const RETAINED: &str = concat!(
    "SELECT VALUE record::id(id) FROM $ids WHERE at >= $cutoff OR (task != NONE AND !(",
    newer_event!(),
    ")) LIMIT 1"
);

/// The archive's delete: the only `DELETE` of an event in the store. The guard reads the
/// cut-off from `event_archive:run`, which never outlives the transaction: a `CREATE`, so a
/// marker some other write left behind fails the archive loudly instead of being reused.
const DELETE: &str = "CREATE event_archive:run SET cutoff = $cutoff RETURN NONE; \
    DELETE $ids RETURN BEFORE; \
    DELETE event_archive:run RETURN NONE;";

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
        // The schema's rule: a place in a task's history exactly when there is a task.
        let task = match (self.task_key, self.task_rev, self.task_seq) {
            (Some(key), Some(task_rev), Some(seq)) => Some(EventTask {
                id: task_id(key)?,
                position: HistoryPosition { task_rev, seq },
            }),
            (None, None, None) => None,
            _ => return Err(BadRecord::Place.into()),
        };
        Ok(HistoryEntry {
            id: EventId::new(self.key).map_err(|_| BadRecord::Key("event"))?,
            task,
            actor: stored_actor(&self.actor).ok_or(BadRecord::Actor)?,
            verb: self.verb,
            before: self.before,
            after: self.after,
            at: self.at,
        })
    }
}

fn rows(res: &mut surrealdb::IndexedResults, index: usize) -> Result<Vec<serde_json::Value>, Fail> {
    Ok(res.take(index)?)
}

fn event_record(id: &EventId) -> RecordId {
    RecordId::new("event", id.as_str())
}

fn datetime(t: Timestamp) -> StoreResult<Datetime> {
    to_datetime(t).map_err(|e| StoreError::Unavailable(Box::new(e)))
}

/// [`crate::Store::archivable_events`].
pub(crate) async fn archivable_events(
    store: &SurrealStore,
    now: Timestamp,
    limit: NonZeroU32,
) -> StoreResult<ArchivableEvents> {
    let cutoff = event_archive_cutoff(now);
    let at = datetime(cutoff)?;
    let wanted = usize::try_from(limit.get())
        .map_err(|_| StoreError::Unavailable(Box::new(CountOverflow)))?;
    let fetch = i64::from(limit.get()) + 1;
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(Stmt::new(SELECT).bind(CUTOFF, at).bind(LIMIT, fetch))
                    .await?;
                let mut events = rows(&mut res, 0)?
                    .into_iter()
                    .map(|row| {
                        let row: EventRow =
                            serde_json::from_value(row).map_err(BadRecord::Fields)?;
                        row.entry()
                    })
                    .collect::<Result<Vec<_>, Fail>>()?;
                let has_more = events.len() > wanted;
                events.truncate(wanted);
                Ok(ArchivableEvents {
                    cutoff,
                    events,
                    has_more,
                })
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::delete_archived_events`]: checks every id in one read-only snapshot, then
/// deletes them [`DELETE_BATCH`] at a time. Nothing but this delete removes an event and a
/// commit only adds later ones, so an id the check passed stays deletable; were it not, the
/// guard would refuse its batch whole.
pub(crate) async fn delete_archived_events(
    store: &SurrealStore,
    now: Timestamp,
    ids: &[EventId],
) -> StoreResult<u64> {
    // One cut-off, from `musterd`'s clock, taken before anything is deleted.
    let cutoff = datetime(event_archive_cutoff(now))?;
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
        .read(|tx| async move {
            let result = async {
                for batch in checked {
                    retained(&tx, batch, cutoff).await?;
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
            .write(|tx| async move {
                let result = async {
                    // The batch again, in the transaction that deletes it: a refusal here
                    // is typed, not the guard's `THROW`.
                    retained(&tx, batch, cutoff).await?;
                    let mut res = tx
                        .run(
                            Stmt::new(DELETE)
                                .bind(CUTOFF, cutoff)
                                .bind(IDS, batch.clone()),
                        )
                        .await?;
                    let gone = rows(&mut res, 1)?.len();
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

/// Refuses with [`StoreError::Retained`] if `ids` holds an event the archive may not delete.
async fn retained(tx: &Tx, ids: &[RecordId], cutoff: Datetime) -> Result<(), Fail> {
    let mut res = tx
        .run(
            Stmt::new(RETAINED)
                .bind(CUTOFF, cutoff)
                .bind(IDS, ids.to_vec()),
        )
        .await?;
    let kept: Vec<String> = res.take(0)?;
    match kept.into_iter().next() {
        None => Ok(()),
        Some(key) => {
            let id = EventId::new(key).map_err(|_| BadRecord::Key("event"))?;
            Err(Fail::Store(StoreError::Retained(id)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NEWER_EVENT;

    /// The guard tests the same predicate on `$before` that the archive tests on `$parent`.
    #[test]
    fn the_guard_keeps_the_newest_event_by_the_archives_test() {
        let migration = include_str!("../../../schema/migrations/0003_event_archive.surql");
        let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let guard = flat(&NEWER_EVENT.replace("$parent", "$before"));
        assert!(flat(migration).contains(&guard), "{guard}");
    }
}
