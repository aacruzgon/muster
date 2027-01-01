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
//! compares the task with. The schema's `append_only` guard checks the same predicates
//! (`superseded!`), but for the place: it lets a task's newest `placed` event go once a later
//! event is there, and only the selection and the delete here keep it.
//!
//! The delete writes the cut-off to `event_archive:run`, deletes the events and removes that
//! record again, in one transaction: the guard allows a delete only below that record's
//! cut-off, and only while that cut-off is past the 365-day retention by SurrealDB's own
//! clock too, by less than a minute, so no other delete of an event gets through
//! (`schema/migrations/0003_event_archive.surql`). Before it writes the record, the delete
//! checks both, and that no such record is left committed, so that either ends in an error
//! of its own and not as the guard's `THROW`.

use core::num::NonZeroU32;
use core::time::Duration;
use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{EventId, EventTask, EventVerb, HistoryEntry, HistoryPosition, Revision};
use serde::Deserialize;
use surrealdb::types::{Datetime, RecordId, RecordIdKey};

use crate::read::{BadRecord, stored_actor, task_id};
use crate::request::CountOverflow;
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, page_budget, to_datetime};
use crate::{ArchivableEvents, StoreError, StoreResult, event_archive_cutoff};

const CUTOFF: Param = Param::new("cutoff");
const IDS: Param = Param::new("ids");
const LIMIT: Param = Param::new("limit");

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
/// [`crate::ConnectOptions::transaction_timeout`] for all of them: the candidates' scans the
/// `event` table, whole events included, so a run of events of tens of megabytes makes it slow
/// (16 of 58 MB: 1.5 to 1.8 s; GitHub #530).
const SELECT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(8);
/// How long each transaction of the archive's delete may take, its retries included: the check
/// of every id, then each batch's delete. More than a store call's
/// [`crate::ConnectOptions::transaction_timeout`], since both read the events whole, and an
/// event of 58 MB has taken a delete past it on a stalled machine (GitHub #530).
pub const ARCHIVE_DELETE_TIMEOUT: Duration = Duration::from_secs(8);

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

/// How many events one delete transaction takes, well inside [`ARCHIVE_DELETE_TIMEOUT`].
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

/// The verbs that record where their task is in the plan
/// ([`muster_core::EventVerb::records_place`]).
macro_rules! place_verbs {
    () => {
        "['placed']"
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
/// records the task's status, its run, its decisions or its place, a later one that does too.
/// Later in the task's history, whatever their times say: `at` is taken once for a request and
/// kept through its retries, so of two moves that overlap the later may have the older `at`. A
/// task-less event has no task to keep it, and is archived like any other once it is old.
macro_rules! superseded {
    () => {
        concat!(
            newer_event!(),
            superseded_among!(status_verbs!()),
            superseded_among!(run_verbs!()),
            superseded_among!(decision_verbs!()),
            superseded_among!(place_verbs!())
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

/// The size of each of `$ids`, in their order: the two snapshots account for most of a row's
/// size on the SDK's CBOR connection. A subquery each, so that SurrealDB holds each event once,
/// though still all of `$ids` together: one `SELECT ... FROM $ids` held them several times over,
/// and 16 of 40 MB got it killed at its `MemoryMax=1536M` (GitHub #530). [`sized_prefix`] keeps
/// a run of large events to one a statement.
const SIZES: &str = "RETURN array::map($ids, |$id| \
     (SELECT VALUE bytes::len(encoding::cbor::encode([before, after])) FROM ONLY $id))";

/// Only the whole rows that fit the reply budget, in the candidates' order.
const SELECT: &str = "SELECT *, record::id(id) AS key, \
     IF task != NONE { record::id(task) } ELSE { NONE } AS task_key \
     FROM $ids ORDER BY at, id";

/// The first of `$ids` the archive may not delete: one no older than the cut-off, or its
/// task's newest event, or the newest that records its status, its run, its decisions or its
/// place. An id no longer there isn't selected.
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

fn event_id(record: &RecordId) -> Result<EventId, BadRecord> {
    match &record.key {
        RecordIdKey::String(key) => EventId::new(key.clone()).ok(),
        _ => None,
    }
    .ok_or(BadRecord::Key("event"))
}

fn datetime(t: Timestamp) -> StoreResult<Datetime> {
    to_datetime(t).map_err(|e| StoreError::Unavailable(Box::new(e)))
}

/// [`crate::Store::archivable_events`]: one snapshot, held for up to
/// [`ARCHIVE_SELECT_TIMEOUT`], each statement within [`SELECT_STATEMENT_TIMEOUT`].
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
    let budgets = Budgets::new(store.max_reply());
    store
        .read_snapshot(ARCHIVE_SELECT_TIMEOUT, |tx, _| async move {
            let result = async {
                let candidates = Stmt::new(CANDIDATES).bind(CUTOFF, at).bind(LIMIT, fetch);
                let mut res = tx
                    .within(SELECT_STATEMENT_TIMEOUT, tx.run(candidates))
                    .await?;
                let mut ids: Vec<RecordId> = res.take((0, "id"))?;
                let candidates = &ids[..ids.len().min(wanted)];
                let keep = sized_prefix(candidates, budgets, |ids| sizes(&tx, ids)).await?;
                let has_more = keep < ids.len();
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

/// How many of `ids`, the oldest candidates, fit `budgets`; `sizes` reads their sizes, in the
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
        .read_within(ARCHIVE_DELETE_TIMEOUT, |tx| async move {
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
            .write_within(ARCHIVE_DELETE_TIMEOUT, |tx| async move {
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
    use surrealdb::types::RecordId;

    use super::{Budgets, MARKER, ROW_OVERHEAD, SIZE_BATCH, sized_prefix};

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

    /// The guard as the last migration that defines it leaves it.
    const GUARD: &str = include_str!("../../../schema/migrations/0012_procedures.surql");

    /// With its whitespace collapsed, so that SQL wrapped differently still compares.
    fn flat(s: &str) -> String {
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The guard tests the same predicates on `$before` that the archive tests on `$parent`, but
    /// for the newest record of a task's place, which only the archive keeps.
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
        let lists: [(&str, Records); 4] = [
            (status_verbs!(), EventVerb::records_status),
            (run_verbs!(), EventVerb::records_run),
            (decision_verbs!(), EventVerb::records_decisions),
            (place_verbs!(), EventVerb::records_place),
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
