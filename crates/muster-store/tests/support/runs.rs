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
    AgentId, ClaimToken, Credential, DecisionAddressee, Evidence, IdempotencyKey, Lease, Outcome,
    Priority, ProcedureDef, ProjectName, Run, Task, TaskId, TaskKind, Title,
};
use muster_store::{
    ClaimGranted, ClaimRequest, ClaimTarget, CloseRequest, ConnectOptions, Connection, Credentials,
    DecisionAnswer, DecisionQuestion, NewTask, Password, ProcedureStart, RequestHash, StepOutcome,
    StepRequest, Store, StoreError, StoredResponse, SurrealStore, WriteContext, Written, migrate,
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
             "checks": ["check", "check-macos"], "next": "audit", "on_fail": "build"},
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
        duplicate_of: None,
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

/// The tasks [`every_kind_of_run`] leaves, by what became of each.
pub struct Runs {
    /// Live at `build`, its task held.
    pub working: TaskId,
    /// Live at `audit`, and the audit, which nobody holds.
    pub audited: (TaskId, TaskId),
    /// Live at `audit`, and the audit, which its auditor holds.
    pub auditing: (TaskId, TaskId),
    /// Back at `ci` for a new head, and the audit of the old one, still held.
    pub reset: (TaskId, TaskId),
    /// The same, whose held audit follows a run of its own, which awaits the third.
    pub nested: (TaskId, TaskId, TaskId),
    /// Ended by its last step, and its audit, still held.
    pub done: (TaskId, TaskId),
    pub detached: TaskId,
    pub breached: TaskId,
    pub abandoned: TaskId,
    /// Detached, then started again on version 2.
    pub restarted: TaskId,
    /// Live at `decisions`, with one decision answered and one open.
    pub waiting: TaskId,
    /// No run, and two decisions, the first of them answered.
    pub asked: TaskId,
}

/// Runs of `pr` in every state one can be in, all written by the store. Version 3 of `pr` and a
/// procedure of another name are defined and followed by none.
pub async fn every_kind_of_run(store: &SurrealStore) -> Runs {
    let detach = async |task: &TaskId| {
        let _ = store
            .detach_procedure(&at(ORCH), task, "by hand from here", &response)
            .await
            .unwrap();
    };
    let start = ProcedureStart {
        name: "pr".to_owned(),
        evidence: evidence(json!({"issue": 542})),
    };
    let working = following(store, "working").await;
    let _ = claim(store, WORKER, &working).await;
    let (audited, _, open) = at_audit(store, "audited").await;
    let (auditing, _, live) = at_audit(store, "auditing").await;
    let _ = claim(store, AUDITOR, &live).await;

    let (reset, _, void) = at_audit(store, "reset").await;
    let _ = claim(store, AUDITOR, &void).await;
    let head = new_head(&reset, &sha(2));
    let _ = send(store, &at(ORCH), head).await.unwrap();

    let (outer, _, middle) = at_audit(store, "nested").await;
    let _ = store
        .start_procedure(&at(ORCH), &middle, &start, &response)
        .await
        .unwrap();
    let working_on = claim(store, AUDITOR, &middle).await;
    let build = with(passing(&middle, "build", &sha(1)), token(&working_on));
    let _ = send(store, &at(AUDITOR), build).await.unwrap();
    let inner = passed_ci(store, &middle, &sha(1)).await;
    let head = new_head(&outer, &sha(2));
    let _ = send(store, &at(ORCH), head).await.unwrap();

    let (done, _, passed) = at_audit(store, "done").await;
    verdict(store, &done, &passed).await;
    for step in ["merge", "issue"] {
        let _ = send(store, &at(ORCH), passing(&done, step, &sha(1)))
            .await
            .unwrap();
    }

    let detached = following(store, "detached").await;
    detach(&detached).await;
    let (breached, _, _) = at_audit(store, "breached").await;
    let _ = send(store, &at(ORCH), passing(&breached, "merge", &sha(9)))
        .await
        .unwrap();
    let (abandoned, _, _) = at_audit(store, "abandoned").await;
    let wontfix = close(&abandoned, Outcome::Wontfix, Credential::Force);
    // Keep the close's transaction off the stack of this whole procedure fixture.
    let _ = Box::pin(store.close(&at(ORCH), wontfix, &response))
        .await
        .unwrap();

    let (waiting, _, audit) = at_audit(store, "waiting").await;
    let asked = create(store, "asked").await;
    for task in [&waiting, &asked] {
        raise(store, task, "Which name?").await;
        raise(store, task, "Is it worth it?").await;
        let answer = DecisionAnswer {
            number: 1,
            answer: "the short one".to_owned(),
            send_back: false,
            launcher: None,
        };
        let _ = store
            .answer_decision(&at(PERSON), task, &answer, &response)
            .await
            .unwrap();
    }
    verdict(store, &waiting, &audit).await;

    let restarted = following(store, "restarted").await;
    detach(&restarted).await;
    let mut second = pr();
    second["description"] = json!("the second");
    define(store, &second).await;
    let _ = store
        .start_procedure(&at(ORCH), &restarted, &start, &response)
        .await
        .unwrap();
    second["description"] = json!("the third");
    define(store, &second).await;
    let chore = json!({"name": "chore", "step": [{"name": "do", "kind": "work"}]});
    define(store, &chore).await;
    Runs {
        working,
        audited: (audited, open),
        auditing: (auditing, live),
        reset: (reset, void),
        nested: (outer, middle, inner),
        done: (done, passed),
        detached,
        breached,
        abandoned,
        restarted,
        waiting,
        asked,
    }
}

/// [`AUDITOR`] takes `audit` and passes its step for head 1. It still holds the audit.
async fn verdict(store: &SurrealStore, task: &TaskId, audit: &TaskId) {
    let held = claim(store, AUDITOR, audit).await;
    let pass = with(passing(task, "audit", &sha(1)), token(&held));
    let _ = send(store, &at(AUDITOR), pass).await.unwrap();
}

/// A question for a person, with two options.
pub async fn raise(store: &SurrealStore, task: &TaskId, question: &str) {
    let question = DecisionQuestion {
        question: question.to_owned(),
        options: vec!["this".to_owned(), "that".to_owned()],
        to: DecisionAddressee::Person,
    };
    let _ = store
        .raise_decision(&at(WORKER), task, &question, &response)
        .await
        .unwrap();
}
