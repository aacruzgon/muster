//! Racing links (docs/testing.md, "The concurrency tests in detail"; docs/spikes/p0-5.md, 2a),
//! the short version, against a real `surreal start` (4.0.1): `b->c` and `d->a` exist, and
//! `a->b` and `c->d` are added at once. Exactly one of the two may succeed, since together they
//! close the cycle `a->b->c->d->a`. T2 runs the long one.
//!
//! - **Through the store**, many runs of two concurrent `link` calls: one links, the other is
//!   refused as a cycle, and no run commits both. The store's own conflict retries are
//!   counted, so the test shows that the calls really overlapped.
//! - **The control**, the same two transactions written by hand with a barrier after both
//!   have walked the graph, so their snapshots always overlap: without the `counter:graph`
//!   bump both commit and the cycle closes, every run; with it, one commit conflicts, every
//!   run. A test that can't see the skew fails loudly.
//!
//! In a file of its own, since it counts the store's conflict retries through a process-wide
//! `tracing` subscriber.

#[path = "support/runtime.rs"]
mod runtime;

use core::fmt::Write as _;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::BTreeMap;

use jiff::Timestamp;
use muster_core::{IdempotencyKey, Link, LinkKind, TaskId};
use muster_store::migrate;
use muster_store::{
    ConnectOptions, Connection, Credentials, Password, RequestHash, Store, StoreError,
    StoredResponse, SurrealStore, WriteContext, Written,
};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use runtime::run;
use surrealdb::Surreal;
use surrealdb::engine::any::{self, Any};
use surrealdb::opt::auth;
use surrealdb::types::{Array, QueryError, RecordId, SurrealValue, Value};
use tokio::sync::Barrier;

const RUNS: u32 = 100;

// ---------------------------------------------------------------------------------------------
// Counting the store's conflict retries
// ---------------------------------------------------------------------------------------------

/// The store's "commit conflict; retrying" events, seen so far in this process.
static CONFLICTS: AtomicU64 = AtomicU64::new(0);

/// A subscriber that counts [`CONFLICTS`] and records nothing else.
struct ConflictCounter;

struct Message(Option<String>);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn core::fmt::Debug) {
        if field.name() == "message" {
            self.0 = Some(format!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for ConflictCounter {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("muster_store")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = Message(None);
        event.record(&mut message);
        if message.0.as_deref() == Some("commit conflict; retrying") {
            CONFLICTS.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

// ---------------------------------------------------------------------------------------------
// The server
// ---------------------------------------------------------------------------------------------

fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
    ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    )
}

/// A server migrated by `muster_admin`, with project `race`; `None` to skip.
async fn migrated() -> Option<ScratchServer> {
    let server = ScratchServer::start_or_skip(Storage::SurrealKv).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    // S6 owns `create_project`; until it lands, root makes the project.
    server
        .sql("CREATE project:race SET name = 'race';")
        .await
        .unwrap();
    Some(server)
}

/// Run `run`'s four tasks, `a`, `b`, `c` and `d`, with `b->c` and `d->a`, written by root.
async fn square(server: &ScratchServer, run: u32) -> [TaskId; 4] {
    let ids: [TaskId; 4] = core::array::from_fn(|i| {
        format!("race-{}", run * 4 + 1 + u32::try_from(i).unwrap())
            .parse()
            .unwrap()
    });
    let rec = |t: &TaskId| format!("task:['race', {}]", t.number);
    let mut sql = String::new();
    for t in &ids {
        write!(
            sql,
            "CREATE {} SET project = project:race, title = '{t}';",
            rec(t)
        )
        .unwrap();
    }
    let [a, b, c, d] = &ids;
    write!(
        sql,
        "RELATE {}->blocks->{}; RELATE {}->blocks->{};",
        rec(b),
        rec(c),
        rec(d),
        rec(a)
    )
    .unwrap();
    server.sql(&sql).await.unwrap();
    ids
}

/// Whether `blocks` holds both of the run's racing edges, which close the cycle.
async fn racing_edges(server: &ScratchServer, [a, b, c, d]: &[TaskId; 4]) -> usize {
    let rec = |t: &TaskId| format!("task:['race', {}]", t.number);
    let found = server
        .sql(&format!(
            "SELECT VALUE id FROM blocks WHERE (in = {} AND out = {}) OR (in = {} AND out = {});",
            rec(a),
            rec(b),
            rec(c),
            rec(d)
        ))
        .await
        .unwrap();
    found[0].as_array().unwrap().len()
}

fn ctx() -> WriteContext {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    WriteContext {
        agent: "mac:w-build-3".parse().unwrap(),
        idempotency: IdempotencyKey::new(format!("race-{}", KEYS.fetch_add(1, Ordering::Relaxed)))
            .unwrap(),
        request_hash: RequestHash([1; 32]),
        now: Timestamp::now(),
    }
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 201,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    }
}

// ---------------------------------------------------------------------------------------------
// Through the store
// ---------------------------------------------------------------------------------------------

#[test]
fn racing_links_through_the_store_never_close_a_cycle() {
    // This process's only subscriber: it counts the store's conflict retries.
    tracing::subscriber::set_global_default(ConflictCounter).unwrap();
    run(|| async {
        let Some(server) = migrated().await else {
            return;
        };
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let mut outcomes: BTreeMap<String, u32> = BTreeMap::new();
        let mut overlapped = 0;
        for run in 0..RUNS {
            let ids = square(&server, run).await;
            let [a, b, c, d] = &ids;
            let ab = Link::new(LinkKind::Blocks, a.clone(), b.clone()).unwrap();
            let cd = Link::new(LinkKind::Blocks, c.clone(), d.clone()).unwrap();
            let (first_ctx, second_ctx) = (ctx(), ctx());
            let gate = Barrier::new(2);
            let before = CONFLICTS.load(Ordering::SeqCst);
            let (first, second) = tokio::join!(
                async {
                    gate.wait().await;
                    store.link(&first_ctx, ab, &response).await
                },
                async {
                    gate.wait().await;
                    store.link(&second_ctx, cd, &response).await
                },
            );
            if CONFLICTS.load(Ordering::SeqCst) > before {
                overlapped += 1;
            }
            let name = |r: &Result<Written<Link>, StoreError>| match r {
                Ok(Written::Fresh(_)) => "Linked".to_owned(),
                Ok(Written::Replayed(_)) => "Replayed".to_owned(),
                Err(StoreError::Cycle) => "Cycle".to_owned(),
                Err(err) => format!("{err:?}"),
            };
            *outcomes
                .entry(format!("{}/{}", name(&first), name(&second)))
                .or_default() += 1;
            assert_eq!(racing_edges(&server, &ids).await, 1, "run {run}");
        }
        eprintln!("racing links through the store: {outcomes:?}, {overlapped} runs conflicted");
        let mut allowed = outcomes.clone();
        allowed.remove("Linked/Cycle");
        allowed.remove("Cycle/Linked");
        assert!(allowed.is_empty(), "{outcomes:?}");
        // The calls overlapped: in some runs the first commit made the other's conflict, and
        // its retry found the cycle.
        assert!(overlapped > 0, "no run's links overlapped");
    });
}

// ---------------------------------------------------------------------------------------------
// The control, by hand
// ---------------------------------------------------------------------------------------------

/// How one hand-written link transaction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Ended {
    Linked,
    Cycle,
    Conflict,
}

fn task_record(id: &TaskId) -> RecordId {
    let key: Array = vec![
        Value::String(id.project.as_str().to_owned()),
        i64::from(id.number.get()).into_value(),
    ]
    .into();
    RecordId::new("task", key)
}

fn is_conflict(e: &surrealdb::Error) -> bool {
    matches!(e.query_details(), Some(QueryError::TransactionConflict))
}

/// The store's link transaction, by hand: walk `blocks` from `to`, wait at `gate` until the
/// other racer has walked too, then relate, bump both ends' `rev` and, when `bump`, the link
/// counter, and commit.
async fn link_by_hand(
    db: &Surreal<Any>,
    from: &TaskId,
    to: &TaskId,
    bump: bool,
    gate: &Barrier,
) -> Ended {
    let tx = db.clone().begin().await.unwrap();
    let goal = task_record(from);
    let mut seen = Vec::new();
    let mut frontier = vec![task_record(to)];
    let mut cycle = false;
    while !frontier.is_empty() {
        if frontier.contains(&goal) {
            cycle = true;
            break;
        }
        seen.extend(frontier.iter().cloned());
        let mut res = tx
            .query("RETURN array::flatten($frontier->blocks->task)")
            .bind(("frontier", frontier))
            .await
            .unwrap()
            .check()
            .unwrap();
        let next: Vec<RecordId> = res.take(0).unwrap();
        frontier = next.into_iter().filter(|r| !seen.contains(r)).collect();
    }
    gate.wait().await;
    if cycle {
        tx.cancel().await.unwrap();
        return Ended::Cycle;
    }
    let sql = if bump {
        "RELATE $from_task->blocks->$to_task RETURN NONE; \
         UPDATE $from_task SET rev += 1 RETURN NONE; UPDATE $to_task SET rev += 1 RETURN NONE; \
         UPSERT counter:graph SET n += 1 RETURN NONE;"
    } else {
        "RELATE $from_task->blocks->$to_task RETURN NONE; \
         UPDATE $from_task SET rev += 1 RETURN NONE; UPDATE $to_task SET rev += 1 RETURN NONE;"
    };
    let written = tx
        .query(sql)
        .bind(("from_task", task_record(from)))
        .bind(("to_task", task_record(to)))
        .await
        .and_then(surrealdb::IndexedResults::check);
    if let Err(e) = written {
        tx.cancel().await.unwrap();
        assert!(is_conflict(&e), "{e}");
        return Ended::Conflict;
    }
    match tx.commit().await {
        Ok(_) => Ended::Linked,
        Err(e) if is_conflict(&e) => Ended::Conflict,
        Err(e) => panic!("{e}"),
    }
}

/// `RUNS` races of the two hand-written links, and how they ended, and how many runs
/// committed the cycle.
async fn race_by_hand(server: &ScratchServer, bump: bool) -> (BTreeMap<(Ended, Ended), u32>, u32) {
    let musterd = server.musterd().unwrap();
    let db = any::connect(format!("ws://{}", server.address()))
        .await
        .unwrap();
    db.signin(auth::Database {
        namespace: NAMESPACE.to_owned(),
        database: DATABASE.to_owned(),
        username: musterd.username.clone(),
        password: musterd.password.clone(),
    })
    .await
    .unwrap();
    db.use_ns(NAMESPACE).use_db(DATABASE).await.unwrap();
    let mut outcomes = BTreeMap::new();
    let mut cycles = 0;
    // Clear of the store test's tasks, should both run on one server.
    for run in RUNS..2 * RUNS {
        let ids = square(server, run + if bump { RUNS } else { 0 }).await;
        let [a, b, c, d] = &ids;
        let gate = Barrier::new(2);
        let pair = tokio::join!(
            link_by_hand(&db, a, b, bump, &gate),
            link_by_hand(&db, c, d, bump, &gate),
        );
        *outcomes.entry(pair).or_default() += 1;
        if racing_edges(server, &ids).await == 2 {
            cycles += 1;
        }
    }
    (outcomes, cycles)
}

#[test]
fn without_the_counter_bump_racing_links_close_the_cycle() {
    run(|| async {
        let Some(server) = migrated().await else {
            return;
        };
        let (outcomes, cycles) = race_by_hand(&server, false).await;
        eprintln!("control, no bump: {outcomes:?}, {cycles} cycles");
        // Both walked the graph before either wrote, saw no cycle, and both committed.
        assert_eq!(
            outcomes,
            BTreeMap::from([((Ended::Linked, Ended::Linked), RUNS)])
        );
        assert_eq!(cycles, RUNS);

        // With the bump, the same overlapping transactions conflict: one commits, every run.
        let (outcomes, cycles) = race_by_hand(&server, true).await;
        eprintln!("with the bump: {outcomes:?}, {cycles} cycles");
        assert_eq!(cycles, 0);
        let one_won: u32 = outcomes
            .iter()
            .filter(|((x, y), _)| {
                matches!(
                    (x, y),
                    (Ended::Linked, Ended::Conflict) | (Ended::Conflict, Ended::Linked)
                )
            })
            .map(|(_, n)| n)
            .sum();
        assert_eq!(one_won, RUNS, "{outcomes:?}");
    });
}
