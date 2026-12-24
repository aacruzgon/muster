//! What the tests of procedure runs share: a server with a project and the design's PR
//! procedure, and one call for each thing an agent does to a run.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::allow_attributes,
    reason = "each test binary that includes this uses some of it"
)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, Ordering};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, ClaimToken, Credential, Evidence, IdempotencyKey, Lease, Outcome, Priority,
    ProcedureDef, ProjectName, Run, Task, TaskId, TaskKind, Title,
};
use muster_store::{
    ClaimGranted, ClaimRequest, ClaimTarget, CloseRequest, ConnectOptions, Connection, Credentials,
    NewTask, Password, ProcedureStart, RequestHash, StepOutcome, StepRequest, Store, StoreError,
    StoredResponse, SurrealStore, WriteContext, Written, migrate,
};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use serde_json::{Value, json};

/// The agent that works on the run's task.
pub const WORKER: &str = "mac:worker";
/// The orchestrator, which holds nothing and wrote nothing.
pub const ORCH: &str = "mac:orch";
pub const AUDITOR: &str = "mac:auditor-1";
pub const SECOND: &str = "mac:auditor-2";
pub const PERSON: &str = "mac:human";

pub fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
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

/// A store as `musterd`, on a connection of its own.
pub async fn client(server: &ScratchServer) -> SurrealStore {
    SurrealStore::open(as_user(server, server.musterd().unwrap()))
        .await
        .unwrap()
}

/// A migrated server with project `uwb` and its procedure `pr`, and a store on it; `None` to
/// skip.
pub async fn setup_on(storage: Storage) -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(storage).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = client(&server).await;
    let project = "uwb".parse().unwrap();
    let name = ProjectName::new("uwb").unwrap();
    let _ = store
        .create_project(&at(ORCH), project, name, &response)
        .await
        .unwrap();
    define(&store, &pr()).await;
    Some((server, store))
}

/// The design's PR procedure (docs/procedures.md, "Definitions").
pub fn pr() -> Value {
    json!({
        "name": "pr", "head": "head", "on_new_head": "ci",
        "start": {"evidence": {"issue": "int"}},
        "step": [
            {"name": "build", "kind": "work", "evidence": {"pr": "int", "head": "sha"},
             "next": "ci"},
            {"name": "ci", "kind": "check", "by": "not_author", "evidence": {"head": "sha"},
             "next": "audit", "on_fail": "build"},
            {"name": "audit", "kind": "task", "evidence": {"head": "sha"},
             "task": {"title": "Audit PR #{pr}: {title}", "labels": ["audit"],
                      "body": "Audit {head} for {id}.", "exclude": "authors"},
             "next": "decisions", "on_fail": "build"},
            {"name": "decisions", "kind": "decision", "next": "merge", "on_fail": "build"},
            {"name": "merge", "kind": "record", "by": "not_author", "breach": true,
             "evidence": {"merge": "sha", "head": "sha"}, "next": "issue"},
            {"name": "issue", "kind": "record", "by": "not_author",
             "evidence": {"issue_closed": "int"}}
        ]
    })
}

pub async fn define(store: &SurrealStore, definition: &Value) {
    let definition: ProcedureDef = serde_json::from_value(definition.clone()).unwrap();
    let _ = store
        .define_procedure(&at(ORCH), &"uwb".parse().unwrap(), &definition, &response)
        .await
        .unwrap();
}

/// The instant of every request that names no other.
pub fn t0() -> Timestamp {
    "2026-12-12T12:00:00Z".parse().unwrap()
}

pub fn later(secs: i64) -> Timestamp {
    t0() + SignedDuration::from_secs(secs)
}

pub fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

/// A request from `who`, with a key no other request in the process uses.
pub fn at(who: &str) -> WriteContext {
    when(who, t0())
}

pub fn when(who: &str, now: Timestamp) -> WriteContext {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    let n = KEYS.fetch_add(1, Ordering::Relaxed);
    WriteContext {
        agent: agent(who),
        idempotency: IdempotencyKey::new(format!("p-{n:06}")).unwrap(),
        request_hash: RequestHash([9; 32]),
        now,
    }
}

pub fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    }
}

pub fn fresh<T: core::fmt::Debug>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(r) => panic!("replayed, not written: {r:?}"),
    }
}

pub fn sha(n: u64) -> String {
    format!("{n:040x}")
}

pub fn evidence(fields: Value) -> Evidence {
    serde_json::from_value(fields).unwrap()
}

pub fn token(granted: &ClaimGranted) -> Credential {
    Credential::Token(granted.token.clone())
}

pub fn new_task(title: &str) -> NewTask {
    NewTask {
        project: "uwb".parse().unwrap(),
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

pub async fn create(store: &SurrealStore, title: &str) -> TaskId {
    fresh(
        store
            .create_task(&at(ORCH), new_task(title), &response)
            .await
            .unwrap(),
    )
    .id
}

/// A task created with a run of `pr`, as the orchestrator makes one.
pub async fn following(store: &SurrealStore, title: &str) -> TaskId {
    let start = ProcedureStart {
        name: "pr".to_owned(),
        evidence: evidence(json!({"issue": 542})),
    };
    fresh(
        store
            .create_task_with_run(&at(ORCH), new_task(title), &start, &response)
            .await
            .unwrap(),
    )
    .id
}

pub fn by_id(id: &TaskId) -> ClaimRequest {
    ClaimRequest {
        target: ClaimTarget::Task(id.clone()),
        lease: Lease::new(SignedDuration::from_hours(1)).unwrap(),
    }
}

pub async fn claim(store: &SurrealStore, who: &str, id: &TaskId) -> ClaimGranted {
    fresh(store.claim(&at(who), by_id(id), &response).await.unwrap())
}

/// A report on `task`'s run, for a test to change.
pub fn report(task: &TaskId, outcome: StepOutcome, step: &str, fields: Value) -> StepRequest {
    StepRequest {
        task: task.clone(),
        step: step.to_owned(),
        outcome,
        evidence: evidence(fields),
        report: (step == "build" && outcome == StepOutcome::Pass).then(|| "built it".to_owned()),
        reason: (outcome == StepOutcome::Fail).then(|| "not this way".to_owned()),
        credential: Credential::NoToken,
        launcher: None,
        lease: Lease::new(SignedDuration::from_hours(1)).unwrap(),
    }
}

/// What a pass of `step` at `head` reports.
pub fn passing(task: &TaskId, step: &str, head: &str) -> StepRequest {
    let fields = match step {
        "build" => json!({"pr": 7, "head": head}),
        "merge" => json!({"merge": sha(999), "head": head}),
        "issue" => json!({"issue_closed": 542}),
        _ => json!({"head": head}),
    };
    report(task, StepOutcome::Pass, step, fields)
}

pub fn new_head(task: &TaskId, head: &str) -> StepRequest {
    report(task, StepOutcome::Head, "ci", json!({"head": head}))
}

pub fn with(mut request: StepRequest, credential: Credential) -> StepRequest {
    request.credential = credential;
    request
}

pub async fn send(
    store: &SurrealStore,
    ctx: &WriteContext,
    request: StepRequest,
) -> Result<Task, StoreError> {
    store.report_step(ctx, request, &response).await.map(fresh)
}

/// The task's run.
pub fn run_of(task: &Task) -> &Run {
    task.procedure.as_deref().unwrap()
}

/// A run at `audit` for head 1, its task held by [`WORKER`]: the task, the worker's claim and
/// the audit.
pub async fn at_audit(store: &SurrealStore, title: &str) -> (TaskId, ClaimGranted, TaskId) {
    let task = following(store, title).await;
    let held = claim(store, WORKER, &task).await;
    let build = with(passing(&task, "build", &sha(1)), token(&held));
    let _ = send(store, &at(WORKER), build).await.unwrap();
    let audit = passed_ci(store, &task, &sha(1)).await;
    (task, held, audit)
}

/// Passes `ci` and returns the audit that spawns.
pub async fn passed_ci(store: &SurrealStore, task: &TaskId, head: &str) -> TaskId {
    let moved = send(store, &at(ORCH), passing(task, "ci", head))
        .await
        .unwrap();
    run_of(&moved).awaits.clone().unwrap()
}

pub fn close(task: &TaskId, outcome: Outcome, credential: Credential) -> CloseRequest {
    CloseRequest {
        task: task.clone(),
        credential,
        outcome,
        report: None,
    }
}

pub fn stranger() -> ClaimToken {
    ClaimToken::from_hex("0f".repeat(32)).unwrap()
}

pub fn record(id: &TaskId) -> String {
    format!("task:['{}', {}]", id.project, id.number)
}

/// Every event about `id`, in its history's order.
pub async fn events(server: &ScratchServer, id: &TaskId) -> Vec<Value> {
    let query = format!(
        "SELECT verb, task_rev, task_seq, actor, before, after FROM event \
         WHERE task = {} ORDER BY task_rev, task_seq;",
        record(id)
    );
    let rows = server.sql(&query).await.unwrap().swap_remove(0);
    rows.as_array().unwrap().clone()
}

pub fn verbs(events: &[Value]) -> Vec<&str> {
    events.iter().map(|e| e["verb"].as_str().unwrap()).collect()
}
