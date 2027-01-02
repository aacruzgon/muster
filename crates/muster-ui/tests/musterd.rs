//! What the UI reads, checked against a real `musterd` on a real SurrealDB (GitHub #741):
//! the `/metrics` names and labels, the doctor checks it looks up, the inboxes past the
//! server's series cap and the list page limits. The other tests read fixtures written by
//! hand, which can't notice the server changing under them.
//!
//! The server is `musterd`'s own router with its notifier, reaper and health timer, over
//! a throwaway SurrealDB (`muster_testkit`), reached through its fault proxy so that a
//! store call can be made to miss its deadline.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use muster::client::Client;
use muster::config::{Environment, Settings};
use muster_api::{DoctorCheck, MAX_TASKS, Method, RoadmapView};
use muster_core::{AgentId, AgentKind, INBOX_PAGE};
use muster_store::{ConnectOptions, Connection, Credentials, Password, SurrealStore, migrate};
use muster_testkit::proxy::FaultProxy;
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use muster_ui::attention::Attention;
use muster_ui::canvas::{Canvas, Pixels};
use muster_ui::frontier::{self, GraphRead};
use muster_ui::graphic::Rung;
use muster_ui::metrics::Scrape;
use muster_ui::model::{Display, Model, Yours};
use muster_ui::provenance::Provenance;
use muster_ui::roadmaps::{self, PlanRead, Shown};
use muster_ui::runs;
use muster_ui::screens::{self, Screen};
use muster_ui::snapshot::{Answer, Snapshot};
use muster_ui::theme::{Mode, Theme};
use musterd::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use musterd::config::Config;
use musterd::{AppState, health, notifier, reaper, serve};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;

const TOKEN: &str = "ui-test-token";
/// Agents with unread notices: more than `muster_inbox_unread` names.
const WATCHERS: usize = muster_api::INBOX_UNREAD_SERIES_LIMIT + 5;
/// How long anything the server does in the background may take.
const PATIENCE: Duration = Duration::from_secs(60);

/// A running server, and the directory with its files and the client's configuration.
struct Server {
    runtime: Runtime,
    state: AppState<SurrealStore>,
    proxy: FaultProxy,
    dir: tempfile::TempDir,
    _surreal: ScratchServer,
}

fn options(address: &str, login: &Login) -> ConnectOptions {
    ConnectOptions::new(
        format!("ws://{address}"),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    )
}

/// `musterd.toml`, its `backup.env` with one passed export, and a `surrealdb` cgroup with
/// a memory limit (only Linux reads it).
fn config(dir: &Path) -> Config {
    let exports = dir.join("exports");
    std::fs::create_dir(&exports).unwrap();
    let now = Timestamp::now();
    let stamp = now.strftime("%Y%m%dT%H%M%SZ");
    let manifest = json!({ "kind": "surql", "time": now, "restore_test": "passed" });
    std::fs::write(
        exports.join(format!("muster-{stamp}.manifest.json")),
        manifest.to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("backup.env"),
        format!("MUSTER_EXPORT_DIR={}\n", exports.display()),
    )
    .unwrap();
    let cgroup = dir.join("cgroup");
    std::fs::create_dir(&cgroup).unwrap();
    std::fs::write(cgroup.join("memory.current"), "500000000\n").unwrap();
    std::fs::write(cgroup.join("memory.stat"), "inactive_file 1000000\n").unwrap();
    std::fs::write(cgroup.join("memory.max"), "1610612736\n").unwrap();
    let text = format!(
        r#"
bind = "100.64.0.1:7070"
allowed_peers = ["ui"]
machine_tokens = "{dir}/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
notifier_cursor = "{dir}/notifier-cursor"
search_index = "{dir}/search"

[leases]
reaper_interval = "PT0.2S"
warn_before = "PT1S"

[health]
surreal_cgroup = "{dir}/cgroup"
backups_expected = true
p7_expected = true

[push.webhook.dead]
url = "http://127.0.0.1:1/nobody"
secret = "a-secret-for-a-webhook-nobody-listens-on"
"#,
        dir = dir.display()
    );
    Config::parse(&text, &dir.join("musterd.toml"), Some(dir)).unwrap()
}

/// A migrated server on a loopback port; `None`, to skip, with no SurrealDB to run.
fn start() -> Option<(Server, String)> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let (surreal, proxy, state, address) = runtime.block_on(async {
        let surreal = ScratchServer::start_or_skip(Storage::Memory).await?;
        let admin = Connection::open(&options(
            &surreal.address(),
            surreal.muster_admin().unwrap(),
        ))
        .await
        .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let upstream: SocketAddr = surreal.address().parse().unwrap();
        let proxy = FaultProxy::start(upstream).await.unwrap();
        let store = SurrealStore::open(options(&proxy.address(), surreal.musterd().unwrap()))
            .await
            .unwrap();
        let state = AppState::new(Arc::new(store), config);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        // The server's own node (`bind`) and the caller's: they must have one owner.
        let owner = Some(UserId(1001));
        let peers = FixedPeers::new()
            .with(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), "pc", owner)
            .with(IpAddr::V4(Ipv4Addr::LOCALHOST), "ui", owner);
        let tokens = MachineTokens::new([("mac".parse().unwrap(), TokenHash::of(TOKEN))]);
        let auth = Arc::new(Auth::for_config(peers, state.config(), Arc::new(tokens)));
        tokio::spawn(serve(listener, state.clone(), auth, std::future::pending()));
        tokio::spawn(notifier::run(state.clone()));
        Some((surreal, proxy, state, address))
    })?;
    let url = format!("http://{address}");
    let conf = dir.path().join("muster");
    std::fs::create_dir(&conf).unwrap();
    std::fs::write(
        conf.join("config.toml"),
        format!("server = \"{url}\"\nmachine = \"mac\"\n"),
    )
    .unwrap();
    let token = conf.join("token");
    std::fs::write(&token, TOKEN).unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    let server = Server {
        runtime,
        state,
        proxy,
        dir,
        _surreal: surreal,
    };
    Some((server, url))
}

impl Server {
    /// A client that speaks as `mac:<name>`.
    fn client(&self, name: &str) -> Client {
        let env = Environment {
            xdg_config_home: Some(self.dir.path().to_owned()),
            ..Environment::default()
        };
        let settings = Settings::load(&env).unwrap();
        let agent: AgentId = format!("mac:{name}").parse().unwrap();
        Client::new(
            settings.server,
            settings.token,
            agent,
            Some(AgentKind::Other),
        )
    }

    /// `/metrics` once `ready` finds in it what it looks for.
    fn scrape(&self, what: &str, ready: impl Fn(&Scrape) -> bool) -> Scrape {
        let client = self.client("lead");
        let until = Instant::now() + PATIENCE;
        loop {
            let text = client.read_metrics().unwrap();
            let scrape = Scrape::parse(&text);
            if ready(&scrape) {
                return scrape;
            }
            assert!(Instant::now() < until, "no {what} in /metrics:\n{text}");
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn post(client: &Client, path: &str, body: &Value) -> Value {
    client
        .write(Method::Post, path, body)
        .unwrap_or_else(|e| panic!("POST {path}: {e:?}"))
}

/// A new task in `project`: its id.
fn task(client: &Client, project: &str) -> String {
    let body = json!({ "project": project, "title": "a task" });
    post(client, "/tasks", &body)["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn project(client: &Client, key: &str) {
    post(client, "/projects", &json!({ "key": key, "name": key }));
}

/// More tasks than one page holds, all ready: at once, each writer in a project of its own,
/// so that they don't race for one project's numbers.
fn more_than_a_page(server: &Server) -> usize {
    const WRITERS: usize = 8;
    let count = usize::try_from(MAX_TASKS.get()).unwrap() + 1;
    thread::scope(|scope| {
        for writer in 0..WRITERS {
            scope.spawn(move || {
                let client = server.client("lead");
                let key = format!("big{writer}");
                project(&client, &key);
                for _ in (writer..count).step_by(WRITERS) {
                    task(&client, &key);
                }
            });
        }
    });
    count
}

/// Subscribes [`WATCHERS`] agents to a project and gives it work, so that each has an
/// unread notice; one of them asks for pushes to a webhook nobody listens on.
fn unread_inboxes(server: &Server) -> usize {
    let lead = server.client("lead");
    project(&lead, "seen");
    for i in 0..WATCHERS {
        let watcher = server.client(&format!("watcher-{i:02}"));
        post(&watcher, "/subscriptions", &json!({ "project": "seen" }));
    }
    let pushed = server.client("watcher-00");
    post(&pushed, "/push", &json!({ "target": "webhook:dead" }));
    task(&lead, "seen");
    1
}

/// A claim renewed, read and closed, and one left to lapse and taken over: every request
/// the latency figures time, and the lease counters. Returns the tasks it made.
fn work(server: &Server) -> usize {
    let lead = server.client("lead");
    let worker = server.client("worker");
    let done = task(&lead, "seen");
    let _: Value = lead.read("/ready", &[]).unwrap();
    let _: Value = lead.read(&format!("/tasks/{done}"), &[]).unwrap();
    let claim = post(&worker, &format!("/tasks/{done}/claim"), &json!({}));
    let token = claim["token"].as_str().unwrap().to_owned();
    post(
        &worker,
        &format!("/tasks/{done}/renew"),
        &json!({ "token": token }),
    );
    post(
        &worker,
        &format!("/tasks/{done}/close"),
        &json!({ "token": token, "outcome": "done", "report": "done" }),
    );
    let lapsed = task(&lead, "seen");
    let claim = format!("/tasks/{lapsed}/claim");
    post(&worker, &claim, &json!({ "lease": "1s" }));
    thread::sleep(Duration::from_millis(1500));
    post(&lead, &claim, &json!({}));
    2
}

/// Tasks created at once in one project, until two writes conflict at commit. Returns
/// how many were created.
fn conflict(server: &Server) -> usize {
    const RACERS: usize = 8;
    let lead = server.client("lead");
    project(&lead, "raced");
    let mut made = 0;
    for _ in 0..50 {
        made += thread::scope(|scope| {
            let racers: Vec<_> = (0..RACERS)
                .map(|racer| {
                    scope.spawn(move || {
                        let client = server.client(&format!("racer-{racer}"));
                        let body = json!({ "project": "raced", "title": "a task" });
                        // One that loses every retry is answered busy, and made nothing.
                        client
                            .write::<_, Value>(Method::Post, "/tasks", &body)
                            .is_ok()
                    })
                })
                .collect();
            racers
                .into_iter()
                .map(|racer| usize::from(racer.join().unwrap()))
                .sum::<usize>()
        });
        let text = lead.read_metrics().unwrap();
        if Scrape::parse(&text).has("muster_store_conflicts_total") {
            return made;
        }
    }
    panic!("50 rounds of writes at once made no commit conflict");
}

/// A read whose store call misses its 2-second deadline.
fn miss_a_deadline(server: &Server) {
    let client = server.client("lead").with_busy_retries(0);
    server.proxy.delay(Duration::from_secs(3));
    let read = client.read::<Value>("/ready", &[]);
    server.proxy.forward();
    assert!(read.is_err(), "the stalled read was answered: {read:?}");
    // What the stall held is still on its way: wait until a read is answered in time again.
    let client = server.client("lead");
    let until = Instant::now() + PATIENCE;
    while let Err(e) = client.read::<Value>("/ready", &[]) {
        assert!(Instant::now() < until, "still stalled: {e:?}");
        thread::sleep(Duration::from_millis(200));
    }
}

/// The binary's own snapshot of the server, as the user's view reads it.
fn snapshot(server: &Server) -> Snapshot {
    let run = Command::new(env!("CARGO_BIN_EXE_muster-ui"))
        .env_clear()
        .env("XDG_CONFIG_HOME", server.dir.path())
        .args(["snapshot", "--out", "-"])
        .output()
        .expect("muster-ui runs");
    assert!(run.status.success(), "{run:?}");
    serde_json::from_slice(&run.stdout).expect("a snapshot")
}

/// Every figure the screens take from `/metrics` is there, by the names and labels the UI
/// reads.
fn the_uis_figures_are_all_there(snapshot: &Snapshot) {
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    let v = &model.vitals;
    let figures = [
        ("read p95", v.read_p95_ms),
        ("write p95", v.write_p95_ms),
        ("lease renewals", v.renewals),
        ("lease expiries", v.expiries),
        ("store conflicts", v.conflicts),
        ("store deadlines", v.deadline),
        ("requests", v.requests),
        ("notifier lag p95", v.notifier_lag_p95_s),
        ("notifier lag count", v.notifier_lag_count),
    ];
    let text = snapshot.metrics.as_deref().expect("/metrics was read");
    for (name, figure) in figures {
        assert!(figure.is_some(), "no {name} in:\n{text}");
    }
    for (name, at) in [
        ("reaper pass", v.reaper_at),
        ("export", v.export_at),
        ("restore test", v.restore_at),
    ] {
        assert!(at.is_some(), "no {name} in:\n{text}");
    }
    // Each command of the two latency figures, not only one of each pair.
    let scrape = Scrape::parse(text);
    for command in ["ready", "show", "claim", "close"] {
        let timed = scrape.quantile(
            "muster_request_duration_seconds",
            "command",
            &[command],
            0.95,
        );
        assert!(timed.is_some(), "nothing timed for {command} in:\n{text}");
    }
    assert!(!v.notices.is_empty(), "no notices by kind in:\n{text}");
    assert!(!v.pushes.is_empty(), "no pushes by target in:\n{text}");
    let memory: BTreeMap<&str, Option<f64>> = v
        .memory
        .iter()
        .map(|(process, _, limit)| (process.as_str(), *limit))
        .collect();
    assert!(memory.contains_key("musterd"), "{memory:?} in:\n{text}");
    // Only Linux reads cgroups, and so only there is there a limit.
    if cfg!(target_os = "linux") {
        assert!(
            memory.get("surrealdb").is_some_and(Option::is_some),
            "no surrealdb memory and limit: {memory:?} in:\n{text}"
        );
        assert!(snapshot.sample().memory.is_some(), "{text}");
    }
}

/// The checks the screens look up are in the doctor's report.
fn the_uis_checks_are_all_there(snapshot: &Snapshot) {
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    for check in [
        DoctorCheck::NotifierLag,
        DoctorCheck::HealthWatch,
        DoctorCheck::HourlyExport,
        DoctorCheck::RestoreTest,
        DoctorCheck::P7Copy,
        DoctorCheck::Drill,
        DoctorCheck::ConflictRate,
        DoctorCheck::StoreDeadline,
    ] {
        assert!(model.check(check).is_some(), "no {check}");
    }
}

/// The inboxes past the series cap are counted, and none of them is shown as an agent.
fn the_unnamed_inboxes_are_counted(snapshot: &Snapshot) {
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    let Yours::Known(attention) = Attention::new(&model) else {
        panic!("your inbox wasn't read: {:?}", snapshot.you);
    };
    assert_eq!(
        attention.inboxes.len(),
        muster_api::INBOX_UNREAD_SERIES_LIMIT
    );
    assert!(
        attention.inboxes.iter().all(|(a, _)| a.contains(':')),
        "{:?}",
        attention.inboxes
    );
    let unnamed = attention.unnamed.expect("inboxes past the cap");
    // Past the cap: the watchers' inboxes, and the worker's, told of the lease it lost.
    assert_eq!(
        unnamed.inboxes,
        Some(WATCHERS + 1 - muster_api::INBOX_UNREAD_SERIES_LIMIT)
    );
    assert!(unnamed.unread > 0.0 && unnamed.unread < f64::from(INBOX_PAGE) * 5.0);
    let mut canvas = Canvas::new(200, 60, Theme::new(Mode::Light), Pixels::TextOnly);
    screens::draw(Screen::Inbox, &model, &mut canvas);
    let frame = canvas.finish();
    let page: String = frame
        .cells
        .content()
        .iter()
        .map(ratatui_core::buffer::Cell::symbol)
        .collect();
    assert!(page.contains("more inboxes · "), "{page}");
    assert!(!page.contains("or more inboxes"), "{page}");
}

#[test]
fn a_snapshot_of_a_real_musterd_has_what_the_screens_read() {
    let Some((server, _)) = start() else {
        return;
    };
    let mut tasks = more_than_a_page(&server);
    tasks += unread_inboxes(&server);
    // Before the reaper runs: it takes a lapsed lease back itself, and counts it only
    // under `musterd`'s own store observer, which a request has too.
    tasks += work(&server);
    tasks += conflict(&server);
    // Every notice of the lapsed lease, the last written: the watchers' and the worker's,
    // whose inbox the health timer's one pass below has to count.
    let told = f64::from(u32::try_from(WATCHERS + 1).unwrap());
    server.scrape("pushes and the lapsed lease's notices", |s| {
        let expired = s.sum_by("muster_notices_total", "kind", "expired");
        s.has("muster_pushes_total") && expired.is_some_and(|n| n >= told)
    });
    server.runtime.spawn(reaper::run(server.state.clone()));
    // The health timer's first pass is at once, and sets the gauges that need a read. It
    // runs before the stall below, which would cut its reads short too.
    server.runtime.spawn(health::run(server.state.clone()));
    server.scrape("the health timer's gauges and the reaper", |s| {
        s.has("muster_inbox_unread")
            && s.has("muster_backup_last_export_timestamp_seconds")
            && s.has("muster_reaper_last_success_timestamp_seconds")
    });
    miss_a_deadline(&server);

    let snapshot = snapshot(&server);
    // The list is read to its end, a page at a time, and `ready` as one page of the most
    // the server gives.
    let page = usize::try_from(MAX_TASKS.get()).unwrap();
    assert_eq!(snapshot.tasks.len(), tasks);
    assert_eq!(snapshot.ready.len(), page);
    let over = (page + 1).to_string();
    let refused = server
        .client("lead")
        .read::<Value>("/tasks", &[("limit", over.as_str())]);
    assert!(refused.is_err(), "a page past MAX_TASKS was served");
    assert!(
        matches!(snapshot.agents, Some(Answer::Answered(_))),
        "{:?}",
        snapshot.agents
    );
    assert!(
        matches!(snapshot.machines, Some(Answer::Answered(_))),
        "{:?}",
        snapshot.machines
    );
    the_uis_figures_are_all_there(&snapshot);
    the_uis_checks_are_all_there(&snapshot);
    the_unnamed_inboxes_are_counted(&snapshot);
}

/// The server ends its ready list at 4 MiB of text too, and doesn't say so: the UI knows it by
/// the same measure, in characters, however many bytes they take.
#[test]
fn a_ready_list_the_server_cuts_by_size_is_known_to_be_cut() {
    let Some((server, _)) = start() else {
        return;
    };
    let lead = server.client("lead");
    project(&lead, "big");
    let body = json!({ "project": "big", "title": "a task", "body": "x".repeat(1 << 20) });
    for _ in 0..6 {
        post(&lead, "/tasks", &body);
    }
    let snapshot = snapshot(&server);
    assert_eq!((snapshot.tasks.len(), snapshot.ready.len()), (6, 4));
    let model = Model::new(&snapshot, snapshot.taken_at, TimeZone::UTC);
    assert_eq!(model.ready(), "4+");
}

/// 4 MiB of bytes that are fewer characters end no list, so nothing is said to be missing.
#[test]
fn a_whole_ready_list_of_other_letters_is_not_said_to_be_cut() {
    let Some((server, _)) = start() else {
        return;
    };
    let lead = server.client("lead");
    project(&lead, "big");
    let body = json!({ "project": "big", "title": "a task", "body": "ñ".repeat(600_000) });
    let first = post(&lead, "/tasks", &body)["id"].clone();
    for _ in 0..5 {
        post(&lead, "/tasks", &body);
    }
    let waits = task(&lead, "big");
    let first = first.as_str().unwrap();
    let link = json!({ "kind": "blocks", "to": waits });
    post(&lead, &format!("/tasks/{first}/links"), &link);
    let snapshot = snapshot(&server);
    assert_eq!((snapshot.tasks.len(), snapshot.ready.len()), (7, 6));
    let model = Model::new(&snapshot, snapshot.taken_at, TimeZone::UTC);
    assert_eq!(model.ready(), "6");
}

/// A board of two linked projects with a task of every display status.
fn graph_board(client: &Client) {
    for key in ["app", "web"] {
        project(client, key);
    }
    let epic = json!({ "project": "app", "title": "phase", "kind": "epic" });
    post(client, "/tasks", &epic);
    for _ in 2..=9 {
        task(client, "app");
    }
    task(client, "web");
    for (from, kind, to) in [
        ("app-2", "blocks", "app-3"),
        ("app-3", "blocks", "web-1"),
        ("web-1", "blocks", "app-4"),
        ("app-5", "blocks", "app-6"),
        ("app-7", "blocks", "app-2"),
        ("app-1", "parent_of", "app-2"),
        ("app-1", "parent_of", "app-7"),
        ("app-1", "parent_of", "web-1"),
    ] {
        let link = json!({ "kind": kind, "to": to });
        post(client, &format!("/tasks/{from}/links"), &link);
    }
    let done = json!({ "outcome": "done", "report": "done", "force": true });
    post(client, "/tasks/app-7/close", &done);
    let ask = json!({ "on": "person", "reason": "which?" });
    post(client, "/tasks/app-5/block", &ask);
    let part = json!({ "on": "external", "reason": "a part" });
    post(client, "/tasks/app-8/block", &part);
    let later = json!({ "until": "2099-01-01T00:00:00Z" });
    post(client, "/tasks/app-9/defer", &later);
    post(client, "/tasks/app-2/claim", &json!({}));
}

/// The graph tab's one read a project, from a real server: the display status and the downstream
/// count the server works out are the UI's own, and the figures are those of the reads an older
/// server needs.
#[test]
fn a_projects_graph_says_what_the_ui_works_out_and_what_the_tasks_graphs_said() {
    let Some((server, _)) = start() else {
        return;
    };
    let lead = server.client("lead");
    graph_board(&lead);
    let mut snapshot = snapshot(&server);
    let Some(Answer::Answered(read)) = snapshot.graph.clone() else {
        panic!("no graph read: {:?}", snapshot.graph);
    };
    let read_of: Vec<&str> = read.projects.iter().map(|p| p.project.as_str()).collect();
    assert_eq!((read_of, read.roots.len()), (vec!["app", "web"], 0));
    assert_eq!((read.not_read, read.failure.as_deref()), (0, None));

    let figures = |snapshot: &Snapshot| -> BTreeMap<String, String> {
        let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
        let f = frontier::frontier(&model, 6, true);
        let mut out: BTreeMap<_, _> = f
            .nodes
            .iter()
            .map(|(id, n)| (id.to_string(), format!("{:?} {}", n.display, n.unblocks)))
            .collect();
        out.insert("critical".to_owned(), format!("{:?}", f.critical));
        let phase = f.bands.iter().find(|b| b.epic.is_some()).unwrap();
        out.insert("phase".to_owned(), format!("{:?}", phase.closed));
        out
    };
    let by_project = figures(&snapshot);
    assert_eq!(by_project["phase"], "Some((1, 3))");
    let open: Vec<_> = muster_core::DisplayStatus::ALL[..6].to_vec();
    let mut compared = 0;
    for project in ["app", "web"] {
        let project = project.parse().unwrap();
        let graph = lead.project_graph(&project, &open, Some(6)).unwrap();
        for t in &graph.tasks {
            let Some(drawn) = by_project.get(&t.id.to_string()) else {
                continue;
            };
            let display = match t.display.to_string().as_str() {
                "claimed" => "Claimed",
                "on_person" => "OnYou",
                "ready" => "Ready",
                "waiting" => "Waiting",
                "deferred" => "Deferred",
                "blocked" => "Blocked",
                "closed" => "Closed",
                other => panic!("{other}"),
            };
            assert_eq!(
                *drawn,
                format!("{display} {}", t.downstream_open),
                "{}",
                t.id
            );
            compared += 1;
        }
    }
    assert!(compared >= 7, "{compared} tasks compared");

    let by_task: GraphRead = frontier::read_with(
        |id, depth| {
            let depth = depth.to_string();
            lead.read(&format!("/tasks/{id}/graph"), &[("depth", depth.as_str())])
        },
        &snapshot.tasks,
        &snapshot.ready,
        snapshot.taken_at,
        None,
    )
    .unwrap();
    assert!(by_task.roots.len() > 4);
    snapshot.graph = Some(Answer::Answered(by_task));
    assert_eq!(figures(&snapshot), by_project);
}

/// The Roadmap tab's reads, from a real server: the plans a snapshot holds, the list's summaries
/// and the plan of another time.
#[test]
fn the_roadmaps_are_read_whole_in_summary_and_as_they_were() {
    let Some((server, _)) = start() else {
        return;
    };
    let lead = server.client("lead");
    graph_board(&lead);
    let before = Timestamp::now();
    let root = json!({ "change": "root", "title": "the plan", "adopt_all": true });
    let body = json!({ "reason": "a first plan", "changes": [root] });
    post(&lead, "/projects/app/roadmap", &body);

    let snapshot = snapshot(&server);
    let Some(Answer::Answered(whole)) = &snapshot.roadmaps else {
        panic!("no roadmaps read: {:?}", snapshot.roadmaps);
    };
    let of = |plans: &[PlanRead], key: &str| -> RoadmapView {
        let read = plans.iter().find(|p| p.project.as_str() == key).unwrap();
        assert_eq!((&read.failure, &read.no_changes), (&None, &None), "{key}");
        read.view.clone().unwrap()
    };
    assert!(of(&whole.plans, "web").root.is_none());
    let app = of(&whole.plans, "app");
    assert_eq!(app.root.as_ref().unwrap().title.as_str(), "the plan");
    assert_eq!(app.nodes[0].id.to_string(), "app-1");
    assert!(app.nodes.iter().any(|n| n.id.to_string() == "app-2"));
    assert!(app.unplaced.iter().any(|n| n.id.to_string() == "app-3"));
    assert!(app.since.is_some());

    let read = |shown: &Shown| {
        let tasks = roadmaps::revisions(&snapshot);
        let wanted = roadmaps::wanted(&snapshot, shown);
        match roadmaps::read(&lead, &tasks, &wanted, snapshot.taken_at, None) {
            Answer::Answered(read) => read,
            other => panic!("no roadmaps read: {other:?}"),
        }
    };
    let summary = of(&read(&Shown::default()).plans, "app");
    assert!(summary.nodes.is_empty() && summary.unplaced.is_empty());
    assert_eq!(summary.root, app.root);
    let current = |v: &RoadmapView| v.current.as_ref().map(|c| (c.id.clone(), c.number));
    assert_eq!(current(&summary), current(&app));
    assert!(current(&app).is_some());
    assert_eq!((summary.open, summary.in_flight), (app.open, app.in_flight));
    let past = read(&Shown {
        project: Some("app".parse().unwrap()),
        at: Some(before),
        ..Shown::default()
    });
    assert_eq!(of(&past.past, "app").at, Some(before));
}

/// Claims `task` as `client`: its token.
fn claim(client: &Client, task: &str) -> Value {
    post(client, &format!("/tasks/{task}/claim"), &json!({}))["token"].clone()
}

/// Reports `outcome` on `step` of `task`'s run; `more` is the rest of the body.
fn step(client: &Client, task: &str, step: &str, outcome: &str, more: &Value) -> Value {
    let mut body = json!({ "outcome": outcome });
    for (key, value) in more.as_object().unwrap() {
        body[key] = value.clone();
    }
    post(
        client,
        &format!("/tasks/{task}/procedure/steps/{step}"),
        &body,
    )
}

/// The rungs of `task`'s ladder, and what the run says of itself.
fn ladder(snapshot: &Snapshot, task: &str) -> (Vec<Rung>, String) {
    let model = Model::new(snapshot, snapshot.taken_at, TimeZone::UTC);
    let p = Provenance::new(&model, &task.parse().unwrap()).unwrap();
    (p.rungs.clone(), p.run.expect("its run").verdict)
}

/// This repository's own `pr` procedure, run on a real server as a pull request goes through it:
/// what the UI says at the audit, at a question for you, and at a merge out of order.
#[test]
fn the_ui_follows_a_real_run() {
    let Some((server, _)) = start() else {
        return;
    };
    let (lead, worker) = (server.client("lead"), server.client("worker"));
    let auditor = server.client("auditor");
    project(&lead, "app");
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../procedures/pr.toml");
    let mut body: Value = toml::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    // The CLI sends the brief that the file names; any does here.
    for step in body["step"].as_array_mut().unwrap() {
        if step["kind"] == "task" {
            step["task"]["body"] = json!("Audit it.");
        }
    }
    post(&lead, "/projects/app/procedures", &body);
    let id = task(&lead, "app");
    let start = json!({ "name": "pr", "evidence": {} });
    post(&lead, &format!("/tasks/{id}/procedure"), &start);
    let token = claim(&worker, &id);
    let head = "3f2a1c9".repeat(6)[..40].to_owned();
    let build = json!({ "evidence": { "pr": 72, "head": head, "branch": "agent/w" },
                        "report": "done", "token": token });
    step(&worker, &id, "build", "pass", &build);
    let of_head = json!({ "evidence": { "head": head } });
    step(&lead, &id, "ci", "pass", &of_head);

    let at_audit = snapshot(&server);
    let (done, todo) = (Rung::Done, Rung::Todo);
    let (rungs, verdict) = ladder(&at_audit, &id);
    assert_eq!(rungs, [done, done, Rung::Current, todo, todo]);
    assert!(verdict.starts_with("at audit 1 for "), "{verdict}");
    let model = Model::new(&at_audit, at_audit.taken_at, TimeZone::UTC);
    assert_eq!(model.needs_you.len(), 0);
    let audit = at_audit.tasks.iter().find(|t| t.serves.is_some()).unwrap();
    let get = |id: &muster_core::TaskId| at_audit.tasks.iter().find(|t| t.id == *id);
    assert_eq!(
        runs::serves(audit, get).map(ToString::to_string),
        Some(id.clone())
    );
    let boards = runs::boards(&at_audit);
    let at: Vec<usize> = boards[0].columns.iter().map(|c| c.tasks.len()).collect();
    assert_eq!((boards.len(), at), (1, vec![0, 0, 1, 0, 0]));

    // A question for the user, raised by the auditor, holds the run at `decisions`.
    let audit = audit.id.to_string();
    let question = json!({ "question": "Merge before the freeze?", "options": ["yes", "no"] });
    post(&auditor, &format!("/tasks/{id}/decisions"), &question);
    let mut verdict = of_head.clone();
    verdict["token"] = claim(&auditor, &audit);
    step(&auditor, &id, "audit", "pass", &verdict);
    let asking = snapshot(&server);
    let model = Model::new(&asking, asking.taken_at, TimeZone::UTC);
    assert_eq!(model.needs_you.len(), 1);
    assert_eq!(model.needs_you[0].question, "Merge before the freeze?");
    assert_eq!(model.needs_you[0].step.as_ref().unwrap().step, "decisions");
    let listed = asking
        .tasks
        .iter()
        .find(|t| t.id.to_string() == id)
        .unwrap();
    assert_eq!(model.display_of(listed), Display::OnYou);
    assert_eq!(
        ladder(&asking, &id).0,
        [done, done, done, Rung::Paused, todo]
    );

    // Merged without the answer: the run is breached.
    let merged = json!({ "evidence": { "merge": "e".repeat(40), "head": head } });
    step(&lead, &id, "merge", "pass", &merged);
    let broken = snapshot(&server);
    let (rungs, verdict) = ladder(&broken, &id);
    assert_eq!(rungs, [done, done, done, todo, Rung::Breached]);
    assert_eq!(
        verdict,
        "✕ breached: merge was reported while the run was at decisions 1"
    );
    assert!(runs::boards(&broken).is_empty());
}
