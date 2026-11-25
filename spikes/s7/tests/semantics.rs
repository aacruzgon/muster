//! The prototypes' matching and order, against `MemStore` and today's store, on S6's
//! fixed-seed corpora (`muster-store/tests/search.rs`, `plain_words_find_what_the_in_memory_store_finds`,
//! seed `0x5_6004`, extended):
//!
//! - **A's matches.** `st @1@ $text` over the combined field `[token, title, body, notes...]`
//!   finds exactly the tasks `MemStore` finds, every word somewhere in the task, across all
//!   projects and within each (by the project's token).
//! - **A's order.** The pushed-down `ORDER BY s DESC, project, number LIMIT 3` is the first three of a
//!   full sort of A's scores by score, then id.
//! - **R's exactness.** The in-memory index ranks exactly as today's store.
//!
//! It starts a scratch `surreal` server of its own (`MUSTER_SURREAL_BIN`), so run it while no
//! S7 server is up. It skips with a message when there is no binary.

use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{IdempotencyKey, NoteKind, Priority, ProjectKey, ProjectName, SearchText, TaskId, TaskKind, Title};
use muster_store::{
    ConnectOptions, Connection, Credentials, NewTask, Password, RequestHash, Store, StoredResponse, SurrealStore,
    WriteContext, Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngSeed, TestRunner};
use serde_json::Value;

const PLAIN: [&str; 6] = ["relay", "outage", "restart", "radio", "power", "link"];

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

fn sentence(words: &[usize]) -> String {
    words.iter().map(|w| PLAIN[*w]).collect::<Vec<_>>().join(" ")
}

fn ctx() -> WriteContext {
    use core::sync::atomic::{AtomicU32, Ordering};
    static KEYS: AtomicU32 = AtomicU32::new(0);
    WriteContext {
        agent: "mac:w-build-3".parse().unwrap(),
        idempotency: IdempotencyKey::new(format!("s7-{}", KEYS.fetch_add(1, Ordering::Relaxed))).unwrap(),
        request_hash: RequestHash([7; 32]),
        now: Timestamp::now(),
    }
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse { status: 201, content_type: "application/json".to_owned(), body: b"{}".to_vec() }
}

fn fresh<T: core::fmt::Debug>(w: Written<T>) -> T {
    match w {
        Written::Fresh(v) => v,
        Written::Replayed(r) => panic!("replayed: {r:?}"),
    }
}

fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
    ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database { username: login.username.clone(), password: Password::new(login.password.clone()) },
    )
}

async fn project<S: Store>(store: &S, key: &str) -> ProjectKey {
    let key: ProjectKey = key.parse().unwrap();
    let name = ProjectName::new(key.as_str()).unwrap();
    let _ = fresh(store.create_project(&ctx(), key.clone(), name, &response).await.unwrap());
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

fn parse_id(v: &Value) -> (String, u32) {
    // Root's HTTP answers give a record id as a string, `task:['uwb', 3]`.
    let s = v.as_str().unwrap();
    let inner = s.trim_start_matches("task:[").trim_end_matches(']');
    let (p, n) = inner.split_once(',').unwrap();
    (p.trim().trim_matches('\'').to_owned(), n.trim().parse().unwrap())
}

fn key(id: &TaskId) -> (String, u32) {
    (id.project.as_str().to_owned(), id.number.get())
}

fn run<F: core::future::Future<Output = ()> + Send + 'static>(f: F) {
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap().block_on(f);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
#[expect(clippy::too_many_lines, reason = "one property, step by step")]
fn combined_index_matches_memstore_and_memindex_ranks_exactly() {
    run(async {
        let mut runner = TestRunner::new(Config { rng_seed: RngSeed::Fixed(0x5_6004), ..Config::default() });
        let strategy = corpus(PLAIN.len());
        let mut hits_seen = 0;
        let mut ordered_checked = 0;
        for case in 0..6 {
            let (texts, queries) = strategy.new_tree(&mut runner).unwrap().current();
            let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
                return;
            };
            let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap())).await.unwrap();
            muster_store::migrate::migrate(&admin).await.unwrap();
            server.sql(&format!("USE NS {NAMESPACE}; USE DB {DATABASE}; {}", s7::load::EXTRA_SCHEMA)).await.unwrap();
            let store = SurrealStore::open(as_user(&server, server.musterd().unwrap())).await.unwrap();
            let mem = MemStore::new(MemClock::new(Timestamp::now()));
            let keys = [project(&store, "uwb").await, project(&store, "web").await];
            for k in &keys {
                project(&mem, k.as_str()).await;
            }
            let mut docs = Vec::new();
            for (n, text) in texts.iter().enumerate() {
                let k = &keys[n % 2];
                let title = format!("t{n} {}", sentence(&text.title));
                let body = sentence(&text.body);
                let id = task(&store, k, &title, &body).await;
                assert_eq!(task(&mem, k, &title, &body).await, id);
                let mut notes = Vec::new();
                for (i, words) in text.notes.iter().enumerate() {
                    let body = sentence(words);
                    server
                        .sql(&format!(
                            "USE NS {NAMESPACE}; USE DB {DATABASE}; CREATE note CONTENT {{ task: {}, \
                             author: 'mac:w-build-3', kind: 'progress', body: {}, created_at: time::now(), \
                             task_rev: {}, task_seq: 0 }};",
                            rid(&id),
                            Value::from(body.clone()),
                            100 + i
                        ))
                        .await
                        .unwrap();
                    let _ = fresh(mem.add_note(&ctx(), &id, NoteKind::Progress, body.clone(), &response).await.unwrap());
                    notes.push(body);
                }
                let doc = s7::corpus::Doc { p: id.project.as_str().to_owned(), n: id.number.get(), title, body, notes };
                // A's write: the combined fields, from Rust.
                let (st, t2) = s7::load::combined(&doc);
                server
                    .sql(&format!(
                        "USE NS {NAMESPACE}; USE DB {DATABASE}; UPDATE {} SET number = {}, st = {}, st_b3 = {}, st_t2 = {};",
                        rid(&id),
                        id.number.get(),
                        Value::from(st.clone()),
                        Value::from(st),
                        Value::from(t2)
                    ))
                    .await
                    .unwrap();
                docs.push(doc);
            }
            // Let the indexes compact, so the pushed-down path is the one checked.
            tokio::time::sleep(core::time::Duration::from_secs(12)).await;
            let an = s7::text::Analyzer::default();
            let idx = s7::memindex::MemIndex::build(&docs);
            for q in &queries {
                let text = sentence(q);
                let st = SearchText::new(text.as_str()).unwrap();
                // The words as the prototypes ask them: each once.
                let mut words: BTreeMap<String, String> = BTreeMap::new();
                for w in text.split_whitespace() {
                    words.entry(an.stem(w)).or_insert_with(|| w.to_owned());
                }
                let words: Vec<String> = words.into_values().collect();
                for scope in [None, Some(&keys[0]), Some(&keys[1])] {
                    let want: BTreeSet<(String, u32)> = mem
                        .search(scope, &st, NonZeroU32::MAX)
                        .await
                        .unwrap()
                        .iter()
                        .map(|h| key(&h.task))
                        .collect();
                    let exact: Vec<(String, u32)> = store
                        .search(scope, &st, NonZeroU32::MAX)
                        .await
                        .unwrap()
                        .iter()
                        .map(|h| key(&h.task))
                        .collect();
                    let asked = match scope {
                        Some(p) => format!("{} {}", s7::corpus::project_token(p.as_str()), words.join(" ")),
                        None => words.join(" "),
                    };
                    let all = server
                        .sql(&format!(
                            "USE NS {NAMESPACE}; USE DB {DATABASE}; \
                             SELECT <string> id AS id, search::score(1) AS s FROM task WHERE st @1@ {};",
                            Value::from(asked.clone())
                        ))
                        .await
                        .unwrap();
                    let rows = all.last().unwrap().as_array().unwrap();
                    let mut scored: Vec<((String, u32), f64)> =
                        rows.iter().map(|r| (parse_id(&r["id"]), r["s"].as_f64().unwrap())).collect();
                    let got: BTreeSet<(String, u32)> = scored.iter().map(|(id, _)| id.clone()).collect();
                    assert_eq!(got, want, "case {case}, {scope:?}, {text:?}: A's matches");
                    hits_seen += got.len();
                    // A's pushed-down order against a full sort.
                    scored.sort_by(|(ia, a), (ib, b)| b.total_cmp(a).then_with(|| ia.cmp(ib)));
                    let top = server
                        .sql(&format!(
                            "USE NS {NAMESPACE}; USE DB {DATABASE}; \
                             SELECT <string> id AS id, search::score(1) AS s FROM task WHERE st @1@ {} \
                             ORDER BY s DESC, project, number LIMIT 3;",
                            Value::from(asked)
                        ))
                        .await
                        .unwrap();
                    let top: Vec<(String, u32)> =
                        top.last().unwrap().as_array().unwrap().iter().map(|r| parse_id(&r["id"])).collect();
                    let first3: Vec<(String, u32)> = scored.iter().take(3).map(|(id, _)| id.clone()).collect();
                    assert_eq!(top, first3, "case {case}, {scope:?}, {text:?}: A's top 3");
                    ordered_checked += 1;
                    // R: today's exact ranking, in memory.
                    let r: Vec<(String, u32)> = idx
                        .search(&an, &words, scope.map(ProjectKey::as_str), usize::MAX)
                        .into_iter()
                        .map(|(id, _)| id)
                        .collect();
                    assert_eq!(r, exact, "case {case}, {scope:?}, {text:?}: R against today's store");
                }
            }
        }
        assert!(hits_seen > 20, "{hits_seen}");
        assert!(ordered_checked > 50, "{ordered_checked}");
    });
}
