//! The search's one ranked statement (#122) against the per-word reads it replaced, on a seeded
//! database of several projects, and its plan.
//!
//! The old search asked each word of each field in a statement of its own, read every hit into
//! `musterd`, intersected the words there and then ranked and cut them. Its code is kept below,
//! as it was, as the oracle: for every query the docs define (one word and several, a word the
//! analyzer splits or stems, punctuation, a repeated word, words split between title, body and
//! notes, a task found through several notes, ties, every project and each one, an unknown
//! project) the new statement must return the same hits in the same order, at every limit, with
//! summed scores equal bit for bit. 4.0.1's BM25 scores are `f32` values widened to `f64`, so a
//! sum of a few of them is exact in either order; the statement keeps the old order anyway
//! (title, body, notes, word by word), so the sums would match even if they weren't.

use core::fmt::Write as _;
use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet};

use muster_core::{ProjectKey, SearchField, SearchText, TaskId};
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
// The new statement, with its scores
// ---------------------------------------------------------------------------------------------

/// [`RankedRow`] with the summed score the statement ranked by.
#[derive(Debug, SurrealValue)]
struct ScoredRow {
    found: RecordId,
    score: f64,
    masks: Vec<i64>,
}

/// The hits [`ranked`] returns for `text`, with their scores, read as [`search`] reads them.
async fn new_scores(
    store: &SurrealStore,
    project: Option<&ProjectKey>,
    text: &SearchText,
    limit: NonZeroU32,
) -> Vec<(SearchHit, f64)> {
    store
        .read(|tx| async move {
            let result = async {
                let words = words(&tx, text).await?;
                let stmt = ranked(words.len(), project, store.transaction_timeout())
                    .bind(WORDS, words)
                    .bind(LIMIT, i64::from(limit.get()));
                let rows: Vec<ScoredRow> = tx.run(stmt).await?.take(0)?;
                Ok(rows
                    .into_iter()
                    .map(|row| {
                        let hit = RankedRow {
                            found: row.found,
                            masks: row.masks,
                        }
                        .hit()
                        .unwrap();
                        (hit, row.score)
                    })
                    .collect())
            }
            .await;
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
/// (`p0-2`) and one with punctuation (`fail?`), and plain words.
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

/// More words than one mask holds ([`WORDS_PER_MASK`]).
const ALPHABET: [&str; 26] = [
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliett",
    "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra", "tango",
    "uniform", "victor", "whiskey", "xray", "yankee", "zulu",
];

/// Every project's tasks and notes, as root writes them. Every fourth task copies an earlier
/// task's text, of its own project or another, so equal scores tie and go by id. Two more
/// tasks hold [`ALPHABET`]: `b-25` all of it, split between its title, its body and two
/// notes, and `a-25` all but `zulu`, in its title.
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
         CREATE task:['a', 25] SET project = project:a, title = '{}';",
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
    // Words in two masks: every word, more than a mask holds, and a mask's worth.
    for range in [0..26, 0..21, 5..26, 0..20, 1..21] {
        queries.push(ALPHABET[range].join(" "));
    }
    queries.push("zulu alpha relay".to_owned());
    queries.push("yankee zulu".to_owned());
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
fn the_ranked_statement_answers_as_the_per_word_reads_did() {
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

        // Words in two masks find what holds them all, in every field they are in.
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

/// The statement ranks and cuts in the database: its plan ends in a `Limit` over a `Sort`, under
/// the store call's bound (`TIMEOUT`), every
/// field is read through its full-text index, a project's through its index range too, and no
/// table is scanned; it returns `$limit` rows however many tasks match; and the server stops it
/// at its bound.
#[test]
fn the_ranked_statement_reads_through_the_indexes_and_returns_only_the_limit() {
    run(|| async {
        let Some((_server, store)) = seeded().await else {
            return;
        };
        let conn = raw(&store);
        let first: ProjectKey = "a".parse().unwrap();
        for words in [
            vec!["relay"],
            vec!["relay", "the"],
            vec!["relay", "the", "radio"],
        ] {
            for project in [None, Some(&first)] {
                let stmt = || {
                    ranked(words.len(), project, store.transaction_timeout())
                        .bind(WORDS, words.clone())
                        .bind(LIMIT, 3_i64)
                };
                let context = format!("{words:?} in {project:?}");
                let plan = conn.explain(stmt()).await;
                let lines: Vec<&str> = plan.lines().map(str::trim_start).collect();
                assert!(
                    lines[0].starts_with("Timeout ") && lines[0].contains("[timeout: 2s]"),
                    "{context}:\n{plan}"
                );
                assert!(lines[1].starts_with("SelectProject "), "{context}:\n{plan}");
                assert!(
                    lines[2].starts_with("Limit ") && lines[2].contains("[limit: $limit]"),
                    "{context}:\n{plan}"
                );
                assert!(
                    lines[3].starts_with("Sort ")
                        && lines[3].contains("[sort_keys: score DESC, found ASC]"),
                    "{context}:\n{plan}"
                );
                assert!(!plan.contains("TableScan"), "{context}:\n{plan}");
                for index in ["task_title", "task_body", "note_text"] {
                    let reads = plan
                        .lines()
                        .filter(|line| {
                            line.contains("FullTextScan ")
                                && line.contains(&format!("index: {index},"))
                        })
                        .count();
                    assert_eq!(reads, words.len(), "{context}, {index}:\n{plan}");
                }
                if project.is_some() {
                    let ranges = plan
                        .lines()
                        .filter(|line| {
                            line.contains("BitmapIndexScan ")
                                && (line.contains("index: task_status, access: [project:a]")
                                    || line.contains("index: note_task, access: >task:['a', 0]"))
                        })
                        .count();
                    assert_eq!(ranges, 3 * words.len(), "{context}:\n{plan}");
                }

                // `the` and `relay` are in much of the corpus: more tasks than the limit.
                let rows: Vec<ScoredRow> = conn.run(stmt()).await.unwrap().take(0).unwrap();
                assert_eq!(rows.len(), 3, "{context}");
                let all = ranked(words.len(), project, store.transaction_timeout())
                    .bind(WORDS, words.clone())
                    .bind(LIMIT, i64::from(u32::MAX));
                let every: Vec<ScoredRow> = conn.run(all).await.unwrap().take(0).unwrap();
                assert!(every.len() > 3, "{context}: {}", every.len());
            }
        }

        // The statement carries its own bound: SurrealDB stops it there, as it doesn't when
        // the store cancels a transaction that ran out of time.
        let words = vec!["relay", "the", "radio"];
        let bounded = ranked(words.len(), None, core::time::Duration::from_millis(1))
            .bind(WORDS, words)
            .bind(LIMIT, 3_i64);
        let refused = conn.run(bounded).await.unwrap_err().to_string();
        assert!(refused.contains("timeout"), "{refused}");
    });
}
