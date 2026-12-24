//! The event archive's selection and delete (roadmap B3; docs/backup-and-recovery.md, "Event
//! retention").
//!
//! The two are separate calls so the archive job writes the selected events out, compressed,
//! encrypted and synced, before it deletes them. Both work from one cut-off,
//! [`event_archive_cutoff`] of `musterd`'s clock, and both leave up to four of every task's
//! events in the database, whatever their age: its newest (the highest
//! `(task_rev, task_seq)`), and its newest that records its status
//! ([`muster_core::EventVerb::records_status`]), its procedure run (`records_run`) and its
//! decisions (`records_decisions`), which `verify` compares the task with. The schema's
//! `append_only` guard checks the same predicates (`superseded!`).
//!
//! The delete writes the cut-off to `event_archive:run`, deletes the events and removes that
//! record again, in one transaction: the guard allows a delete only below that record's
//! cut-off, and only while that cut-off is past the 365-day retention by SurrealDB's own
//! clock too, by less than a minute, so no other delete of an event gets through
//! (`schema/migrations/0003_event_archive.surql`). Before it writes the record, the delete
//! checks both, and that no such record is left committed, so that either ends in an error
//! of its own and not as the guard's `THROW`.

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

/// The most events one batch takes, whatever larger limit was asked for.
const SELECT_BATCH: u32 = 1000;
/// Size only a few candidates at a time, since sizing reads both snapshots whole.
const SIZE_BATCH: usize = 16;
/// Derives the archive's multi-event page budget and single-event cap from
/// [`crate::ConnectOptions::max_reply`]: an eighth for a page (8 MiB at the default 64 MiB
/// limit) and fifteen sixteenths for a single event in a batch of its own (60 MiB at 64 MiB),
/// leaving a sixteenth of headroom for the CBOR envelope and the extra tags the SDK's CBOR
/// variant can use for typed numbers.
fn budgets(max_reply: u64) -> (u64, u64) {
    let page = max_reply / 8;
    let single_event = max_reply - max_reply / 16;
    (page, single_event)
}
/// Covers the columns outside the snapshots, including the projected event and task keys.
const ROW_OVERHEAD: u64 = 1024;

/// How many events one delete transaction takes, well inside the transaction timeout.
const DELETE_BATCH: usize = 500;

/// The verbs that record their task's status, as
/// [`muster_core::EventVerb::records_status`] has them.
macro_rules! status_verbs {
    () => {
        "['created', 'claimed', 'revived', 'released', 'expired', 'closed', 'blocked', \
         'unblocked', 'reopened']"
    };
}

/// Whether the event in `$parent` has a later event about its task: the same test as the
/// `append_only` guard's, which reads `$before` where this reads `$parent`.
macro_rules! newer_event {
    () => {
        "(SELECT VALUE id FROM event WHERE task = $parent.task \
         AND (task_rev > $parent.task_rev \
         OR (task_rev = $parent.task_rev AND task_seq > $parent.task_seq)) LIMIT 1) != []"
    };
}

/// The verbs that record where their task's run stands ([`muster_core::EventVerb::records_run`]).
macro_rules! run_verbs {
    () => {
        "['procedure_started', 'step_reported', 'step_passed', 'step_failed', 'step_reset', \
         'step_breached', 'procedure_detached', 'procedure_ended']"
    };
}

/// The verbs that record their task's decisions
/// ([`muster_core::EventVerb::records_decisions`]).
macro_rules! decision_verbs {
    () => {
        "['decision_raised', 'decision_answered']"
    };
}

/// [`newer_event!`], counting only the later events whose verb is in `$verbs`.
macro_rules! newer_of {
    ($verbs:expr) => {
        concat!(
            "(SELECT VALUE id FROM event WHERE task = $parent.task AND verb IN ",
            $verbs,
            " AND (task_rev > $parent.task_rev \
             OR (task_rev = $parent.task_rev AND task_seq > $parent.task_seq)) LIMIT 1) != []"
        )
    };
}

/// Whether an event of one of `$verbs` has a later one of them. Any other event passes.
macro_rules! superseded_among {
    ($verbs:expr) => {
        concat!(" AND (verb NOT IN ", $verbs, " OR ", newer_of!($verbs), ")")
    };
}

/// Whether the archive may take an old event about a task: a later event is there, and if it
/// records the task's status, its run or its decisions, a later one that does too. A task-less
/// event has no task to keep it, and is archived like any other once it is old.
macro_rules! superseded {
    () => {
        concat!(
            newer_event!(),
            superseded_among!(status_verbs!()),
            superseded_among!(run_verbs!()),
            superseded_among!(decision_verbs!())
        )
    };
}

/// Whether the marker is already there, committed by some other write, and whether
/// `$cutoff` is past the retention by SurrealDB's clock, by less than the guard's minute.
const MARKER: &str = "RETURN [record::exists(event_archive:run), \
    $cutoff <= time::now() - 365d AND $cutoff > time::now() - 365d - 1m];";

/// The oldest eligible ids, one extra so a full batch knows whether another follows.
const CANDIDATES: &str = concat!(
    "SELECT id, at FROM event WHERE at < $cutoff AND (task = NONE OR (",
    superseded!(),
    ")) ORDER BY at, id LIMIT $limit"
);

/// The two snapshots account for most of each row's size on the SDK's CBOR connection.
const SIZES: &str = "SELECT id, record::id(id) AS key, at, \
     bytes::len(encoding::cbor::encode([before, after])) AS size FROM $ids ORDER BY at, id";

/// Only the whole rows that fit the reply budget, in the candidates' order.
const SELECT: &str = "SELECT *, record::id(id) AS key, \
     IF task != NONE { record::id(task) } ELSE { NONE } AS task_key \
     FROM $ids ORDER BY at, id";

/// The first of `$ids` the archive may not delete: one no older than the cut-off, or its
/// task's newest event, or the newest that records its status, its run or its decisions. An id
/// no longer there isn't selected.
const RETAINED: &str = concat!(
    "SELECT VALUE record::id(id) FROM $ids WHERE at >= $cutoff OR (task != NONE AND !(",
    superseded!(),
    ")) LIMIT 1"
);

/// The archive's delete: the only `DELETE` of an event in the store. It answers each deleted
/// event's id and not the event, so that no list of ids, however large the events it names,
/// outgrows a reply. The guard reads the
/// cut-off from `event_archive:run`, which never outlives the transaction: a `CREATE`, so a
/// marker some other write left behind fails the archive loudly instead of being reused.
const DELETE: &str = "CREATE event_archive:run SET cutoff = $cutoff RETURN NONE; \
    DELETE $ids RETURN VALUE record::id($before.id); \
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
    let limit = limit.get().min(SELECT_BATCH);
    let wanted =
        usize::try_from(limit).map_err(|_| StoreError::Unavailable(Box::new(CountOverflow)))?;
    let fetch = i64::from(limit) + 1;
    let (page_bytes, single_event_bytes) = budgets(store.max_reply());
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(Stmt::new(CANDIDATES).bind(CUTOFF, at).bind(LIMIT, fetch))
                    .await?;
                let mut ids: Vec<RecordId> = res.take((0, "id"))?;
                let keep = sized_prefix(
                    &tx,
                    &ids[..ids.len().min(wanted)],
                    page_bytes,
                    single_event_bytes,
                )
                .await?;
                let has_more = keep < ids.len();
                ids.truncate(keep);
                let events = if ids.is_empty() {
                    Vec::new()
                } else {
                    let mut res = tx.run(Stmt::new(SELECT).bind(IDS, ids)).await?;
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
                })
            }
            .await;
            (tx, result)
        })
        .await
}

/// Count the oldest candidates that fit, in the same snapshot as their full read.
async fn sized_prefix(
    tx: &Tx,
    ids: &[RecordId],
    page_bytes: u64,
    single_event_bytes: u64,
) -> Result<usize, Fail> {
    let mut used = 0_u64;
    let mut keep = 0;
    for batch in ids.chunks(SIZE_BATCH) {
        let mut res = tx.run(Stmt::new(SIZES).bind(IDS, batch.to_vec())).await?;
        let sizes: Vec<u64> = res.take((0, "size"))?;
        let keys: Vec<String> = res.take((0, "key"))?;
        for (size, key) in sizes.into_iter().zip(keys) {
            let bytes = size.saturating_add(ROW_OVERHEAD);
            let next = used.saturating_add(bytes);
            if keep != 0 && next > page_bytes {
                return Ok(keep);
            }
            if bytes > single_event_bytes {
                let id = EventId::new(key).map_err(|_| BadRecord::Key("event"))?;
                return Err(StoreError::EventTooLarge { id, bytes }.into());
            }
            used = next;
            keep += 1;
        }
    }
    Ok(keep)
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
                    // The marker and the clocks, then the batch again, in the transaction
                    // that deletes it: a refusal here is typed, not the guard's `THROW`.
                    marker_free(&tx, cutoff).await?;
                    retained(&tx, batch, cutoff).await?;
                    // The deletes are changes in `event`'s feed too.
                    tx.wrote_feed();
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
    use std::collections::BTreeSet;

    use muster_core::EventVerb;

    use super::{MARKER, budgets};

    #[test]
    fn budgets_match_production_defaults_and_scale_with_max_reply() {
        let default = u64::try_from(crate::MAX_REPLY).unwrap();
        assert_eq!(budgets(default), (8 << 20, 60 << 20));
        assert_eq!(budgets(1 << 20), (128 << 10, 960 << 10));
        for cap in [0, 1, 15, 16, 4096, 1 << 20, default, u64::MAX] {
            let (page, single) = budgets(cap);
            assert!(page <= single && single <= cap, "{cap}: ({page}, {single})");
        }
    }

    /// The guard as the last migration that defines it leaves it.
    const GUARD: &str = include_str!("../../../schema/migrations/0012_procedures.surql");

    /// With its whitespace collapsed, so that SQL wrapped differently still compares.
    fn flat(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The guard tests the same predicates on `$before` that the archive tests on `$parent`.
    #[test]
    fn the_guard_keeps_events_by_the_archives_tests() {
        let last = crate::schema::MIGRATIONS
            .iter()
            .rfind(|m| m.text().contains("append_only ON event"));
        assert_eq!(last.unwrap().text(), GUARD);
        for predicate in [
            newer_event!(),
            newer_of!(status_verbs!()),
            newer_of!(run_verbs!()),
            newer_of!(decision_verbs!()),
        ] {
            let guard = flat(&predicate.replace("$parent", "$before"));
            assert!(flat(GUARD).contains(&guard), "{guard}");
        }
        for verbs in [status_verbs!(), run_verbs!(), decision_verbs!()] {
            let verbs = format!("$before.verb NOT IN {verbs}");
            assert!(flat(GUARD).contains(&flat(&verbs)), "{verbs}");
        }
    }

    /// The guard allows the cut-offs the delete checks for before it writes the marker.
    #[test]
    fn the_guard_bounds_the_cutoff_as_the_delete_checks_it() {
        let checked = MARKER
            .split_once("record::exists(event_archive:run), ")
            .and_then(|(_, rest)| rest.strip_suffix("];"))
            .unwrap()
            .replace("$cutoff", "event_archive:run.cutoff");
        assert!(flat(GUARD).contains(&flat(&checked)), "{checked}");
    }

    /// Whether a verb's event records what a list is about.
    type Records = fn(EventVerb) -> bool;

    /// Each list in the SQL is exactly the verbs that record what it is about, and the schema's
    /// verbs are [`EventVerb::ALL`], so what is built from `ALL` misses none.
    #[test]
    fn the_listed_verbs_are_the_cores() {
        let expected: serde_json::Value =
            serde_json::from_str(include_str!("../../../schema/expected.json")).unwrap();
        let field = expected["tables"]["event"]["fields"]["verb"]
            .as_str()
            .unwrap();
        let schema: BTreeSet<&str> = field.split('\'').skip(1).step_by(2).collect();
        let core: BTreeSet<&str> = EventVerb::ALL.iter().map(|v| v.as_str()).collect();
        assert_eq!(schema, core);
        let lists: [(&str, Records); 3] = [
            (status_verbs!(), EventVerb::records_status),
            (run_verbs!(), EventVerb::records_run),
            (decision_verbs!(), EventVerb::records_decisions),
        ];
        for (listed, records) in lists {
            let listed: BTreeSet<&str> = listed.split('\'').skip(1).step_by(2).collect();
            let recording: BTreeSet<&str> = EventVerb::ALL
                .into_iter()
                .filter(|verb| records(*verb))
                .map(EventVerb::as_str)
                .collect();
            assert_eq!(listed, recording);
        }
    }
}
