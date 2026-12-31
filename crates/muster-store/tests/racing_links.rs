//! Racing links (docs/testing.md, "The concurrency tests in detail"; docs/spikes/p0-5.md, 2a),
//! the short version, against a real `surreal start` (4.0.1): `b->c` and `d->a` exist, and
//! `a->b` and `c->d` are added at once. Exactly one of the two may succeed, since together they
//! close the cycle `a->b->c->d->a`. T2 runs the long one.
//!
//! - **Through the store**, many runs of two concurrent `link` calls: one links, the other is
//!   refused as a cycle, and no run commits both. The store's own conflict retries are
//!   counted, so the test shows that the calls really overlapped.
//! - **Three at once**, in harder shapes: each run's answers, and the edges it leaves, are
//!   those of some order of the three.
//! - **The control**, the same two transactions written by hand with a barrier after both
//!   have walked the graph, so their snapshots always overlap: without the walk's `FOR
//!   UPDATE` locks both commit and the cycle closes, every run; with them, one commit conflicts,
//!   every run. A test that can't see the skew fails loudly.
//!
//! A loser may also give up, answering busy or running past the store's deadline
//! ([`gave_up`]): each racer here writes a task that another's walk reaches, or one they both
//! link, so they always conflict. Then too, some link must have landed, and a busy racer's edge must not have.
//!
//! In a file of its own, since it counts the store's conflict retries through a process-wide
//! `tracing` subscriber.

#[path = "support/gave_up.rs"]
mod gave_up;
#[path = "support/runtime.rs"]
mod runtime;

use core::fmt::Write as _;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};

use gave_up::{GaveUp, GaveUps};
use jiff::Timestamp;
use muster_core::{IdempotencyKey, Link, LinkKind, ProjectName, TaskId};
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

/// A server migrated by `muster_admin`, with project `race`; `None` to skip.
async fn migrated() -> Option<ScratchServer> {
    let server = ScratchServer::start_or_skip(Storage::SurrealKv).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    // Setup races nothing, so it gets a deadline no loaded machine reaches.
    let mut patient = as_user(&server, server.musterd().unwrap());
    patient.transaction_timeout = Duration::from_secs(30);
    let created = SurrealStore::open(patient)
        .await
        .unwrap()
        .create_project(
            &ctx(),
            "race".parse().unwrap(),
            ProjectName::new("race").unwrap(),
            &response,
        )
        .await
        .unwrap();
    assert!(matches!(created, Written::Fresh(_)), "{created:?}");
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

/// Installs [`ConflictCounter`], this process's only subscriber, once.
fn count_conflicts() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| tracing::subscriber::set_global_default(ConflictCounter).unwrap());
}

/// Held by each test that counts the store's conflicts, for its whole run, so the conflicts
/// it counts are its own.
static COUNTING: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn counting() -> std::sync::MutexGuard<'static, ()> {
    count_conflicts();
    COUNTING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn racing_links_through_the_store_never_close_a_cycle() {
    let _counting = counting();
    run(|| async {
        let Some(server) = migrated().await else {
            return;
        };
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let mut outcomes: BTreeMap<[Answer; 2], u32> = BTreeMap::new();
        let mut overlapped = 0;
        let mut gave_ups = GaveUps::default();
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
            let answers = [Answer::of(run, 0, first), Answer::of(run, 1, second)];
            gave_ups
                .count(answers.iter().filter_map(|a| a.gave_up()))
                .await;
            // Exactly one of the two edges is stored, by a racer that said it linked or whose
            // deadline passed with its commit sent.
            let stored = stored_edges(&server, &ids).await;
            assert_eq!(
                racing_edges(&server, &ids).await,
                1,
                "run {run}: {answers:?}"
            );
            for (answer, edge) in answers.into_iter().zip([(0, 1), (2, 3)]) {
                let landed = stored.contains(&(LinkKind::Blocks, edge.0, edge.1));
                let right = match answer {
                    Answer::Linked => landed,
                    Answer::Cycle | Answer::Busy => !landed,
                    Answer::TimedOut => true,
                    Answer::Exists | Answer::SecondParent => false,
                };
                assert!(right, "run {run}: {answers:?} leaving {stored:?}");
            }
            *outcomes.entry(answers).or_default() += 1;
        }
        eprintln!("racing links through the store: {outcomes:?}, {overlapped} runs conflicted");
        // The calls overlapped: in some runs the first commit made the other's conflict, and
        // its retry found the cycle.
        assert!(overlapped > 0, "no run's links overlapped");
        gave_ups.report("two racing links");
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
/// other racer has walked too, then relate, bump both ends' `rev`, and commit. With `lock`, the
/// walk reads each task it reaches `FOR UPDATE`, as the store's does.
async fn link_by_hand(
    db: &Surreal<Any>,
    from: &TaskId,
    to: &TaskId,
    lock: bool,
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
            .query(if lock {
                "FOR $reached IN $frontier { SELECT VALUE id FROM $reached FOR UPDATE; }; \
                 RETURN array::flatten($frontier->blocks->task);"
            } else {
                "RETURN NONE; RETURN array::flatten($frontier->blocks->task);"
            })
            .bind(("frontier", frontier))
            .await
            .unwrap()
            .check()
            .unwrap();
        let next: Vec<RecordId> = res.take(1).unwrap();
        frontier = next.into_iter().filter(|r| !seen.contains(r)).collect();
    }
    gate.wait().await;
    if cycle {
        tx.cancel().await.unwrap();
        return Ended::Cycle;
    }
    let sql = "RELATE $from_task->blocks->$to_task RETURN NONE; \
         UPDATE $from_task SET rev += 1 RETURN NONE; UPDATE $to_task SET rev += 1 RETURN NONE;";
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
async fn race_by_hand(server: &ScratchServer, lock: bool) -> (BTreeMap<(Ended, Ended), u32>, u32) {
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
        let ids = square(server, run + if lock { RUNS } else { 0 }).await;
        let [a, b, c, d] = &ids;
        let gate = Barrier::new(2);
        let pair = tokio::join!(
            link_by_hand(&db, a, b, lock, &gate),
            link_by_hand(&db, c, d, lock, &gate),
        );
        *outcomes.entry(pair).or_default() += 1;
        if racing_edges(server, &ids).await == 2 {
            cycles += 1;
        }
    }
    (outcomes, cycles)
}

#[test]
fn without_the_walks_locks_racing_links_close_the_cycle() {
    run(|| async {
        let Some(server) = migrated().await else {
            return;
        };
        let (outcomes, cycles) = race_by_hand(&server, false).await;
        eprintln!("control, no locks: {outcomes:?}, {cycles} cycles");
        // Both walked the graph before either wrote, saw no cycle, and both committed.
        assert_eq!(
            outcomes,
            BTreeMap::from([((Ended::Linked, Ended::Linked), RUNS)])
        );
        assert_eq!(cycles, RUNS);

        // With the locks, the same overlapping transactions conflict: one commits, every run.
        let (outcomes, cycles) = race_by_hand(&server, true).await;
        eprintln!("with the locks: {outcomes:?}, {cycles} cycles");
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

// ---------------------------------------------------------------------------------------------
// Harder shapes: three racers, answered as some order of the three would answer them
// ---------------------------------------------------------------------------------------------

/// An edge between a run's four tasks: its kind, and its ends as indexes into them.
type Edge = (LinkKind, usize, usize);

/// What a link is answered, by the store or by the model, which never gives up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Answer {
    Linked,
    Exists,
    SecondParent,
    Cycle,
    /// [`GaveUp::Busy`].
    Busy,
    /// [`GaveUp::TimedOut`].
    TimedOut,
}

impl Answer {
    /// The store's answer to racer `i` of run `run`.
    fn of(run: u32, i: usize, got: Result<Written<Link>, StoreError>) -> Self {
        match got {
            Ok(Written::Fresh(_)) => Self::Linked,
            Err(StoreError::LinkExists) => Self::Exists,
            Err(StoreError::SecondParent) => Self::SecondParent,
            Err(StoreError::Cycle) => Self::Cycle,
            Err(e) => match GaveUp::from_error(&e) {
                Some(GaveUp::Busy) => Self::Busy,
                Some(GaveUp::TimedOut) => Self::TimedOut,
                None => panic!("run {run}, racer {i}: {e:?}"),
            },
            other => panic!("run {run}, racer {i}: {other:?}"),
        }
    }

    fn gave_up(self) -> Option<GaveUp> {
        match self {
            Self::Busy => Some(GaveUp::Busy),
            Self::TimedOut => Some(GaveUp::TimedOut),
            Self::Linked | Self::Exists | Self::SecondParent | Self::Cycle => None,
        }
    }
}

/// Whether following `kind`'s edges from `start` reaches `goal`.
fn model_reaches(edges: &[Edge], kind: LinkKind, start: usize, goal: usize) -> bool {
    let mut seen = [false; 4];
    let mut stack = vec![start];
    while let Some(at) = stack.pop() {
        if at == goal {
            return true;
        }
        if !core::mem::replace(&mut seen[at], true) {
            stack.extend(
                edges
                    .iter()
                    .filter(|(k, from, _)| *k == kind && *from == at)
                    .map(|(_, _, to)| *to),
            );
        }
    }
    false
}

/// The model's answer to `new`, by `Store::link`'s rules in its order, adding the edge when it
/// is linked.
fn model_link(edges: &mut Vec<Edge>, new: Edge) -> Answer {
    let (kind, from, to) = new;
    let answer = if edges.contains(&new) {
        Answer::Exists
    } else if kind == LinkKind::ParentOf && edges.iter().any(|(k, _, t)| *k == kind && *t == to) {
        Answer::SecondParent
    } else if kind.is_acyclic() && model_reaches(edges, kind, to, from) {
        Answer::Cycle
    } else {
        Answer::Linked
    };
    if answer == Answer::Linked {
        edges.push(new);
    }
    answer
}

/// Whether some order of the three leaves exactly the edges `stored` and gives each racer
/// that was answered its answer. A busy racer wrote nothing, so no order runs it; one past its
/// deadline may have committed or not, so an order may run it or leave it out.
fn some_order_explains(
    initial: &[Edge],
    racers: &[Edge; 3],
    answers: [Answer; 3],
    stored: &BTreeSet<Edge>,
) -> bool {
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    ORDERS.iter().any(|order| {
        // Each bit of `ran` says whether a racer past its deadline committed.
        (0..8_u8).any(|ran| {
            let mut edges = initial.to_vec();
            let agrees = order.iter().all(|&i| match answers[i] {
                Answer::Busy => true,
                Answer::TimedOut => {
                    if ran & (1 << i) != 0 {
                        let _ = model_link(&mut edges, racers[i]);
                    }
                    true
                }
                answered => model_link(&mut edges, racers[i]) == answered,
            });
            agrees && edges.into_iter().collect::<BTreeSet<_>>() == *stored
        })
    })
}

/// Run `run`'s four tasks, with `initial`'s edges, written by root.
async fn four_tasks(server: &ScratchServer, run: u32, initial: &[Edge]) -> [TaskId; 4] {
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
    for (kind, from, to) in initial {
        write!(
            sql,
            "RELATE {}->{kind}->{};",
            rec(&ids[*from]),
            rec(&ids[*to])
        )
        .unwrap();
    }
    server.sql(&sql).await.unwrap();
    ids
}

/// How many events each of `ids` has: a link writes one about each of its ends.
async fn event_counts(server: &ScratchServer, ids: &[TaskId; 4]) -> [usize; 4] {
    let list = ids
        .iter()
        .map(|t| format!("task:['race', {}]", t.number))
        .collect::<Vec<_>>()
        .join(", ");
    let found = server
        .sql(&format!(
            "SELECT VALUE record::id(task)[1] FROM event WHERE task IN [{list}];"
        ))
        .await
        .unwrap();
    let mut counts = [0; 4];
    for n in found[0].as_array().unwrap() {
        let t = ids
            .iter()
            .position(|t| Some(u64::from(t.number.get())) == n.as_u64())
            .unwrap();
        counts[t] += 1;
    }
    counts
}

/// The edges of every kind out of `ids`, as indexes into them.
async fn stored_edges(server: &ScratchServer, ids: &[TaskId; 4]) -> BTreeSet<Edge> {
    let list = ids
        .iter()
        .map(|t| format!("task:['race', {}]", t.number))
        .collect::<Vec<_>>()
        .join(", ");
    let index = |n: u64| {
        ids.iter()
            .position(|t| u64::from(t.number.get()) == n)
            .unwrap()
    };
    let mut stored = BTreeSet::new();
    for kind in [
        LinkKind::Blocks,
        LinkKind::ParentOf,
        LinkKind::RelatesTo,
        LinkKind::Duplicates,
    ] {
        let found = server
            .sql(&format!(
                "SELECT record::id(in)[1] AS f, record::id(out)[1] AS t FROM {kind} \
                 WHERE in IN [{list}];"
            ))
            .await
            .unwrap();
        for e in found[0].as_array().unwrap() {
            stored.insert((
                kind,
                index(e["f"].as_u64().unwrap()),
                index(e["t"].as_u64().unwrap()),
            ));
        }
    }
    stored
}

/// `RUNS` races of three concurrent `store.link` calls over `initial`'s edges, from run
/// `base` on. Each run's answers, and the edges it leaves, must be those of some order of
/// the three, so no run leaves a cycle or refuses a link no order would; some link lands in
/// every run; and only the edges stored have events. Returns how often each set of answers
/// came, how many runs had a conflict, and how often a racer gave up.
async fn race_three(
    server: &ScratchServer,
    store: &SurrealStore,
    base: u32,
    initial: &[Edge],
    racers: [Edge; 3],
) -> (BTreeMap<[Answer; 3], u32>, u32, GaveUps) {
    let mut outcomes = BTreeMap::new();
    let mut overlapped = 0;
    let mut gave_ups = GaveUps::default();
    for run in base..base + RUNS {
        let ids = four_tasks(server, run, initial).await;
        let gate = std::sync::Arc::new(Barrier::new(3));
        let before = CONFLICTS.load(Ordering::SeqCst);
        let mut racing = tokio::task::JoinSet::new();
        for (i, (kind, from, to)) in racers.into_iter().enumerate() {
            let (store, gate) = (store.clone(), gate.clone());
            let link = Link::new(kind, ids[from].clone(), ids[to].clone()).unwrap();
            racing.spawn(async move {
                let c = ctx();
                gate.wait().await;
                (i, store.link(&c, link, &response).await)
            });
        }
        let mut answers = [None; 3];
        while let Some(joined) = racing.join_next().await {
            let (i, got) = joined.unwrap();
            answers[i] = Some(Answer::of(run, i, got));
        }
        let answers = answers.map(Option::unwrap);
        if CONFLICTS.load(Ordering::SeqCst) > before {
            overlapped += 1;
        }
        gave_ups
            .count(answers.iter().filter_map(|a| a.gave_up()))
            .await;
        let stored = stored_edges(server, &ids).await;
        assert!(
            some_order_explains(initial, &racers, answers, &stored),
            "run {run}: {answers:?} leaving {stored:?} is no order's answer"
        );
        // A busy racer only conflicted with a link that committed, so one always did.
        assert!(
            stored.len() > initial.len(),
            "run {run}: nobody linked: {answers:?}"
        );
        let added: Vec<&Edge> = stored.iter().filter(|e| !initial.contains(e)).collect();
        // One about each end of a link, and one about the place of what is under another now.
        let expected: [usize; 4] = core::array::from_fn(|t| {
            let ends = added.iter().filter(|(_, f, to)| *f == t || *to == t);
            let placed = |(kind, _, to): &&&Edge| *kind == LinkKind::ParentOf && *to == t;
            ends.count() + added.iter().filter(placed).count()
        });
        assert_eq!(
            event_counts(server, &ids).await,
            expected,
            "run {run}: a loser wrote an event: {answers:?}"
        );
        let stored: Vec<Edge> = stored.into_iter().collect();
        assert!(
            stored
                .iter()
                .all(|(k, f, t)| !k.is_acyclic() || !model_reaches(&stored, *k, *t, *f)),
            "run {run}: a cycle in {stored:?}"
        );
        *outcomes.entry(answers).or_default() += 1;
    }
    (outcomes, overlapped, gave_ups)
}

async fn store_on(server: &ScratchServer) -> SurrealStore {
    SurrealStore::open(as_user(server, server.musterd().unwrap()))
        .await
        .unwrap()
}

/// docs/concurrency.md's square, `b->c` and `d->a`, with the racing pair `a->b` and `c->d`,
/// and a third racer, `a->c`, which closes a cycle with `c->d` as well.
#[test]
fn three_racing_blocks_links_answer_as_some_order_of_them_would() {
    let _counting = counting();
    run(|| async {
        let Some(server) = migrated().await else {
            return;
        };
        let store = store_on(&server).await;
        let b = LinkKind::Blocks;
        let (outcomes, overlapped, gave_ups) = race_three(
            &server,
            &store,
            0,
            &[(b, 1, 2), (b, 3, 0)],
            [(b, 0, 1), (b, 2, 3), (b, 0, 2)],
        )
        .await;
        eprintln!("three racing blocks links: {outcomes:?}, {overlapped} runs conflicted");
        assert!(overlapped > 0, "no run's links overlapped");
        gave_ups.report("three racing blocks links");
    });
}

/// The square in `parent_of`, `b->c` and `d->a`, with the racing pair `a->b` and `c->d`, and
/// a third racer, `c->b`: a second parent of `b` once `a->b` is in, and otherwise the cycle
/// `b->c->b`, so the order of the store's refusals is raced too.
#[test]
fn three_racing_parent_links_answer_as_some_order_of_them_would() {
    let _counting = counting();
    run(|| async {
        let Some(server) = migrated().await else {
            return;
        };
        let store = store_on(&server).await;
        let p = LinkKind::ParentOf;
        let (outcomes, overlapped, gave_ups) = race_three(
            &server,
            &store,
            0,
            &[(p, 1, 2), (p, 3, 0)],
            [(p, 0, 1), (p, 2, 3), (p, 2, 1)],
        )
        .await;
        eprintln!("three racing parent links: {outcomes:?}, {overlapped} runs conflicted");
        assert!(overlapped > 0, "no run's links overlapped");
        gave_ups.report("three racing parent links");
    });
}

/// Three parents race for one child: one links, and the other two are second parents, or give
/// up.
#[test]
fn three_parents_racing_for_one_child_give_it_one() {
    let _counting = counting();
    run(|| async {
        let Some(server) = migrated().await else {
            return;
        };
        let store = store_on(&server).await;
        let p = LinkKind::ParentOf;
        let (outcomes, overlapped, gave_ups) =
            race_three(&server, &store, 0, &[], [(p, 0, 3), (p, 1, 3), (p, 2, 3)]).await;
        eprintln!("three parents for one child: {outcomes:?}, {overlapped} runs conflicted");
        assert!(overlapped > 0, "no run's links overlapped");
        // `race_three` saw one parent stored in every run. At most one racer was told it is
        // the parent, and exactly one unless the winner's deadline passed on its commit.
        for answers in outcomes.keys() {
            let linked = answers.iter().filter(|a| **a == Answer::Linked).count();
            assert!(
                linked == 1 || (linked == 0 && answers.contains(&Answer::TimedOut)),
                "{answers:?}"
            );
        }
        gave_ups.report("three parents for one child");
    });
}
