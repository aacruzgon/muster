//! S5's lifecycle and notes against a real `surreal start` (4.0.1), T1's `ScratchServer`
//! provisioned as production is: `close` (each outcome, `duplicate` and `--force` from every
//! status), `block` (with `--force`), `unblock`, `reopen`, `defer` and `add_note`, each
//! documented behaviour and error; the dependants' and children's `rev` bumps; and the races of
//! docs/testing.md, "The concurrency tests in detail", that S5's methods take part in, each made
//! deterministic, with a control without the bump beside each bump. The claim against a reopened
//! blocker, with its control, a claim against a block of a parent, and the take-backs that stop
//! a reaped holder are in `tests/claim.rs`, beside S4's other claim scenarios, which call S5's
//! methods; a release racing a renewal is S4's, and there too.
//!
//! The store signs in as `musterd`. Root, through `ScratchServer::sql`, reads what landed, makes
//! the project (S6's `create_project` hasn't landed), plants records that break an invariant,
//! and writes the no-bump controls by hand.
//!
//! **Pausing a transaction.** `respond` runs inside the write's transaction, after its decision
//! and its writes and before its commit ([`muster_store::Respond`]). A test that needs a race in
//! a given order hands a write a `respond` that pauses its first call ([`Pause`]): the write has
//! read its snapshot and written, and holds both open, while the test runs the other write to
//! its commit; then it lets the paused one commit, which conflicts, and its retry reads the
//! other's commit. Each test asserts that the pause was reached and how many times the paused
//! write decided (`respond` calls), so it shows the race happened before it judges the answer
//! (rule 17).
//!
//! Each test skips, with a message, when there is no `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#[path = "support/pause.rs"]
mod pause;
#[path = "support/runtime.rs"]
mod runtime;

use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Action, AgentId, BlockedOn, ClaimEnd, ClaimToken, Credential, ExitCode, IdempotencyKey,
    InvariantViolation, Lease, LeaseLost, Link, LinkKind, NotReady, Note, NoteKind, Outcome,
    Priority, ProjectKey, RuleViolation, Status, Task, TaskId, TaskKind, Title,
};
use muster_store::migrate;
use muster_store::{
    BlockRequest, ClaimGranted, ClaimRequest, ClaimTarget, CloseRequest, ConnectOptions,
    Connection, Credentials, Missing, NewTask, Password, RequestHash, Store, StoreError,
    StoredResponse, SurrealStore, WriteContext, Written,
};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use pause::Pause;
use runtime::run;
use serde_json::{Value, json};

const A: &str = "mac:w-build-3";
const B: &str = "debian:w-other-1";
const ORCH: &str = "mac:orch-ad";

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

/// A migrated server with project `uwb`, and a store on it as `musterd`; `None` to skip.
async fn setup() -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&as_user(&server.address(), server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = SurrealStore::open(as_user(&server.address(), server.musterd().unwrap()))
        .await
        .unwrap();
    // S6 owns `create_project`; until it lands, root makes the project.
    server
        .sql("CREATE project:uwb SET name = 'uwb';")
        .await
        .unwrap();
    Some((server, store))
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

fn verbs(history: &[Value]) -> Vec<&str> {
    history
        .iter()
        .map(|e| e["verb"].as_str().unwrap())
        .collect()
}

/// Every note on `id` as stored, in commit order.
async fn notes(server: &ScratchServer, id: &TaskId) -> Vec<Value> {
    one(
        server,
        &format!(
            "SELECT kind, body, author, task_rev, task_seq FROM note WHERE task = {} \
             ORDER BY task_rev, task_seq;",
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

async fn note_count(server: &ScratchServer) -> usize {
    one(server, "SELECT VALUE id FROM note;")
        .await
        .as_array()
        .unwrap()
        .len()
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

/// A fixed instant every test's clock starts from, to the second.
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
        request_hash: RequestHash([5; 32]),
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

fn fresh<T: core::fmt::Debug>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(r) => panic!("replayed, not written: {r:?}"),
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
    fresh(
        store
            .create_task(&at(ORCH, t0()), new_task(title), &response)
            .await
            .unwrap(),
    )
    .id
}

async fn link(store: &SurrealStore, kind: LinkKind, from: &TaskId, to: &TaskId) {
    let edge = Link::new(kind, from.clone(), to.clone()).unwrap();
    let _ = fresh(store.link(&at(ORCH, t0()), edge, &response).await.unwrap());
}

async fn claim(
    store: &SurrealStore,
    who: &str,
    now: Timestamp,
    id: &TaskId,
    n: i64,
) -> ClaimGranted {
    let request = ClaimRequest {
        target: ClaimTarget::Task(id.clone()),
        lease: lease(n),
    };
    fresh(
        store
            .claim(&at(who, now), request, &response)
            .await
            .unwrap(),
    )
}

fn closing(
    id: &TaskId,
    credential: Credential,
    outcome: Outcome,
    report: Option<&str>,
) -> CloseRequest {
    CloseRequest {
        task: id.clone(),
        credential,
        outcome,
        duplicate_of: None,
        report: report.map(str::to_owned),
    }
}

async fn close(
    store: &SurrealStore,
    who: &str,
    now: Timestamp,
    request: CloseRequest,
) -> Result<Task, StoreError> {
    store
        .close(&at(who, now), request, &response)
        .await
        .map(fresh)
}

fn blocking(id: &TaskId, credential: Credential) -> BlockRequest {
    BlockRequest {
        task: id.clone(),
        credential,
        on: BlockedOn::Person,
        reason: "waiting on a review".to_owned(),
    }
}

async fn block(
    store: &SurrealStore,
    who: &str,
    now: Timestamp,
    request: BlockRequest,
) -> Result<Task, StoreError> {
    store
        .block(&at(who, now), request, &response)
        .await
        .map(fresh)
}

async fn unblock(store: &SurrealStore, now: Timestamp, id: &TaskId) -> Result<Task, StoreError> {
    store
        .unblock(&at(ORCH, now), id, &response)
        .await
        .map(fresh)
}

async fn reopen(store: &SurrealStore, now: Timestamp, id: &TaskId) -> Result<Task, StoreError> {
    store
        .reopen(
            &at(ORCH, now),
            id,
            "the fix regressed".to_owned(),
            &response,
        )
        .await
        .map(fresh)
}

async fn defer(
    store: &SurrealStore,
    now: Timestamp,
    id: &TaskId,
    until: Option<Timestamp>,
) -> Result<Task, StoreError> {
    store
        .defer(&at(ORCH, now), id, until, &response)
        .await
        .map(fresh)
}

async fn note(
    store: &SurrealStore,
    who: &str,
    now: Timestamp,
    id: &TaskId,
    body: &str,
) -> Result<Note, StoreError> {
    store
        .add_note(
            &at(who, now),
            id,
            NoteKind::Finding,
            body.to_owned(),
            None,
            &response,
        )
        .await
        .map(fresh)
}

fn lost(e: &StoreError) -> LeaseLost {
    match e {
        StoreError::LeaseLost(why) => *why,
        other => panic!("not lease lost: {other:?}"),
    }
}

fn rule(e: &StoreError) -> RuleViolation {
    match e {
        StoreError::Rule(why) => *why,
        other => panic!("not a rule refusal: {other:?}"),
    }
}

fn not_allowed(action: Action, from: Status) -> RuleViolation {
    RuleViolation::NotAllowedFrom { action, from }
}

fn stranger() -> ClaimToken {
    ClaimToken::from_hex("0f".repeat(32)).unwrap()
}

/// A claim of `id` by A at `now`, paused in its transaction once it has decided and written.
fn paused_claim(
    store: &SurrealStore,
    pause: &Pause,
    id: &TaskId,
    now: Timestamp,
) -> tokio::task::JoinHandle<Result<Written<ClaimGranted>, StoreError>> {
    let (s, p, task) = (store.clone(), pause.writer(), id.clone());
    tokio::spawn(async move {
        let respond = move |g: &ClaimGranted| {
            p.hold();
            response(g)
        };
        let request = ClaimRequest {
            target: ClaimTarget::Task(task),
            lease: lease(60),
        };
        s.claim(&at(A, now), request, &respond).await
    })
}

// ---------------------------------------------------------------------------------------------
// close
// ---------------------------------------------------------------------------------------------

/// The holder closes as done with its token: the task is closed with its outcome and report,
/// the claim moves to `last_claim` as released, and the report is a `report` note at the
/// `note_added` event's place, after the `closed` event.
#[test]
fn a_holder_closes_as_done_with_a_report_kept_as_a_note() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 60).await;
        let now = t0() + secs(10);
        let task = close(
            &store,
            A,
            now,
            closing(
                &id,
                Credential::Token(g.token.clone()),
                Outcome::Done,
                Some("merged #12"),
            ),
        )
        .await
        .unwrap();
        assert_eq!(task.status(), Status::Closed);
        let closure = task.state().closure().unwrap();
        assert_eq!(closure.outcome, Outcome::Done);
        assert_eq!(closure.report.as_deref(), Some("merged #12"));
        assert!(task.claim().is_none());
        let last = task.last_claim().unwrap();
        assert_eq!(
            (last.agent.clone(), last.ended),
            (agent(A), ClaimEnd::Released)
        );
        assert_eq!(last.token, g.token);
        assert_eq!(
            task.rev.get(),
            3,
            "created, claimed, closed: one bump per commit"
        );
        // The answer is the task as stored.
        assert_eq!(store.task(&id).await.unwrap(), task);

        let history = events(&server, &id).await;
        assert_eq!(
            verbs(&history),
            ["created", "claimed", "closed", "note_added"]
        );
        let closed = &history[2];
        assert_eq!(
            (closed["task_rev"].as_u64(), closed["task_seq"].as_u64()),
            (Some(3), Some(0))
        );
        assert_eq!(
            (closed["actor"].as_str(), closed["machine"].as_str()),
            (Some(A), Some("mac"))
        );
        assert_eq!(closed["before"]["status"], "in_progress");
        assert_eq!(closed["before"]["claim"]["agent"], A);
        assert_eq!(
            closed["after"],
            json!({"status": "closed", "outcome": "done", "report": "merged #12"})
        );
        assert_eq!(closed["at"], json!(now.to_string()));
        let added = &history[3];
        assert_eq!(
            (added["task_rev"].as_u64(), added["task_seq"].as_u64()),
            (Some(3), Some(1))
        );
        assert_eq!(added["after"], json!({"kind": "report", "author": A}));

        let kept = notes(&server, &id).await;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["kind"], "report");
        assert_eq!(kept[0]["body"], "merged #12");
        assert_eq!(kept[0]["author"], A);
        assert_eq!(
            (kept[0]["task_rev"].as_u64(), kept[0]["task_seq"].as_u64()),
            (Some(3), Some(1))
        );
        let read = store.notes(&id).await.unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].created_at, now);

        // No token in an event or a note.
        let text = one(&server, "SELECT * FROM event;").await.to_string()
            + &one(&server, "SELECT * FROM note;").await.to_string();
        assert!(!text.contains(g.token.expose()), "a token leaked");
    });
}

/// Without a claim, a task closes as `wontfix`, `duplicate` or `superseded` with no token, from
/// `open` or `blocked`; as `done` it needs `--force`, and without it is refused (exit 1),
/// writing nothing. With no report, no note is written.
#[test]
fn an_unclaimed_task_closes_without_a_token_except_as_done() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let open = create(&store, "open").await;
        let n = (event_count(&server).await, rev(&server, &open).await);
        let e = close(
            &store,
            ORCH,
            t0(),
            closing(&open, Credential::NoToken, Outcome::Done, None),
        )
        .await
        .unwrap_err();
        assert_eq!(rule(&e), RuleViolation::DoneNeedsClaim);
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        assert_eq!((event_count(&server).await, rev(&server, &open).await), n);

        let task = close(
            &store,
            ORCH,
            t0(),
            closing(&open, Credential::NoToken, Outcome::Wontfix, None),
        )
        .await
        .unwrap();
        assert_eq!(task.state().closure().unwrap().outcome, Outcome::Wontfix);
        assert!(task.state().closure().unwrap().report.is_none());
        assert!(task.last_claim().is_none(), "nobody ever held it");
        assert_eq!(verbs(&events(&server, &open).await), ["created", "closed"]);
        assert_eq!(notes(&server, &open).await, Vec::<Value>::new());
        let raw = stored(&server, &open).await;
        assert_eq!(raw["outcome"], "wontfix");
        assert!(
            raw.get("report").is_none(),
            "no report is NONE, not NULL: {raw}"
        );

        // From `blocked`, directly.
        let on_hold = create(&store, "on hold").await;
        let _ = block(&store, ORCH, t0(), blocking(&on_hold, Credential::NoToken))
            .await
            .unwrap();
        let task = close(
            &store,
            ORCH,
            t0(),
            closing(
                &on_hold,
                Credential::NoToken,
                Outcome::Superseded,
                Some("by uwb-9"),
            ),
        )
        .await
        .unwrap();
        assert_eq!(task.status(), Status::Closed);
        assert!(task.state().blocked().is_none());
        let raw = stored(&server, &on_hold).await;
        assert!(raw.get("blocked").is_none(), "{raw}");

        // `--force` closes an unclaimed task as done.
        let done = create(&store, "merged, worker died").await;
        let task = close(
            &store,
            ORCH,
            t0(),
            closing(&done, Credential::Force, Outcome::Done, Some("merged")),
        )
        .await
        .unwrap();
        assert_eq!(task.state().closure().unwrap().outcome, Outcome::Done);

        // A closed task can't be closed again, and a stale token gets a rule error only when
        // it never held the task.
        let e = close(
            &store,
            ORCH,
            t0(),
            closing(&done, Credential::Force, Outcome::Done, None),
        )
        .await
        .unwrap_err();
        assert_eq!(
            rule(&e),
            not_allowed(Action::Close(Outcome::Done), Status::Closed)
        );
    });
}

/// Another agent's claim: no token is "already claimed" (exit 3), a token that never held it is
/// "lease lost" (exit 4), both writing nothing; `--force` closes it, even as done, ends the
/// claim as released, and the event names the caller, with the holder in `before`. The holder
/// then gets "lease lost".
#[test]
fn a_held_task_closes_only_with_its_token_or_force() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 60).await;
        let n = (event_count(&server).await, rev(&server, &id).await);
        let e = close(
            &store,
            B,
            t0(),
            closing(&id, Credential::NoToken, Outcome::Wontfix, None),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&e, StoreError::AlreadyClaimed { holder } if *holder == agent(A)),
            "{e:?}"
        );
        assert_eq!(e.exit_code(), ExitCode::AlreadyClaimed);
        let e = close(
            &store,
            B,
            t0(),
            closing(&id, Credential::Token(stranger()), Outcome::Done, None),
        )
        .await
        .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::HeldByAnother);
        assert_eq!(e.exit_code(), ExitCode::LeaseLost);
        assert_eq!((event_count(&server).await, rev(&server, &id).await), n);

        let task = close(
            &store,
            ORCH,
            t0() + secs(5),
            closing(
                &id,
                Credential::Force,
                Outcome::Done,
                Some("merged by hand"),
            ),
        )
        .await
        .unwrap();
        assert_eq!(task.status(), Status::Closed);
        let last = task.last_claim().unwrap();
        assert_eq!(
            (last.agent.clone(), last.ended),
            (agent(A), ClaimEnd::Released)
        );
        let history = events(&server, &id).await;
        let closed = history.iter().find(|e| e["verb"] == "closed").unwrap();
        assert_eq!(closed["actor"], ORCH);
        assert_eq!(closed["before"]["claim"]["agent"], A);
        assert_eq!(closed["before"]["claim"]["epoch"], 1);

        // The holder's token is dead.
        let e = store
            .renew(&at(A, t0() + secs(6)), &id, &g.token, lease(60), &response)
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::Released);
        let e = close(
            &store,
            A,
            t0() + secs(6),
            closing(&id, Credential::Token(g.token), Outcome::Done, None),
        )
        .await
        .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::Released);
    });
}

/// A holder whose lease ran out closes with its token while nobody claimed the task since.
/// Unreaped, the lapsed claim is still the task's, and the close ends it. Reaped, the claim is
/// revived and ended in one commit: a `revived` event, with the claim's agent and epoch and no
/// `lease_until`, then the `closed` event, which takes it as its `before`.
#[test]
fn a_lapsed_holder_closes_reviving_a_reaped_claim_in_passing() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        for reaped in [false, true] {
            let id = create(&store, "relay").await;
            let g = claim(&store, A, t0(), &id, 1).await;
            if reaped {
                assert_eq!(store.expire_leases(t0() + secs(1)).await.unwrap().len(), 1);
            }
            let task = close(
                &store,
                A,
                t0() + secs(5),
                closing(
                    &id,
                    Credential::Token(g.token.clone()),
                    Outcome::Done,
                    Some("done"),
                ),
            )
            .await
            .unwrap();
            assert_eq!(task.status(), Status::Closed);
            let last = task.last_claim().unwrap();
            assert_eq!(
                (last.agent.clone(), last.ended, last.epoch),
                (agent(A), ClaimEnd::Released, g.epoch)
            );
            let history = events(&server, &id).await;
            let closed = &history[history.len() - 2];
            assert_eq!(closed["verb"], "closed");
            if !reaped {
                assert_eq!(
                    verbs(&history),
                    ["created", "claimed", "closed", "note_added"]
                );
                assert_eq!(closed["before"]["claim"]["agent"], A);
                continue;
            }
            assert_eq!(
                verbs(&history),
                [
                    "created",
                    "claimed",
                    "expired",
                    "revived",
                    "closed",
                    "note_added"
                ]
            );
            let revived = &history[3];
            let want = json!({"status": "in_progress", "claim": {"agent": A, "epoch": 1}});
            assert_eq!(revived["before"], json!({"status": "open"}));
            assert_eq!(
                revived["after"], want,
                "no lease_until: its lease isn't known"
            );
            assert_eq!(revived["task_seq"], 0);
            assert_eq!(closed["before"], want);
            assert_eq!(closed["task_seq"], 1);
            assert_eq!(closed["task_rev"], revived["task_rev"]);
        }
    });
}

/// Closing as `duplicate` needs a `duplicates` edge from the task; without one it is refused,
/// writing nothing. With one it closes, and the edge stays: unlinking it is refused.
#[test]
fn a_duplicate_closes_only_with_its_edge_and_keeps_it() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let dup = create(&store, "dup").await;
        let kept = create(&store, "kept").await;
        let n = (event_count(&server).await, rev(&server, &dup).await);
        let e = close(
            &store,
            ORCH,
            t0(),
            closing(&dup, Credential::NoToken, Outcome::Duplicate, None),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, StoreError::DuplicateWithoutEdge), "{e:?}");
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        assert_eq!((event_count(&server).await, rev(&server, &dup).await), n);
        // An edge into the task isn't one from it.
        link(&store, LinkKind::Duplicates, &kept, &dup).await;
        let e = close(
            &store,
            ORCH,
            t0(),
            closing(&dup, Credential::NoToken, Outcome::Duplicate, None),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, StoreError::DuplicateWithoutEdge), "{e:?}");

        link(&store, LinkKind::Duplicates, &dup, &kept).await;
        let task = close(
            &store,
            ORCH,
            t0(),
            closing(&dup, Credential::NoToken, Outcome::Duplicate, None),
        )
        .await
        .unwrap();
        assert_eq!(task.state().closure().unwrap().outcome, Outcome::Duplicate);
        let edge = Link::new(LinkKind::Duplicates, dup.clone(), kept.clone()).unwrap();
        let e = store
            .unlink(&at(ORCH, t0()), edge, &response)
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::DuplicateEdgeKept), "{e:?}");
        // A reopened duplicate may lose its edge again.
        let _ = reopen(&store, t0(), &dup).await.unwrap();
        let edge = Link::new(LinkKind::Duplicates, dup.clone(), kept.clone()).unwrap();
        let () = fresh(
            store
                .unlink(&at(ORCH, t0()), edge, &response)
                .await
                .unwrap(),
        );
    });
}

// ---------------------------------------------------------------------------------------------
// close --duplicate-of
// ---------------------------------------------------------------------------------------------

fn duplicate_of(task: &TaskId, target: &TaskId) -> CloseRequest {
    CloseRequest {
        duplicate_of: Some(target.clone()),
        ..closing(task, Credential::NoToken, Outcome::Duplicate, None)
    }
}

#[test]
fn duplicate_of_links_and_closes_once_even_on_replay() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let dup = create(&store, "dup").await;
        let target = create(&store, "target").await;
        link(&store, LinkKind::Blocks, &dup, &target).await;
        let ctx = at(ORCH, t0());
        let mut request = duplicate_of(&dup, &target);
        request.report = Some("same work".to_owned());
        let task = fresh(store.close(&ctx, request.clone(), &response).await.unwrap());
        assert_eq!(task.state().closure().unwrap().outcome, Outcome::Duplicate);
        assert!(matches!(
            store.close(&ctx, request, &response).await.unwrap(),
            Written::Replayed(_)
        ));
        let history = events(&server, &dup).await;
        assert_eq!(
            verbs(&history),
            ["created", "linked", "linked", "closed", "note_added"]
        );
        for (seq, event) in history[2..].iter().enumerate() {
            assert_eq!(event["task_rev"], 3);
            assert_eq!(event["task_seq"], seq);
        }
        let other = events(&server, &target).await;
        assert_eq!(verbs(&other), ["created", "linked", "linked"]);
        assert_eq!(
            other[2]["after"],
            json!({"kind":"duplicates", "from":dup, "to":target})
        );
        assert_eq!(other[2]["task_rev"], 3);
        assert_eq!(rev(&server, &target).await, 3);
        assert_eq!(rev(&server, &dup).await, 3);
        assert_eq!(notes(&server, &dup).await.len(), 1);
        assert_eq!(
            one(&server, "SELECT VALUE count() FROM duplicates GROUP ALL").await,
            json!([1])
        );
    });
}

#[test]
fn duplicate_of_accepts_a_closed_task_in_another_project() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        server
            .sql("CREATE project:web SET name = 'web';")
            .await
            .unwrap();
        let mut other = new_task("original");
        other.project = "web".parse().unwrap();
        let target = fresh(
            store
                .create_task(&at(ORCH, t0()), other, &response)
                .await
                .unwrap(),
        )
        .id;
        let _ = close(
            &store,
            ORCH,
            t0(),
            closing(&target, Credential::Force, Outcome::Done, None),
        )
        .await
        .unwrap();
        let dup = create(&store, "duplicate").await;
        let closed = close(&store, ORCH, t0(), duplicate_of(&dup, &target))
            .await
            .unwrap();
        assert_eq!(
            closed.state().closure().unwrap().outcome,
            Outcome::Duplicate
        );
        let edge = Link::new(LinkKind::Duplicates, dup.clone(), target.clone()).unwrap();
        assert_eq!(
            store.links(&dup, core::num::NonZeroU32::MIN).await.unwrap(),
            [edge]
        );
        assert_eq!(
            store
                .task(&target)
                .await
                .unwrap()
                .state()
                .closure()
                .unwrap()
                .outcome,
            Outcome::Done
        );
        assert_eq!(rev(&server, &target).await, 3);
    });
}

#[test]
fn duplicate_of_reuses_an_edge_and_names_the_closed_duplicates_target() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let a = create(&store, "a").await;
        let b = create(&store, "b").await;
        let c = create(&store, "c").await;
        link(&store, LinkKind::Duplicates, &a, &b).await;
        link(&store, LinkKind::Duplicates, &b, &c).await;
        let _ = close(&store, ORCH, t0(), duplicate_of(&a, &b))
            .await
            .unwrap();
        assert_eq!(
            verbs(&events(&server, &a).await),
            ["created", "linked", "closed"]
        );
        assert_eq!(rev(&server, &b).await, 3);
        let _ = close(&store, ORCH, t0(), duplicate_of(&b, &c))
            .await
            .unwrap();
        let _ = reopen(&store, t0(), &a).await.unwrap();
        let error = close(&store, ORCH, t0(), duplicate_of(&a, &b))
            .await
            .unwrap_err();
        assert_eq!(error.exit_code(), ExitCode::BadInput);
        assert!(error.to_string().contains(&c.to_string()));
        assert_eq!(store.task(&a).await.unwrap().status(), Status::Open);
    });
}

#[test]
fn duplicate_of_refusals_leave_no_edge_or_close() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let a = create(&store, "a").await;
        let b = create(&store, "b").await;
        let mut request = duplicate_of(&a, &b);
        request.outcome = Outcome::Wontfix;
        for (request, code) in [
            (request, ExitCode::BadInput),
            (duplicate_of(&a, &a), ExitCode::BadInput),
            (duplicate_of(&a, &t("uwb-99")), ExitCode::NotFound),
        ] {
            let error = close(&store, ORCH, t0(), request).await.unwrap_err();
            assert_eq!(error.exit_code(), code);
        }
        let _ = claim(&store, A, t0(), &a, 60).await;
        let error = close(&store, B, t0(), duplicate_of(&a, &b))
            .await
            .unwrap_err();
        assert_eq!(error.exit_code(), ExitCode::AlreadyClaimed);
        assert_eq!(verbs(&events(&server, &a).await), ["created", "claimed"]);
        assert_eq!(rev(&server, &b).await, 1);
        let links = store.links(&a, core::num::NonZeroU32::MIN).await.unwrap();
        assert_eq!(links, Vec::<Link>::new());
        let mut forced = duplicate_of(&a, &b);
        forced.credential = Credential::Force;
        let closed = close(&store, B, t0(), forced).await.unwrap();
        assert_eq!(closed.last_claim().unwrap().ended, ClaimEnd::Released);
    });
}

/// The new edge leaves an intermediate task, touching neither end of the close.
/// Only the walk's lock can make this close retry, even though its edge exists.
#[test]
fn duplicate_of_locks_the_walk_even_for_an_existing_edge() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let a = create(&store, "a").await;
        let b = create(&store, "b").await;
        let c = create(&store, "c").await;
        let d = create(&store, "d").await;
        for (from, to) in [(&a, &b), (&b, &c), (&d, &a)] {
            link(&store, LinkKind::Duplicates, from, to).await;
        }
        let pause = Pause::new();
        let writer = pause.writer();
        let closing_store = store.clone();
        let request = duplicate_of(&a, &b);
        let closing = tokio::spawn(async move {
            closing_store
                .close(&at(ORCH, t0()), request, &|task: &Task| {
                    writer.hold();
                    response(task)
                })
                .await
        });
        pause.reached().await;
        link(&store, LinkKind::Duplicates, &c, &d).await;
        pause.release();
        let error = closing.await.unwrap().unwrap_err();
        assert!(matches!(error, StoreError::DuplicateCycle), "{error:?}");
        assert_eq!(pause.calls(), 1);
        assert_eq!(store.task(&a).await.unwrap().status(), Status::Open);
    });
}

/// The target closes as a duplicate itself while this close, whose edge exists and which writes
/// nothing to the target, is paused.
#[test]
fn duplicate_of_sees_a_target_closed_as_a_duplicate_meanwhile() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let a = create(&store, "a").await;
        let b = create(&store, "b").await;
        let c = create(&store, "c").await;
        link(&store, LinkKind::Duplicates, &a, &b).await;
        let pause = Pause::new();
        let writer = pause.writer();
        let closing_store = store.clone();
        let request = duplicate_of(&a, &b);
        let closing = tokio::spawn(async move {
            closing_store
                .close(&at(ORCH, t0()), request, &|task: &Task| {
                    writer.hold();
                    response(task)
                })
                .await
        });
        pause.reached().await;
        let _ = close(&store, ORCH, t0(), duplicate_of(&b, &c))
            .await
            .unwrap();
        pause.release();
        let error = closing.await.unwrap().unwrap_err();
        assert!(
            matches!(&error, StoreError::DuplicateTarget { target, original }
                if *target == b && *original == c),
            "{error:?}"
        );
        assert_eq!(rev(&server, &a).await, 2);
        assert_eq!(store.task(&a).await.unwrap().status(), Status::Open);
    });
}

/// A closed duplicate with several edges is refused with the first of its targets, by id, as
/// `MemStore` does, whatever order the edges' random ids give.
#[test]
fn duplicate_of_names_the_first_target_of_a_closed_duplicate() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let first = create(&store, "first").await;
        let second = create(&store, "second").await;
        let dup = create(&store, "dup").await;
        for n in 0..8 {
            let target = create(&store, "target").await;
            link(&store, LinkKind::Duplicates, &target, &second).await;
            let _ = close(&store, ORCH, t0(), duplicate_of(&target, &first))
                .await
                .unwrap();
            let error = close(&store, ORCH, t0(), duplicate_of(&dup, &target))
                .await
                .unwrap_err();
            assert!(
                matches!(&error, StoreError::DuplicateTarget { original, .. } if *original == first),
                "{n}: {error:?}"
            );
        }
    });
}

/// The path from the target loops, but not through the task being closed: the walk ends.
#[test]
fn duplicate_of_walks_a_loop_once() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let a = create(&store, "a").await;
        let b = create(&store, "b").await;
        let c = create(&store, "c").await;
        link(&store, LinkKind::Duplicates, &b, &c).await;
        link(&store, LinkKind::Duplicates, &c, &b).await;
        let closed = close(&store, ORCH, t0(), duplicate_of(&a, &b))
            .await
            .unwrap();
        assert_eq!(closed.status(), Status::Closed);
    });
}

// ---------------------------------------------------------------------------------------------
// block and unblock
// ---------------------------------------------------------------------------------------------

/// The holder blocks with its token: `blocked` with its reason, what it waits on and since
/// when, the claim released. An open task blocks with no token. A blocked or closed one can't.
#[test]
fn a_block_records_why_and_since_and_ends_the_claim() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 60).await;
        let now = t0() + secs(3);
        let request = BlockRequest {
            task: id.clone(),
            credential: Credential::Token(g.token.clone()),
            on: BlockedOn::External,
            reason: "the CI runner is down".to_owned(),
        };
        let task = block(&store, A, now, request).await.unwrap();
        let blocked = task.state().blocked().unwrap();
        assert_eq!(
            (blocked.reason.as_str(), blocked.on, blocked.since),
            ("the CI runner is down", BlockedOn::External, now)
        );
        assert!(task.claim().is_none());
        assert_eq!(task.last_claim().unwrap().ended, ClaimEnd::Released);
        assert_eq!(store.task(&id).await.unwrap(), task);
        let history = events(&server, &id).await;
        assert_eq!(verbs(&history), ["created", "claimed", "blocked"]);
        assert_eq!(
            history[2]["after"],
            json!({"status": "blocked", "blocked": {"reason": "the CI runner is down", "on": "external", "since": now.to_string()}})
        );
        let raw = stored(&server, &id).await;
        assert!(raw.get("claim").is_none(), "{raw}");

        let e = block(&store, A, now, blocking(&id, Credential::NoToken))
            .await
            .unwrap_err();
        assert_eq!(rule(&e), not_allowed(Action::Block, Status::Blocked));
        let open = create(&store, "open").await;
        let task = block(&store, B, now, blocking(&open, Credential::NoToken))
            .await
            .unwrap();
        assert_eq!(task.status(), Status::Blocked);
        assert!(task.last_claim().is_none());
        let done = create(&store, "done").await;
        let _ = close(
            &store,
            ORCH,
            now,
            closing(&done, Credential::NoToken, Outcome::Wontfix, None),
        )
        .await
        .unwrap();
        let n = event_count(&server).await;
        let e = block(&store, ORCH, now, blocking(&done, Credential::Force))
            .await
            .unwrap_err();
        assert_eq!(rule(&e), not_allowed(Action::Block, Status::Closed));
        assert_eq!(event_count(&server).await, n);
    });
}

/// A reaped holder blocks with its token while nobody claimed the task since: the claim is
/// revived and ended in one commit, a `revived` event with the claim's agent and epoch and no
/// `lease_until`, then the `blocked` event, which takes it as its `before`. The claim ends
/// released, so after an unblock the token is dead: a renewal is "lease lost".
#[test]
fn a_reaped_holder_blocks_reviving_its_claim_in_passing() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 1).await;
        assert_eq!(store.expire_leases(t0() + secs(1)).await.unwrap().len(), 1);
        let task = block(
            &store,
            A,
            t0() + secs(5),
            blocking(&id, Credential::Token(g.token.clone())),
        )
        .await
        .unwrap();
        assert_eq!(task.status(), Status::Blocked);
        let last = task.last_claim().unwrap();
        assert_eq!(
            (last.agent.clone(), last.ended, last.epoch),
            (agent(A), ClaimEnd::Released, g.epoch)
        );
        let history = events(&server, &id).await;
        assert_eq!(
            verbs(&history),
            ["created", "claimed", "expired", "revived", "blocked"]
        );
        let (revived, blocked) = (&history[3], &history[4]);
        let want = json!({"status": "in_progress", "claim": {"agent": A, "epoch": 1}});
        assert_eq!(revived["before"], json!({"status": "open"}));
        assert_eq!(
            revived["after"], want,
            "no lease_until: its lease isn't known"
        );
        assert_eq!(blocked["before"], want);
        assert_eq!(blocked["actor"], A);
        assert_eq!(
            (&revived["task_seq"], &blocked["task_seq"]),
            (&json!(0), &json!(1))
        );
        assert_eq!(blocked["task_rev"], revived["task_rev"]);

        let _ = unblock(&store, t0() + secs(6), &id).await.unwrap();
        let e = store
            .renew(&at(A, t0() + secs(7)), &id, &g.token, lease(60), &response)
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::Released);
    });
}

/// `block --force` of a task another agent holds: the event names the caller, `before` the
/// holder, the claim ends as released, and without `--force` the caller is "already claimed".
#[test]
fn a_forced_block_takes_a_held_task_back() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 60).await;
        let e = block(&store, ORCH, t0(), blocking(&id, Credential::NoToken))
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::AlreadyClaimed { holder } if *holder == agent(A)),
            "{e:?}"
        );
        let task = block(
            &store,
            ORCH,
            t0() + secs(1),
            blocking(&id, Credential::Force),
        )
        .await
        .unwrap();
        assert_eq!(task.status(), Status::Blocked);
        let last = task.last_claim().unwrap();
        assert_eq!(
            (last.agent.clone(), last.ended),
            (agent(A), ClaimEnd::Released)
        );
        let history = events(&server, &id).await;
        let blocked = history.last().unwrap();
        assert_eq!(blocked["verb"], "blocked");
        assert_eq!(blocked["actor"], ORCH);
        assert_eq!(blocked["before"]["claim"]["agent"], A);
        let e = store
            .renew(&at(A, t0() + secs(2)), &id, &g.token, lease(60), &response)
            .await
            .unwrap_err();
        assert_eq!(lost(&e), LeaseLost::Released);
    });
}

/// Unblock: `blocked` back to `open`, the reason cleared, `last_claim` as it was. Only a blocked
/// task unblocks.
#[test]
fn an_unblock_opens_a_blocked_task_and_keeps_its_last_claim() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let g = claim(&store, A, t0(), &id, 60).await;
        let blocked = block(&store, A, t0(), blocking(&id, Credential::Token(g.token)))
            .await
            .unwrap();
        let task = unblock(&store, t0() + secs(1), &id).await.unwrap();
        assert_eq!(task.status(), Status::Open);
        assert_eq!(task.last_claim(), blocked.last_claim());
        assert_eq!(task.rev.get(), blocked.rev.get() + 1);
        let raw = stored(&server, &id).await;
        assert!(raw.get("blocked").is_none(), "{raw}");
        let history = events(&server, &id).await;
        let last = history.last().unwrap();
        assert_eq!(last["verb"], "unblocked");
        assert_eq!(last["before"]["status"], "blocked");
        assert_eq!(last["after"], json!({"status": "open"}));

        let n = event_count(&server).await;
        let e = unblock(&store, t0(), &id).await.unwrap_err();
        assert_eq!(rule(&e), not_allowed(Action::Unblock, Status::Open));
        assert_eq!(event_count(&server).await, n);
    });
}

// ---------------------------------------------------------------------------------------------
// reopen
// ---------------------------------------------------------------------------------------------

/// Reopen: `closed` back to `open`, outcome and report cleared from the task, the report still
/// a note and in the `closed` event; the reason a `progress` note, the commit's second event.
#[test]
fn a_reopen_clears_the_closure_and_writes_why_as_a_note() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let _ = close(
            &store,
            ORCH,
            t0(),
            closing(&id, Credential::Force, Outcome::Done, Some("merged")),
        )
        .await
        .unwrap();
        let task = reopen(&store, t0() + secs(1), &id).await.unwrap();
        assert_eq!(task.status(), Status::Open);
        assert!(task.state().closure().is_none());
        let raw = stored(&server, &id).await;
        assert!(
            raw.get("outcome").is_none() && raw.get("report").is_none(),
            "{raw}"
        );
        let history = events(&server, &id).await;
        assert_eq!(
            verbs(&history),
            ["created", "closed", "note_added", "reopened", "note_added"]
        );
        let reopened = &history[3];
        assert_eq!(
            reopened["before"],
            json!({"status": "closed", "outcome": "done", "report": "merged"})
        );
        assert_eq!(reopened["after"], json!({"status": "open"}));
        assert_eq!(
            (
                reopened["task_seq"].as_u64(),
                history[4]["task_seq"].as_u64()
            ),
            (Some(0), Some(1))
        );
        let kept = notes(&server, &id).await;
        let kinds: Vec<(&str, &str)> = kept
            .iter()
            .map(|n| (n["kind"].as_str().unwrap(), n["body"].as_str().unwrap()))
            .collect();
        assert_eq!(
            kinds,
            [("report", "merged"), ("progress", "the fix regressed")]
        );
        assert_eq!(kept[1]["task_rev"], reopened["task_rev"]);
        assert_eq!(kept[1]["task_seq"], 1);

        let n = event_count(&server).await;
        let e = reopen(&store, t0(), &id).await.unwrap_err();
        assert_eq!(rule(&e), not_allowed(Action::Reopen, Status::Open));
        assert_eq!(event_count(&server).await, n);
    });
}

// ---------------------------------------------------------------------------------------------
// defer
// ---------------------------------------------------------------------------------------------

/// Defer sets an open task's `defer_until`, and `None` clears it. The event's `before` and
/// `after` keep the key with a JSON `null` for no deferral (stored as `NULL`, not `NONE`); the
/// task's field is absent. Only an open task defers.
#[test]
fn a_deferral_is_set_and_cleared_with_null_in_its_events() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let until = t0() + secs(3600);
        let task = defer(&store, t0(), &id, Some(until)).await.unwrap();
        assert_eq!(task.defer_until, Some(until));
        assert_eq!(task.status(), Status::Open);
        let task = defer(&store, t0(), &id, None).await.unwrap();
        assert_eq!(task.defer_until, None);
        let raw = stored(&server, &id).await;
        assert!(
            raw.get("defer_until").is_none(),
            "a cleared deferral is NONE: {raw}"
        );

        let history = events(&server, &id).await;
        assert_eq!(verbs(&history), ["created", "deferred", "deferred"]);
        assert_eq!(history[1]["before"], json!({"defer_until": null}));
        assert_eq!(
            history[1]["after"],
            json!({"defer_until": until.to_string()})
        );
        assert_eq!(
            history[2]["before"],
            json!({"defer_until": until.to_string()})
        );
        assert_eq!(history[2]["after"], json!({"defer_until": null}));
        // The `null` is stored, not dropped: the key is there, and its value is NULL.
        let stored_null = one(
            &server,
            &format!(
                "SELECT VALUE after.defer_until IS NULL FROM event WHERE task = {} AND verb = 'deferred' \
                 ORDER BY task_rev;",
                record(&id)
            ),
        )
        .await;
        assert_eq!(stored_null, json!([false, true]));
        let read = store.events(&id).await.unwrap();
        assert_eq!(read[2].after, Some(json!({"defer_until": null})));

        let g = claim(&store, A, t0(), &id, 60).await;
        let e = defer(&store, t0(), &id, Some(until)).await.unwrap_err();
        assert_eq!(rule(&e), not_allowed(Action::Defer, Status::InProgress));
        let _ = g;
    });
}

// ---------------------------------------------------------------------------------------------
// notes
// ---------------------------------------------------------------------------------------------

/// A note by the requesting agent, with its `note_added` event at its place; the task's `rev`
/// moves. Notes read back in commit order when the clock steps back. A note on a missing task
/// is not found.
#[test]
fn notes_take_their_events_place_and_read_in_commit_order() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let before = rev(&server, &id).await;
        let first = note(&store, A, t0() + secs(60), &id, "the relay drops at 3am")
            .await
            .unwrap();
        assert_eq!(
            (
                first.task.clone(),
                first.author.clone(),
                first.kind,
                first.body.as_str(),
                first.created_at
            ),
            (
                id.clone(),
                agent(A),
                NoteKind::Finding,
                "the relay drops at 3am",
                t0() + secs(60)
            )
        );
        assert_eq!(rev(&server, &id).await, before + 1);
        // The clock steps back: the second note is still second.
        let second = note(&store, B, t0(), &id, "and at 4am").await.unwrap();
        let read = store.notes(&id).await.unwrap();
        assert_eq!(read, [first, second]);
        let history = events(&server, &id).await;
        assert_eq!(verbs(&history), ["created", "note_added", "note_added"]);
        assert_eq!(history[2]["actor"], B);
        assert_eq!(history[2]["after"], json!({"kind": "finding", "author": B}));
        let kept = notes(&server, &id).await;
        for (n, e) in kept.iter().zip(&history[1..]) {
            assert_eq!(
                (&n["task_rev"], &n["task_seq"]),
                (&e["task_rev"], &e["task_seq"])
            );
        }

        let n = (event_count(&server).await, note_count(&server).await);
        let e = note(&store, A, t0(), &t("uwb-999"), "lost")
            .await
            .unwrap_err();
        assert!(
            matches!(&e, StoreError::NotFound(Missing::Task(m)) if *m == t("uwb-999")),
            "{e:?}"
        );
        assert_eq!((event_count(&server).await, note_count(&server).await), n);
    });
}

/// A note of `source` on `id`.
async fn sourced(
    store: &SurrealStore,
    who: &str,
    id: &TaskId,
    body: &str,
    source: &str,
) -> Result<Note, StoreError> {
    let source = Some(source.parse().unwrap());
    store
        .add_note(
            &at(who, t0()),
            id,
            NoteKind::Comment,
            body.to_owned(),
            source,
            &response,
        )
        .await
        .map(fresh)
}

/// A source is written once on a task: a repeat, by anybody and with any text, writes no note,
/// no event and no `rev`, and is answered with the first. Another task, another source and no
/// source are other notes. The index refuses a second one that root writes past the store.
#[test]
fn a_source_is_written_once_on_each_task() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let (id, other) = (create(&store, "a").await, create(&store, "b").await);
        let source = "https://example.com/pull/1#issuecomment-2 2026-12-29T22:10:00Z";
        let first = sourced(&store, A, &id, "keep it", source).await.unwrap();
        assert_eq!(first.source.as_ref().unwrap().as_str(), source);
        assert_eq!(
            store.notes(&id).await.unwrap(),
            std::slice::from_ref(&first)
        );
        let n = (
            event_count(&server).await,
            note_count(&server).await,
            rev(&server, &id).await,
        );
        let again = sourced(&store, B, &id, "another text", source)
            .await
            .unwrap();
        assert_eq!(again, first);
        assert_eq!(
            (
                event_count(&server).await,
                note_count(&server).await,
                rev(&server, &id).await
            ),
            n
        );

        let _ = sourced(&store, A, &other, "keep it", source).await.unwrap();
        let _ = sourced(&store, A, &id, "edited", "a later edit")
            .await
            .unwrap();
        for _ in 0..2 {
            let _ = note(&store, A, t0(), &id, "no source").await.unwrap();
        }
        assert_eq!(store.notes(&id).await.unwrap().len(), 4);
        assert_eq!(store.notes(&other).await.unwrap().len(), 1);

        let by_hand = |source: &str| {
            format!(
                "CREATE note SET task = {}, author = 'mac:x', kind = 'comment', body = 'x', \
                 created_at = time::now(), task_rev = 900, task_seq = 0, source = '{source}';",
                record(&id)
            )
        };
        let refused = server.sql(&by_hand(source)).await.unwrap_err();
        assert!(refused.to_string().contains("note_source"), "{refused}");
        server.sql(&by_hand("a third")).await.unwrap();
    });
}

/// Two reporters offer one comment at once: the write that is paused before its commit
/// conflicts, and its retry is answered with the note of the one that committed.
#[test]
fn two_writes_of_one_source_at_once_leave_one_note() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "a").await;
        let pause = Pause::new();
        let (writer, paused_store, task) = (pause.writer(), store.clone(), id.clone());
        let paused = tokio::spawn(async move {
            paused_store
                .add_note(
                    &at(A, t0()),
                    &task,
                    NoteKind::Comment,
                    "from the first".to_owned(),
                    Some("s".parse().unwrap()),
                    &|note: &Note| {
                        writer.hold();
                        response(note)
                    },
                )
                .await
        });
        pause.reached().await;
        let won = sourced(&store, B, &id, "from the second", "s")
            .await
            .unwrap();
        pause.release();
        let lost = fresh(paused.await.unwrap().unwrap());
        assert_eq!(pause.calls(), 2);
        assert_eq!(lost, won);
        assert_eq!(store.notes(&id).await.unwrap(), [won]);
    });
}

// ---------------------------------------------------------------------------------------------
// Every method: a missing task, a broken record, a repeated key
// ---------------------------------------------------------------------------------------------

/// Each method's answer on task `id`, as an error or `Ok`.
async fn every_method(
    store: &SurrealStore,
    id: &TaskId,
) -> Vec<(&'static str, Result<(), StoreError>)> {
    let now = t0();
    vec![
        (
            "close",
            close(
                store,
                ORCH,
                now,
                closing(id, Credential::Force, Outcome::Wontfix, None),
            )
            .await
            .map(drop),
        ),
        (
            "block",
            block(store, ORCH, now, blocking(id, Credential::Force))
                .await
                .map(drop),
        ),
        ("unblock", unblock(store, now, id).await.map(drop)),
        ("reopen", reopen(store, now, id).await.map(drop)),
        ("defer", defer(store, now, id, None).await.map(drop)),
        (
            "add_note",
            note(store, ORCH, now, id, "a note").await.map(drop),
        ),
    ]
}

/// A task that doesn't exist is not found (exit 2) for every method; a record that breaks an
/// invariant is `Invariant` (exit 9). Neither writes anything.
#[test]
fn every_method_refuses_a_missing_task_and_a_broken_record() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let n = (event_count(&server).await, note_count(&server).await);
        for (method, result) in Box::pin(every_method(&store, &t("uwb-404"))).await {
            let e = result.unwrap_err();
            assert!(
                matches!(&e, StoreError::NotFound(Missing::Task(m)) if *m == t("uwb-404")),
                "{method}: {e:?}"
            );
            assert_eq!(e.exit_code(), ExitCode::NotFound, "{method}");
        }
        // `in_progress` with no claim: the schema takes it, `Task::try_from` doesn't.
        server
            .sql("CREATE task:['uwb', 77] SET project = project:uwb, title = 'broken', status = 'in_progress';")
            .await
            .unwrap();
        let broken = t("uwb-77");
        for (method, result) in Box::pin(every_method(&store, &broken)).await {
            let e = result.unwrap_err();
            assert!(
                matches!(e, StoreError::Invariant(InvariantViolation::StatusAndClaim)),
                "{method}: {e:?}"
            );
            assert_eq!(e.exit_code(), ExitCode::Internal, "{method}");
        }
        assert_eq!(rev(&server, &broken).await, 1);
        assert_eq!((event_count(&server).await, note_count(&server).await), n);
    });
}

/// A repeated request, with its key, is answered from the first time and writes nothing again.
#[test]
fn a_repeated_key_is_replayed_and_writes_once() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let id = create(&store, "relay").await;
        let ctx = at(ORCH, t0());
        let request = closing(&id, Credential::NoToken, Outcome::Wontfix, Some("dropped"));
        let first = store.close(&ctx, request.clone(), &response).await.unwrap();
        assert!(matches!(first, Written::Fresh(_)));
        let n = (
            event_count(&server).await,
            note_count(&server).await,
            rev(&server, &id).await,
        );
        let again = store.close(&ctx, request, &response).await.unwrap();
        assert_eq!(again, Written::Replayed(response(&())));
        assert_eq!(
            (
                event_count(&server).await,
                note_count(&server).await,
                rev(&server, &id).await
            ),
            n
        );
    });
}

// ---------------------------------------------------------------------------------------------
// The dependants' and children's revisions
// ---------------------------------------------------------------------------------------------

/// The tasks around `p`: `dep` that `p` blocks, `child` of `p`, `both` blocked by and a child
/// of `p`, and `other`, unrelated; and the edges.
struct Around {
    p: TaskId,
    dep: TaskId,
    child: TaskId,
    both: TaskId,
    other: TaskId,
}

async fn around(store: &SurrealStore) -> Around {
    let p = create(store, "p").await;
    let dep = create(store, "dep").await;
    let child = create(store, "child").await;
    let both = create(store, "both").await;
    let other = create(store, "other").await;
    link(store, LinkKind::Blocks, &p, &dep).await;
    link(store, LinkKind::ParentOf, &p, &child).await;
    link(store, LinkKind::Blocks, &p, &both).await;
    link(store, LinkKind::ParentOf, &p, &both).await;
    // An edge into `p` isn't one of its dependants or children.
    link(store, LinkKind::Blocks, &other, &p).await;
    link(store, LinkKind::RelatesTo, &p, &other).await;
    Around {
        p,
        dep,
        child,
        both,
        other,
    }
}

async fn revs(server: &ScratchServer, a: &Around) -> [u64; 4] {
    [
        rev(server, &a.dep).await,
        rev(server, &a.child).await,
        rev(server, &a.both).await,
        rev(server, &a.other).await,
    ]
}

/// Close bumps each direct dependant; block and reopen each direct dependant and child; defer
/// each direct child only. A task that is both is bumped once; one with an edge into the task,
/// or a `relates_to`, isn't bumped. None of them gets an event.
#[test]
fn each_transition_bumps_the_dependants_and_children_its_doc_names() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let a = around(&store).await;
        let events_before = [
            events(&server, &a.dep).await.len(),
            events(&server, &a.child).await.len(),
        ];
        let step = |was: [u64; 4], dep: u64, child: u64| {
            [was[0] + dep, was[1] + child, was[2] + 1, was[3]]
        };

        let was = revs(&server, &a).await;
        let _ = defer(&store, t0(), &a.p, Some(t0() + secs(60)))
            .await
            .unwrap();
        assert_eq!(
            revs(&server, &a).await,
            step(was, 0, 1),
            "defer: children only"
        );
        let _ = defer(&store, t0(), &a.p, None).await.unwrap();

        let was = revs(&server, &a).await;
        let _ = block(&store, ORCH, t0(), blocking(&a.p, Credential::NoToken))
            .await
            .unwrap();
        assert_eq!(
            revs(&server, &a).await,
            step(was, 1, 1),
            "block: dependants and children"
        );

        let was = revs(&server, &a).await;
        let _ = unblock(&store, t0(), &a.p).await.unwrap();
        assert_eq!(revs(&server, &a).await, was, "unblock: none");

        let was = revs(&server, &a).await;
        let _ = close(
            &store,
            ORCH,
            t0(),
            closing(&a.p, Credential::NoToken, Outcome::Wontfix, None),
        )
        .await
        .unwrap();
        assert_eq!(
            revs(&server, &a).await,
            step(was, 1, 0),
            "close: dependants only"
        );

        let was = revs(&server, &a).await;
        let _ = reopen(&store, t0(), &a.p).await.unwrap();
        assert_eq!(
            revs(&server, &a).await,
            step(was, 1, 1),
            "reopen: dependants and children"
        );

        let was = revs(&server, &a).await;
        let _ = note(&store, ORCH, t0(), &a.p, "a note").await.unwrap();
        assert_eq!(revs(&server, &a).await, was, "a note: none");

        assert_eq!(
            [
                events(&server, &a.dep).await.len(),
                events(&server, &a.child).await.len()
            ],
            events_before,
            "a bump writes no event"
        );
        // Every task still reads: a bump keeps the record whole.
        for id in [&a.dep, &a.child, &a.both, &a.other] {
            let _ = store.task(id).await.unwrap();
        }
    });
}

// ---------------------------------------------------------------------------------------------
// A claim against a new blocker, and its controls
// ---------------------------------------------------------------------------------------------

/// What a transition writes, by hand, as root, without the bump of the task a claim races: the
/// no-bump control. Each is the transition's task write in one transaction of its own.
fn by_hand(task: &TaskId, set: &str) -> String {
    format!(
        "BEGIN; UPDATE {} SET {set}, rev += 1; COMMIT;",
        record(task)
    )
}

/// `defer p` commits while a claim of `p`'s child holds its snapshot: the deferral bumps the
/// child, so the claim conflicts and its retry is refused, the parent deferred. The control, the
/// deferral written without the bump, lets the claim through.
#[test]
fn a_claim_never_commits_after_its_parent_is_deferred() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let until = t0() + secs(3600);
        for bump in [true, false] {
            let p = create(&store, "p").await;
            let c = create(&store, "c").await;
            link(&store, LinkKind::ParentOf, &p, &c).await;

            let pause = Pause::new();
            let claiming = paused_claim(&store, &pause, &c, t0());
            pause.reached().await;
            if bump {
                let _ = defer(&store, t0(), &p, Some(until)).await.unwrap();
            } else {
                server
                    .sql(&by_hand(&p, &format!("defer_until = d'{until}'")))
                    .await
                    .unwrap();
            }
            pause.release();
            let result = claiming.await.unwrap();
            assert_eq!(pause.calls(), 1, "the claim decided once");
            if bump {
                let e = result.unwrap_err();
                assert!(
                    matches!(e, StoreError::NotReady(NotReady::ParentDeferred { until: u }) if u == until),
                    "{e:?}"
                );
            } else {
                let _ = fresh(result.unwrap());
                assert_eq!(
                    store.task(&c).await.unwrap().status(),
                    Status::InProgress,
                    "the control shows the skew"
                );
            }
        }
    });
}

/// `block p`, and `reopen p`, commit while a claim of `p`'s child holds its snapshot: each bumps
/// the child, so the claim conflicts and runs again (a parent's status doesn't decide its
/// child's readiness, so the retry claims). The control, each written without the bump, doesn't
/// conflict: the claim commits on its first try.
#[test]
fn a_claim_of_a_child_conflicts_with_a_block_or_reopen_of_its_parent() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        for reopening in [false, true] {
            for bump in [true, false] {
                let p = create(&store, "p").await;
                let c = create(&store, "c").await;
                link(&store, LinkKind::ParentOf, &p, &c).await;
                if reopening {
                    let _ = close(
                        &store,
                        ORCH,
                        t0(),
                        closing(&p, Credential::NoToken, Outcome::Wontfix, None),
                    )
                    .await
                    .unwrap();
                }
                let pause = Pause::new();
                let claiming = paused_claim(&store, &pause, &c, t0());
                pause.reached().await;
                match (reopening, bump) {
                    (false, true) => {
                        let _ = block(&store, ORCH, t0(), blocking(&p, Credential::NoToken)).await.unwrap();
                    }
                    (true, true) => {
                        let _ = reopen(&store, t0(), &p).await.unwrap();
                    }
                    (false, false) => server
                        .sql(&by_hand(
                            &p,
                            &format!("status = 'blocked', blocked = {{ reason: 'r', on: 'person', since: d'{}' }}", t0()),
                        ))
                        .await
                        .map(drop)
                        .unwrap(),
                    (true, false) => server
                        .sql(&by_hand(&p, "status = 'open', outcome = NONE"))
                        .await
                        .map(drop)
                        .unwrap(),
                }
                pause.release();
                let g = fresh(claiming.await.unwrap().unwrap());
                assert_eq!(g.task, c);
                let want = if bump { 2 } else { 1 };
                assert_eq!(
                    pause.calls(),
                    want,
                    "reopening {reopening}, bump {bump}: the claim ran {want} times"
                );
            }
        }
    });
}

/// A reaped holder closes its task with its token, which revives the claim in passing, while
/// `reopen a` commits, and `a` blocks the task: the reopen bumps the task, so the close
/// conflicts, and its retry reads `a` open and answers "lease lost", the task no longer
/// claimable. The control, the reopen written without the bump, lets the close revive a claim
/// on a task whose blocker is open.
#[test]
fn a_revival_in_passing_never_commits_after_a_blocker_reopens() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        for bump in [true, false] {
            let blocker = create(&store, "blocker").await;
            let held = create(&store, "held").await;
            link(&store, LinkKind::Blocks, &blocker, &held).await;
            let _ = close(
                &store,
                ORCH,
                t0(),
                closing(&blocker, Credential::NoToken, Outcome::Wontfix, None),
            )
            .await
            .unwrap();
            let granted = claim(&store, A, t0(), &held, 1).await;
            assert_eq!(store.expire_leases(t0() + secs(1)).await.unwrap().len(), 1);

            let now = t0() + secs(5);
            let pause = Pause::new();
            let gate = pause.writer();
            let (st, task, token) = (store.clone(), held.clone(), granted.token.clone());
            let closing_task = tokio::spawn(async move {
                let respond = move |written: &Task| {
                    gate.hold();
                    response(written)
                };
                let request = closing(&task, Credential::Token(token), Outcome::Done, Some("done"));
                st.close(&at(A, now), request, &respond).await
            });
            pause.reached().await;
            if bump {
                let _ = reopen(&store, now, &blocker).await.unwrap();
            } else {
                server
                    .sql(&by_hand(&blocker, "status = 'open', outcome = NONE"))
                    .await
                    .unwrap();
            }
            assert_eq!(
                stored(&server, &blocker).await["status"],
                "open",
                "the reopen committed while the close held its snapshot"
            );
            pause.release();
            let result = closing_task.await.unwrap();
            assert_eq!(pause.calls(), 1, "bump {bump}: the close decided once");
            let task = store.task(&held).await.unwrap();
            if bump {
                let err = result.unwrap_err();
                assert!(
                    matches!(
                        err,
                        StoreError::LeaseLost(LeaseLost::NoLongerClaimable {
                            why: NotReady::WaitingOnBlockers { open: 1 }
                        })
                    ),
                    "{err:?}"
                );
                assert_eq!(task.status(), Status::Open);
                assert_eq!(task.last_claim().unwrap().ended, ClaimEnd::Expired);
            } else {
                let _ = fresh(result.unwrap());
                assert_eq!(task.status(), Status::Closed, "the control shows the skew");
            }
        }
    });
}

/// A reaped holder renews, which revives its claim, while `defer p` of its task's parent
/// commits: the deferral bumps the child, so the renewal conflicts, and its retry reads the
/// parent deferred and answers "lease lost". The control, the deferral written without the
/// bump, lets the renewal revive a claim on a task whose parent is deferred.
#[test]
fn a_revival_never_commits_after_its_parent_is_deferred() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let until = t0() + secs(3600);
        for bump in [true, false] {
            let parent = create(&store, "parent").await;
            let child = create(&store, "child").await;
            link(&store, LinkKind::ParentOf, &parent, &child).await;
            let granted = claim(&store, A, t0(), &child, 1).await;
            assert_eq!(store.expire_leases(t0() + secs(1)).await.unwrap().len(), 1);

            let now = t0() + secs(5);
            let pause = Pause::new();
            let held = pause.writer();
            let (st, task, token) = (store.clone(), child.clone(), granted.token.clone());
            let renewing = tokio::spawn(async move {
                let respond = move |renewed: &muster_store::Renewed| {
                    held.hold();
                    response(renewed)
                };
                st.renew(&at(A, now), &task, &token, lease(60), &respond)
                    .await
            });
            pause.reached().await;
            if bump {
                let _ = defer(&store, now, &parent, Some(until)).await.unwrap();
            } else {
                server
                    .sql(&by_hand(&parent, &format!("defer_until = d'{until}'")))
                    .await
                    .unwrap();
            }
            pause.release();
            let result = renewing.await.unwrap();
            assert_eq!(pause.calls(), 1, "bump {bump}: the renewal decided once");
            let task = store.task(&child).await.unwrap();
            if bump {
                let err = result.unwrap_err();
                assert!(
                    matches!(
                        err,
                        StoreError::LeaseLost(LeaseLost::NoLongerClaimable {
                            why: NotReady::ParentDeferred { until: when }
                        }) if when == until
                    ),
                    "{err:?}"
                );
                assert_eq!(task.status(), Status::Open);
            } else {
                let _ = fresh(result.unwrap());
                assert_eq!(
                    task.status(),
                    Status::InProgress,
                    "the control shows the skew"
                );
            }
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Take-backs and their races
// ---------------------------------------------------------------------------------------------

/// A holder renews while `block --force` takes its task back. Either the renewal commits first
/// and the block ends the renewed claim, or the block commits first and the renewal gets "lease
/// lost"; the task ends blocked with A's `last_claim` released, every time.
#[test]
fn a_forced_block_racing_the_holders_renewal_ends_released_either_way() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        for renewal_first in [false, true] {
            let id = create(&store, "relay").await;
            let g = claim(&store, A, t0(), &id, 60).await;
            let now = t0() + secs(10);
            let pause = Pause::new();
            let p = pause.writer();
            let (s, task, token) = (store.clone(), id.clone(), g.token.clone());
            if renewal_first {
                let blocking_task = tokio::spawn(async move {
                    let respond = move |t: &Task| {
                        p.hold();
                        response(t)
                    };
                    s.block(&at(ORCH, now), blocking(&task, Credential::Force), &respond)
                        .await
                });
                pause.reached().await;
                let r = store
                    .renew(&at(A, now), &id, &g.token, lease(60), &response)
                    .await
                    .unwrap();
                let _ = fresh(r);
                pause.release();
                let _ = fresh(blocking_task.await.unwrap().unwrap());
                assert_eq!(pause.calls(), 2, "the block conflicted and ran again");
            } else {
                let renewing = tokio::spawn(async move {
                    let respond = move |r: &muster_store::Renewed| {
                        p.hold();
                        response(r)
                    };
                    s.renew(&at(A, now), &task, &token, lease(60), &respond)
                        .await
                });
                pause.reached().await;
                let _ = block(&store, ORCH, now, blocking(&id, Credential::Force))
                    .await
                    .unwrap();
                pause.release();
                let e = renewing.await.unwrap().unwrap_err();
                assert_eq!(lost(&e), LeaseLost::Released);
                assert_eq!(pause.calls(), 1, "the renewal's retry was refused");
            }
            let task = store.task(&id).await.unwrap();
            assert_eq!(task.status(), Status::Blocked);
            let last = task.last_claim().unwrap();
            assert_eq!(
                (last.agent.clone(), last.ended, last.token.clone()),
                (agent(A), ClaimEnd::Released, g.token)
            );
            let history = events(&server, &id).await;
            assert_eq!(history.last().unwrap()["verb"], "blocked");
            assert_eq!(history.last().unwrap()["actor"], ORCH);
        }
    });
}

/// `close a --outcome duplicate` and `unlink a duplicates b` at once (docs/concurrency.md, "A
/// duplicate keeps its edge"). The unlink commits first: the close conflicts and its retry finds
/// no edge. The close commits first: the unlink conflicts and its retry is refused, the edge
/// kept.
#[test]
fn a_duplicate_close_racing_the_unlink_of_its_edge_keeps_one_rule() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        for close_first in [false, true] {
            let dup = create(&store, "dup").await;
            let kept = create(&store, "kept").await;
            link(&store, LinkKind::Duplicates, &dup, &kept).await;
            let edge = Link::new(LinkKind::Duplicates, dup.clone(), kept.clone()).unwrap();
            let pause = Pause::new();
            let p = pause.writer();
            let s = store.clone();
            if close_first {
                let e2 = edge.clone();
                let unlinking = tokio::spawn(async move {
                    let respond = move |u: &()| {
                        p.hold();
                        response(u)
                    };
                    s.unlink(&at(ORCH, t0()), e2, &respond).await
                });
                pause.reached().await;
                let _ = close(
                    &store,
                    ORCH,
                    t0(),
                    closing(&dup, Credential::NoToken, Outcome::Duplicate, None),
                )
                .await
                .unwrap();
                pause.release();
                let e = unlinking.await.unwrap().unwrap_err();
                assert!(matches!(e, StoreError::DuplicateEdgeKept), "{e:?}");
                assert_eq!(
                    pause.calls(),
                    1,
                    "the unlink decided once, and its retry was refused"
                );
                assert_eq!(store.task(&dup).await.unwrap().status(), Status::Closed);
                assert_eq!(
                    store.links(&dup, core::num::NonZeroU32::MIN).await.unwrap(),
                    [edge]
                );
            } else {
                let d = dup.clone();
                let closing_task = tokio::spawn(async move {
                    let respond = move |t: &Task| {
                        p.hold();
                        response(t)
                    };
                    s.close(
                        &at(ORCH, t0()),
                        closing(&d, Credential::NoToken, Outcome::Duplicate, None),
                        &respond,
                    )
                    .await
                });
                pause.reached().await;
                let () = fresh(
                    store
                        .unlink(&at(ORCH, t0()), edge, &response)
                        .await
                        .unwrap(),
                );
                pause.release();
                let e = closing_task.await.unwrap().unwrap_err();
                assert!(matches!(e, StoreError::DuplicateWithoutEdge), "{e:?}");
                assert_eq!(
                    pause.calls(),
                    1,
                    "the close decided once, and its retry was refused"
                );
                assert_eq!(store.task(&dup).await.unwrap().status(), Status::Open);
            }
        }
    });
}
