//! S6's full-text search against a real `surreal start` (4.0.1) on `surrealkv:`, as `musterd`:
//! every word anywhere in the task, intersected per word and ranked by the summed BM25 scores
//! (docs/data-model.md, "Search"; docs/testing.md), the `words` analyzer's reading of the
//! words (`search::analyze`, as #44's audit checked it), two fixed-seed property tests, and a
//! measurement of what a search costs at scale.
//!
//! Tasks are created through the store; root writes the notes, since `add_note` is S5's.
//!
//! Each test skips, with a message, when there is no `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/s6.rs"]
mod s6;

use core::fmt::{Debug, Write as _};
use core::num::{NonZeroU32, NonZeroU64};
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use SearchField::{Body, Notes, Title as InTitle};
use jiff::Timestamp;
use muster_core::{
    NoteKind, Priority, ProjectKey, ProjectName, SearchField, SearchText, TaskId, TaskKind, Title,
};
use muster_store::migrate::{self, MigrateOptions};
use muster_store::schema::MIGRATIONS;
use muster_store::{
    ConnectOptions, Connection, EditGuard, Missing, NewTask, SchemaVersion, SearchHit, Store,
    StoreError, StoreResult, SurrealStore, TRANSACTION_TIMEOUT, TaskPatch, TransactionTimedOut,
    Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{ScratchServer, Storage};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngSeed, TestRunner};
use runtime::run;
use s6::{as_user, ctx, fresh, response, setup, setup_on, store_on};
use serde_json::Value;

async fn project<S: Store>(store: &S, key: &str) -> ProjectKey {
    let key: ProjectKey = key.parse().unwrap();
    let name = ProjectName::new(key.as_str()).unwrap();
    let _ = fresh(
        store
            .create_project(&ctx(), key.clone(), name, &response)
            .await
            .unwrap(),
    );
    key
}

async fn task<S: Store>(store: &S, project: &ProjectKey, title: &str, body: &str) -> TaskId {
    let new = NewTask {
        project: project.clone(),
        title: Title::new(title).unwrap(),
        body: body.to_owned(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    };
    fresh(store.create_task(&ctx(), new, &response).await.unwrap()).id
}

fn rid(id: &TaskId) -> String {
    format!("task:['{}', {}]", id.project, id.number)
}

/// Writes a note as root, at a place of its own in its task's history.
async fn note(server: &ScratchServer, task: &TaskId, body: &str) {
    static PLACES: AtomicU32 = AtomicU32::new(1000);
    server
        .sql(&format!(
            "CREATE note CONTENT {{ task: {}, author: 'mac:w-build-3', kind: 'progress', \
             body: {}, created_at: time::now(), task_rev: {}, task_seq: 0 }};",
            rid(task),
            Value::from(body),
            PLACES.fetch_add(1, Ordering::Relaxed)
        ))
        .await
        .unwrap();
}

async fn search<S: Store>(store: &S, project: Option<&ProjectKey>, text: &str) -> Vec<SearchHit> {
    store
        .search(project, &SearchText::new(text).unwrap(), NonZeroU32::MAX)
        .await
        .unwrap()
}

fn hit(task: &TaskId, matched: &[SearchField]) -> SearchHit {
    SearchHit {
        task: task.clone(),
        matched: matched.iter().copied().collect(),
    }
}

/// Hits as a map, for comparing which tasks matched and where without their order.
fn by_task(hits: &[SearchHit]) -> BTreeMap<TaskId, BTreeSet<SearchField>> {
    let found: BTreeMap<_, _> = hits
        .iter()
        .map(|h| (h.task.clone(), h.matched.clone()))
        .collect();
    assert_eq!(found.len(), hits.len(), "one hit a task: {hits:?}");
    found
}

// ---------------------------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------------------------

#[test]
fn a_task_is_a_hit_when_every_word_appears_somewhere_in_it() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = project(&store, "uwb").await;
        let title_body = task(&store, &uwb, "Relay restart", "after the outage").await;
        let title_note = task(&store, &uwb, "Relay flaps", "nothing").await;
        note(&server, &title_note, "an outage in the log").await;
        let body_note = task(&store, &uwb, "Power", "the relay").await;
        note(&server, &body_note, "unrelated").await;
        note(&server, &body_note, "outage again").await;
        let two_notes = task(&store, &uwb, "Radio", "nothing").await;
        note(&server, &two_notes, "the relay").await;
        note(&server, &two_notes, "the outage").await;
        let both_everywhere = task(&store, &uwb, "relay outage", "relay outage").await;
        note(&server, &both_everywhere, "relay outage").await;
        note(&server, &both_everywhere, "relay outage").await;
        let one_word = task(&store, &uwb, "Relay restart", "nothing").await;
        note(&server, &one_word, "relay").await;
        let other_word = task(&store, &uwb, "outage", "nothing").await;

        let want = BTreeMap::from([
            (title_body.clone(), BTreeSet::from([InTitle, Body])),
            (title_note.clone(), BTreeSet::from([InTitle, Notes])),
            (body_note.clone(), BTreeSet::from([Body, Notes])),
            (two_notes.clone(), BTreeSet::from([Notes])),
            (
                both_everywhere.clone(),
                BTreeSet::from([InTitle, Body, Notes]),
            ),
        ]);
        let hits = search(&store, None, "relay outage").await;
        assert_eq!(
            by_task(&hits),
            want,
            "{one_word} and {other_word} lack a word"
        );
        assert_eq!(hits[0].task, both_everywhere, "most matches rank first");

        // The order of the words, a repeated word, whitespace, case and punctuation words
        // change nothing, the ranking included.
        for same in [
            "outage relay",
            "relay relay outage relay",
            "  relay \t\n outage  ",
            "Relay OUTAGE",
            "relay ?! outage",
            "-- relay \u{2014} outage ...",
            "relays outages outage",
        ] {
            assert_eq!(search(&store, None, same).await, hits, "{same:?}");
        }
        assert_eq!(search(&store, None, "relay outage zebra").await, []);
        assert_eq!(search(&store, None, "zebra relay").await, []);
        // A word matches by its stem.
        assert_eq!(
            by_task(&search(&store, None, "restarting").await),
            BTreeMap::from([
                (title_body, BTreeSet::from([InTitle])),
                (one_word, BTreeSet::from([InTitle])),
            ])
        );
    });
}

#[test]
fn a_word_the_analyzer_splits_matches_as_a_whole_in_one_field() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = project(&store, "uwb").await;
        // The title holds all of `p0-2`'s terms, the body only some: 4.0.1 gives the body a
        // score in an `OR` with the title, which is not a match.
        let titled = task(&store, &uwb, "p0-2 plan", "p only 0").await;
        note(&server, &titled, "2 p").await;
        let bodied = task(&store, &uwb, "plan", "see p0-2 here").await;
        // Every term, in another order, in one field.
        let reordered = task(&store, &uwb, "plan", "2 - 0 p").await;
        // The terms split across fields.
        let split = task(&store, &uwb, "p - plan", "0 2").await;

        assert_eq!(
            by_task(&search(&store, None, "p0-2").await),
            BTreeMap::from([
                (titled, BTreeSet::from([InTitle])),
                (bodied, BTreeSet::from([Body])),
                (reordered, BTreeSet::from([Body])),
            ]),
            "not {split}"
        );

        // Punctuation is dropped, joined to a word or alone, so it never has to be in the field.
        let asked = task(&store, &uwb, "Why does the relay fail?", "nothing").await;
        let told = task(&store, &uwb, "The relay fails", "nothing").await;
        let both = BTreeMap::from([
            (asked, BTreeSet::from([InTitle])),
            (told, BTreeSet::from([InTitle])),
        ]);
        for text in [
            "fail?",
            "fail ?",
            "fail?!",
            "(fail)",
            "\u{201c}fail\u{201d}",
        ] {
            assert_eq!(by_task(&search(&store, None, text).await), both, "{text:?}");
        }
        // A word's punctuation goes, and its other terms must still share one field.
        let dashed = task(&store, &uwb, "relay p0 2", "nothing").await;
        assert_eq!(
            by_task(&search(&store, None, "p0-2?").await)
                .get(&dashed)
                .cloned(),
            Some(BTreeSet::from([InTitle]))
        );
    });
}

/// The terms `search::analyze` gives each of `texts` with the migration's `words` analyzer.
async fn analyze(server: &ScratchServer, texts: &[String]) -> Vec<Vec<String>> {
    let query = format!(
        "RETURN array::map({}, |$text| search::analyze('words', $text));",
        Value::from(texts.to_vec())
    );
    serde_json::from_value(server.sql(&query).await.unwrap().swap_remove(0)).unwrap()
}

#[test]
fn the_words_analyzer_reads_words_as_the_search_relies_on() {
    run(|| async {
        let Some((server, _store)) = setup().await else {
            return;
        };
        // Punctuation and stopwords are no terms (`0009_stopwords`).
        let texts = [
            "?!",
            "-",
            "\u{2014}",
            "\u{1f600}",
            "relay?!",
            "p0-2",
            "Relays",
            "x\u{2014}b",
            "a\u{2014}b",
            "The relay, in the end",
        ]
        .map(str::to_owned);
        let want: [&[&str]; 10] = [
            &[],
            &[],
            &[],
            &[],
            &["relay"],
            &["p", "0", "2"],
            &["relay"],
            &["x", "b"],
            &["b"],
            &["relay", "end"],
        ];
        assert_eq!(analyze(&server, &texts).await, want);

        // Every word `SearchText` takes, the words the store searches for, has a term, in any
        // script and mixed with symbols (fixed seed).
        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x5_6002),
            ..Config::default()
        });
        let part = prop::sample::select(vec![
            "a",
            "Z",
            "7",
            "\u{e9}",
            "\u{4e2d}",
            "\u{b2}",
            "\u{bd}",
            "\u{663}",
            "\u{24d0}",
            "\u{2160}",
            "\u{ff21}",
            "\u{1d400}",
            "\u{5d0}",
            "\u{3b1}",
            "-",
            "?",
            "_",
            "'",
            "\u{2019}",
            "\u{2014}",
            "\u{1f600}",
            "\u{301}",
            "\u{200d}",
            "+",
            "$",
            ".",
            "#",
        ]);
        let words = prop::collection::vec(prop::collection::vec(part, 1..6), 400);
        let words: Vec<String> = words
            .new_tree(&mut runner)
            .unwrap()
            .current()
            .into_iter()
            .map(|parts| parts.concat())
            .filter(|w| SearchText::new(w.as_str()).is_ok())
            .collect();
        assert!(words.len() > 250, "{}", words.len());
        let terms = analyze(&server, &words).await;
        for (word, terms) in words.iter().zip(&terms) {
            assert!(!terms.is_empty(), "{word:?} has no term");
        }

        // The store drops a word's punctuation by making each character that is neither a
        // letter nor a digit a space, as the analyzer's function does: what the analyzer reads
        // then is exactly the word's terms, in any script and mixed with symbols.
        let spaced: Vec<String> = words
            .iter()
            .map(|word| word.replace(|c: char| !c.is_alphanumeric(), " "))
            .collect();
        for ((word, terms), without) in words.iter().zip(terms).zip(analyze(&server, &spaced).await)
        {
            assert!(
                terms.iter().all(|t| t.chars().all(char::is_alphanumeric)),
                "{word:?}: {terms:?}"
            );
            assert_eq!(without, terms, "{word:?}");
        }
    });
}

#[test]
fn a_search_in_a_project_finds_its_tasks_only_and_an_unknown_project_is_not_found() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let nope: ProjectKey = "nope".parse().unwrap();
        let text = SearchText::new("relay").unwrap();
        let e = store
            .search(Some(&nope), &text, NonZeroU32::MIN)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Project(k)) if *k == nope),
            "{e:?}"
        );
        // A project with no tasks has no hits.
        let empty = project(&store, "empty").await;
        assert_eq!(search(&store, Some(&empty), "relay").await, []);

        // `uwb` and `uwb1`: a prefix of one is not the other.
        let uwb = project(&store, "uwb").await;
        let uwb1 = project(&store, "uwb1").await;
        let titled = task(&store, &uwb, "relay", "").await;
        let titled1 = task(&store, &uwb1, "relay", "").await;
        let noted = task(&store, &uwb, "quiet", "").await;
        let noted1 = task(&store, &uwb1, "quiet", "").await;
        note(&server, &noted, "relay").await;
        note(&server, &noted1, "relay").await;
        // Keys on either side of `uwb` and inside its bounds' reach, and a task with the
        // highest number, whose notes the project's bounds must still hold.
        let uw = project(&store, "uw").await;
        let uwc = project(&store, "uwc").await;
        let noted_uw = task(&store, &uw, "quiet", "").await;
        let noted_uwc = task(&store, &uwc, "quiet", "").await;
        note(&server, &noted_uw, "relay").await;
        note(&server, &noted_uwc, "relay").await;
        server
            .sql(
                "CREATE task:['uwb', 4294967295] SET project = project:uwb, title = 'quiet', \
                 body = '';",
            )
            .await
            .unwrap();
        let last: TaskId = "uwb-4294967295".parse().unwrap();
        note(&server, &last, "relay").await;
        for (project, want) in [
            (&uwb, vec![&titled, &noted, &last]),
            (&uwb1, vec![&titled1, &noted1]),
            (&uw, vec![&noted_uw]),
            (&uwc, vec![&noted_uwc]),
        ] {
            let got: BTreeSet<TaskId> = search(&store, Some(project), "relay")
                .await
                .into_iter()
                .map(|h| h.task)
                .collect();
            assert_eq!(got, want.into_iter().cloned().collect(), "{project}");
        }
        assert_eq!(search(&store, None, "relay").await.len(), 7);
    });
}

// ---------------------------------------------------------------------------------------------
// Ranking
// ---------------------------------------------------------------------------------------------

#[test]
fn ties_go_by_task_id_numbers_as_numbers() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut want = Vec::new();
        // Created out of id order; every one alike, so every score ties.
        for key in ["uwb1", "web", "a-b", "uwb", "ab"] {
            project(&store, key).await;
        }
        for n in 1..=12 {
            for key in ["web", "uwb", "uwb1", "ab", "a-b"] {
                if n > 2 && key != "uwb" {
                    continue;
                }
                want.push(task(&store, &key.parse().unwrap(), "same relay", "alike").await);
            }
        }
        want.sort();
        let got: Vec<TaskId> = search(&store, None, "relay alike")
            .await
            .into_iter()
            .map(|h| h.task)
            .collect();
        assert_eq!(got, want);
        // The database's own id order is the same.
        let ordered = server
            .sql("SELECT VALUE [record::id(id)[0], record::id(id)[1]] FROM task ORDER BY id;")
            .await
            .unwrap()
            .swap_remove(0);
        let ordered: Vec<(String, u32)> = serde_json::from_value(ordered).unwrap();
        let ordered: Vec<String> = ordered.iter().map(|(p, n)| format!("{p}-{n}")).collect();
        assert_eq!(
            ordered,
            want.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
    });
}

#[test]
fn a_tasks_notes_count_once_by_their_best_and_the_limit_applies_after_the_ranking() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = project(&store, "uwb").await;
        let one_note = task(&store, &uwb, "first", "").await;
        let two_notes = task(&store, &uwb, "second", "").await;
        note(&server, &one_note, "the outage").await;
        note(&server, &two_notes, "the outage").await;
        note(&server, &two_notes, "the outage").await;
        for n in 0..6 {
            task(&store, &uwb, &format!("filler {n}"), "").await;
        }
        // Summed, the second task's two notes would rank it first; counted once, they tie.
        assert_eq!(
            search(&store, None, "outage").await,
            [hit(&one_note, &[Notes]), hit(&two_notes, &[Notes])]
        );

        // The best match has the highest id: a limit of one still answers it.
        let best = task(&store, &uwb, "outage", "outage outage").await;
        let text = SearchText::new("outage").unwrap();
        let first = store.search(None, &text, NonZeroU32::MIN).await.unwrap();
        assert_eq!(first, [hit(&best, &[InTitle, Body])]);
        let two = store
            .search(None, &text, NonZeroU32::new(2).unwrap())
            .await
            .unwrap();
        assert_eq!(two[0], first[0]);
        assert_eq!(two[1], hit(&one_note, &[Notes]));
    });
}

/// The words the random corpus is made of: some that the analyzer stems, splits or drops.
const VOCABULARY: [&str; 12] = [
    "relay",
    "relays",
    "outage",
    "restart",
    "restarting",
    "p0-2",
    "p0",
    "2",
    "-",
    "fail?",
    "fail",
    "\u{2014}",
];
/// Words both analyzers, SurrealDB's and the in-memory store's, read alike.
const PLAIN: [&str; 6] = ["relay", "outage", "restart", "radio", "power", "link"];

/// A random task: its title, body and notes, each some words of `vocabulary`.
#[derive(Debug, Clone)]
struct Text {
    title: Vec<usize>,
    body: Vec<usize>,
    notes: Vec<Vec<usize>>,
}

fn corpus(words: usize) -> impl Strategy<Value = (Vec<Text>, Vec<Vec<usize>>)> {
    let field = move |most: usize| prop::collection::vec(0..words, 0..most);
    let text = (field(4), field(8), prop::collection::vec(field(5), 0..3))
        .prop_map(|(title, body, notes)| Text { title, body, notes });
    (
        prop::collection::vec(text, 6..14),
        prop::collection::vec(prop::collection::vec(0..words, 1..4), 8),
    )
}

fn sentence(words: &[usize], vocabulary: &[&str]) -> String {
    words
        .iter()
        .map(|w| vocabulary[*w])
        .collect::<Vec<_>>()
        .join(" ")
}

/// One field's score for `word` in each task it matches, as root asks `table` for it.
async fn field_scores(
    server: &ScratchServer,
    table: &str,
    task: &str,
    field: &str,
    word: &str,
) -> Vec<(String, f64)> {
    let query = format!(
        "SELECT <string> {task} AS task, search::score(1) AS score FROM {table} \
         WHERE {field} @1@ {};",
        Value::from(word)
    );
    server
        .sql(&query)
        .await
        .unwrap()
        .swap_remove(0)
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["task"].as_str().unwrap().to_owned(),
                row["score"].as_f64().unwrap(),
            )
        })
        .collect()
}

/// Over random corpora and queries (fixed seed): a task is a hit exactly when every word's
/// terms are all among one field's terms, for each word some field, by `search::analyze`, which
/// the index doesn't take part in; each hit names exactly the fields that hold one of the
/// words; and the hits come by the summed scores, each word's title, body and best note, then
/// by id, cut at the limit.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one property and the oracle it is checked against, step by step"
)]
fn random_searches_match_and_rank_as_the_rule_says() {
    run(|| async {
        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x5_6003),
            ..Config::default()
        });
        let strategy = corpus(VOCABULARY.len());
        let mut hits_seen = 0;
        let mut split_over_fields = 0;
        for case in 0..6 {
            let (texts, queries) = strategy.new_tree(&mut runner).unwrap().current();
            let Some((server, store)) = setup().await else {
                return;
            };
            let uwb = project(&store, "uwb").await;
            let mut tasks = Vec::new();
            for (n, text) in texts.iter().enumerate() {
                let title = format!("t{n} {}", sentence(&text.title, &VOCABULARY));
                let body = sentence(&text.body, &VOCABULARY);
                let id = task(&store, &uwb, &title, &body).await;
                let mut fields = vec![(InTitle, title), (Body, body)];
                for words in &text.notes {
                    let body = sentence(words, &VOCABULARY);
                    note(&server, &id, &body).await;
                    fields.push((Notes, body));
                }
                tasks.push((id, fields));
            }
            let vocabulary: Vec<String> = VOCABULARY.map(str::to_owned).to_vec();
            let word_terms = analyze(&server, &vocabulary).await;
            let all_fields: Vec<String> = tasks
                .iter()
                .flat_map(|(_, fields)| fields.iter().map(|(_, text)| text.clone()))
                .collect();
            let mut field_terms = analyze(&server, &all_fields).await.into_iter();
            let terms: Vec<Vec<(SearchField, Vec<String>)>> = tasks
                .iter()
                .map(|(_, fields)| {
                    fields
                        .iter()
                        .map(|(field, _)| (*field, field_terms.next().unwrap()))
                        .collect()
                })
                .collect();

            for query in &queries {
                let text = sentence(query, &VOCABULARY);
                let Ok(search_text) = SearchText::new(text.as_str()) else {
                    continue;
                };
                // The store's words: each word's terms with a letter or digit, a word with none
                // dropped, each analysis once; the store asks for the word without its
                // punctuation.
                let mut words: BTreeMap<Vec<String>, String> = BTreeMap::new();
                for w in query {
                    let mut t: Vec<String> = word_terms[*w]
                        .iter()
                        .filter(|t| t.chars().any(char::is_alphanumeric))
                        .cloned()
                        .collect();
                    t.sort();
                    if !t.is_empty() {
                        let asked = VOCABULARY[*w].replace(|c: char| !c.is_alphanumeric(), " ");
                        words.entry(t).or_insert(asked);
                    }
                }
                // Which tasks match, and where, by the analyzer alone.
                let mut want: BTreeMap<TaskId, BTreeSet<SearchField>> = BTreeMap::new();
                for ((id, _), fields) in tasks.iter().zip(&terms) {
                    let mut matched = BTreeSet::new();
                    let every = words.keys().all(|word| {
                        let holding: Vec<SearchField> = fields
                            .iter()
                            .filter(|(_, held)| word.iter().all(|t| held.contains(t)))
                            .map(|(field, _)| *field)
                            .collect();
                        matched.extend(holding.iter().copied());
                        !holding.is_empty()
                    });
                    if every {
                        split_over_fields += u32::from(matched.len() > 1);
                        want.insert(id.clone(), matched);
                    }
                }
                // Their scores, from each field's own query.
                let mut scores: BTreeMap<String, f64> = BTreeMap::new();
                for word in words.values() {
                    let title = field_scores(&server, "task", "id", "title", word).await;
                    let body = field_scores(&server, "task", "id", "body", word).await;
                    let mut best: BTreeMap<String, f64> = BTreeMap::new();
                    for (task, score) in field_scores(&server, "note", "task", "body", word).await {
                        let held = best.entry(task).or_insert(score);
                        *held = held.max(score);
                    }
                    for (task, score) in title.into_iter().chain(body).chain(best) {
                        assert!(score > 0.0, "{word}: {task} {score}");
                        *scores.entry(task).or_default() += score;
                    }
                }
                let of = |id: &TaskId| scores[&format!("task:['{}', {}]", id.project, id.number)];

                let got = store
                    .search(None, &search_text, NonZeroU32::MAX)
                    .await
                    .unwrap();
                assert_eq!(by_task(&got), want, "case {case}, {text:?}: {texts:?}");
                for pair in got.windows(2) {
                    let (a, b) = (&pair[0].task, &pair[1].task);
                    // The sums differ only by the order of the same additions.
                    let tie = (of(a) - of(b)).abs() < 1e-9;
                    assert!(
                        (tie && a < b) || (!tie && of(a) > of(b)),
                        "case {case}, {text:?}: {a} ({}) before {b} ({})",
                        of(a),
                        of(b)
                    );
                }
                let limit = NonZeroU32::new(3).unwrap();
                let top = store.search(None, &search_text, limit).await.unwrap();
                assert_eq!(top, got[..got.len().min(3)], "case {case}, {text:?}");
                hits_seen += got.len();
            }
        }
        assert!(hits_seen > 50, "the queries found things: {hits_seen}");
        assert!(
            split_over_fields > 5,
            "and across fields: {split_over_fields}"
        );
    });
}

/// Over random corpora of plain words (fixed seed), the store and `MemStore` find the same
/// tasks, matched in the same fields (docs: a test against `MemStore` relies on no more).
#[test]
fn plain_words_find_what_the_in_memory_store_finds() {
    run(|| async {
        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x5_6004),
            ..Config::default()
        });
        let strategy = corpus(PLAIN.len());
        let mut hits_seen = 0;
        for case in 0..4 {
            let (texts, queries) = strategy.new_tree(&mut runner).unwrap().current();
            let Some((server, store)) = setup().await else {
                return;
            };
            let mem = MemStore::new(MemClock::new(Timestamp::now()));
            let keys = [project(&store, "uwb").await, project(&store, "web").await];
            for key in &keys {
                project(&mem, key.as_str()).await;
            }
            for (n, text) in texts.iter().enumerate() {
                let key = &keys[n % 2];
                let title = format!("t{n} {}", sentence(&text.title, &PLAIN));
                let body = sentence(&text.body, &PLAIN);
                let id = task(&store, key, &title, &body).await;
                assert_eq!(task(&mem, key, &title, &body).await, id);
                for words in &text.notes {
                    let body = sentence(words, &PLAIN);
                    note(&server, &id, &body).await;
                    let _ = fresh(
                        mem.add_note(&ctx(), &id, NoteKind::Progress, body, None, &response)
                            .await
                            .unwrap(),
                    );
                }
            }
            for query in &queries {
                let text = sentence(query, &PLAIN);
                for project in [None, Some(&keys[0]), Some(&keys[1])] {
                    let got = by_task(&search(&store, project, &text).await);
                    let want = by_task(&search(&mem, project, &text).await);
                    assert_eq!(got, want, "case {case}, {project:?}, {text:?}");
                    hits_seen += got.len();
                }
            }
        }
        assert!(hits_seen > 20, "{hits_seen}");
    });
}

/// About `bytes` bytes of plain text with stopwords and punctuation, `word` at its start, and
/// `quokka` at its end, far past what search indexes.
fn long_text(bytes: usize, word: &str) -> String {
    const LINE: &str = "The relay fails in the reaper, and the outage is over. ";
    let rest = LINE.repeat(bytes / LINE.len());
    format!("{word} {rest}quokka.")
}

/// Bodies and notes over 1 MiB, up to the request limit of 4 MiB: two tasks created with them,
/// a third edited to one, a note on two of them. Their ids.
async fn write_long_text<S: Store>(store: &S, key: &ProjectKey) -> [TaskId; 3] {
    const MIB: usize = 1 << 20;
    let one = task(store, key, "one", &long_text(MIB + MIB / 2, "zebra")).await;
    let two = task(store, key, "two", &long_text(4 * MIB - 1024, "yak")).await;
    let three = task(store, key, "three", "short").await;
    let patch = TaskPatch {
        body: Some(long_text(MIB + MIB / 2, "walrus")),
        ..TaskPatch::default()
    };
    let _ = fresh(
        store
            .edit_task(&ctx(), &three, patch, EditGuard::RespectClaim, &response)
            .await
            .unwrap(),
    );
    for (id, text) in [
        (&three, long_text(MIB + MIB / 2, "otter")),
        (&one, long_text(4 * MIB - 1024, "lynx")),
    ] {
        let _ = fresh(
            store
                .add_note(&ctx(), id, NoteKind::Progress, text, None, &response)
                .await
                .unwrap(),
        );
    }
    [one, two, three]
}

/// A body or a note over 1 MiB is stored, on SurrealDB 4.0.1 as in `MemStore`, up to the
/// request limit of 4 MiB (GitHub #429), and found by the words in its first
/// `INDEXED_CHARS` characters only (GitHub #659).
#[test]
fn bodies_and_notes_over_1_mib_are_stored_and_found() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = store_on(&server).await;
        let mem = MemStore::new(MemClock::new(Timestamp::now()));
        let key = project(&store, "uwb").await;
        project(&mem, "uwb").await;
        let ids = write_long_text(&store, &key).await;
        assert_eq!(write_long_text(&mem, &key).await, ids);
        let [one, two, three] = ids;
        let both = |id: &TaskId| hit(id, &[Body, Notes]);
        for (text, want) in [
            ("zebra", vec![hit(&one, &[Body])]),
            ("yak", vec![hit(&two, &[Body])]),
            ("walrus", vec![hit(&three, &[Body])]),
            ("otter", vec![hit(&three, &[Notes])]),
            ("lynx", vec![hit(&one, &[Notes])]),
            ("the reaper zebra lynx", vec![both(&one)]),
            (
                "relay outage",
                vec![both(&one), hit(&two, &[Body]), both(&three)],
            ),
            ("quokka", vec![]),
        ] {
            let want = by_task(&want);
            assert_eq!(
                by_task(&search(&store, Some(&key), text).await),
                want,
                "{text}"
            );
            assert_eq!(
                by_task(&search(&mem, Some(&key), text).await),
                want,
                "{text}"
            );
        }
    });
}

/// `head`, about `bytes` bytes of base64-like text at random from `seed`, and `tail`: the dense
/// text whose indexing took longest (GitHub #659).
fn dense(seed: u64, bytes: usize, head: &str, tail: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut random = fastrand::Rng::with_seed(seed);
    let body: String = (0..bytes)
        .map(|_| char::from(ALPHABET[random.usize(..ALPHABET.len())]))
        .collect();
    format!("{head} {body} {tail}")
}

/// The attempts [`inside_the_deadline`] gives a write.
const ATTEMPTS: u64 = 5;

/// The first attempt at `write` that ends inside its store's deadline, and its number: a starved
/// runner can hold up one attempt with nothing wrong, and a write far too slow for the deadline
/// is too slow in every one. An attempt past the deadline may have committed, so `write` sends
/// other text each time, and no attempt finds its own already written.
async fn inside_the_deadline<T: Debug>(
    mut write: impl AsyncFnMut(u64) -> StoreResult<Written<T>>,
) -> u64 {
    for attempt in 1..=ATTEMPTS {
        match write(attempt).await {
            Ok(written) => {
                let _ = fresh(written);
                return attempt;
            }
            Err(StoreError::Unavailable(e)) if e.is::<TransactionTimedOut>() => {
                eprintln!("attempt {attempt}: {e}");
            }
            Err(e) => panic!("{e:?}"),
        }
    }
    panic!("no attempt of {ATTEMPTS} ended inside the deadline");
}

/// A dense body of 3 MiB replaced by a similar one, and a note as long, finish inside the
/// store's default deadline of 2 s, which the replace passed 4 times of 4 on an idle machine
/// while all of the text was indexed (GitHub #659). The words at their starts are found, by the
/// store's search and by the index built from the store's text; the words at their ends and the
/// replaced body's words aren't; the text is stored whole. On the memory engine: the time under
/// test is the indexing's, and a loaded disk can hold a write of this size by itself.
#[test]
fn a_large_dense_body_is_replaced_inside_the_default_deadline() {
    run(|| async {
        const BYTES: usize = 3 << 20;
        let Some((server, store)) = setup_on(Storage::Memory).await else {
            return;
        };
        // The two writes under test, with production's deadline, not a test's.
        let options = ConnectOptions {
            transaction_timeout: TRANSACTION_TIMEOUT,
            ..as_user(&server, server.musterd().unwrap())
        };
        let bounded = SurrealStore::open(options).await.unwrap();
        let key = project(&store, "uwb").await;
        let first = dense(1, BYTES, "zebra", "quokka");
        let id = task(&store, &key, "dense", &first).await;
        let second = |attempt| dense(10 + attempt, BYTES, "walrus", "numbat");
        let replaced = inside_the_deadline(async |attempt| {
            let patch = TaskPatch {
                body: Some(second(attempt)),
                ..TaskPatch::default()
            };
            bounded
                .edit_task(&ctx(), &id, patch, EditGuard::RespectClaim, &response)
                .await
        })
        .await;
        let _ = inside_the_deadline(async |attempt| {
            let note = dense(20 + attempt, BYTES, "otter", "tapir");
            bounded
                .add_note(&ctx(), &id, NoteKind::Progress, note, None, &response)
                .await
        })
        .await;
        assert_eq!(store.task(&id).await.unwrap().body, second(replaced));
        let dir = tempfile::tempdir().unwrap();
        let index = index_of(&store, dir.path()).await;
        for (word, matched) in [
            ("walrus", Some(Body)),
            ("otter", Some(Notes)),
            ("zebra", None),
            ("quokka", None),
            ("numbat", None),
            ("tapir", None),
        ] {
            let want = by_task(
                &matched
                    .map(|field| hit(&id, &[field]))
                    .into_iter()
                    .collect::<Vec<_>>(),
            );
            assert_eq!(
                by_task(&search(&store, Some(&key), word).await),
                want,
                "{word}"
            );
            let text = SearchText::new(word).unwrap();
            let found = index
                .search(None, &text, NonZeroU32::MAX)
                .unwrap()
                .into_iter()
                .map(|h| (h.task, h.matched))
                .collect::<BTreeMap<_, _>>();
            assert_eq!(found, want, "{word}, the index");
        }
    });
}

/// `0014_search_index_cap` builds `task_body` and `note_text` again over the rows written
/// before it, so a long text written at schema 13, indexed whole, is found afterwards by its
/// first `INDEXED_CHARS` characters only, as one written since is. The run is a second one,
/// after a first that stopped once its first request had applied, and the whole file then runs
/// once more.
#[test]
fn migration_0014_cuts_the_indexes_of_rows_written_before_it_even_on_a_second_run() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let before = migrate::migrate_with(&admin, &MIGRATIONS[..13], MigrateOptions::default())
            .await
            .unwrap();
        assert_eq!(before.after, SchemaVersion(13));
        let body = long_text(100_000, "zebra");
        let note = long_text(100_000, "otter");
        server
            .sql(&format!(
                "CREATE project:`p` SET name = 'p';
                 CREATE task CONTENT {{ id: ['p', 1], project: project:`p`, title: 'long',
                     body: '{body}' }};
                 CREATE note CONTENT {{ task: task:['p', 1], author: 'mac:w-build-3',
                     kind: 'progress', body: '{note}', created_at: time::now(), task_rev: 2,
                     task_seq: 0 }};"
            ))
            .await
            .unwrap();
        // The counts of the rows each index finds: the body's and the note's words at their
        // starts, and the word at both their ends.
        let found = async || -> Vec<usize> {
            server
                .sql(
                    "SELECT VALUE search::score(1) FROM task WHERE body @1@ 'zebra';
                     SELECT VALUE search::score(1) FROM note WHERE body @1@ 'otter';
                     SELECT VALUE search::score(1) FROM task WHERE body @1@ 'quokka';
                     SELECT VALUE search::score(1) FROM note WHERE body @1@ 'quokka';",
                )
                .await
                .unwrap()
                .iter()
                .map(|rows| rows.as_array().unwrap().len())
                .collect()
        };
        assert_eq!(found().await, [1, 1, 1, 1]);

        let file = &MIGRATIONS[13];
        let first = file.requests()[0];
        assert!(
            first.contains("DEFINE INDEX OVERWRITE task_body"),
            "{first}"
        );
        let _ = server.sql(first).await.unwrap();
        let to_0014 = &MIGRATIONS[..14];
        let report = migrate::migrate_with(&admin, to_0014, MigrateOptions::default())
            .await
            .unwrap();
        assert_eq!(report.before, Some(SchemaVersion(13)));
        assert_eq!(report.applied, [SchemaVersion(14)]);
        assert_eq!(found().await, [1, 1, 0, 0]);

        // The whole file once more, through the runner, which waits for the builds.
        let _ = server.sql("DELETE schema_migration:14;").await.unwrap();
        let again = migrate::migrate_with(&admin, to_0014, MigrateOptions::default())
            .await
            .unwrap();
        assert_eq!(again.applied, [SchemaVersion(14)]);
        assert_eq!(found().await, [1, 1, 0, 0]);
        // And musterd's store, which checks the schema, opens on it and searches it, with the
        // migrations since.
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = store_on(&server).await;
        let key: ProjectKey = "p".parse().unwrap();
        assert_eq!(search(&store, Some(&key), "zebra otter").await.len(), 1);
        assert_eq!(search(&store, Some(&key), "quokka").await, []);
    });
}

/// The `relay`, `outage` and `relay` scores of tasks 1 and 2's title, body and note, as root
/// reads them through the three full-text indexes.
async fn scores_by_task(server: &ScratchServer) -> [BTreeMap<i64, f64>; 3] {
    let replies = server
        .sql(
            "SELECT VALUE [record::id(id)[1], search::score(1)] FROM task WHERE title @1@ 'relay';
             SELECT VALUE [record::id(id)[1], search::score(1)] FROM task WHERE body @1@ 'outage';
             SELECT VALUE [record::id(task)[1], search::score(1)] FROM note WHERE body @1@ 'relay';",
        )
        .await
        .unwrap();
    let scores: Vec<BTreeMap<i64, f64>> = replies
        .into_iter()
        .map(|reply| {
            serde_json::from_value::<Vec<(i64, f64)>>(reply)
                .unwrap()
                .into_iter()
                .collect()
        })
        .collect();
    scores.try_into().unwrap()
}

/// `0009_stopwords` builds `task_title`, `task_body` and `note_text` again over the rows written
/// before it: redefining the analyzer alone would leave those rows' stopword and punctuation
/// terms in the indexes, counted in each field's length. So after it, a field of `relay` and
/// one of `The relay?! It is in the ...` score alike for `relay`, as they didn't at schema 8.
/// The run is a second one, after a first that stopped once its first request had applied
/// (`task_title` built again, nothing recorded), as a crash or a killed `migrate` leaves it.
#[test]
fn migration_0009_builds_the_indexes_again_over_rows_written_before_it_even_on_a_second_run() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let before = migrate::migrate_with(&admin, &MIGRATIONS[..8], MigrateOptions::default())
            .await
            .unwrap();
        assert_eq!(before.after, SchemaVersion(8));
        server
            .sql(
                "CREATE project:`p` SET name = 'p';
                 CREATE task CONTENT { id: ['p', 1], project: project:`p`, title: 'relay',
                     body: 'outage' };
                 CREATE task CONTENT { id: ['p', 2], project: project:`p`,
                     title: 'The relay?! It is in the', body: 'Then the outage, as it is.' };
                 CREATE note CONTENT { task: task:['p', 1], author: 'mac:w-build-3',
                     kind: 'progress', body: 'relay', created_at: time::now(), task_rev: 2,
                     task_seq: 0 };
                 CREATE note CONTENT { task: task:['p', 2], author: 'mac:w-build-3',
                     kind: 'progress', body: 'It is the relay, not that...',
                     created_at: time::now(), task_rev: 2, task_seq: 0 };",
            )
            .await
            .unwrap();
        // At schema 8 the second task's stopwords and punctuation are terms of its fields.
        for (field, scores) in scores_by_task(&server).await.iter().enumerate() {
            assert_eq!(scores.len(), 2, "field {field}: {scores:?}");
            assert!(scores[&1] > scores[&2], "field {field}: {scores:?}");
        }

        // A first run that stopped after its first request: nothing recorded.
        let first = MIGRATIONS[8].requests()[0];
        assert!(
            first.contains("DEFINE INDEX OVERWRITE task_title"),
            "{first}"
        );
        let _ = server.sql(first).await.unwrap();
        let report = migrate::migrate_with(&admin, &MIGRATIONS[..9], MigrateOptions::default())
            .await
            .unwrap();
        assert_eq!(report.before, Some(SchemaVersion(8)));
        assert_eq!(report.applied, [SchemaVersion(9)]);

        let after_0009 = scores_by_task(&server).await;
        for (field, scores) in after_0009.iter().enumerate() {
            assert_eq!(scores.len(), 2, "field {field}: {scores:?}");
            assert_eq!(scores[&1], scores[&2], "field {field}: {scores:?}");
        }
        // Of the migrations after it, only 0014 rebuilds indexes (the body's and the
        // notes'), and these rows read as they did.
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(
            report.applied,
            [10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23].map(SchemaVersion)
        );
        assert_eq!(scores_by_task(&server).await, after_0009);
        // And musterd's store, which checks the schema, opens on it and searches it.
        let store = store_on(&server).await;
        let key: ProjectKey = "p".parse().unwrap();
        assert_eq!(
            by_task(&search(&store, Some(&key), "the relay, in the outage").await).len(),
            2
        );
    });
}

// ---------------------------------------------------------------------------------------------
// Cost
// ---------------------------------------------------------------------------------------------

/// Tasks per project, N4's scale.
const PER_PROJECT: u32 = 10_000;
/// Tasks a root request loads: small enough that no request outlasts root's 30-second bound on a
/// loaded machine as the indexes grow (500 did, at N4's scale).
const BATCH: usize = 100;
/// Projects loaded unless `MUSTER_SEARCH_SCALE_PROJECTS` says otherwise (50 is N4's).
const PROJECTS: u32 = 2;

/// Loads `projects` projects of [`PER_PROJECT`] tasks, with a note on every other task, as
/// root, [`BATCH`] at a time: a few words each from a vocabulary of 2,000, `relay` in every body, `radio`
/// in every tenth title and `needle` in one task a thousand.
async fn load(server: &ScratchServer, projects: u32) {
    let mut random = fastrand::Rng::with_seed(0x5_6005);
    let mut words = |n: usize| {
        let mut text = String::new();
        for _ in 0..n {
            write!(text, "w{} ", random.u32(0..2000)).unwrap();
        }
        text
    };
    for p in 0..projects {
        server
            .sql(&format!(
                "CREATE project:p{p} SET name = 'p{p}', next_number = {};",
                PER_PROJECT + 1
            ))
            .await
            .unwrap();
        for first in (1..=PER_PROJECT).step_by(BATCH) {
            let mut tasks = Vec::new();
            let mut notes = Vec::new();
            for n in first..first + u32::try_from(BATCH).unwrap() {
                let radio = if n % 10 == 0 { "radio" } else { "" };
                let needle = if n % 1000 == 0 { "needle" } else { "" };
                tasks.push(format!(
                    "{{ id: ['p{p}', {n}], project: project:p{p}, title: '{}{radio}', \
                     body: '{}relay {needle}' }}",
                    words(5),
                    words(40)
                ));
                if n % 2 == 0 {
                    notes.push(format!(
                        "{{ task: task:['p{p}', {n}], author: 'mac:w-build-3', \
                         kind: 'progress', body: '{}relay', created_at: time::now(), \
                         task_rev: 2, task_seq: 0 }}",
                        words(20)
                    ));
                }
            }
            let last = first + u32::try_from(BATCH).unwrap() - 1;
            let range = format!("task:['p{p}', {first}]..=['p{p}', {last}]");
            let insert = |table: &str, rows: &[String]| {
                format!("INSERT INTO {table} [{}] RETURN NONE;", rows.join(", "))
            };
            send_once(
                server,
                &insert("task", &tasks),
                &format!("SELECT VALUE count() FROM {range} GROUP ALL;"),
            )
            .await;
            send_once(
                server,
                &insert("note", &notes),
                &format!(
                    "SELECT VALUE count() FROM note WHERE task >= task:['p{p}', {first}] \
                     AND task <= task:['p{p}', {last}] GROUP ALL;"
                ),
            )
            .await;
        }
    }
}

/// Sends one statement, which commits whole or not at all. A request that outlasts root's
/// 30-second bound, as on a loaded machine, may have committed or not: `probe` (a count, `0`
/// before the statement ran) says which, and the statement is sent again only if it didn't.
async fn send_once(server: &ScratchServer, statement: &str, probe: &str) {
    for _ in 0..10 {
        if server.sql(statement).await.is_ok() {
            return;
        }
        let landed = loop {
            if let Ok(found) = server.sql(probe).await {
                break found[0].as_array().is_some_and(|counts| !counts.is_empty());
            }
        };
        if landed {
            return;
        }
    }
    panic!(
        "not loaded after 10 tries: {}",
        &statement[..80.min(statement.len())]
    );
}

/// What a search costs within one project of 10,000 tasks and across all of them
/// (docs/data-model.md: the cost grows with the most common word's hits). It prints each
/// query's times and whether they fit the store call's 2-second bound, which it lifts for
/// itself, and asserts the answers. `MUSTER_SEARCH_SCALE_PROJECTS=50` runs N4's scale
/// (nightly).
#[test]
fn search_cost_within_a_project_and_across_all() {
    run(|| async {
        let projects: u32 = std::env::var("MUSTER_SEARCH_SCALE_PROJECTS")
            .ok()
            .map_or(PROJECTS, |n| n.parse().expect("a number of projects"));
        let Some((server, _)) = setup().await else {
            return;
        };
        let started = Instant::now();
        load(&server, projects).await;
        eprintln!(
            "loaded {projects} x {PER_PROJECT} tasks in {:?}",
            started.elapsed()
        );
        let options = ConnectOptions {
            transaction_timeout: Duration::from_secs(300),
            ..as_user(&server, server.musterd().unwrap())
        };
        let store = SurrealStore::open(options).await.unwrap();
        let p0: ProjectKey = "p0".parse().unwrap();
        let all = projects * PER_PROJECT;
        let limit = NonZeroU32::new(20).unwrap();
        // The query, and how many tasks it matches in one project.
        let queries = [
            ("needle", PER_PROJECT / 1000),
            ("radio", PER_PROJECT / 10),
            ("relay", PER_PROJECT),
            ("relay radio", PER_PROJECT / 10),
            ("relay radio needle", PER_PROJECT / 1000),
        ];
        for (text, in_one) in queries {
            for (scope, project, matches) in [
                ("one project", Some(&p0), in_one),
                ("all", None, in_one * projects),
            ] {
                let search_text = SearchText::new(text).unwrap();
                let mut times = Vec::new();
                for _ in 0..3 {
                    let started = Instant::now();
                    let top = store.search(project, &search_text, limit).await.unwrap();
                    times.push(started.elapsed());
                    assert_eq!(
                        top.len(),
                        usize::try_from(matches.min(limit.get())).unwrap(),
                        "{text:?}, {scope}"
                    );
                }
                times.sort();
                let fits = if times[2] < muster_store::TRANSACTION_TIMEOUT {
                    "within 2 s"
                } else {
                    "OVER 2 s"
                };
                eprintln!(
                    "search {text:?} in {scope} ({matches} hits of {all} tasks): \
                     median {:?}, worst {:?}, {fits}",
                    times[1], times[2]
                );
            }
        }
        // Every task matches `relay`, so the whole answer counts them all.
        let text = SearchText::new("relay").unwrap();
        let every = store
            .search(Some(&p0), &text, NonZeroU32::MAX)
            .await
            .unwrap();
        assert_eq!(every.len(), usize::try_from(PER_PROJECT).unwrap());
        assert!(every[0].matched.contains(&Body));
    });
}

// ---------------------------------------------------------------------------------------------
// The tantivy index (`muster-search`, GitHub #455)
// ---------------------------------------------------------------------------------------------

/// Words where the two analyzers could differ: letters next to digits (`p0`, `IPv6`, `the1`),
/// stopwords alone, inside words and in any case, case folding (`ſuch`), other scripts, numbers
/// that are no word characters for the regex (`²`), stems, and punctuation.
const INDEX_VOCABULARY: [&str; 24] = [
    "relay",
    "Relays",
    "outage",
    "restarting",
    "p0-2",
    "p0",
    "2",
    "IPv6",
    "ipv",
    "6",
    "the1",
    "The",
    "in",
    "x_the_y",
    "\u{17f}uch",
    "\u{b2}the\u{b2}",
    "caf\u{e9}",
    "CAF\u{c9}",
    "\u{4e2d}\u{6587}",
    "fail?",
    "-",
    "\u{2014}",
    "there's",
    "s",
];

/// The index finds what the store's search finds in SurrealDB, matched in the same fields, in
/// every project and in one: tasks, their notes and the index built from the store's export,
/// over random corpora (fixed seed) of words where the analyzers could differ.
#[test]
fn the_index_finds_what_the_store_finds() {
    run(|| async {
        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x4_5500),
            ..Config::default()
        });
        let strategy = corpus(INDEX_VOCABULARY.len());
        let mut hits_seen = 0;
        let mut queries_run = 0;
        for case in 0..6 {
            let (texts, queries) = strategy.new_tree(&mut runner).unwrap().current();
            let Some((server, store)) = setup().await else {
                return;
            };
            let keys = [project(&store, "uwb").await, project(&store, "web").await];
            for (n, text) in texts.iter().enumerate() {
                let title = format!("t{n} {}", sentence(&text.title, &INDEX_VOCABULARY));
                let body = sentence(&text.body, &INDEX_VOCABULARY);
                let id = task(&store, &keys[n % 2], &title, &body).await;
                for words in &text.notes {
                    note(&server, &id, &sentence(words, &INDEX_VOCABULARY)).await;
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let index = index_of(&store, dir.path()).await;

            for query in &queries {
                let text = sentence(query, &INDEX_VOCABULARY);
                let Ok(search_text) = SearchText::new(text.as_str()) else {
                    continue;
                };
                for project in [None, Some(&keys[0]), Some(&keys[1])] {
                    let want = by_task(&search(&store, project, &text).await);
                    let got: BTreeMap<TaskId, BTreeSet<SearchField>> = index
                        .search(project, &search_text, NonZeroU32::MAX)
                        .unwrap()
                        .into_iter()
                        .map(|h| (h.task, h.matched))
                        .collect();
                    assert_eq!(got, want, "case {case}, {project:?}, {text:?}");
                    hits_seen += got.len();
                    queries_run += 1;
                }
            }
        }
        assert!(queries_run > 100, "{queries_run}");
        assert!(hits_seen > 50, "{hits_seen}");
    });
}

/// The index of every task in `store`, built as `musterd` builds it: each project's pages of
/// text (`Store::index_texts`), a small budget so that a project takes several.
async fn index_of(store: &SurrealStore, dir: &std::path::Path) -> muster_search::SearchIndex {
    let mut build = muster_search::Builder::start(dir).unwrap();
    for project in store.projects().await.unwrap() {
        let mut after = None;
        loop {
            let page = store
                .index_texts(&project.key, after, NonZeroU64::new(64).unwrap())
                .await
                .unwrap();
            let Some(last) = page.last() else {
                break;
            };
            after = Some(last.task.number);
            for text in &page {
                build.add(text).unwrap();
            }
        }
    }
    build.finish(None).unwrap()
}

/// A word whose terms are in two notes of one task (`p0` in one, `2` in the next, a search for
/// `p0-2`): SurrealDB's `note_text` holds each note apart, so the store doesn't find the task;
/// the index holds a task's notes as one field, so it does. The one difference in what matches
/// besides the note cap and the term cut (the audit of #456; docs/search-index.md, "Notes").
#[test]
fn a_word_split_over_two_notes_matches_in_the_index_only() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = project(&store, "uwb").await;
        let split = task(&store, &uwb, "Power", "nothing").await;
        note(&server, &split, "p0 first").await;
        note(&server, &split, "then 2").await;
        let whole = task(&store, &uwb, "Radio", "nothing").await;
        note(&server, &whole, "p0-2").await;
        let dir = tempfile::tempdir().unwrap();
        let index = index_of(&store, dir.path()).await;
        let text = SearchText::new("p0-2").unwrap();
        let found: BTreeMap<TaskId, BTreeSet<SearchField>> = index
            .search(None, &text, NonZeroU32::MAX)
            .unwrap()
            .into_iter()
            .map(|h| (h.task, h.matched))
            .collect();
        assert_eq!(
            by_task(&search(&store, None, "p0-2").await),
            BTreeMap::from([(whole.clone(), BTreeSet::from([Notes]))])
        );
        assert_eq!(
            found,
            BTreeMap::from([
                (split, BTreeSet::from([Notes])),
                (whole, BTreeSet::from([Notes]))
            ])
        );
    });
}
