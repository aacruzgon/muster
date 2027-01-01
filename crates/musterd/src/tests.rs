//! Tests of the server as a whole: the health checks, the layers and the bind, through
//! `tower::ServiceExt::oneshot` and, once, a real loopback socket.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, Response, StatusCode, header};
use clap::CommandFactory;
use http_body_util::BodyExt;
use muster_api::Problem;
use muster_core::{
    AgentId, ClaimToken, ExitCode, HistoryEntry, Lease, Link, Note, NoteKind, Project, ProjectKey,
    ProjectName, RepoMatch, SearchText, Subscription, Task, TaskId, Versionstamp,
};
use muster_store::{
    AgentReport, BlockRequest, ChangeSet, ClaimGranted, ClaimRequest, CloseRequest, DatabaseStatus,
    EditGuard, ExpiredLease, NewNote, NewTask, ReadyQuery, Renewed, Respond, SchemaVersion,
    SearchHit, ShowRequest, Store, StoreError, StoreResult, TaskFilter, TaskPatch, TaskSnapshot,
    WriteContext, Written,
};
use tower::ServiceExt;

use super::*;
use crate::auth::{FixedPeers, TokenHash, UserId};

/// How long a test waits for what ends at once when the code is right: the end of a hang, and
/// no measure of how soon it came.
const HANG: Duration = Duration::from_secs(60);

// ---- A store that answers `status` and nothing else ---------------------------------

/// What [`StatusOnly`]'s `status` does.
#[derive(Debug, Clone, Copy)]
enum StatusIs {
    /// Answers, with this schema version.
    Ready(u32),
    /// The database is down.
    Down,
    /// Never answers.
    Hangs,
    /// Answers, and an export sends a page of projects, then after a pause ends, or fails
    /// if `breaks`.
    Exports { breaks: bool },
}

/// A [`Store`] for the server's own tests: only `status` works, as `/readyz` needs. Every
/// other method fails as an unreachable database, and counts the call.
#[derive(Debug)]
struct StatusOnly {
    status: StatusIs,
    other_calls: AtomicUsize,
    /// The page size and text budget the last export asked for.
    export_asked: std::sync::Mutex<Option<(u32, u64)>>,
}

impl StatusOnly {
    fn new(status: StatusIs) -> Self {
        Self {
            status,
            other_calls: AtomicUsize::new(0),
            export_asked: std::sync::Mutex::new(None),
        }
    }

    fn other<T>(&self) -> StoreResult<T> {
        self.other_calls.fetch_add(1, Ordering::SeqCst);
        Err(StoreError::Unavailable("stub store".into()))
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "a stand-in for the Store trait, whose methods are all async"
)]
impl Store for StatusOnly {
    async fn status(&self) -> StoreResult<DatabaseStatus> {
        match self.status {
            StatusIs::Exports { .. } => Ok(DatabaseStatus {
                surrealdb_version: "4.0.1".into(),
                schema_version: SchemaVersion(1),
            }),
            StatusIs::Ready(version) => Ok(DatabaseStatus {
                surrealdb_version: "4.0.1".into(),
                schema_version: SchemaVersion(version),
            }),
            StatusIs::Down => Err(StoreError::Unavailable("connection refused".into())),
            StatusIs::Hangs => std::future::pending().await,
        }
    }
    async fn ready(&self, _: &ReadyQuery, _: Timestamp) -> StoreResult<Vec<Task>> {
        self.other()
    }
    async fn task(&self, _: &TaskId) -> StoreResult<Task> {
        self.other()
    }
    async fn tasks(&self, _: &TaskFilter) -> StoreResult<Vec<Task>> {
        self.other()
    }
    async fn search(
        &self,
        _: Option<&ProjectKey>,
        _: &SearchText,
        _: std::num::NonZeroU32,
    ) -> StoreResult<Vec<SearchHit>> {
        self.other()
    }
    async fn links(&self, _: &TaskId, _: std::num::NonZeroU32) -> StoreResult<Vec<Link>> {
        self.other()
    }
    async fn graph(
        &self,
        _: &TaskId,
        _: std::num::NonZeroU32,
    ) -> StoreResult<muster_store::DependencyGraph> {
        self.other()
    }
    async fn project_graph(
        &self,
        _: &muster_store::ProjectGraphQuery,
        _: Timestamp,
    ) -> StoreResult<muster_store::ProjectGraph> {
        self.other()
    }

    async fn notes(&self, _: &TaskId) -> StoreResult<Vec<Note>> {
        self.other()
    }
    async fn events(&self, _: &TaskId) -> StoreResult<Vec<HistoryEntry>> {
        self.other()
    }
    async fn show(&self, _: &TaskId, _: &ShowRequest) -> StoreResult<TaskSnapshot> {
        self.other()
    }
    fn export_scoped(
        &self,
        _: muster_store::ExportScope,
        page: std::num::NonZeroU32,
        bytes: std::num::NonZeroU64,
    ) -> muster_store::ExportPages {
        *self
            .export_asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((page.get(), bytes.get()));
        let StatusIs::Exports { breaks } = self.status else {
            return muster_store::ExportPages::ready(vec![self.other()]);
        };
        let (out, pages) = muster_store::ExportPages::channel();
        tokio::spawn(async move {
            let project = Project {
                key: "uwb".parse().unwrap(),
                name: ProjectName::new("UWB").unwrap(),
                repos: Vec::new(),
                next_number: muster_core::TaskNumber::FIRST,
                roadmap: None,
                created_at: "2026-12-13T10:00:00Z".parse().unwrap(),
            };
            let page = muster_store::ExportPage::Projects(vec![project; 40]);
            if !out.send(Ok(page)).await {
                return;
            }
            // The answer's head and first page leave before the next page is ready.
            tokio::time::sleep(Duration::from_millis(200)).await;
            if breaks {
                let _ = out
                    .send(Err(StoreError::Unavailable("a page failed".into())))
                    .await;
            }
        });
        pages
    }
    async fn archivable_events(
        &self,
        _: Timestamp,
        _: Option<&muster_core::TaskId>,
        _: std::num::NonZeroU32,
    ) -> StoreResult<muster_store::ArchivableEvents> {
        self.other()
    }
    async fn delete_archived_events(
        &self,
        _: Timestamp,
        _: &[muster_core::EventId],
    ) -> StoreResult<u64> {
        self.other()
    }
    async fn import(
        &self,
        _ctx: &WriteContext,
        _file: &muster_store::ImportFile,
        _respond: Respond<'_, muster_store::Imported>,
    ) -> StoreResult<Written<muster_store::Imported>> {
        self.other()
    }
    async fn create_task(
        &self,
        _: &WriteContext,
        _: NewTask,
        _: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.other()
    }
    async fn edit_task(
        &self,
        _: &WriteContext,
        _: &TaskId,
        _: TaskPatch,
        _: EditGuard,
        _: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.other()
    }
    async fn link(
        &self,
        _: &WriteContext,
        _: Link,
        _: Respond<'_, Link>,
    ) -> StoreResult<Written<Link>> {
        self.other()
    }
    async fn unlink(
        &self,
        _: &WriteContext,
        _: Link,
        _: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        self.other()
    }
    async fn claim(
        &self,
        _: &WriteContext,
        _: ClaimRequest,
        _: Respond<'_, ClaimGranted>,
    ) -> StoreResult<Written<ClaimGranted>> {
        self.other()
    }
    async fn renew(
        &self,
        _: &WriteContext,
        _: &TaskId,
        _: &ClaimToken,
        _: Lease,
        _: Respond<'_, Renewed>,
    ) -> StoreResult<Written<Renewed>> {
        self.other()
    }
    async fn release(
        &self,
        _: &WriteContext,
        _: &TaskId,
        _: &ClaimToken,
        _: Option<NewNote>,
        _: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.other()
    }
    async fn close(
        &self,
        _: &WriteContext,
        _: CloseRequest,
        _: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.other()
    }
    async fn block(
        &self,
        _: &WriteContext,
        _: BlockRequest,
        _: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.other()
    }
    async fn unblock(
        &self,
        _: &WriteContext,
        _: &TaskId,
        _: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.other()
    }
    async fn reopen(
        &self,
        _: &WriteContext,
        _: &TaskId,
        _: String,
        _: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.other()
    }
    async fn defer(
        &self,
        _: &WriteContext,
        _: &TaskId,
        _: Option<Timestamp>,
        _: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.other()
    }
    async fn add_note(
        &self,
        _: &WriteContext,
        _: &TaskId,
        _: NoteKind,
        _: String,
        _: Respond<'_, Note>,
    ) -> StoreResult<Written<Note>> {
        self.other()
    }
    async fn expire_leases(&self, _: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        self.other()
    }
    async fn expire_all(&self, _: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        self.other()
    }
    async fn changes_since(
        &self,
        _: Versionstamp,
        _: std::num::NonZeroU32,
    ) -> StoreResult<Vec<ChangeSet>> {
        self.other()
    }
    async fn deferrals_ended(&self, _: Timestamp, _: Timestamp) -> StoreResult<Vec<TaskId>> {
        self.other()
    }
    async fn projects(&self) -> StoreResult<Vec<Project>> {
        self.other()
    }
    async fn project(&self, _: &ProjectKey) -> StoreResult<Project> {
        self.other()
    }
    async fn project_for_repo(&self, _: &RepoMatch) -> StoreResult<Project> {
        self.other()
    }
    async fn create_project(
        &self,
        _: &WriteContext,
        _: ProjectKey,
        _: ProjectName,
        _: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        self.other()
    }
    async fn map_repo(
        &self,
        _: &WriteContext,
        _: &ProjectKey,
        _: RepoMatch,
        _: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        self.other()
    }
    async fn subscribe(
        &self,
        _: &WriteContext,
        _: Subscription,
        _: Respond<'_, Subscription>,
    ) -> StoreResult<Written<Subscription>> {
        self.other()
    }
    async fn extend_subscription(
        &self,
        _: &WriteContext,
        _: Option<&ProjectKey>,
        _: std::collections::BTreeSet<muster_core::NoticeKind>,
        _: Respond<'_, Subscription>,
    ) -> StoreResult<Written<Subscription>> {
        self.other()
    }
    async fn unsubscribe(
        &self,
        _: &WriteContext,
        _: &AgentId,
        _: Option<&ProjectKey>,
        _: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        self.other()
    }
    async fn subscriptions(&self, _: Timestamp) -> StoreResult<Vec<Subscription>> {
        self.other()
    }
    async fn write_notices(
        &self,
        _: Vec<muster_core::NewNotice>,
    ) -> StoreResult<Vec<muster_core::Notice>> {
        self.other()
    }
    async fn raise_notice_counter(&self, _: muster_core::NoticeNumber) -> StoreResult<()> {
        self.other()
    }
    async fn notice_counter(&self) -> StoreResult<muster_core::NoticeNumber> {
        self.other()
    }
    async fn inbox(&self, _: &muster_store::InboxQuery) -> StoreResult<muster_store::Inbox> {
        self.other()
    }
    async fn mark_inbox_read(
        &self,
        _: &WriteContext,
        _: muster_core::NoticeNumber,
        _: Respond<'_, muster_core::NoticeNumber>,
    ) -> StoreResult<Written<muster_core::NoticeNumber>> {
        self.other()
    }
    async fn set_push(
        &self,
        _: &WriteContext,
        _: Option<muster_core::PushTarget>,
        _: Respond<'_, Option<muster_core::PushTarget>>,
    ) -> StoreResult<Written<Option<muster_core::PushTarget>>> {
        self.other()
    }
    async fn set_push_if_unset(
        &self,
        _: &WriteContext,
        _: muster_core::PushTarget,
        _: Respond<'_, Option<muster_core::PushTarget>>,
    ) -> StoreResult<Written<Option<muster_core::PushTarget>>> {
        self.other()
    }
    async fn push_target(&self, _: &AgentId) -> StoreResult<Option<muster_core::PushTarget>> {
        self.other()
    }
    async fn purge_requests(&self, _: Timestamp) -> StoreResult<u64> {
        self.other()
    }
    async fn purge_notices(&self, _: Timestamp) -> StoreResult<u64> {
        self.other()
    }
    async fn owing_recipients(&self) -> StoreResult<Vec<muster_store::Owing>> {
        self.other()
    }
    async fn pending_pushes(
        &self,
        _: &AgentId,
        _: muster_core::NoticeNumber,
        _: core::num::NonZeroU32,
    ) -> StoreResult<Vec<muster_store::PendingPush>> {
        self.other()
    }
    async fn settle_pushes(
        &self,
        _: &AgentId,
        _: &[muster_core::NoticeNumber],
        _: muster_store::PushSettled,
    ) -> StoreResult<()> {
        self.other()
    }
    async fn push_backlog(&self, _: Timestamp) -> StoreResult<muster_store::PushBacklog> {
        self.other()
    }
    async fn purge_feed_copies(&self, _: Timestamp) -> StoreResult<u64> {
        self.other()
    }
    async fn retire_agents(&self, _: Timestamp) -> StoreResult<Vec<AgentId>> {
        self.other()
    }
    async fn agents(&self, _: muster_store::AgentScope) -> StoreResult<Vec<muster_core::Agent>> {
        self.other()
    }
    async fn touch_agent(&self, _: AgentReport<'_>, _: Timestamp) -> StoreResult<()> {
        self.other()
    }
    async fn record_machine_sample(
        &self,
        _: &WriteContext,
        _: muster_core::MachineReading,
        _: Respond<'_, muster_core::MachineSample>,
    ) -> StoreResult<Written<muster_core::MachineSample>> {
        self.other()
    }
    async fn machine_samples(&self, _: Timestamp) -> StoreResult<Vec<muster_core::MachineSample>> {
        self.other()
    }
    async fn purge_machine_samples(&self, _: Timestamp) -> StoreResult<u64> {
        self.other()
    }
}

// ---- A server under test ------------------------------------------------------------

const OWNER: UserId = UserId(1001);
const STRANGER: UserId = UserId(2002);

/// The PC, which the server runs on.
const PC: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 1);
const MAC: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);
/// A node shared into the tailnet that has picked an allowed name.
const SHARED: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 5);
/// An address the daemon doesn't know.
const UNKNOWN: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 200);

fn config() -> Config {
    Config::parse(
        r#"
bind = "100.64.0.1:7070"
allowed_peers = ["host-b", "host-a"]
machine_tokens = "/home/me/.local/state/musterd/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
"#,
        std::path::Path::new("musterd.toml"),
        None,
    )
    .unwrap()
}

fn tailnet() -> FixedPeers {
    FixedPeers::new()
        .with(IpAddr::V4(PC), "host-a", Some(OWNER))
        .with(IpAddr::V4(MAC), "host-b", Some(OWNER))
        .with(IpAddr::V4(SHARED), "host-b", Some(STRANGER))
}

fn tokens() -> MachineTokens {
    MachineTokens::new([
        ("mac".parse().unwrap(), TokenHash::of("mac-token")),
        ("debian".parse().unwrap(), TokenHash::of("debian-token")),
    ])
}

struct Harness {
    app: Router,
    state: AppState<StatusOnly>,
}

fn harness(status: StatusIs) -> Harness {
    let store = Arc::new(StatusOnly::new(status));
    let config = config();
    let auth = Arc::new(Auth::for_config(tailnet(), &config, Arc::new(tokens())));
    let state = AppState::new(store, config);
    Harness {
        app: router(state.clone(), auth),
        state,
    }
}

/// A request from `peer`, with the headers given.
fn request(peer: Ipv4Addr, path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder().uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::empty()).unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(IpAddr::V4(peer), 40000)));
    request
}

const MAC_TOKEN: (&str, &str) = ("authorization", "Bearer mac-token");

async fn problem_of(response: Response<Body>) -> (StatusCode, axum::http::HeaderMap, Problem) {
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let problem = serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("not a problem ({e}): {}", String::from_utf8_lossy(&bytes)));
    (parts.status, parts.headers, problem)
}

// ---- The command line ---------------------------------------------------------------

#[test]
fn the_command_surface_is_declared_and_parses() {
    Cli::command().debug_assert();
    for args in [
        &["musterd", "serve"][..],
        &["musterd", "--config", "x.toml", "serve"],
        &["musterd", "admin", "migrate"],
        &["musterd", "admin", "verify", "--manifest", "m.json"],
        &["musterd", "admin", "expire-all", "--direct"],
        &[
            "musterd",
            "admin",
            "restore-test",
            "x.surql",
            "--manifest",
            "m.json",
        ],
        &["musterd", "admin", "define-users"],
        &["musterd", "admin", "token", "rotate", "mac"],
    ] {
        Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
    }
    assert!(Cli::try_parse_from(["musterd", "admin", "token", "rotate", "Mac Book"]).is_err());
    assert!(Cli::try_parse_from(["musterd"]).is_err());
    let cli = Cli::try_parse_from(["musterd", "serve"]).unwrap();
    assert_eq!(
        cli.config,
        std::path::Path::new("~/.config/muster/musterd.toml")
    );
}

#[test]
fn admin_commands_dispatch_into_the_admin_module() {
    let config = "/nonexistent/musterd.toml";
    let args = [
        "musterd",
        "--config",
        config,
        "admin",
        "verify",
        "--manifest",
        "m.json",
    ];
    let cli = Cli::try_parse_from(args).unwrap();
    let Command::Admin(command) = cli.command else {
        panic!("not an admin command");
    };
    // The command reached the admin module, which reads the configuration first. Its
    // surroundings are empty, not this process's (GitHub #181).
    let env = admin::Env::from_vars(|_| None);
    let err = admin::run_in(&env, &command, &cli.config).unwrap_err();
    assert!(format!("{err:#}").contains(config), "{err:#}");
}

// ---- The health checks --------------------------------------------------------------

#[tokio::test]
async fn healthz_is_open_to_an_allowed_peer_without_a_token() {
    let h = harness(StatusIs::Down);
    // Even with the database down: `/healthz` says only that the process runs.
    let response = h.app.oneshot(request(MAC, "/healthz", &[])).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"ok");
}

#[tokio::test]
async fn health_checks_refuse_query_parameters() {
    let h = harness(StatusIs::Down);
    for path in ["/healthz?bogus=1", "/readyz?bogus=1"] {
        let response = h
            .app
            .clone()
            .oneshot(request(MAC, path, &[]))
            .await
            .unwrap();
        let (status, _, problem) = problem_of(response).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert_eq!(problem.detail(), "unknown query parameter bogus", "{path}");
    }
}

#[tokio::test]
async fn readyz_is_200_when_the_database_answers_and_says_what_it_read() {
    let h = harness(StatusIs::Ready(7));
    assert_eq!(h.state.vitals().schema_version(), None);
    let response = h
        .app
        .clone()
        .oneshot(request(MAC, "/readyz", &[]))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["muster-schema-version"], "7");
    let body: serde_json::Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"status": "ready", "surrealdb_version": "4.0.1", "schema_version": 7})
    );
    assert_eq!(h.state.vitals().schema_version(), Some(SchemaVersion(7)));
}

#[tokio::test]
async fn readyz_fails_as_unreachable_when_the_database_is_down() {
    let h = harness(StatusIs::Down);
    let response = h.app.oneshot(request(MAC, "/readyz", &[])).await.unwrap();
    let (status, headers, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[header::CONTENT_TYPE], "application/problem+json");
    assert_eq!(problem.code(), ExitCode::Unreachable);
    // The schema version is unknown until a read succeeds, so its header is absent.
    assert!(headers.get("muster-schema-version").is_none());
}

/// On tokio's clock, which stands still but for the wait itself.
#[tokio::test(start_paused = true)]
async fn readyz_fails_when_the_database_doesnt_answer_within_500_ms() {
    let h = harness(StatusIs::Hangs);
    let started = tokio::time::Instant::now();
    let response = h.app.oneshot(request(MAC, "/readyz", &[])).await.unwrap();
    let waited = started.elapsed();
    let (status, _, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem.code(), ExitCode::Unreachable);
    assert!(waited >= READYZ_TIMEOUT, "answered after {waited:?}");
    let late = READYZ_TIMEOUT + Duration::from_millis(100);
    assert!(waited < late, "answered after {waited:?}");
}

#[tokio::test]
async fn startup_holds_readiness_and_writes_before_the_guard_is_polled() {
    let h = harness(StatusIs::Ready(1));
    // Complete precisely the preparation that serve_with_store awaits before polling any
    // background future or binding a listener. The reaper hasn't been polled at all.
    prepare_to_serve(&h.state).await;
    let response = h
        .app
        .clone()
        .oneshot(request(MAC, "/readyz", &[]))
        .await
        .unwrap();
    let (status, _, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem.code(), ExitCode::Busy);
    let mut write = request(
        MAC,
        "/v1/projects",
        &[
            ("authorization", "Bearer mac-token"),
            ("muster-agent", "mac:worker"),
            ("idempotency-key", "\"startup-project\""),
            ("content-type", "application/json"),
        ],
    );
    *write.method_mut() = axum::http::Method::POST;
    *write.body_mut() = Body::from(r#"{"key":"test","name":"Test"}"#);
    let response = h.app.oneshot(write).await.unwrap();
    let (status, _, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem.code(), ExitCode::Busy);
    assert_eq!(h.state.store().other_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn readyz_fails_while_the_clock_is_behind_the_change_feed() {
    let h = harness(StatusIs::Ready(1));
    h.state.vitals().set_clock(ClockState::BehindFeed);
    let response = h
        .app
        .clone()
        .oneshot(request(MAC, "/readyz", &[]))
        .await
        .unwrap();
    let (status, headers, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem.code(), ExitCode::Busy);
    assert_eq!(headers[header::RETRY_AFTER], "1");
    // The guard released: ready again.
    h.state.vitals().set_clock(ClockState::InStep);
    let response = h.app.oneshot(request(MAC, "/readyz", &[])).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_health_checks_never_reach_the_store_but_readyz() {
    let h = harness(StatusIs::Ready(1));
    let store = Arc::clone(&h.state.store);
    h.app
        .clone()
        .oneshot(request(MAC, "/healthz", &[]))
        .await
        .unwrap();
    h.app.oneshot(request(MAC, "/readyz", &[])).await.unwrap();
    assert_eq!(store.other_calls.load(Ordering::SeqCst), 0);
}

// ---- The peer check, on every request -----------------------------------------------

#[tokio::test]
async fn a_refused_peer_gets_exit_8_even_on_the_health_checks() {
    let h = harness(StatusIs::Ready(1));
    for (peer, why) in [
        (SHARED, "an allowed name on someone else's node"),
        (UNKNOWN, "an address the daemon doesn't know"),
    ] {
        for path in ["/healthz", "/readyz", "/v1/ready", "/nowhere"] {
            let response = h
                .app
                .clone()
                .oneshot(request(peer, path, &[MAC_TOKEN]))
                .await
                .unwrap();
            let (status, headers, problem) = problem_of(response).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{why}: {path}");
            assert_eq!(problem.code(), ExitCode::Unauthorized, "{why}: {path}");
            assert_eq!(headers[header::WWW_AUTHENTICATE], "Bearer");
        }
    }
}

#[tokio::test]
async fn a_daemon_that_cant_be_asked_is_exit_6_not_a_pass() {
    let store = Arc::new(StatusOnly::new(StatusIs::Ready(1)));
    let config = config();
    let broken = FixedPeers::new()
        .with(IpAddr::V4(PC), "host-a", Some(OWNER))
        .failing(IpAddr::V4(MAC));
    let auth = Arc::new(Auth::for_config(broken, &config, Arc::new(tokens())));
    let app = router(AppState::new(store, config), auth);
    let response = app.oneshot(request(MAC, "/healthz", &[])).await.unwrap();
    let (status, _, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem.code(), ExitCode::Unreachable);
}

#[tokio::test]
async fn a_request_without_a_peer_address_is_refused() {
    let h = harness(StatusIs::Ready(1));
    let bare = Request::builder()
        .uri("/healthz")
        .body(Body::empty())
        .unwrap();
    let (status, _, problem) = problem_of(h.app.oneshot(bare).await.unwrap()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(problem.code(), ExitCode::Unauthorized);
}

// ---- The machine token and the agent ------------------------------------------------

#[tokio::test]
async fn everything_but_the_health_checks_needs_a_machine_token() {
    let h = harness(StatusIs::Ready(1));
    // An unknown path with no token is 401, not 404: the route table isn't shown to anyone
    // without a token.
    for headers in [
        vec![],
        vec![("authorization", "Bearer wrong")],
        vec![("authorization", "Basic bWFjOg==")],
    ] {
        for path in ["/v1/ready", "/metrics", "/nowhere"] {
            let response = h
                .app
                .clone()
                .oneshot(request(MAC, path, &headers))
                .await
                .unwrap();
            let (status, _, problem) = problem_of(response).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} {headers:?}");
            assert_eq!(problem.code(), ExitCode::Unauthorized);
        }
    }
}

#[tokio::test]
async fn a_valid_token_reaches_the_router_whose_unknown_paths_are_problems() {
    let h = harness(StatusIs::Ready(1));
    // An unknown path needs a token but no agent.
    let response = h
        .app
        .clone()
        .oneshot(request(MAC, "/nowhere", &[MAC_TOKEN]))
        .await
        .unwrap();
    let (status, headers, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(problem.code(), ExitCode::NotFound);
    assert_eq!(headers[header::CONTENT_TYPE], "application/problem+json");

    // The wrong method on a known path is a problem too, not axum's empty 405.
    let mut post = request(MAC, "/healthz", &[]);
    *post.method_mut() = axum::http::Method::POST;
    let (status, _, problem) = problem_of(h.app.oneshot(post).await.unwrap()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem.code(), ExitCode::BadInput);
}

#[tokio::test]
async fn a_v1_request_names_its_agent_and_the_agents_machine_must_be_the_tokens() {
    let h = harness(StatusIs::Ready(1));
    // No agent: bad input (exit 1), after the token passed.
    let response = h
        .app
        .clone()
        .oneshot(request(MAC, "/v1/ready", &[MAC_TOKEN]))
        .await
        .unwrap();
    let (status, _, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(problem.code(), ExitCode::BadInput);

    // An agent on the other machine: not authorized (exit 8).
    let response = h
        .app
        .clone()
        .oneshot(request(
            MAC,
            "/v1/ready",
            &[MAC_TOKEN, ("muster-agent", "debian:w1")],
        ))
        .await
        .unwrap();
    let (status, _, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(problem.code(), ExitCode::Unauthorized);

    // The right machine passes authentication and reaches D2's `ready` handler, which asks
    // the store, and this test's store is down.
    let response = h
        .app
        .oneshot(request(
            MAC,
            "/v1/ready",
            &[MAC_TOKEN, ("muster-agent", "mac:w-build-3")],
        ))
        .await
        .unwrap();
    let (status, _, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem.code(), ExitCode::Unreachable);
}

#[tokio::test]
async fn a_rotated_token_works_at_once_and_the_old_one_stops() {
    let store = Arc::new(StatusOnly::new(StatusIs::Ready(1)));
    let config = config();
    let auth = Arc::new(Auth::for_config(tailnet(), &config, Arc::new(tokens())));
    let app = router(AppState::new(store, config), Arc::clone(&auth));
    let call = |token: &'static str| {
        let app = app.clone();
        async move {
            let bearer = format!("Bearer {token}");
            app.oneshot(request(MAC, "/metrics", &[("authorization", &bearer)]))
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(call("mac-token").await, StatusCode::OK);
    auth.tokens()
        .replace("mac".parse().unwrap(), TokenHash::of("new-token"));
    assert_eq!(call("mac-token").await, StatusCode::UNAUTHORIZED);
    assert_eq!(call("new-token").await, StatusCode::OK);
}

// ---- Headers ------------------------------------------------------------------------

#[tokio::test]
async fn every_response_carries_the_version_headers_and_a_request_id() {
    let h = harness(StatusIs::Ready(3));
    h.app
        .clone()
        .oneshot(request(MAC, "/readyz", &[]))
        .await
        .unwrap();
    for (peer, path, headers) in [
        (MAC, "/healthz", vec![]),
        (MAC, "/readyz", vec![]),
        (MAC, "/nowhere", vec![MAC_TOKEN]),
        (MAC, "/nowhere", vec![]),
        (UNKNOWN, "/healthz", vec![]),
    ] {
        let response = h
            .app
            .clone()
            .oneshot(request(peer, path, &headers))
            .await
            .unwrap();
        let headers = response.headers();
        assert_eq!(headers["muster-api-version"], "1", "{path}");
        assert_eq!(headers["muster-min-cli-version"], MIN_CLI_VERSION, "{path}");
        assert_eq!(headers["muster-schema-version"], "3", "{path}");
        let id = headers["x-request-id"].to_str().unwrap();
        assert_eq!(id.len(), 16, "{path}");
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}

#[tokio::test]
async fn a_request_id_from_the_client_is_kept_and_echoed() {
    let h = harness(StatusIs::Ready(1));
    let response = h
        .app
        .oneshot(request(MAC, "/healthz", &[("x-request-id", "abc-123")]))
        .await
        .unwrap();
    assert_eq!(response.headers()["x-request-id"], "abc-123");
}

#[test]
fn the_api_version_header_is_the_contracts() {
    assert_eq!(API_VERSION.to_string(), "1");
    assert_eq!(HEADER_API_VERSION, "Muster-API-Version");
    assert_eq!(HEADER_SCHEMA_VERSION, "Muster-Schema-Version");
    assert_eq!(HEADER_MIN_CLI_VERSION, "Muster-Min-CLI-Version");
}

// ---- The state ----------------------------------------------------------------------

#[test]
fn the_clock_is_replaceable_and_the_vitals_start_in_step() {
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Down)), config());
    assert_eq!(state.vitals().clock(), ClockState::InStep);
    assert_eq!(state.vitals().schema_version(), None);
    let fixed: Timestamp = "2026-11-24T12:00:00Z".parse().unwrap();
    let state = state.with_clock(Arc::new(move || fixed));
    assert_eq!(state.now(), fixed);
    assert_eq!(state.config().database_user, "musterd");
    // A clone shares the vitals.
    let copy = state.clone();
    copy.vitals().set_schema_version(SchemaVersion(2));
    assert_eq!(state.vitals().schema_version(), Some(SchemaVersion(2)));
}

// ---- The background tasks -----------------------------------------------------------

#[test]
fn a_background_task_that_ends_stops_the_server_with_a_reason() {
    // Returning at all is wrong for a task that runs as long as the server: an `Ok` is
    // still an error, naming the task.
    let err = stopped("the reaper", Ok(()));
    assert_eq!(err.to_string(), "the reaper stopped while the server ran");
    // A failure keeps its cause beneath the task's name.
    let err = stopped(
        "the notifier",
        Err(anyhow::anyhow!("cursor file unreadable")),
    );
    assert_eq!(err.to_string(), "the notifier failed");
    assert_eq!(
        err.chain().nth(1).map(ToString::to_string).as_deref(),
        Some("cursor file unreadable")
    );
}

#[tokio::test]
async fn the_background_task_stubs_wait_until_the_server_stops() {
    let runtime = tempfile::tempdir().unwrap();
    let env = admin::Env::from_vars(|name| {
        (name == "XDG_RUNTIME_DIR").then(|| runtime.path().as_os_str().to_owned())
    });
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Down)), config());
    let tokens = Arc::new(tokens());
    let wait = Duration::from_millis(50);
    assert!(
        tokio::time::timeout(wait, admin::serve_socket_in(&env, state.clone(), tokens))
            .await
            .is_err()
    );
    // None touched the store.
    assert_eq!(state.store().other_calls.load(Ordering::SeqCst), 0);
    // The notifier (R4) is built: with the store down it keeps trying, and never returns.
    let cursor = tempfile::tempdir().unwrap();
    state
        .notices()
        .set_cursor_path(cursor.path().join("notifier-cursor"));
    assert!(
        tokio::time::timeout(wait, notifier::run(state.clone()))
            .await
            .is_err()
    );
    assert!(!cursor.path().join("notifier-cursor").exists());
    // The reaper and the cleanup (D3) are built: they read the store, and keep running
    // while it is down. The guard's reading failed, so writes stay refused.
    assert!(
        tokio::time::timeout(wait, reaper::run(state.clone()))
            .await
            .is_err()
    );
    assert!(state.store().other_calls.load(Ordering::SeqCst) > 0);
    assert_eq!(state.vitals().clock(), ClockState::BehindFeed);
    assert!(
        tokio::time::timeout(wait, cleanup::run(state.clone()))
            .await
            .is_err()
    );
}

// ---- The bind -----------------------------------------------------------------------

fn loopback(port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
}

const FAST: Backoff = Backoff {
    first: Duration::from_millis(5),
    max: Duration::from_millis(20),
};

#[tokio::test]
async fn an_address_outside_the_tailnet_is_refused_before_any_socket_is_made() {
    let calls = AtomicUsize::new(0);
    for addr in ["0.0.0.0:7070", "192.168.1.20:7070", "1.2.3.4:7070"] {
        let addr: SocketAddrV4 = addr.parse().unwrap();
        let err = bind_with(addr, Retry::Never, FAST, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("must not be called"))
        })
        .await
        .unwrap_err();
        assert!(
            matches!(err, BindError::Address(BindAddressError(ip)) if ip == *addr.ip()),
            "{err:?}"
        );
        // The public entry point refuses it too.
        let err = bind_listener(addr, Retry::Never, FAST).await.unwrap_err();
        assert!(matches!(err, BindError::Address(_)), "{err:?}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_loopback_address_binds_and_listens() {
    let listener = bind_listener(loopback(0), Retry::for_platform(), FAST)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    // It really listens: a connection is accepted.
    let (client, accepted) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
    client.unwrap();
    accepted.unwrap();
}

#[tokio::test]
async fn an_address_in_use_is_fatal_and_is_never_retried_or_moved() {
    let first = bind_listener(loopback(0), Retry::OnAddressNotAvailable, FAST)
        .await
        .unwrap();
    let taken = first.local_addr().unwrap().port();
    let attempts = AtomicUsize::new(0);
    let err = bind_with(
        loopback(taken),
        Retry::OnAddressNotAvailable,
        FAST,
        |addr| {
            attempts.fetch_add(1, Ordering::SeqCst);
            bind_once(addr)
        },
    )
    .await
    .unwrap_err();
    let BindError::Io { addr, source } = err else {
        panic!("{err:?}");
    };
    assert_eq!(addr, loopback(taken));
    assert_eq!(source.kind(), io::ErrorKind::AddrInUse);
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "EADDRINUSE must not be retried"
    );
}

#[tokio::test]
async fn an_unavailable_address_is_retried_with_backoff_then_binds() {
    let attempts = AtomicUsize::new(0);
    let started = std::time::Instant::now();
    let listener = bind_with(loopback(0), Retry::OnAddressNotAvailable, FAST, |addr| {
        if attempts.fetch_add(1, Ordering::SeqCst) < 3 {
            // What macOS says before Tailscale has brought the address up: errno 49.
            Err(io::Error::from(io::ErrorKind::AddrNotAvailable))
        } else {
            bind_once(addr)
        }
    })
    .await
    .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
    assert!(listener.local_addr().is_ok());
    // Waits of 5, 10 and 20 ms: the backoff doubled.
    assert!(
        started.elapsed() >= Duration::from_millis(35),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn other_errors_stop_the_retrying_at_once() {
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::AddrInUse,
        io::ErrorKind::ConnectionRefused,
    ] {
        let attempts = AtomicUsize::new(0);
        let err = bind_with(loopback(0), Retry::OnAddressNotAvailable, FAST, |_| {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::from(kind))
        })
        .await
        .unwrap_err();
        assert!(
            matches!(&err, BindError::Io { source, .. } if source.kind() == kind),
            "{err:?}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "{kind:?}");
    }
}

#[tokio::test]
async fn without_retry_an_unavailable_address_fails_at_once() {
    let attempts = AtomicUsize::new(0);
    let err = bind_with(loopback(0), Retry::Never, FAST, |_| {
        attempts.fetch_add(1, Ordering::SeqCst);
        Err(io::Error::from(io::ErrorKind::AddrNotAvailable))
    })
    .await
    .unwrap_err();
    assert!(
        matches!(&err, BindError::Io { source, .. } if source.kind() == io::ErrorKind::AddrNotAvailable)
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[test]
fn the_backoff_doubles_from_1_second_to_10() {
    assert_eq!(Backoff::DEFAULT.first, Duration::from_secs(1));
    assert_eq!(Backoff::DEFAULT.max, Duration::from_secs(10));
    let mut wait = Backoff::DEFAULT.first;
    let mut seen = vec![wait.as_secs()];
    for _ in 0..5 {
        wait = wait.saturating_mul(2).min(Backoff::DEFAULT.max);
        seen.push(wait.as_secs());
    }
    assert_eq!(seen, [1, 2, 4, 8, 10, 10]);
}

/// Linux binds an address that no interface holds, because of `IP_FREEBIND`, and the
/// listener accepts once the address exists (spike P0.9). 100.127.255.254 is on no
/// interface of the machine the spike ran on.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_binds_an_address_that_is_not_up_yet() {
    assert_eq!(Retry::for_platform(), Retry::Never);
    let absent = SocketAddrV4::new(Ipv4Addr::new(100, 127, 255, 254), 0);
    let listener = bind_listener(absent, Retry::Never, FAST).await.unwrap();
    assert_eq!(
        listener.local_addr().unwrap().ip(),
        IpAddr::V4(*absent.ip())
    );
}

/// macOS has no `IP_FREEBIND`: the same bind fails with `EADDRNOTAVAIL`, which is why
/// `musterd` retries there.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_cannot_bind_an_address_that_is_not_up_and_retries() {
    assert_eq!(Retry::for_platform(), Retry::OnAddressNotAvailable);
    let absent = SocketAddrV4::new(Ipv4Addr::new(100, 127, 255, 254), 0);
    let err = bind_once(absent).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AddrNotAvailable);
    // With no retry it surfaces as a bind error naming the address.
    let err = bind_listener(absent, Retry::Never, FAST).await.unwrap_err();
    assert!(
        matches!(&err, BindError::Io { addr, .. } if *addr == absent),
        "{err:?}"
    );
}

// ---- Serving on a real socket -------------------------------------------------------

/// One GET over a TCP connection, with hyper's client.
async fn get(addr: SocketAddr, path: &str) -> (StatusCode, String) {
    get_on_stream(
        tokio::net::TcpStream::connect(addr).await.unwrap(),
        path,
        &[],
    )
    .await
}

async fn get_on_stream(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    path: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, String) {
    use hyper_util::rt::TokioIo;

    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = hyper::Request::builder()
        .uri(path)
        .header(hyper::header::HOST, "musterd");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn serve_hands_the_connections_peer_address_to_the_peer_check_and_stops_on_shutdown() {
    let listener = bind_listener(loopback(0), Retry::Never, FAST)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let SocketAddr::V4(own) = addr else {
        panic!("not v4")
    };
    let config = config();
    // The test's client connects from 127.0.0.1, which the fake daemon knows as an
    // allowed node of the owner's.
    let peers = FixedPeers::new().with(IpAddr::V4(Ipv4Addr::LOCALHOST), "host-a", Some(OWNER));
    let auth = Arc::new(Auth::new(
        peers,
        &["host-a".to_owned()],
        own,
        Arc::new(tokens()),
    ));
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Ready(1))), config);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, state, auth, async move {
        let _ = stopped.await;
    }));

    let (status, body) = get(addr, "/healthz").await;
    assert_eq!((status, body.as_str()), (StatusCode::OK, "ok"));
    let (status, body) = get(addr, "/readyz").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = get(addr, "/v1/ready").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    stop.send(()).unwrap();
    tokio::time::timeout(HANG, server)
        .await
        .expect("the server stops on shutdown")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn over_a_real_socket_a_peer_the_daemon_doesnt_know_is_refused() {
    let listener = bind_listener(loopback(0), Retry::Never, FAST)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let SocketAddr::V4(own) = addr else {
        panic!("not v4")
    };
    let config = config();
    // The daemon knows neither the client's address, 127.0.0.1, nor (the same address here)
    // the server's; the client's is asked first, so the answer is the client's refusal.
    let peers = FixedPeers::new().with(
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
        "host-a",
        Some(OWNER),
    );
    let auth = Arc::new(Auth::new(
        peers,
        &["host-a".to_owned()],
        own,
        Arc::new(tokens()),
    ));
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Ready(1))), config);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, state, auth, async move {
        let _ = stopped.await;
    }));
    let (status, body) = get(addr, "/healthz").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let problem: Problem = serde_json::from_str(&body).unwrap();
    assert_eq!(problem.code(), ExitCode::Unauthorized);
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

/// An open `GET /v1/stream` doesn't hold up a stop: the stream ends and the server exits at
/// once rather than wait on it until systemd's stop timeout kills it (GitHub #216).
#[tokio::test]
async fn an_open_stream_ends_when_the_server_stops() {
    use hyper_util::rt::TokioIo;

    let listener = bind_listener(loopback(0), Retry::Never, FAST)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let config = peer_check_config(&format!("peer_check = \"token\"\nbind = \"{addr}\""));
    let auth = Arc::new(Auth::for_config(
        FixedPeers::new(),
        &config,
        Arc::new(tokens()),
    ));
    // The store fails every read of the feed, so the stream sends nothing and never ends on
    // its own: it logs the failure and reads again.
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Ready(1))), config);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, state, auth, async move {
        let _ = stopped.await;
    }));

    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = hyper::Request::builder()
        .uri("/v1/stream")
        .header(hyper::header::HOST, "musterd");
    for (name, value) in AUTH_HEADERS {
        request = request.header(name, value);
    }
    let request = request
        .body(http_body_util::Empty::<hyper::body::Bytes>::new())
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = tokio::spawn(response.into_body().collect());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !body.is_finished(),
        "the stream stays open while the server runs"
    );

    stop.send(()).unwrap();
    tokio::time::timeout(HANG, server)
        .await
        .expect("the server stops with a stream open")
        .unwrap()
        .unwrap();
    tokio::time::timeout(HANG, body)
        .await
        .expect("the stream ends when the server stops")
        .unwrap()
        .expect("the stream ends cleanly, not cut off");
}

fn peer_check_config(listeners: &str) -> Config {
    Config::parse(
        &format!(
            "{listeners}\ndatabase_url = \"ws://127.0.0.1:8000\"\ndatabase_user = \"musterd\""
        ),
        std::path::Path::new("musterd.toml"),
        Some(std::path::Path::new("/home/me")),
    )
    .unwrap()
}

const AUTH_HEADERS: [(&str, &str); 2] = [
    ("authorization", "Bearer mac-token"),
    (muster_api::HEADER_AGENT, "mac:human"),
];

#[tokio::test]
async fn peer_check_local_and_token_require_a_token_over_loopback() {
    for mode in ["local", "token"] {
        let listener = bind_listener(loopback(0), Retry::Never, FAST)
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let config = peer_check_config(&format!("peer_check = \"{mode}\"\nbind = \"{addr}\""));
        // WhoIs would fail for loopback if the middleware asked it.
        let peers = FixedPeers::new().failing(Ipv4Addr::LOCALHOST.into());
        let auth = Arc::new(Auth::for_config(peers, &config, Arc::new(tokens())));
        let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Ready(1))), config);
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, state, auth, async move {
            let _ = stopped.await;
        }));

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (status, body) = get_on_stream(stream, "/v1/status", &AUTH_HEADERS).await;
        assert_eq!(status, StatusCode::OK, "{mode}: {body}");

        let (status, body) = get(addr, "/v1/status").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{mode}: {body}");
        let problem: Problem = serde_json::from_str(&body).unwrap();
        assert_eq!(problem.code(), ExitCode::Unauthorized);
        assert_eq!(get(addr, "/healthz").await.0, StatusCode::OK);

        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }
}

/// Serves `state` with [`serve_api`] until the sender is used, and waits until it listens:
/// the TCP address it got, for a `bind` that asks for port 0.
async fn served_api<S: Store + 'static, W: WhoIs + 'static>(
    state: AppState<S>,
    auth: Arc<Auth<W>>,
) -> (
    SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (bound, listening) = tokio::sync::oneshot::channel();
    let told = move |addr| {
        let _ = bound.send(addr);
    };
    let server = tokio::spawn(serve_api(state, auth, told, async move {
        let _ = stopped.await;
    }));
    let listening = tokio::time::timeout(HANG, listening)
        .await
        .expect("the server binds its address");
    match listening {
        Ok(addr) => (addr, stop, server),
        Err(_) => panic!("the server ended before it listened: {:?}", server.await),
    }
}

#[tokio::test]
async fn peer_check_tailscale_serve_api_hands_the_peer_address_to_whois() {
    let config = peer_check_config("bind = \"127.0.0.1:0\"\nallowed_peers = [\"host-a\"]");
    // Only a peer address from the connection lets WhoIs name the caller; without one
    // tailscale mode refuses every request, as it always has.
    let peers = FixedPeers::new().with(IpAddr::V4(Ipv4Addr::LOCALHOST), "host-a", Some(OWNER));
    let auth = Arc::new(Auth::for_config(peers, &config, Arc::new(tokens())));
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Ready(1))), config);
    let (addr, stop, server) = served_api(state, auth).await;
    // FORCING, to be reverted.
    assert_eq!(
        comes_for(addr).map(drop).map_err(|e| e.kind()),
        Err(io::ErrorKind::AddrInUse)
    );

    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (status, body) = get_on_stream(stream, "/v1/status", &AUTH_HEADERS).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = get(addr, "/v1/status").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn peer_check_local_replaces_a_stale_socket_and_requires_a_token() {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let directory = temp.path().join("api");
    let socket = directory.join("http.sock");

    // Leave a socket inode with no listener behind. Another test in this process may be
    // starting a child, which holds a copy of the listener until it runs its program.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let refused = tokio::time::timeout(HANG, async {
        loop {
            match std::os::unix::net::UnixStream::connect(&socket) {
                Ok(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(error) => break error,
            }
        }
    })
    .await
    .expect("the dropped listener is gone");
    assert_eq!(refused.kind(), io::ErrorKind::ConnectionRefused);

    let config = peer_check_config(&format!(
        "peer_check = \"local\"\nsocket = \"{}\"",
        socket.display()
    ));
    let auth = Arc::new(Auth::for_config(
        FixedPeers::new(),
        &config,
        Arc::new(tokens()),
    ));
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Ready(1))), config);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve_api(state, auth, |_| (), async move {
        let _ = stopped.await;
    }));

    let stream = tokio::time::timeout(HANG, async {
        loop {
            if let Ok(stream) = tokio::net::UnixStream::connect(&socket).await {
                break stream;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the server replaces the stale socket");
    let (status, body) = get_on_stream(stream, "/v1/status", &AUTH_HEADERS).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
    let (status, body) = get_on_stream(stream, "/v1/status", &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let problem: Problem = serde_json::from_str(&body).unwrap();
    assert_eq!(problem.code(), ExitCode::Unauthorized);
    assert_eq!(
        std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777,
        0o600
    );

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    assert!(!socket.exists());
}

// ---- Password files -----------------------------------------------------------------

/// Writes a password file as an install does: mode 600, so [`read_password`] accepts it.
pub(crate) fn write_secret(path: &std::path::Path, contents: impl AsRef<[u8]>) {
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

fn read_password_text(bytes: &[u8]) -> Result<Secret, PasswordFileError> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PASSWORD_CREDENTIAL);
    write_secret(&path, bytes);
    read_password(&path)
}

#[test]
fn read_password_refuses_a_file_group_or_others_may_read_and_says_how_to_fix_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(PASSWORD_CREDENTIAL);
    write_secret(&path, "s3cret\n");
    // 0600 and 0400 (systemd's LoadCredential= copy) are private.
    for mode in [0o600, 0o400] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(read_password(&path).unwrap().expose(), "s3cret", "{mode:o}");
    }
    for mode in [
        0o644, 0o640, 0o604, 0o620, 0o602, 0o610, 0o601, 0o660, 0o666,
    ] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let error = read_password(&path).unwrap_err();
        assert!(
            matches!(&error, PasswordFileError::Exposed { mode: m, .. } if *m == mode),
            "{mode:o}: {error:?}"
        );
        let shown = error.to_string();
        assert!(shown.contains(&format!("{mode:04o}")), "{shown}");
        assert!(
            shown.contains(&format!("chmod 600 {}", path.display())),
            "{shown}"
        );
        assert!(!shown.contains("s3cret"), "{shown}");
    }
}

#[test]
fn a_password_file_must_be_the_reader_s_or_root_s_unless_root_reads_it() {
    let path = std::path::Path::new("/home/me/.config/muster/admin.pass");
    // The reader's own file, and root's (/etc/muster/root.pass read by its owner).
    assert!(check_password_file(path, 0o100_600, 1000, 1000).is_ok());
    assert!(check_password_file(path, 0o100_600, 0, 1000).is_ok());
    assert!(check_password_file(path, 0o100_600, 0, 0).is_ok());
    // Root reads the user's files: `sudo musterd admin define-users`.
    assert!(check_password_file(path, 0o100_600, 1000, 0).is_ok());
    // Another user's file: that user may read or change it.
    let error = check_password_file(path, 0o100_600, 1001, 1000).unwrap_err();
    assert!(
        matches!(
            error,
            PasswordFileError::Owner {
                owner: 1001,
                user: 1000,
                ..
            }
        ),
        "{error:?}"
    );
    let shown = error.to_string();
    assert!(
        shown.contains("chown 1000 /home/me/.config/muster/admin.pass"),
        "{shown}"
    );
    assert!(shown.contains("chmod 600"), "{shown}");
    // Exposure is refused first, whoever owns it, root included.
    for (owner, user) in [(1000, 1000), (0, 0), (1000, 0)] {
        assert!(matches!(
            check_password_file(path, 0o100_640, owner, user),
            Err(PasswordFileError::Exposed { mode: 0o640, .. })
        ));
    }
}

#[test]
fn read_password_accepts_no_newline_lf_or_crlf_and_preserves_spaces() {
    for (label, bytes) in [
        ("no newline", b"s3cret".as_slice()),
        ("LF", b"s3cret\n".as_slice()),
        ("CRLF", b"s3cret\r\n".as_slice()),
    ] {
        let secret = read_password_text(bytes).unwrap();
        assert_eq!(secret.expose(), "s3cret", "{label}");
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
        assert_eq!(secret.into_password(), Password::new("s3cret"));
    }
    assert_eq!(read_password_text(b" a b \n").unwrap().expose(), " a b ");
    assert_eq!(
        read_password_text("é 漢 🎉\r\n".as_bytes())
            .unwrap()
            .expose(),
        "é 漢 🎉"
    );
}

#[test]
fn read_password_refuses_empty_two_newlines_control_characters_and_unreadable_files() {
    for bytes in [b"".as_slice(), b"\n".as_slice(), b"\r\n".as_slice()] {
        assert!(
            matches!(read_password_text(bytes), Err(PasswordFileError::Empty(_))),
            "{bytes:?}"
        );
    }
    for bytes in [
        b"s3cret\n\n".as_slice(),
        b"s3cret\r\n\n".as_slice(),
        b"s3cret\r\n\r\n".as_slice(),
        b"s3cret\n\r\n".as_slice(),
        b"one\ntwo".as_slice(),
        b"one\r\ntwo\n".as_slice(),
        b"s3cret\r".as_slice(),
        b"tab\there".as_slice(),
        b"nul\0".as_slice(),
        b"bell\x07".as_slice(),
        b"esc\x1b".as_slice(),
        b"del\x7f".as_slice(),
    ] {
        assert!(
            matches!(
                read_password_text(bytes),
                Err(PasswordFileError::ControlCharacter(_))
            ),
            "{bytes:?}"
        );
    }
    assert!(matches!(
        read_password_text(&[0xff, 0xfe]),
        Err(PasswordFileError::Read { .. })
    ));
    assert!(matches!(
        read_password(std::path::Path::new("/nonexistent/musterd.pass")),
        Err(PasswordFileError::Read { .. })
    ));
}

mod stop;

#[tokio::test]
async fn an_export_whose_store_cant_be_read_is_a_problem_before_it_starts() {
    let h = harness(StatusIs::Ready(1));
    let response = h
        .app
        .oneshot(request(
            MAC,
            "/v1/export",
            &[MAC_TOKEN, ("muster-agent", "mac:w1")],
        ))
        .await
        .unwrap();
    let (status, _, problem) = problem_of(response).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(problem.code(), ExitCode::Unreachable);
}

/// `GET /v1/export` over a real socket, served by [`serve`], asking for zstd as `muster
/// export` does: the answer's head and its raw chunked body, read until the server closes,
/// and the page size and text budget `musterd` asked the store's export for.
async fn export_on_the_wire(breaks: bool) -> (String, Vec<u8>, Option<(u32, u64)>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = bind_listener(loopback(0), Retry::Never, FAST)
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let SocketAddr::V4(own) = addr else {
        panic!("not v4")
    };
    let peers = FixedPeers::new().with(IpAddr::V4(Ipv4Addr::LOCALHOST), "host-a", Some(OWNER));
    let auth = Arc::new(Auth::new(
        peers,
        &["host-a".to_owned()],
        own,
        Arc::new(tokens()),
    ));
    let store = Arc::new(StatusOnly::new(StatusIs::Exports { breaks }));
    let state = AppState::new(Arc::clone(&store), config());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, state, auth, async move {
        let _ = stopped.await;
    }));
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    conn.write_all(
        b"GET /v1/export HTTP/1.1\r\nHost: musterd\r\nAuthorization: Bearer debian-token\r\n\
          muster-agent: debian:w1\r\nAccept-Encoding: zstd\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let mut raw = Vec::new();
    // A cut-off answer may end in a reset rather than a close: what came before it counts.
    let mut buf = [0_u8; 8192];
    while let Ok(n @ 1..) = conn.read(&mut buf).await {
        raw.extend_from_slice(&buf[..n]);
    }
    stop.send(()).unwrap();
    let _ = tokio::time::timeout(HANG, server).await;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no answer: {:?}", String::from_utf8_lossy(&raw)));
    let head = String::from_utf8(raw[..split].to_vec())
        .unwrap()
        .to_lowercase();
    let asked = *store
        .export_asked
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (head, raw[split + 4..].to_vec(), asked)
}

/// The data of a chunked body, and whether it ended with its last chunk.
fn dechunk(mut body: &[u8]) -> (Vec<u8>, bool) {
    let mut data = Vec::new();
    loop {
        let Some(eol) = body.windows(2).position(|w| w == b"\r\n") else {
            return (data, false);
        };
        let size = usize::from_str_radix(core::str::from_utf8(&body[..eol]).unwrap(), 16).unwrap();
        body = &body[eol + 2..];
        if size == 0 {
            return (data, body == b"\r\n");
        }
        if body.len() < size + 2 {
            return (data, false);
        }
        data.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

#[tokio::test]
async fn a_compressed_export_whose_page_fails_never_ends_on_the_wire() {
    // The control: a whole export ends with its last chunk, and its zstd frame is whole.
    let (head, body, asked) = export_on_the_wire(false).await;
    // Pages of at most 1,000 records, and of tasks or notes at most 4 MiB of text (GitHub
    // #444).
    assert_eq!(asked, Some((1000, 4 << 20)));
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("content-encoding: zstd"), "{head}");
    assert!(head.contains("transfer-encoding: chunked"), "{head}");
    let (data, ended) = dechunk(&body);
    assert!(ended, "a whole export ends with its last chunk");
    let text = String::from_utf8(zstd::decode_all(data.as_slice()).unwrap()).unwrap();
    assert_eq!(text.lines().count(), 40);

    // A page that fails after the first was sent: the answer has begun, and must break.
    let (head, body, _) = export_on_the_wire(true).await;
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(head.contains("content-encoding: zstd"), "{head}");
    let (data, ended) = dechunk(&body);
    assert!(
        !ended,
        "a cut-off export must never end with its last chunk"
    );
    assert!(
        !data.is_empty(),
        "the first page was sent before the failure"
    );
    // Nor may what was sent decompress as a whole zstd frame.
    assert!(zstd::decode_all(data.as_slice()).is_err());
}

/// FORCING, to be reverted. Another test's server comes for `addr`, without `SO_REUSEADDR`, so
/// it gets the port only if one that asks for port 0 could. It answers 401 and counts.
fn comes_for(addr: SocketAddr) -> io::Result<Arc<AtomicUsize>> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.bind(addr)?;
    let listener = socket.listen(16)?;
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        while let Ok((mut stream, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            let _ = stream.read(&mut [0; 4096]).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });
    Ok(asked)
}

#[tokio::test]
async fn forcing_old_peer_check_tailscale_serve_api_hands_the_peer_address_to_whois() {
    let port = std::net::TcpListener::bind(loopback(0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = SocketAddr::from(loopback(port));
    let _other = comes_for(addr).expect("the freed port");
    let config = peer_check_config(&format!("bind = \"{addr}\"\nallowed_peers = [\"host-a\"]"));
    // Only a peer address from the connection lets WhoIs name the caller; without one
    // tailscale mode refuses every request, as it always has.
    let peers = FixedPeers::new().with(IpAddr::V4(Ipv4Addr::LOCALHOST), "host-a", Some(OWNER));
    let auth = Arc::new(Auth::for_config(peers, &config, Arc::new(tokens())));
    let state = AppState::new(Arc::new(StatusOnly::new(StatusIs::Ready(1))), config);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(serve_api(state, auth, |_| (), async move {
        let _ = stopped.await;
    }));

    let stream = tokio::time::timeout(HANG, async {
        loop {
            if let Ok(stream) = tokio::net::TcpStream::connect(addr).await {
                break stream;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the server binds its address");
    let (status, body) = get_on_stream(stream, "/v1/status", &AUTH_HEADERS).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = get(addr, "/v1/status").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}
