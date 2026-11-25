//! The change feed (`changes_since`), the notifier's `deferrals_ended` scan, and full-text
//! `search` (roadmap **S6**). Each runs in one [`SurrealStore::read`] transaction, so what it
//! answers is one snapshot.
//!
//! The clock guard's read on each new connection is not here: it is the connection's own
//! (`surreal.rs`).
//!
//! **The change feed** (ADR 0004; docs/spikes/p0-4.md). `SHOW CHANGES` reads one table, so
//! `changes_since` reads `event`'s feed and `task`'s and merges them by versionstamp, one change
//! set per commit: `event`'s changes give the entries, in the order the commit wrote them, and
//! `task`'s the commits that wrote a task and no event, such as a lease extended, which have
//! none. A table's `define_table` entry is never returned. Because the two pages end at
//! different stamps, only what lies at or below the end of every full page is complete, so the
//! read goes on from there until it has the commits asked for or both feeds end.
//!
//! **Search** (docs/data-model.md, "Search"). Each word is asked of `task_title`, `task_body`
//! and `note_text` in a query of its own, one per field, and the words' hits are intersected
//! here. One field per query, and not `title @1@ $word OR body @2@ $word`: 4.0.1 scores a row
//! the `OR` matched through one field by the other field's partial match too, so for a word the
//! analyzer splits, such as `p0-2`, a body holding only `p` would count as matched and add to
//! the rank. A word's matches in a field are then exactly the rows the field's query returns.

use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{
    EventId, EventTask, EventVerb, HistoryEntry, HistoryPosition, ProjectKey, SearchField,
    SearchText, TaskId, TaskNumber, Versionstamp,
};
use serde::Deserialize;
use serde::de::IntoDeserializer;
use serde::de::value::Error as WireError;
use surrealdb::types::{Array, Datetime, Number, RecordId, RecordIdKey, SurrealValue, Value};

use crate::meta::known_project;
use crate::read::stored_actor;
use crate::surreal::{Fail, FeedTable, Param, Stmt, SurrealStore, Tx, from_datetime, to_datetime};
use crate::{ChangeSet, SearchHit, StoreError, StoreResult};

/// A record this module reads that doesn't decode: a bug, reported loudly as the source of
/// [`StoreError::Unavailable`], except in the change feed, which skips and logs it.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BadFeed {
    /// A record id that isn't a task's `[project, number]`.
    #[error("a record id that isn't a task's")]
    TaskKey,
    /// An entry of a change set that is none of the kinds `SHOW CHANGES` writes.
    #[error("a change that is neither an update, a delete nor a table's definition")]
    Change,
    /// An event whose fields don't fit their types.
    #[error("an event in the change feed that doesn't decode: its {0}")]
    Event(&'static str),
}

impl From<BadFeed> for Fail {
    fn from(e: BadFeed) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}

/// A task's id from its record id, `task:[project, number]`.
fn task_id(record: &RecordId) -> Result<TaskId, BadFeed> {
    let RecordIdKey::Array(key) = &record.key else {
        return Err(BadFeed::TaskKey);
    };
    let (project, number) =
        <(String, u32)>::from_value(Value::Array(key.clone())).map_err(|_| BadFeed::TaskKey)?;
    Ok(TaskId {
        project: ProjectKey::new(project).map_err(|_| BadFeed::TaskKey)?,
        number: TaskNumber::new(NonZeroU32::new(number).ok_or(BadFeed::TaskKey)?),
    })
}

// ---------------------------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------------------------

const WORDS: Param = Param::new("words");
const WORD: Param = Param::new("word");
const PROJECT: Param = Param::new("project");
const FIRST: Param = Param::new("first");
const PAST: Param = Param::new("past");

/// Below every task number: `task:[key, 0]` and `task:[key, 2^32]` bound exactly the project's
/// tasks.
const BELOW_FIRST: i64 = 0;
const PAST_LAST: i64 = 1 << 32;

/// `task:[key, number]`, for a bound of the project's tasks: `number` needn't be a task's.
fn task_bound(project: &ProjectKey, number: i64) -> RecordId {
    let key: Array = vec![
        Value::String(project.as_str().to_owned()),
        Value::Number(Number::Int(number)),
    ]
    .into();
    RecordId::new("task", key)
}

/// Each word as the `words` analyzer reads it: its terms.
const ANALYZE: &str = "RETURN array::map($words, |$word| search::analyze('words', $word))";

// One word's matches, one statement per field, in `SearchField`'s order: the task each row
// matched, and the field's BM25 score for it.
const WORD_EVERYWHERE: &str = "\
    SELECT id AS found, search::score(1) AS score FROM task WHERE title @1@ $word; \
    SELECT id AS found, search::score(1) AS score FROM task WHERE body @1@ $word; \
    SELECT task AS found, search::score(1) AS score FROM note WHERE body @1@ $word";
// A task's project is matched through `task_status`, whose first field it is, and a note's
// through `note_task`: the note's task lies between `task:[key, 0]` and `task:[key, 2^32]`,
// which holds exactly the project's tasks, since a task number is a `u32` above zero and the
// key is compared first. Both bounds are index ranges that 4.0.1 intersects with the full-text
// hits (a `BitmapAnd`), so neither filter waits for every project's hits; on 100,000 tasks a
// note filter on `record::id(task)[0]` ran after them and cost a project's search ~0.3 s.
const WORD_IN_PROJECT: &str = "\
    SELECT id AS found, search::score(1) AS score FROM task \
    WHERE title @1@ $word AND project = $project; \
    SELECT id AS found, search::score(1) AS score FROM task \
    WHERE body @1@ $word AND project = $project; \
    SELECT task AS found, search::score(1) AS score FROM note \
    WHERE body @1@ $word AND task > $first AND task < $past";

/// One row of a word's query: a task, and one field's score for it.
#[derive(Debug, SurrealValue)]
struct HitRow {
    found: RecordId,
    score: f64,
}

/// One word's matches in one task.
#[derive(Debug, Default)]
struct WordHit {
    title: Option<f64>,
    body: Option<f64>,
    /// The best score among the task's notes that match.
    note: Option<f64>,
}

impl WordHit {
    fn fields(&self) -> impl Iterator<Item = (SearchField, f64)> {
        [
            (SearchField::Title, self.title),
            (SearchField::Body, self.body),
            (SearchField::Notes, self.note),
        ]
        .into_iter()
        .filter_map(|(field, score)| score.map(|score| (field, score)))
    }
}

/// A task that every word so far has matched.
#[derive(Debug, Default)]
struct Found {
    /// The words' title, body and best-note scores, summed.
    score: f64,
    /// Where any of the words matched.
    matched: BTreeSet<SearchField>,
}

impl Found {
    fn add(&mut self, word: &WordHit) {
        for (field, score) in word.fields() {
            self.score += score;
            self.matched.insert(field);
        }
    }
}

/// The words to search `text` for: split at whitespace, each word's punctuation dropped, a word
/// left with no letter or digit dropped, and a word the analyzer reads as an earlier one, such
/// as `Relays` after `relay`, counted once. In the order of their terms, so that a query's words
/// in any order sum their scores alike.
///
/// The punctuation goes as the `words` analyzer's tokenizers would split it off: `blank` and
/// `class` make a term of each run of letters, of digits and of ASCII punctuation, and drop
/// whitespace and every other character, so each character that is neither a letter nor a digit
/// becomes a space. What the analyzer then reads is the word's terms without its punctuation
/// terms, so `fail?` asks for `fail`, and `p0-2` for `p`, `0` and `2`, all in one field (the
/// store's rule, as in the in-memory store: a punctuation term would match only text with the
/// same punctuation in the same field).
async fn words(tx: &Tx, text: &SearchText) -> Result<Vec<String>, Fail> {
    let split: Vec<String> = text
        .as_str()
        .split_whitespace()
        .map(without_punctuation)
        .filter(|word| !word.is_empty())
        .collect();
    let mut res = tx
        .run(Stmt::new(ANALYZE).bind(WORDS, split.clone()))
        .await?;
    // One list of terms for each word, in order.
    let terms: Vec<Vec<String>> = res.take(0)?;
    let mut distinct = BTreeMap::new();
    for (word, mut terms) in split.into_iter().zip(terms) {
        // A word is matched by its terms, in any order: with none, it could match nothing.
        terms.sort();
        if !terms.is_empty() {
            distinct.entry(terms).or_insert(word);
        }
    }
    Ok(distinct.into_values().collect())
}

/// `word`'s letters and digits, each run of anything else a single space between them: the
/// terms the `words` analyzer's tokenizers make of it, less those with no letter or digit.
fn without_punctuation(word: &str) -> String {
    word.split(|c: char| !c.is_alphanumeric())
        .filter(|run| !run.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The tasks that `word` matches, in their titles, bodies or notes.
async fn word_hits(
    tx: &Tx,
    project: Option<&ProjectKey>,
    word: &str,
) -> Result<BTreeMap<TaskId, WordHit>, Fail> {
    let stmt = match project {
        Some(project) => Stmt::new(WORD_IN_PROJECT)
            .bind(PROJECT, crate::meta::project_record(project))
            .bind(FIRST, task_bound(project, BELOW_FIRST))
            .bind(PAST, task_bound(project, PAST_LAST)),
        None => Stmt::new(WORD_EVERYWHERE),
    };
    let mut res = tx.run(stmt.bind(WORD, word.to_owned())).await?;
    // The statements' order: title, body, notes.
    let titles: Vec<HitRow> = res.take(0)?;
    let bodies: Vec<HitRow> = res.take(1)?;
    let notes: Vec<HitRow> = res.take(2)?;
    let mut hits: BTreeMap<TaskId, WordHit> = BTreeMap::new();
    for row in titles {
        hits.entry(task_id(&row.found)?).or_default().title = Some(row.score);
    }
    for row in bodies {
        hits.entry(task_id(&row.found)?).or_default().body = Some(row.score);
    }
    for row in notes {
        let best = &mut hits.entry(task_id(&row.found)?).or_default().note;
        *best = Some(best.map_or(row.score, |other| other.max(row.score)));
    }
    Ok(hits)
}

/// [`crate::Store::search`]: the tasks every word of `text` matches somewhere, ranked by the
/// sum of the words' scores, then by id, at most `limit`.
pub(crate) async fn search(
    store: &SurrealStore,
    project: Option<&ProjectKey>,
    text: &SearchText,
    limit: NonZeroU32,
) -> StoreResult<Vec<SearchHit>> {
    let limit = usize::try_from(limit.get()).unwrap_or(usize::MAX);
    store
        .read(|tx| async move {
            let result = async {
                if let Some(project) = project {
                    known_project(&tx, project).await?;
                }
                let mut found: Option<BTreeMap<TaskId, Found>> = None;
                for word in words(&tx, text).await? {
                    let hits = word_hits(&tx, project, &word).await?;
                    let kept = match found.take() {
                        None => hits
                            .iter()
                            .map(|(id, hit)| {
                                let mut first = Found::default();
                                first.add(hit);
                                (id.clone(), first)
                            })
                            .collect(),
                        Some(before) => before
                            .into_iter()
                            .filter_map(|(id, mut so_far)| {
                                so_far.add(hits.get(&id)?);
                                Some((id, so_far))
                            })
                            .collect::<BTreeMap<_, _>>(),
                    };
                    // No later word can bring a task back.
                    let none_left = kept.is_empty();
                    found = Some(kept);
                    if none_left {
                        break;
                    }
                }
                Ok(rank(found.unwrap_or_default(), limit))
            }
            .await;
            (tx, result)
        })
        .await
}

/// The hits, highest score first, then by task id; the limit applies after the ranking.
fn rank(found: BTreeMap<TaskId, Found>, limit: usize) -> Vec<SearchHit> {
    // A `BTreeMap` yields ids in order, and the sort is stable, so ties stay in id order.
    let mut ranked: Vec<(TaskId, Found)> = found.into_iter().collect();
    ranked.sort_by(|(_, a), (_, b)| b.score.total_cmp(&a.score));
    ranked
        .into_iter()
        .take(limit)
        .map(|(task, found)| SearchHit {
            task,
            matched: found.matched,
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The change feed
// ---------------------------------------------------------------------------------------------

/// The most commits one `changes_since` returns, and one `SHOW CHANGES` page holds.
const MAX_CHANGE_SETS: NonZeroU32 = NonZeroU32::new(1000).expect("not zero");

/// How many change sets a page asks for beyond those wanted, so the tables' definitions at the
/// start of the feed don't cost a second round for a small limit.
const DEFINITIONS: u32 = 2;

/// One change set as `SHOW CHANGES` returns it, for one table.
#[derive(Debug, SurrealValue)]
struct ChangeRow {
    versionstamp: u64,
    changes: Vec<Value>,
}

impl ChangeRow {
    /// Whether the change set only defines the table, which is no commit of Muster's.
    fn only_defines(&self) -> bool {
        self.changes
            .iter()
            .all(|change| matches!(change, Value::Object(o) if o.contains_key("define_table")))
    }
}

/// An `event` record as the feed carries it.
#[derive(Debug, SurrealValue)]
struct EventRecord {
    id: RecordId,
    task: Option<RecordId>,
    task_rev: Option<u32>,
    task_seq: Option<u16>,
    actor: String,
    verb: String,
    before: Option<serde_json::Value>,
    after: Option<serde_json::Value>,
    at: Datetime,
}

/// A stored string or number as one of `muster-core`'s types reads it from the wire.
fn from_wire<'de, T: Deserialize<'de>>(
    stored: impl IntoDeserializer<'de, WireError>,
    what: &'static str,
) -> Result<T, BadFeed> {
    T::deserialize(stored.into_deserializer()).map_err(|_| BadFeed::Event(what))
}

impl EventRecord {
    fn entry(self) -> Result<HistoryEntry, BadFeed> {
        let RecordIdKey::String(key) = self.id.key else {
            return Err(BadFeed::Event("id"));
        };
        let task = match (self.task, self.task_rev, self.task_seq) {
            (Some(task), Some(rev), Some(seq)) => Some(EventTask {
                id: task_id(&task)?,
                position: HistoryPosition {
                    task_rev: from_wire(rev, "revision")?,
                    seq,
                },
            }),
            (None, None, None) => None,
            // The schema's rule: a place exactly when there is a task.
            _ => return Err(BadFeed::Event("place in its task's history")),
        };
        let actor = stored_actor(&self.actor).ok_or(BadFeed::Event("actor"))?;
        Ok(HistoryEntry {
            id: EventId::new(key).map_err(|_| BadFeed::Event("id"))?,
            task,
            actor,
            verb: from_wire::<EventVerb>(self.verb, "verb")?,
            before: self.before,
            after: self.after,
            at: from_datetime(&self.at).ok_or(BadFeed::Event("time"))?,
        })
    }
}

/// The events one change set of `event`'s feed wrote, in the order written. A delete, which only
/// the archive makes, wrote none.
///
/// A change that doesn't decode is a bug, but it is skipped and logged, as `ready` skips a bad
/// task, and the rest of the commit is kept: failing the read would stall the notifier on that
/// commit for as long as it lies in the read window, and hold back every notice after it.
fn entries(stamp: u64, changes: Vec<Value>) -> Vec<HistoryEntry> {
    let mut written = Vec::new();
    for change in changes {
        match entry(change) {
            Ok(Some(entry)) => written.push(entry),
            Ok(None) => {}
            Err(e) => tracing::error!(
                versionstamp = stamp,
                error = %e,
                "a change in the feed doesn't decode; skipped"
            ),
        }
    }
    written
}

/// The event one change wrote: `None` for a delete or a table's definition.
fn entry(change: Value) -> Result<Option<HistoryEntry>, BadFeed> {
    let Value::Object(mut change) = change else {
        return Err(BadFeed::Change);
    };
    if let Some(record) = change.remove("update") {
        let record = EventRecord::from_value(record).map_err(|_| BadFeed::Event("fields"))?;
        Ok(Some(record.entry()?))
    } else if change.contains_key("delete") || change.contains_key("define_table") {
        Ok(None)
    } else {
        Err(BadFeed::Change)
    }
}

/// One page of one table's feed.
async fn page(
    tx: &Tx,
    table: FeedTable,
    since: Versionstamp,
    size: NonZeroU32,
) -> Result<Vec<ChangeRow>, Fail> {
    let mut res = tx.run(Stmt::show_changes(table, since, size)).await?;
    Ok(res.take(0)?)
}

/// The first `limit` commits at or after `since` in the `task` and `event` feeds together.
async fn change_sets(
    tx: &Tx,
    since: Versionstamp,
    limit: NonZeroU32,
) -> Result<Vec<ChangeSet>, Fail> {
    let limit = limit.min(MAX_CHANGE_SETS);
    let size = limit.saturating_add(DEFINITIONS).min(MAX_CHANGE_SETS);
    let wanted = usize::try_from(limit.get()).unwrap_or(usize::MAX);
    let full = usize::try_from(size.get()).unwrap_or(usize::MAX);
    let mut found = Vec::new();
    let mut from = since;
    loop {
        let events = page(tx, FeedTable::Event, from, size).await?;
        let tasks = page(tx, FeedTable::Task, from, size).await?;
        // A full page says nothing past its last stamp: a commit above it may be in either
        // table's feed without being in this read. Only what is at or below the end of every
        // full page is complete.
        let complete_to = [&events, &tasks]
            .into_iter()
            .filter(|rows| rows.len() >= full)
            .filter_map(|rows| rows.last().map(|row| row.versionstamp))
            .min();
        let complete = |stamp: u64| complete_to.is_none_or(|end| stamp <= end);

        // Each commit once, by its stamp, with its events.
        let mut commits: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
        for row in tasks {
            if complete(row.versionstamp) && !row.only_defines() {
                commits.entry(row.versionstamp).or_default();
            }
        }
        for row in events {
            if complete(row.versionstamp) && !row.only_defines() {
                commits
                    .entry(row.versionstamp)
                    .or_default()
                    .extend(row.changes);
            }
        }
        for (stamp, changes) in commits {
            found.push(ChangeSet {
                versionstamp: Versionstamp::from_raw(stamp),
                entries: entries(stamp, changes),
            });
            if found.len() >= wanted {
                return Ok(found);
            }
        }
        match complete_to.and_then(|end| end.checked_add(1)) {
            Some(next) => from = Versionstamp::from_raw(next),
            None => return Ok(found),
        }
    }
}

/// [`crate::Store::changes_since`].
pub(crate) async fn changes_since(
    store: &SurrealStore,
    since: Versionstamp,
    limit: NonZeroU32,
) -> StoreResult<Vec<ChangeSet>> {
    store
        .read(|tx| async move {
            let result = change_sets(&tx, since, limit).await;
            (tx, result)
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// Deferrals
// ---------------------------------------------------------------------------------------------

const AFTER_TIME: Param = Param::new("after_time");
const UNTIL_TIME: Param = Param::new("until_time");
const DEFERRED: Param = Param::new("deferred");
const CANDIDATES: Param = Param::new("candidates");

/// The tasks, of any status, whose own deferral ended in `($after_time, $until_time]`.
const ENDED: &str = "SELECT VALUE id FROM task \
    WHERE defer_until > $after_time AND defer_until <= $until_time";
/// Their children, whose readiness a parent's deferral decides.
const CHILDREN: &str = "RETURN array::flatten($deferred->parent_of->task)";
const STILL_OPEN: &str = "SELECT VALUE id FROM $candidates WHERE status = 'open'";

/// [`crate::Store::deferrals_ended`]: the open tasks whose deferral, or whose parent's, ended
/// in `(after, until]`, in id order.
pub(crate) async fn deferrals_ended(
    store: &SurrealStore,
    after: Timestamp,
    until: Timestamp,
) -> StoreResult<Vec<TaskId>> {
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx
                    .run(
                        Stmt::new(ENDED)
                            .bind(AFTER_TIME, to_datetime(after)?)
                            .bind(UNTIL_TIME, to_datetime(until)?),
                    )
                    .await?;
                let mut candidates: Vec<RecordId> = res.take(0)?;
                if candidates.is_empty() {
                    return Ok(Vec::new());
                }
                let mut res = tx
                    .run(Stmt::new(CHILDREN).bind(DEFERRED, candidates.clone()))
                    .await?;
                let children: Vec<RecordId> = res.take(0)?;
                candidates.extend(children);
                let mut res = tx
                    .run(Stmt::new(STILL_OPEN).bind(CANDIDATES, candidates))
                    .await?;
                let open: Vec<RecordId> = res.take(0)?;
                // A set: a task whose own deferral and parent's both ended is listed once.
                let ids = open
                    .iter()
                    .map(task_id)
                    .collect::<Result<BTreeSet<_>, _>>()?;
                Ok(ids.into_iter().collect())
            }
            .await;
            (tx, result)
        })
        .await
}
