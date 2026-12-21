//! X1 fault injection against real SurrealKV. Run with `MUSTER_FAULTS=1` and the pinned
//! server from docs/testing.md. The gate observes complete RPCs before releasing them,
//! so a crash or disconnect is tied to a write reaching the intended transaction phase.

use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt as _;
use jiff::{SignedDuration, Timestamp};
use muster_api::{ActorView, ClaimResponse, Problem, RenewResponse, TaskDetail, TaskView};
use muster_core::{
    Actor, ClaimEnd, EventVerb, ExitCode, HistoryEntry, Priority, RenewMode, Status, SystemActor,
    Task, TaskId, TaskKind, Title, Versionstamp,
};
use muster_store::migrate;
use muster_store::{
    ChangeSet, ConnectOptions, Connection, Credentials, NewTask, Password, RequestHash, Store,
    StoreError, StoredResponse, SurrealStore, WriteContext, Written,
};
use muster_testkit::proxy::{FaultProxy, Request as ProxyRequest};
use muster_testkit::sandbox::Sandbox;
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use musterd::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use musterd::config::Config;
use musterd::{AppState, router};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

const AGENT: &str = "mac:faults";
const DIFFERENT_AGENT: &str = "mac:other";
const BIND: &str = "127.0.0.1:0";
const POLL: Duration = Duration::from_millis(5);
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const REAP_MARGIN: SignedDuration = SignedDuration::from_secs(3);
const FEED_PAGE: NonZeroU32 = NonZeroU32::new(1000).expect("not zero");
const NOTIFIER_OVERLAP: SignedDuration = SignedDuration::from_secs(5);

fn options(endpoint: &str, login: &Login) -> ConnectOptions {
    ConnectOptions::new(
        format!("ws://{endpoint}"),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    )
}

async fn migrated() -> Option<ScratchServer> {
    if std::env::var_os("MUSTER_FAULTS").as_deref() != Some(std::ffi::OsStr::new("1")) {
        eprintln!("SKIPPED: set MUSTER_FAULTS=1 to run the nightly fault suite");
        return None;
    }
    migrated_in_check().await
}

/// A migrated scratch server with no `MUSTER_FAULTS` gate, for a fault test quick enough for
/// every `check` run: skipped only when no SurrealDB is found, which CI makes a failure.
async fn migrated_in_check() -> Option<ScratchServer> {
    let server = ScratchServer::start_or_skip(Storage::SurrealKv).await?;
    let admin = Connection::open(&options(&server.address(), server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    Some(server)
}

async fn store(endpoint: &str, server: &ScratchServer) -> SurrealStore {
    SurrealStore::open(options(endpoint, server.musterd().unwrap()))
        .await
        .unwrap()
}

/// The configuration, with the notifier's cursor beside the token file, never in the home
/// directory.
fn config_text(endpoint: &str, tokens_path: &Path) -> String {
    let cursor = tokens_path
        .parent()
        .unwrap_or(Path::new("/"))
        .join("notifier-cursor");
    format!(
        r#"
bind = "{BIND}"
allowed_peers = ["faults"]
machine_tokens = "{}"
database_url = "ws://{endpoint}"
database_user = "musterd"
notifier_cursor = "{}"
[leases]
reaper_interval = "PT0.2S"
warn_before = "PT1S"
"#,
        tokens_path.display(),
        cursor.display()
    )
}

fn tokens() -> MachineTokens {
    MachineTokens::new([("mac".parse().unwrap(), TokenHash::of("fault-test-token"))])
}

async fn api(endpoint: &str, server: &ScratchServer) -> Router {
    let config = Config::parse(
        &config_text(endpoint, Path::new("/unused")),
        Path::new("musterd.toml"),
        None,
    )
    .unwrap();
    let peers = FixedPeers::new().with(Ipv4Addr::LOCALHOST.into(), "faults", Some(UserId(1001)));
    let auth = Arc::new(Auth::for_config(peers, &config, Arc::new(tokens())));
    router(
        AppState::new(Arc::new(store(endpoint, server).await), config),
        auth,
    )
}

async fn wait_for(mut ready: impl FnMut() -> bool, condition: &str) {
    timeout(SETUP_TIMEOUT, async {
        while !ready() {
            sleep(POLL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {condition}"));
}

#[derive(Debug)]
struct Reply {
    status: StatusCode,
    content_type: String,
    body: Vec<u8>,
}

impl Reply {
    fn expect(&self, status: StatusCode) {
        assert_eq!(
            self.status,
            status,
            "{}",
            String::from_utf8_lossy(&self.body)
        );
    }

    fn decode<T: DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body).unwrap()
    }

    fn problem(&self) -> Option<ExitCode> {
        serde_json::from_slice::<Problem>(&self.body)
            .ok()
            .map(|problem| problem.code())
    }
}

async fn send(
    app: &Router,
    method: Method,
    path: &str,
    agent: &str,
    key: &str,
    body: Body,
) -> Reply {
    let mut req = Request::builder()
        .method(method)
        .uri(format!("/v1{path}"))
        .header(header::AUTHORIZATION, "Bearer fault-test-token")
        .header(header::CONTENT_TYPE, "application/json")
        .header("muster-agent", agent)
        .header("idempotency-key", format!("\"{key}\""))
        .body(body)
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 40_000))));
    let (parts, body) = app.clone().oneshot(req).await.unwrap().into_parts();
    Reply {
        status: parts.status,
        content_type: parts.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_owned(),
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn post(app: &Router, path: &str, agent: &str, key: &str, body: &Value) -> Reply {
    send(
        app,
        Method::POST,
        path,
        agent,
        key,
        Body::from(body.to_string()),
    )
    .await
}

async fn project(app: &Router, key: &str) {
    post(
        app,
        "/projects",
        AGENT,
        key,
        &json!({"key": key, "name": key}),
    )
    .await
    .expect(StatusCode::CREATED);
}

async fn task(app: &Router, title: &str) -> TaskView {
    let reply = post(
        app,
        "/tasks",
        AGENT,
        title,
        &json!({"project": "faults", "title": title}),
    )
    .await;
    reply.expect(StatusCode::CREATED);
    reply.decode()
}

async fn show(app: &Router, task: &TaskId) -> TaskDetail {
    let path = format!("/tasks/{task}?events=true");
    let reply = send(app, Method::GET, &path, AGENT, "unused", Body::empty()).await;
    reply.expect(StatusCode::OK);
    reply.decode()
}

/// The two requests `muster doctor` makes, each well inside its 2.5 s attempt timeout.
/// A code 6 problem lets the CLI continue to /doctor. A transport timeout ends the command.
#[tokio::test]
async fn doctor_names_the_database_when_the_store_stops() {
    let Some(mut server) = migrated_in_check().await else {
        return;
    };
    let app = api(&server.address(), &server).await;
    let get = |path| send(&app, Method::GET, path, AGENT, "unused", Body::empty());
    get("/status").await.expect(StatusCode::OK);
    server.kill().unwrap();
    assert!(!server.is_running());

    let budget = Duration::from_millis(1500);
    let status = timeout(budget, get("/status"))
        .await
        .expect("status must bound both agent recording and the database read");
    status.expect(StatusCode::SERVICE_UNAVAILABLE);
    let problem: Problem = status.decode();
    assert_eq!(problem.code(), ExitCode::Unreachable);
    assert!(problem.detail().contains("database"), "{problem:?}");

    let doctor = timeout(budget, get("/doctor"))
        .await
        .expect("the slowest check must finish before the CLI times out");
    doctor.expect(StatusCode::OK);
    let report: muster_api::DoctorReport = doctor.decode();
    assert!(
        report
            .checks
            .iter()
            .any(|row| row.check == muster_api::DoctorCheck::Database
                && row.level == muster_api::CheckLevel::Fail),
        "{report:?}"
    );
}

/// A store that hangs (SurrealDB stopped with SIGSTOP, a stalled link) answers nothing, so
/// every store call waits, recording the agent included: a killed one fails that write
/// at once. /v1/status and /v1/doctor still answer in time, round after round, and the
/// server is back to normal once the store answers again.
#[tokio::test]
async fn status_and_doctor_answer_in_time_while_the_store_hangs() {
    let Some(server) = migrated_in_check().await else {
        return;
    };
    let proxy = FaultProxy::start(server.addr()).await.unwrap();
    let app = api(&proxy.address(), &server).await;
    let get = |path| send(&app, Method::GET, path, AGENT, "unused", Body::empty());
    get("/status").await.expect(StatusCode::OK);
    proxy.drop_traffic();

    let budget = Duration::from_millis(1500);
    for _ in 0..2 {
        let status = timeout(budget, get("/status"))
            .await
            .expect("status must bound both agent recording and the database read");
        status.expect(StatusCode::SERVICE_UNAVAILABLE);
        let problem: Problem = status.decode();
        assert_eq!(problem.code(), ExitCode::Unreachable);
        assert!(problem.detail().contains("didn't answer"), "{problem:?}");

        let doctor = timeout(budget, get("/doctor"))
            .await
            .expect("the slowest check must finish before the CLI times out");
        doctor.expect(StatusCode::OK);
        let report: muster_api::DoctorReport = doctor.decode();
        assert!(
            report
                .checks
                .iter()
                .any(|row| row.check == muster_api::DoctorCheck::Database
                    && row.level == muster_api::CheckLevel::Fail),
            "{report:?}"
        );
    }

    proxy.forward();
    timeout(SETUP_TIMEOUT, async {
        while get("/status").await.status != StatusCode::OK {
            sleep(POLL).await;
        }
    })
    .await
    .expect("status answers again once the store does");
}

#[derive(Debug, PartialEq)]
struct Snapshot {
    projects: Vec<Value>,
    tasks: Vec<Value>,
    events: Vec<Value>,
    requests: Vec<Value>,
    blocks: Vec<Value>,
    notes: Vec<Value>,
    counters: Vec<Value>,
}

impl Snapshot {
    /// Reads outside the faulted store's SDK session, once every test write has settled.
    async fn read(server: &ScratchServer) -> Self {
        let rows = server
            .sql(
                "SELECT * FROM project ORDER BY id; \
             SELECT *, record::id(id) AS key FROM task ORDER BY id; \
             SELECT * FROM event ORDER BY id; \
             SELECT *, record::id(id) AS key FROM request ORDER BY id; \
             SELECT * FROM blocks ORDER BY id; SELECT * FROM note ORDER BY id; \
             SELECT * FROM counter ORDER BY id;",
            )
            .await
            .unwrap();
        let [projects, tasks, events, requests, blocks, notes, counters] = <[_; 7]>::try_from(rows)
            .unwrap()
            .map(|row| serde_json::from_value(row).unwrap());
        Self {
            projects,
            tasks,
            events,
            requests,
            blocks,
            notes,
            counters,
        }
    }

    fn response(&self, key: &str) -> Option<StoredResponse> {
        self.requests.iter().find_map(|request| {
            (request["key"] == json!([AGENT, key]))
                .then(|| serde_json::from_value(request["response"].clone()).unwrap())
        })
    }
}

fn write_context(key: &str) -> WriteContext {
    WriteContext {
        agent: AGENT.parse().unwrap(),
        idempotency: key.parse().unwrap(),
        request_hash: RequestHash([0; 32]),
        now: Timestamp::now(),
    }
}

fn created(task: &Task) -> StoredResponse {
    StoredResponse {
        status: StatusCode::CREATED.as_u16(),
        content_type: "application/json".to_owned(),
        body: serde_json::to_vec(&TaskView::from(task)).unwrap(),
    }
}

const WRITERS: usize = 6;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sigkill_during_commits_preserves_every_acknowledged_write() {
    let Some(mut server) = migrated().await else {
        return;
    };
    let addr = server.addr();
    let data = server.data_dir();
    let app = api(&server.address(), &server).await;
    for writer in 0..WRITERS {
        project(&app, &format!("writer{writer}")).await;
    }
    drop(app);

    let mut attempts = Vec::new();
    // In each round all six writers reach commit together, on independent connections and
    // projects. Vary the number of completed commits and how many more go onto the wire.
    for (round, (ack_first, release_at_crash)) in [(1, 1), (2, 2), (4, 1)].into_iter().enumerate() {
        let (proxy, gate) = FaultProxy::start_gated(addr, ProxyRequest::surreal_rpc("commit"))
            .await
            .unwrap();
        let mut clients = Vec::new();
        for _ in 0..WRITERS {
            clients.push(store(&proxy.address(), &server).await);
        }

        let mut calls = JoinSet::new();
        for (writer, store) in clients.into_iter().enumerate() {
            calls.spawn(async move {
                let key = format!("create-{round}-{writer}");
                let task = NewTask {
                    project: format!("writer{writer}").parse().unwrap(),
                    title: Title::new(&key).unwrap(),
                    body: format!("payload for {key}"),
                    kind: TaskKind::default(),
                    priority: Priority::default(),
                    labels: BTreeSet::new(),
                    acceptance: Vec::new(),
                    files: Vec::new(),
                    blocks: Vec::new(),
                    parent: None,
                };
                let answer = store
                    .create_task(&write_context(&key), task, &created)
                    .await;
                (key, answer)
            });
        }
        wait_for(
            || gate.arrived() == u64::try_from(WRITERS).unwrap(),
            "all writers at commit",
        )
        .await;
        assert_eq!(gate.forwarded(), 0);
        gate.release(ack_first);
        let first_sent = u64::try_from(ack_first).unwrap();
        wait_for(
            || gate.forwarded() == first_sent,
            "the first commit RPCs on the wire",
        )
        .await;
        for _ in 0..ack_first {
            let (key, answer) = calls.join_next().await.unwrap().unwrap();
            let Ok(Written::Fresh(task)) = answer else {
                panic!("expected an acknowledgement for {key} before SIGKILL: {answer:?}");
            };
            attempts.push((key, Some(created(&task))));
        }
        gate.release(release_at_crash);
        let sent = u64::try_from(ack_first + release_at_crash).unwrap();
        wait_for(
            || gate.forwarded() == sent,
            "the next commit RPCs on the wire",
        )
        .await;
        assert!(sent < gate.arrived(), "at least one commit is still held");
        let pid = server.pid().unwrap();
        assert!(server.is_running());
        server.kill().unwrap();
        assert!(
            tokio::net::TcpStream::connect(addr).await.is_err(),
            "SurrealDB {pid} still answered on {addr} after SIGKILL"
        );
        drop(proxy);

        while let Some(call) = calls.join_next().await {
            let (key, answer) = call.unwrap();
            match answer {
                Ok(Written::Fresh(task)) => attempts.push((key, Some(created(&task)))),
                Err(StoreError::Unavailable(_)) => attempts.push((key, None)),
                other => panic!("unexpected result for {key} around SIGKILL: {other:?}"),
            }
        }
        server.restart().await.unwrap();
        assert_eq!(server.addr(), addr);
        assert_eq!(server.data_dir(), data);
        check_recovered(&server, &attempts).await;
    }
}

async fn check_recovered(server: &ScratchServer, attempts: &[(String, Option<StoredResponse>)]) {
    let snapshot = Snapshot::read(server).await;
    let (tasks, events) = (&snapshot.tasks, &snapshot.events);

    for (key, acknowledged) in attempts {
        let matching: Vec<_> = tasks.iter().filter(|task| task["title"] == *key).collect();
        let stored = snapshot.response(key);
        if let Some(reply) = acknowledged {
            assert_eq!(
                stored.as_ref(),
                Some(reply),
                "lost acknowledged response for {key}"
            );
            assert_eq!(matching.len(), 1, "lost acknowledged task {key}");
        }
        match matching.as_slice() {
            [] => assert!(stored.is_none(), "response without task for {key}"),
            [task] => {
                let reply = stored.unwrap_or_else(|| panic!("task without response for {key}"));
                let view: TaskView = serde_json::from_slice(&reply.body).unwrap();
                assert_eq!(view.title.as_str(), key);
                assert_eq!(task["body"], view.body);
                let [project, number] = task["key"].as_array().unwrap().as_slice() else {
                    panic!("expected a two-part task record id for {key}");
                };
                assert_eq!(
                    view.id.to_string(),
                    format!("{}-{number}", project.as_str().unwrap())
                );
                let history: Vec<_> = events
                    .iter()
                    .filter(|event| event["task"] == task["id"])
                    .collect();
                assert_eq!(history.len(), 1, "missing or doubled history for {key}");
                assert_eq!(history[0]["verb"], "created");
            }
            _ => panic!("created {key} more than once"),
        }
    }
    assert_eq!(
        events.len(),
        tasks.len(),
        "events must have a matching task"
    );
    for project in &snapshot.projects {
        let count = tasks
            .iter()
            .filter(|task| task["project"] == project["id"])
            .count();
        assert_eq!(
            project["next_number"],
            count + 1,
            "numbering stayed atomic for {project}"
        );
    }
}

/// Hold the request-record insert so the targeted cut can't hit the route's earlier
/// touch-agent commit. Read the committed answer from outside the cut before retrying.
async fn replay_after_cut(
    server: &ScratchServer,
    path: &str,
    key: &str,
    body: &Value,
    status: StatusCode,
) -> Reply {
    let (proxy, gate) = FaultProxy::start_gated(
        server.addr(),
        ProxyRequest::surreal_query("CREATE $id SET hash = $hash"),
    )
    .await
    .unwrap();
    let app = api(&proxy.address(), server).await;
    let first = tokio::spawn({
        let (app, path, key, body) = (app.clone(), path.to_owned(), key.to_owned(), body.clone());
        async move { post(&app, &path, AGENT, &key, &body).await }
    });
    wait_for(|| gate.arrived() == 1, "the write's idempotency insert").await;
    assert_eq!(gate.forwarded(), 0);
    proxy.lose_answer(ProxyRequest::surreal_rpc("commit"));
    gate.release(1);
    let lost = first.await.unwrap();
    wait_for(
        || gate.forwarded() >= 1,
        "the write's idempotency insert to be forwarded",
    )
    .await;
    assert_eq!(gate.forwarded(), 1);
    assert_eq!(proxy.cuts(), 1);
    assert_eq!(proxy.lost_answers().len(), 1, "the commit's answer was cut");
    assert_eq!(lost.problem(), Some(ExitCode::Unreachable));
    proxy.disarm();
    let after_first = Snapshot::read(server).await;
    let original = after_first
        .response(key)
        .expect("the first write committed");
    assert_eq!(original.status, status.as_u16());

    // If replay re-executes a write, let it finish, so the fault itself can't mask it.
    gate.release(1);
    let retried = post(&app, path, AGENT, key, body).await;
    retried.expect(status);
    assert_eq!(retried.content_type, original.content_type);
    assert_eq!(
        retried.body, original.body,
        "replay must return the first answer byte for byte"
    );
    assert_eq!(
        gate.arrived(),
        1,
        "replay tried to insert a second response"
    );
    assert_eq!(
        Snapshot::read(server).await,
        after_first,
        "replay changed the database"
    );
    retried
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_commit_answer_replays_create_claim_close_and_link_once() {
    let Some(server) = migrated().await else {
        return;
    };
    let app = api(&server.address(), &server).await;
    project(&app, "faults").await;

    let create = replay_after_cut(
        &server,
        "/tasks",
        "lost-create",
        &json!({"project": "faults", "title": "recover me"}),
        StatusCode::CREATED,
    )
    .await
    .decode::<TaskView>();
    let other = task(&app, "link-target").await;
    assert_eq!(
        other.id.to_string(),
        "faults-2",
        "replay must not consume a number"
    );

    let claim = replay_after_cut(
        &server,
        &format!("/tasks/{}/claim", create.id),
        "lost-claim",
        &json!({"lease": "1m"}),
        StatusCode::OK,
    )
    .await
    .decode::<ClaimResponse>();
    assert_eq!(claim.task, create.id);
    let claimed = show(&app, &claim.task).await;
    assert_eq!(claimed.task.claim.unwrap().epoch, claim.epoch);
    assert_eq!(
        claimed
            .events
            .unwrap()
            .iter()
            .filter(|event| event.verb == EventVerb::Claimed)
            .count(),
        1
    );

    let closed = replay_after_cut(
        &server,
        &format!("/tasks/{}/close", create.id),
        "lost-close",
        &json!({"token": claim.token, "outcome": "done", "report": "Only once"}),
        StatusCode::OK,
    )
    .await
    .decode::<TaskView>();
    assert_eq!(closed.status, Status::Closed);
    let linked = replay_after_cut(
        &server,
        &format!("/tasks/{}/links", other.id),
        "lost-link",
        &json!({"kind": "blocks", "to": create.id}),
        StatusCode::CREATED,
    )
    .await
    .decode::<muster_api::LinkView>();
    let detail = show(&app, &claim.task).await;
    assert_eq!(detail.task.status, Status::Closed);
    assert_eq!(detail.task.report.as_deref(), Some("Only once"));
    assert_eq!(detail.links, vec![linked]);
    let final_rows = Snapshot::read(&server).await;
    assert_eq!(final_rows.tasks.len(), 2);
    assert_eq!(final_rows.blocks.len(), 1);
    assert_eq!(final_rows.notes.len(), 1, "close wrote one report note");
}

/// Run the actual daemon, using port 0 and private credentials, state, and logs. The HTTP
/// test client uses a separate router with fixed peers so no test needs local Tailscale.
struct Daemon {
    child: Child,
}

impl Daemon {
    async fn start(dir: &Path, log_name: &str) -> Self {
        Self::start_with(dir, log_name, &[]).await
    }

    /// Starts `musterd` with `envs` set besides its own.
    async fn start_with(dir: &Path, log_name: &str, envs: &[(&str, std::ffi::OsString)]) -> Self {
        let log_path = dir.join(log_name);
        let mut daemon = Self {
            child: Sandbox::new(dir)
                .command(env!("CARGO_BIN_EXE_musterd"))
                .envs(envs.iter().map(|(k, v)| (*k, v)))
                .arg("--config")
                .arg(dir.join("musterd.toml"))
                .arg("serve")
                .env("CREDENTIALS_DIRECTORY", dir.join("credentials"))
                .env("TOKIO_WORKER_THREADS", "2")
                .env("RUST_LOG", "info")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(fs::File::create(&log_path).unwrap())
                .spawn()
                .unwrap(),
        };
        wait_for(
            || {
                let log = fs::read_to_string(&log_path).unwrap();
                assert!(daemon.child.try_wait().unwrap().is_none(), "{log}");
                log.contains("\"message\":\"listening\"") && log.contains("writes go ahead")
            },
            "musterd's listener and clock guard",
        )
        .await;
        daemon
    }

    fn kill(&mut self) {
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "musterd was running"
        );
        self.child.kill().unwrap();
        assert_eq!(
            self.child.wait().unwrap().signal(),
            Some(9),
            "musterd died by SIGKILL"
        );
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn daemon_files(dir: &Path, server: &ScratchServer) {
    let tokens_path = dir.join("machine-tokens.toml");
    fs::write(&tokens_path, tokens().to_toml().unwrap()).unwrap();
    fs::write(
        dir.join("musterd.toml"),
        config_text(&server.address(), &tokens_path),
    )
    .unwrap();
    let credentials = dir.join("credentials");
    fs::create_dir(&credentials).unwrap();
    write_secret(
        &credentials.join("musterd.pass"),
        &server.musterd().unwrap().password,
    );
}

async fn claim(app: &Router, task: &TaskView, lease: &str) -> ClaimResponse {
    let path = format!("/tasks/{}/claim", task.id);
    let reply = post(
        app,
        &path,
        AGENT,
        &format!("claim-{}", task.id),
        &json!({"lease": lease}),
    )
    .await;
    reply.expect(StatusCode::OK);
    reply.decode()
}

async fn feed_since(store: &SurrealStore, mut since: Versionstamp) -> Vec<ChangeSet> {
    let mut all = Vec::new();
    loop {
        let page = store.changes_since(since, FEED_PAGE).await.unwrap();
        let full = page.len() == usize::try_from(FEED_PAGE.get()).unwrap();
        let Some(last) = page.last() else {
            break;
        };
        let next = last.versionstamp.next();
        all.extend(page);
        if !full {
            break;
        }
        since = next.expect("change feed versionstamp did not overflow");
    }
    all
}

struct PreKillCursor {
    last: Versionstamp,
    cursor: Versionstamp,
    seen: BTreeSet<Versionstamp>,
}

async fn pre_kill_cursor(feed: &SurrealStore, claimed_tasks: [&TaskId; 3]) -> PreKillCursor {
    let pre_kill = feed_since(feed, Versionstamp::ZERO).await;
    let pre_kill_claimed: BTreeSet<TaskId> = pre_kill
        .iter()
        .flat_map(|set| &set.entries)
        .filter(|entry| entry.verb == EventVerb::Claimed)
        .map(|entry| entry.task.as_ref().unwrap().id.clone())
        .collect();
    assert_eq!(
        pre_kill_claimed,
        claimed_tasks.into_iter().cloned().collect(),
        "all three claims are in the change feed before SIGKILL"
    );
    assert!(
        !pre_kill
            .iter()
            .flat_map(|set| &set.entries)
            .any(|entry| entry.verb == EventVerb::Expired),
        "no lease expired before SIGKILL"
    );
    let seen: BTreeSet<Versionstamp> = pre_kill.iter().map(|set| set.versionstamp).collect();
    let last = pre_kill
        .last()
        .expect("pre-kill commits in the change feed")
        .versionstamp;
    let cursor = last.next().unwrap();
    assert!(
        feed_since(feed, cursor).await.is_empty(),
        "cursor sits past every pre-kill commit"
    );
    PreKillCursor { last, cursor, seen }
}

async fn assert_expired_in_feed(
    feed: &SurrealStore,
    before_kill: &PreKillCursor,
    live_task: &TaskId,
    expected_expiries: [(&TaskId, &TaskDetail); 2],
) {
    let after_restart = feed_since(feed, before_kill.cursor).await;
    assert!(
        after_restart
            .windows(2)
            .all(|pair| pair[0].versionstamp < pair[1].versionstamp),
        "change sets after restart are strictly ordered by versionstamp"
    );
    assert!(
        after_restart
            .iter()
            .all(|set| set.versionstamp >= before_kill.cursor),
        "every resumed change set is at or after the pre-kill cursor"
    );
    let overlap_start = before_kill.last.saturating_sub(NOTIFIER_OVERLAP);
    let resumed_with_overlap: Vec<ChangeSet> = feed_since(feed, overlap_start)
        .await
        .into_iter()
        .filter(|set| !before_kill.seen.contains(&set.versionstamp))
        .collect();
    assert_eq!(
        resumed_with_overlap, after_restart,
        "resuming with overlap and deduplicating pre-kill stamps matches the cursor read"
    );

    let post_events: Vec<&HistoryEntry> =
        after_restart.iter().flat_map(|set| &set.entries).collect();
    assert_eq!(
        post_events.len(),
        expected_expiries.len(),
        "expected only the two reaper expiries in the feed after restart: {post_events:?}"
    );
    let mut expired_by_task: BTreeMap<TaskId, Vec<&HistoryEntry>> = BTreeMap::new();
    for entry in &post_events {
        assert_eq!(
            entry.verb,
            EventVerb::Expired,
            "unexpected post-restart event in change feed: {entry:?}"
        );
        let task = entry
            .task
            .as_ref()
            .expect("expired event names its task")
            .id
            .clone();
        expired_by_task.entry(task).or_default().push(entry);
    }
    assert!(
        !expired_by_task.contains_key(live_task),
        "live claim must not produce an expired event"
    );
    for (task_id, detail) in expected_expiries {
        let expected = detail
            .events
            .as_deref()
            .unwrap()
            .iter()
            .find(|event| event.verb == EventVerb::Expired)
            .expect("reaped task has an expired event");
        let entries = expired_by_task
            .remove(task_id)
            .unwrap_or_else(|| panic!("missing expired event for {task_id} in change feed"));
        let [entry] = entries.as_slice() else {
            panic!("expected exactly one expired event for {task_id} in change feed: {entries:?}");
        };
        assert_eq!(entry.id, expected.id);
        assert_eq!(entry.actor, Actor::System(SystemActor::Reaper));
        assert_eq!(entry.at, expected.at);
    }
    assert!(
        expired_by_task.is_empty(),
        "unexpected expired events in change feed: {expired_by_task:?}"
    );
}

async fn past(at: Timestamp) {
    while Timestamp::now() <= at {
        let remaining = at.duration_since(Timestamp::now());
        sleep(Duration::try_from(remaining).unwrap_or_default().max(POLL)).await;
    }
}

async fn expect_expiry(app: &Router, claim: &ClaimResponse, deadline: Timestamp) -> TaskDetail {
    let remaining = Duration::try_from(deadline.duration_since(Timestamp::now()))
        .expect("the test reached the expiry check before its deadline");
    let detail = timeout(remaining, async {
        loop {
            let detail = show(app, &claim.task).await;
            if detail.task.status == Status::Open {
                return detail;
            }
            assert_eq!(detail.task.status, Status::InProgress);
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the restarted reaper did not expire {} by {deadline}",
            claim.task
        )
    });

    let last = detail
        .task
        .last_claim
        .as_ref()
        .expect("the expired claim is kept");
    assert_eq!(last.agent, AGENT.parse().unwrap());
    assert_eq!(last.epoch, claim.epoch);
    assert_eq!(last.ended, ClaimEnd::Expired);
    assert!(detail.task.claim.is_none());
    let events = detail.events.as_deref().unwrap();
    let [created, claimed, expired] = events else {
        panic!(
            "expected exactly one claim and expiry for {}: {events:?}",
            claim.task
        );
    };
    assert_eq!(created.verb, EventVerb::Created);
    assert_eq!(claimed.verb, EventVerb::Claimed);
    assert_eq!(expired.verb, EventVerb::Expired);
    assert_eq!(expired.actor, ActorView::System(SystemActor::Reaper.into()));
    assert!(
        expired.at >= claim.lease_until,
        "the reaper expired the claim early"
    );
    assert!(expired.at <= deadline, "the reaper expired the claim late");
    detail
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_daemon_preserves_live_claims_and_reaps_overdue_and_future_leases() {
    let Some(server) = migrated().await else {
        return;
    };
    let app = api(&server.address(), &server).await;
    project(&app, "faults").await;
    let live_task = task(&app, "surviving-lease").await;
    let later_task = task(&app, "future-expiry").await;
    let overdue_task = task(&app, "expiry-during-outage").await;

    let dir = tempfile::tempdir().unwrap();
    daemon_files(dir.path(), &server);
    let mut daemon = Daemon::start(dir.path(), "before.log").await;
    let live = claim(&app, &live_task, "30s").await;
    let later = claim(&app, &later_task, "7s").await;
    let overdue = claim(&app, &overdue_task, "2s").await;
    let before = show(&app, &live.task).await;
    assert_eq!(before.task.status, Status::InProgress);

    // Record the change-feed cursor before killing musterd: this is what the notifier
    // will resume from after the restart.
    let feed = store(&server.address(), &server).await;
    let before_kill = pre_kill_cursor(&feed, [&live.task, &later.task, &overdue.task]).await;

    daemon.kill();
    assert!(
        Timestamp::now() < overdue.lease_until,
        "all leases were live at SIGKILL"
    );

    past(overdue.lease_until).await;
    assert_eq!(
        show(&app, &overdue.task).await.task.status,
        Status::InProgress,
        "the expired lease is still on disk while musterd is down"
    );
    let mut restarted = Daemon::start(dir.path(), "after.log").await;
    let restarted_at = Timestamp::now();
    assert!(
        Timestamp::now() < later.lease_until,
        "restart completed with a short lease live"
    );
    assert_eq!(
        show(&app, &live.task).await,
        before,
        "the live claim survived unchanged"
    );

    // A different agent can't take a live lease. The original token still extends the
    // same epoch. A live extension writes no event.
    let refused = post(
        &app,
        &format!("/tasks/{}/claim", live.task),
        DIFFERENT_AGENT,
        "take-live",
        &json!({}),
    )
    .await;
    assert_eq!(refused.problem(), Some(ExitCode::AlreadyClaimed));
    let renewed = post(
        &app,
        &format!("/tasks/{}/renew", live.task),
        AGENT,
        "renew-live",
        &json!({"lease": "1m", "token": live.token}),
    )
    .await;
    renewed.expect(StatusCode::OK);
    let renewal: RenewResponse = renewed.decode();
    assert_eq!(renewal.mode, RenewMode::Extended);
    assert!(renewal.lease_until > live.lease_until);
    let extended = show(&app, &live.task).await;
    let same_claim = extended.task.claim.unwrap();
    assert_eq!(same_claim.agent, AGENT.parse().unwrap());
    assert_eq!(same_claim.epoch, live.epoch);
    assert_eq!(same_claim.lease_until, renewal.lease_until);
    assert_eq!(extended.events, before.events);

    // Let the 200 ms reaper interval run, with room for #98's one-second clock guard and
    // the store's two-second call budget (which includes #101's observed write stalls).
    let reaped_overdue = expect_expiry(
        &app,
        &overdue,
        restarted_at.checked_add(REAP_MARGIN).unwrap(),
    )
    .await;
    let reaped_later = expect_expiry(
        &app,
        &later,
        later.lease_until.checked_add(REAP_MARGIN).unwrap(),
    )
    .await;
    // Give the 200 ms reaper at least one more pass after both expiries so a buggy
    // repeat would show up in both the task history and the change feed.
    sleep(Duration::from_millis(300)).await;
    let expiries = [
        (&overdue.task, &reaped_overdue),
        (&later.task, &reaped_later),
    ];
    for (task_id, reaped) in expiries {
        assert_eq!(
            show(&app, task_id).await,
            *reaped,
            "later passes did not repeat the expiry for {task_id}"
        );
    }

    // Resuming the change feed from the pre-kill cursor delivers each reaper expiry
    // exactly once, and the live renewal writes no event.
    assert_expired_in_feed(&feed, &before_kill, &live.task, expiries).await;
    assert!(restarted.child.try_wait().unwrap().is_none());
}

// ---- The notifier across a kill (R4) ---------------------------------------------------

const WATCHER: &str = "mac:watcher";

async fn close_unclaimed(app: &Router, task: &TaskView) {
    post(
        app,
        &format!("/tasks/{}/close", task.id),
        AGENT,
        &format!("close-{}", task.id),
        &json!({"force": true, "outcome": "done"}),
    )
    .await
    .expect(StatusCode::OK);
}

/// The watcher's whole inbox, read through the API.
async fn inbox(app: &Router) -> muster_api::InboxPage {
    let reply = send(
        app,
        Method::GET,
        "/inbox?after=0",
        WATCHER,
        "unused",
        Body::empty(),
    )
    .await;
    reply.expect(StatusCode::OK);
    reply.decode()
}

async fn until_inbox_holds(app: &Router, n: usize) -> muster_api::InboxPage {
    let deadline = Timestamp::now() + SignedDuration::from_secs(20);
    loop {
        let page = inbox(app).await;
        if page.notices.len() >= n || Timestamp::now() > deadline {
            return page;
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// X1's third check (docs/testing.md, "Fault injection"), the notifier's own: `musterd`
/// killed with SIGKILL while it delivers, and started again on the same cursor file. Every
/// close made before and around the kill reaches the watcher's inbox, each exactly once:
/// the restart re-reads the overlap before its cursor, and the inbox writes nothing twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_notifier_delivers_every_notice_into_the_inbox_once() {
    let Some(server) = migrated().await else {
        return;
    };
    let app = api(&server.address(), &server).await;
    project(&app, "faults").await;
    post(
        &app,
        "/subscriptions",
        WATCHER,
        "watch",
        &json!({"project": "faults", "notices": ["closed"]}),
    )
    .await
    .expect(StatusCode::OK);

    let dir = tempfile::tempdir().unwrap();
    daemon_files(dir.path(), &server);
    let mut daemon = Daemon::start(dir.path(), "before.log").await;
    let mut closed = BTreeSet::new();
    for n in 0..5 {
        let task = task(&app, &format!("before-{n}")).await;
        close_unclaimed(&app, &task).await;
        closed.insert(task.id);
    }
    let page = until_inbox_holds(&app, 5).await;
    assert_eq!(page.notices.len(), 5, "delivered before the kill: {page:?}");
    // The batch window passes and the cursor is saved past them.
    let cursor = dir.path().join("notifier-cursor");
    let deadline = Timestamp::now() + SignedDuration::from_secs(20);
    while !cursor.exists() && Timestamp::now() < deadline {
        sleep(Duration::from_millis(100)).await;
    }
    let saved = fs::read_to_string(&cursor).unwrap();
    // More closes, and the kill at once: some may be written and not yet behind the cursor.
    for n in 0..5 {
        let task = task(&app, &format!("around-{n}")).await;
        close_unclaimed(&app, &task).await;
        closed.insert(task.id);
    }
    daemon.kill();

    let mut restarted = Daemon::start(dir.path(), "after.log").await;
    let page = until_inbox_holds(&app, 10).await;
    // Past the overlap's re-read, nothing more arrives.
    sleep(Duration::from_secs(3)).await;
    let page_after = inbox(&app).await;
    assert_eq!(page_after, page);
    let tasks: Vec<TaskId> = page
        .notices
        .iter()
        .map(|n| n.task.clone().unwrap())
        .collect();
    let once: BTreeSet<TaskId> = tasks.iter().cloned().collect();
    assert_eq!(
        tasks.len(),
        once.len(),
        "a notice was written twice: {tasks:?}"
    );
    assert_eq!(once, closed, "every close reached the inbox");
    let numbers: Vec<u64> = page.notices.iter().map(|n| n.number.get()).collect();
    assert!(numbers.windows(2).all(|w| w[0] < w[1]), "{numbers:?}");
    // The restart started from the saved cursor, not from the clock: no ready scan ran.
    let after_log = fs::read_to_string(dir.path().join("after.log")).unwrap();
    assert!(!after_log.contains("started with no cursor"), "{after_log}");
    assert!(!saved.trim().is_empty(), "expected nothing");
    assert!(restarted.child.try_wait().unwrap().is_none());
    restarted.kill();
}

/// The ADR 0004 promise for `rex` push, at least once: `musterd` killed after a notice is
/// written into the inbox and before it is pushed (the batch window is a minute, so the kill
/// lands between the two), and started again. The restart pushes the owed notice, once, with
/// the notice's number, and then owes nothing. It takes about
/// 8 seconds, so it runs in every `check`, not only in the nightly fault suite.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_between_the_write_and_the_push_repeats_the_push_at_the_restart() {
    let Some(server) = migrated_in_check().await else {
        return;
    };
    let app = api(&server.address(), &server).await;
    project(&app, "faults").await;
    post(
        &app,
        "/subscriptions",
        WATCHER,
        "watch",
        &json!({"project": "faults", "notices": ["closed"]}),
    )
    .await
    .expect(StatusCode::OK);
    post(&app, "/push", WATCHER, "push", &json!({"target": "rex"}))
        .await
        .expect(StatusCode::OK);

    let dir = tempfile::tempdir().unwrap();
    daemon_files(dir.path(), &server);
    let config = dir.path().join("musterd.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("notifier_batch = \"PT60S\"\n{text}")).unwrap();
    // A stand-in rex-agent, first on musterd's PATH, that logs what it is told.
    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let calls = dir.path().join("calls");
    muster_testkit::script::write_executable(
        &bin.join("rex-agent"),
        &format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"$2\" \"$3\" >> '{}'\n",
            calls.display()
        ),
    );
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let envs = [("PATH", path)];

    let mut daemon = Daemon::start_with(dir.path(), "before.log", &envs).await;
    let task = task(&app, "pushed-once").await;
    close_unclaimed(&app, &task).await;
    let page = until_inbox_holds(&app, 1).await;
    assert_eq!(page.notices.len(), 1, "written before the kill: {page:?}");
    let number = page.notices[0].number;
    assert!(!calls.exists(), "pushed before the kill");
    daemon.kill();

    let mut restarted = Daemon::start_with(dir.path(), "after.log", &envs).await;
    let want = format!("{WATCHER} [muster #{number}] {}: closed\n", task.id);
    let deadline = Timestamp::now() + SignedDuration::from_secs(20);
    while fs::read_to_string(&calls).unwrap_or_default() != want && Timestamp::now() < deadline {
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(fs::read_to_string(&calls).unwrap_or_default(), want);
    // Past the overlap's re-read, it isn't pushed again, and the inbox holds it once.
    sleep(Duration::from_secs(3)).await;
    assert_eq!(fs::read_to_string(&calls).unwrap(), want);
    assert_eq!(inbox(&app).await, page);
    // Nothing is owed any more.
    let reply = send(
        &app,
        Method::GET,
        "/doctor",
        WATCHER,
        "unused",
        Body::empty(),
    )
    .await;
    reply.expect(StatusCode::OK);
    let report: muster_api::DoctorReport = reply.decode();
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.check == muster_api::DoctorCheck::PendingPushes
                && c.detail == "0 pushes owed; none given up in the last 24 h"),
        "{report:?}"
    );
    assert!(restarted.child.try_wait().unwrap().is_none());
    restarted.kill();
}

/// Writes a password file as an install does: mode 600, so `read_password` accepts it.
fn write_secret(path: &std::path::Path, contents: impl AsRef<[u8]>) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(contents.as_ref()))
        .unwrap();
}
