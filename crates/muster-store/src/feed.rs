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
//! read goes on from there until it has the commits asked for or both feeds end. Rows past the
//! complete stamp (and an ended table's empty tail) are kept for the next page of the same read
//! rather than queried again, since `SHOW CHANGES` scans the call's read-only snapshot.
//!
//! **A page's size** ([`FeedPaging`]). `SHOW CHANGES` takes a `LIMIT` of change sets and
//! nothing else: no projection, and 4.0.1 parses it in no subquery. A change set of `task`'s
//! feed holds every task its commit wrote, whole, so a page of 102 commits of tasks with 1 MiB
//! bodies was a reply over 100 MiB, past the SDK's 64 MiB limit on one WebSocket message, and
//! the SDK answers that by resetting the connection and failing every call in flight on it
//! (GitHub #459). So each page asks for as many change sets as fit a byte budget at the size
//! of the largest change set the reader's last page of the table held, and at most twice as many
//! as that page held; each table's pages are sized apart (GitHub #835). A page that fails anyway leaves the read with the commits it had, and the
//! reader's pages ask for one change set each until they are past where it failed. A page also
//! fits the budget with the commits the reader has already read that it can reach, so going
//! back over a burst, as `musterd`'s readers do at each poll, doesn't pass the limit again
//! (GitHub #721). Each reader
//! keeps its own sizes, so that one reading small commits never sizes another's read of large
//! ones.
//!
//! **Search** (docs/data-model.md, "Search"). Each word is asked of `task_title`, `task_body`
//! and `note_text` in a statement of its own, one per field and one request each, whose rows
//! are compact (a task's project key, its number and the field's score). Each response is
//! folded into a small map of the tasks every word so far found before the next is asked for,
//! and only the top `limit` are ranked and named at the end, so `musterd` holds one field's
//! rows and a few dozen bytes a candidate, not every hit of every word as decoded records
//! (#122).
//! One field per statement, and not `title @1@ $word OR body @2@ $word`: 4.0.1 scores a row
//! the `OR` matched through one field by the other field's partial match too, so for a word the
//! analyzer splits, such as `p0-2`, a body holding only `p` would count as matched and add to
//! the rank. A word's matches in a field are then exactly the rows the field's statement
//! returns.

use core::num::NonZeroU32;
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use jiff::Timestamp;
use muster_core::{
    EventId, EventTask, EventVerb, HistoryEntry, HistoryPosition, ProjectKey, SearchField,
    SearchText, TaskId, TaskNumber, Versionstamp,
};
use serde::Deserialize;
use serde::de::IntoDeserializer;
use serde::de::value::Error as WireError;
use surrealdb::types::{
    Array, Datetime, Number, QueryError, RecordId, RecordIdKey, SurrealValue, Value,
};

use crate::meta::known_project;
use crate::read::stored_actor;
use crate::surreal::{
    Fail, FeedTable, Param, Stmt, SurrealStore, Tx, from_datetime, timed_out, to_datetime,
};
use crate::{ChangeSet, SearchHit, StoreError, StoreResult};

#[cfg(test)]
#[path = "search_tests.rs"]
mod search_tests;

#[path = "background_feed.rs"]
mod background;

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

/// A field's statement bounds itself on the server by the time left before the store call's
/// deadline: cancelling a transaction that ran out of time doesn't stop a statement SurrealDB is
/// still running.
const BOUND: Param = Param::new("bound");

/// The least a statement is given, so that a call at its deadline still sends a positive
/// `TIMEOUT` (which SurrealDB refuses at once) and never one of zero.
const LEAST_BOUND: Duration = Duration::from_millis(1);

/// The store call's deadline as a search's field statements, and a read of the change feed,
/// see it.
#[derive(Debug, Clone, Copy)]
struct CallDeadline {
    /// No later than the store's own deadline for the call.
    until: Instant,
    /// The store call's timeout ([`SurrealStore::transaction_timeout`]).
    after: Duration,
}

impl CallDeadline {
    /// Taken before the call starts, so `until` comes no later than the store's deadline.
    fn starting_now(after: Duration) -> Self {
        Self {
            until: Instant::now() + after,
            after,
        }
    }

    /// The time left, at least [`LEAST_BOUND`]: a field statement's `TIMEOUT`, so that the
    /// statements of a search share the call's deadline instead of each getting all of it.
    fn left(self) -> Duration {
        self.until
            .saturating_duration_since(Instant::now())
            .max(LEAST_BOUND)
    }

    /// Whether less than half the call's time is left.
    fn half_gone(self) -> bool {
        self.until.saturating_duration_since(Instant::now()) < self.after / 2
    }

    /// A statement the server stopped at its `TIMEOUT` ends the call as the store's own
    /// deadline does ([`crate::TransactionTimedOut`]); any other failure is left as it is.
    fn stopped(self, e: Fail) -> Fail {
        match e {
            Fail::Db(e) if matches!(e.query_details(), Some(QueryError::TimedOut { .. })) => {
                timed_out(self.after)
            }
            e => e,
        }
    }
}
const WORD: Param = Param::new("word");

// One word's matches in one field, a statement and a request each, in `SearchField`'s order:
// each row the task, as its project key and number (no record id, which decodes to a table
// name and an array per row), and the field's BM25 score.
const TITLES_EVERYWHERE: &str = "SELECT VALUE [record::id(id)[0], record::id(id)[1], \
    search::score(1)] FROM task WHERE title @1@ $word TIMEOUT $bound";
const BODIES_EVERYWHERE: &str = "SELECT VALUE [record::id(id)[0], record::id(id)[1], \
    search::score(1)] FROM task WHERE body @1@ $word TIMEOUT $bound";
const NOTES_EVERYWHERE: &str = "SELECT VALUE [record::id(task)[0], record::id(task)[1], \
    search::score(1)] FROM note WHERE body @1@ $word TIMEOUT $bound";
// A task's project is matched through `task_status`, whose first field it is, and a note's
// through `note_task`: the note's task lies between `task:[key, 0]` and `task:[key, 2^32]`,
// which holds exactly the project's tasks, since a task number is a `u32` above zero and the
// key is compared first. Both bounds are index ranges that 4.0.1 intersects with the full-text
// hits (a `BitmapAnd`), so neither filter waits for every project's hits; on 100,000 tasks a
// note filter on `record::id(task)[0]` ran after them and cost a project's search ~0.3 s.
const TITLES_IN_PROJECT: &str = "SELECT VALUE [record::id(id)[0], record::id(id)[1], \
    search::score(1)] FROM task WHERE title @1@ $word AND project = $project TIMEOUT $bound";
const BODIES_IN_PROJECT: &str = "SELECT VALUE [record::id(id)[0], record::id(id)[1], \
    search::score(1)] FROM task WHERE body @1@ $word AND project = $project TIMEOUT $bound";
const NOTES_IN_PROJECT: &str = "SELECT VALUE [record::id(task)[0], record::id(task)[1], \
    search::score(1)] FROM note WHERE body @1@ $word AND task > $first AND task < $past \
    TIMEOUT $bound";

/// The fields a word is asked of, in the order its scores are added.
const FIELDS: [SearchField; 3] = [SearchField::Title, SearchField::Body, SearchField::Notes];

/// `field`'s statement for one word, in `project` or everywhere.
fn field_statement(field: SearchField, project: Option<&ProjectKey>, bound: Duration) -> Stmt {
    let stmt = match (field, project) {
        (SearchField::Title, None) => Stmt::new(TITLES_EVERYWHERE),
        (SearchField::Body, None) => Stmt::new(BODIES_EVERYWHERE),
        (_, None) => Stmt::new(NOTES_EVERYWHERE),
        (SearchField::Title, Some(_)) => Stmt::new(TITLES_IN_PROJECT),
        (SearchField::Body, Some(_)) => Stmt::new(BODIES_IN_PROJECT),
        (_, Some(_)) => Stmt::new(NOTES_IN_PROJECT),
    };
    let stmt = stmt.bind(BOUND, bound);
    match (field, project) {
        (SearchField::Title | SearchField::Body, Some(project)) => {
            stmt.bind(PROJECT, crate::meta::project_record(project))
        }
        (_, Some(project)) => stmt
            .bind(FIRST, task_bound(project, BELOW_FIRST))
            .bind(PAST, task_bound(project, PAST_LAST)),
        (_, None) => stmt,
    }
}

/// A task while the words are read: its project's place in [`Projects`], and its number.
type Key = (u32, u32);

/// The projects the hits are in, each key held once.
#[derive(Debug, Default)]
struct Projects {
    keys: Vec<ProjectKey>,
    places: HashMap<String, u32>,
}

impl Projects {
    fn place(&mut self, key: String) -> Result<u32, BadFeed> {
        if let Some(place) = self.places.get(&key) {
            return Ok(*place);
        }
        let place = u32::try_from(self.keys.len()).map_err(|_| BadFeed::TaskKey)?;
        self.keys
            .push(ProjectKey::new(key.as_str()).map_err(|_| BadFeed::TaskKey)?);
        self.places.insert(key, place);
        Ok(place)
    }

    fn task(&self, (place, number): Key) -> Result<TaskId, BadFeed> {
        let project = usize::try_from(place)
            .ok()
            .and_then(|place| self.keys.get(place))
            .ok_or(BadFeed::TaskKey)?;
        Ok(TaskId {
            project: project.clone(),
            number: TaskNumber::new(NonZeroU32::new(number).ok_or(BadFeed::TaskKey)?),
        })
    }
}

/// A task that every word so far has matched.
#[derive(Debug, Clone, Copy, Default)]
struct Found {
    /// The words' title, body and best-note scores, added in that order, word by word.
    score: f64,
    /// Where any of the words matched: a bit for each of [`FIELDS`].
    matched: u8,
    /// How many words have matched it.
    words: usize,
}

/// One field's matches for one word, read as one response: each row a task and the field's
/// score for it, its best note's for notes. The response is dropped before the next is asked
/// for, so `musterd` holds one field's rows at a time.
async fn field_hits(
    tx: &Tx,
    projects: &mut Projects,
    stmt: Stmt,
    field: SearchField,
    deadline: CallDeadline,
) -> Result<HashMap<Key, f64>, Fail> {
    let rows: Vec<Value> = tx
        .run(stmt)
        .await
        .map_err(|e| deadline.stopped(e))?
        .take(0)?;
    #[cfg(test)]
    let _ = search_tests::RESPONSES.try_with(|sizes| sizes.borrow_mut().push(rows.len()));
    let mut hits = HashMap::with_capacity(rows.len());
    for row in rows {
        let (key, number, score) =
            <(String, u32, f64)>::from_value(row).map_err(|_| BadFeed::TaskKey)?;
        let task = (projects.place(key)?, number);
        if field == SearchField::Notes {
            let best = hits.entry(task).or_insert(score);
            *best = best.max(score);
        } else {
            hits.insert(task, score);
        }
    }
    Ok(hits)
}

/// The tasks every word of `text` matches somewhere, highest summed score first, then by id, at
/// most `limit`, each with its score: [`search`]'s answer.
///
/// Each word is read field by field, a response each, and folded into a map of the tasks every
/// word so far found, a few dozen bytes a task, before the next is asked for: the first word's
/// tasks enter it, a later word's add to those already in it, and a task a word didn't find
/// leaves it.
/// A task's scores are added as the per-word reads added them, title, body and best note for the
/// first word, then the second's, so the sums are the same bit for bit. Only the top `limit`
/// are then sorted and named. Each statement's `TIMEOUT` is the time `deadline` leaves.
async fn ranked(
    tx: &Tx,
    project: Option<&ProjectKey>,
    text: &SearchText,
    limit: NonZeroU32,
    deadline: CallDeadline,
) -> Result<Vec<(SearchHit, f64)>, Fail> {
    let mut projects = Projects::default();
    let mut found: HashMap<Key, Found> = HashMap::new();
    for (word, asked) in words(tx, text).await?.into_iter().enumerate() {
        for (bit, field) in FIELDS.into_iter().enumerate() {
            let bound = deadline.left();
            #[cfg(test)]
            let _ = search_tests::BOUNDS.try_with(|bounds| bounds.borrow_mut().push(bound));
            let stmt = field_statement(field, project, bound).bind(WORD, asked.clone());
            for (task, score) in field_hits(tx, &mut projects, stmt, field, deadline).await? {
                let so_far = if word == 0 {
                    found.entry(task).or_default()
                } else if let Some(so_far) = found.get_mut(&task) {
                    so_far
                } else {
                    continue;
                };
                so_far.score += score;
                so_far.matched |= 1 << bit;
                so_far.words = word + 1;
            }
        }
        // No later word can bring a task back.
        found.retain(|_, so_far| so_far.words == word + 1);
        if found.is_empty() {
            break;
        }
    }
    let by_rank = |a: &(Key, Found), b: &(Key, Found)| {
        b.1.score
            .total_cmp(&a.1.score)
            .then_with(|| projects.keys[a.0.0 as usize].cmp(&projects.keys[b.0.0 as usize]))
            .then(a.0.1.cmp(&b.0.1))
    };
    let mut top: Vec<(Key, Found)> = found.into_iter().collect();
    let limit = usize::try_from(limit.get()).unwrap_or(usize::MAX);
    if top.len() > limit {
        top.select_nth_unstable_by(limit, by_rank);
        top.truncate(limit);
    }
    top.sort_unstable_by(by_rank);
    top.into_iter()
        .map(|(task, found)| {
            let matched = FIELDS
                .into_iter()
                .enumerate()
                .filter(|(bit, _)| found.matched & (1 << bit) != 0)
                .map(|(_, field)| field)
                .collect();
            let hit = SearchHit {
                task: projects.task(task)?,
                matched,
            };
            Ok((hit, found.score))
        })
        .collect::<Result<_, BadFeed>>()
        .map_err(Fail::from)
}

/// The words to search `text` for: split at whitespace, each word's punctuation dropped, a word
/// left with no term dropped (no letter or digit, or only stopwords, such as `the`), and a word
/// the analyzer reads as an earlier one, such as `Relays` after `relay`, counted once. In the
/// order of their terms, so that a query's words in any order sum their scores alike.
///
/// The punctuation goes as the `words` analyzer's function drops it (`0009_stopwords`): each
/// character that is neither a letter nor a digit becomes a space, so `fail?` asks for `fail`,
/// and `p0-2` for `p`, `0` and `2`, all in one field. A word is split here, at whitespace, before
/// the analyzer reads it, because each word must match as a whole in one field. The analyzer
/// gives a stopword no term ([`muster_core::STOPWORDS`]), so `restart the relay` asks for
/// `restart` and `relay`; `SearchText` refuses text of stopwords alone, so a word is left.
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

/// [`crate::Store::search`]: the tasks every word of `text` matches somewhere, ranked by the
/// sum of the words' scores, then by id, at most `limit` ([`ranked`]).
pub(crate) async fn search(
    store: &SurrealStore,
    project: Option<&ProjectKey>,
    text: &SearchText,
    limit: NonZeroU32,
) -> StoreResult<Vec<SearchHit>> {
    let deadline = CallDeadline::starting_now(store.transaction_timeout());
    store
        .read(|tx| async move {
            let result = async {
                if let Some(project) = project {
                    known_project(&tx, project).await?;
                }
                let hits = ranked(&tx, project, text, limit, deadline).await?;
                Ok(hits.into_iter().map(|(hit, _)| hit).collect())
            }
            .await;
            (tx, result)
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// The change feed
// ---------------------------------------------------------------------------------------------

/// The most commits one `changes_since` returns, and one `SHOW CHANGES` page holds.
const MAX_CHANGE_SETS: NonZeroU32 = NonZeroU32::new(1000).expect("not zero");

/// How many change sets a page asks for beyond those wanted, so the tables' definitions at the
/// start of the feed don't cost a second round for a small limit.
const DEFINITIONS: u32 = 2;

/// How many change sets a reader's first page asks for, before it has seen a commit: one,
/// since an import's commit, which can't be split, can be a change set of tens of MiB (each
/// imported task whole in `task`'s feed, up to 30,000 events in `event`'s), and a few of them
/// on one page would pass the SDK's limit.
const FIRST_PAGE: u32 = 1;

/// How many times as many change sets as the reader's last page held the next may ask for.
/// A page sized at the budget for the small commits its last page held can still meet large
/// ones, and its reply pass the limit only if they average eight times (the limit over the
/// budget) the largest it was sized for; growing by at most two at a time, a reader that
/// moves from small commits to large ones meets them in a page about as long as the last.
const GROWTH: u32 = 2;

/// A reader's paging of the change feed: how many change sets its next `SHOW CHANGES` asks
/// for, and where its last read stopped.
///
/// A page asks for as many change sets as fit the store's budget (an eighth of the SDK's
/// limit) at the size of the largest the reader's last page of the same table held, at most
/// twice as many as that page held, from one to `SHOW CHANGES`' cap of 1,000; one for the
/// reader's first page of the table (each table's pages have sizes of their own: GitHub #835). A page can still meet a burst of commits far larger than those it was sized
/// for and pass the limit, which resets the connection. Such a page fails, as one does that
/// errs some other way or that the call's deadline drops. Then:
///
/// - the read keeps the commits it had already read and returns them, and
///   [`FeedPaging::cut_short`] says it stopped short, so the reader goes on from the last of
///   them instead of reading them again;
/// - the reader's pages ask for one change set each until it has read, from the stamp where
///   the failed page began, as many as it asked for of each table, where its feed has as many, each counted once however often it is read, so its next read gets through the
///   commits that failed one at a time, wherever it starts from; the page after them is sized
///   at the largest of them. A page that fails meanwhile leaves the span as it was.
///
/// So each read after a failed page makes progress, and in one pass through the feed (one
/// call, or several that each go on from where the last ended) a burst of large commits costs
/// a reader at most one reply past the limit, unless a single change set is past it. A reader
/// that goes back over a burst it has read, as `musterd`'s followers do over the overlap at
/// each poll (ADR 0004), doesn't pass the limit for it again: it keeps the sizes of the last
/// commits it has read, each table's apart, by stamp, and a page also fits the budget with
/// those it can reach. So only a burst the reader hasn't read can cost it a reply past the
/// limit, unless it has read over 4,096 commits of the same table since (GitHub #721).
///
/// Each reader keeps its own ([`crate::Store::changes_since_paged`]): the notifier, each
/// `GET /v1/stream`, the search index's keeper, the clock guard. Shared, a reader of small
/// commits would make the next read of another ask for a thousand of the large ones it is
/// about to read, and fail (GitHub #459).
#[derive(Debug)]
pub struct FeedPaging {
    /// Which reader this is, for logs and tests.
    reader: u64,
    state: Mutex<PagingState>,
    /// Background readers need project markers and normal events, rather than imported history.
    background: bool,
}

/// The span of a page that failed, which the reader reads one change set a page.
#[derive(Debug, Clone, Copy)]
struct Careful {
    /// Where the span's next unread change set is looked for: at first the stamp where the
    /// failed page began, then past each page read.
    from: u64,
    /// How many change sets at or past `from` are still to be read of each table's feed, in the
    /// order [`FeedPaging::read_pages`] is given them: at first as many as the failed pages
    /// asked for of it, whichever table's page it was that failed. The two tables' pages reach as far
    /// as each other only by chance, and the read that failed kept nothing of either, so one
    /// table's change sets say nothing of whether the other's are read (GitHub #693).
    left: Unread,
    /// The largest change set of each table read so far at or past `from`, in bytes.
    largest: Largest,
}

/// A number of change sets for each of the public feed's two tables; the background feed, which
/// is one table, uses the first.
type Unread = [u32; 2];

/// The largest change set of each table, in bytes, in the same order; `None` for a table with
/// no commit.
type Largest = [Option<u64>; 2];

/// For a table whose feed has no more change sets, or that the feed doesn't have: as many as
/// any span has left.
const TABLE_ENDED: u32 = u32::MAX;

/// What a [`FeedPaging`] knows of the reader's last pages.
#[derive(Debug, Default)]
struct PagingState {
    /// Cached migrated-prefix end: not read yet, absent, or past its last source stamp.
    background_start: Prefix,
    /// The largest change set of a commit each table's last page that held one held, in bytes
    /// ([`wire_size`]); `None` before the first.
    largest: Largest,
    /// How many change sets each table's last page held.
    held: [u32; 2],
    /// After a page that failed, the change sets left to read one a page.
    careful: Option<Careful>,
    /// Whether the last read stopped before it had the commits asked for or the feed's end.
    cut_short: bool,
    /// The commits the reader has read, for a page that starts before them again.
    known: Known,
}

/// The most commits of each table a reader remembers ([`Known`]): 64 KiB a table, 128 KiB a
/// reader, at most. At about 800 commits a second of one table, that is the 5 s a poll goes
/// back over.
const REMEMBERED: usize = 4096;

/// The last commits a reader has read, by stamp, each table's apart, with the size of their
/// change sets in bytes, so that a page that starts before them again is sized for them
/// (GitHub #721).
///
/// `musterd`'s readers go back over what they read: each poll reads again from the overlap,
/// 5 s of stamps before the newest delivered (ADR 0004). A page sized only by the last page,
/// which at the head of the feed held small commits, would meet a burst it has already read
/// with as many change sets as the small ones fit, and pass the limit again at each poll.
///
/// Every commit is kept, small or large, so that a page asks for as many of the small ones
/// before a large one as fit, not one at a time. A table's page of `n` change sets holds the
/// first `n` of that table's from where it starts, which can lie far past the first `n`
/// commits, so each table's are kept apart. A page whose change sets are all known therefore
/// comes to the budget at most (an eighth of the limit), or is one change set, which alone
/// can be past the budget. Only commits the reader has read are known: a burst it hasn't read
/// yet, a commit that becomes visible late, or one older than the [`REMEMBERED`] it keeps,
/// only take a page's slots, and the page is sized for them as before, so such a burst still
/// costs the one reply past the limit a pass allows.
#[derive(Debug, Default)]
struct Known {
    /// Each table's, in the order [`FeedPaging::read_pages`] is given them, oldest first, one
    /// entry a stamp: the stamp and the change set's size.
    tables: [VecDeque<(u64, u64)>; 2],
}

impl Known {
    /// A change set of `size` bytes of table `table` was read at `stamp`.
    fn read(&mut self, table: usize, stamp: u64, size: u64) {
        let Some(known) = self.tables.get_mut(table) else {
            return;
        };
        match known.binary_search_by_key(&stamp, |&(at, _)| at) {
            // A page read again.
            Ok(at) => {
                if let Some(commit) = known.get_mut(at) {
                    commit.1 = commit.1.max(size);
                }
            }
            // Full, and older than every commit kept: it would be the one let go.
            Err(0) if known.len() >= REMEMBERED => {}
            Err(at) => {
                // Let the oldest go first, so the queue never holds more than it keeps.
                let at = if known.len() >= REMEMBERED {
                    known.pop_front();
                    at - 1
                } else {
                    at
                };
                known.insert(at, (stamp, size));
            }
        }
    }

    /// How many change sets a page of table `table` from stamp `from` may ask for, at most
    /// `size`, so that the commits known that it can reach come to `budget`: a page of `n`
    /// change sets holds at most the first `n` of the table's known at or past `from`. Never
    /// fewer than one.
    fn fit(&self, table: usize, from: u64, budget: u64, size: u32) -> u32 {
        let Some(known) = self.tables.get(table) else {
            return size;
        };
        let start = known.partition_point(|&(at, _)| at < from);
        let mut sum = 0_u64;
        let mut fit = 0_u32;
        for &(_, bytes) in known.range(start..) {
            sum = sum.saturating_add(bytes);
            if fit >= size || sum > budget {
                break;
            }
            fit += 1;
        }
        if fit < size && sum > budget {
            fit.max(1)
        } else {
            size
        }
    }
}

/// A background reader's knowledge of the migrated prefix.
#[derive(Debug, Clone, Copy, Default)]
enum Prefix {
    #[default]
    Unread,
    Empty,
    End(u64),
}

impl Default for FeedPaging {
    fn default() -> Self {
        Self::new()
    }
}

impl FeedPaging {
    /// Paging for a reader that has read nothing yet.
    #[must_use]
    pub fn new() -> Self {
        static READERS: AtomicU64 = AtomicU64::new(1);
        Self {
            reader: READERS.fetch_add(1, Ordering::Relaxed),
            state: Mutex::new(PagingState::default()),
            background: false,
        }
    }

    /// Paging for the notifier or search keeper: imports carry project keys and no events.
    /// The public stream continues to use [`Self::new`], which includes imported history.
    #[must_use]
    pub fn background() -> Self {
        Self {
            background: true,
            ..Self::new()
        }
    }

    /// A number that tells this reader's paging from every other's in this process.
    #[must_use]
    pub fn reader(&self) -> u64 {
        self.reader
    }

    /// Whether the reader's last read stopped before it had the commits it asked for or the
    /// feed's end: a page failed, perhaps because its reply passed the limit, or the read ran
    /// short of time, after it had read the commits it returned. The reader should go on from
    /// the last of them as it would after a full page, not take the read for the feed's end.
    #[must_use]
    pub fn cut_short(&self) -> bool {
        self.lock().cut_short
    }

    /// Sets what [`Self::cut_short`] answers, for the tests of a reader: a store of their
    /// own, which pages nothing, can't otherwise cut a read short.
    #[cfg(feature = "test-util")]
    pub fn set_cut_short(&self, cut_short: bool) {
        self.lock().cut_short = cut_short;
    }

    /// Whether this is a background reader's paging ([`Self::background`]): its pages hold an
    /// import's project marker instead of its history.
    #[must_use]
    pub fn is_background(&self) -> bool {
        self.background
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PagingState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The change sets the next page of each table asks for, to come to about `budget` bytes, at
    /// most `cap`, each table's sized by its own commits: `task`'s and `event`'s differ widely
    /// in size, and sized alike, one large event ahead made the reader read every renewal
    /// before it one a page (GitHub #835). A feed of one table takes the first. A page from
    /// stamp `from` also fits the budget with the commits the reader has read at or past `from`
    /// ([`Known`]), so that going back over a burst never sizes a page for the small commits
    /// read since.
    pub(crate) fn sizes(
        &self,
        budget: u64,
        cap: NonZeroU32,
        from: Versionstamp,
    ) -> [NonZeroU32; 2] {
        let state = self.lock();
        core::array::from_fn(|table| {
            let next = match (state.careful, state.largest[table]) {
                (Some(_), _) => 1,
                (None, None) => FIRST_PAGE,
                (None, Some(largest)) => u32::try_from(budget / largest.max(1))
                    .unwrap_or(u32::MAX)
                    .clamp(1, MAX_CHANGE_SETS.get())
                    .min(state.held[table].max(1).saturating_mul(GROWTH)),
            };
            let next = next.min(cap.get());
            let next = state.known.fit(table, from.get(), budget, next);
            NonZeroU32::new(next).unwrap_or(NonZeroU32::MIN)
        })
    }

    /// A read begins.
    pub(crate) fn begin(&self) {
        self.lock().cut_short = false;
    }

    /// The read stopped short, after it had read the commits it returns.
    pub(crate) fn stopped_short(&self) {
        self.lock().cut_short = true;
    }

    /// Pages were read at once from one stamp, one of each table's feed: `pages`. Only
    /// commits size the next: a table's definition, the first change set of its feed, is a
    /// few bytes, and a first page that held only the two would have sized the next for a
    /// thousand of the commits after them. Every commit's size is kept ([`Known`]).
    pub(crate) fn read_pages(&self, pages: &[&[ChangeRow]]) {
        {
            let mut state = self.lock();
            for (table, page) in pages.iter().enumerate() {
                for row in page.iter().filter(|row| !row.only_defines()) {
                    state.known.read(table, row.versionstamp, row.size());
                }
            }
        }
        let largest = |past: u64| -> Largest {
            core::array::from_fn(|table| {
                pages
                    .get(table)?
                    .iter()
                    .filter(|row| row.versionstamp >= past && !row.only_defines())
                    .map(ChangeRow::size)
                    .max()
            })
        };
        // How far the feed was read: where the shorter page ends. What a table's page holds
        // past it is read again from there.
        let end = pages
            .iter()
            .filter_map(|page| page.last().map(|row| row.versionstamp))
            .min();
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let held =
            core::array::from_fn(|table| pages.get(table).map_or(0, |page| count(page.len())));
        let unread = |past: u64| -> Unread {
            let span = past..=end.unwrap_or(u64::MAX);
            core::array::from_fn(|table| match pages.get(table) {
                Some(page) if !page.is_empty() => count(
                    page.iter()
                        .filter(|row| span.contains(&row.versionstamp))
                        .count(),
                ),
                _ => TABLE_ENDED,
            })
        };
        let past = self.lock().careful.map(|careful| careful.from);
        self.read(
            largest(0),
            held,
            past.map(|past| (unread(past), largest(past))),
        );
        if let Some(end) = end {
            self.read_to(end);
        }
    }

    /// The feed was read up to stamp `end`: while a failed page's span is read, a change set at
    /// or before it doesn't count again, as when the deadline drops a call part way through the
    /// span and the reader reads the same pages again.
    fn read_to(&self, end: u64) {
        if let Some(careful) = self.lock().careful.as_mut() {
            careful.from = careful.from.max(end.saturating_add(1));
        }
    }

    /// A page of each table was read that held `held` change sets, the largest commit among
    /// them `largest` bytes (`None`: no commit, which says nothing about sizes); `past`, while
    /// the reader reads a failed page's span, is how many of each table's it had not read
    /// before ([`TABLE_ENDED`] for a table with no more), and the largest commit at or past
    /// where the span's next one is looked for.
    fn read(&self, largest: Largest, held: [u32; 2], past: Option<(Unread, Largest)>) {
        let mut state = self.lock();
        state.held = held;
        let Some(mut careful) = state.careful else {
            for (known, read) in state.largest.iter_mut().zip(largest) {
                *known = read.or(*known);
            }
            return;
        };
        let (read, past_largest) = past.unwrap_or_default();
        for (left, read) in careful.left.iter_mut().zip(read) {
            *left = left.saturating_sub(read);
        }
        for (largest, read) in careful.largest.iter_mut().zip(past_largest) {
            *largest = (*largest).max(read);
        }
        // Through the span in each table, or at the feed's end with nothing more in it.
        if careful.left == [0, 0] || held == [0, 0] {
            state.careful = None;
            for (known, read) in state.largest.iter_mut().zip(careful.largest) {
                *known = read.or(*known);
            }
        } else {
            state.careful = Some(careful);
        }
    }

    /// Runs `read`, a page of `sizes` change sets of each table from stamp `from`, and takes it
    /// as failed
    /// ([`Self::failed`]) if it errs, or if it is dropped before it ends, as the call's
    /// deadline drops it: a page that would take as long again must not be asked for again
    /// (GitHub #527).
    pub(crate) async fn page<T, E>(
        &self,
        from: Versionstamp,
        sizes: [NonZeroU32; 2],
        read: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        struct Unfinished<'a>(Option<(&'a FeedPaging, Versionstamp, [NonZeroU32; 2])>);
        impl Drop for Unfinished<'_> {
            fn drop(&mut self) {
                if let Some((paging, from, sizes)) = self.0 {
                    paging.failed(from, sizes);
                }
            }
        }
        let mut unfinished = Unfinished(Some((self, from, sizes)));
        let result = read.await;
        if result.is_ok() {
            unfinished.0 = None;
        }
        result
    }

    /// A page of `sizes` change sets of each table from stamp `from` failed: the reader reads
    /// that many of each table's from `from` one change set a page. A page that fails while it does so
    /// leaves the span as it was: it asked for one change set, and taken as a span of its own
    /// it would end the rest, and the pages would grow into the same commits again.
    pub(crate) fn failed(&self, from: Versionstamp, sizes: [NonZeroU32; 2]) {
        let mut state = self.lock();
        if state.careful.is_some() {
            return;
        }
        state.careful = Some(Careful {
            from: from.get(),
            left: sizes.map(NonZeroU32::get),
            largest: [None; 2],
        });
        state.held = [0; 2];
    }
}

/// About how many bytes `value` takes on the wire: its strings' and bytes' lengths, its keys',
/// and a few bytes for anything else. Only for choosing a page's size.
pub(crate) fn wire_size(value: &Value) -> u64 {
    const SCALAR: u64 = 9;
    let len = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
    match value {
        Value::String(s) => len(s.len()).saturating_add(SCALAR),
        Value::Bytes(b) => len(b.len()).saturating_add(SCALAR),
        Value::Array(a) => a
            .iter()
            .fold(SCALAR, |sum, v| sum.saturating_add(wire_size(v))),
        Value::Set(s) => s
            .iter()
            .fold(SCALAR, |sum, v| sum.saturating_add(wire_size(v))),
        Value::Object(o) => o.iter().fold(SCALAR, |sum, (k, v)| {
            sum.saturating_add(len(k.len()))
                .saturating_add(wire_size(v))
        }),
        // A record id, a range, a geometry: small next to the text a change set can carry.
        _ => 4 * SCALAR,
    }
}

/// One change set as `SHOW CHANGES` returns it, for one table.
#[derive(Debug, SurrealValue)]
pub(crate) struct ChangeRow {
    pub(crate) versionstamp: u64,
    pub(crate) changes: Vec<Value>,
}

impl ChangeRow {
    /// About how many bytes the change set took on the wire ([`wire_size`]).
    pub(crate) fn size(&self) -> u64 {
        self.changes
            .iter()
            .fold(0, |sum, v| sum.saturating_add(wire_size(v)))
    }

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

/// Unconsumed rows of one table's feed from an earlier page of the same call.
///
/// Every row lies at or past the loop's current `from`, in stamp order, with no row of this
/// table missing between `from` and `rows.last()` (or the feed's end, when `eof` is true).
/// `SHOW CHANGES` scans the call's `BEGIN READ ONLY` transaction snapshot (`surrealdb-core`
/// 4.0.1, `cf/reader.rs`), so while `eof` holds or `rows.len() >= full`, the first `full` rows
/// are the exact page `SHOW CHANGES` would return for `from`, and the table needn't be queried
/// again (GitHub #720).
#[derive(Debug, Default)]
struct TableAhead {
    rows: Vec<ChangeRow>,
    eof: bool,
}

impl TableAhead {
    /// Whether this buffer already answers a page of `full` change sets without a query.
    fn has(&self, full: usize) -> bool {
        self.eof || self.rows.len() >= full
    }

    /// Stores a freshly queried page asked for with `LIMIT full`.
    fn replace(&mut self, rows: Vec<ChangeRow>, full: usize) {
        self.eof = rows.len() < full;
        self.rows = rows;
    }

    /// This iteration's page: at most `full` rows, matching `LIMIT full`.
    fn page(&self, full: usize) -> &[ChangeRow] {
        &self.rows[..self.rows.len().min(full)]
    }

    /// Removes and returns every row complete at or before `end` (or all rows when `end` is
    /// `None`), leaving every later row buffered for the next iteration.
    fn take_through(&mut self, end: Option<u64>) -> std::vec::Drain<'_, ChangeRow> {
        let cut = match end {
            Some(end) => self.rows.partition_point(|row| row.versionstamp <= end),
            None => self.rows.len(),
        };
        self.rows.drain(..cut)
    }
}

/// The first `limit` commits at or after `since` in the `task` and `event` feeds together, each
/// page of both as long as `paging` says for `budget` bytes.
///
/// A page that fails after the read has commits ends it with those commits, and
/// [`FeedPaging::cut_short`] says so: they are whole, and a reply that passed the limit, which
/// fails the page and resets the connection, must not cost the reader what it had already read
/// (GitHub #459). So does a read that has used half its time, so that its deadline, which
/// would drop them, never comes.
async fn change_sets(
    tx: &Tx,
    paging: &FeedPaging,
    budget: u64,
    deadline: CallDeadline,
    since: Versionstamp,
    limit: NonZeroU32,
) -> Result<Vec<ChangeSet>, Fail> {
    collect_change_sets(
        paging,
        budget,
        || deadline.half_gone(),
        since,
        limit,
        |table, from, size| page(tx, table, from, size),
    )
    .await
}

/// Core paging and merge loop for [`change_sets`], factored over `fetch` so unit tests drive
/// the production lookahead and span logic directly.
async fn collect_change_sets<F, Fut>(
    paging: &FeedPaging,
    budget: u64,
    mut should_stop: impl FnMut() -> bool,
    since: Versionstamp,
    limit: NonZeroU32,
    mut fetch: F,
) -> Result<Vec<ChangeSet>, Fail>
where
    F: FnMut(FeedTable, Versionstamp, NonZeroU32) -> Fut,
    Fut: Future<Output = Result<Vec<ChangeRow>, Fail>>,
{
    let limit = limit.min(MAX_CHANGE_SETS);
    let cap = limit.saturating_add(DEFINITIONS).min(MAX_CHANGE_SETS);
    let wanted = usize::try_from(limit.get()).unwrap_or(usize::MAX);
    let mut found = Vec::new();
    let mut from = since;
    let mut ahead = [TableAhead::default(), TableAhead::default()];
    paging.begin();
    loop {
        if !found.is_empty() && should_stop() {
            paging.stopped_short();
            return Ok(found);
        }
        let sizes = paging.sizes(budget, cap, from);
        let full = sizes.map(|size| usize::try_from(size.get()).unwrap_or(usize::MAX));
        let need_events = !ahead[0].has(full[0]);
        let need_tasks = !ahead[1].has(full[1]);
        let read = async {
            let events = if need_events {
                Some(fetch(FeedTable::Event, from, sizes[0]).await?)
            } else {
                None
            };
            let tasks = if need_tasks {
                Some(fetch(FeedTable::Task, from, sizes[1]).await?)
            } else {
                None
            };
            Ok::<_, Fail>((events, tasks))
        };
        let (new_events, new_tasks) = match paging.page(from, sizes, read).await {
            Ok(pages) => pages,
            Err(e) => {
                if found.is_empty() {
                    return Err(e);
                }
                tracing::warn!(
                    reader = paging.reader(),
                    from = from.get(),
                    events = sizes[0].get(),
                    tasks = sizes[1].get(),
                    kept = found.len(),
                    error = ?e,
                    "a page of the change feed failed; returning the commits read before it"
                );
                paging.stopped_short();
                return Ok(found);
            }
        };
        if let Some(rows) = new_events {
            ahead[0].replace(rows, full[0]);
        }
        if let Some(rows) = new_tasks {
            ahead[1].replace(rows, full[1]);
        }
        let events = ahead[0].page(full[0]);
        let tasks = ahead[1].page(full[1]);
        paging.read_pages(&[events, tasks]);
        // A full page says nothing past its last stamp: a commit above it may be in either
        // table's feed without being in this read. Only what is at or below the end of every
        // full page is complete.
        let complete_to = [events, tasks]
            .into_iter()
            .zip(full)
            .filter(|(rows, full)| rows.len() >= *full)
            .filter_map(|(rows, _)| rows.last().map(|row| row.versionstamp))
            .min();

        // Each commit once, by its stamp, with its events.
        let mut commits: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
        for row in ahead[1].take_through(complete_to) {
            if !row.only_defines() {
                commits.entry(row.versionstamp).or_default();
            }
        }
        for row in ahead[0].take_through(complete_to) {
            if !row.only_defines() {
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
                projects: Vec::new(),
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

/// [`crate::Store::changes_since_paged`].
pub(crate) async fn changes_since(
    store: &SurrealStore,
    since: Versionstamp,
    limit: NonZeroU32,
    paging: &FeedPaging,
) -> StoreResult<Vec<ChangeSet>> {
    let budget = store.feed_budget();
    let deadline = CallDeadline::starting_now(store.transaction_timeout());
    store
        .read(|tx| async move {
            let result = if paging.background {
                background::read(&tx, paging, budget, deadline, since, limit).await
            } else {
                change_sets(&tx, paging, budget, deadline, since, limit).await
            };
            (tx, result)
        })
        .await
}

/// [`crate::Store::purge_feed_copies`].
pub(crate) async fn purge_copies(store: &SurrealStore, before: Timestamp) -> StoreResult<u64> {
    background::purge(store, before).await
}

/// [`crate::Store::feed_start`]: the first change set of `task`'s feed, its own definition
/// included, which `change_sets` leaves out. `task` and `event` are defined together, by the
/// first migration or by the import of a restore.
pub(crate) async fn feed_start(store: &SurrealStore) -> StoreResult<Option<Versionstamp>> {
    store
        .read(|tx| async move {
            let first = page(&tx, FeedTable::Task, Versionstamp::ZERO, NonZeroU32::MIN).await;
            let result = first.map(|rows| {
                rows.first()
                    .map(|row| Versionstamp::from_raw(row.versionstamp))
            });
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

#[cfg(test)]
mod paging_tests {
    use core::num::NonZeroU32;

    use muster_core::Versionstamp;

    use surrealdb::types::Value;

    use super::{
        ChangeRow, FIRST_PAGE, FeedPaging, GROWTH, Largest, MAX_CHANGE_SETS, TABLE_ENDED, Unread,
    };

    /// Past every stamp these tests read: no commit read lies ahead of a page from it.
    const PAST: Versionstamp = Versionstamp::from_raw(u64::MAX);

    fn n(v: u32) -> NonZeroU32 {
        NonZeroU32::new(v).unwrap()
    }

    /// What a page of a feed of one table read of a failed page's span.
    fn one_table(read: u32, largest: Option<u64>) -> (Unread, Largest) {
        ([read, TABLE_ENDED], [largest, None])
    }

    /// For a feed of one table, the first: the next page's size, and a page read.
    impl FeedPaging {
        fn size(&self, budget: u64, cap: NonZeroU32, from: Versionstamp) -> NonZeroU32 {
            self.sizes(budget, cap, from)[0]
        }

        fn read_one(&self, largest: Option<u64>, held: u32, past: Option<(Unread, Largest)>) {
            self.read([largest, None], [held, 0], past);
        }
    }

    /// A change set of one change, a string of `bytes`.
    fn row(versionstamp: u64, bytes: usize) -> ChangeRow {
        ChangeRow {
            versionstamp,
            changes: vec![Value::String("m".repeat(bytes))],
        }
    }

    /// The first page asks for one change set; each next one for as many of the last page's
    /// largest as fit the budget, at most twice as many as the last page held, at least one
    /// and at most `SHOW CHANGES`' cap; a page with no commit leaves the sizes as they were.
    #[test]
    fn pages_fit_the_budget_and_grow_at_most_twofold() {
        let budget = 1000;
        let paging = FeedPaging::new();
        assert_eq!(paging.size(budget, MAX_CHANGE_SETS, PAST).get(), FIRST_PAGE);
        assert_eq!(FIRST_PAGE, 1, "an import's commit fills a page alone");
        assert_eq!(GROWTH, 2);
        paging.read_one(Some(10), 1, None);
        assert_eq!(
            paging.size(budget, MAX_CHANGE_SETS, PAST),
            n(2),
            "twice what it held"
        );
        paging.read_one(Some(10), 2, None);
        assert_eq!(paging.size(budget, MAX_CHANGE_SETS, PAST), n(4));
        paging.read_one(Some(10), 60, None);
        assert_eq!(
            paging.size(budget, MAX_CHANGE_SETS, PAST),
            n(100),
            "the budget's"
        );
        assert_eq!(
            paging.size(budget, n(2), PAST),
            n(2),
            "never past the cap asked for"
        );
        paging.read_one(None, 60, None);
        assert_eq!(paging.size(budget, MAX_CHANGE_SETS, PAST), n(100));
        paging.read_one(Some(5000), 60, None);
        assert_eq!(paging.size(budget, MAX_CHANGE_SETS, PAST), n(1));
        paging.read_one(Some(0), 1000, None);
        assert_eq!(paging.size(budget, MAX_CHANGE_SETS, PAST), MAX_CHANGE_SETS);
        paging.read_one(Some(u64::MAX), 1, None);
        assert_eq!(paging.size(budget, MAX_CHANGE_SETS, PAST), n(1));
        paging.read_one(Some(1), 0, None);
        assert_eq!(
            paging.size(budget, MAX_CHANGE_SETS, PAST),
            n(2),
            "an empty page: twice one"
        );
    }

    /// After a page of 3 change sets from stamp 100 fails, every page asks for one until 3 at
    /// or past 100 are read, wherever the pages start; the next is sized at the largest of
    /// them and grows again from one.
    #[test]
    fn after_a_failed_page_its_span_is_read_one_change_set_a_page() {
        let budget = 1000;
        let paging = FeedPaging::new();
        paging.read_one(Some(1), 500, None);
        assert_eq!(paging.size(budget, MAX_CHANGE_SETS, PAST), MAX_CHANGE_SETS);
        paging.failed(Versionstamp::from_raw(100), [n(3); 2]);
        assert_eq!(paging.size(budget, MAX_CHANGE_SETS, PAST), n(1));
        paging.read_one(Some(1), 1, Some(one_table(0, None)));
        assert_eq!(
            paging.size(budget, MAX_CHANGE_SETS, PAST),
            n(1),
            "before the span"
        );
        paging.read_one(Some(1), 1, Some(one_table(1, Some(1))));
        paging.read_one(Some(400), 1, Some(one_table(1, Some(400))));
        assert_eq!(
            paging.size(budget, MAX_CHANGE_SETS, PAST),
            n(1),
            "one still to read"
        );
        paging.read_one(Some(1), 1, Some(one_table(1, Some(1))));
        assert_eq!(
            paging.size(budget, MAX_CHANGE_SETS, PAST),
            n(2),
            "the span's largest, 400, fits two; and twice one"
        );

        paging.failed(Versionstamp::from_raw(200), [n(50); 2]);
        paging.read_one(None, 0, Some(one_table(0, None)));
        assert_eq!(
            paging.size(budget, MAX_CHANGE_SETS, PAST),
            n(2),
            "the feed ended: nothing left of the span"
        );
    }

    /// A page the call's deadline drops fails as one that errs does, so the next read asks
    /// for one change set; a page that ends leaves the size alone (GitHub #527).
    #[tokio::test(start_paused = true)]
    async fn a_page_its_deadline_drops_fails_as_one_that_errs() {
        let paging = FeedPaging::new();
        paging.read_one(Some(10), 4, None);
        let size = || paging.size(1000, MAX_CHANGE_SETS, PAST);
        let asked = size();
        assert_eq!(asked.get(), 4 * GROWTH);
        let from = Versionstamp::from_raw(7);
        let ended = paging
            .page(from, [asked; 2], async { Ok::<_, ()>(()) })
            .await;
        assert_eq!((ended, size()), (Ok(()), asked));
        let slow = paging.page(from, [asked; 2], core::future::pending::<Result<(), ()>>());
        assert!(
            tokio::time::timeout(core::time::Duration::from_secs(1), slow)
                .await
                .is_err()
        );
        assert_eq!(size(), NonZeroU32::MIN);
    }

    /// A page that fails while a failed page's span is read one change set a page, as one the
    /// deadline drops or another reader's reset takes with it, leaves the rest of the span to
    /// read: a span cut to that page's one would let the next pages grow into the burst again.
    #[test]
    fn a_page_that_fails_inside_a_failed_span_keeps_the_rest_of_it() {
        let paging = FeedPaging::new();
        let size = || paging.size(1000, MAX_CHANGE_SETS, PAST);
        let one = |paging: &FeedPaging| paging.read_one(Some(1), 1, Some(one_table(1, Some(1))));
        paging.failed(Versionstamp::from_raw(100), [n(3); 2]);
        one(&paging);
        paging.failed(Versionstamp::from_raw(101), [n(1); 2]);
        one(&paging);
        assert_eq!(size(), n(1), "one of the span's three still to read");
        one(&paging);
        assert_eq!(size(), n(2), "the span is read");
    }

    /// A call the deadline drops part way through a failed span is read again from its start:
    /// the change sets it had read count once, so the span isn't taken as read too early.
    #[test]
    fn a_change_set_of_a_failed_span_read_twice_counts_once() {
        let paging = FeedPaging::new();
        let size = || paging.size(1000, MAX_CHANGE_SETS, PAST);
        let one = |stamp: u64| {
            let row = ChangeRow {
                versionstamp: stamp,
                changes: vec![Value::None],
            };
            paging.read_pages(&[&[row], &[]]);
        };
        paging.failed(Versionstamp::from_raw(100), [n(4); 2]);
        one(100);
        one(101);
        // The page from 102 is dropped with its call, and the reader starts again.
        paging.failed(Versionstamp::from_raw(102), [n(1); 2]);
        one(100);
        one(101);
        assert_eq!(size(), n(1), "102 and 103 are still to read");
        one(102);
        assert_eq!(size(), n(1), "103 is still to read");
        one(103);
        assert_eq!(size(), n(2), "the span is read");
    }

    /// The two tables' pages can end far apart. What one holds past the other's end isn't
    /// read yet, so it doesn't count, neither on the first pass nor when a reader rereads
    /// from before it.
    #[test]
    fn a_change_set_past_the_shorter_page_is_not_yet_read() {
        let paging = FeedPaging::new();
        let size = || paging.size(1000, MAX_CHANGE_SETS, PAST);
        let row = |stamp: u64| ChangeRow {
            versionstamp: stamp,
            changes: vec![Value::None],
        };
        // A commit of the task table alone, far past the events.
        let one = |event: u64| paging.read_pages(&[&[row(event)], &[row(200)]]);
        paging.failed(Versionstamp::from_raw(100), [n(4); 2]);
        one(100);
        one(101);
        // The call is dropped, and the reader starts again from 100.
        one(100);
        one(101);
        assert_eq!(size(), n(1), "102 and 103 are still to read");
        one(102);
        assert_eq!(size(), n(1), "103 is still to read");
        one(103);
        assert_eq!(size(), n(1), "none of the task table's is read yet");
        paging.read_pages(&[&[], &[row(200)]]);
        paging.read_pages(&[&[], &[]]);
        assert_eq!(size(), n(2), "the span is read");
    }

    /// A read that stops short says so until the next read begins.
    #[test]
    fn a_read_cut_short_says_so_until_the_next() {
        let paging = FeedPaging::new();
        assert!(!paging.cut_short());
        paging.begin();
        paging.stopped_short();
        assert!(paging.cut_short());
        paging.begin();
        assert!(!paging.cut_short());
    }

    /// Two readers' pages are sized apart: one that read small change sets doesn't make the
    /// other, which has read only large ones, ask for more of them.
    #[test]
    fn each_reader_sizes_its_own_pages() {
        let budget = 1000;
        let small = FeedPaging::new();
        let large = FeedPaging::new();
        large.read_one(Some(500), 1000, None);
        small.read_one(Some(10), 1000, None);
        assert_eq!(small.size(budget, MAX_CHANGE_SETS, PAST), n(100));
        assert_eq!(large.size(budget, MAX_CHANGE_SETS, PAST), n(2));
        assert_eq!(
            FeedPaging::new().size(budget, MAX_CHANGE_SETS, PAST),
            n(FIRST_PAGE)
        );
        assert_ne!(small.reader(), large.reader());
    }

    /// One table's commits don't spend the other's part of a failed span: with ten commits of
    /// one table alone, such as lease renewals, before three of the other, the reader is still
    /// at one change set a page when it meets the three, whichever table they are of (GitHub
    /// #693).
    #[test]
    fn one_tables_commits_dont_spend_the_others_part_of_a_failed_span() {
        for burst_of_events in [true, false] {
            let paging = FeedPaging::new();
            let size = || paging.sizes(1000, MAX_CHANGE_SETS, PAST)[usize::from(!burst_of_events)];
            let read = |burst: &[ChangeRow], alone: &[ChangeRow]| {
                if burst_of_events {
                    paging.read_pages(&[burst, alone]);
                } else {
                    paging.read_pages(&[alone, burst]);
                }
            };
            paging.failed(Versionstamp::from_raw(100), [n(3); 2]);
            for stamp in 100..110 {
                read(&[row(500, 1)], &[row(stamp, 1)]);
                assert_eq!(size(), n(1), "{stamp} is the other table's");
            }
            read(&[row(500, 1)], &[]);
            read(&[row(501, 400)], &[]);
            assert_eq!(size(), n(1), "one still to read");
            read(&[row(502, 1)], &[]);
            assert_eq!(size(), n(2), "read, and two of 400 bytes fit");
        }
    }

    /// A failed span lasts until both tables' parts are read, even when one table's feed has
    /// ended: the failed page may have been the other's, or its call may have read the ended
    /// one's and lost it. When both have ended there is nothing left of it.
    #[test]
    fn a_failed_span_ends_when_each_table_is_read_or_ended() {
        for events_end in [true, false] {
            let paging = FeedPaging::new();
            let size = || paging.sizes(1000, MAX_CHANGE_SETS, PAST)[usize::from(events_end)];
            let read = |stamp: u64| {
                let page = [row(stamp, 1)];
                if events_end {
                    paging.read_pages(&[&[], &page]);
                } else {
                    paging.read_pages(&[&page, &[]]);
                }
            };
            paging.failed(Versionstamp::from_raw(100), [n(3); 2]);
            read(100);
            read(101);
            assert_eq!(size(), n(1), "one still to read");
            read(102);
            assert_eq!(size(), n(2), "one ended, the other's three read");

            paging.failed(Versionstamp::from_raw(200), [n(50); 2]);
            read(200);
            assert_eq!(size(), n(1));
            paging.read_pages(&[&[], &[]]);
            assert_eq!(size(), n(2), "both ended");
        }
    }

    /// A commit of the model: its stamp, and the bytes it wrote to `event`'s feed and `task`'s.
    #[derive(Debug, Clone, Copy)]
    struct Commit {
        stamp: u64,
        wrote: [Option<usize>; 2],
    }

    /// Numbers that look random and are the same in every run (xorshift).
    struct Rolls(u64);

    impl Rolls {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        /// Which tables a commit writes: `event`'s, `task`'s or both.
        fn tables(&mut self, only: [u64; 2], bytes: usize) -> [Option<usize>; 2] {
            let roll = self.below(100);
            if roll < only[0] {
                [Some(bytes), None]
            } else if roll < only[0] + only[1] {
                [None, Some(bytes)]
            } else {
                [Some(bytes); 2]
            }
        }
    }

    /// The model's limit on a reply, and the size of a small commit and of a burst's: a page
    /// can hold 15 or 39 of the burst's and pass.
    const REPLY: u64 = 16_000;
    const SMALL: usize = 1;
    const LARGE: [usize; 2] = [1000, 400];

    /// Small commits, one run of large ones, and small commits again.
    fn feed_with_a_burst(rolls: &mut Rolls) -> Vec<Commit> {
        // Mostly of one table: a commit of the other's ahead is on every page, and sizes them.
        let mixes = [
            [0, 100],
            [100, 0],
            [0, 100],
            [100, 0],
            [0, 98],
            [98, 0],
            [30, 30],
        ];
        let mix = |rolls: &mut Rolls| mixes[usize::try_from(rolls.below(7)).unwrap()];
        let (small, large) = (mix(rolls), mix(rolls));
        let bytes = LARGE[usize::try_from(rolls.below(2)).unwrap()];
        let before = rolls.below(400);
        let burst = before..before + 20 + rolls.below(80);
        (0..burst.end + rolls.below(200))
            .map(|k| Commit {
                stamp: k + 1,
                wrote: if burst.contains(&k) {
                    rolls.tables(large, bytes)
                } else {
                    rolls.tables(small, SMALL)
                },
            })
            .collect()
    }

    /// Reads `feed` to its end as `change_sets` and a reader going on from it do, then
    /// `rereads` times again from a stamp picked at random, as `musterd`'s readers go back to
    /// the overlap at each poll. Another reader's reset takes the first page if `first`, and any
    /// other with a chance of `lost` in 100; a call also stops short, as at half its deadline,
    /// before any page but its first with a chance of `stops` in 100. Returns each pass, where
    /// it started and the stamps it read, and how many replies passed the limit after a page had
    /// failed that reached into the burst.
    fn read_through(
        feed: &[Commit],
        rolls: &mut Rolls,
        first: bool,
        [lost, stops]: [u64; 2],
        rereads: usize,
    ) -> (Vec<(u64, Vec<u64>)>, u32) {
        let paging = FeedPaging::new();
        paging.read([Some(10); 2], [1000; 2], None);
        let mut passes: Vec<(u64, Vec<u64>)> = vec![(1, Vec::new())];
        let (mut first, mut met, mut again) = (first, false, 0);
        'calls: loop {
            let Some((start, read)) = passes.last_mut() else {
                unreachable!("a pass is under way");
            };
            let mut from = read.last().map_or(*start, |last| last + 1);
            let started = from;
            loop {
                if from > started && rolls.below(100) < stops {
                    continue 'calls;
                }
                let stamp = Versionstamp::from_raw(from);
                let sizes = paging.sizes(REPLY / 8, MAX_CHANGE_SETS, stamp);
                let full = sizes.map(|size| usize::try_from(size.get()).unwrap());
                // Stamps count from 1.
                let ahead = &feed[usize::try_from(from - 1).unwrap()..];
                let pages = [0, 1].map(|table| {
                    ahead
                        .iter()
                        .filter_map(|commit| Some(row(commit.stamp, commit.wrote[table]?)))
                        .take(full[table])
                        .collect::<Vec<_>>()
                });
                let bytes = |page: &Vec<ChangeRow>| page.iter().map(ChangeRow::size).sum::<u64>();
                // A reset takes the page whatever it would have held: it isn't this reader's.
                let taken = core::mem::take(&mut first) || rolls.below(100) < lost;
                if taken || pages.iter().any(|page| bytes(page) > REPLY) {
                    // A pass after the first reads again what the first read.
                    again += u32::from(!taken && (met || passes.len() > 1));
                    met |= pages.iter().flatten().any(|row| row.size() > 100);
                    paging.failed(stamp, sizes);
                    // Retrying the same oversized page would loop forever.
                    assert_eq!(
                        paging.sizes(REPLY / 8, MAX_CHANGE_SETS, stamp),
                        [n(1); 2],
                        "a failed read from {from} must retry one change set per table"
                    );
                    continue 'calls;
                }
                paging.read_pages(&[&pages[0], &pages[1]]);
                let end = pages
                    .iter()
                    .zip(full)
                    .filter(|(page, full)| page.len() >= *full)
                    .filter_map(|(page, _)| page.last().map(|row| row.versionstamp))
                    .min();
                read.extend(
                    ahead
                        .iter()
                        .map(|commit| commit.stamp)
                        .take_while(|stamp| end.is_none_or(|end| *stamp <= end)),
                );
                let Some(end) = end else {
                    if passes.len() > rereads {
                        return (passes, again);
                    }
                    let start = 1 + rolls.below(u64::try_from(feed.len()).unwrap());
                    passes.push((start, Vec::new()));
                    continue 'calls;
                };
                from = end + 1;
            }
        }
    }

    /// Every pass of [`read_through`] read each commit from where it started once, in order.
    fn each_pass_read_all(feed: &[Commit], passes: &[(u64, Vec<u64>)], run: usize) {
        for (start, read) in passes {
            let all: Vec<u64> = feed
                .iter()
                .map(|commit| commit.stamp)
                .filter(|stamp| stamp >= start)
                .collect();
            assert_eq!(
                read, &all,
                "run {run}, from {start}: every commit once, in order"
            );
        }
    }

    /// However the two tables' commits interleave, once a page has failed whose reach in either
    /// table held some of a burst, because its reply passed the limit or because another
    /// reader's reset took it, no later reply passes the limit for that burst; and every commit
    /// is read once, in order.
    #[test]
    fn a_failed_page_that_reached_a_burst_is_the_last_it_fails() {
        let mut rolls = Rolls(0x0693_0405_0705_0665);
        let mut wrong = Vec::new();
        for run in 0..2000 {
            let feed = feed_with_a_burst(&mut rolls);
            let chances = [[0, 0], [3, 0], [20, 0], [3, 5]][run / 2 % 4];
            let (passes, again) = read_through(&feed, &mut rolls, run % 2 == 0, chances, 0);
            each_pass_read_all(&feed, &passes, run);
            if again > 0 {
                wrong.push((run, again));
            }
        }
        assert!(wrong.is_empty(), "{} runs: {wrong:?}", wrong.len());
    }

    /// A reader that has read a burst and goes back over the feed, from before the burst, in it
    /// or past it, as `musterd`'s readers go back to the overlap at each poll, sends no reply
    /// past the limit again, whatever the pages it read since were sized for (GitHub #721); and
    /// each pass reads every commit from where it started once, in order. Before, a page from
    /// before the burst was sized for the small commits read last and met the burst again.
    #[test]
    fn going_back_over_a_burst_passes_the_limit_no_more() {
        let mut rolls = Rolls(0x0721_0705_0771_0424);
        let mut wrong = Vec::new();
        for run in 0..2000 {
            let feed = feed_with_a_burst(&mut rolls);
            let chances = [[0, 0], [3, 0], [20, 0], [3, 5]][run / 2 % 4];
            let (passes, again) = read_through(&feed, &mut rolls, run % 2 == 0, chances, 4);
            each_pass_read_all(&feed, &passes, run);
            if again > 0 {
                wrong.push((run, again));
            }
        }
        assert!(wrong.is_empty(), "{} runs: {wrong:?}", wrong.len());
    }

    /// A `ChangeRow` whose change decodes cleanly as one `event` update (`id = "e<stamp>"`) of
    /// at least `bytes` wire size, for driving [`super::collect_change_sets`] directly.
    fn event_row(versionstamp: u64, bytes: usize) -> ChangeRow {
        use surrealdb::types::{Datetime, Object, RecordId};

        let mut record = Object::default();
        record.insert(
            "id".to_owned(),
            Value::RecordId(RecordId::new("event", format!("e{versionstamp}"))),
        );
        record.insert("actor".to_owned(), Value::String("admin".to_owned()));
        record.insert("verb".to_owned(), Value::String("expired".to_owned()));
        if bytes > 0 {
            let mut after = Object::default();
            after.insert("pad".to_owned(), Value::String("m".repeat(bytes)));
            record.insert("after".to_owned(), Value::Object(after));
        }
        record.insert("at".to_owned(), Value::Datetime(Datetime::default()));
        let mut change = Object::default();
        change.insert("update".to_owned(), Value::Object(record));
        ChangeRow {
            versionstamp,
            changes: vec![Value::Object(change)],
        }
    }

    /// A `ChangeRow` for `task`'s feed of at least `bytes` wire size (never a `define_table`).
    fn task_row(versionstamp: u64, bytes: usize) -> ChangeRow {
        use surrealdb::types::Object;

        let mut change = Object::default();
        change.insert("delete".to_owned(), Value::String("m".repeat(bytes)));
        ChangeRow {
            versionstamp,
            changes: vec![Value::Object(change)],
        }
    }

    /// A fake table feed slice (`from..`, at most `size` rows) that records query and row counts.
    fn slice_feed(
        feed: &[Commit],
        table: super::FeedTable,
        from: Versionstamp,
        size: NonZeroU32,
        queries: &mut [usize; 2],
        rows_read: &mut [usize; 2],
    ) -> Vec<ChangeRow> {
        let idx = usize::from(matches!(table, super::FeedTable::Task));
        queries[idx] += 1;
        let at = feed.partition_point(|c| c.stamp < from.get());
        let rows: Vec<ChangeRow> = feed[at..]
            .iter()
            .filter_map(|c| {
                let bytes = c.wrote[idx]?;
                Some(if idx == 0 {
                    event_row(c.stamp, bytes)
                } else {
                    task_row(c.stamp, bytes)
                })
            })
            .take(usize::try_from(size.get()).unwrap())
            .collect();
        rows_read[idx] += rows.len();
        rows
    }

    /// `Known::fit` is the most change sets, at most the size asked, whose first known
    /// commits of the table at or past the page's start come to the budget, and at least one:
    /// against brute force over small random sets of commits, read in any order, some twice.
    #[test]
    fn known_fit_is_the_most_that_fit_in_each_table() {
        let mut rolls = Rolls(0x0814_0721_0001);
        let budget = 1000;
        for _ in 0..50_000 {
            let mut known = super::Known::default();
            let mut all: [std::collections::BTreeMap<u64, u64>; 2] = Default::default();
            for _ in 0..rolls.below(14) {
                let table = usize::try_from(rolls.below(2)).unwrap();
                let (stamp, size) = (rolls.below(20), rolls.below(1500));
                known.read(table, stamp, size);
                let kept = all[table].entry(stamp).or_default();
                *kept = (*kept).max(size);
            }
            let from = rolls.below(22);
            let size = 1 + u32::try_from(rolls.below(8)).unwrap();
            for (table, commits) in all.iter().enumerate() {
                let fits = |n: u32| {
                    commits
                        .range(from..)
                        .take(usize::try_from(n).unwrap())
                        .map(|(_, bytes)| bytes)
                        .sum::<u64>()
                        <= budget
                };
                let want = (1..=size).rev().find(|n| fits(*n)).unwrap_or(1);
                assert_eq!(
                    known.fit(table, from, budget, size),
                    want,
                    "table {table}, from {from}, size {size}: {all:?}"
                );
            }
        }
    }

    /// A reader keeps the newest [`super::REMEMBERED`] commits of each table, sorted, one entry
    /// a stamp, however they are read: in order, backwards, or again; and its queue never
    /// grows past them.
    #[test]
    fn a_reader_keeps_its_newest_commits_of_each_table_and_no_more() {
        let mut known = super::Known::default();
        let kept = u64::try_from(super::REMEMBERED).unwrap();
        for stamp in (0..10_000).rev().chain(5_000..20_000).chain(19_000..19_500) {
            known.read(0, stamp, 50);
        }
        known.read(1, 7, 50);
        let stamps: Vec<u64> = known.tables[0].iter().map(|&(at, _)| at).collect();
        assert_eq!(stamps, (20_000 - kept..20_000).collect::<Vec<_>>());
        assert!(
            known.tables[0].capacity() <= super::REMEMBERED,
            "a queue of {} entries",
            known.tables[0].capacity()
        );
        assert_eq!(known.tables[1], [(7, 50)], "each table's apart");
        // Older than every commit kept: not kept, and nothing let go for it.
        known.read(0, 3, 50);
        assert_eq!(known.tables[0].front(), Some(&(20_000 - kept, 50)));
        assert_eq!(known.tables[0].len(), super::REMEMBERED);
    }

    /// A reader that has read the feed and reads it again from its start, as a poll goes back
    /// over the overlap, with the production loop: every page it asks for of more than one
    /// change set comes to the budget, however large a commit it holds (here twice the budget,
    /// a quarter of the limit, so no page fails), and the small commits before and after it are
    /// read many to a page, not one at a time; and it reads every commit once, in order. The
    /// budget is production's, 8 MiB, so the small commits are far under a thousandth of it.
    /// Remembering only commits over a thousandth of the budget took one query a small commit
    /// (GitHub #721's audit); remembering none asked for pages holding the large commit and
    /// the small ones after it.
    #[tokio::test]
    async fn rereading_a_known_feed_fits_every_page_and_reads_small_commits_many_to_a_page() {
        const BUDGET: u64 = 8 << 20;
        for (large, small) in [(0, 10), (1, 10), (0, 1), (1, 1)] {
            let mut feed: Vec<Commit> = (1..=651)
                .map(|stamp| Commit {
                    stamp,
                    wrote: [Some(small), Some(small)],
                })
                .collect();
            feed[500].wrote[large] = Some(2 * usize::try_from(BUDGET).unwrap());
            let paging = FeedPaging::new();
            let mut passes = Vec::new();
            for _ in 0..3 {
                let mut read = Vec::new();
                let mut pages: Vec<(usize, u64)> = Vec::new();
                let (mut queries, mut rows_read) = ([0; 2], [0; 2]);
                loop {
                    let from = read.last().map_or(1, |last: &u64| last + 1);
                    let sets = super::collect_change_sets(
                        &paging,
                        BUDGET,
                        || false,
                        Versionstamp::from_raw(from),
                        n(100),
                        |table, since, size| {
                            let rows =
                                slice_feed(&feed, table, since, size, &mut queries, &mut rows_read);
                            pages.push((rows.len(), rows.iter().map(ChangeRow::size).sum()));
                            async move { Ok(rows) }
                        },
                    )
                    .await
                    .unwrap();
                    let done = sets.len() < 100;
                    read.extend(sets.iter().map(|set| set.versionstamp.get()));
                    if done {
                        break;
                    }
                }
                assert_eq!(
                    read,
                    (1..=651).collect::<Vec<_>>(),
                    "every commit once, in order"
                );
                passes.push((queries[0] + queries[1], pages));
            }
            for (pass, (queries, pages)) in passes.iter().enumerate().skip(1) {
                let over: Vec<_> = pages
                    .iter()
                    .filter(|(rows, bytes)| *rows > 1 && *bytes > BUDGET)
                    .collect();
                assert!(
                    over.is_empty(),
                    "large in table {large}, pass {pass}: pages past the budget {over:?}"
                );
                assert!(
                    *queries <= 60,
                    "large in table {large}, pass {pass}: {queries} queries for 651 commits"
                );
            }
        }
    }

    /// During a careful walk (and when a table has ended), `collect_change_sets` skips
    /// re-reading rows already known to lie ahead, in both table directions. Fails on the old
    /// walk, which re-read the sparse table on every commit (500+ times instead of 1-3).
    #[tokio::test]
    async fn walk_skips_re_reading_rows_known_to_lie_ahead() {
        for sparse_idx in [0_usize, 1] {
            // 500 commits of the dense table, 1 of the sparse table, 50 dense, 1 sparse,
            // then 200 trailing dense commits after the sparse table has reached EOF.
            let mut feed = Vec::new();
            let mut stamp = 1_u64;
            for _ in 0..500 {
                let mut wrote = [None, None];
                wrote[1 - sparse_idx] = Some(1);
                feed.push(Commit { stamp, wrote });
                stamp += 1;
            }
            let mut wrote = [None, None];
            wrote[sparse_idx] = Some(1);
            feed.push(Commit { stamp, wrote });
            stamp += 1;
            for _ in 0..50 {
                let mut wrote = [None, None];
                wrote[1 - sparse_idx] = Some(1);
                feed.push(Commit { stamp, wrote });
                stamp += 1;
            }
            let mut wrote = [None, None];
            wrote[sparse_idx] = Some(1);
            feed.push(Commit { stamp, wrote });
            stamp += 1;
            for _ in 0..200 {
                let mut wrote = [None, None];
                wrote[1 - sparse_idx] = Some(1);
                feed.push(Commit { stamp, wrote });
                stamp += 1;
            }

            let paging = FeedPaging::new();
            paging.failed(Versionstamp::from_raw(1), [n(102); 2]);
            let mut queries = [0_usize; 2];
            let mut rows_read = [0_usize; 2];
            let got = super::collect_change_sets(
                &paging,
                100_000,
                || false,
                Versionstamp::from_raw(1),
                n(1000),
                |table, from, size| {
                    let rows = slice_feed(&feed, table, from, size, &mut queries, &mut rows_read);
                    async move { Ok(rows) }
                },
            )
            .await
            .unwrap();

            let got_stamps: Vec<u64> = got.iter().map(|s| s.versionstamp.get()).collect();
            let want_stamps: Vec<u64> = feed.iter().map(|c| c.stamp).collect();
            assert_eq!(got_stamps, want_stamps, "sparse={sparse_idx}");
            // Every event commit carried its decoded event entry; task-only commits carried none.
            for (set, commit) in got.iter().zip(&feed) {
                let want_events = usize::from(commit.wrote[0].is_some());
                assert_eq!(set.entries.len(), want_events, "stamp {}", commit.stamp);
                if want_events == 1 {
                    assert_eq!(set.entries[0].id.as_str(), format!("e{}", commit.stamp));
                }
            }
            // Only 3 queries of the sparse table across all 752 commits: one for stamp 501,
            // one for stamp 552, and one at 553 to discover EOF (never re-queried across the
            // 200 trailing dense commits). The old walk issued 560 queries and read 552 rows.
            assert_eq!(
                queries[sparse_idx], 3,
                "sparse={sparse_idx}: queries={queries:?}, rows_read={rows_read:?}"
            );
            assert_eq!(
                rows_read[sparse_idx], 2,
                "sparse={sparse_idx}: queries={queries:?}, rows_read={rows_read:?}"
            );
        }
    }

    /// When the page size grows (`1 -> 2`) while a non-EOF row is buffered, `TableAhead` must
    /// re-query so rows after the buffered one are not dropped as EOF.
    #[tokio::test]
    async fn lookahead_re_queries_when_page_size_grows() {
        let feed = vec![
            Commit {
                stamp: 1,
                wrote: [None, Some(1)],
            },
            Commit {
                stamp: 5,
                wrote: [Some(1), Some(1)],
            },
            Commit {
                stamp: 6,
                wrote: [Some(1), Some(1)],
            },
            Commit {
                stamp: 7,
                wrote: [Some(1), Some(1)],
            },
        ];
        let paging = FeedPaging::new(); // FIRST_PAGE = 1 -> grows to 2 on iteration 2.
        let mut queries = [0_usize; 2];
        let mut rows_read = [0_usize; 2];
        let got = super::collect_change_sets(
            &paging,
            100_000,
            || false,
            Versionstamp::from_raw(1),
            n(10),
            |table, from, size| {
                let rows = slice_feed(&feed, table, from, size, &mut queries, &mut rows_read);
                async move { Ok(rows) }
            },
        )
        .await
        .unwrap();
        let got_events: Vec<(u64, usize)> = got
            .iter()
            .map(|s| (s.versionstamp.get(), s.entries.len()))
            .collect();
        assert_eq!(got_events, [(1, 0), (5, 1), (6, 1), (7, 1)]);
    }

    /// When a table's page size shrinks (`8 -> 1`) while more rows than that are buffered
    /// ahead, `TableAhead::page` must cap its slice to `full`, so that `FeedPaging::read_pages`
    /// takes neither the rows past it as held nor their sizes as the page's, while still
    /// serving every buffered row without re-querying.
    #[tokio::test]
    async fn lookahead_caps_buffered_slice_when_page_size_shrinks() {
        // Tasks 1 to 11, then events 500 to 511, of which 507 is huge: after iteration 1 (8 of
        // each, complete to task 8) the events' next page shrinks to 1, with 8 buffered.
        let mut feed: Vec<Commit> = (1..=11)
            .map(|stamp| Commit {
                stamp,
                wrote: [None, Some(1)],
            })
            .collect();
        feed.extend((500..512).map(|stamp| Commit {
            stamp,
            wrote: [Some(if stamp == 507 { 4_000 } else { 1 }), None],
        }));
        let paging = FeedPaging::new();
        paging.read([Some(1); 2], [4; 2], None);
        assert_eq!(paging.sizes(1000, MAX_CHANGE_SETS, PAST), [n(8); 2]);
        let mut queries = [0_usize; 2];
        let mut rows_read = [0_usize; 2];
        let mut event_pages = Vec::new();
        let mut later_pages = 0;
        let got = super::collect_change_sets(
            &paging,
            1000,
            || {
                later_pages += 1;
                false
            },
            Versionstamp::from_raw(1),
            n(100),
            |table, from, size| {
                if matches!(table, super::FeedTable::Event) {
                    event_pages.push((from.get(), size.get()));
                }
                let rows = slice_feed(&feed, table, from, size, &mut queries, &mut rows_read);
                async move { Ok(rows) }
            },
        )
        .await
        .unwrap();
        let got_stamps: Vec<u64> = got.iter().map(|s| s.versionstamp.get()).collect();
        let want_stamps: Vec<u64> = feed.iter().map(|c| c.stamp).collect();
        assert_eq!(got_stamps, want_stamps);
        // The 8 buffered events serve pages of 1 (500), 2, 4 and 1 (507, alone over the
        // budget), and the feed is asked again only past them, for 1, 2, then 4.
        assert_eq!(event_pages, [(1, 8), (508, 1), (509, 2), (511, 4)]);
        assert_eq!(
            later_pages, 7,
            "the pages grew by the rows they were cut to"
        );
    }

    /// Each table's pages are sized by its own commits (GitHub #835): 500 renewals of `task`
    /// alone, one event over the budget, then 150 renewals. The first pass and the reread read
    /// the renewals many to a page; with one size for both tables, the event ahead held every
    /// page to one change set, and a reread took over 500 queries. The other way round, one
    /// large task after 500 events, too.
    #[tokio::test]
    async fn a_large_commit_ahead_in_one_table_leaves_the_others_pages_long() {
        const BUDGET: u64 = 1 << 20;
        for large in [0_usize, 1] {
            let feed: Vec<Commit> = (1..=651)
                .map(|stamp| {
                    let mut wrote = [None, None];
                    if stamp == 501 {
                        wrote[large] = Some(1536 << 10);
                    } else {
                        wrote[1 - large] = Some(1000);
                    }
                    Commit { stamp, wrote }
                })
                .collect();
            let paging = FeedPaging::new();
            for pass in 0..3 {
                let (mut queries, mut rows_read) = ([0; 2], [0; 2]);
                let mut read: Vec<u64> = Vec::new();
                loop {
                    let from = read.last().map_or(1, |last| last + 1);
                    let sets = super::collect_change_sets(
                        &paging,
                        BUDGET,
                        || false,
                        Versionstamp::from_raw(from),
                        n(100),
                        |table, since, size| {
                            let rows =
                                slice_feed(&feed, table, since, size, &mut queries, &mut rows_read);
                            async move { Ok(rows) }
                        },
                    )
                    .await
                    .unwrap();
                    read.extend(sets.iter().map(|set| set.versionstamp.get()));
                    if sets.len() < 100 {
                        break;
                    }
                }
                assert_eq!(read, (1..=651).collect::<Vec<_>>());
                assert!(
                    queries.iter().sum::<usize>() <= 40,
                    "large in table {large}, pass {pass}: {queries:?} queries for 651 commits"
                );
            }
        }
    }

    /// Partial consumption of a multi-row page (`complete_to` inside the buffered slice) must
    /// emit the row at `complete_to`, retain the rows strictly past it, and never treat a full
    /// page as EOF.
    #[tokio::test]
    async fn lookahead_preserves_unconsumed_tail_on_partial_page() {
        let feed = vec![
            Commit {
                stamp: 10,
                wrote: [Some(1), Some(1)],
            },
            Commit {
                stamp: 11,
                wrote: [None, Some(1)],
            },
            Commit {
                stamp: 12,
                wrote: [Some(1), Some(1)],
            },
            Commit {
                stamp: 13,
                wrote: [None, Some(1)],
            },
            Commit {
                stamp: 15,
                wrote: [Some(1), None],
            },
            Commit {
                stamp: 20,
                wrote: [Some(1), None],
            },
            Commit {
                stamp: 25,
                wrote: [Some(1), None],
            },
        ];
        let paging = FeedPaging::new();
        paging.read([Some(1); 2], [2; 2], None); // starts at size = 4
        let mut queries = [0_usize; 2];
        let mut rows_read = [0_usize; 2];
        let got = super::collect_change_sets(
            &paging,
            100_000,
            || false,
            Versionstamp::from_raw(10),
            n(20),
            |table, from, size| {
                let rows = slice_feed(&feed, table, from, size, &mut queries, &mut rows_read);
                async move { Ok(rows) }
            },
        )
        .await
        .unwrap();
        let got_events: Vec<(u64, usize)> = got
            .iter()
            .map(|s| (s.versionstamp.get(), s.entries.len()))
            .collect();
        assert_eq!(
            got_events,
            [
                (10, 1),
                (11, 0),
                (12, 1),
                (13, 0),
                (15, 1),
                (20, 1),
                (25, 1)
            ]
        );
    }

    /// Drives the production [`super::collect_change_sets`] loop over 1,000 adversarial feeds
    /// (sparse tables, silent tables, bursts in either or both tables, lost pages and mid-call
    /// stops) to verify that lookahead skipping keeps every commit once in order, at most one
    /// reply past the limit per burst in one pass, and that no call asks a table for a page it
    /// already holds: one its last page of that table ends the feed for, or has the rows of.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one model: its feeds, its reader, its checks"
    )]
    async fn collect_change_sets_model_keeps_one_reset_and_skips_sparse_rereads() {
        // `event_row` carries ~165 bytes of decoded event fields; scale the reply cap and
        // burst sizes 10x over `REPLY` so 102 small events stay well under the cap while 16-40
        // burst commits pass it.
        const SCALE: usize = 10;
        const MODEL_REPLY: u64 = REPLY * (SCALE as u64);

        let mut rolls = Rolls(0x0720_0705_0693_1234);
        let mut wrong = Vec::new();
        for run in 0..1000_usize {
            let mut feed = feed_with_a_burst(&mut rolls);
            for c in &mut feed {
                for b in &mut c.wrote {
                    if let Some(bytes) = b.as_mut()
                        && *bytes > SMALL
                    {
                        *bytes *= SCALE;
                    }
                }
            }
            // Adversarial shapes: silent after a point, 1-in-97 sparse, or wholly one-table.
            let shape = rolls.below(5);
            let sparse_table = usize::try_from(rolls.below(2)).unwrap();
            let after = rolls.below(u64::try_from(feed.len()).unwrap());
            for c in &mut feed {
                let drop_table = match shape {
                    0 => c.stamp > after,
                    1 => c.stamp % 97 != 0,
                    2 => true,
                    _ => false,
                };
                if drop_table && let Some(b) = c.wrote[sparse_table].take() {
                    c.wrote[1 - sparse_table] = Some(b.max(c.wrote[1 - sparse_table].unwrap_or(0)));
                }
            }

            let paging = FeedPaging::new();
            paging.read([Some(170); 2], [1000; 2], None);
            let mut read = Vec::new();
            let mut first = run.is_multiple_of(2);
            let [lost, stops] = [[0, 0], [3, 0], [15, 0], [3, 5]][run / 2 % 4];
            let (mut met, mut again) = (false, 0_u32);
            let mut queries = [0_usize; 2];
            let mut rows_read = [0_usize; 2];
            let mut stop_rolls = Rolls(rolls.0 ^ 0x55aa_55aa_55aa_55aa);

            loop {
                // Each table's last page of this call: its stamps, and whether it was full.
                let mut held: [Option<(Vec<u64>, bool)>; 2] = [None, None];
                let from = read.last().map_or(1, |last: &u64| last + 1);
                let result = super::collect_change_sets(
                    &paging,
                    MODEL_REPLY / 8,
                    || stop_rolls.below(100) < stops,
                    Versionstamp::from_raw(from),
                    n(100),
                    |table, since, size| {
                        let rows =
                            slice_feed(&feed, table, since, size, &mut queries, &mut rows_read);
                        let full = usize::try_from(size.get()).unwrap();
                        let of = usize::from(matches!(table, super::FeedTable::Task));
                        if let Some((stamps, more)) = &held[of] {
                            let ahead = stamps.iter().filter(|at| **at >= since.get()).count();
                            assert!(
                                *more && ahead < full,
                                "run {run}: table {of} read again from {} for {full}, \
                                 with {ahead} rows ahead",
                                since.get()
                            );
                        }
                        let stamps = rows.iter().map(|row| row.versionstamp).collect();
                        held[of] = Some((stamps, rows.len() >= full));
                        let bytes: u64 = rows.iter().map(ChangeRow::size).sum();
                        let taken = core::mem::take(&mut first) || rolls.below(100) < lost;
                        let over = bytes > MODEL_REPLY;
                        let out = if taken || over {
                            again += u32::from(!taken && met);
                            met |= rows.iter().any(|row| row.size() > 1_000);
                            Err(super::Fail::Store(super::StoreError::Unavailable(
                                Box::new(super::BadFeed::Change),
                            )))
                        } else {
                            Ok(rows)
                        };
                        async move { out }
                    },
                )
                .await;
                let Ok(sets) = result else {
                    // Without the failed span, retrying from the same stamp can ask for the
                    // same oversized page forever. A single change set fits MODEL_REPLY.
                    assert_eq!(
                        paging.sizes(MODEL_REPLY / 8, n(100), Versionstamp::from_raw(from)),
                        [n(1); 2],
                        "run {run}: a failed read from {from} must retry one change set a page"
                    );
                    continue;
                };
                let more = paging.cut_short() || sets.len() >= 100;
                for set in sets {
                    let commit = &feed[usize::try_from(set.versionstamp.get() - 1).unwrap()];
                    assert_eq!(
                        set.entries.len(),
                        usize::from(commit.wrote[0].is_some()),
                        "run {run}, stamp {}",
                        commit.stamp
                    );
                    read.push(set.versionstamp.get());
                }
                if !more {
                    break;
                }
            }
            let all: Vec<u64> = feed.iter().map(|c| c.stamp).collect();
            assert_eq!(read, all, "run {run}: every commit once, in order");
            if again > 0 {
                wrong.push((run, again));
            }
        }
        assert!(wrong.is_empty(), "{} runs: {wrong:?}", wrong.len());
    }
}
