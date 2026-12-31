//! The concurrency suite (docs/testing.md, "The concurrency tests in detail"; roadmap task T2),
//! against a real `surreal start` (4.0.1) on SurrealKV, T1's `ScratchServer` provisioned as
//! production is, with the store signed in as `musterd`:
//!
//! - **The claim race.** 100 tasks and 20 clients, each its own connection, claiming, repeating
//!   and releasing as fast as they can for 60 seconds. Every call is recorded with
//!   `muster_testkit::history`, and each task's history must be linearizable against the
//!   sequential model of a task's claims ([`TaskClaims`]); afterwards each task's events show
//!   one claim at a time, the epochs counting up by one, and the task as stored is the state
//!   the linearization ends in.
//! - **P0.5's 20-way race on one task**, run many times in two modes: the racers released
//!   together before `begin`, and every racer held after its read and write until all twenty
//!   have read `open`, the harder case. One winner every time, nineteen losers that name it in
//!   a refusal or return Busy, and each race's history linearizable.
//! - **Racing links.** `a->b` and `c->d` added at once while `b->c` and `d->a` exist, both held
//!   after their walk of the graph and their write until both have: exactly one links, every
//!   run, and the two answers are linearizable against a model of the graph. The loser is
//!   refused as a cycle, or gives up, busy or past the store's deadline ([`gave_up`]). The control,
//!   the same two transactions by hand without the walk's locks, closes the cycle
//!   every run, and the same check rejects every one of its histories. Three links that close a
//!   ring of six together leave it open too, and links that share no task, and reach none of
//!   each other's, both commit their first attempt. `link_race` adds rings of 2 to 8 racing
//!   links, bursts of random links, unlinks, creates and imports, and what the walk's lock
//!   conflicts with.
//! - **A claim against a new blocker**, `link a blocks b` and `reopen a`, each racing a claim
//!   of `b` with both held after their write until both have: they always conflict, and the
//!   answers are those of one commit order ([`judge`]), or the loser gives up, busy or past
//!   the store's deadline, and the database agrees ([`settle`]). The control writes the change
//!   by hand without `b`'s `rev` bump, and [`judge`] finds the write skew in every run.
//!
//! **Why holding inside the transaction proves the race.** A write's `respond` runs after it
//! has read, decided and written, and before it commits ([`muster_store::Respond`]). A racer
//! that holds there until the others arrive has a snapshot taken before anyone committed, so
//! the race is certain, not likely (rule 17), and a retry shows in a second `respond` call.
//!
//! **Long runs.** `MUSTER_CONCURRENCY_LONG=1` runs the nightly sizes ([`Scale`]).
//!
//! Each test skips, with a message, when there is no `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#[path = "support/gate.rs"]
mod gate;
#[path = "support/gave_up.rs"]
mod gave_up;
#[path = "support/runtime.rs"]
mod runtime;

use core::fmt::Write as _;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Instant;

use gate::{Attempts, Gate};
use gave_up::{GaveUp, GaveUps};
use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, ClaimEpoch, ClaimToken, Credential, IdempotencyKey, Lease, Link, LinkKind, NotReady,
    Outcome, Priority, ProjectName, Repeat, Revision, Status, Task, TaskId, TaskKind, Title,
};
use muster_store::migrate;
use muster_store::{
    ClaimGranted, ClaimRequest, ClaimTarget, CloseRequest, ConnectOptions, Connection, Credentials,
    NewTask, Password, RequestHash, Store, StoreError, StoreResult, StoredResponse, SurrealStore,
    WriteContext, Written,
};
use muster_testkit::history::{
    Client, Completion, History, Model, Recorder, TaskAnswer, TaskCall, TaskClaims, TaskState,
    check,
};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use runtime::run;
use serde_json::Value as Json;
use surrealdb::Surreal;
use surrealdb::engine::any::{self, Any};
use surrealdb::opt::auth;
use surrealdb::types::{Array, QueryError, RecordId, SurrealValue, Value};

// ---------------------------------------------------------------------------------------------
// Sizes
// ---------------------------------------------------------------------------------------------

/// How big each test runs: per commit, or nightly with `MUSTER_CONCURRENCY_LONG=1`.
struct Scale {
    /// How long the claim race over 100 tasks runs.
    race_for: Duration,
    /// How many 20-way races on one task, in each mode.
    races: u32,
    /// How many runs of the racing links.
    links: u32,
    /// How many runs of each size of ring that racing links would close.
    rings: u32,
    /// How many bursts of random writes to the graph.
    bursts: u32,
    /// How many runs of each claim against a new blocker.
    blockers: u32,
    /// How many runs of each control.
    controls: u32,
}

fn scale() -> Scale {
    if std::env::var_os("MUSTER_CONCURRENCY_LONG").is_some_and(|v| v == "1") {
        Scale {
            race_for: Duration::from_secs(600),
            races: 2000,
            links: 10_000,
            rings: 100,
            bursts: 600,
            blockers: 1000,
            controls: 500,
        }
    } else {
        Scale {
            race_for: Duration::from_secs(60),
            races: 200,
            links: 200,
            rings: 20,
            bursts: 60,
            blockers: 200,
            controls: 100,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The server, the store and its clients
// ---------------------------------------------------------------------------------------------

/// The project every task of the suite is in.
const PROJECT: &str = "race";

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

/// A store as `musterd`, on a connection of its own: one client.
async fn client(server: &ScratchServer) -> SurrealStore {
    SurrealStore::open(as_user(server, server.musterd().unwrap()))
        .await
        .unwrap()
}

/// `n` clients, each on its own connection, as `n` processes would be.
async fn clients(server: &ScratchServer, n: usize) -> Vec<SurrealStore> {
    let mut all = Vec::with_capacity(n);
    for _ in 0..n {
        all.push(client(server).await);
    }
    all
}

/// A server on SurrealKV migrated by `muster_admin`, with project [`PROJECT`], and a store on
/// it; `None` to skip.
async fn setup() -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::SurrealKv).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = client(&server).await;
    let _ = fresh(
        store
            .create_project(
                &at("mac:orch", Timestamp::now()),
                PROJECT.parse().unwrap(),
                ProjectName::new(PROJECT).unwrap(),
                &response,
            )
            .await
            .unwrap(),
    );
    Some((server, store))
}

/// The SDK signed in as `musterd`, for the controls written by hand.
async fn by_hand(server: &ScratchServer) -> Surreal<Any> {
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
    db
}

/// The first statement's result of `query`, run as root.
async fn one(server: &ScratchServer, query: &str) -> Json {
    server.sql(query).await.unwrap().swap_remove(0)
}

fn record(id: &TaskId) -> String {
    format!("task:['{}', {}]", id.project, id.number)
}

fn task_record(id: &TaskId) -> RecordId {
    let key: Array = vec![
        Value::String(id.project.as_str().to_owned()),
        i64::from(id.number.get()).into_value(),
    ]
    .into();
    RecordId::new("task", key)
}

/// Every event about `id`, in its history's order: each verb and its `after`.
async fn events(server: &ScratchServer, id: &TaskId) -> Vec<(String, Json)> {
    one(
        server,
        &format!(
            "SELECT verb, after FROM event WHERE task = {} ORDER BY task_rev, task_seq;",
            record(id)
        ),
    )
    .await
    .as_array()
    .unwrap()
    .iter()
    .map(|e| (e["verb"].as_str().unwrap().to_owned(), e["after"].clone()))
    .collect()
}

fn verbs(events: &[(String, Json)]) -> Vec<&str> {
    events.iter().map(|(v, _)| v.as_str()).collect()
}

fn is_conflict(e: &surrealdb::Error) -> bool {
    matches!(e.query_details(), Some(QueryError::TransactionConflict))
}

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

fn racer(n: usize) -> AgentId {
    agent(&format!("mac:racer-{n:02}"))
}

/// A request from `who` at `now`, with a key no other request in the process uses.
fn at(who: &str, now: Timestamp) -> WriteContext {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    WriteContext {
        agent: agent(who),
        idempotency: IdempotencyKey::new(format!("c-{:08}", KEYS.fetch_add(1, Ordering::Relaxed)))
            .unwrap(),
        request_hash: RequestHash([3; 32]),
        now,
    }
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    }
}

/// A claim's answer as `musterd` keeps it: the token, which a repeat of the request gets back.
fn granted(g: &ClaimGranted) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: g.token.expose().as_bytes().to_vec(),
    }
}

fn fresh<T: core::fmt::Debug>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(r) => panic!("replayed, not written: {r:?}"),
    }
}

/// A claim of `id` with a lease of an hour, which no test outlives.
fn by_id(id: &TaskId) -> ClaimRequest {
    ClaimRequest {
        target: ClaimTarget::Task(id.clone()),
        lease: Lease::new(SignedDuration::from_secs(3600)).unwrap(),
    }
}

async fn create(store: &SurrealStore, title: &str) -> TaskId {
    let task = NewTask {
        project: PROJECT.parse().unwrap(),
        title: Title::new(title).unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    };
    fresh(
        store
            .create_task(&at("mac:orch", Timestamp::now()), task, &response)
            .await
            .unwrap(),
    )
    .id
}

/// A claim's result as the model's answer; `None` when nobody can tell whether it took effect.
fn claim_answer(result: &StoreResult<Written<ClaimGranted>>) -> Option<TaskAnswer> {
    Some(match result {
        Ok(Written::Fresh(g)) => TaskAnswer::Granted {
            token: g.token.clone(),
            epoch: g.epoch,
            repeat: g.repeat,
        },
        Err(StoreError::AlreadyClaimed { holder }) => TaskAnswer::AlreadyClaimed {
            holder: holder.clone(),
        },
        Err(StoreError::Busy) => TaskAnswer::Busy,
        Err(StoreError::Unavailable(_)) => return None,
        other => panic!("a claim answered {other:?}"),
    })
}

/// A release's result as the model's answer; `None` when nobody can tell whether it took
/// effect.
fn release_answer(result: &StoreResult<Written<Task>>) -> Option<TaskAnswer> {
    Some(match result {
        Ok(Written::Fresh(_)) => TaskAnswer::Released,
        Err(StoreError::LeaseLost(_)) => TaskAnswer::LeaseLost,
        Err(StoreError::Busy) => TaskAnswer::Busy,
        Err(StoreError::Unavailable(_)) => return None,
        other => panic!("a release answered {other:?}"),
    })
}

// ---------------------------------------------------------------------------------------------
// Checking a claim race's history
// ---------------------------------------------------------------------------------------------

type ClaimHistory = History<(TaskId, TaskCall), TaskAnswer>;

/// Checks each task's part of `history` against [`TaskClaims`], and returns the state each
/// task's linearization ends in.
fn linearizable(history: ClaimHistory) -> BTreeMap<TaskId, TaskState> {
    let mut ends = BTreeMap::new();
    for (task, part) in history.split_by(|input| input) {
        let found = check(&TaskClaims, &part)
            .unwrap_or_else(|e| panic!("{task}'s history: {}", e.explain(&part)));
        let mut state = TaskClaims.init();
        for i in found.order {
            let op = &part.operations()[i];
            state = match &op.completion {
                Completion::Returned { output, .. } => TaskClaims.step(&state, &op.input, output),
                Completion::Unknown => TaskClaims.step_unseen(&state, &op.input),
            }
            .expect("the linearization found steps through the model");
        }
        ends.insert(task, state);
    }
    ends
}

/// `id` as stored is `end`, the state its history's linearization ends in.
async fn stored_as(store: &SurrealStore, id: &TaskId, end: &TaskState) {
    let task = store.task(id).await.unwrap();
    assert_eq!(task.claim_epoch(), end.epoch, "{id}'s epoch");
    match (&end.holder, task.claim()) {
        (None, None) => assert_eq!(task.status(), Status::Open, "{id}"),
        (Some(h), Some(c)) => {
            assert_eq!(c.agent, h.agent, "{id}'s holder");
            if let Some(token) = &h.token {
                assert_eq!(&c.token, token, "{id}'s token");
            }
        }
        (h, c) => panic!("{id}: the history ends held by {h:?}, the store holds {c:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// The claim race: 100 tasks, 20 clients
// ---------------------------------------------------------------------------------------------

const TASKS: usize = 100;
const CLIENTS: usize = 20;
/// How many tasks a client holds at most before it releases its oldest.
const HOLDS: usize = 3;

/// What happened in the race, beyond the history.
#[derive(Debug, Default)]
struct Tally {
    claims: u32,
    granted: u32,
    repeats: u32,
    refused: u32,
    /// Refusals of claims that had decided to take the task and written it: each lost a race
    /// at its commit, and its retry saw the winner.
    lost_at_commit: u32,
    releases: u32,
    stale_releases: u32,
    busy: u32,
    unknown: u32,
}

impl Tally {
    fn add(&mut self, other: &Self) {
        self.claims += other.claims;
        self.granted += other.granted;
        self.repeats += other.repeats;
        self.refused += other.refused;
        self.lost_at_commit += other.lost_at_commit;
        self.releases += other.releases;
        self.stale_releases += other.stale_releases;
        self.busy += other.busy;
        self.unknown += other.unknown;
    }
}

/// One client of the race: its agent, its connection, and the record of its calls.
struct RaceClient {
    me: AgentId,
    client: Client,
    store: SurrealStore,
    recorder: Recorder<(TaskId, TaskCall), TaskAnswer>,
}

impl RaceClient {
    /// Releases `task` with `token`, recording the call; `None` when nobody can tell whether
    /// it took effect.
    async fn release(&self, task: &TaskId, token: &ClaimToken) -> Option<TaskAnswer> {
        let call = self.recorder.invoke(
            self.client,
            (
                task.clone(),
                TaskCall::Release {
                    agent: self.me.clone(),
                    token: token.clone(),
                },
            ),
        );
        let ctx = at(&self.me.to_string(), Timestamp::now());
        let result = self.store.release(&ctx, task, token, None, &response).await;
        let answer = release_answer(&result);
        match answer.clone() {
            Some(a) => call.returned(a),
            None => call.unknown(),
        }
        answer
    }

    /// Claims `task`, recording the call: its answer, and how many times it decided to take
    /// the task and wrote it.
    async fn claim(&self, task: &TaskId) -> (Option<TaskAnswer>, u32) {
        let attempts = Attempts::new(None);
        let a = Arc::clone(&attempts);
        let respond = move |g: &ClaimGranted| {
            a.wrote();
            granted(g)
        };
        let call = self.recorder.invoke(
            self.client,
            (
                task.clone(),
                TaskCall::Claim {
                    agent: self.me.clone(),
                },
            ),
        );
        let ctx = at(&self.me.to_string(), Timestamp::now());
        let result = self.store.claim(&ctx, by_id(task), &respond).await;
        let answer = claim_answer(&result);
        match answer.clone() {
            Some(a) => call.returned(a),
            None => call.unknown(),
        }
        (answer, attempts.calls())
    }
}

/// One client of the race, `n`: until `until`, it claims a random task, repeats a claim of a
/// task it holds, releases one, or releases with a token it already gave back, recording
/// every call.
async fn race_client(n: usize, c: RaceClient, tasks: Arc<Vec<TaskId>>, until: Instant) -> Tally {
    let mut rng = fastrand::Rng::with_seed(u64::try_from(n).unwrap());
    let mut held: Vec<(TaskId, ClaimToken)> = Vec::new();
    let mut dead: Vec<(TaskId, ClaimToken)> = Vec::new();
    let mut tally = Tally::default();
    while Instant::now() < until {
        let roll = rng.u32(0..10);
        let release = if held.len() > HOLDS || (roll < 3 && !held.is_empty()) {
            Some((held.remove(rng.usize(0..held.len())), true))
        } else if roll == 3 && !dead.is_empty() {
            Some((dead[rng.usize(0..dead.len())].clone(), false))
        } else {
            None
        };
        if let Some(((task, token), live)) = release {
            if live {
                tally.releases += 1;
            } else {
                tally.stale_releases += 1;
            }
            match c.release(&task, &token).await {
                Some(TaskAnswer::Released) => dead.push((task, token)),
                Some(TaskAnswer::LeaseLost) => {}
                Some(TaskAnswer::Busy) => {
                    tally.busy += 1;
                    if live {
                        held.push((task, token));
                    }
                }
                None => tally.unknown += 1,
                Some(other) => panic!("a release answered {other:?}"),
            }
            continue;
        }
        // A repeat of a claim it holds, or a claim of any task.
        let task = if roll == 4 && !held.is_empty() {
            held[rng.usize(0..held.len())].0.clone()
        } else {
            tasks[rng.usize(0..tasks.len())].clone()
        };
        tally.claims += 1;
        match c.claim(&task).await {
            (
                Some(TaskAnswer::Granted {
                    token,
                    repeat: Repeat::New,
                    ..
                }),
                _,
            ) => {
                tally.granted += 1;
                held.push((task, token));
            }
            (
                Some(TaskAnswer::Granted {
                    repeat: Repeat::AlreadyYours,
                    ..
                }),
                _,
            ) => tally.repeats += 1,
            (Some(TaskAnswer::AlreadyClaimed { .. }), calls) => {
                tally.refused += 1;
                if calls > 0 {
                    tally.lost_at_commit += 1;
                }
            }
            (Some(TaskAnswer::Busy), _) => tally.busy += 1,
            (None, _) => tally.unknown += 1,
            (Some(other), _) => panic!("a claim answered {other:?}"),
        }
    }
    tally
}

/// docs/testing.md's claim race: 100 tasks, 20 clients each claiming as fast as it can. Every
/// task's history is linearizable, its events show one claim at a time with the epochs
/// counting up by one, and it is stored as its linearization ends.
#[test]
fn the_claim_race_over_a_hundred_tasks_is_linearizable() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let scale = scale();
        let mut tasks = Vec::with_capacity(TASKS);
        for n in 0..TASKS {
            tasks.push(create(&store, &format!("task {n}")).await);
        }
        let tasks = Arc::new(tasks);
        let recorder = Recorder::new();
        let until = Instant::now() + scale.race_for;
        let mut racing = Vec::new();
        for (n, store) in clients(&server, CLIENTS).await.into_iter().enumerate() {
            let c = RaceClient {
                me: racer(n),
                client: Client(u32::try_from(n).unwrap()),
                store,
                recorder: recorder.clone(),
            };
            racing.push(tokio::spawn(race_client(n, c, Arc::clone(&tasks), until)));
        }
        let mut tally = Tally::default();
        for r in racing {
            tally.add(&r.await.unwrap());
        }
        let history = recorder.history();
        eprintln!("the claim race: {} calls, {tally:?}", history.len());
        let checking = Instant::now();
        let ends = linearizable(history.clone());
        eprintln!("checked in {:?}", checking.elapsed());

        // Each task's grants, by epoch, from the history.
        let mut grants: BTreeMap<(TaskId, ClaimEpoch), AgentId> = BTreeMap::new();
        // Every new claim's token, over all tasks: [`TaskClaims`] doesn't ask for a token it
        // hasn't seen, so a token given twice would let a dead token release a live claim
        // unseen.
        let mut tokens: HashSet<ClaimToken> = HashSet::new();
        let mut unknown: BTreeSet<TaskId> = BTreeSet::new();
        for op in history.operations() {
            let (task, call) = &op.input;
            match (&op.completion, call) {
                (
                    Completion::Returned {
                        output:
                            TaskAnswer::Granted {
                                token,
                                epoch,
                                repeat: Repeat::New,
                            },
                        ..
                    },
                    TaskCall::Claim { agent },
                ) => {
                    let earlier = grants.insert((task.clone(), *epoch), agent.clone());
                    assert_eq!(earlier, None, "{task} granted twice at {epoch:?}");
                    assert!(tokens.insert(token.clone()), "{task}: a token given twice");
                }
                (Completion::Unknown, _) => {
                    unknown.insert(task.clone());
                }
                _ => {}
            }
        }

        for id in tasks.iter() {
            let end = ends.get(id).cloned().unwrap_or(TaskState {
                holder: None,
                epoch: ClaimEpoch::NEVER,
            });
            stored_as(&store, id, &end).await;
            // One claim at a time: claimed and released alternate, and each claim's epoch is
            // the one before it plus one, held by the agent the history granted it to.
            let events = events(&server, id).await;
            let mut expected = ClaimEpoch::NEVER;
            for (k, (verb, after)) in events.iter().enumerate() {
                let want = match k {
                    0 => "created",
                    k if k % 2 == 1 => "claimed",
                    _ => "released",
                };
                assert_eq!(verb, want, "{id}: {:?}", verbs(&events));
                if verb == "claimed" {
                    expected = expected.next().unwrap();
                    let epoch = after["claim"]["epoch"].as_u64().unwrap();
                    assert_eq!(epoch, u64::from(expected.get()), "{id}");
                    let holder = after["claim"]["agent"].as_str().unwrap();
                    if let Some(granted_to) = grants.get(&(id.clone(), expected)) {
                        assert_eq!(holder, granted_to.to_string(), "{id} at {epoch}");
                    } else {
                        assert!(unknown.contains(id), "{id}'s claim {epoch} is in no answer");
                    }
                }
            }
            assert_eq!(expected, end.epoch, "{id}: every claim is in its events");
        }
        // The race happened: claims lost at their commit to another claim of the same task.
        assert!(tally.lost_at_commit > 0, "{tally:?}");
        assert!(tally.granted > 0 && tally.releases > 0 && tally.stale_releases > 0);
        assert!(tally.repeats > 0, "{tally:?}");
    });
}

// ---------------------------------------------------------------------------------------------
// P0.5's 20-way race on one task
// ---------------------------------------------------------------------------------------------

/// Twenty clients claim a new task at once, released together before `begin`, or, with
/// `hold`, each held after its read and write until all twenty have. Each race checks one
/// winner, nineteen losers (refused with the winner's name or Busy), the task as stored, and
/// its events, and records its calls in `recorder`. Returns how many racers decided to take the
/// task and wrote it, and how many losers decided again on a retry.
async fn twenty_way(
    server: &ScratchServer,
    store: &SurrealStore,
    racers: &[SurrealStore],
    hold: bool,
    recorder: &Recorder<(TaskId, TaskCall), TaskAnswer>,
) -> (u32, u32) {
    let id = create(store, "race").await;
    let start = Arc::new(tokio::sync::Barrier::new(racers.len()));
    let gate = hold.then(|| Gate::new(racers.len()));
    let mut racing = Vec::new();
    for (n, s) in racers.iter().enumerate() {
        let (s, id, start, recorder) =
            (s.clone(), id.clone(), Arc::clone(&start), recorder.clone());
        let attempts = Attempts::new(gate.as_ref());
        racing.push(tokio::spawn(async move {
            let me = racer(n);
            let a = Arc::clone(&attempts);
            let respond = move |g: &ClaimGranted| {
                a.wrote();
                granted(g)
            };
            start.wait().await;
            let call = recorder.invoke(
                Client(u32::try_from(n).unwrap()),
                (id.clone(), TaskCall::Claim { agent: me.clone() }),
            );
            let result = s
                .claim(&at(&me.to_string(), Timestamp::now()), by_id(&id), &respond)
                .await;
            match claim_answer(&result) {
                Some(a) => call.returned(a),
                None => call.unknown(),
            }
            (me, result, attempts.calls())
        }));
    }
    let mut winners = Vec::new();
    let mut refused = Vec::new();
    let mut busy = 0;
    let mut decided = 0;
    let mut again = 0;
    for r in racing {
        let (me, result, calls) = r.await.unwrap();
        decided += calls.min(1);
        // A loser's retry can begin before the winner's commit is visible and conflict again.
        again += u32::from(result.is_err() && calls > 1);
        match result {
            Ok(w) => winners.push((me, fresh(w), calls)),
            Err(StoreError::AlreadyClaimed { holder }) => refused.push((me, holder)),
            // A conflict can outlast the retries. Busy is safe to retry (exit 5, docs/cli-and-api.md).
            Err(StoreError::Busy) => busy += 1,
            Err(e) => panic!("{me}: {e:?}"),
        }
    }
    assert_eq!(winners.len(), 1, "{id}: {winners:?}");
    let (winner, g, calls) = &winners[0];
    assert_eq!((g.epoch.get(), g.repeat), (1, Repeat::New));
    assert_eq!(*calls, 1, "the winner committed its first attempt");
    assert_eq!(refused.len() + busy, racers.len() - 1);
    for (me, holder) in &refused {
        assert_eq!(holder, winner, "{me} names the winner");
    }
    // Both kinds of loser must leave the task and event log with just the winner's write.
    let task = store.task(&id).await.unwrap();
    let c = task.claim().unwrap();
    assert_eq!((&c.agent, &c.token), (winner, &g.token));
    assert_eq!(task.claim_epoch(), g.epoch);
    assert_eq!(task.rev, Revision::FIRST.next().unwrap());
    let events = events(server, &id).await;
    assert_eq!(verbs(&events), ["created", "claimed"]);
    let after = &events[1].1;
    assert_eq!(after["claim"]["agent"], winner.to_string());
    assert_eq!(after["claim"]["epoch"], g.epoch.get());
    (decided, again)
}

async fn twenty_way_races(hold: bool) {
    let Some((server, store)) = setup().await else {
        return;
    };
    let scale = scale();
    let apart = clients(&server, CLIENTS).await;
    // All twenty on one connection, each transaction on a session of its own, as `musterd`'s
    // requests are.
    let shared = vec![client(&server).await; CLIENTS];
    let recorder = Recorder::new();
    let mut overlapped = 0;
    let mut decided_per_race: BTreeMap<u32, u32> = BTreeMap::new();
    let mut again = 0;
    for n in 0..scale.races {
        // One race in five is on the shared connection.
        let racers = if n % 5 == 0 { &shared } else { &apart };
        let (decided, decided_again) = twenty_way(&server, &store, racers, hold, &recorder).await;
        again += decided_again;
        if hold {
            // Every racer read `open`, wrote its claim and reached its commit.
            assert_eq!(decided, u32::try_from(CLIENTS).unwrap());
        }
        if decided > 1 {
            overlapped += 1;
        }
        *decided_per_race.entry(decided).or_default() += 1;
    }
    let history = recorder.history();
    let _ = linearizable(history);
    eprintln!(
        "{} races of {CLIENTS}, hold {hold}: racers that decided and wrote, per race: \
         {decided_per_race:?}; losers that decided again on a retry: {again}",
        scale.races
    );
    // The race happened: in most runs, more than one racer read `open`, wrote its claim and
    // reached its commit.
    assert!(
        overlapped * 2 > scale.races,
        "only {overlapped} of {} races overlapped",
        scale.races
    );
}

#[test]
fn twenty_racers_released_before_begin_give_one_winner_every_time() {
    run(|| twenty_way_races(false));
}

#[test]
fn twenty_racers_that_all_read_open_before_anyone_commits_give_one_winner_every_time() {
    run(|| twenty_way_races(true));
}

// ---------------------------------------------------------------------------------------------
// Racing links
// ---------------------------------------------------------------------------------------------

/// The `blocks` edges between a run's four tasks, as indexes into them.
type Edges = BTreeSet<(usize, usize)>;

/// What a link is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::enum_variant_names,
    reason = "`Linked::Linked` is the answer that linked, as `Linked::Cycle` is the refusal"
)]
enum Linked {
    Linked,
    Cycle,
    /// Its conflicts outlasted the retries; nothing was written.
    Busy,
}

/// The sequential model of `link ... blocks ...` over four tasks: an edge is added unless it
/// would close a cycle.
struct Blocks {
    initial: Edges,
}

fn reaches(edges: &Edges, start: usize, goal: usize) -> bool {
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

impl Model for Blocks {
    type Input = (usize, usize);
    type Output = Linked;
    type State = Edges;

    fn init(&self) -> Edges {
        self.initial.clone()
    }

    fn step(&self, edges: &Edges, &(from, to): &(usize, usize), output: &Linked) -> Option<Edges> {
        let cycle = reaches(edges, to, from);
        match output {
            Linked::Linked if !cycle && !edges.contains(&(from, to)) => {
                let mut after = edges.clone();
                after.insert((from, to));
                Some(after)
            }
            Linked::Cycle if cycle => Some(edges.clone()),
            Linked::Busy => Some(edges.clone()),
            _ => None,
        }
    }

    fn step_unseen(&self, edges: &Edges, &(from, to): &(usize, usize)) -> Option<Edges> {
        let mut after = edges.clone();
        if !reaches(edges, to, from) {
            after.insert((from, to));
        }
        Some(after)
    }

    fn changes_nothing(&self, _: &(usize, usize), output: &Linked) -> bool {
        matches!(output, Linked::Cycle | Linked::Busy)
    }
}

/// The square of docs/concurrency.md: `b->c` and `d->a`, indexes 0 to 3 for `a` to `d`.
fn square_edges() -> Edges {
    BTreeSet::from([(1, 2), (3, 0)])
}

/// Run `run`'s four tasks, `a`, `b`, `c` and `d`, with `b->c` and `d->a`, written by root.
async fn square(server: &ScratchServer, run: u32) -> [TaskId; 4] {
    let ids: [TaskId; 4] = core::array::from_fn(|i| {
        format!("{PROJECT}-{}", run * 4 + 1 + u32::try_from(i).unwrap())
            .parse()
            .unwrap()
    });
    let mut sql = String::new();
    for t in &ids {
        write!(
            sql,
            "CREATE {} SET project = project:{PROJECT}, title = '{t}';",
            record(t)
        )
        .unwrap();
    }
    let [a, b, c, d] = &ids;
    write!(
        sql,
        "RELATE {}->blocks->{}; RELATE {}->blocks->{};",
        record(b),
        record(c),
        record(d),
        record(a)
    )
    .unwrap();
    server.sql(&sql).await.unwrap();
    ids
}

/// How many of the two racing edges `a->b` and `c->d` are stored: both close the cycle.
async fn racing_edges(server: &ScratchServer, [a, b, c, d]: &[TaskId; 4]) -> usize {
    one(
        server,
        &format!(
            "SELECT VALUE id FROM blocks WHERE (in = {} AND out = {}) OR (in = {} AND out = {});",
            record(a),
            record(b),
            record(c),
            record(d)
        ),
    )
    .await
    .as_array()
    .unwrap()
    .len()
}

/// Whether the `blocks` edge `from->to` is stored.
async fn blocks_edge(server: &ScratchServer, from: &TaskId, to: &TaskId) -> bool {
    let found = one(
        server,
        &format!(
            "SELECT VALUE id FROM blocks WHERE in = {} AND out = {};",
            record(from),
            record(to)
        ),
    )
    .await;
    !found.as_array().unwrap().is_empty()
}

/// The two racing links' history: `a->b` by client 0 and `c->d` by client 1, each with its
/// answer and the ticks it was invoked and answered at.
type LinkHistory = History<(usize, usize), Linked>;

/// Whether a run's answers are some order's: the history's linearizability under [`Blocks`].
fn link_order(history: &LinkHistory) -> Result<(), String> {
    check(
        &Blocks {
            initial: square_edges(),
        },
        history,
    )
    .map(|_| ())
    .map_err(|e| e.explain(history))
}

/// docs/concurrency.md's racing links, through the store: `a->b` and `c->d`, each held after
/// its walk of the graph and its write until both have, so both decided to link on a snapshot
/// without the other's edge. Exactly one links and the other's retry finds the cycle, every
/// run, and the answers are linearizable under [`Blocks`]. The loser may give up instead; its
/// edge isn't stored then either, unless its deadline passed on its commit, and it is the one
/// that linked.
#[test]
fn racing_links_through_the_store_link_exactly_one_every_time() {
    run(|| async {
        let Some((server, _store)) = setup().await else {
            return;
        };
        let scale = scale();
        let racers = clients(&server, 2).await;
        let mut outcomes: BTreeMap<String, u32> = BTreeMap::new();
        let mut gave_ups = GaveUps::default();
        let started = Instant::now();
        for run in 0..scale.links {
            let ids = square(&server, run).await;
            let gate = Gate::new(2);
            let recorder = Recorder::new();
            let mut racing = Vec::new();
            for (n, (from, to)) in [(0, 1), (2, 3)].into_iter().enumerate() {
                let (s, recorder) = (racers[n].clone(), recorder.clone());
                let attempts = Attempts::new(Some(&gate));
                let link = Link::new(LinkKind::Blocks, ids[from].clone(), ids[to].clone()).unwrap();
                racing.push(tokio::spawn(async move {
                    let a = Arc::clone(&attempts);
                    let respond = move |l: &Link| {
                        a.wrote();
                        response(l)
                    };
                    let call = recorder.invoke(Client(u32::try_from(n).unwrap()), (from, to));
                    let result = s
                        .link(&at("mac:orch", Timestamp::now()), link, &respond)
                        .await;
                    attempts.finished();
                    // `None` past the deadline, when nobody can tell whether it linked.
                    let (answer, gave_up) = match &result {
                        Ok(Written::Fresh(_)) => (Some(Linked::Linked), None),
                        Err(StoreError::Cycle) => (Some(Linked::Cycle), None),
                        Err(e) => match GaveUp::from_error(e) {
                            Some(GaveUp::Busy) => (Some(Linked::Busy), Some(GaveUp::Busy)),
                            Some(GaveUp::TimedOut) => (None, Some(GaveUp::TimedOut)),
                            None => panic!("run {run}: {e:?}"),
                        },
                        other => panic!("run {run}: {other:?}"),
                    };
                    match answer {
                        Some(a) => call.returned(a),
                        None => call.unknown(),
                    }
                    (from, to, answer, gave_up, attempts.calls())
                }));
            }
            let mut done = Vec::new();
            for r in racing {
                done.push(r.await.unwrap());
            }
            gave_ups.count(done.iter().filter_map(|d| d.3)).await;
            let answers: Vec<Option<Linked>> = done.iter().map(|d| d.2).collect();
            for &(from, to, answer, gave_up, calls) in &done {
                // Both decided to link on their first attempt, held at the gate: the race
                // happened. The first to commit ran once; the other's retry found the cycle,
                // perhaps after deciding again on a retry that began before the first's commit
                // showed.
                assert!(calls >= 1 || gave_up.is_some(), "run {run}");
                let stored = blocks_edge(&server, &ids[from], &ids[to]).await;
                match answer {
                    Some(Linked::Linked) => {
                        assert!(stored, "run {run}: {answers:?}");
                        assert_eq!(calls, 1, "run {run}: the link committed its first attempt");
                    }
                    Some(Linked::Cycle | Linked::Busy) => {
                        assert!(!stored, "run {run}: a loser wrote its edge: {answers:?}");
                    }
                    None => {}
                }
            }
            let history = recorder.history();
            if let Err(why) = link_order(&history) {
                panic!("run {run}: {answers:?}: {why}");
            }
            // Exactly one, so a run in which both gave up and neither linked fails.
            assert_eq!(
                racing_edges(&server, &ids).await,
                1,
                "run {run}: {answers:?}"
            );
            *outcomes.entry(format!("{answers:?}")).or_default() += 1;
        }
        eprintln!(
            "racing links: {} runs in {:?}: {outcomes:?}",
            scale.links,
            started.elapsed()
        );
        gave_ups.report("racing links through the store");
    });
}

/// Run `run`'s six tasks, with `edges` of `blocks` between them, by their indexes.
async fn six(server: &ScratchServer, run: u32, edges: &[(usize, usize)]) -> [TaskId; 6] {
    let ids: [TaskId; 6] = core::array::from_fn(|i| {
        format!("{PROJECT}-{}", run * 6 + 1 + u32::try_from(i).unwrap())
            .parse()
            .unwrap()
    });
    let mut sql = String::new();
    for t in &ids {
        write!(
            sql,
            "CREATE {} SET project = project:{PROJECT}, title = '{t}';",
            record(t)
        )
        .unwrap();
    }
    for (from, to) in edges {
        let (from, to) = (record(&ids[*from]), record(&ids[*to]));
        write!(sql, "RELATE {from}->blocks->{to};").unwrap();
    }
    server.sql(&sql).await.unwrap();
    ids
}

/// Links each pair of `ids` in `racers` as `blocks` at once, each held after its write until all
/// have written, and returns each one's answer (`None` past its deadline) with how many times it
/// decided to link.
async fn race_blocks(
    clients: &[SurrealStore],
    ids: &[TaskId],
    racers: &[(usize, usize)],
) -> Vec<(Option<Linked>, u32)> {
    let gate = Gate::new(racers.len());
    let mut racing = Vec::new();
    for (client, (from, to)) in clients.iter().zip(racers) {
        let store = client.clone();
        let link = Link::new(LinkKind::Blocks, ids[*from].clone(), ids[*to].clone()).unwrap();
        let attempts = Attempts::new(Some(&gate));
        racing.push(tokio::spawn(async move {
            let respond = |l: &Link| {
                attempts.wrote();
                response(l)
            };
            let result = store
                .link(&at("mac:orch", Timestamp::now()), link, &respond)
                .await;
            attempts.finished();
            let answer = match result {
                Ok(Written::Fresh(_)) => Some(Linked::Linked),
                Err(StoreError::Cycle) => Some(Linked::Cycle),
                Err(e) => match GaveUp::from_error(&e) {
                    Some(GaveUp::Busy) => Some(Linked::Busy),
                    Some(GaveUp::TimedOut) => None,
                    None => panic!("{e:?}"),
                },
                other => panic!("{other:?}"),
            };
            (answer, attempts.calls())
        }));
    }
    let mut answers = Vec::new();
    for racer in racing {
        answers.push(racer.await.unwrap());
    }
    answers
}

/// Three links that close a ring together, `a->b`, `c->d` and `e->f` where `b->c`, `d->e` and
/// `f->a` exist, all decided before any commits. No two of them close it, and each walk reaches
/// one other's source only, so what keeps the ring open is that the last to commit conflicts with
/// whichever it reaches. Never all three link, and one that is refused is refused as a cycle
/// that is there.
#[test]
fn three_links_that_close_a_ring_together_leave_it_open_every_time() {
    run(|| async {
        let Some((server, _store)) = setup().await else {
            return;
        };
        let racers = clients(&server, 3).await;
        let mut outcomes: BTreeMap<String, u32> = BTreeMap::new();
        for run in 0..scale().links {
            let ids = six(&server, run, &[(1, 2), (3, 4), (5, 0)]).await;
            let pairs = [(0, 1), (2, 3), (4, 5)];
            let answers = race_blocks(&racers, &ids, &pairs).await;
            let mut stored = 0;
            for ((from, to), (answer, _)) in pairs.into_iter().zip(&answers) {
                let landed = blocks_edge(&server, &ids[from], &ids[to]).await;
                stored += usize::from(landed);
                match answer {
                    Some(Linked::Linked) => assert!(landed, "run {run}: {answers:?}"),
                    Some(_) => assert!(!landed, "run {run}: {answers:?}"),
                    None => {}
                }
            }
            assert!(stored < 3, "run {run}: the ring closed: {answers:?}");
            if answers.iter().any(|(a, _)| *a == Some(Linked::Cycle)) {
                assert_eq!(stored, 2, "run {run}: no cycle to refuse: {answers:?}");
            }
            let shown: Vec<_> = answers.iter().map(|(a, _)| *a).collect();
            *outcomes.entry(format!("{shown:?}")).or_default() += 1;
        }
        eprintln!("three links around a ring: {outcomes:?}");
        // Most runs end with two linked and the third refused, not with everyone giving up.
        let settled: u32 = outcomes
            .iter()
            .filter(|(shown, _)| shown.contains("Cycle"))
            .map(|(_, n)| n)
            .sum();
        assert!(settled * 2 > scale().links, "{outcomes:?}");
    });
}

/// Links in unrelated parts of the graph don't contend (GitHub #105): `a->b` and `d->e`, where
/// `b->c` and `e->f` exist, each held after its write until both have written, both commit their
/// first attempt. With one record that every link writes, one of them conflicts every run.
#[test]
fn links_that_reach_none_of_each_others_tasks_both_commit_their_first_attempt() {
    run(|| async {
        let Some((server, _store)) = setup().await else {
            return;
        };
        let racers = clients(&server, 2).await;
        for run in 0..scale().controls {
            let ids = six(&server, run, &[(1, 2), (4, 5)]).await;
            let answers = race_blocks(&racers, &ids, &[(0, 1), (3, 4)]).await;
            // A racer past its deadline on a loaded machine shows nothing either way.
            for (answer, calls) in answers {
                if answer.is_some() {
                    assert_eq!((answer, calls), (Some(Linked::Linked), 1), "run {run}");
                }
            }
        }
    });
}

/// The store's link transaction by hand, without the walk's `FOR UPDATE` locks: walk `blocks` from
/// `to`, relate, bump both ends' `rev`, hold at `gate` until the other racer has written too,
/// and commit.
async fn link_without_the_locks(
    db: &Surreal<Any>,
    from: &TaskId,
    to: &TaskId,
    attempts: &Attempts,
) -> Linked {
    let tx = db.clone().begin().await.unwrap();
    let goal = task_record(from);
    let mut seen = Vec::new();
    let mut frontier = vec![task_record(to)];
    while !frontier.is_empty() {
        if frontier.contains(&goal) {
            tx.cancel().await.unwrap();
            return Linked::Cycle;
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
    tx.query(
        "RELATE $from_task->blocks->$to_task RETURN NONE; \
         UPDATE $from_task SET rev += 1 RETURN NONE; UPDATE $to_task SET rev += 1 RETURN NONE;",
    )
    .bind(("from_task", task_record(from)))
    .bind(("to_task", task_record(to)))
    .await
    .unwrap()
    .check()
    .unwrap();
    attempts.wrote();
    tx.commit().await.unwrap();
    Linked::Linked
}

/// The control: without the walk's locks, the same two racing links both commit and
/// close the cycle, every run, and [`link_order`], the check the store's test passes, rejects
/// every one of those histories. A test that can't see the skew fails loudly.
#[test]
fn without_the_walks_locks_racing_links_close_the_cycle_and_the_check_sees_it() {
    run(|| async {
        let Some((server, _store)) = setup().await else {
            return;
        };
        let scale = scale();
        let db = by_hand(&server).await;
        for run in 0..scale.controls {
            let ids = square(&server, run).await;
            let gate = Gate::new(2);
            let recorder = Recorder::new();
            // Each racer is a task of its own, since one holding at the gate blocks its task.
            let race = |n: u32, from: usize, to: usize| {
                let (db, from_id, to_id) = (db.clone(), ids[from].clone(), ids[to].clone());
                let (gate, recorder) = (Arc::clone(&gate), recorder.clone());
                tokio::spawn(async move {
                    let attempts = Attempts::new(Some(&gate));
                    let call = recorder.invoke(Client(n), (from, to));
                    let answer = link_without_the_locks(&db, &from_id, &to_id, &attempts).await;
                    call.returned(answer);
                    answer
                })
            };
            let (first, second) = (race(0, 0, 1), race(1, 2, 3));
            let answers = (first.await.unwrap(), second.await.unwrap());
            assert_eq!(answers, (Linked::Linked, Linked::Linked), "run {run}");
            assert_eq!(
                racing_edges(&server, &ids).await,
                2,
                "run {run}: the cycle closed"
            );
            assert!(
                link_order(&recorder.history()).is_err(),
                "run {run}: the check sees the skew"
            );
        }
    });
}

// ---------------------------------------------------------------------------------------------
// A claim against a new blocker
// ---------------------------------------------------------------------------------------------

/// How the claim of `b` ended, and how many times it decided to take `b` and wrote it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimSeen {
    Granted(u32),
    /// Refused because a blocker isn't closed.
    Refused(u32),
    /// No answer to judge ([`gave_up`]).
    GaveUp(GaveUp, u32),
}

/// How the change that makes `b` unready ended, and how many times it decided and wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangeSeen {
    Committed(u32),
    /// No answer to judge ([`gave_up`]).
    GaveUp(GaveUp, u32),
}

/// The order a race's answers show, or the write skew.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Verdict {
    /// The claim committed first; the change conflicted and its retry committed: `b` keeps
    /// its claim, and the orchestrator is told.
    ClaimFirst,
    /// The change committed first; the claim conflicted and its retry was refused.
    ChangeFirst,
    /// Both committed their first attempt, on snapshots taken before either committed: no
    /// commit order explains both. The claim may have committed after the change that made
    /// `b` unready.
    Skew,
    /// A racer gave up and its write never landed, so there are no two commits to order.
    Unjudged,
    /// Anything else.
    Other(String),
}

/// docs/testing.md's rule for a claim against a new blocker, for a race in which both writes
/// decided and wrote before either committed: they conflict, so the first to commit ran once
/// and the other ran again, and the answers are those of the commit order that shows.
///
/// The second may decide and write more than twice: its retry can begin before the first's
/// commit shows, read the old state, and conflict again (docs/concurrency.md, "Commit order,
/// visibility and the clock"; seen under load). A claim refused, whatever its attempts, never
/// committed.
fn judge(claim: ClaimSeen, change: ChangeSeen) -> Verdict {
    match (claim, change) {
        (ClaimSeen::Granted(1), ChangeSeen::Committed(n)) if n >= 2 => Verdict::ClaimFirst,
        (ClaimSeen::Refused(_), ChangeSeen::Committed(1)) => Verdict::ChangeFirst,
        (ClaimSeen::Granted(1), ChangeSeen::Committed(1)) => Verdict::Skew,
        other => Verdict::Other(format!("{other:?}")),
    }
}

/// [`judge`] for a race whose racers may have given up, by what the database holds
/// afterwards: whether `b` is claimed (`b_claimed`) and whether the change is stored
/// (`change_stored`). A racer past the store's deadline whose write landed is judged as one
/// that answered. A busy racer wrote nothing and lost to the other's commit, and a claim is
/// refused only over a change that committed.
fn settle(claim: ClaimSeen, change: ChangeSeen, b_claimed: bool, change_stored: bool) -> Verdict {
    let claim = match claim {
        ClaimSeen::GaveUp(GaveUp::TimedOut, n) if b_claimed => ClaimSeen::Granted(n),
        other => other,
    };
    let change = match change {
        ChangeSeen::GaveUp(GaveUp::TimedOut, n) if change_stored => ChangeSeen::Committed(n),
        other => other,
    };
    let wrong = || Verdict::Other(format!("{:?}", (claim, change, b_claimed, change_stored)));
    match (claim, change) {
        (ClaimSeen::GaveUp(..), _) if b_claimed => wrong(),
        (_, ChangeSeen::GaveUp(..)) if change_stored => wrong(),
        (ClaimSeen::GaveUp(GaveUp::Busy, _), _) if !change_stored => wrong(),
        (_, ChangeSeen::GaveUp(GaveUp::Busy, _)) if !b_claimed => wrong(),
        (ClaimSeen::Refused(_), ChangeSeen::GaveUp(..)) => wrong(),
        (ClaimSeen::GaveUp(..), _) | (_, ChangeSeen::GaveUp(..)) => Verdict::Unjudged,
        _ => judge(claim, change),
    }
}

/// A claim of `b` by the store, holding after its write at `gate`.
async fn claim_held(store: &SurrealStore, b: &TaskId, gate: &Arc<Gate>) -> ClaimSeen {
    let attempts = Attempts::new(Some(gate));
    let a = Arc::clone(&attempts);
    let respond = move |g: &ClaimGranted| {
        a.wrote();
        granted(g)
    };
    let result = store
        .claim(&at("mac:w-build-3", Timestamp::now()), by_id(b), &respond)
        .await;
    attempts.finished();
    match result {
        Ok(w) => {
            let _ = fresh(w);
            ClaimSeen::Granted(attempts.calls())
        }
        Err(StoreError::NotReady(NotReady::WaitingOnBlockers { open: 1 })) => {
            ClaimSeen::Refused(attempts.calls())
        }
        Err(e) => match GaveUp::from_error(&e) {
            Some(gave_up) => ClaimSeen::GaveUp(gave_up, attempts.calls()),
            None => panic!("the claim of {b}: {e:?}"),
        },
    }
}

/// The change that makes `b` unready.
#[derive(Debug, Clone, Copy)]
enum Change {
    /// `link a blocks b`, `a` open.
    Link,
    /// `reopen a`, `a` closed and blocking `b`.
    Reopen,
}

/// Run `run`'s `a` and `b`, set up for `change`.
async fn pair(store: &SurrealStore, change: Change) -> (TaskId, TaskId) {
    let a = create(store, "a").await;
    let b = create(store, "b").await;
    if let Change::Reopen = change {
        let edge = Link::new(LinkKind::Blocks, a.clone(), b.clone()).unwrap();
        let _ = fresh(
            store
                .link(&at("mac:orch", Timestamp::now()), edge, &response)
                .await
                .unwrap(),
        );
        let close = CloseRequest {
            task: a.clone(),
            credential: Credential::NoToken,
            outcome: Outcome::Wontfix,
            duplicate_of: None,
            report: None,
        };
        let _ = fresh(
            store
                .close(&at("mac:orch", Timestamp::now()), close, &response)
                .await
                .unwrap(),
        );
    }
    (a, b)
}

/// The change by the store, holding after its write at `gate`.
async fn change_held(
    store: &SurrealStore,
    change: Change,
    a: &TaskId,
    b: &TaskId,
    gate: &Arc<Gate>,
) -> ChangeSeen {
    let attempts = Attempts::new(Some(gate));
    let ctx = at("mac:orch", Timestamp::now());
    let result = match change {
        Change::Link => {
            let edge = Link::new(LinkKind::Blocks, a.clone(), b.clone()).unwrap();
            let at = Arc::clone(&attempts);
            let respond = move |l: &Link| {
                at.wrote();
                response(l)
            };
            store.link(&ctx, edge, &respond).await.map(|w| {
                let _ = fresh(w);
            })
        }
        Change::Reopen => {
            let at = Arc::clone(&attempts);
            let respond = move |t: &Task| {
                at.wrote();
                response(t)
            };
            let reason = "regressed".to_owned();
            store.reopen(&ctx, a, reason, &respond).await.map(|w| {
                let _ = fresh(w);
            })
        }
    };
    attempts.finished();
    match result {
        Ok(()) => ChangeSeen::Committed(attempts.calls()),
        Err(e) => match GaveUp::from_error(&e) {
            Some(gave_up) => ChangeSeen::GaveUp(gave_up, attempts.calls()),
            None => panic!("{change:?} of {a}: {e:?}"),
        },
    }
}

/// The change by hand, without `b`'s `rev` bump, holding after its write at `gate`: what
/// [`judge`] must catch. It reads what the store's change reads of `b`.
async fn change_without_the_bump(
    db: &Surreal<Any>,
    change: Change,
    a: &TaskId,
    b: &TaskId,
    gate: &Arc<Gate>,
) -> ChangeSeen {
    let attempts = Attempts::new(Some(gate));
    let tx = db.clone().begin().await.unwrap();
    let write = match change {
        // The link without `UPDATE $b SET rev += 1`.
        Change::Link => {
            "SELECT VALUE status FROM ONLY $b; \
             RELATE $a->blocks->$b RETURN NONE; UPDATE $a SET rev += 1 RETURN NONE;"
        }
        // The reopen without the dependants' bump.
        Change::Reopen => {
            "SELECT VALUE status FROM $a->blocks->task; \
             UPDATE $a SET status = 'open', outcome = NONE, rev += 1 RETURN NONE;"
        }
    };
    tx.query(write)
        .bind(("a", task_record(a)))
        .bind(("b", task_record(b)))
        .await
        .unwrap()
        .check()
        .unwrap();
    attempts.wrote();
    match tx.commit().await {
        Ok(_) => ChangeSeen::Committed(attempts.calls()),
        Err(e) if is_conflict(&e) => panic!("the change by hand conflicted"),
        Err(e) => panic!("{e}"),
    }
}

/// Races a claim of `b` against `change`, `runs` times, both held after their write until
/// both have, and returns how often each verdict came. With `bump`, the change is the
/// store's; without it, the change is written by hand without `b`'s bump. A racer may give
/// up ([`gave_up`]), though not in a quarter of the runs.
async fn claim_against(
    server: &ScratchServer,
    store: &SurrealStore,
    change: Change,
    bump: bool,
    runs: u32,
) -> BTreeMap<Verdict, u32> {
    let claimer = client(server).await;
    let db = by_hand(server).await;
    let mut verdicts = BTreeMap::new();
    let mut gave_ups = GaveUps::default();
    for run in 0..runs {
        let (a, b) = pair(store, change).await;
        let gate = Gate::new(2);
        // Each racer is a task of its own, since one holding at the gate blocks its task.
        let claiming = {
            let (claimer, b, gate) = (claimer.clone(), b.clone(), Arc::clone(&gate));
            tokio::spawn(async move { claim_held(&claimer, &b, &gate).await })
        };
        let changing = {
            let (store, db, a, b, gate) = (
                store.clone(),
                db.clone(),
                a.clone(),
                b.clone(),
                Arc::clone(&gate),
            );
            tokio::spawn(async move {
                if bump {
                    change_held(&store, change, &a, &b, &gate).await
                } else {
                    change_without_the_bump(&db, change, &a, &b, &gate).await
                }
            })
        };
        let (claim, change_seen) = (claiming.await.unwrap(), changing.await.unwrap());
        // First: after a deadline this waits until no commit can still land.
        let claim_gave_up = match claim {
            ClaimSeen::GaveUp(g, _) => Some(g),
            _ => None,
        };
        let change_gave_up = match change_seen {
            ChangeSeen::GaveUp(g, _) => Some(g),
            ChangeSeen::Committed(_) => None,
        };
        gave_ups
            .count(claim_gave_up.into_iter().chain(change_gave_up))
            .await;
        let task = store.task(&b).await.unwrap();
        let blocker = store.task(&a).await.unwrap();
        let b_claimed = task.status() == Status::InProgress;
        let change_stored = match change {
            Change::Link => blocks_edge(server, &a, &b).await,
            Change::Reopen => blocker.status() == Status::Open,
        };
        let verdict = settle(claim, change_seen, b_claimed, change_stored);
        // The task as stored agrees with the verdict.
        match verdict {
            Verdict::ClaimFirst | Verdict::Skew => {
                assert!(b_claimed && change_stored, "run {run}: {verdict:?}");
            }
            Verdict::ChangeFirst => {
                assert_eq!(task.status(), Status::Open, "run {run}");
                assert!(change_stored, "run {run}: the change committed");
            }
            Verdict::Unjudged => {}
            Verdict::Other(ref why) => panic!("run {run}, {change:?}, bump {bump}: {why}"),
        }
        *verdicts.entry(verdict).or_default() += 1;
    }
    eprintln!("a claim against {change:?}, bump {bump}: {verdicts:?}");
    gave_ups.report(&format!("a claim against {change:?}, bump {bump}"));
    verdicts
}

fn assert_never_skewed(verdicts: &BTreeMap<Verdict, u32>, runs: u32) {
    let ordered: u32 = [Verdict::ClaimFirst, Verdict::ChangeFirst, Verdict::Unjudged]
        .iter()
        .filter_map(|v| verdicts.get(v))
        .sum();
    assert_eq!(ordered, runs, "{verdicts:?}");
}

/// `link a blocks b` racing a claim of `b`: the link bumps `b`'s `rev`, so the two conflict,
/// and either the claim came first (and `b` keeps it) or it was refused.
#[test]
fn a_claim_racing_a_link_that_blocks_it_never_commits_after_it() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let runs = scale().blockers;
        let verdicts = Box::pin(claim_against(&server, &store, Change::Link, true, runs)).await;
        assert_never_skewed(&verdicts, runs);
    });
}

/// `reopen a` racing a claim of `b`, which `a` blocks: the reopen bumps each dependant's
/// `rev`, so the two conflict, and either the claim came first (and `b` keeps it) or it was
/// refused.
#[test]
fn a_claim_racing_a_reopen_of_its_blocker_never_commits_after_it() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let runs = scale().blockers;
        let verdicts = Box::pin(claim_against(&server, &store, Change::Reopen, true, runs)).await;
        assert_never_skewed(&verdicts, runs);
    });
}

/// The controls: each change written without `b`'s bump commits beside the claim, on
/// snapshots that overlap, every run, and [`judge`] calls every one a write skew. A test that
/// can't see the skew fails loudly.
#[test]
fn without_the_bump_on_b_a_claim_and_its_new_blocker_both_commit_and_the_judge_sees_it() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let runs = scale().controls;
        for change in [Change::Link, Change::Reopen] {
            let mut verdicts = Box::pin(claim_against(&server, &store, change, false, runs)).await;
            // A claim past its deadline that wrote nothing shows neither order nor skew.
            let unjudged = verdicts.remove(&Verdict::Unjudged).unwrap_or(0);
            assert_eq!(
                verdicts,
                BTreeMap::from([(Verdict::Skew, runs - unjudged)]),
                "{change:?}"
            );
        }
    });
}

#[test]
fn the_judge_names_each_order_and_the_skew() {
    assert_eq!(
        judge(ClaimSeen::Granted(1), ChangeSeen::Committed(2)),
        Verdict::ClaimFirst
    );
    assert_eq!(
        judge(ClaimSeen::Refused(1), ChangeSeen::Committed(1)),
        Verdict::ChangeFirst
    );
    assert_eq!(
        judge(ClaimSeen::Granted(1), ChangeSeen::Committed(1)),
        Verdict::Skew
    );
    // A claim granted on its retry saw the blocker and took the task anyway.
    assert!(matches!(
        judge(ClaimSeen::Granted(2), ChangeSeen::Committed(1)),
        Verdict::Other(_)
    ));
    // The second to commit may run more than twice.
    assert_eq!(
        judge(ClaimSeen::Granted(1), ChangeSeen::Committed(3)),
        Verdict::ClaimFirst
    );
    assert_eq!(
        judge(ClaimSeen::Refused(2), ChangeSeen::Committed(1)),
        Verdict::ChangeFirst
    );
    // Both ran again: neither saw the other first.
    assert!(matches!(
        judge(ClaimSeen::Refused(1), ChangeSeen::Committed(2)),
        Verdict::Other(_)
    ));
}

#[test]
fn a_racer_that_gave_up_is_settled_by_what_the_database_holds() {
    const BUSY: GaveUp = GaveUp::Busy;
    const LATE: GaveUp = GaveUp::TimedOut;
    // The loser ran out of retries: the winner's write is stored, its own is not.
    assert_eq!(
        settle(
            ClaimSeen::GaveUp(BUSY, 4),
            ChangeSeen::Committed(1),
            false,
            true
        ),
        Verdict::Unjudged
    );
    assert_eq!(
        settle(
            ClaimSeen::Granted(1),
            ChangeSeen::GaveUp(BUSY, 4),
            true,
            false
        ),
        Verdict::Unjudged
    );
    // Past its deadline with its write stored, a racer is judged: here the skew.
    assert_eq!(
        settle(
            ClaimSeen::GaveUp(LATE, 1),
            ChangeSeen::Committed(1),
            true,
            true
        ),
        Verdict::Skew
    );
    assert_eq!(
        settle(
            ClaimSeen::Granted(1),
            ChangeSeen::GaveUp(LATE, 2),
            true,
            true
        ),
        Verdict::ClaimFirst
    );
    // A busy racer that wrote, one busy with nothing to lose to, and a claim refused over a
    // change that never committed.
    for (claim, change, b_claimed, change_stored) in [
        (
            ClaimSeen::GaveUp(BUSY, 4),
            ChangeSeen::Committed(1),
            true,
            true,
        ),
        (
            ClaimSeen::Granted(1),
            ChangeSeen::GaveUp(BUSY, 4),
            true,
            true,
        ),
        (
            ClaimSeen::GaveUp(BUSY, 4),
            ChangeSeen::GaveUp(LATE, 1),
            false,
            false,
        ),
        (
            ClaimSeen::GaveUp(LATE, 1),
            ChangeSeen::GaveUp(BUSY, 4),
            false,
            false,
        ),
        (
            ClaimSeen::Refused(1),
            ChangeSeen::GaveUp(LATE, 1),
            false,
            false,
        ),
    ] {
        let verdict = settle(claim, change, b_claimed, change_stored);
        assert!(matches!(verdict, Verdict::Other(_)), "{verdict:?}");
    }
}

#[path = "concurrency/lease_race.rs"]
mod lease_race;
#[path = "concurrency/link_race.rs"]
mod link_race;
