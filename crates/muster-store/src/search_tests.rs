//! The search's field-by-field fold (#122) against the per-word reads it replaced, on a seeded
//! database of several projects, and its statements' plans.
//!
//! The old search asked each word of its three fields in one request, read every hit into
//! `musterd` as decoded records, intersected the words there and then ranked and cut them. Its
//! code is kept below, as it was, as the oracle: for every query the docs define (one word and
//! several, a word the analyzer splits or stems, punctuation, a repeated word, words split
//! between title, body and notes, a task found through several notes, ties, every project and
//! each one, an unknown project, words that aren't ASCII, a long query) the new search must
//! return the same hits in the same order, at every limit, with summed scores equal bit for bit.
//! 4.0.1's BM25 scores are `f32` values widened to `f64`, so a sum of a few of them is exact in
//! either order; the fold keeps the old order anyway (title, body, notes, word by word), so the
//! sums would match even if they weren't.

use core::cell::RefCell;
use core::fmt::Write as _;
use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet};

use muster_core::{ProjectKey, SearchField, SearchText, TaskId};
use muster_testkit::proxy::FaultProxy;
use muster_testkit::surreal::{ScratchServer, Storage};
use surrealdb::types::{RecordId, SurrealValue};

use super::*;
use crate::migrate;
use crate::surreal::Connection;
use crate::surreal::tests::{as_user, raw};
use crate::test_runtime::run;
use crate::{Missing, Store, StoreError, StoreResult};

// ---------------------------------------------------------------------------------------------
// The old search, as it was before #122
// ---------------------------------------------------------------------------------------------

const WORD: Param = Param::new("word");

// One word's matches, one statement per field, in `SearchField`'s order: the task each row
// matched, and the field's BM25 score for it.
const WORD_EVERYWHERE: &str = "\
    SELECT id AS found, search::score(1) AS score FROM task WHERE title @1@ $word; \
    SELECT id AS found, search::score(1) AS score FROM task WHERE body @1@ $word; \
    SELECT task AS found, search::score(1) AS score FROM note WHERE body @1@ $word";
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
    /// How many scores the sum added (the test's own count, to show the order mattered).
    addends: usize,
}

impl Found {
    fn add(&mut self, word: &WordHit) {
        for (field, score) in word.fields() {
            self.score += score;
            self.matched.insert(field);
            self.addends += 1;
        }
    }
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

/// The old `search`, with each hit's summed score and how many scores it added.
async fn old_search(
    store: &SurrealStore,
    project: Option<&ProjectKey>,
    text: &SearchText,
    limit: NonZeroU32,
) -> StoreResult<Vec<(SearchHit, f64, usize)>> {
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
                Ok(old_rank(found.unwrap_or_default(), limit))
            }
            .await;
            (tx, result)
        })
        .await
}

/// The hits, highest score first, then by task id; the limit applies after the ranking.
fn old_rank(found: BTreeMap<TaskId, Found>, limit: usize) -> Vec<(SearchHit, f64, usize)> {
    // A `BTreeMap` yields ids in order, and the sort is stable, so ties stay in id order.
    let mut ranked: Vec<(TaskId, Found)> = found.into_iter().collect();
    ranked.sort_by(|(_, a), (_, b)| b.score.total_cmp(&a.score));
    ranked
        .into_iter()
        .take(limit)
        .map(|(task, found)| {
            let hit = SearchHit {
                task,
                matched: found.matched,
            };
            (hit, found.score, found.addends)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// The new search, with its scores
// ---------------------------------------------------------------------------------------------

tokio::task_local! {
    /// The rows of each field's response a search read, in order, while a test watches.
    pub(super) static RESPONSES: RefCell<Vec<usize>>;
    /// The `TIMEOUT` each field's statement was sent with, in order, while a test watches.
    pub(super) static BOUNDS: RefCell<Vec<Duration>>;
}

/// The hits [`ranked`] returns for `text`, with their scores, read as [`search`] reads them.
async fn new_scores(
    store: &SurrealStore,
    project: Option<&ProjectKey>,
    text: &SearchText,
    limit: NonZeroU32,
) -> Vec<(SearchHit, f64)> {
    let deadline = CallDeadline::starting_now(store.transaction_timeout());
    store
        .read(|tx| async move {
            let result = ranked(&tx, project, text, limit, deadline).await;
            (tx, result)
        })
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------------------------
// The corpus
// ---------------------------------------------------------------------------------------------

/// Keys that sort as text and not as numbers (`p10` before `p2`), with `-` below the digits
/// and the letters.
const PROJECTS: [&str; 6] = ["a", "a-b", "ab", "b", "p10", "p2"];
const TASKS_PER_PROJECT: u32 = 24;

/// Words with stems in common (`relay`, `relays`, `Relaying`), a word the analyzer splits
/// (`p0-2`), one with punctuation (`fail?`), a stopword (`the`) and plain words.
const VOCABULARY: [&str; 14] = [
    "relay", "relays", "Relaying", "outage", "radio", "anchor", "p0-2", "fail?", "uwb", "power",
    "the", "log", "x", "2",
];

/// A task's text: its title, its body and its notes.
#[derive(Debug, Clone)]
struct Text {
    title: String,
    body: String,
    notes: Vec<String>,
}

fn sentence(random: &mut fastrand::Rng, words: core::ops::RangeInclusive<usize>) -> String {
    let n = random.usize(words);
    (0..n)
        .map(|_| VOCABULARY[random.usize(..VOCABULARY.len())])
        .collect::<Vec<_>>()
        .join(" ")
}

/// More than twenty distinct words, for long queries (the dropped design's masks held twenty).
const ALPHABET: [&str; 26] = [
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliett",
    "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra", "tango",
    "uniform", "victor", "whiskey", "xray", "yankee", "zulu",
];

/// Every project's tasks and notes, as root writes them. Every fourth task copies an earlier
/// task's text, of its own project or another, so equal scores tie and go by id. Two more
/// tasks hold [`ALPHABET`]: `b-25` all of it, split between its title, its body and two
/// notes, and `a-25` all but `zulu`, in its title. `a-26` and `p2-25` hold words with accents,
/// `ß` and CJK, with and without the accents.
fn corpus() -> String {
    let mut random = fastrand::Rng::with_seed(0x122);
    let mut texts: Vec<Text> = Vec::new();
    let mut sql = String::new();
    for project in PROJECTS {
        writeln!(sql, "CREATE project:`{project}` SET name = '{project}';").unwrap();
        let mut tasks = Vec::new();
        let mut notes = Vec::new();
        for n in 1..=TASKS_PER_PROJECT {
            let text = if n % 4 == 0 && !texts.is_empty() {
                texts[random.usize(..texts.len())].clone()
            } else {
                Text {
                    title: format!("t {}", sentence(&mut random, 0..=4)),
                    body: sentence(&mut random, 0..=12),
                    notes: (0..random.usize(0..=3))
                        .map(|_| sentence(&mut random, 1..=6))
                        .collect(),
                }
            };
            tasks.push(format!(
                "{{ id: [{project:?}, {n}], project: project:`{project}`, title: {}, body: {} }}",
                serde_json::Value::from(text.title.as_str()),
                serde_json::Value::from(text.body.as_str())
            ));
            for (seq, body) in text.notes.iter().enumerate() {
                notes.push(format!(
                    "{{ task: task:[{project:?}, {n}], author: 'mac:w-build-3', \
                     kind: 'progress', body: {}, created_at: time::now(), task_rev: 2, \
                     task_seq: {seq} }}",
                    serde_json::Value::from(body.as_str())
                ));
            }
            texts.push(text);
        }
        writeln!(sql, "INSERT INTO task [{}] RETURN NONE;", tasks.join(", ")).unwrap();
        writeln!(sql, "INSERT INTO note [{}] RETURN NONE;", notes.join(", ")).unwrap();
    }
    let words = |range: core::ops::Range<usize>| ALPHABET[range].join(" ");
    writeln!(
        sql,
        "CREATE task:['b', 25] SET project = project:b, title = '{}', body = '{}';\n\
         CREATE note SET task = task:['b', 25], author = 'mac:w-build-3', kind = 'progress', \
         body = '{}', created_at = time::now(), task_rev = 2, task_seq = 0;\n\
         CREATE note SET task = task:['b', 25], author = 'mac:w-build-3', kind = 'progress', \
         body = '{} alpha', created_at = time::now(), task_rev = 2, task_seq = 1;\n\
         CREATE task:['a', 25] SET project = project:a, title = '{}';\n\
         CREATE task:['a', 26] SET project = project:a, title = 'Café naïve', \
         body = 'Straße größer cafés relay';\n\
         CREATE note SET task = task:['a', 26], author = 'mac:w-build-3', kind = 'progress', \
         body = '日本語 テスト café', created_at = time::now(), task_rev = 2, task_seq = 0;\n\
         CREATE task:['p2', 25] SET project = project:p2, title = 'CAFÉ', body = 'naive cafe';",
        words(0..8),
        words(8..20),
        words(20..24),
        words(24..26),
        words(0..25)
    )
    .unwrap();
    sql
}

/// Each word alone, every pair of the first eight, triples, and the special cases: a repeated
/// word, stems of one word, punctuation alone and in a word, a word nothing holds.
fn queries() -> Vec<String> {
    let mut queries: Vec<String> = VOCABULARY.iter().map(ToString::to_string).collect();
    for (i, a) in VOCABULARY[..8].iter().enumerate() {
        for b in &VOCABULARY[i + 1..8] {
            queries.push(format!("{a} {b}"));
        }
    }
    queries.extend(
        [
            "relay outage radio",
            "radio relay outage",
            "the relay log",
            "x 2 the",
            "uwb power the log",
            "relay relay",
            "Relay relays relaying",
            "relay ?!",
            "fail? p0-2 relay",
            "nothinghere",
            "relay nothinghere",
            "THE",
        ]
        .map(str::to_owned),
    );
    // Long queries: every word, more than twenty, and twenty.
    for range in [0..26, 0..21, 5..26, 0..20, 1..21] {
        queries.push(ALPHABET[range].join(" "));
    }
    queries.push("zulu alpha relay".to_owned());
    queries.push("yankee zulu".to_owned());
    // Words that aren't ASCII, as written and folded, and stems of them.
    queries.extend(
        [
            "café",
            "cafés",
            "CAFÉ",
            "cafe",
            "naïve",
            "naive",
            "straße",
            "STRASSE",
            "größer",
            "日本語",
            "テスト",
            "café relay",
            "日本語 café",
            "naïve? café!",
        ]
        .map(str::to_owned),
    );
    // A long query: every word thirty times over, then one more.
    queries.push(format!("{} uwb", vec![VOCABULARY.join(" "); 30].join(" ")));
    // A stopword alone (`the`, `THE`) is no search text: `SearchText` refuses it, and the
    // corpus keeps it to show that a stopword among other words is dropped.
    queries.retain(|q| SearchText::new(q.as_str()).is_ok());
    queries
}

/// A migrated server seeded with [`corpus`], and a store on it as `musterd`; `None` to skip.
async fn seeded() -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::SurrealKv).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    server.sql(&corpus()).await.unwrap();
    let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
        .await
        .unwrap();
    Some((server, store))
}

// ---------------------------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------------------------

#[test]
fn the_search_answers_as_the_per_word_reads_did() {
    run(|| async {
        let Some((_server, store)) = seeded().await else {
            return;
        };
        let keys: Vec<ProjectKey> = PROJECTS.iter().map(|p| p.parse().unwrap()).collect();
        let scopes: Vec<Option<&ProjectKey>> = core::iter::once(None)
            .chain(keys.iter().map(Some))
            .collect();
        let limits = [1, 2, 3, 7].map(|n| NonZeroU32::new(n).unwrap());
        let (mut hits_seen, mut summed, mut ties, mut ties_across, mut cut_in_tie) =
            (0, 0, 0, 0, 0);
        let mut several_fields = 0;
        for query in queries() {
            let text = SearchText::new(query.as_str()).unwrap();
            for project in &scopes {
                let project = *project;
                let context = format!("{query:?} in {project:?}");
                let old = old_search(&store, project, &text, NonZeroU32::MAX)
                    .await
                    .unwrap();
                let want: Vec<SearchHit> = old.iter().map(|(hit, ..)| hit.clone()).collect();

                // The store's answer, whole and at each limit.
                let got = store.search(project, &text, NonZeroU32::MAX).await.unwrap();
                assert_eq!(got, want, "{context}");
                for limit in limits {
                    let cut = usize::try_from(limit.get()).unwrap().min(want.len());
                    let top = store.search(project, &text, limit).await.unwrap();
                    assert_eq!(top, want[..cut], "{context}, limit {limit}");
                    if cut < want.len() && old[cut - 1].1.to_bits() == old[cut].1.to_bits() {
                        cut_in_tie += 1;
                    }
                }

                // The sums the statement ranked by, bit for bit.
                let scored = new_scores(&store, project, &text, NonZeroU32::MAX).await;
                assert_eq!(scored.len(), old.len(), "{context}");
                for ((hit, score), (old_hit, old_score, addends)) in scored.iter().zip(&old) {
                    assert_eq!(hit, old_hit, "{context}");
                    assert_eq!(
                        score.to_bits(),
                        old_score.to_bits(),
                        "{context}: {} scored {score}, was {old_score}",
                        hit.task
                    );
                    summed += usize::from(*addends >= 3);
                    several_fields += usize::from(hit.matched.len() > 1);
                }
                for pair in old.windows(2) {
                    if pair[0].1.to_bits() == pair[1].1.to_bits() {
                        ties += 1;
                        ties_across +=
                            usize::from(pair[0].0.task.project != pair[1].0.task.project);
                    }
                }
                hits_seen += old.len();
            }
        }
        // What the comparison covered: hits, sums of three or more scores, fields in
        // combination, ties within and across projects, and limits that cut a tie.
        assert!(hits_seen > 2000, "hits: {hits_seen}");
        assert!(summed > 200, "sums of three or more scores: {summed}");
        assert!(
            several_fields > 200,
            "hits in several fields: {several_fields}"
        );
        assert!(ties > 50, "ties: {ties}");
        assert!(ties_across > 10, "ties across projects: {ties_across}");
        assert!(cut_in_tie > 10, "limits that cut a tie: {cut_in_tie}");

        // Twenty-one words or more find what holds them all, in every field they are in.
        let every = SearchText::new(ALPHABET.join(" ")).unwrap();
        let found = store.search(None, &every, NonZeroU32::MAX).await.unwrap();
        let fields = BTreeSet::from([SearchField::Title, SearchField::Body, SearchField::Notes]);
        assert_eq!(
            found,
            [SearchHit {
                task: "b-25".parse().unwrap(),
                matched: fields
            }]
        );
        let most = SearchText::new(ALPHABET[..21].join(" ")).unwrap();
        let found = store.search(None, &most, NonZeroU32::MAX).await.unwrap();
        let tasks: BTreeSet<String> = found.iter().map(|hit| hit.task.to_string()).collect();
        assert_eq!(
            tasks,
            BTreeSet::from(["a-25".to_owned(), "b-25".to_owned()])
        );

        // An unknown project is refused as it was.
        let nowhere: ProjectKey = "nowhere".parse().unwrap();
        let text = SearchText::new("relay").unwrap();
        let old = old_search(&store, Some(&nowhere), &text, NonZeroU32::MAX).await;
        let new = store.search(Some(&nowhere), &text, NonZeroU32::MAX).await;
        assert!(
            matches!(old, Err(StoreError::NotFound(Missing::Project(ref key))) if *key == nowhere),
            "{old:?}"
        );
        assert!(
            matches!(new, Err(StoreError::NotFound(Missing::Project(ref key))) if *key == nowhere),
            "{new:?}"
        );
    });
}

/// Each field's statement reads through its full-text index, a project's through its index range
/// too, scans no table and carries the time left of the store call's deadline (`TIMEOUT`); the
/// server stops it there, and the call ends as the deadline ends it. A search sends them one request at a time, so `musterd` holds one field's rows at once.
#[test]
fn a_search_reads_each_field_through_its_index_one_response_at_a_time() {
    run(|| async {
        let Some((_server, store)) = seeded().await else {
            return;
        };
        let conn = raw(&store);
        let first: ProjectKey = "a".parse().unwrap();
        let bound = store.transaction_timeout();
        for project in [None, Some(&first)] {
            for field in FIELDS {
                let stmt = || field_statement(field, project, bound).bind(WORD, "relay".to_owned());
                let context = format!("{field:?} in {project:?}");
                let plan = conn.explain(stmt()).await;
                assert!(
                    plan.starts_with("Timeout ")
                        && plan.lines().next().unwrap().contains("[timeout: $bound]"),
                    "{context}:\n{plan}"
                );
                assert!(!plan.contains("TableScan"), "{context}:\n{plan}");
                let index = match field {
                    SearchField::Title => "task_title",
                    SearchField::Body => "task_body",
                    _ => "note_text",
                };
                assert!(
                    plan.lines().any(|line| line.contains("FullTextScan ")
                        && line.contains(&format!("index: {index},"))),
                    "{context}:\n{plan}"
                );
                if project.is_some() {
                    assert!(
                        plan.lines().any(|line| line.contains("BitmapIndexScan ")
                            && (line.contains("index: task_status, access: [project:a]")
                                || line.contains("index: task_run, access: [project:a]")
                                || line.contains("index: note_task, access: >task:['a', 0]"))),
                        "{context}:\n{plan}"
                    );
                }
                let rows: Vec<(String, u32, f64)> =
                    conn.run(stmt()).await.unwrap().take(0).unwrap();
                assert!(!rows.is_empty(), "{context}");

                // The statement carries its own bound: SurrealDB stops it there, as it doesn't
                // when the store cancels a transaction that ran out of time.
                let bounded = field_statement(field, project, Duration::from_nanos(1))
                    .bind(WORD, "relay".to_owned());
                let refused = conn.run(bounded).await.unwrap_err().to_string();
                assert!(refused.contains("timeout"), "{context}: {refused}");

                // Stopped there, it ends the store call as the call's own deadline does.
                let deadline = CallDeadline {
                    until: std::time::Instant::now(),
                    after: bound,
                };
                assert_eq!(deadline.left(), LEAST_BOUND);
                let stopped = store
                    .read(|tx| async move {
                        let mut projects = Projects::default();
                        let stmt = field_statement(field, project, Duration::from_nanos(1))
                            .bind(WORD, "relay".to_owned());
                        let result = field_hits(&tx, &mut projects, stmt, field, deadline).await;
                        (tx, result)
                    })
                    .await;
                assert!(
                    matches!(&stopped, Err(StoreError::Unavailable(source))
                        if source.downcast_ref::<crate::TransactionTimedOut>()
                            == Some(&crate::TransactionTimedOut { after: bound })),
                    "{context}: {stopped:?}"
                );
            }
        }

        // A search of two words, at a limit of three, asks for each field in a request of its
        // own: the analysis, then six responses, one per word and field, each read and folded
        // before the next. Each statement's bound is the time left of the call's one deadline,
        // not a whole deadline of its own: the six share it.
        let text = SearchText::new("relay radio").unwrap();
        let (hits, responses, bounds) = RESPONSES
            .scope(RefCell::new(Vec::new()), async {
                BOUNDS
                    .scope(RefCell::new(Vec::new()), async {
                        let hits = store.search(None, &text, NonZeroU32::new(3).unwrap()).await;
                        let responses = RESPONSES.with(|sizes| sizes.borrow().clone());
                        (hits, responses, BOUNDS.with(|b| b.borrow().clone()))
                    })
                    .await
            })
            .await;
        assert_eq!(hits.unwrap().len(), 3);
        assert_eq!(responses.len(), 6, "{responses:?}");
        assert!(responses.iter().sum::<usize>() > 3 * 10, "{responses:?}");
        assert_eq!(bounds.len(), 6, "{bounds:?}");
        assert!(bounds[0] < bound, "{bounds:?}");
        assert!(
            bounds.windows(2).all(|pair| pair[1] < pair[0]),
            "{bounds:?}"
        );
    });
}

/// A field's rows are compact (#122): through a proxy that counts what the server sends, a
/// search for a word in 2,000 tasks' bodies and half their notes moves well under what the
/// per-word reads moved for the same answer, which decoded a record id and an object a row. A
/// regression to records per row fails it; the proxy test of the dropped design, which bounded
/// the bytes by the limit, can't hold here, where a field's every hit is read.
#[test]
fn a_search_moves_compact_rows() {
    run(|| async {
        let Some((server, _)) = seeded().await else {
            return;
        };
        let tasks = 2000;
        server
            .sql(&format!(
                "CREATE project:q SET name = 'q', next_number = {next}; \
                 FOR $n IN 1..={tasks} {{ \
                     CREATE type::record('task', ['q', $n]) SET project = project:q, \
                     title = 'task ' + <string> $n, body = 'relay'; \
                     IF $n % 2 = 0 {{ \
                         CREATE note SET task = type::record('task', ['q', $n]), \
                         author = 'mac:w-build-3', kind = 'progress', body = 'relay log', \
                         created_at = time::now(), task_rev = 2, task_seq = 0; \
                     }}; \
                 }};",
                next = tasks + 1
            ))
            .await
            .unwrap();
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        let store = SurrealStore::open(options).await.unwrap();
        let q: ProjectKey = "q".parse().unwrap();
        let text = SearchText::new("relay").unwrap();

        let before = proxy.bytes_from_server();
        let old = old_search(&store, Some(&q), &text, NonZeroU32::MAX)
            .await
            .unwrap();
        let old_bytes = proxy.bytes_from_server() - before;
        let before = proxy.bytes_from_server();
        let new = store
            .search(Some(&q), &text, NonZeroU32::MAX)
            .await
            .unwrap();
        let new_bytes = proxy.bytes_from_server() - before;

        assert_eq!(new.len(), tasks);
        assert_eq!(
            new,
            old.into_iter().map(|(hit, ..)| hit).collect::<Vec<_>>()
        );
        // 3,000 rows: every body, and every second task's note.
        let rows = u64::try_from(tasks * 3 / 2).unwrap();
        eprintln!(
            "bytes from the server for {rows} rows: {old_bytes} by the per-word reads, \
             {new_bytes} now ({} and {} a row)",
            old_bytes / rows,
            new_bytes / rows
        );
        assert!(
            new_bytes * 5 < old_bytes * 3,
            "compact rows moved {new_bytes} bytes, records moved {old_bytes}"
        );
    });
}
