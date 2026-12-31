//! S3's writes against a real `surreal start` (4.0.1), T1's `ScratchServer` on `surrealkv:`,
//! provisioned as production is: `create_task`, `edit_task`, `link` and `unlink`, each
//! documented behaviour and error, the P0.1 store tests docs/testing.md gives S3 (ids are
//! integers only, ids are never reused, the counter is one query), and a fixed-seed property
//! test of the cycle check.
//!
//! The store signs in as `musterd`, which makes the projects through `create_project`; root,
//! through `ScratchServer::sql`, seeds what S3 has no method for (claims and closures, until S4
//! and S5) and reads what landed, since the reads are S2's.
//!
//! Each test skips, with a message, when there is no `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#[path = "support/answered.rs"]
mod answered;
#[path = "support/runtime.rs"]
mod runtime;

use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::{BTreeMap, BTreeSet};

use answered::answered;
use jiff::Timestamp;
use muster_core::{
    AgentId, EditGuard, IdempotencyKey, Link, LinkKind, Priority, ProjectKey, ProjectName, Status,
    Task, TaskId, TaskKind, Title,
};
use muster_store::migrate;
use muster_store::{
    ConnectOptions, Connection, Credentials, Missing, NewTask, Password, RequestHash, Store,
    StoreError, StoredResponse, SurrealStore, TaskPatch, WriteContext, Written,
};
use muster_testkit::surreal::{DATABASE, NAMESPACE, ScratchServer, Storage};
use proptest::strategy::{Strategy, ValueTree};
use proptest::test_runner::{Config, RngSeed, TestRunner};
use runtime::run;
use serde_json::{Value, json};

const AGENT: &str = "mac:w-build-3";
const OTHER: &str = "debian:w-other-1";

// ---------------------------------------------------------------------------------------------
// The server, the store, and root's view of the database
// ---------------------------------------------------------------------------------------------

/// A server migrated by `muster_admin`, and a store on it as `musterd`; `None` to skip.
async fn setup() -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::SurrealKv).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = musterd_store(&server).await;
    Some((server, store))
}

/// Options for `server` as `login`.
fn as_user(server: &ScratchServer, login: &muster_testkit::surreal::Login) -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    ))
}

/// A store on `server`, signed in as `musterd`.
async fn musterd_store(server: &ScratchServer) -> SurrealStore {
    SurrealStore::open(as_user(server, server.musterd().unwrap()))
        .await
        .unwrap()
}

/// Creates project `key`, through `create_project`.
async fn seed_project(server: &ScratchServer, key: &str) -> ProjectKey {
    let key: ProjectKey = key.parse().unwrap();
    let name = ProjectName::new(key.as_str()).unwrap();
    let _ = fresh(
        musterd_store(server)
            .await
            .create_project(&ctx(), key.clone(), name, &response)
            .await
            .unwrap(),
    );
    key
}

/// The first statement's result of `query`, run as root.
async fn one(server: &ScratchServer, query: &str) -> Value {
    server.sql(query).await.unwrap().swap_remove(0)
}

fn record(id: &TaskId) -> String {
    format!("task:['{}', {}]", id.project, id.number)
}

async fn next_number(server: &ScratchServer, key: &ProjectKey) -> i64 {
    one(
        server,
        &format!("SELECT VALUE next_number FROM ONLY project:{key};"),
    )
    .await
    .as_i64()
    .unwrap()
}

async fn rev(server: &ScratchServer, id: &TaskId) -> u64 {
    one(
        server,
        &format!("SELECT VALUE rev FROM ONLY {};", record(id)),
    )
    .await
    .as_u64()
    .unwrap()
}

/// Every event about `id`, in its history's order.
async fn events(server: &ScratchServer, id: &TaskId) -> Vec<Value> {
    let found = one(
        server,
        &format!(
            "SELECT verb, task_rev, task_seq, actor, machine, before, after, at FROM event \
             WHERE task = {} ORDER BY task_rev, task_seq;",
            record(id)
        ),
    )
    .await;
    found.as_array().unwrap().clone()
}

async fn event_count(server: &ScratchServer) -> usize {
    one(server, "SELECT VALUE id FROM event;")
        .await
        .as_array()
        .unwrap()
        .len()
}

async fn task_count(server: &ScratchServer) -> usize {
    one(server, "SELECT VALUE id FROM task;")
        .await
        .as_array()
        .unwrap()
        .len()
}

/// The edges of `table`, as `(from, to)` task ids.
async fn edges(server: &ScratchServer, table: &str) -> BTreeSet<(String, String)> {
    let found = one(
        server,
        &format!(
            "SELECT record::id(in)[0] AS fp, record::id(in)[1] AS fnum, \
             record::id(out)[0] AS tp, record::id(out)[1] AS tnum FROM {table};"
        ),
    )
    .await;
    found
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                format!("{}-{}", e["fp"].as_str().unwrap(), e["fnum"]),
                format!("{}-{}", e["tp"].as_str().unwrap(), e["tnum"]),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

/// A request from `agent` with a key no other request in the process uses.
fn ctx_as(agent: &str) -> WriteContext {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    let n = KEYS.fetch_add(1, Ordering::Relaxed);
    WriteContext {
        agent: agent.parse().unwrap(),
        idempotency: IdempotencyKey::new(format!("k-{n}")).unwrap(),
        request_hash: RequestHash([7; 32]),
        now: Timestamp::now(),
    }
}

fn ctx() -> WriteContext {
    ctx_as(AGENT)
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 201,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    }
}

fn fresh<T: core::fmt::Debug>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(r) => panic!("replayed, not written: {r:?}"),
    }
}

fn new_task(project: &ProjectKey, title: &str) -> NewTask {
    NewTask {
        project: project.clone(),
        title: Title::new(title).unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    }
}

async fn create(store: &SurrealStore, project: &ProjectKey, title: &str) -> Task {
    fresh(
        store
            .create_task(&ctx(), new_task(project, title), &response)
            .await
            .unwrap(),
    )
}

fn id(s: &str) -> TaskId {
    s.parse().unwrap()
}

fn link(kind: LinkKind, from: &TaskId, to: &TaskId) -> Link {
    Link::new(kind, from.clone(), to.clone()).unwrap()
}

/// Puts `id` in progress under `holder`'s claim, as S4's claim would, with a lease ending at
/// `lease_until`.
async fn seed_claim(server: &ScratchServer, id: &TaskId, holder: &str, lease_until: &str) {
    server
        .sql(&format!(
            "UPDATE {} SET status = 'in_progress', claim_epoch = 1, claim = {{ agent: '{holder}', \
             token: '{}', epoch: 1, claimed_at: d'2026-11-24T00:00:00Z', \
             lease_until: d'{lease_until}' }};",
            record(id),
            "ab".repeat(32)
        ))
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------------------------
// create_task
// ---------------------------------------------------------------------------------------------

#[test]
fn a_create_numbers_from_the_project_and_records_a_created_event() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let c = ctx();
        let mut want = new_task(&uwb, "Relay restart");
        want.body = "after the outage".to_owned();
        want.kind = TaskKind::Bug;
        want.priority = Priority::URGENT;
        want.labels = BTreeSet::from(["infra".to_owned(), "relay".to_owned()]);
        want.acceptance = vec!["it restarts".to_owned()];
        want.files = vec!["src/relay.rs".to_owned()];
        let task = fresh(
            store
                .create_task(&c, want.clone(), &response)
                .await
                .unwrap(),
        );

        assert_eq!(task.id, id("uwb-1"));
        assert_eq!(task.title, want.title);
        assert_eq!(task.body, want.body);
        assert_eq!(task.kind, TaskKind::Bug);
        assert_eq!(task.priority, Priority::URGENT);
        assert_eq!(task.labels, want.labels);
        assert_eq!(task.acceptance, want.acceptance);
        assert_eq!(task.files, want.files);
        assert_eq!(task.status(), Status::Open);
        assert_eq!(task.claim(), None);
        assert_eq!(task.last_claim(), None);
        assert_eq!(task.created_by, Some(AGENT.parse().unwrap()));
        assert_eq!(task.rev.get(), 1);
        assert_eq!(next_number(&server, &uwb).await, 2);

        // One `created` event, at the request's time, by its agent and machine.
        let history = events(&server, &task.id).await;
        assert_eq!(history.len(), 1, "{history:#?}");
        let e = &history[0];
        assert_eq!(e["verb"], "created");
        assert_eq!(e["task_rev"], 1);
        assert_eq!(e["task_seq"], 0);
        assert_eq!(e["actor"], AGENT);
        assert_eq!(e["machine"], "mac");
        assert!(e["before"].is_null(), "{e}");
        assert_eq!(
            e["after"],
            json!({"status": "open", "title": "Relay restart", "kind": "bug", "priority": 0,
                   "labels": ["infra", "relay"]})
        );
        let at: Timestamp = e["at"].as_str().unwrap().parse().unwrap();
        assert_eq!(at, c.now);

        // The next ones follow, across the digit boundary.
        for n in 2..=11 {
            let t = create(&store, &uwb, &format!("task {n}")).await;
            assert_eq!(t.id.number.get(), n);
        }
        assert_eq!(next_number(&server, &uwb).await, 12);
    });
}

/// The creator is whoever sent the create, and another agent's edit leaves it alone.
#[test]
fn a_task_keeps_its_creator_through_another_agents_edit() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let made = store
            .create_task(&ctx_as("debian:opener"), new_task(&uwb, "relay"), &response)
            .await;
        let id = fresh(made.unwrap()).id;
        let patch = TaskPatch {
            priority: Some(Priority::URGENT),
            ..TaskPatch::default()
        };
        let edited = store
            .edit_task(&ctx(), &id, patch, EditGuard::RespectClaim, &response)
            .await;
        let opener = Some("debian:opener".parse().unwrap());
        assert_eq!(fresh(edited.unwrap()).created_by, opener);
        assert_eq!(store.task(&id).await.unwrap().created_by, opener);
        // The schema refuses a change of it.
        let forged = format!("UPDATE {} SET created_by = 'mac:forger'", record(&id));
        assert!(server.sql(&forged).await.is_err());
        assert_eq!(store.task(&id).await.unwrap().created_by, opener);
    });
}

#[test]
fn a_create_in_a_project_that_doesnt_exist_is_not_found_and_writes_nothing() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let nope: ProjectKey = "nope".parse().unwrap();
        let e = store
            .create_task(&ctx(), new_task(&nope, "lost"), &response)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Project(k)) if *k == nope),
            "{e:?}"
        );
        assert_eq!(task_count(&server).await, 0);
        assert_eq!(event_count(&server).await, 0);
        let requests = one(&server, "SELECT VALUE id FROM request;").await;
        assert_eq!(requests, json!([]));
    });
}

#[test]
fn a_create_adds_its_blocks_and_parent_edges_with_their_events() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let epic = create(&store, &uwb, "epic").await;
        let later = create(&store, &uwb, "later").await;
        let mut want = new_task(&uwb, "first");
        want.blocks = vec![later.id.clone()];
        want.parent = Some(epic.id.clone());
        let task = fresh(store.create_task(&ctx(), want, &response).await.unwrap());
        assert_eq!(task.id, id("uwb-3"));

        assert_eq!(
            edges(&server, "blocks").await,
            BTreeSet::from([("uwb-3".to_owned(), "uwb-2".to_owned())])
        );
        assert_eq!(
            edges(&server, "parent_of").await,
            BTreeSet::from([("uwb-1".to_owned(), "uwb-3".to_owned())])
        );
        // One commit: the new task stays at its first revision, with the created event and
        // then each edge's; each other end moves once, with its own event.
        assert_eq!(task.rev.get(), 1);
        let history = events(&server, &task.id).await;
        let places: Vec<_> = history
            .iter()
            .map(|e| {
                (
                    e["verb"].clone(),
                    e["task_rev"].clone(),
                    e["task_seq"].clone(),
                )
            })
            .collect();
        assert_eq!(
            places,
            [
                (json!("created"), json!(1), json!(0)),
                (json!("linked"), json!(1), json!(1)),
                (json!("linked"), json!(1), json!(2)),
                (json!("placed"), json!(1), json!(3)),
            ]
        );
        assert_eq!(
            history[3]["after"],
            json!({"parent": "uwb-1", "rank": null, "reason": "created under uwb-1"})
        );
        assert_eq!(
            history[1]["after"],
            json!({"kind": "blocks", "from": "uwb-3", "to": "uwb-2"})
        );
        assert_eq!(
            history[2]["after"],
            json!({"kind": "parent_of", "from": "uwb-1", "to": "uwb-3"})
        );
        for other in [&epic, &later] {
            assert_eq!(rev(&server, &other.id).await, 2);
            let theirs = events(&server, &other.id).await;
            assert_eq!(theirs.len(), 2, "{theirs:#?}");
            assert_eq!(theirs[1]["verb"], "linked");
            assert_eq!(theirs[1]["task_rev"], 2);
            assert_eq!(theirs[1]["task_seq"], 0);
        }
    });
}

#[test]
fn a_create_whose_edge_is_refused_writes_nothing() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let target = create(&store, &uwb, "target").await;
        let events_before = event_count(&server).await;

        // An edge to a task that doesn't exist.
        let mut want = new_task(&uwb, "blocks a ghost");
        want.blocks = vec![id("uwb-99")];
        let e = store
            .create_task(&ctx(), want, &response)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Task(t)) if *t == id("uwb-99")),
            "{e:?}"
        );
        // The same edge twice.
        let mut want = new_task(&uwb, "blocks twice");
        want.blocks = vec![target.id.clone(), target.id.clone()];
        let e = store
            .create_task(&ctx(), want, &response)
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::LinkExists), "{e:?}");
        // A parent that is missing.
        let mut want = new_task(&uwb, "orphan");
        want.parent = Some(id("other-1"));
        let e = store
            .create_task(&ctx(), want, &response)
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::NotFound(Missing::Task(_))), "{e:?}");

        // The number, the task, its events and the other end are as they were.
        assert_eq!(next_number(&server, &uwb).await, 2);
        assert_eq!(task_count(&server).await, 1);
        assert_eq!(event_count(&server).await, events_before);
        assert_eq!(rev(&server, &target.id).await, 1);
        assert_eq!(edges(&server, "blocks").await, BTreeSet::new());
    });
}

#[test]
fn concurrent_creates_in_one_project_get_distinct_numbers() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let mut numbers = BTreeSet::new();
        let mut busy = 0;
        for round in 0..20 {
            let (ca, cb) = (ctx(), ctx());
            let (ta, tb) = (format!("a{round}"), format!("b{round}"));
            let ((a, a_busy), (b, b_busy)) = tokio::join!(
                answered(|| store.create_task(&ca, new_task(&uwb, &ta), &response)),
                answered(|| store.create_task(&cb, new_task(&uwb, &tb), &response)),
            );
            busy += u32::from(a_busy) + u32::from(b_busy);
            for t in [fresh(a), fresh(b)] {
                assert!(numbers.insert(t.id.number.get()), "{} twice", t.id);
            }
        }
        assert_eq!(numbers, (1..=40).collect());
        assert_eq!(next_number(&server, &uwb).await, 41);
        eprintln!("two creates in one project, 20 times: {busy} answered busy");
    });
}

/// Twenty creates at once in one project, released together: twenty distinct, consecutive
/// numbers from 1, each a task with its own title, and the counter one past the last. Every
/// create writes the project's counter, so they conflict, and a create whose conflict outlasts
/// the retries is answered `Busy` (exit 5, docs/concurrency.md): it is asked again under the
/// same key, as a client would, and gets a number then.
#[test]
fn twenty_parallel_creates_in_one_project_get_twenty_consecutive_numbers() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(20));
        let mut creating = tokio::task::JoinSet::new();
        for n in 0..20 {
            let (store, gate, uwb) = (store.clone(), gate.clone(), uwb.clone());
            creating.spawn(async move {
                let c = ctx();
                gate.wait().await;
                let title = format!("parallel {n}");
                let create = || store.create_task(&c, new_task(&uwb, &title), &response);
                let (task, busy) = answered(create).await;
                (title, fresh(task), busy)
            });
        }
        let mut numbers = BTreeMap::new();
        let mut busy = 0;
        while let Some(joined) = creating.join_next().await {
            let (title, task, b) = joined.unwrap();
            busy += u32::from(b);
            assert_eq!(task.title.as_str(), title);
            assert!(
                numbers.insert(task.id.number.get(), title).is_none(),
                "{} twice",
                task.id
            );
        }
        assert_eq!(
            numbers.keys().copied().collect::<Vec<_>>(),
            (1..=20).collect::<Vec<_>>()
        );
        assert_eq!(next_number(&server, &uwb).await, 21);
        // Each stored record is the task its number was issued to.
        for (n, title) in &numbers {
            assert_eq!(
                one(
                    &server,
                    &format!("SELECT VALUE title FROM ONLY task:['uwb', {n}];")
                )
                .await,
                json!(title)
            );
        }
        assert_eq!(task_count(&server).await, 20);
        eprintln!("twenty parallel creates: {busy} answered busy, and sent again");
    });
}

// The P0.1 store tests (docs/testing.md, "The store tests in detail").

/// Ids are integers only: after the creates, the project's whole key range holds only records
/// whose number is an `int`. The control's stray ids, a string and a float, are found, so the
/// check can see one.
#[test]
fn ids_are_integers_only() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let other = seed_project(&server, "uwb1").await;
        for n in 1..=12 {
            create(&store, &uwb, &format!("t{n}")).await;
        }
        create(&store, &other, "next door").await;
        let strays = "SELECT VALUE <string> id FROM task:['uwb', NONE]..=['uwb', ..] \
                      WHERE type::of(record::id(id)[1]) != 'int';";
        let all = "SELECT VALUE id FROM task:['uwb', NONE]..=['uwb', ..];";
        assert_eq!(one(&server, strays).await, json!([]));
        assert_eq!(one(&server, all).await.as_array().unwrap().len(), 12);

        // The control: a string number, a float and a `u32` all fall in uwb's range, and the
        // check finds each of them.
        server
            .sql(
                "CREATE task:['uwb', '17'] SET project = project:uwb, title = 'string'; \
                 CREATE task:['uwb', 17.0] SET project = project:uwb, title = 'float'; \
                 CREATE task:['uwb', 5u32] SET project = project:uwb, title = 'u32';",
            )
            .await
            .unwrap();
        let found = one(&server, strays).await;
        assert_eq!(found.as_array().unwrap().len(), 3, "{found}");
    });
}

/// Ids are never reused: a second `CREATE` of an id fails, the store numbers past every id it
/// issued, and no query in the store's source deletes or upserts a task.
#[test]
fn ids_are_never_reused() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let first = create(&store, &uwb, "first").await;
        let e = server
            .sql("CREATE task:['uwb', 1] SET project = project:uwb, title = 'again';")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("already exists"), "{e}");
        // The record is the store's, untouched.
        assert_eq!(
            one(&server, "SELECT VALUE title FROM ONLY task:['uwb', 1];").await,
            json!("first")
        );
        // A task is never deleted: the schema refuses it, so its number stays taken.
        let e = server.sql("DELETE task:['uwb', 1];").await.unwrap_err();
        assert!(e.to_string().contains("never deleted"), "{e}");
        let second = create(&store, &uwb, "second").await;
        assert_eq!(second.id.number.get(), first.id.number.get() + 1);
    });
}

/// The source half of "ids are never reused": no query text in `muster-store` says `DELETE` or
/// `UPSERT` on a task, and the control finds one that does.
#[test]
fn no_store_query_deletes_or_upserts_a_task() {
    /// Each `DELETE` or `UPSERT` whose target, past `ONLY` and `FROM`, is the `task` table,
    /// a `task:` record, a parameter named for a task, or `type::record('task', ...)`.
    fn offences(text: &str) -> Vec<String> {
        let words: Vec<&str> = text
            .split(|c: char| c.is_whitespace() || c == '"' || c == '(' || c == ';')
            .filter(|w| !w.is_empty())
            .collect();
        let mut found = Vec::new();
        for (i, verb) in words.iter().enumerate() {
            if !["DELETE", "UPSERT"].contains(&verb.to_ascii_uppercase().as_str()) {
                continue;
            }
            let mut rest = words[i + 1..]
                .iter()
                .skip_while(|w| ["ONLY", "FROM"].contains(&w.to_ascii_uppercase().as_str()));
            let (Some(target), next) = (rest.next(), rest.next()) else {
                continue;
            };
            let a_task = *target == "task"
                || target.starts_with("task:")
                || (target.starts_with('$') && target.contains("task"))
                || (*target == "type::record" && next.is_some_and(|n| n.starts_with("'task'")));
            if a_task {
                found.push(format!("{verb} {target}"));
            }
        }
        found
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    let mut left = vec![src];
    while let Some(path) = left.pop() {
        if path.is_dir() {
            left.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        // Test modules seed and attack the guards on purpose: only the code above them counts.
        let code = text.split("#[cfg(test)]").next().unwrap_or_default();
        for o in offences(code) {
            found.push(format!("{}: {o}", path.display()));
        }
    }
    assert_eq!(found, Vec::<String>::new());
    // The control: every way of naming a task is found, and an edge or a counter is not.
    assert_eq!(
        offences(
            r#"run("DELETE task:['uwb', 1]"); run("upsert $task SET x = 1");
               run("DELETE ONLY $task"); run("DELETE FROM task WHERE x");
               run("UPSERT ONLY type::record('task', [$key, 1]) SET x = 1");
               run("DELETE $from_task"); run("DELETE blocks WHERE in = $from_task");
               run("UPSERT counter:graph SET n += 1")"#
        ),
        [
            "DELETE task:['uwb',",
            "upsert $task",
            "DELETE $task",
            "DELETE task",
            "UPSERT type::record",
            "DELETE $from_task",
        ]
    );
}

/// The counter is one query: a create that fails after the increment leaves `next_number` as
/// it was (P0.1 saw 1 → 2 when the two were separate statements), and the number issued is the
/// counter's value before the increment.
#[test]
fn the_counter_is_one_query() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        // The number issued is the counter's value, which then moves on by one.
        server
            .sql("UPDATE project:uwb SET next_number = 7;")
            .await
            .unwrap();
        let t = create(&store, &uwb, "seventh").await;
        assert_eq!(t.id, id("uwb-7"));
        assert_eq!(next_number(&server, &uwb).await, 8);

        // A stray record holds the next number, so the `CREATE` fails after the increment.
        server
            .sql("CREATE task:['uwb', 8] SET project = project:uwb, title = 'squatter';")
            .await
            .unwrap();
        let events_before = event_count(&server).await;
        let e = store
            .create_task(&ctx(), new_task(&uwb, "eighth"), &response)
            .await
            .unwrap_err();
        // The stimulus arrived and was refused by the database, not by a rule.
        assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
        assert_eq!(next_number(&server, &uwb).await, 8);
        assert_eq!(
            one(&server, "SELECT VALUE title FROM ONLY task:['uwb', 8];").await,
            json!("squatter")
        );
        assert_eq!(event_count(&server).await, events_before);
    });
}

// ---------------------------------------------------------------------------------------------
// edit_task
// ---------------------------------------------------------------------------------------------

#[test]
fn an_edit_changes_the_named_fields_and_records_them() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let mut want = new_task(&uwb, "old title");
        want.body = "kept".to_owned();
        want.labels = BTreeSet::from(["a".to_owned(), "b".to_owned()]);
        let task = fresh(store.create_task(&ctx(), want, &response).await.unwrap());

        let patch = TaskPatch {
            title: Some(Title::new("new title").unwrap()),
            priority: Some(Priority::LOWEST),
            add_labels: BTreeSet::from(["c".to_owned()]),
            remove_labels: BTreeSet::from(["a".to_owned()]),
            files: Some(vec!["x.rs".to_owned()]),
            ..TaskPatch::default()
        };
        let c = ctx_as(OTHER);
        let edited = fresh(
            store
                .edit_task(&c, &task.id, patch, EditGuard::RespectClaim, &response)
                .await
                .unwrap(),
        );
        assert_eq!(edited.title.as_str(), "new title");
        assert_eq!(edited.body, "kept");
        assert_eq!(edited.priority, Priority::LOWEST);
        assert_eq!(
            edited.labels,
            BTreeSet::from(["b".to_owned(), "c".to_owned()])
        );
        assert_eq!(edited.acceptance, Vec::<String>::new());
        assert_eq!(edited.files, ["x.rs"]);
        assert_eq!(edited.status(), Status::Open);
        assert_eq!(edited.rev.get(), 2);
        assert_eq!(rev(&server, &task.id).await, 2);

        let history = events(&server, &task.id).await;
        assert_eq!(history.len(), 2, "{history:#?}");
        let e = &history[1];
        assert_eq!(e["verb"], "edited");
        assert_eq!(e["task_rev"], 2);
        assert_eq!(e["task_seq"], 0);
        assert_eq!(e["actor"], OTHER);
        assert_eq!(e["machine"], "debian");
        assert_eq!(
            e["before"],
            json!({"title": "old title", "priority": 2, "labels": ["a", "b"], "files": []})
        );
        assert_eq!(
            e["after"],
            json!({"title": "new title", "priority": 4, "labels": ["b", "c"], "files": ["x.rs"]})
        );
    });
}

#[test]
fn an_edit_of_a_task_that_doesnt_exist_is_not_found() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        seed_project(&server, "uwb").await;
        let ghost = id("uwb-5");
        let e = store
            .edit_task(
                &ctx(),
                &ghost,
                TaskPatch::default(),
                EditGuard::Force,
                &response,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Task(t)) if *t == ghost),
            "{e:?}"
        );
        assert_eq!(task_count(&server).await, 0);
    });
}

/// Refused while another agent holds the claim, even one whose lease ran out and which the
/// reaper hasn't ended; the holder's own edit and `--force` go through.
#[test]
fn an_edit_is_refused_while_another_agent_holds_the_claim() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let live = create(&store, &uwb, "live lease").await;
        let lapsed = create(&store, &uwb, "lapsed lease").await;
        seed_claim(&server, &live.id, OTHER, "2999-01-01T00:00:00Z").await;
        seed_claim(&server, &lapsed.id, OTHER, "2000-01-01T00:00:00Z").await;
        let holder: AgentId = OTHER.parse().unwrap();
        let retitle = |t: &str| TaskPatch {
            title: Some(Title::new(t).unwrap()),
            ..TaskPatch::default()
        };

        for task in [&live, &lapsed] {
            let e = store
                .edit_task(
                    &ctx(),
                    &task.id,
                    retitle("mine now"),
                    EditGuard::RespectClaim,
                    &response,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(&e, StoreError::AlreadyClaimed { holder: h } if *h == holder),
                "{e:?}"
            );
            assert_eq!(rev(&server, &task.id).await, 1);
            assert_eq!(events(&server, &task.id).await.len(), 1);
        }

        // The holder edits its own task, and `--force` edits the other's.
        let own = fresh(
            store
                .edit_task(
                    &ctx_as(OTHER),
                    &live.id,
                    retitle("holder's"),
                    EditGuard::RespectClaim,
                    &response,
                )
                .await
                .unwrap(),
        );
        assert_eq!(own.title.as_str(), "holder's");
        assert_eq!(own.claim().unwrap().agent, holder);
        let forced = fresh(
            store
                .edit_task(
                    &ctx(),
                    &lapsed.id,
                    retitle("forced"),
                    EditGuard::Force,
                    &response,
                )
                .await
                .unwrap(),
        );
        assert_eq!(forced.title.as_str(), "forced");
        // An edit leaves the claim as it was.
        assert_eq!(forced.claim().unwrap().agent, holder);
        assert_eq!(forced.status(), Status::InProgress);
    });
}

#[test]
fn an_edit_with_the_same_key_is_replayed_not_applied_again() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let task = create(&store, &uwb, "once").await;
        let c = ctx();
        let patch = TaskPatch {
            add_labels: BTreeSet::from(["x".to_owned()]),
            ..TaskPatch::default()
        };
        let first = store
            .edit_task(
                &c,
                &task.id,
                patch.clone(),
                EditGuard::RespectClaim,
                &response,
            )
            .await
            .unwrap();
        assert!(matches!(first, Written::Fresh(_)));
        let again = store
            .edit_task(&c, &task.id, patch, EditGuard::RespectClaim, &response)
            .await
            .unwrap();
        assert_eq!(again, Written::Replayed(response(&())));
        assert_eq!(rev(&server, &task.id).await, 2);
        assert_eq!(events(&server, &task.id).await.len(), 2);
    });
}

// ---------------------------------------------------------------------------------------------
// link and unlink
// ---------------------------------------------------------------------------------------------

#[test]
fn a_link_relates_bumps_both_ends_and_records_both() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let other = seed_project(&server, "web").await;
        let a = create(&store, &uwb, "a").await;
        let b = create(&store, &other, "b").await;
        // Across projects, every kind.
        let kinds = [
            (LinkKind::Blocks, "blocks"),
            (LinkKind::ParentOf, "parent_of"),
            (LinkKind::RelatesTo, "relates_to"),
            (LinkKind::Duplicates, "duplicates"),
        ];
        for (n, (kind, table)) in (1_u64..).zip(kinds) {
            let edge = link(kind, &a.id, &b.id);
            let req = ctx();
            let got = fresh(store.link(&req, edge.clone(), &response).await.unwrap());
            assert_eq!(got, edge);
            assert_eq!(
                edges(&server, table).await,
                BTreeSet::from([("uwb-1".to_owned(), "web-1".to_owned())])
            );
            let described = json!({"kind": table, "from": "uwb-1", "to": "web-1"});
            for end in [&a.id, &b.id] {
                assert_eq!(rev(&server, end).await, 1 + n);
                let mut history = events(&server, end).await;
                if table == "parent_of" && end == &b.id {
                    // The child's place comes last.
                    let placed = history.pop().unwrap();
                    assert_eq!(
                        (&placed["verb"], &placed["task_seq"]),
                        (&json!("placed"), &json!(1))
                    );
                    assert_eq!(placed["after"]["reason"], "linked under uwb-1");
                }
                let event = history.last().unwrap();
                assert_eq!(event["verb"], "linked");
                assert_eq!(event["task_rev"], 1 + n);
                assert_eq!(event["task_seq"], 0);
                assert_eq!(event["actor"], AGENT);
                assert!(event["before"].is_null(), "{event}");
                assert_eq!(event["after"], described);
                let at: Timestamp = event["at"].as_str().unwrap().parse().unwrap();
                assert_eq!(at, req.now);
            }
        }
    });
}

#[test]
fn a_link_is_refused_for_a_missing_end_an_existing_edge_and_a_second_parent() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let a = create(&store, &uwb, "a").await.id;
        let b = create(&store, &uwb, "b").await.id;
        let c = create(&store, &uwb, "c").await.id;
        let ghost = id("uwb-99");
        fresh(
            store
                .link(&ctx(), link(LinkKind::ParentOf, &a, &c), &response)
                .await
                .unwrap(),
        );
        fresh(
            store
                .link(&ctx(), link(LinkKind::Blocks, &a, &b), &response)
                .await
                .unwrap(),
        );
        let events_before = event_count(&server).await;
        let revs_before = [
            rev(&server, &a).await,
            rev(&server, &b).await,
            rev(&server, &c).await,
        ];

        let refusals = [
            (link(LinkKind::Blocks, &ghost, &a), "missing from"),
            (link(LinkKind::RelatesTo, &a, &ghost), "missing to"),
            (link(LinkKind::Blocks, &a, &b), "exists"),
            (link(LinkKind::ParentOf, &b, &c), "second parent"),
        ];
        for (l, why) in refusals {
            let err = store.link(&ctx(), l, &response).await.unwrap_err();
            let right = match why {
                "missing from" | "missing to" => {
                    matches!(&err, StoreError::NotFound(Missing::Task(missing)) if *missing == ghost)
                }
                "exists" => matches!(err, StoreError::LinkExists),
                _ => matches!(err, StoreError::SecondParent),
            };
            assert!(right, "{why}: {err:?}");
        }
        assert_eq!(event_count(&server).await, events_before);
        assert_eq!(
            [
                rev(&server, &a).await,
                rev(&server, &b).await,
                rev(&server, &c).await
            ],
            revs_before
        );
        // The edge in the other direction is another edge, and allowed.
        fresh(
            store
                .link(&ctx(), link(LinkKind::RelatesTo, &b, &a), &response)
                .await
                .unwrap(),
        );
    });
}

/// `blocks` and `parent_of` refuse an edge that closes a cycle, however long, and each
/// separately; `relates_to` and `duplicates` may go round.
#[test]
fn a_link_that_would_close_a_cycle_is_refused() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let mut ids = Vec::new();
        for n in 1..=5 {
            ids.push(create(&store, &uwb, &format!("t{n}")).await.id);
        }
        for kind in [LinkKind::Blocks, LinkKind::ParentOf] {
            // A chain 1 -> 2 -> 3 -> 4 -> 5.
            for w in ids.windows(2) {
                fresh(
                    store
                        .link(&ctx(), link(kind, &w[0], &w[1]), &response)
                        .await
                        .unwrap(),
                );
            }
            // Every task of the chain but the first has its parent, which a second parent
            // would refuse first, so `parent_of`'s cycles all end at the root.
            let backs = if kind == LinkKind::Blocks {
                [(4, 3), (4, 0), (2, 1), (1, 0)]
            } else {
                [(4, 0), (3, 0), (2, 0), (1, 0)]
            };
            for back in backs {
                let e = store
                    .link(&ctx(), link(kind, &ids[back.0], &ids[back.1]), &response)
                    .await
                    .unwrap_err();
                assert!(matches!(e, StoreError::Cycle), "{kind} {back:?}: {e:?}");
            }
        }
        // A shortcut forward closes nothing.
        fresh(
            store
                .link(&ctx(), link(LinkKind::Blocks, &ids[0], &ids[4]), &response)
                .await
                .unwrap(),
        );
        // A `blocks` path doesn't make a `relates_to` or `duplicates` edge a cycle, and those
        // kinds may go round.
        for kind in [LinkKind::RelatesTo, LinkKind::Duplicates] {
            fresh(
                store
                    .link(&ctx(), link(kind, &ids[4], &ids[0]), &response)
                    .await
                    .unwrap(),
            );
            fresh(
                store
                    .link(&ctx(), link(kind, &ids[0], &ids[4]), &response)
                    .await
                    .unwrap(),
            );
        }
    });
}

#[test]
fn an_unlink_removes_the_edge_bumps_both_ends_and_records_both() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let a = create(&store, &uwb, "a").await.id;
        let b = create(&store, &uwb, "b").await.id;
        let edge = link(LinkKind::Blocks, &a, &b);
        fresh(store.link(&ctx(), edge.clone(), &response).await.unwrap());
        let req = ctx();
        fresh(store.unlink(&req, edge.clone(), &response).await.unwrap());
        assert_eq!(edges(&server, "blocks").await, BTreeSet::new());
        let described = json!({"kind": "blocks", "from": "uwb-1", "to": "uwb-2"});
        for end in [&a, &b] {
            assert_eq!(rev(&server, end).await, 3);
            let history = events(&server, end).await;
            let event = history.last().unwrap();
            assert_eq!(event["verb"], "unlinked");
            assert_eq!(event["task_rev"], 3);
            assert_eq!(event["task_seq"], 0);
            assert_eq!(event["before"], described);
            assert!(event["after"].is_null(), "{event}");
        }
        // The edge can be added again.
        fresh(store.link(&ctx(), edge, &response).await.unwrap());
        assert_eq!(edges(&server, "blocks").await.len(), 1);
    });
}

#[test]
fn an_unlink_is_refused_for_a_missing_edge_or_end() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let a = create(&store, &uwb, "a").await.id;
        let b = create(&store, &uwb, "b").await.id;
        fresh(
            store
                .link(&ctx(), link(LinkKind::Blocks, &a, &b), &response)
                .await
                .unwrap(),
        );
        // The other kind, and the other direction, are other edges.
        for l in [
            link(LinkKind::RelatesTo, &a, &b),
            link(LinkKind::Blocks, &b, &a),
        ] {
            let e = store
                .unlink(&ctx(), l.clone(), &response)
                .await
                .unwrap_err();
            assert!(
                matches!(&e, StoreError::NotFound(Missing::Link(m)) if *m == l),
                "{e:?}"
            );
        }
        let ghost = id("uwb-9");
        let e = store
            .unlink(&ctx(), link(LinkKind::Blocks, &a, &ghost), &response)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Task(t)) if *t == ghost),
            "{e:?}"
        );
        assert_eq!(rev(&server, &a).await, 2);
        assert_eq!(edges(&server, "blocks").await.len(), 1);
    });
}

/// A task closed as `duplicate` keeps its `duplicates` edge; open, or closed another way, it
/// may drop it.
#[test]
fn an_unlink_keeps_the_duplicates_edge_of_a_closed_duplicate() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let dup = create(&store, &uwb, "dup").await.id;
        let kept = create(&store, &uwb, "kept").await.id;
        let edge = link(LinkKind::Duplicates, &dup, &kept);
        fresh(store.link(&ctx(), edge.clone(), &response).await.unwrap());
        server
            .sql(&format!(
                "UPDATE {} SET status = 'closed', outcome = 'duplicate';",
                record(&dup)
            ))
            .await
            .unwrap();
        let e = store
            .unlink(&ctx(), edge.clone(), &response)
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::DuplicateEdgeKept), "{e:?}");
        assert_eq!(edges(&server, "duplicates").await.len(), 1);

        // Closed as `wontfix`, the edge is an ordinary one.
        server
            .sql(&format!("UPDATE {} SET outcome = 'wontfix';", record(&dup)))
            .await
            .unwrap();
        fresh(store.unlink(&ctx(), edge, &response).await.unwrap());
        assert_eq!(edges(&server, "duplicates").await.len(), 0);
    });
}

#[test]
fn a_link_with_a_reused_key_and_another_request_is_refused() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let a = create(&store, &uwb, "a").await.id;
        let b = create(&store, &uwb, "b").await.id;
        let mut c = ctx();
        fresh(
            store
                .link(&c, link(LinkKind::Blocks, &a, &b), &response)
                .await
                .unwrap(),
        );
        c.request_hash = RequestHash([9; 32]);
        let e = store
            .link(&c, link(LinkKind::RelatesTo, &a, &b), &response)
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::KeyReused), "{e:?}");
        assert_eq!(edges(&server, "relates_to").await.len(), 0);
    });
}

/// An edit changes no status, so the lifecycle allows it in every status: a closed task's
/// brief can still be corrected, and it stays closed.
#[test]
fn an_edit_of_a_closed_task_keeps_it_closed() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        let t = create(&store, &uwb, "done").await.id;
        server
            .sql(&format!(
                "UPDATE {} SET status = 'closed', outcome = 'done', report = 'shipped';",
                record(&t)
            ))
            .await
            .unwrap();
        let edited = fresh(
            store
                .edit_task(
                    &ctx(),
                    &t,
                    TaskPatch {
                        body: Some("notes after the fact".to_owned()),
                        ..TaskPatch::default()
                    },
                    EditGuard::RespectClaim,
                    &response,
                )
                .await
                .unwrap(),
        );
        assert_eq!(edited.body, "notes after the fact");
        assert_eq!(edited.status(), Status::Closed);
        let closure = edited.state().closure().unwrap();
        assert_eq!(closure.outcome, muster_core::Outcome::Done);
        assert_eq!(closure.report.as_deref(), Some("shipped"));
    });
}

// ---------------------------------------------------------------------------------------------
// The cycle check, for any sequence of links
// ---------------------------------------------------------------------------------------------

/// One step of a random sequence: link or unlink `from -> to` with a kind, over six tasks.
#[derive(Debug, Clone, Copy)]
struct Step {
    unlink: bool,
    kind: usize,
    from: u32,
    to: u32,
}

const KINDS: [LinkKind; 3] = [LinkKind::Blocks, LinkKind::ParentOf, LinkKind::RelatesTo];
const TASKS: u32 = 6;

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let step = (
        proptest::bool::weighted(0.2),
        0..KINDS.len(),
        1..=TASKS,
        1..=TASKS,
    )
        .prop_filter("no self links", |(_, _, from, to)| from != to)
        .prop_map(|(unlink, kind, from, to)| Step {
            unlink,
            kind,
            from,
            to,
        });
    proptest::collection::vec(step, 1..30)
}

/// The model's edges of one kind, and whether following them from `start` reaches `goal`.
fn model_reaches(edges: &BTreeSet<(u32, u32)>, start: u32, goal: u32) -> bool {
    let mut seen = BTreeSet::new();
    let mut stack = vec![start];
    while let Some(at) = stack.pop() {
        if at == goal {
            return true;
        }
        if seen.insert(at) {
            stack.extend(edges.iter().filter(|(f, _)| *f == at).map(|(_, t)| *t));
        }
    }
    false
}

fn acyclic(edges: &BTreeSet<(u32, u32)>) -> bool {
    edges.iter().all(|(f, t)| !model_reaches(edges, *t, *f))
}

/// Random link and unlink sequences, from a fixed seed: no sequence leaves a cycle in
/// `blocks` or `parent_of`, every link refused as a cycle really would have closed one, and
/// every other answer is the one the edges at that moment call for. The database's edges
/// match the model's afterwards.
#[test]
fn random_link_sequences_never_make_a_cycle_and_refuse_only_real_ones() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x5_3003),
            ..Config::default()
        });
        let strategy = steps();
        let mut cycles_refused = 0;
        for case in 0..24 {
            let sequence = strategy.new_tree(&mut runner).unwrap().current();
            let key = seed_project(&server, &format!("p{case}")).await;
            for n in 1..=TASKS {
                create(&store, &key, &format!("t{n}")).await;
            }
            let task = |n: u32| TaskId {
                project: key.clone(),
                number: muster_core::TaskNumber::new(core::num::NonZeroU32::new(n).unwrap()),
            };
            let mut model: BTreeMap<usize, BTreeSet<(u32, u32)>> = BTreeMap::new();
            for step in &sequence {
                let kind = KINDS[step.kind];
                let l = link(kind, &task(step.from), &task(step.to));
                let edges = model.entry(step.kind).or_default();
                let pair = (step.from, step.to);
                if step.unlink {
                    let got = store.unlink(&ctx(), l, &response).await;
                    if edges.remove(&pair) {
                        fresh(got.unwrap());
                    } else {
                        let e = got.unwrap_err();
                        assert!(
                            matches!(e, StoreError::NotFound(Missing::Link(_))),
                            "case {case} {step:?}: {e:?}\n{sequence:?}"
                        );
                    }
                    continue;
                }
                let got = store.link(&ctx(), l, &response).await;
                let has_parent =
                    kind == LinkKind::ParentOf && edges.iter().any(|(_, t)| *t == step.to);
                let closes = kind.is_acyclic() && model_reaches(edges, step.to, step.from);
                match got {
                    Ok(w) => {
                        fresh(w);
                        assert!(
                            !edges.contains(&pair) && !has_parent && !closes,
                            "case {case} {step:?} linked\n{sequence:?}"
                        );
                        edges.insert(pair);
                        if kind.is_acyclic() {
                            assert!(acyclic(edges), "case {case}: a cycle\n{sequence:?}");
                        }
                    }
                    Err(StoreError::LinkExists) => assert!(edges.contains(&pair)),
                    Err(StoreError::SecondParent) => {
                        assert!(!edges.contains(&pair) && has_parent, "case {case} {step:?}");
                    }
                    Err(StoreError::Cycle) => {
                        assert!(closes, "case {case} {step:?}: refused, closes nothing");
                        cycles_refused += 1;
                    }
                    Err(e) => panic!("case {case} {step:?}: {e:?}"),
                }
            }
            // The database holds exactly the model's edges.
            for (k, table) in [(0, "blocks"), (1, "parent_of"), (2, "relates_to")] {
                let prefix = format!("{key}-");
                let stored: BTreeSet<(u32, u32)> = edges(&server, table)
                    .await
                    .into_iter()
                    .filter_map(|(f, t)| {
                        Some((
                            f.strip_prefix(&prefix)?.parse().ok()?,
                            t.strip_prefix(&prefix)?.parse().ok()?,
                        ))
                    })
                    .collect();
                assert_eq!(
                    stored,
                    model.get(&k).cloned().unwrap_or_default(),
                    "case {case} {table}\n{sequence:?}"
                );
            }
        }
        // The sequences reached the rule under test.
        assert!(cycles_refused > 10, "{cycles_refused} cycles refused");
    });
}

// ---------------------------------------------------------------------------------------------
// Records that break a rule (K8)
// ---------------------------------------------------------------------------------------------

/// A write reads its task through the store's one task reader, so a record that breaks an
/// invariant is exit 9 there as in a read, and a row that doesn't decode is `Unavailable`
/// (exit 6) in both. Nothing is written either way.
#[test]
fn a_write_that_reads_a_bad_record_answers_as_a_read_does() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = seed_project(&server, "uwb").await;
        // `open` with an outcome: decodes, and breaks an invariant.
        // A title of only spaces: the schema takes it, `Title` refuses it.
        server
            .sql(
                "CREATE task:['uwb', 1] SET project = project:uwb, title = 'bad', \
                 outcome = 'done', rev = 1; \
                 CREATE task:['uwb', 2] SET project = project:uwb, title = '   ', rev = 1; \
                 UPDATE project:uwb SET next_number = 3;",
            )
            .await
            .unwrap();
        let healthy = create(&store, &uwb, "healthy").await;
        let events_before = event_count(&server).await;
        let patch = || TaskPatch {
            body: Some("edited".to_owned()),
            ..TaskPatch::default()
        };
        for (bad, exit) in [
            ("uwb-1", muster_core::ExitCode::Internal),
            ("uwb-2", muster_core::ExitCode::Unreachable),
        ] {
            let bad = id(bad);
            let read = store.task(&bad).await.unwrap_err();
            let edit = store
                .edit_task(&ctx(), &bad, patch(), EditGuard::Force, &response)
                .await
                .unwrap_err();
            // `unlink` reads its `from` end to check for a closed duplicate.
            server
                .sql(&format!(
                    "RELATE {}->relates_to->{};",
                    record(&bad),
                    record(&healthy.id)
                ))
                .await
                .unwrap();
            let unlink = store
                .unlink(
                    &ctx(),
                    link(LinkKind::RelatesTo, &bad, &healthy.id),
                    &response,
                )
                .await
                .unwrap_err();
            for e in [&read, &edit, &unlink] {
                assert_eq!(e.exit_code(), exit, "{bad}: {e:?}");
            }
            if exit == muster_core::ExitCode::Internal {
                assert!(
                    matches!(
                        edit,
                        StoreError::Invariant(muster_core::InvariantViolation::StatusAndOutcome)
                    ),
                    "{edit:?}"
                );
            }
        }
        assert_eq!(event_count(&server).await, events_before);
        assert_eq!(rev(&server, &healthy.id).await, 1);
    });
}
