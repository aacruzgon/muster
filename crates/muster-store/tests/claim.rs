//! S4's claims against a real `surreal start` (4.0.1), T1's `ScratchServer` provisioned as
//! production is: `claim` (by id and of the next ready task), `renew`, `release`,
//! `expire_leases` and `expire_all`, each documented behaviour and error; the scenarios of
//! docs/testing.md, "The concurrency tests in detail", that S4 owns, each made deterministic;
//! and races of two or three writes whose answers must be those of some one-at-a-time order.
//! P0.5's 20-way claim race on one task is in `tests/concurrency.rs`.
//!
//! The store signs in as `musterd`. Root, through `ScratchServer::sql`, reads what landed and
//! seeds what no landed method writes yet: projects (S6). Closed, blocked and deferred tasks,
//! and the take-backs, are S5's methods; root writes only the no-bump control of a reopen.
//!
//! **Pausing a transaction.** `respond` runs inside the write's transaction, after its decision
//! and its writes and before its commit ([`muster_store::Respond`]). A test that needs a race
//! in a given order hands a write a `respond` that pauses its first call ([`Pause`]): the write
//! has read its snapshot and written, and holds both open, while the test runs the other write
//! to its commit; then it lets the paused one commit, which conflicts, and its retry reads the
//! other's commit. Each test asserts that the pause was reached and that the paused write ran
//! again (`respond` called twice), so it shows the race happened before it judges the answer
//! (rule 17).
//!
//! **Giving up.** In the races where either side may win, a racer may also answer busy or run
//! past the store's deadline ([`gave_up`]), as it does on a loaded machine. The test then reads
//! the database for what happened: one write must still have won, and a busy racer must have
//! written nothing.
//!
//! Each test skips, with a message, when there is no `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#![expect(
    clippy::many_single_char_names,
    reason = "a, b, c, d are the tasks and agents docs/testing.md's scenarios name"
)]

#[path = "support/gave_up.rs"]
mod gave_up;
#[path = "support/pause.rs"]
mod pause;
#[path = "support/runtime.rs"]
mod runtime;

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use gave_up::{GaveUp, GaveUps};
use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, AgentKind, BlockedOn, ClaimEnd, ClaimEpoch, ClaimMode, ClaimToken, Credential,
    ExitCode, GateError, IdempotencyKey, LastClaim, Lease, LeaseLost, Link, LinkKind, NotReady,
    NoteKind, Outcome, Priority, ProjectKey, ProjectName, RenewMode, Repeat, Status, Task, TaskId,
    TaskKind, Title, Versionstamp,
};
use muster_store::migrate;
use muster_store::{
    AgentReport, BlockRequest, ClaimGranted, ClaimRequest, ClaimTarget, CloseRequest,
    ConnectOptions, Connection, Credentials, MalformedTaskKeys, Missing, NewNote, NewTask,
    Password, ReadyQuery, RequestHash, Store, StoreError, StoredResponse, SurrealStore,
    WriteContext, Written,
};
use muster_testkit::proxy::{FaultProxy, Request};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use pause::Pause;
use runtime::run;
use serde_json::{Value, json};
use surrealdb::Surreal;
use surrealdb::engine::any::{self, Any};
use surrealdb::opt::auth;

const A: &str = "mac:w-build-3";
const B: &str = "debian:w-other-1";

// ---------------------------------------------------------------------------------------------
// The server, the store, and root's view of the database
// ---------------------------------------------------------------------------------------------

fn as_user(address: &str, login: &Login) -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        format!("ws://{address}"),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    ))
}

/// A migrated server on `storage`, with project `uwb`, and a store on it as `musterd`; `None`
/// to skip.
async fn setup_on(storage: Storage) -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(storage).await?;
    let admin = Connection::open(&as_user(&server.address(), server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = SurrealStore::open(as_user(&server.address(), server.musterd().unwrap()))
        .await
        .unwrap();
    create_project(&patient(&server).await, "uwb").await;
    Some((server, store))
}

async fn setup() -> Option<(ScratchServer, SurrealStore)> {
    setup_on(Storage::Memory).await
}

/// A second store on `server` with a deadline no loaded machine reaches, for setup and a race
/// test's reads afterwards, which race nothing.
async fn patient(server: &ScratchServer) -> SurrealStore {
    let mut options = as_user(&server.address(), server.musterd().unwrap());
    options.transaction_timeout = Duration::from_secs(30);
    SurrealStore::open(options).await.unwrap()
}

/// The first statement's result of `query`, run as root.
async fn one(server: &ScratchServer, query: &str) -> Value {
    server.sql(query).await.unwrap().swap_remove(0)
}

fn record(id: &TaskId) -> String {
    format!("task:['{}', {}]", id.project, id.number)
}

/// The task record as stored.
async fn stored(server: &ScratchServer, id: &TaskId) -> Value {
    one(server, &format!("SELECT * FROM ONLY {};", record(id))).await
}

async fn rev(server: &ScratchServer, id: &TaskId) -> u64 {
    stored(server, id).await["rev"].as_u64().unwrap()
}

/// The verbs of every event about `id`, in its history's order.
async fn verbs_of(server: &ScratchServer, id: &TaskId) -> Vec<String> {
    events(server, id)
        .await
        .iter()
        .map(|e| e["verb"].as_str().unwrap().to_owned())
        .collect()
}

/// Every event about `id`, in its history's order.
async fn events(server: &ScratchServer, id: &TaskId) -> Vec<Value> {
    one(
        server,
        &format!(
            "SELECT verb, task_rev, task_seq, actor, machine, before, after, at FROM event \
             WHERE task = {} ORDER BY task_rev, task_seq;",
            record(id)
        ),
    )
    .await
    .as_array()
    .unwrap()
    .clone()
}

async fn event_count(server: &ScratchServer) -> usize {
    one(server, "SELECT VALUE id FROM event;")
        .await
        .as_array()
        .unwrap()
        .len()
}

/// The whole of a table, as JSON text, to look for a token in.
async fn table_text(server: &ScratchServer, table: &str) -> String {
    one(server, &format!("SELECT * FROM {table};"))
        .await
        .to_string()
}

fn t(s: &str) -> TaskId {
    s.parse().unwrap()
}

fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

fn uwb() -> ProjectKey {
    "uwb".parse().unwrap()
}

fn secs(n: i64) -> SignedDuration {
    SignedDuration::from_secs(n)
}

fn lease(n: i64) -> Lease {
    Lease::new(secs(n)).unwrap()
}

/// A fixed instant every test's clock starts from, to the second, so a lease's end is exact.
fn t0() -> Timestamp {
    "2026-11-24T12:00:00Z".parse().unwrap()
}

// ---------------------------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------------------------

/// A request from `who` at `now`, with a key no other request in the process uses.
fn at(who: &str, now: Timestamp) -> WriteContext {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    let n = KEYS.fetch_add(1, Ordering::Relaxed);
    WriteContext {
        agent: agent(who),
        idempotency: IdempotencyKey::new(format!("k-{n:06}")).unwrap(),
        request_hash: RequestHash([7; 32]),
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

/// Creates project `key`, named after it, through the store.
async fn create_project(store: &SurrealStore, key: &str) {
    let _ = fresh(
        store
            .create_project(
                &at("mac:orch", Timestamp::now()),
                key.parse().unwrap(),
                ProjectName::new(key).unwrap(),
                &response,
            )
            .await
            .unwrap(),
    );
}

fn fresh<T: core::fmt::Debug>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(r) => panic!("replayed, not written: {r:?}"),
    }
}

fn by_id(id: &TaskId, n: i64) -> ClaimRequest {
    ClaimRequest {
        target: ClaimTarget::Task(id.clone()),
        lease: lease(n),
    }
}

fn next_ready(project: Option<ProjectKey>, labels: &[&str]) -> ClaimRequest {
    ClaimRequest {
        target: ClaimTarget::NextReady(ReadyQuery {
            project,
            labels: labels.iter().map(|l| (*l).to_owned()).collect(),
            limit: core::num::NonZeroU32::MIN,
        }),
        lease: lease(60),
    }
}

fn new_task(title: &str) -> NewTask {
    NewTask {
        project: uwb(),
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

async fn create(store: &SurrealStore, title: &str) -> TaskId {
    create_with(store, new_task(title)).await
}

async fn create_with(store: &SurrealStore, task: NewTask) -> TaskId {
    fresh(
        store
            .create_task(&at(A, t0()), task, &response)
            .await
            .unwrap(),
    )
    .id
}

async fn link(store: &SurrealStore, kind: LinkKind, from: &TaskId, to: &TaskId) {
    let edge = Link::new(kind, from.clone(), to.clone()).unwrap();
    let _ = fresh(store.link(&at(A, t0()), edge, &response).await.unwrap());
}

async fn claim(
    store: &SurrealStore,
    who: &str,
    now: Timestamp,
    id: &TaskId,
    n: i64,
) -> ClaimGranted {
    fresh(
        store
            .claim(&at(who, now), by_id(id, n), &granted)
            .await
            .unwrap(),
    )
}

async fn claim_err(
    store: &SurrealStore,
    who: &str,
    now: Timestamp,
    request: ClaimRequest,
) -> StoreError {
    store
        .claim(&at(who, now), request, &granted)
        .await
        .unwrap_err()
}

async fn renew(
    store: &SurrealStore,
    who: &str,
    now: Timestamp,
    id: &TaskId,
    token: &ClaimToken,
    n: i64,
) -> Result<muster_store::Renewed, StoreError> {
    store
        .renew(&at(who, now), id, token, lease(n), &response)
        .await
        .map(fresh)
}

async fn release(
    store: &SurrealStore,
    who: &str,
    now: Timestamp,
    id: &TaskId,
    token: &ClaimToken,
) -> Result<Task, StoreError> {
    store
        .release(&at(who, now), id, token, None, &response)
        .await
        .map(fresh)
}

fn lost(e: &StoreError) -> LeaseLost {
    match e {
        StoreError::LeaseLost(why) => *why,
        other => panic!("not lease lost: {other:?}"),
    }
}

fn epoch(n: u32) -> ClaimEpoch {
    (0..n).fold(ClaimEpoch::NEVER, |e, _| e.next().unwrap())
}

fn stranger() -> ClaimToken {
    ClaimToken::from_hex("0f".repeat(32)).unwrap()
}

/// The orchestrator, which takes tasks back.
const ORCH: &str = "mac:orch-ad";

/// Closes `id` as `wontfix`, which needs no claim, as the orchestrator.
async fn close_wontfix(store: &SurrealStore, id: &TaskId) {
    let request = CloseRequest {
        task: id.clone(),
        credential: Credential::NoToken,
        outcome: Outcome::Wontfix,
        duplicate_of: None,
        report: None,
    };
    let _ = fresh(
        store
            .close(&at(ORCH, t0()), request, &response)
            .await
            .unwrap(),
    );
}

/// Blocks `id` as the orchestrator, presenting `credential`.
async fn block_as_orchestrator(
    store: &SurrealStore,
    now: Timestamp,
    id: &TaskId,
    credential: Credential,
) {
    let request = BlockRequest {
        task: id.clone(),
        credential,
        on: BlockedOn::Person,
        reason: "taken back".to_owned(),
    };
    let _ = fresh(
        store
            .block(&at(ORCH, now), request, &response)
            .await
            .unwrap(),
    );
}

async fn defer_until(store: &SurrealStore, id: &TaskId, until: Timestamp) {
    let _ = fresh(
        store
            .defer(&at(ORCH, t0()), id, Some(until), &response)
            .await
            .unwrap(),
    );
}

// ---------------------------------------------------------------------------------------------
// Pausing a write inside its transaction
// ---------------------------------------------------------------------------------------------

#[test]
fn a_failed_assertion_while_a_write_is_paused_shuts_down_the_runtime() {
    let (done, finished) = mpsc::channel();
    let test = std::thread::spawn(move || {
        let result = std::panic::catch_unwind(|| {
            run(|| async {
                let pause = Pause::new();
                let writer = pause.writer();
                let _writing = tokio::spawn(async move { writer.hold() });
                pause.reached().await;
                assert_eq!(pause.calls(), 0, "assertion while the write is paused");
            });
        });
        done.send(result).unwrap();
    });
    let panic = finished
        .recv_timeout(Duration::from_secs(10))
        .expect("the runtime shut down after the assertion")
        .expect_err("the test failed while paused");
    assert!(
        panic
            .downcast_ref::<String>()
            .unwrap()
            .contains("assertion while the write is paused")
    );
    test.join().unwrap();
}

// ---------------------------------------------------------------------------------------------
// claim
// ---------------------------------------------------------------------------------------------

#[test]
fn a_claim_takes_an_open_task_with_a_new_token_and_the_next_epoch() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let c = at(A, t0());
        let g = fresh(store.claim(&c, by_id(&id, 900), &granted).await.unwrap());
        assert_eq!(g.task, id);
        assert_eq!(g.epoch, epoch(1));
        assert_eq!(g.lease_until, t0() + secs(900));
        assert_eq!(g.lease, lease(900));
        assert_eq!(g.mode, ClaimMode::Fresh);
        assert_eq!(g.repeat, Repeat::New);
        let hex = g.token.expose();
        assert_eq!(hex.len(), 64);
        assert!(
            hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
            "{hex}"
        );

        // As stored: in progress, the claim the answer describes, the epoch moved, one rev.
        let task = store.task(&id).await.unwrap();
        assert_eq!(task.status(), Status::InProgress);
        let held = task.claim().unwrap();
        assert_eq!(held.agent, agent(A));
        assert_eq!(held.token, g.token);
        assert_eq!(held.epoch, epoch(1));
        assert_eq!(held.claimed_at, t0());
        assert_eq!(held.lease_until, t0() + secs(900));
        assert_eq!(held.lease, Some(lease(900)), "the length asked for is kept");
        assert_eq!(task.claim_epoch(), epoch(1));
        assert_eq!(task.last_claim(), None);
        assert_eq!(task.rev.get(), 2);
        assert_eq!(stored(&server, &id).await["claim"]["lease"], "15m");

        // One `claimed` event, after the `created` one, by the claimer, without the token.
        let history = events(&server, &id).await;
        assert_eq!(history.len(), 2, "{history:#?}");
        let e = &history[1];
        assert_eq!(e["verb"], "claimed");
        assert_eq!(
            (e["task_rev"].as_u64(), e["task_seq"].as_u64()),
            (Some(2), Some(0))
        );
        assert_eq!(e["actor"], A);
        assert_eq!(e["machine"], "mac");
        assert_eq!(e["before"], json!({"status": "open"}));
        assert_eq!(
            e["after"],
            json!({"status": "in_progress", "claim": {"agent": A, "epoch": 1,
                   "lease_until": (t0() + secs(900)).to_string()}})
        );
        assert_eq!(
            e["at"].as_str().unwrap().parse::<Timestamp>().unwrap(),
            t0()
        );

        // The token is in the task's claim and the claim's idempotency record, and nowhere
        // else: no event and no note holds it.
        assert_eq!(stored(&server, &id).await["claim"]["token"], hex);
        match store.claim(&c, by_id(&id, 900), &granted).await.unwrap() {
            Written::Replayed(r) => assert_eq!(r.body, hex.as_bytes(), "kept with the request"),
            Written::Fresh(g) => panic!("claimed again: {:?}", g.task),
        }
        assert!(!table_text(&server, "event").await.contains(hex));
        assert!(!table_text(&server, "note").await.contains(hex));
        // Nor does the error or `Debug` of anything the store returns.
        assert!(!format!("{g:?}").contains(hex));

        // Two claims never get one token.
        let other = create(&store, "other").await;
        let g2 = claim(&store, A, t0(), &other, 900).await;
        assert_ne!(g2.token, g.token);
    });
}

#[test]
fn a_claim_by_another_agent_of_a_live_lease_is_already_claimed_and_writes_nothing() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let _ = claim(&store, A, t0(), &id, 10).await;
        let (before, n) = (rev(&server, &id).await, event_count(&server).await);
        // One nanosecond before the lease ends, it is still live.
        let e = claim_err(
            &store,
            B,
            t0() + secs(10) - SignedDuration::from_nanos(1),
            by_id(&id, 60),
        )
        .await;
        assert!(
            matches!(&e, StoreError::AlreadyClaimed { holder } if *holder == agent(A)),
            "{e:?}"
        );
        assert_eq!(e.exit_code(), ExitCode::AlreadyClaimed);
        assert_eq!(rev(&server, &id).await, before);
        assert_eq!(event_count(&server).await, n);
        // The refused claim stored no idempotency record: only the winner's is there, beside
        // the setup's project and the create.
        let requests = one(&server, "SELECT VALUE id FROM request;").await;
        assert_eq!(
            requests.as_array().unwrap().len(),
            3,
            "the project, the create and the claim"
        );
    });
}

/// A stored task that breaks an invariant (`in_progress` with no claim, which the schema takes)
/// is a bug, reported as [`StoreError::Invariant`] (exit 9) by a claim of it, a renewal and a
/// release, with nothing written; a claim of the next ready task passes it over, as `ready`
/// does, and claims the next one.
#[test]
fn a_record_that_breaks_an_invariant_is_invariant_and_passed_over() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut top = new_task("broken");
        top.priority = Priority::URGENT;
        let bad = create_with(&store, top).await;
        let good = create(&store, "good").await;
        server
            .sql(&format!(
                "UPDATE {} SET status = 'in_progress';",
                record(&bad)
            ))
            .await
            .unwrap();
        let before = (rev(&server, &bad).await, event_count(&server).await);
        let errors = [
            claim_err(&store, A, t0(), by_id(&bad, 60)).await,
            renew(&store, A, t0(), &bad, &stranger(), 60)
                .await
                .unwrap_err(),
            release(&store, A, t0(), &bad, &stranger())
                .await
                .unwrap_err(),
        ];
        for e in &errors {
            assert!(
                matches!(
                    e,
                    StoreError::Invariant(muster_core::InvariantViolation::StatusAndClaim)
                ),
                "{e:?}"
            );
            assert_eq!(e.exit_code(), ExitCode::Internal);
        }
        assert_eq!(
            (rev(&server, &bad).await, event_count(&server).await),
            before
        );
        let g = fresh(
            store
                .claim(&at(A, t0()), next_ready(Some(uwb()), &[]), &granted)
                .await
                .unwrap(),
        );
        assert_eq!(g.task, good);
    });
}

/// A candidate whose record breaks an invariant only in a field the candidate read leaves out
/// (`open` with a report: the report is omitted with the text) is still passed over by a claim
/// of the next ready task, in one project and across all of them, which then claims the next
/// one: the task read whole before the claim breaks the invariant, and one bad record mustn't
/// stop every claim (GitHub #459's audit).
#[test]
fn a_bad_record_in_an_omitted_field_is_passed_over_by_a_claim_of_the_next_ready_task() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut top = new_task("broken");
        top.priority = Priority::URGENT;
        let bad = create_with(&store, top).await;
        let good = create(&store, "good").await;
        server
            .sql(&format!("UPDATE {} SET report = 'stray';", record(&bad)))
            .await
            .unwrap();
        let before = rev(&server, &bad).await;
        let e = claim_err(&store, A, t0(), by_id(&bad, 60)).await;
        assert!(
            matches!(
                e,
                StoreError::Invariant(muster_core::InvariantViolation::StatusAndOutcome)
            ),
            "{e:?}"
        );
        for project in [Some(uwb()), None] {
            let g = fresh(
                store
                    .claim(&at(A, t0()), next_ready(project, &[]), &granted)
                    .await
                    .unwrap(),
            );
            assert_eq!(g.task, good);
            release(&store, A, t0(), &good, &g.token).await.unwrap();
        }
        assert_eq!(rev(&server, &bad).await, before, "the bad task untouched");
    });
}

/// Records whose keys are no task ids, last on a full page of candidates (50) with nothing ready
/// on it, don't stop a claim of the next ready task across every project: it goes on to the page
/// after them.
#[test]
fn bad_keys_last_on_a_full_page_are_passed_over_by_a_claim_of_the_next_ready_task() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut epic = new_task("blocker");
        epic.kind = TaskKind::Epic;
        let blocker = create_with(&store, epic).await;
        let good = create(&store, "good").await;
        server
            .sql(&format!(
                "FOR $n IN 1001..=1047 {{ \
                 LET $t = type::record('task', ['uwb', $n]); \
                 CREATE $t SET project = project:uwb, title = 'waits', priority = 0, rev = 1; \
                 RELATE {}->blocks->$t; }}; \
                 CREATE task:odd, task:5, task:['uwb', 'x'] SET project = project:uwb, \
                 title = 'bad', priority = 1, rev = 1;",
                record(&blocker)
            ))
            .await
            .unwrap();
        let g = fresh(
            store
                .claim(&at(A, t0()), next_ready(None, &[]), &granted)
                .await
                .unwrap(),
        );
        assert_eq!(g.task, good);
    });
}

/// The SQL of docs/malformed-task-keys.md: its two `sql` blocks, the query that finds such
/// records and the line that deletes them, and its `surql` block, which puts the delete guard
/// back.
fn documented_sql() -> [String; 3] {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/malformed-task-keys.md");
    let docs = std::fs::read_to_string(path).unwrap();
    let blocks: Vec<String> = ["```sql\n", "```surql\n"]
        .iter()
        .flat_map(|fence| docs.split(fence).skip(1))
        .map(|b| b.split_once("```").unwrap().0.trim().to_owned())
        .collect();
    blocks.try_into().unwrap()
}

/// The error of a whole page of malformed keys, taken out of the store's "unavailable".
fn malformed(e: &StoreError) -> &MalformedTaskKeys {
    let StoreError::Unavailable(source) = e else {
        panic!("{e:?}");
    };
    source.downcast_ref().unwrap_or_else(|| panic!("{e:?}"))
}

/// A whole page of records with malformed keys ends `ready` and a claim of the next ready task
/// across every project in an error that names the first of them and how many the page held.
/// The documented SQL then finds every one, deletes them past the delete guard and puts the
/// guard back, after which both calls, the notifier's scan and the change feed work.
#[test]
fn a_full_page_of_malformed_keys_is_named_and_the_documented_sql_removes_them() {
    run(|| async {
        let Some((server, _)) = setup().await else {
            return;
        };
        let store = patient(&server).await;
        let good = create(&store, "good").await;
        // Five first in `ready`'s order, the ones named; then more than a page of others.
        let first = [
            r#""odd""#,
            "5",
            r#"["uwb","x"]"#,
            r#"["uwb",1.5]"#,
            r#"["uwb"]"#,
        ];
        for key in first {
            server
                .sql(&format!(
                    "CREATE type::record('task', {key}) SET project = project:uwb, \
                     title = 'bad', priority = 0, rev = 1;"
                ))
                .await
                .unwrap();
        }
        server
            .sql(
                "CREATE type::record('task', ['uwb', 1, 2]) SET project = project:uwb, \
                 title = 'bad', priority = 1, rev = 1; \
                 FOR $n IN 1..=200 { CREATE type::record('task', ['uwb', 'n' + <string> $n]) \
                 SET project = project:uwb, title = 'bad', priority = 1, rev = 1; };",
            )
            .await
            .unwrap();
        let all = ReadyQuery {
            project: None,
            labels: BTreeSet::new(),
            limit: core::num::NonZeroU32::MIN,
        };
        let named_first = one(&server, "SELECT VALUE id FROM task WHERE priority = 0;").await;
        let mut want: Vec<String> = serde_json::from_value(named_first).unwrap();
        want.sort();
        assert_eq!(want.len(), first.len());

        let listed = store.ready(&all, t0()).await.unwrap_err();
        let scanned = store.ready_revisions(t0()).await.unwrap_err();
        let claimed = claim_err(&store, A, t0(), next_ready(None, &[])).await;
        for (e, page) in [(&listed, 200), (&scanned, 200), (&claimed, 50)] {
            let bad = malformed(e);
            assert_eq!(bad.count, page);
            let mut named = bad.first.clone();
            named.sort();
            assert_eq!(named, want);
            assert!(bad.to_string().contains(&bad.first[0]), "{bad}");
            assert_eq!(e.exit_code(), ExitCode::Unreachable);
        }
        for name in &want {
            let found = one(&server, &format!("SELECT VALUE title FROM {name};")).await;
            assert_eq!(found, json!(["bad"]), "{name} names its record");
        }

        let [find, delete, restore] = documented_sql();
        // What an operator who ran the delete line by line and stopped is left with, put right.
        server
            .sql("REMOVE EVENT no_task_delete ON task;")
            .await
            .unwrap();
        assert_ne!(store.schema_drift().await.unwrap(), []);
        server.sql(&restore).await.unwrap();
        assert_eq!(store.schema_drift().await.unwrap(), []);
        let found = one(&server, &find).await;
        assert_eq!(found.as_array().unwrap().len(), 206, "{found}");
        server.sql(&delete).await.unwrap();
        assert_eq!(one(&server, &find).await, json!([]));
        assert_eq!(store.schema_drift().await.unwrap(), []);
        let guarded = server.sql(&format!("DELETE {};", record(&good))).await;
        assert!(
            format!("{guarded:?}").contains("tasks are never deleted"),
            "{guarded:?}"
        );
        let ready = store.ready(&all, t0()).await.unwrap();
        assert_eq!(ready.iter().map(|t| &t.id).collect::<Vec<_>>(), [&good]);
        assert_eq!(store.ready_revisions(t0()).await.unwrap().len(), 1);
        let g = fresh(
            store
                .claim(&at(A, t0()), next_ready(None, &[]), &granted)
                .await
                .unwrap(),
        );
        assert_eq!(g.task, good);
        let feed = store
            .changes_since(
                Versionstamp::ZERO,
                core::num::NonZeroU32::new(1000).unwrap(),
            )
            .await
            .unwrap();
        let claim = feed.iter().flat_map(|set| &set.entries).last().unwrap();
        assert_eq!(claim.task.as_ref().unwrap().id, good);
    });
}

/// Every kind of key is named by an id that finds its record, those JSON writes as another kind
/// among them, with no control character left in it. `[project:uwb, 3]` and `[u'…', 3]` read
/// through JSON as a project and a number; alone among such records on a full page, neither
/// stops the pages from ending. The documented SQL removes them with their feed pointers, and
/// nothing else of the feed, reading only the pointers.
#[test]
fn every_kind_of_malformed_key_is_named_by_an_id_that_finds_it() {
    const UUID: &str = "u'018f2c1e-7b1a-7c3d-9e2a-1b2c3d4e5f60'";
    run(|| async {
        let Some((server, _)) = setup().await else {
            return;
        };
        let store = patient(&server).await;
        // Five at a time are named: the first in `ready`'s order.
        let kinds = [
            [
                "[project:uwb, 3]".to_owned(),
                UUID.to_owned(),
                "['uwb', 1.5dec]".to_owned(),
                "['uwb', d'2026-01-02T03:04:05Z']".to_owned(),
                "['uwb', NONE]".to_owned(),
            ],
            [
                format!("[{UUID}, 3]"),
                r"'a\u{1b}[31mb'".to_owned(),
                r"'c\u{9b}d\u{7f}'".to_owned(),
                r"['e\u{a}f', 'x']".to_owned(),
                "{ a: 1 }".to_owned(),
            ],
        ];
        // More than a page of records with no place, after every batch's five.
        server
            .sql(
                "FOR $n IN 1..=200 { CREATE type::record('task', ['uwb', 'n' + <string> $n]) \
                 SET project = project:uwb, title = 'filler', priority = 1, rev = 1; };",
            )
            .await
            .unwrap();
        let all = ReadyQuery {
            project: None,
            labels: BTreeSet::new(),
            limit: core::num::NonZeroU32::MIN,
        };
        for (batch, keys) in kinds.iter().enumerate() {
            for (n, key) in keys.iter().enumerate() {
                server
                    .sql(&format!(
                        "CREATE type::record('task', {key}) SET project = project:uwb, \
                         title = 'kind {batch}.{n}', priority = 0, rev = 1;"
                    ))
                    .await
                    .unwrap();
            }
            let listed = store.ready(&all, t0()).await.unwrap_err();
            let claimed = claim_err(&store, A, t0(), next_ready(None, &[])).await;
            let named = &malformed(&listed).first;
            assert_eq!(&malformed(&claimed).first, named);
            let mut titles = Vec::new();
            for name in named {
                assert!(!name.contains(char::is_control), "{name:?}");
                let found = one(&server, &format!("SELECT VALUE title FROM {name};")).await;
                titles.push(found[0].as_str().unwrap_or(name).to_owned());
                // Out of the candidates, so the next batch is named.
                server
                    .sql(&format!("UPDATE {name} SET status = 'closed';"))
                    .await
                    .unwrap();
            }
            titles.sort();
            let want: Vec<String> = (0..5).map(|n| format!("kind {batch}.{n}")).collect();
            assert_eq!(titles, want);
        }

        // A good task's pointer, and an event copy under each id it has had: all stay.
        let good = create(&store, "good").await;
        server
            .sql(&format!(
                "UPDATE {} SET rev = 2; CREATE background_change:['event', 'old'];",
                record(&good)
            ))
            .await
            .unwrap();
        let pointers = "SELECT VALUE id FROM background_change WHERE record::id(id)[0] = 'task';";
        let others = "SELECT VALUE id FROM background_change WHERE record::id(id)[0] != 'task';";
        assert_eq!(one(&server, pointers).await.as_array().unwrap().len(), 11);
        let kept = one(&server, others).await;
        assert!(kept.as_array().unwrap().len() >= 2, "{kept}");
        let [find, delete, _] = documented_sql();
        // By the range of the pointers' ids: a delete over the whole table reads every event
        // copy whole, up to 30 days of them (GitHub #983).
        assert_eq!(delete.matches("background_change").count(), 1, "{delete}");
        assert!(
            delete.contains("DELETE background_change:['task']..['task', ..] WHERE "),
            "{delete}"
        );
        assert_eq!(one(&server, &find).await.as_array().unwrap().len(), 210);
        server.sql(&delete).await.unwrap();
        assert_eq!(one(&server, &find).await, json!([]));
        let left = one(&server, pointers).await;
        assert_eq!(left.as_array().unwrap().len(), 1, "{left}");
        assert_eq!(one(&server, others).await, kept);
    });
}

#[test]
fn a_claim_refuses_what_isnt_ready_and_a_task_that_doesnt_exist() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut epic = new_task("epic");
        epic.kind = TaskKind::Epic;
        let epic = create_with(&store, epic).await;
        let blocker = create(&store, "blocker").await;
        let waiting = create(&store, "waiting").await;
        link(&store, LinkKind::Blocks, &blocker, &waiting).await;
        let closed = create(&store, "closed").await;
        let on_hold = create(&store, "blocked").await;
        let deferred = create(&store, "deferred").await;
        let parent = create(&store, "parent").await;
        let child = create(&store, "child").await;
        link(&store, LinkKind::ParentOf, &parent, &child).await;
        let until = t0() + secs(3600);
        close_wontfix(&store, &closed).await;
        block_as_orchestrator(&store, t0(), &on_hold, Credential::NoToken).await;
        defer_until(&store, &deferred, until).await;
        defer_until(&store, &parent, until).await;
        let n = event_count(&server).await;
        let cases = [
            (epic, NotReady::Epic),
            (waiting, NotReady::WaitingOnBlockers { open: 1 }),
            (closed, NotReady::Closed),
            (on_hold, NotReady::Blocked),
            (deferred.clone(), NotReady::Deferred { until }),
            (child, NotReady::ParentDeferred { until }),
        ];
        for (id, want) in cases {
            let e = claim_err(&store, A, t0(), by_id(&id, 60)).await;
            assert!(
                matches!(&e, StoreError::NotReady(why) if *why == want),
                "{id}: {e:?}"
            );
            assert_eq!(e.exit_code(), ExitCode::BadInput);
        }
        // A deferral ends at its instant: then the task is ready.
        let g = claim(&store, A, until, &deferred, 60).await;
        assert_eq!(g.epoch, epoch(1));

        let e = claim_err(&store, A, t0(), by_id(&t("uwb-999"), 60)).await;
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Task(id)) if *id == t("uwb-999")),
            "{e:?}"
        );
        assert_eq!(
            event_count(&server).await,
            n + 1,
            "only the deferred task's claim"
        );
    });
}

#[test]
fn a_claim_takes_over_a_lease_at_the_instant_it_ends() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let first = claim(&store, A, t0(), &id, 1).await;
        // At `lease_until`, not after it, the lease has run out.
        let now = t0() + secs(1);
        let g = claim(&store, B, now, &id, 30).await;
        assert_eq!(g.mode, ClaimMode::TakeOverExpired);
        assert_eq!(g.repeat, Repeat::New);
        assert_eq!(g.epoch, epoch(2));
        assert_ne!(g.token, first.token);

        let task = store.task(&id).await.unwrap();
        assert_eq!(task.claim().unwrap().agent, agent(B));
        assert_eq!(task.claim_epoch(), epoch(2));
        assert_eq!(
            task.last_claim(),
            Some(&LastClaim {
                agent: agent(A),
                token: first.token.clone(),
                epoch: epoch(1),
                ended: ClaimEnd::Expired,
            })
        );

        // An `expired` event, then the `claimed` one, both the claimer's, in one commit.
        let history = events(&server, &id).await;
        let [.., expired, claimed] = history.as_slice() else {
            panic!("{history:#?}");
        };
        assert_eq!(expired["verb"], "expired");
        assert_eq!(claimed["verb"], "claimed");
        for (e, seq) in [(expired, 0), (claimed, 1)] {
            assert_eq!(e["actor"], B);
            assert_eq!(e["machine"], "debian");
            assert_eq!(e["task_rev"], 3);
            assert_eq!(e["task_seq"], seq);
        }
        let a_claim = json!({"agent": A, "epoch": 1, "lease_until": now.to_string()});
        let b_claim = json!({"agent": B, "epoch": 2, "lease_until": (now + secs(30)).to_string()});
        assert_eq!(
            expired["before"],
            json!({"status": "in_progress", "claim": a_claim})
        );
        assert_eq!(
            expired["after"],
            json!({"status": "in_progress", "claim": b_claim})
        );
        assert_eq!(claimed["before"], json!({"status": "in_progress"}));
        assert!(
            !table_text(&server, "event")
                .await
                .contains(first.token.expose())
        );
    });
}

#[test]
fn a_holders_repeat_claim_renews_its_lease_and_returns_its_token() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let first = claim(&store, A, t0(), &id, 10).await;
        let n = event_count(&server).await;

        // Live: renewed from now, the same token and epoch, no event.
        let now = t0() + secs(5);
        let again = claim(&store, A, now, &id, 600).await;
        assert_eq!(again.token, first.token);
        assert_eq!(again.epoch, first.epoch);
        assert_eq!(again.lease_until, now + secs(600));
        assert_eq!(again.lease, lease(600));
        assert_eq!(again.mode, ClaimMode::Fresh);
        assert_eq!(again.repeat, Repeat::AlreadyYours);
        assert_eq!(event_count(&server).await, n);
        let task = store.task(&id).await.unwrap();
        assert_eq!(task.claim().unwrap().lease_until, now + secs(600));
        assert_eq!(task.claim().unwrap().lease, Some(lease(600)));
        assert_eq!(task.claim().unwrap().claimed_at, t0());
        assert_eq!(task.claim_epoch(), epoch(1));
        assert_eq!(task.rev.get(), 3, "the lease's write bumps rev");

        // Run out but not reaped: still the holder's, not taken over.
        let late = now + secs(601);
        let again = claim(&store, A, late, &id, 60).await;
        assert_eq!(again.token, first.token);
        assert_eq!(again.repeat, Repeat::AlreadyYours);
        assert_eq!(again.lease_until, late + secs(60));
        assert_eq!(again.lease, lease(60));

        // Run out while the task stopped being claimable: refused, not renewed.
        let blocker = create(&store, "blocker").await;
        link(&store, LinkKind::Blocks, &blocker, &id).await;
        let e = claim_err(&store, A, late + secs(60), by_id(&id, 60)).await;
        assert!(
            matches!(
                e,
                StoreError::NotReady(NotReady::WaitingOnBlockers { open: 1 })
            ),
            "{e:?}"
        );
    });
}

#[test]
fn a_claim_of_the_next_ready_task_takes_the_top_one_by_priority_then_age() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let with = |title: &str, priority: u8, labels: &[&str]| {
            let mut n = new_task(title);
            n.priority = Priority::try_from(priority).unwrap();
            n.labels = labels.iter().map(|l| (*l).to_owned()).collect();
            n
        };
        let low = create_with(&store, with("low", 3, &["relay"])).await;
        let first = create_with(&store, with("first", 1, &["relay"])).await;
        let second = create_with(&store, with("second", 1, &[])).await;
        let mut epic = with("epic", 0, &["relay"]);
        epic.kind = TaskKind::Epic;
        let _epic = create_with(&store, epic).await;
        let blocker = create_with(&store, with("blocker", 4, &[])).await;
        let waiting = create_with(&store, with("waiting", 0, &["relay"])).await;
        link(&store, LinkKind::Blocks, &blocker, &waiting).await;
        // Another project's task, more urgent than any: one project's claim never takes it.
        create_project(&store, "ops").await;
        let mut elsewhere = with("elsewhere", 0, &["relay"]);
        elsewhere.project = "ops".parse().unwrap();
        let elsewhere = create_with(&store, elsewhere).await;

        let next = |labels: &'static [&'static str]| next_ready(Some(uwb()), labels);
        let got = |w: Written<ClaimGranted>| fresh(w).task;
        assert_eq!(
            got(store
                .claim(&at(A, t0()), next(&["relay"]), &granted)
                .await
                .unwrap()),
            first
        );
        assert_eq!(
            got(store
                .claim(&at(A, t0()), next(&[]), &granted)
                .await
                .unwrap()),
            second
        );
        assert_eq!(
            got(store
                .claim(&at(A, t0()), next(&[]), &granted)
                .await
                .unwrap()),
            low
        );
        // The blocker, priority 4, is the last ready task in uwb.
        assert_eq!(
            got(store
                .claim(&at(A, t0()), next(&[]), &granted)
                .await
                .unwrap()),
            blocker
        );
        let e = claim_err(&store, A, t0(), next(&[])).await;
        assert!(
            matches!(e, StoreError::NotFound(Missing::ReadyTask)),
            "{e:?}"
        );
        assert_eq!(e.exit_code(), ExitCode::NotFound);

        // Any project: the other project's task.
        let any = store
            .claim(&at(A, t0()), next_ready(None, &[]), &granted)
            .await
            .unwrap();
        assert_eq!(got(any), elsewhere);

        // A project that doesn't exist is not found, never "nothing ready".
        let nope: ProjectKey = "nope".parse().unwrap();
        let e = claim_err(&store, A, t0(), next_ready(Some(nope.clone()), &[])).await;
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Project(k)) if *k == nope),
            "{e:?}"
        );

        // A lease that ran out is ready again: the next claim takes it over.
        let g = fresh(
            store
                .claim(&at(B, t0() + secs(60)), next(&["relay"]), &granted)
                .await
                .unwrap(),
        );
        assert_eq!(g.task, first);
        assert_eq!(g.mode, ClaimMode::TakeOverExpired);
    });
}

/// A claim of the next ready task in any project reads past a page of candidates that aren't
/// ready: each page reads each live status up to the page's end, not to its size (GitHub #102).
#[test]
fn a_claim_of_the_next_ready_task_in_any_project_reads_past_a_page_that_isnt_ready() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        // More than a page of candidates (`CANDIDATE_PAGE`, 50) first, every one deferred, so
        // none is ready; then the one that is, behind them by priority.
        for n in 0..60 {
            let mut waiting = new_task(&format!("deferred {n}"));
            waiting.priority = Priority::URGENT;
            let id = create_with(&store, waiting).await;
            defer_until(&store, &id, t0() + secs(3600)).await;
        }
        let ready = create(&store, "ready").await;
        let got = fresh(
            store
                .claim(&at(A, t0()), next_ready(None, &[]), &granted)
                .await
                .unwrap(),
        );
        assert_eq!(got.task, ready);
    });
}

#[test]
fn a_claim_of_the_next_ready_task_moves_on_past_one_lost_to_a_race() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut top = new_task("top");
        top.priority = Priority::URGENT;
        let top = create_with(&store, top).await;
        let other = create(&store, "other").await;

        // A's claim of the next ready task picks `top`, writes, and holds its transaction.
        let pause = Pause::new();
        let p = pause.writer();
        let s = store.clone();
        let a = tokio::spawn(async move {
            let respond = move |g: &ClaimGranted| {
                p.hold();
                granted(g)
            };
            s.claim(&at(A, t0()), next_ready(Some(uwb()), &[]), &respond)
                .await
        });
        pause.reached().await;
        // B takes `top` by id and commits first.
        let b = claim(&store, B, t0(), &top, 60).await;
        assert_eq!(b.task, top);
        pause.release();
        let a = fresh(a.await.unwrap().unwrap());
        // A's commit conflicted, and its retry moved on to the next ready task.
        assert_eq!(pause.calls(), 2, "the paused claim ran again");
        assert_eq!(a.task, other);
        assert_eq!(
            store.task(&top).await.unwrap().claim().unwrap().agent,
            agent(B)
        );
        assert_eq!(rev(&server, &other).await, 2);
    });
}

// ---------------------------------------------------------------------------------------------
// renew
// ---------------------------------------------------------------------------------------------

#[test]
fn a_renewal_extends_a_live_lease_and_writes_no_event() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 10).await;
        let n = event_count(&server).await;
        let now = t0() + secs(9);
        let r = renew(&store, A, now, &id, &g.token, 300).await.unwrap();
        assert_eq!(r.mode, RenewMode::Extended);
        assert_eq!(r.lease_until, now + secs(300));
        assert_eq!(r.lease, lease(300));
        let task = store.task(&id).await.unwrap();
        let held = task.claim().unwrap();
        assert_eq!(held.lease_until, now + secs(300));
        assert_eq!(
            held.lease,
            Some(lease(300)),
            "a renewal records its own length"
        );
        assert_eq!(held.claimed_at, t0());
        assert_eq!(held.token, g.token);
        assert_eq!(task.claim_epoch(), epoch(1));
        assert_eq!(task.rev.get(), 3);
        assert_eq!(event_count(&server).await, n);

        // Run out but not reaped, and still claimable: extended too, from now.
        let late = now + secs(400);
        let r = renew(&store, A, late, &id, &g.token, 60).await.unwrap();
        assert_eq!(r.mode, RenewMode::Extended);
        assert_eq!(r.lease_until, late + secs(60));
        assert_eq!(r.lease, lease(60));
    });
}

#[test]
fn a_shorter_renewal_keeps_a_longer_lease() {
    // GitHub #351: a launcher's routine renewal doesn't undo the holder's longer one.
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 900).await;
        let long = renew(&store, A, t0(), &id, &g.token, 7_200).await.unwrap();
        assert_eq!(long.lease_until, t0() + secs(7_200));
        let now = t0() + secs(60);
        let r = renew(&store, A, now, &id, &g.token, 900).await.unwrap();
        assert_eq!(r.mode, RenewMode::Extended);
        assert_eq!(r.lease_until, long.lease_until);
        assert_eq!(long.lease, lease(7_200));
        assert_eq!(
            r.lease,
            lease(7_200),
            "the end stayed, so the longer length did"
        );
        let task = store.task(&id).await.unwrap();
        assert_eq!(task.claim().unwrap().lease_until, long.lease_until);
        assert_eq!(task.claim().unwrap().lease, Some(lease(7_200)));
        // A renewal that reaches further still moves the end.
        let r = renew(&store, A, now, &id, &g.token, 86_400).await.unwrap();
        assert_eq!(r.lease_until, now + secs(86_400));
        assert_eq!(r.lease, lease(86_400));
        let task = store.task(&id).await.unwrap();
        assert_eq!(task.claim().unwrap().lease, Some(lease(86_400)));
    });
}

#[test]
fn a_claim_made_before_lengths_were_recorded_has_none_until_it_is_renewed() {
    // Migration 0016: a claim written before it has no `lease`. It reads as none, never as a
    // guess; a renewal that moves the end records its own length, and one that doesn't records
    // the time left, so the length is never shorter than what remains.
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 900).await;
        let _ = one(
            &server,
            &format!("UPDATE ONLY {} SET claim.lease = NONE;", record(&id)),
        )
        .await;
        assert!(stored(&server, &id).await["claim"].get("lease").is_none());
        let task = store.task(&id).await.unwrap();
        assert_eq!(task.claim().unwrap().lease, None);
        assert_eq!(task.claim().unwrap().lease_until, g.lease_until);

        // Kept end: the 890 s left, more than the 300 s asked.
        let now = t0() + secs(10);
        let r = renew(&store, A, now, &id, &g.token, 300).await.unwrap();
        assert_eq!(r.lease_until, g.lease_until);
        assert_eq!(r.lease, lease(890));
        let task = store.task(&id).await.unwrap();
        assert_eq!(task.claim().unwrap().lease, Some(lease(890)));

        // Moved end: the length asked for.
        let _ = one(
            &server,
            &format!("UPDATE ONLY {} SET claim.lease = NONE;", record(&id)),
        )
        .await;
        let r = renew(&store, A, now, &id, &g.token, 3_600).await.unwrap();
        assert_eq!(r.lease, lease(3_600));
        let task = store.task(&id).await.unwrap();
        assert_eq!(task.claim().unwrap().lease, Some(lease(3_600)));
    });
}

#[test]
fn a_renewal_with_the_wrong_token_or_none_that_ever_held_is_lease_lost() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        // Never claimed: the token matches nothing.
        let e = renew(&store, A, t0(), &id, &stranger(), 60)
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::UnknownToken);
        assert_eq!(e.exit_code(), ExitCode::LeaseLost);

        let _ = claim(&store, A, t0(), &id, 60).await;
        let before = rev(&server, &id).await;
        let e = renew(&store, B, t0(), &id, &stranger(), 60)
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::HeldByAnother);
        assert_eq!(rev(&server, &id).await, before, "a refusal writes nothing");

        let e = renew(&store, A, t0(), &t("uwb-404"), &stranger(), 60)
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::NotFound(Missing::Task(_))), "{e:?}");
    });
}

#[test]
fn a_renewal_after_the_reaper_revives_the_claim_with_its_token_and_epoch() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 1).await;
        let reaped = store.expire_leases(t0() + secs(1)).await.unwrap();
        assert_eq!(reaped.len(), 1);

        let now = t0() + secs(30);
        let r = renew(&store, A, now, &id, &g.token, 120).await.unwrap();
        assert_eq!(r.mode, RenewMode::Revived);
        assert_eq!(r.lease_until, now + secs(120));
        assert_eq!(r.lease, lease(120));
        let task = store.task(&id).await.unwrap();
        let held = task.claim().unwrap();
        assert_eq!(
            held.lease,
            Some(lease(120)),
            "a revival records its own length"
        );
        assert_eq!(task.status(), Status::InProgress);
        assert_eq!(held.token, g.token);
        assert_eq!(held.epoch, epoch(1));
        assert_eq!(held.claimed_at, now, "a revive's claimed_at is its own now");
        assert_eq!(task.claim_epoch(), epoch(1));
        assert_eq!(
            task.last_claim(),
            None,
            "the last claim is the live one again"
        );
        assert!(stored(&server, &id).await.get("last_claim").is_none());

        let history = events(&server, &id).await;
        let revived = history.last().unwrap();
        assert_eq!(revived["verb"], "revived");
        assert_eq!(revived["actor"], A);
        assert_eq!(revived["before"], json!({"status": "open"}));
        assert_eq!(
            revived["after"],
            json!({"status": "in_progress", "claim": {"agent": A, "epoch": 1,
                   "lease_until": (now + secs(120)).to_string()}})
        );
    });
}

#[test]
fn a_reaped_holder_whose_task_stopped_being_claimable_is_refused_not_revived() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 1).await;
        let _ = store.expire_leases(t0() + secs(1)).await.unwrap();
        let blocker = create(&store, "blocker").await;
        link(&store, LinkKind::Blocks, &blocker, &id).await;
        let before = rev(&server, &id).await;
        let e = renew(&store, A, t0() + secs(5), &id, &g.token, 60)
            .await
            .unwrap_err();
        assert_eq!(
            lost(&e),
            LeaseLost::NoLongerClaimable {
                why: NotReady::WaitingOnBlockers { open: 1 }
            }
        );
        assert_eq!(rev(&server, &id).await, before);
    });
}

// ---------------------------------------------------------------------------------------------
// release
// ---------------------------------------------------------------------------------------------

#[test]
fn a_release_opens_the_task_and_kills_the_token() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 60).await;
        let now = t0() + secs(10);
        let task = release(&store, A, now, &id, &g.token).await.unwrap();
        assert_eq!(task.status(), Status::Open);
        assert_eq!(task.claim(), None);
        assert_eq!(task.claim_epoch(), epoch(1));
        assert_eq!(
            task.last_claim(),
            Some(&LastClaim {
                agent: agent(A),
                token: g.token.clone(),
                epoch: epoch(1),
                ended: ClaimEnd::Released,
            })
        );
        assert_eq!(
            task,
            store.task(&id).await.unwrap(),
            "the answer is the task as stored"
        );
        assert!(stored(&server, &id).await.get("claim").is_none());

        let history = events(&server, &id).await;
        let e = history.last().unwrap();
        assert_eq!(e["verb"], "released");
        assert_eq!(e["actor"], A);
        assert_eq!(e["after"], json!({"status": "open"}));
        assert_eq!(
            e["before"]["claim"],
            json!({"agent": A, "epoch": 1, "lease_until": (t0() + secs(60)).to_string()})
        );

        // Released twice: the token is dead.
        let e = release(&store, A, now, &id, &g.token).await.unwrap_err();
        assert_eq!(lost(&e), LeaseLost::Released);
        // A token that matches no claim, once a claim has ended, is "claimed since".
        let e = release(&store, A, now, &id, &stranger()).await.unwrap_err();
        assert_eq!(lost(&e), LeaseLost::ClaimedSince);
    });
}

#[test]
fn a_release_with_a_note_writes_it_in_the_same_commit() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 60).await;
        let note = NewNote {
            kind: NoteKind::Report,
            body: "merged as #12".to_owned(),
        };
        let now = t0() + secs(3);
        let task = fresh(
            store
                .release(&at(A, now), &id, &g.token, Some(note), &response)
                .await
                .unwrap(),
        );
        let notes = store.notes(&id).await.unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].kind, NoteKind::Report);
        assert_eq!(notes[0].body, "merged as #12");
        assert_eq!(notes[0].author, agent(A));
        assert_eq!(notes[0].created_at, now);

        // The release and the note are one commit: one rev, two places.
        let history = events(&server, &id).await;
        let [.., released, added] = history.as_slice() else {
            panic!("{history:#?}");
        };
        assert_eq!(released["verb"], "released");
        assert_eq!(added["verb"], "note_added");
        assert_eq!(released["task_rev"], u64::from(task.rev.get()));
        assert_eq!(added["task_rev"], u64::from(task.rev.get()));
        assert_eq!(
            (released["task_seq"].as_u64(), added["task_seq"].as_u64()),
            (Some(0), Some(1))
        );
        assert!(added["before"].is_null());
        assert_eq!(added["after"], json!({"kind": "report", "author": A}));
        // The note takes its `note_added` event's place.
        let stored_note = one(
            &server,
            &format!(
                "SELECT task_rev, task_seq FROM ONLY note WHERE task = {} LIMIT 1;",
                record(&id)
            ),
        )
        .await;
        assert_eq!(
            (&stored_note["task_rev"], &stored_note["task_seq"]),
            (&added["task_rev"], &added["task_seq"])
        );
    });
}

#[test]
fn a_release_by_another_agent_or_of_a_task_never_claimed_is_lease_lost() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let e = release(&store, A, t0(), &id, &stranger())
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::UnknownToken);
        let _ = claim(&store, A, t0(), &id, 60).await;
        let before = rev(&server, &id).await;
        let e = release(&store, B, t0(), &id, &stranger())
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::HeldByAnother);
        assert_eq!(rev(&server, &id).await, before);
        assert_eq!(store.task(&id).await.unwrap().status(), Status::InProgress);
    });
}

#[test]
fn a_release_of_a_claim_the_reaper_ended_marks_it_released() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 1).await;
        let _ = store.expire_leases(t0() + secs(1)).await.unwrap();
        let before = rev(&server, &id).await;
        let task = release(&store, A, t0() + secs(2), &id, &g.token)
            .await
            .unwrap();
        assert_eq!(task.status(), Status::Open);
        assert_eq!(task.last_claim().unwrap().ended, ClaimEnd::Released);
        assert_eq!(task.last_claim().unwrap().token, g.token);
        assert_eq!(u64::from(task.rev.get()), before + 1, "it writes the task");
        let history = events(&server, &id).await;
        let e = history.last().unwrap();
        assert_eq!(e["verb"], "released");
        assert_eq!(
            (&e["before"], &e["after"]),
            (&json!({"status": "open"}), &json!({"status": "open"}))
        );
        // The token is dead now: a renewal can't revive it.
        let e = renew(&store, A, t0() + secs(3), &id, &g.token, 60)
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::Released);
    });
}

// ---------------------------------------------------------------------------------------------
// expire_leases and expire_all
// ---------------------------------------------------------------------------------------------

#[test]
fn the_reaper_ends_the_leases_that_ran_out_in_task_id_order() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let mut ids = Vec::new();
        for n in 1..=11 {
            ids.push(create(&store, &format!("task {n}")).await);
        }
        // uwb-10 and uwb-9 run out (uwb-9 at the very instant of the pass), uwb-2 too, and
        // uwb-3 is live. Claimed out of order, so the answer's order is the store's.
        let now = t0() + secs(10);
        let _ = claim(&store, A, t0(), &ids[9], 5).await;
        let _ = claim(&store, B, t0(), &ids[8], 10).await;
        let _ = claim(&store, A, t0(), &ids[1], 1).await;
        let live = claim(&store, B, t0(), &ids[2], 11).await;
        let live_rev = rev(&server, &ids[2]).await;

        let ended = store.expire_leases(now).await.unwrap();
        let got: Vec<(TaskId, AgentId)> = ended.into_iter().map(|e| (e.task, e.holder)).collect();
        assert_eq!(
            got,
            [
                (t("uwb-2"), agent(A)),
                (t("uwb-9"), agent(B)),
                (t("uwb-10"), agent(A)),
            ]
        );
        for id in ["uwb-2", "uwb-9", "uwb-10"].map(t) {
            let task = store.task(&id).await.unwrap();
            assert_eq!(task.status(), Status::Open, "{id}");
            assert_eq!(task.claim_epoch(), epoch(1), "{id}: the epoch stays");
            assert_eq!(task.last_claim().unwrap().ended, ClaimEnd::Expired, "{id}");
            let history = events(&server, &id).await;
            let e = history.last().unwrap();
            assert_eq!(e["verb"], "expired");
            assert_eq!(e["actor"], "reaper");
            assert_eq!(e["machine"], "musterd");
            assert_eq!(e["after"], json!({"status": "open"}));
            assert_eq!(e["at"].as_str().unwrap().parse::<Timestamp>().unwrap(), now);
            assert_eq!(e["task_rev"], u64::from(task.rev.get()));
        }
        // The live lease is untouched.
        assert_eq!(rev(&server, &ids[2]).await, live_rev);
        assert_eq!(
            store.task(&ids[2]).await.unwrap().claim().unwrap().token,
            live.token
        );
        // Nothing more to end.
        assert_eq!(store.expire_leases(now).await.unwrap(), []);
    });
}

#[test]
fn expire_all_ends_every_claim_live_or_not_in_one_pass_as_admin() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        assert!(
            store.expire_all(t0()).await.unwrap().is_empty(),
            "nobody held a task"
        );
        let ids = [
            create(&store, "a").await,
            create(&store, "b").await,
            create(&store, "c").await,
        ];
        let live = claim(&store, A, t0(), &ids[2], 3600).await;
        let _ = claim(&store, B, t0(), &ids[0], 1).await;
        let open_rev = rev(&server, &ids[1]).await;
        let now = t0() + secs(5);
        let ended = store.expire_all(now).await.unwrap();
        let got: Vec<(TaskId, AgentId)> = ended.into_iter().map(|e| (e.task, e.holder)).collect();
        assert_eq!(
            got,
            [(ids[0].clone(), agent(B)), (ids[2].clone(), agent(A))]
        );
        for id in [&ids[0], &ids[2]] {
            let task = store.task(id).await.unwrap();
            assert_eq!(task.status(), Status::Open);
            assert_eq!(task.last_claim().unwrap().ended, ClaimEnd::Expired);
            assert_eq!(task.claim_epoch(), epoch(1));
            let e = events(&server, id).await.pop().unwrap();
            assert_eq!(e["verb"], "expired");
            assert_eq!(e["actor"], "admin");
            assert_eq!(e["machine"], "musterd");
        }
        assert_eq!(
            rev(&server, &ids[1]).await,
            open_rev,
            "an open task isn't written"
        );

        // A worker still alive revives its claim by renewing.
        let r = renew(&store, A, now, &ids[2], &live.token, 60)
            .await
            .unwrap();
        assert_eq!(r.mode, RenewMode::Revived);
    });
}

/// A run that fails part way keeps the claims it had ended and returns them with the failure
/// (GitHub #527); one that fails before ending any returns the failure alone.
#[test]
fn expire_all_that_fails_part_way_returns_the_claims_it_ended() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let ids = [
            create(&store, "a").await,
            create(&store, "b").await,
            create(&store, "c").await,
        ];
        for id in &ids {
            let _ = claim(&store, A, t0(), id, 3600).await;
        }
        // `in_progress` with no claim breaks an invariant: the run reads it and fails.
        server
            .sql(&format!("UPDATE {} SET claim = NONE;", record(&ids[1])))
            .await
            .unwrap();
        let error = store.expire_all(t0()).await.unwrap_err();
        assert_eq!(error.exit_code(), ExitCode::Internal);
        let StoreError::ExpireAllStopped { ended, source } = error else {
            panic!("{error:?}");
        };
        let got: Vec<(TaskId, AgentId)> = ended.into_iter().map(|e| (e.task, e.holder)).collect();
        assert_eq!(got, [(ids[0].clone(), agent(A))]);
        assert!(matches!(*source, StoreError::Invariant(_)), "{source:?}");
        assert_eq!(
            store.task(&ids[2]).await.unwrap().status(),
            Status::InProgress
        );
        // Again: the broken task is now the first one held, so nothing was ended.
        let error = store.expire_all(t0()).await.unwrap_err();
        assert!(matches!(error, StoreError::Invariant(_)), "{error:?}");
    });
}

// ---------------------------------------------------------------------------------------------
// The scenarios of docs/testing.md
// ---------------------------------------------------------------------------------------------

/// A holds `t`; its lease expires; B claims and releases `t`; then A renews: "lease lost",
/// because `last_claim` is now B's and the epoch moved.
#[test]
fn renewal_after_an_intervening_claim_is_lease_lost() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let a = claim(&store, A, t0(), &id, 1).await;
        let b = claim(&store, B, t0() + secs(2), &id, 60).await;
        assert_eq!(b.mode, ClaimMode::TakeOverExpired);
        let _ = release(&store, B, t0() + secs(3), &id, &b.token)
            .await
            .unwrap();
        let task = store.task(&id).await.unwrap();
        assert_eq!(task.last_claim().unwrap().agent, agent(B));
        assert_eq!(task.claim_epoch(), epoch(2));
        let e = renew(&store, A, t0() + secs(4), &id, &a.token, 60)
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::ClaimedSince);

        // The same when B still holds it: "held by another".
        let b2 = claim(&store, B, t0() + secs(5), &id, 60).await;
        let e = renew(&store, A, t0() + secs(6), &id, &a.token, 60)
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::HeldByAnother);
        assert_eq!(b2.epoch, epoch(3));
    });
}

/// A holds `t` and releases it (or `rex-agent` does, with A's token); then A renews: "lease
/// lost", though nobody claimed `t` since. (`--force`'s block is S5's.)
#[test]
fn a_released_token_is_dead() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let a = claim(&store, A, t0(), &id, 60).await;
        // `rex-agent` releases on the worker's behalf, as another agent, with its token.
        let _ = release(&store, "mac:orch-ad", t0() + secs(1), &id, &a.token)
            .await
            .unwrap();
        let before = rev(&server, &id).await;
        for later in [secs(2), secs(120)] {
            let e = renew(&store, A, t0() + later, &id, &a.token, 60)
                .await
                .unwrap_err();
            assert_eq!(lost(&e), LeaseLost::Released);
        }
        assert_eq!(rev(&server, &id).await, before);
        assert_eq!(store.task(&id).await.unwrap().claim_epoch(), epoch(1));
    });
}

/// A's lease on `t` expires and the reaper ends it. The orchestrator takes `t` back (`block
/// --force` then `unblock`, or `close --outcome wontfix` then `reopen`), which leaves A's
/// `last_claim` released; then A renews: "lease lost", though `t` is open and nobody claimed it.
#[test]
fn a_take_back_stops_a_reaped_holder() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        for by_close in [false, true] {
            let id = create(&store, "relay").await;
            let a = claim(&store, A, t0(), &id, 1).await;
            let reaped = store.expire_leases(t0() + secs(2)).await.unwrap();
            assert_eq!(reaped.len(), 1);
            // Before the take-back, A could still revive: the take-back is what makes it fail.
            assert_eq!(
                store.task(&id).await.unwrap().last_claim().unwrap().ended,
                ClaimEnd::Expired
            );
            if by_close {
                close_wontfix(&store, &id).await;
                let _ = fresh(
                    store
                        .reopen(
                            &at(ORCH, t0() + secs(2)),
                            &id,
                            "back to work".to_owned(),
                            &response,
                        )
                        .await
                        .unwrap(),
                );
            } else {
                block_as_orchestrator(&store, t0() + secs(2), &id, Credential::Force).await;
                let _ = fresh(
                    store
                        .unblock(&at(ORCH, t0() + secs(2)), &id, &response)
                        .await
                        .unwrap(),
                );
            }
            let task = store.task(&id).await.unwrap();
            assert_eq!(task.status(), Status::Open);
            assert_eq!(task.last_claim().unwrap().ended, ClaimEnd::Released);
            let e = renew(&store, A, t0() + secs(3), &id, &a.token, 60)
                .await
                .unwrap_err();
            assert_eq!(lost(&e), LeaseLost::Released, "by close {by_close}");
            assert_eq!(store.task(&id).await.unwrap().status(), Status::Open);
        }
    });
}

/// A's lease on `t` expires and the reaper ends it; `rex-agent` releases A's claim while A's
/// renewal is in flight. Either order ends with `t` open and A's `last_claim` released.
#[test]
fn a_release_races_a_renewal_and_either_order_ends_released() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        for renewal_first in [false, true] {
            let id = create(&store, "relay").await;
            let a = claim(&store, A, t0(), &id, 1).await;
            let _ = store.expire_leases(t0() + secs(1)).await.unwrap();
            let now = t0() + secs(2);

            let pause = Pause::new();
            let p = pause.writer();
            let (s, token, task) = (store.clone(), a.token.clone(), id.clone());
            if renewal_first {
                // The release has read and written, and waits; the renewal revives and
                // commits; the release's commit conflicts, and its retry ends the revived
                // claim.
                let releasing = tokio::spawn(async move {
                    let respond = move |t: &Task| {
                        p.hold();
                        response(t)
                    };
                    s.release(&at("mac:orch-ad", now), &task, &token, None, &respond)
                        .await
                });
                pause.reached().await;
                let r = renew(&store, A, now, &id, &a.token, 60).await.unwrap();
                assert_eq!(r.mode, RenewMode::Revived);
                pause.release();
                let _ = fresh(releasing.await.unwrap().unwrap());
                let history = events(&server, &id).await;
                let verbs: Vec<&str> = history
                    .iter()
                    .map(|e| e["verb"].as_str().unwrap())
                    .collect();
                assert!(
                    verbs.ends_with(&["expired", "revived", "released"]),
                    "{verbs:?}"
                );
            } else {
                // The renewal has read and written its revive, and waits; the release
                // commits; the renewal's commit conflicts, and its retry finds the token dead.
                let renewing = tokio::spawn(async move {
                    let respond = move |r: &muster_store::Renewed| {
                        p.hold();
                        response(r)
                    };
                    s.renew(&at(A, now), &task, &token, lease(60), &respond)
                        .await
                });
                pause.reached().await;
                let _ = release(&store, "mac:orch-ad", now, &id, &a.token)
                    .await
                    .unwrap();
                pause.release();
                let e = renewing.await.unwrap().unwrap_err();
                assert_eq!(lost(&e), LeaseLost::Released);
                let history = events(&server, &id).await;
                let verbs: Vec<&str> = history
                    .iter()
                    .map(|e| e["verb"].as_str().unwrap())
                    .collect();
                assert!(verbs.ends_with(&["expired", "released"]), "{verbs:?}");
            }
            // The paused write had decided (a release, or a revive) and written; its commit
            // conflicted, and its retry answered from the other's commit: a second release
            // that ends the revived claim, or a refusal, which calls no `respond`.
            let calls = if renewal_first { 2 } else { 1 };
            assert_eq!(pause.calls(), calls, "the paused write ran again");
            let task = store.task(&id).await.unwrap();
            assert_eq!(task.status(), Status::Open);
            let last = task.last_claim().unwrap();
            assert_eq!(
                (last.agent.clone(), last.ended),
                (agent(A), ClaimEnd::Released)
            );
            assert_eq!(last.token, a.token);
        }
    });
}

/// Judged by its own lease, not the server's default: a holder with a long lease may make few
/// requests, and one that is gone is told from it once its lease has run out.
#[test]
fn a_claim_is_stale_only_when_its_holder_is_gone_for_longer_than_its_own_lease() {
    const MIN: i64 = 60;
    const HOUR: i64 = 60 * MIN;
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let (long, short) = (create(&store, "long").await, create(&store, "short").await);
        let seen = async |who: &str, now| {
            let agent = agent(who);
            let report = AgentReport {
                agent: &agent,
                kind: AgentKind::Claude,
                model: None,
                launcher: None,
                run: None,
                orchestrator: None,
            };
            store.touch_agent(report, now).await.unwrap();
        };
        let stale = async |after: i64| {
            let found = store.stale_claims(t0() + secs(after), secs(15 * MIN)).await;
            let found = found.unwrap().expect("this store records agents");
            found.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        seen(A, t0()).await;
        let held = claim(&store, A, t0(), &long, 8 * HOUR).await;
        seen(B, t0()).await;
        let _ = claim(&store, B, t0(), &short, 15 * MIN).await;
        assert_eq!(stale(15 * MIN).await, [""; 0]);
        // Two hours later the long one may well be kept, and the short one isn't.
        assert_eq!(stale(2 * HOUR).await, [short.to_string()]);

        // A renewal less than a minute after the last request doesn't move `last_seen`.
        let soon = t0() + secs(50);
        seen(A, soon).await;
        let renewed = renew(&store, A, soon, &long, &held.token, 8 * HOUR).await;
        assert_eq!(renewed.unwrap().lease_until, soon + secs(8 * HOUR));
        assert_eq!(stale(8 * HOUR + 40).await, [short.to_string()]);
        // The holder is really gone: its lease has run out too.
        let both = [long.to_string(), short.to_string()];
        assert_eq!(stale(8 * HOUR + 61).await, both);
        // Another request of its, and it isn't.
        seen(A, t0() + secs(7 * HOUR)).await;
        assert_eq!(stale(8 * HOUR + 61).await, [short.to_string()]);

        // A claim from before lengths were recorded is judged by the server's default.
        let unset = format!("UPDATE {} SET claim.lease = NONE;", record(&long));
        let _ = one(&server, &unset).await;
        assert_eq!(stale(7 * HOUR + 15 * MIN).await, [short.to_string()]);
        assert_eq!(stale(7 * HOUR + 17 * MIN).await, both);
    });
}

/// A's lease on `t` expires and isn't reaped; A claims `t` again and gets its own token back,
/// renewed, while B's claim of `t` at the same moment is refused.
#[test]
fn a_holder_repeats_its_claim_while_another_agent_is_refused() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let a = claim(&store, A, t0(), &id, 1).await;
        let now = t0() + secs(5);

        // B has read the expired lease and written a takeover, and waits; A's repeat commits
        // first; B's commit conflicts, and its retry finds A's live lease.
        let pause = Pause::new();
        let p = pause.writer();
        let (s, task) = (store.clone(), id.clone());
        let b = tokio::spawn(async move {
            let respond = move |g: &ClaimGranted| {
                p.hold();
                granted(g)
            };
            s.claim(&at(B, now), by_id(&task, 60), &respond).await
        });
        pause.reached().await;
        let again = claim(&store, A, now, &id, 60).await;
        pause.release();
        let e = b.await.unwrap().unwrap_err();
        assert_eq!(
            pause.calls(),
            1,
            "B decided a takeover once, and its retry refused"
        );
        assert!(
            matches!(&e, StoreError::AlreadyClaimed { holder } if *holder == agent(A)),
            "{e:?}"
        );
        assert_eq!(again.token, a.token);
        assert_eq!(again.repeat, Repeat::AlreadyYours);
        assert_eq!(again.lease_until, now + secs(60));
        let task = store.task(&id).await.unwrap();
        assert_eq!(task.claim().unwrap().agent, agent(A));
        assert_eq!(task.claim_epoch(), epoch(1));
        let verbs: Vec<Value> = events(&server, &id)
            .await
            .into_iter()
            .map(|e| e["verb"].clone())
            .collect();
        assert_eq!(verbs, [json!("created"), json!("claimed")]);
    });
}

/// Waits until the store answers again, after a cut: the SDK reconnects on its own and replays
/// the session. A read writes nothing, so it can be tried as often as it takes.
async fn until_reconnected(store: &SurrealStore) {
    for _ in 0..100 {
        if store.check_clock().await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the store never reconnected");
}

/// The connection is cut when the server answers the claim's commit, before any of the answer
/// reaches the store: the claim committed, and the store never heard. The retry with the same
/// key returns the original token, and a fresh claim by the same agent returns it too.
///
/// The proxy keys the cut on the commit itself ([`Request::surreal_rpc`]), so what else the
/// connection sends (the SDK's pings, a reconnect) can't move it, and the commit was answered,
/// so committed, before the cut: SurrealDB never cancels it.
#[test]
fn a_lost_answer_is_answered_again_with_the_same_token() {
    run(|| async {
        let Some((server, _store)) = setup().await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let store = SurrealStore::open(as_user(&proxy.address(), server.musterd().unwrap()))
            .await
            .unwrap();
        let id = create(&store, "relay").await;
        let (rev_before, events_before) = (rev(&server, &id).await, events(&server, &id).await);

        let c = at(A, t0());
        proxy.lose_answer(Request::surreal_rpc("commit"));
        let cut = store.claim(&c, by_id(&id, 60), &granted).await;
        // The answer never reached the store: the cut came with it, and the claim failed.
        assert!(matches!(cut, Err(StoreError::Unavailable(_))), "{cut:?}");
        assert_eq!(proxy.cuts(), 1);
        let lost = proxy.lost_answers();
        assert_eq!(lost.len(), 1, "one answer was lost");
        assert!(
            lost[0].windows(7).any(|w| w == b"\x66result"),
            "the lost answer is the commit's success: {:?}",
            lost[0]
        );
        // The first attempt committed: the claim, its rev and its event are there now.
        let claimed = stored(&server, &id).await;
        let token = ClaimToken::from_hex(claimed["claim"]["token"].as_str().unwrap()).unwrap();
        assert_eq!(claimed["rev"].as_u64().unwrap(), rev_before + 1);
        let after = events(&server, &id).await;
        assert_eq!(after.len(), events_before.len() + 1);
        assert_eq!(after.last().unwrap()["verb"], "claimed");

        // The CLI's retry, with the same key, never cut: the first answer, with the token, and
        // nothing written.
        proxy.disarm();
        until_reconnected(&store).await;
        match store.claim(&c, by_id(&id, 60), &granted).await.unwrap() {
            Written::Replayed(r) => assert_eq!(r.body, token.expose().as_bytes()),
            Written::Fresh(g) => panic!("written again: {:?}", g.task),
        }
        assert_eq!(proxy.cuts(), 1, "the retry wasn't cut");
        assert_eq!(rev(&server, &id).await, rev_before + 1);
        assert_eq!(events(&server, &id).await, after);
        // A fresh claim by the same agent: its own claim, the same token.
        let again = claim(&store, A, t0() + secs(1), &id, 60).await;
        assert_eq!(again.token, token);
        assert_eq!(again.repeat, Repeat::AlreadyYours);
        assert_eq!(store.task(&id).await.unwrap().claim_epoch(), epoch(1));
    });
}

// ---------------------------------------------------------------------------------------------
// A claim against a new blocker
// ---------------------------------------------------------------------------------------------

/// `link a blocks b` commits while a claim of `b` holds its snapshot: the claim conflicts, and
/// its retry is refused. In the other order the claim commits first, and the link's retry
/// still links: `b` keeps its claim.
#[test]
fn a_claim_never_commits_after_a_link_that_made_its_task_unready() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        // The link commits first.
        let a = create(&store, "a").await;
        let b = create(&store, "b").await;
        let pause = Pause::new();
        let p = pause.writer();
        let (s, task) = (store.clone(), b.clone());
        let claiming = tokio::spawn(async move {
            let respond = move |g: &ClaimGranted| {
                p.hold();
                granted(g)
            };
            s.claim(&at(A, t0()), by_id(&task, 60), &respond).await
        });
        pause.reached().await;
        link(&store, LinkKind::Blocks, &a, &b).await;
        pause.release();
        let e = claiming.await.unwrap().unwrap_err();
        assert_eq!(
            pause.calls(),
            1,
            "the claim decided once, and its retry refused"
        );
        assert!(
            matches!(
                e,
                StoreError::NotReady(NotReady::WaitingOnBlockers { open: 1 })
            ),
            "{e:?}"
        );
        assert_eq!(store.task(&b).await.unwrap().status(), Status::Open);

        // The claim commits first.
        let c = create(&store, "c").await;
        let d = create(&store, "d").await;
        let pause = Pause::new();
        let p = pause.writer();
        let (s, edge) = (
            store.clone(),
            Link::new(LinkKind::Blocks, c.clone(), d.clone()).unwrap(),
        );
        let linking = tokio::spawn(async move {
            let respond = move |l: &Link| {
                p.hold();
                response(l)
            };
            s.link(&at(B, t0()), edge, &respond).await
        });
        pause.reached().await;
        let g = claim(&store, A, t0(), &d, 60).await;
        pause.release();
        let _ = fresh(linking.await.unwrap().unwrap());
        assert_eq!(
            pause.calls(),
            2,
            "the link's commit conflicted and it ran again"
        );
        let task = store.task(&d).await.unwrap();
        assert_eq!(
            task.claim().unwrap().token,
            g.token,
            "the claim came first, and stands"
        );
        let verbs: Vec<Value> = events(&server, &d)
            .await
            .into_iter()
            .map(|e| e["verb"].clone())
            .collect();
        assert_eq!(verbs, [json!("created"), json!("claimed"), json!("linked")]);
    });
}

/// The no-bump control of `reopen a`, for a task `a` that blocks `b`: `a` open again in one
/// transaction, written by hand without `b`'s `rev` bump.
fn reopen_without_the_bump(a: &TaskId) -> String {
    format!(
        "BEGIN; UPDATE {} SET status = 'open', outcome = NONE, rev += 1; COMMIT;",
        record(a)
    )
}

/// `reopen a` commits while a claim of `b`, which `a` blocks, holds its snapshot: with the
/// dependant's `rev` bump the claim conflicts and its retry is refused; the control without the
/// bump commits the claim of a task whose blocker is open, so the test can see the skew.
///
/// The control's reopen goes through a [`root_session`], and the check that it committed
/// through the store, not [`ScratchServer::sql`]: both run while the claim holds its
/// transaction, inside its deadline, and a loaded host spent 2 s on the two sign-ins.
#[test]
fn a_claim_never_commits_after_a_reopen_that_made_its_task_unready() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let root = root_session(&server).await;
        for bump in [true, false] {
            let a = create(&store, "a").await;
            let b = create(&store, "b").await;
            link(&store, LinkKind::Blocks, &a, &b).await;
            close_wontfix(&store, &a).await;

            let pause = Pause::new();
            let p = pause.writer();
            let (s, task) = (store.clone(), b.clone());
            let claiming = tokio::spawn(async move {
                let respond = move |g: &ClaimGranted| {
                    p.hold();
                    granted(g)
                };
                s.claim(&at(A, t0()), by_id(&task, 60), &respond).await
            });
            pause.reached().await;
            if bump {
                let _ = fresh(
                    store
                        .reopen(&at(ORCH, t0()), &a, "regressed".to_owned(), &response)
                        .await
                        .unwrap(),
                );
            } else {
                sql_on(&root, reopen_without_the_bump(&a)).await;
            }
            assert_eq!(
                store.task(&a).await.unwrap().status(),
                Status::Open,
                "the reopen committed while the claim held its snapshot"
            );
            pause.release();
            let result = claiming.await.unwrap();
            let status = store.task(&b).await.unwrap().status();
            if bump {
                let e = result.unwrap_err();
                assert!(
                    matches!(
                        e,
                        StoreError::NotReady(NotReady::WaitingOnBlockers { open: 1 })
                    ),
                    "{e:?}"
                );
                assert_eq!(status, Status::Open);
            } else {
                // Without the bump the two wrote different records, so both committed: the
                // claim was granted on a snapshot whose blocker was closed.
                let _ = fresh(result.unwrap());
                assert_eq!(status, Status::InProgress, "the control shows the skew");
            }
        }
    });
}

/// A block of `b`'s parent bumps `b`'s `rev` (it bumps each child), so a claim of `b` holding
/// its snapshot conflicts with it and runs again. A parent's status doesn't decide its child's
/// readiness, so the retry claims `b`.
#[test]
fn a_claim_conflicts_with_a_block_of_its_parent() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let a = create(&store, "a").await;
        let b = create(&store, "b").await;
        let parent = create(&store, "parent").await;
        link(&store, LinkKind::ParentOf, &parent, &b).await;
        link(&store, LinkKind::Blocks, &a, &b).await;
        close_wontfix(&store, &a).await;
        let pause = Pause::new();
        let p = pause.writer();
        let (s, task) = (store.clone(), b.clone());
        let claiming = tokio::spawn(async move {
            let respond = move |g: &ClaimGranted| {
                p.hold();
                granted(g)
            };
            s.claim(&at(A, t0()), by_id(&task, 60), &respond).await
        });
        pause.reached().await;
        // The block of the parent bumps each child. A parent's block doesn't change its
        // child's readiness, so the claim's retry claims.
        block_as_orchestrator(&store, t0(), &parent, Credential::NoToken).await;
        pause.release();
        let g = fresh(claiming.await.unwrap().unwrap());
        assert_eq!(
            pause.calls(),
            2,
            "the claim's commit conflicted with the block and ran again"
        );
        assert_eq!(g.task, b);
    });
}

// ---------------------------------------------------------------------------------------------
// Harder races: every answer is one some one-at-a-time order would give
// ---------------------------------------------------------------------------------------------

/// How many times each of the races below runs.
const SHAPE_RUNS: u32 = 30;

/// Holds `n` racing writes inside their transactions until all `n` have decided and written,
/// so every racer's snapshot was taken before anyone committed: the race is certain, not
/// likely. Each racer holds on its own first `respond` only; its retries pass straight through.
#[derive(Clone)]
struct AllWrote {
    n: u32,
    arrived: Arc<(std::sync::Mutex<u32>, std::sync::Condvar)>,
}

/// One racer's hold on an [`AllWrote`].
struct Racer {
    all: AllWrote,
    first: AtomicBool,
    calls: AtomicU32,
}

impl AllWrote {
    fn new(n: u32) -> Self {
        Self {
            n,
            arrived: Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new())),
        }
    }

    fn racer(&self) -> Arc<Racer> {
        Arc::new(Racer {
            all: self.clone(),
            first: AtomicBool::new(true),
            calls: AtomicU32::new(0),
        })
    }
}

impl Racer {
    /// Called from `respond`, inside the racer's transaction.
    fn hold(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.first.swap(false, Ordering::SeqCst) {
            return;
        }
        tokio::task::block_in_place(|| {
            let (count, all_here) = &*self.all.arrived;
            let mut here = count.lock().unwrap();
            *here += 1;
            all_here.notify_all();
            let (here, waited) = all_here
                .wait_timeout_while(here, Duration::from_secs(5), |h| *h < self.all.n)
                .unwrap();
            assert!(
                !waited.timed_out(),
                "only {} of {} racers decided and wrote",
                *here,
                self.all.n
            );
        });
    }

    /// Called once the racer's call has returned. One that gave up before it wrote anything
    /// counts as arrived, so the others needn't wait for it.
    fn finished(&self) {
        if self.first.swap(false, Ordering::SeqCst) {
            let (count, all_here) = &*self.all.arrived;
            *count.lock().unwrap() += 1;
            all_here.notify_all();
        }
    }

    fn calls(&self) -> u32 {
        self.calls.load(Ordering::SeqCst)
    }
}

/// A's lease on `t` ran out and nobody reaped it. At one instant A claims `t` again, and B and
/// C each claim it, a takeover; all three decide and write before any commits. One order or
/// another: if A commits first, it keeps its claim and token and B and C are refused naming
/// A; if B (or C) commits first, it takes `t` over at epoch 2 with A's claim as expired, and
/// the other two are refused naming it. Exactly one holder, and A's renewal after a takeover
/// is "lease lost". A loser may give up instead.
#[test]
fn a_takeover_racing_another_and_the_holders_repeat_leaves_one_holder() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::SurrealKv).await else {
            return;
        };
        let calm = patient(&server).await;
        let third = "mac:w-third-2";
        let mut winners: BTreeMap<&str, u32> = BTreeMap::new();
        let mut gave_ups = GaveUps::default();
        for _ in 0..SHAPE_RUNS {
            let id = create(&calm, "shape").await;
            let a = claim(&calm, A, t0(), &id, 1).await;
            let now = t0() + secs(5);
            let all = AllWrote::new(3);
            let mut racers = Vec::new();
            for who in [A, B, third] {
                let (s, id, racer) = (store.clone(), id.clone(), all.racer());
                racers.push(tokio::spawn(async move {
                    let r = Arc::clone(&racer);
                    let respond = move |g: &ClaimGranted| {
                        r.hold();
                        granted(g)
                    };
                    let result = s.claim(&at(who, now), by_id(&id, 60), &respond).await;
                    racer.finished();
                    (who, result, racer.calls())
                }));
            }
            let mut won = Vec::new();
            let mut refused = Vec::new();
            let mut gave_up = Vec::new();
            let mut wrote = 0;
            for racer in racers {
                let (who, result, calls) = racer.await.unwrap();
                wrote += u32::from(calls > 0);
                match result {
                    Ok(w) => won.push((who, fresh(w))),
                    Err(StoreError::AlreadyClaimed { holder }) => refused.push((who, holder)),
                    Err(e) => match GaveUp::from_error(&e) {
                        Some(g) => gave_up.push((who, g)),
                        None => panic!("{who}: {e:?}"),
                    },
                }
            }
            gave_ups.count(gave_up.iter().map(|(_, g)| *g)).await;
            // The race happened: all three decided and wrote before anyone committed.
            assert!(wrote == 3 || !gave_up.is_empty(), "only {wrote} wrote");

            // What the database holds says who won: a takeover moves the epoch, and A's repeat
            // moves its lease's end. Neither means nobody won, which no order gives.
            let task = calm.task(&id).await.unwrap();
            let held = task.claim().unwrap();
            let winner = [A, B, third]
                .into_iter()
                .find(|who| agent(who) == held.agent)
                .unwrap();
            if winner == A {
                assert_eq!(held.lease_until, now + secs(60), "nobody won {id}");
            }
            // Only the winner was told it won, or its deadline passed with its commit sent.
            // Everyone else was refused, naming it, or gave up.
            assert!(won.iter().all(|(who, _)| *who == winner), "{won:?}");
            assert!(
                won.len() == 1 || gave_up.contains(&(winner, GaveUp::TimedOut)),
                "{winner} holds {id}: won {won:?}, refused {refused:?}, gave up {gave_up:?}"
            );
            assert!(
                refused.iter().all(|(_, h)| *h == agent(winner)),
                "{refused:?}"
            );
            // The losers wrote nothing: one commit after A's first claim.
            assert_eq!(rev(&server, &id).await, 3);
            let verbs = verbs_of(&server, &id).await;
            if winner == A {
                if let Some((_, g)) = won.first() {
                    assert_eq!(g.repeat, Repeat::AlreadyYours);
                    assert_eq!(g.token, held.token);
                }
                assert_eq!(held.token, a.token);
                assert_eq!(task.claim_epoch(), epoch(1));
                assert_eq!(task.last_claim(), None);
                assert_eq!(verbs, ["created", "claimed"]);
            } else {
                if let Some((_, g)) = won.first() {
                    assert_eq!(
                        (g.repeat, g.mode),
                        (Repeat::New, ClaimMode::TakeOverExpired)
                    );
                    assert_eq!(g.token, held.token);
                }
                assert_eq!(task.claim_epoch(), epoch(2));
                let last = task.last_claim().unwrap();
                assert_eq!(
                    (&last.agent, &last.token, last.epoch, last.ended),
                    (&agent(A), &a.token, epoch(1), ClaimEnd::Expired)
                );
                assert_eq!(verbs, ["created", "claimed", "expired", "claimed"]);
                // No renewal succeeds after a takeover.
                let e = renew(&calm, A, now, &id, &a.token, 60).await.unwrap_err();
                assert_eq!(lost(&e), LeaseLost::HeldByAnother);
            }
            *winners.entry(winner).or_default() += 1;
        }
        eprintln!("winners: {winners:?}");
        gave_ups.report("a takeover, another and the holder's repeat");
    });
}

/// A's lease on `t` ran out. A's renewal has read the unreaped lease and written its
/// extension, and holds its transaction, while the reaper's pass ends the claim and commits.
/// The renewal's commit conflicts, and its retry revives the claim: the order "reaper, then
/// renewal". A holds `t` at epoch 1 with its own token either way.
#[test]
fn a_renewal_racing_the_reaper_revives_what_the_reaper_ended() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "shape").await;
        let a = claim(&store, A, t0(), &id, 1).await;
        let now = t0() + secs(2);
        let pause = Pause::new();
        let p = pause.writer();
        let (s, task, token) = (store.clone(), id.clone(), a.token.clone());
        let renewing = tokio::spawn(async move {
            let respond = move |r: &muster_store::Renewed| {
                p.hold();
                response(r)
            };
            s.renew(&at(A, now), &task, &token, lease(60), &respond)
                .await
        });
        pause.reached().await;
        let reaped = store.expire_leases(now).await.unwrap();
        assert_eq!(
            reaped.len(),
            1,
            "the reaper ended the claim the renewal had read"
        );
        pause.release();
        let r = fresh(renewing.await.unwrap().unwrap());
        assert_eq!(
            pause.calls(),
            2,
            "the renewal's commit conflicted and it ran again"
        );
        assert_eq!(r.mode, RenewMode::Revived);
        let task = store.task(&id).await.unwrap();
        let held = task.claim().unwrap();
        assert_eq!(
            (&held.agent, &held.token, held.epoch),
            (&agent(A), &a.token, epoch(1))
        );
        assert_eq!(task.last_claim(), None);
        let verbs: Vec<Value> = events(&server, &id)
            .await
            .into_iter()
            .map(|e| e["verb"].clone())
            .collect();
        assert_eq!(
            verbs,
            [
                json!("created"),
                json!("claimed"),
                json!("expired"),
                json!("revived")
            ]
        );
    });
}

/// The holder's 15-minute renewal has read, decided and written, and waits, while its own
/// 2-hour renewal commits. The short one's commit conflicts, and its retry decides again from
/// the 2-hour lease and keeps its end (GitHub #351): whichever renewal commits last, a renewal
/// never shortens the lease, and the claim keeps its token and epoch.
#[test]
fn a_short_renewal_racing_a_long_one_keeps_the_long_lease() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let a = claim(&store, A, t0(), &id, 900).await;
        let now = t0() + secs(60);
        let pause = Pause::new();
        let p = pause.writer();
        let (s, task, token) = (store.clone(), id.clone(), a.token.clone());
        let short = tokio::spawn(async move {
            let respond = move |r: &muster_store::Renewed| {
                p.hold();
                response(r)
            };
            s.renew(&at(A, now), &task, &token, lease(900), &respond)
                .await
        });
        pause.reached().await;
        let long = renew(&store, A, now, &id, &a.token, 7_200).await.unwrap();
        assert_eq!(long.lease_until, now + secs(7_200));
        pause.release();
        let r = fresh(short.await.unwrap().unwrap());
        assert_eq!(
            pause.calls(),
            2,
            "the short renewal's commit conflicted and it ran again"
        );
        assert_eq!(r.mode, RenewMode::Extended);
        assert_eq!(r.lease_until, long.lease_until);
        let task = store.task(&id).await.unwrap();
        let held = task.claim().unwrap();
        assert_eq!(
            (&held.token, held.epoch, held.lease_until),
            (&a.token, epoch(1), long.lease_until)
        );
    });
}

/// A's lease on `t` ran out and nobody reaped it. A releases `t` while B claims it, a
/// takeover; both decide and write before either commits. Either the release commits first
/// (B's retry claims an open task, fresh, with A's claim released) or B's takeover does (A's
/// retry finds B holding `t`: "lease lost"). Exactly one holder, B, at epoch 2. If one side
/// gives up, the other's write stands alone: B's takeover, or the release, which leaves `t`
/// open.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one race and its judgement: each order the two writes can leave, checked whole"
)]
fn a_release_racing_a_takeover_answers_as_one_order() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::SurrealKv).await else {
            return;
        };
        let calm = patient(&server).await;
        let mut orders: BTreeMap<&str, u32> = BTreeMap::new();
        let mut gave_ups = GaveUps::default();
        for _ in 0..SHAPE_RUNS {
            let id = create(&calm, "shape").await;
            let a = claim(&calm, A, t0(), &id, 1).await;
            let now = t0() + secs(5);
            let all = AllWrote::new(2);
            let (s, task, token, racer) = (store.clone(), id.clone(), a.token.clone(), all.racer());
            let releasing = tokio::spawn(async move {
                let r = Arc::clone(&racer);
                let respond = move |t: &Task| {
                    r.hold();
                    response(t)
                };
                let result = s.release(&at(A, now), &task, &token, None, &respond).await;
                racer.finished();
                (result, racer.calls())
            });
            let (s, task, racer) = (store.clone(), id.clone(), all.racer());
            let claiming = tokio::spawn(async move {
                let r = Arc::clone(&racer);
                let respond = move |g: &ClaimGranted| {
                    r.hold();
                    granted(g)
                };
                let result = s.claim(&at(B, now), by_id(&task, 60), &respond).await;
                racer.finished();
                (result, racer.calls())
            });
            let (released, release_calls) = releasing.await.unwrap();
            let (claimed, claim_calls) = claiming.await.unwrap();
            let release_gave_up = released.as_ref().err().and_then(GaveUp::from_error);
            let claim_gave_up = claimed.as_ref().err().and_then(GaveUp::from_error);
            gave_ups
                .count(release_gave_up.into_iter().chain(claim_gave_up))
                .await;
            assert!(
                (release_calls > 0 && claim_calls > 0)
                    || release_gave_up.or(claim_gave_up).is_some(),
                "both the release and the takeover decided and wrote before either committed"
            );

            // The events say which writes committed. A write that did was answered so, or its
            // deadline passed with its commit sent; one that didn't gave up, or was the
            // release refused after the takeover.
            let verbs = verbs_of(&server, &id).await;
            let verbs: Vec<&str> = verbs.iter().map(String::as_str).collect();
            let release_stood = released.is_ok() || release_gave_up == Some(GaveUp::TimedOut);
            let claim_stood = claimed.is_ok() || claim_gave_up == Some(GaveUp::TimedOut);
            let (order, b_took, ended, commits) = match verbs[..] {
                ["created", "claimed", "released", "claimed"] => {
                    assert!(release_stood, "{released:?}");
                    assert!(claim_stood, "{claimed:?}");
                    // The release committed first and the claim retried on the open task.
                    // SurrealKV checks conflicts against in-flight commits, so retries can
                    // still see the old snapshot before the winner becomes visible.
                    assert!(claim_calls >= 2, "the takeover retried as a fresh claim");
                    (
                        "release first",
                        Some(ClaimMode::Fresh),
                        ClaimEnd::Released,
                        2,
                    )
                }
                ["created", "claimed", "expired", "claimed"] => {
                    // The takeover committed first; the release's retry found B holding.
                    assert!(claim_stood, "{claimed:?}");
                    match &released {
                        Err(e) if release_gave_up.is_none() => {
                            assert_eq!(lost(e), LeaseLost::HeldByAnother);
                        }
                        _ => assert!(release_gave_up.is_some(), "{released:?}"),
                    }
                    let mode = Some(ClaimMode::TakeOverExpired);
                    ("takeover first", mode, ClaimEnd::Expired, 1)
                }
                ["created", "claimed", "released"] => {
                    assert!(release_stood, "{released:?}");
                    assert!(claim_gave_up.is_some(), "{claimed:?}");
                    ("release alone", None, ClaimEnd::Released, 1)
                }
                _ => panic!("no order leaves {verbs:?}: {released:?}, {claimed:?}"),
            };
            let task = calm.task(&id).await.unwrap();
            let last = task.last_claim().unwrap();
            assert_eq!(
                (&last.agent, &last.token, last.ended),
                (&agent(A), &a.token, ended)
            );
            assert_eq!(rev(&server, &id).await, 2 + commits);
            if let Ok(w) = released {
                assert_eq!(fresh(w).status(), Status::Open);
            }
            if let Some(mode) = b_took {
                let held = task.claim().unwrap();
                assert_eq!(held.agent, agent(B));
                assert_eq!(task.claim_epoch(), epoch(2));
                if let Ok(w) = claimed {
                    let g = fresh(w);
                    assert_eq!((g.mode, g.epoch, &g.token), (mode, epoch(2), &held.token));
                }
            } else {
                assert_eq!(task.status(), Status::Open);
                assert_eq!(task.claim_epoch(), epoch(1));
            }
            *orders.entry(order).or_default() += 1;
        }
        eprintln!("orders: {orders:?}");
        gave_ups.report("a release against a takeover");
    });
}

/// Two claims of the next ready task over three ready tasks: both read the same candidates,
/// pick the top one and write it before either commits. The other claim can conflict more
/// than once before the winner becomes visible. Its eventual success takes the next task.
/// Each agent holds one task and the third stays open, as in a serial run. If one gives up,
/// the other holds the top task, and nobody the rest. The runs alternate between a claim in
/// the project and one in any project, whose candidates are read a status at a time and merged
/// (GitHub #102).
#[test]
fn two_claims_of_the_next_ready_task_over_three_take_one_each() {
    run(|| async {
        let Some((server, store)) = setup_on(Storage::SurrealKv).await else {
            return;
        };
        let calm = patient(&server).await;
        let mut gave_ups = GaveUps::default();
        for run in 0..SHAPE_RUNS {
            let project = (run % 2 == 0).then(uwb);
            let ids = [
                create(&calm, "one").await,
                create(&calm, "two").await,
                create(&calm, "three").await,
            ];
            let all = AllWrote::new(2);
            let firsts = Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut racers = Vec::new();
            for who in [A, B] {
                let (s, racer, firsts) = (store.clone(), all.racer(), Arc::clone(&firsts));
                let project = project.clone();
                racers.push(tokio::spawn(async move {
                    let r = Arc::clone(&racer);
                    let respond = move |g: &ClaimGranted| {
                        if r.calls() == 0 {
                            firsts.lock().unwrap().push(g.task.clone());
                        }
                        r.hold();
                        granted(g)
                    };
                    let result = s
                        .claim(&at(who, t0()), next_ready(project, &[]), &respond)
                        .await;
                    racer.finished();
                    (who, result)
                }));
            }
            let mut got = Vec::new();
            for racer in racers {
                got.push(racer.await.unwrap());
            }
            let gave_up: Vec<GaveUp> = got
                .iter()
                .filter_map(|(_, r)| r.as_ref().err().and_then(GaveUp::from_error))
                .collect();
            gave_ups.count(gave_up.iter().copied()).await;
            // The race happened: both picked the top task on the same snapshot and wrote it.
            let firsts = firsts.lock().unwrap().clone();
            assert!(firsts.iter().all(|t| *t == ids[0]), "{firsts:?}");
            assert!(firsts.len() == 2 || !gave_up.is_empty(), "{firsts:?}");

            // Who holds each task, as stored. A task nobody holds was never written.
            let mut holders = Vec::new();
            for id in &ids {
                let task = calm.task(id).await.unwrap();
                let verbs = verbs_of(&server, id).await;
                if let Some(held) = task.claim() {
                    assert_eq!(task.claim_epoch(), epoch(1), "{id}");
                    assert_eq!(verbs, ["created", "claimed"], "{id}");
                    holders.push((held.agent.clone(), held.token.clone(), id.clone()));
                } else {
                    assert_eq!(task.status(), Status::Open, "{id}");
                    assert_eq!(verbs, ["created"], "{id}");
                }
            }
            // Somebody won, and the claims took the ready tasks from the top.
            assert!(!holders.is_empty(), "nobody claimed: {got:?}");
            let taken: Vec<&TaskId> = holders.iter().map(|(_, _, id)| id).collect();
            assert_eq!(taken, ids.iter().take(taken.len()).collect::<Vec<_>>());
            let mut answered = 0;
            for (who, result) in got {
                let mine: Vec<_> = holders.iter().filter(|(a, ..)| *a == agent(who)).collect();
                answered += mine.len();
                match result {
                    Ok(w) => {
                        let g = fresh(w);
                        assert_eq!(g.epoch, epoch(1));
                        assert_eq!(mine.len(), 1, "{who} holds one task: {holders:?}");
                        assert_eq!((&mine[0].1, &mine[0].2), (&g.token, &g.task));
                    }
                    Err(e) => match GaveUp::from_error(&e) {
                        Some(GaveUp::Busy) => assert!(mine.is_empty(), "{who} was busy: {mine:?}"),
                        Some(GaveUp::TimedOut) => assert!(mine.len() <= 1, "{who}: {mine:?}"),
                        None => panic!("{who}: {e:?}"),
                    },
                }
            }
            assert_eq!(answered, holders.len(), "only the racers hold: {holders:?}");
            // Clear this run's claims, so the next run's candidates are its own.
            let _ = calm.expire_all(t0()).await.unwrap();
            for id in &ids {
                server_defer(&server, id).await;
            }
        }
        gave_ups.report("two claims of the next ready task");
    });
}

/// Takes `id` out of the next runs' candidates: deferred far past every test's clock.
async fn server_defer(server: &ScratchServer, id: &TaskId) {
    server
        .sql(&format!(
            "UPDATE {} SET defer_until = d'2100-01-01T00:00:00Z', rev += 1;",
            record(id)
        ))
        .await
        .unwrap();
}

/// A session on `server` as root, signed in once. [`ScratchServer::sql`] is a request of its
/// own that signs root in again, and the server checks root's password hash on each sign-in;
/// a query on this session is only the query.
async fn root_session(server: &ScratchServer) -> Surreal<Any> {
    let db = any::connect(format!("ws://{}", server.address()))
        .await
        .unwrap();
    let root = server.root();
    db.signin(auth::Root {
        username: root.username.clone(),
        password: root.password.clone(),
    })
    .await
    .unwrap();
    db.use_ns(NAMESPACE).use_db(DATABASE).await.unwrap();
    db
}

/// Runs `query` on `db`, a [`root_session`], and fails on any statement's error.
async fn sql_on(db: &Surreal<Any>, query: String) {
    db.query(query)
        .await
        .and_then(surrealdb::IndexedResults::check)
        .unwrap();
}

/// As [`server_defer`], on `db`, a [`root_session`].
async fn defer_on(db: &Surreal<Any>, id: &TaskId) {
    sql_on(
        db,
        format!(
            "UPDATE {} SET defer_until = d'2100-01-01T00:00:00Z', rev += 1;",
            record(id)
        ),
    )
    .await;
}

/// A claim of the next ready task tries up to 5 candidates (docs/concurrency.md, step 4): six
/// ready tasks, and each attempt's pick is taken from it (deferred, by root) after it wrote
/// and before it commits, so each commit conflicts. With four attempts lost the fifth claims
/// the fifth task; with five lost, the claim gives up, busy.
///
/// Each pick is taken through a [`root_session`], not [`ScratchServer::sql`]: `respond` runs
/// inside the claim's deadline, and on a loaded host the four sign-ins over HTTP took up to
/// 1.8 s of it, so under a 2-second one the claim timed out on the test's own writes.
#[test]
fn a_claim_of_the_next_ready_task_tries_up_to_five() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let root = root_session(&server).await;
        for lose in [4_u32, 5] {
            let ids: Vec<TaskId> = {
                let mut ids = Vec::new();
                for n in 0..6 {
                    ids.push(create(&store, &format!("candidate {n}")).await);
                }
                ids
            };
            let calls = Arc::new(AtomicU32::new(0));
            let picked = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (c, p, db) = (Arc::clone(&calls), Arc::clone(&picked), &root);
            let respond = move |g: &ClaimGranted| {
                let n = c.fetch_add(1, Ordering::SeqCst) + 1;
                p.lock().unwrap().push(g.task.clone());
                if n <= lose {
                    let handle = tokio::runtime::Handle::current();
                    tokio::task::block_in_place(|| {
                        handle.block_on(async { defer_on(db, &g.task).await });
                    });
                }
                granted(g)
            };
            let result = store
                .claim(&at(A, t0()), next_ready(Some(uwb()), &[]), &respond)
                .await;
            let picked = picked.lock().unwrap().clone();
            if lose == 4 {
                let g = fresh(result.unwrap());
                assert_eq!(calls.load(Ordering::SeqCst), 5);
                assert_eq!(picked, ids[..5]);
                assert_eq!(g.task, ids[4]);
                let _ = store.expire_all(t0()).await.unwrap();
            } else {
                assert!(matches!(result, Err(StoreError::Busy)), "{result:?}");
                assert_eq!(calls.load(Ordering::SeqCst), 5, "five candidates tried");
                assert_eq!(picked, ids[..5]);
            }
            for id in &ids {
                server_defer(&server, id).await;
            }
        }
    });
}

/// The write that voids a round bumps the spawned task's `rev` (`StepChange::void`), so a
/// release that read the round as live conflicts with it, and its retry closes the task as
/// superseded, as any lease ending after the round moved does.
#[test]
fn a_lease_ending_that_meets_a_voided_round_closes_the_spawned_task() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        server.sql("CREATE procedure:['uwb','pr',1] SET project=project:uwb, name='pr',
            version=1, defined_by='mac:a', defined_at=time::now(),
            definition={step:[{name:'audit',kind:'task',task:{title:'Review',body:'',exclude:'authors'}}]};").await.unwrap();
        for ending in ["release", "expiry", "expire-all"] {
            let parent = create(&store, "run").await;
            let child = create(&store, "review").await;
            server
                .sql(&format!(
                    "UPDATE {} SET procedure={{name:'pr', version:1, step:'audit',
                since:'2026-11-24T12:00:00Z', round:1, rounds:{{audit:1}}, heads:[], start:{{}},
                evidence:{{}}, authors:['{A}'], awaits:'{child}', breaches:0}};
                UPDATE {} SET serves={{task:{}, step:'audit', round:1}};",
                    record(&parent),
                    record(&child),
                    record(&parent)
                ))
                .await
                .unwrap();
            assert!(matches!(
                claim_err(&store, A, t0(), by_id(&child, 1)).await,
                StoreError::NotReady(NotReady::ProcedureAuthor)
            ));
            if ending == "release" {
                for project in [None, Some(uwb())] {
                    let request = next_ready(project, &[]);
                    let ClaimTarget::NextReady(query) = &request.target else {
                        unreachable!()
                    };
                    assert_eq!(store.ready(query, t0()).await.unwrap()[0].id, child);
                    assert!(matches!(
                        claim_err(&store, A, t0(), request).await,
                        StoreError::NotFound(Missing::ReadyTask)
                    ));
                }
            }
            let held = claim(&store, B, t0(), &child, 1).await;
            let before = rev(&server, &child).await;
            let pause = Pause::new();
            let pending = if ending == "release" {
                let (s, id, token, writer) = (
                    store.clone(),
                    child.clone(),
                    held.token.clone(),
                    pause.writer(),
                );
                let release = tokio::spawn(async move {
                    let respond = move |task: &Task| {
                        writer.hold();
                        response(task)
                    };
                    s.release(&at(B, t0()), &id, &token, None, &respond).await
                });
                pause.reached().await;
                Some(release)
            } else {
                None
            };
            server
                .sql(&format!(
                    "BEGIN; UPDATE {} SET procedure.ended='detached'; \
                     UPDATE {} SET rev += 1; COMMIT;",
                    record(&parent),
                    record(&child)
                ))
                .await
                .unwrap();
            assert_eq!(rev(&server, &child).await, before + 1);
            let now = t0() + secs(2);
            match ending {
                "release" => {
                    pause.release();
                    let result = fresh(pending.unwrap().await.unwrap().unwrap());
                    assert_eq!(
                        result.state().closure().unwrap().outcome,
                        Outcome::Superseded
                    );
                    assert_eq!(pause.calls(), 2);
                }
                "expiry" => assert_eq!(store.expire_leases(now).await.unwrap()[0].task, child),
                _ => assert_eq!(store.expire_all(t0()).await.unwrap()[0].task, child),
            }
            let task = store.task(&child).await.unwrap();
            assert_eq!(task.state().closure().unwrap().outcome, Outcome::Superseded);
            assert!(renew(&store, B, now, &child, &held.token, 1).await.is_err());
            assert!(matches!(
                store
                    .reopen(&at(A, now), &child, "again".into(), &response)
                    .await,
                Err(StoreError::NotReady(NotReady::VoidRound))
            ));
        }
    });
}

/// No agent holds a task at a run's `work` step unrecorded: it could then die, be forced past
/// and audit its own work. A claim, and a revival of a claim that expired before the run started
/// (by a renewal, a close or a block), each write the holder into the run's authors in their own
/// commit. A release revives nothing, so it records nobody. A run that already has 64 other
/// authors refuses each, and a claim of the next ready task passes over it.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one table of the ways to come to hold a task, each with a full run and one with room"
)]
fn the_holder_of_a_work_step_is_an_author_of_the_run() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        server
            .sql(
                "CREATE procedure:['uwb','pr',1] SET project=project:uwb, name='pr', version=1,
                defined_by='mac:a', defined_at=time::now(),
                definition={name:'pr', step:[{name:'build',kind:'work'}]};",
            )
            .await
            .unwrap();
        let later = t0() + secs(2);
        // A task whose holder's claim expired before a run started on it, with `authors`.
        let expired = async |authors: &[String]| {
            let id = create(&store, "claimed before the run started").await;
            let held = claim(&store, A, t0(), &id, 1).await;
            assert_eq!(store.expire_leases(later).await.unwrap().len(), 1);
            server
                .sql(&format!(
                    "UPDATE {} SET procedure={{name:'pr', version:1, step:'build',
                    since:'2026-11-24T12:00:00Z', round:1, rounds:{{build:1}}, heads:[], start:{{}},
                    evidence:{{}}, authors:{}, breaches:0}};",
                    record(&id),
                    json!(authors)
                ))
                .await
                .unwrap();
            (id, held.token)
        };
        let act = async |how: &str, id: &TaskId, token: &ClaimToken| {
            let credential = Credential::Token(token.clone());
            let ctx = at(A, later);
            match how {
                "claim" => store.claim(&ctx, by_id(id, 60), &granted).await.map(drop),
                "renew" => renew(&store, A, later, id, token, 60).await.map(drop),
                "close" => {
                    let request = CloseRequest {
                        task: id.clone(),
                        outcome: Outcome::Wontfix,
                        credential,
                        duplicate_of: None,
                        report: None,
                    };
                    store.close(&ctx, request, &response).await.map(drop)
                }
                "block" => {
                    let request = BlockRequest {
                        task: id.clone(),
                        on: BlockedOn::Person,
                        reason: "stuck".to_owned(),
                        credential,
                    };
                    store.block(&ctx, request, &response).await.map(drop)
                }
                _ => release(&store, A, later, id, token).await.map(drop),
            }
        };
        let full: Vec<String> = (0..64).map(|n| format!("mac:author-{n:02}")).collect();
        for how in ["claim", "renew", "close", "block", "release"] {
            let (id, token) = expired(&[B.to_owned()]).await;
            act(how, &id, &token).await.unwrap();
            let run = stored(&server, &id).await["procedure"].clone();
            let authors = if how == "release" {
                json!([B])
            } else {
                json!([B, A])
            };
            assert_eq!(run["authors"], authors, "{how}");
            let ended = if how == "close" {
                json!("abandoned")
            } else {
                Value::Null
            };
            assert_eq!(run["ended"], ended, "{how}");

            let (id, token) = expired(&full).await;
            let before = stored(&server, &id).await;
            let refused = act(how, &id, &token).await;
            if how == "release" {
                refused.unwrap();
            } else {
                assert!(
                    matches!(refused, Err(StoreError::Gate(GateError::AuthorLimit))),
                    "{how}: {refused:?}"
                );
                assert_eq!(stored(&server, &id).await, before, "{how}: nothing written");
                close_wontfix(&store, &id).await;
            }
        }
        // `ready` still lists a run that has 64 authors, and a claim of the next ready task goes
        // on to the next one.
        server
            .sql(
                "UPDATE task SET status = 'closed', claim = NONE, outcome = 'wontfix', \
                  blocked = NONE WHERE status != 'closed';",
            )
            .await
            .unwrap();
        let (id, _) = expired(&full).await;
        for project in [None, Some(uwb())] {
            let after = create(&store, "after it").await;
            let request = next_ready(project, &[]);
            let ClaimTarget::NextReady(query) = &request.target else {
                unreachable!()
            };
            assert_eq!(store.ready(query, later).await.unwrap()[0].id, id);
            let taken = store.claim(&at(A, later), request, &granted).await;
            assert_eq!(fresh(taken.unwrap()).task, after);
        }
    });
}
