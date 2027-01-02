//! `musterd` on the real store (roadmap D3), against a throwaway SurrealDB 4.0.1 from
//! `muster_testkit`'s `ScratchServer`, provisioned as production is and migrated by
//! `muster_admin`. Skipped without a `surreal` binary unless `MUSTER_REQUIRE_SURREAL=1`.
//!
//! - a matching schema: the store opens, `musterd` serves, and `/readyz` answers 200;
//! - a drifted schema, or one at another version: exit 78, the drift named in the log;
//! - a refused sign-in: exit 78, with the user and password file named, without retrying;
//! - SurrealDB down at the start: the connection is retried until it answers;
//! - a store call that times out or loses its answer during the start, through the fault
//!   proxy: exit 6;
//! - the clock guard over the real feed: a write is refused while `musterd`'s clock is
//!   behind the newest stamp, and served once it has passed it.
//!
//! Ports: SurrealDB's come from the testkit's block (23000 to 24499), as does `musterd`'s
//! listener here; the proxy's and the refusing port's from the operating system.

use std::fs::{File, TryLockError};
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use jiff::{SignedDuration, Timestamp};
use muster_core::{ClockCheck, Priority, TaskKind, Title};
use muster_store::migrate;
use muster_store::{
    ConnectOptions, Connection, Credentials, NewTask, Password, RequestHash, Store, StoredResponse,
    WriteContext,
};
use muster_testkit::net::RefusingPort;
use muster_testkit::proxy::{FaultProxy, Request as ProxyRequest};
use muster_testkit::sandbox::Sandbox;
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use musterd::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use musterd::config::Config;
use musterd::{
    AppState, Backoff, ClockState, EXIT_SCHEMA, StartupError, check_schema, open_store, reaper,
    router, serve_with_admin_socket, start_store,
};
use tower::ServiceExt as _;

const OWNER: UserId = UserId(1001);
const FAST: Backoff = Backoff {
    first: Duration::from_millis(50),
    max: Duration::from_millis(200),
};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
}

fn as_user(endpoint: &str, login: &Login) -> ConnectOptions {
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

/// A server migrated by `muster_admin`; `None` to skip.
async fn migrated(storage: Storage) -> Option<ScratchServer> {
    let server = ScratchServer::start_or_skip(storage).await?;
    let admin = Connection::open(&as_user(&server.address(), server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    Some(server)
}

fn musterd_options(server: &ScratchServer) -> ConnectOptions {
    as_user(&server.address(), server.musterd().unwrap())
}

/// `musterd.toml` with `bind` and `database_url`.
/// The configuration, with the notifier's cursor beside the token file, so no test's
/// `musterd` keeps it in the home directory.
fn config_text(bind: SocketAddr, database_url: &str, tokens: &Path) -> String {
    let cursor = tokens
        .parent()
        .unwrap_or(Path::new("/"))
        .join("notifier-cursor");
    format!(
        r#"
bind = "{bind}"
allowed_peers = ["host-a"]
machine_tokens = "{}"
database_url = "{database_url}"
database_user = "musterd"
notifier_cursor = "{}"
"#,
        tokens.display(),
        cursor.display()
    )
}

fn config(bind: SocketAddr, database_url: &str) -> Config {
    // The notifier's cursor in a directory of its own, never the home directory's.
    let state = tempfile::tempdir().unwrap().keep();
    let text = config_text(bind, database_url, &state.join("machine-tokens.toml"));
    Config::parse(&text, Path::new("musterd.toml"), None).unwrap()
}

/// The PC itself, as the only peer: `musterd` here listens on loopback.
fn whois() -> FixedPeers {
    FixedPeers::new().with(IpAddr::V4(Ipv4Addr::LOCALHOST), "host-a", Some(OWNER))
}

fn tokens() -> MachineTokens {
    MachineTokens::new([("debian".parse().unwrap(), TokenHash::of("debian-token"))])
}

/// A loopback port from the testkit's block, 23000 to 24499, free when it was picked. Only
/// a `ScratchServer` picks from the block, so no listener bound to port 0 can take it.
fn block_port() -> u16 {
    for _ in 0..64 {
        let mut bytes = [0_u8; 2];
        getrandom::fill(&mut bytes).unwrap();
        let port = 23_000 + u16::from_le_bytes(bytes) % 1_500;
        if std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return port;
        }
    }
    panic!("no free port in 23000 to 24499");
}

/// `GET path` on `addr` over a fresh connection: the whole reply, if it answered.
fn get(addr: SocketAddr, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: musterd\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .ok()?;
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply);
    (!reply.is_empty()).then_some(reply)
}

/// `GET /readyz` on `addr` over a fresh connection: its status code, if it answered.
fn readyz(addr: SocketAddr) -> Option<u16> {
    get(addr, "/readyz")?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// The value of `name` in a raw HTTP reply's head, if it has one.
fn header_of(reply: &str, name: &str) -> Option<String> {
    let head = reply.split("\r\n\r\n").next()?;
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

// ---- A matching schema ---------------------------------------------------------------

#[test]
fn a_matching_schema_opens_and_musterd_serves_readyz() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let store = start_store(musterd_options(&server), FAST).await.unwrap();
        let store = Arc::new(store);
        // A port that another test's server took meanwhile fails the bind: try another.
        for _ in 0..8 {
            let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, block_port()));
            let config = config(bind, &format!("ws://{}", server.address()));
            let runtime_dir = tempfile::tempdir().unwrap();
            let admin = musterd::admin::AdminSocket::bind_in_dir(runtime_dir.path())
                .await
                .unwrap();
            let serving = tokio::spawn(serve_with_admin_socket(
                Arc::clone(&store),
                Arc::clone(&store),
                config,
                whois(),
                tokens(),
                admin,
            ));
            let deadline = Instant::now() + Duration::from_secs(10);
            // The first answer, before anything has asked for the database's status, already
            // carries the schema version (#28).
            let mut first = None;
            while Instant::now() < deadline && !serving.is_finished() {
                first = tokio::task::spawn_blocking(move || get(bind, "/healthz"))
                    .await
                    .unwrap();
                if first.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let mut last = None;
            while Instant::now() < deadline && !serving.is_finished() {
                last = tokio::task::spawn_blocking(move || readyz(bind))
                    .await
                    .unwrap();
                if last == Some(200) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if serving.is_finished() {
                let ended = serving.await.unwrap();
                eprintln!("the bind on {bind} failed, trying another port: {ended:?}");
                continue;
            }
            serving.abort();
            let first = first.expect("/healthz answered");
            assert_eq!(
                header_of(&first, "muster-schema-version"),
                Some(muster_store::schema::latest().0.to_string()),
                "{first}"
            );
            assert_eq!(last, Some(200), "/readyz on {bind}");
            return;
        }
        panic!("no port in the block could be bound");
    });
}

// ---- A drifted schema: exit 78 -------------------------------------------------------

#[test]
fn a_drifted_schema_is_refused_with_status_78_naming_the_drift() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        // The editor role can change the schema: a field nobody migrated.
        server
            .sql_as(
                server.musterd().unwrap(),
                "DEFINE FIELD stray ON task TYPE option<string>",
            )
            .await
            .unwrap();
        let error = start_store(musterd_options(&server), FAST)
            .await
            .unwrap_err();
        assert_eq!(error.exit_code(), EXIT_SCHEMA);
        let StartupError::Drift(drift) = &error else {
            panic!("a drift, not {error:?}");
        };
        assert!(
            drift
                .iter()
                .any(|d| d.table.as_deref() == Some("task") && d.name == "stray"),
            "{drift:?}"
        );
    });
}

#[test]
fn a_database_no_migration_ran_on_is_refused_with_status_78_and_not_retried() {
    runtime().block_on(async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        // A try that runs out of time is retried, so none may on a loaded machine.
        let mut options = musterd_options(&server);
        options.transaction_timeout = Duration::from_secs(60);
        let error = tokio::time::timeout(Duration::from_secs(60), start_store(options, FAST))
            .await
            .expect("a wrong version is not retried")
            .unwrap_err();
        assert!(matches!(error, StartupError::WrongVersion(_)), "{error:?}");
        assert_eq!(error.exit_code(), 78);
    });
}

/// The `musterd` binary, as the unit runs it: `serve` with a configuration file and the
/// password in `$CREDENTIALS_DIRECTORY`. Returns its status and its log.
fn run_musterd(database_url: &str, password: &str) -> (ExitStatus, String) {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("machine-tokens.toml");
    std::fs::write(&tokens, self::tokens().to_toml().unwrap()).unwrap();
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, block_port()));
    let config = dir.path().join("musterd.toml");
    std::fs::write(&config, config_text(bind, database_url, &tokens)).unwrap();
    let credentials = dir.path().join("credentials");
    std::fs::create_dir(&credentials).unwrap();
    write_secret(&credentials.join("musterd.pass"), format!("{password}\n"));
    let mut child = Sandbox::new(dir.path())
        .command(env!("CARGO_BIN_EXE_musterd"))
        .arg("--config")
        .arg(&config)
        .arg("serve")
        .env("CREDENTIALS_DIRECTORY", &credentials)
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            let mut log = String::new();
            let _ = child.stderr.take().unwrap().read_to_string(&mut log);
            panic!("musterd didn't exit: {log}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut log = String::new();
    let _ = child.stderr.take().unwrap().read_to_string(&mut log);
    (status, log)
}

#[test]
fn the_binary_exits_78_on_a_drifted_schema_and_names_the_drift_in_its_log() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let musterd = server.musterd().unwrap().clone();
        server
            .sql_as(&musterd, "DEFINE FIELD stray ON task TYPE option<string>")
            .await
            .unwrap();
        let url = format!("ws://{}", server.address());
        let (status, log) =
            tokio::task::spawn_blocking(move || run_musterd(&url, &musterd.password))
                .await
                .unwrap();
        assert_eq!(status.code(), Some(78), "{log}");
        assert!(log.contains("schema drift"), "{log}");
        assert!(log.contains("stray"), "{log}");
    });
}

/// A stray field, and seven claims: one whose holder was never seen, one a live agent's (not
/// stale), one a retired agent's, one an agent's unseen for a day, and three with a lease of
/// their own: 8 hours with a holder unseen for 2 (not stale) and for 9, and 15 minutes with
/// one unseen for 2 hours.
const DRIFT_AND_CLAIMS: &str = concat!(
    "DEFINE FIELD stray ON task TYPE option<string>; ",
    "CREATE project:doctor SET name = 'Doctor'; ",
    "CREATE task:['doctor', 1] SET project = project:doctor, title = 'First', ",
    "status = 'in_progress', claim_epoch = 1, claim = { agent: 'debian:missing', ",
    "token: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', epoch: 1, claimed_at: time::now(), ",
    "lease_until: time::now() + 15m }; ",
    // A live holder's claim isn't stale; a retired one's and one unseen for longer than the
    // claim's lease are.
    "CREATE agent:['debian', 'live'] SET kind = 'human', ",
    "first_seen = time::now(), last_seen = time::now(); ",
    "CREATE agent:['debian', 'gone'] SET kind = 'human', ",
    "first_seen = time::now() - 2d, last_seen = time::now(), retired_at = time::now(); ",
    "CREATE agent:['debian', 'idle'] SET kind = 'human', ",
    "first_seen = time::now() - 2d, last_seen = time::now() - 1d; ",
    "CREATE agent:['debian', 'rare'] SET kind = 'claude', ",
    "first_seen = time::now() - 2d, last_seen = time::now() - 2h; ",
    "CREATE agent:['debian', 'left'] SET kind = 'claude', ",
    "first_seen = time::now() - 2d, last_seen = time::now() - 9h; ",
    "FOR $held IN [[2, 'debian:live', NONE], [3, 'debian:gone', '8h'], [4, 'debian:idle', NONE], ",
    "[5, 'debian:rare', '8h'], [6, 'debian:left', '8h'], [7, 'debian:rare', '15m']] { ",
    "CREATE type::record('task', ['doctor', $held[0]]) SET project = project:doctor, ",
    "title = 'Held', status = 'in_progress', claim_epoch = 1, claim = { agent: $held[1], ",
    "token: 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', epoch: 1, ",
    "claimed_at: time::now(), lease_until: time::now() + 15m, lease: $held[2] }; };",
);

/// `GET /v1/doctor` as `debian:human`, and how many times it was asked. Each check gives the
/// database 500 ms or a second, and says so when that runs out: a right answer on a loaded
/// machine, and not the one a test is about, so it is asked again, for a minute at most.
async fn doctor(app: &axum::Router, peer: SocketAddr) -> (muster_api::DoctorReport, u32) {
    let started = Instant::now();
    let mut asked = 0;
    loop {
        asked += 1;
        let request = Request::builder()
            .uri("/v1/doctor")
            .extension(ConnectInfo(peer))
            .header("authorization", "Bearer debian-token")
            .header("muster-agent", "debian:human")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let report: muster_api::DoctorReport = serde_json::from_slice(&body).unwrap();
        let late = report.checks.iter().any(|row| {
            row.detail.contains("no answer within") || row.detail.contains("did not answer within")
        });
        if !late || started.elapsed() >= Duration::from_secs(60) {
            return (report, asked);
        }
    }
}

#[tokio::test]
async fn doctor_reads_live_definitions_and_metrics_count_authenticated_and_refused_requests() {
    let Some(server) = migrated(Storage::Memory).await else {
        return;
    };
    let opts = musterd_options(&server);
    let store = start_store(opts, FAST).await.unwrap();
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 7070));
    let config = config(bind, &format!("ws://{}", server.address()));
    let auth = Arc::new(Auth::for_config(whois(), &config, Arc::new(tokens())));
    let app = router(AppState::new(Arc::new(store), config), auth);
    let request = |uri, authenticated| {
        let mut builder = Request::builder().uri(uri).extension(ConnectInfo(bind));
        if authenticated {
            builder = builder.header("authorization", "Bearer debian-token");
            if uri != "/metrics" {
                builder = builder.header("muster-agent", "debian:human");
            }
        }
        app.clone().oneshot(builder.body(Body::empty()).unwrap())
    };
    let (clean, asked) = doctor(&app, bind).await;
    let claims = muster_api::DoctorCheck::StaleClaims;
    assert!(
        clean
            .checks
            .iter()
            .any(|row| row.check == claims && row.level == muster_api::CheckLevel::Ok),
        "{clean:?}",
    );
    assert!(
        clean
            .checks
            .iter()
            .any(|row| row.check == muster_api::DoctorCheck::PendingPushes
                && row.level == muster_api::CheckLevel::Ok
                && row.detail == "0 pushes owed; none given up in the last 24 h"),
        "{clean:?}",
    );
    let definitions = muster_api::DoctorCheck::SchemaDefinitions;
    assert!(
        clean
            .checks
            .iter()
            .any(|row| row.check == definitions && row.level == muster_api::CheckLevel::Ok)
    );

    server
        .sql_as(server.musterd().unwrap(), DRIFT_AND_CLAIMS)
        .await
        .unwrap();
    let (drifted, again) = doctor(&app, bind).await;
    let asked = asked + again;
    assert!(
        drifted.checks.iter().any(|row| row.check == claims
            && row.level == muster_api::CheckLevel::Warn
            && row
                .detail
                .ends_with(": doctor-1, doctor-3, doctor-4, doctor-6, doctor-7")),
        "{drifted:?}",
    );
    assert!(drifted.checks.iter().any(|row| row.check == definitions
        && row.level == muster_api::CheckLevel::Fail
        && row.detail.contains("stray")));

    assert_eq!(
        request("/v1/ready", false).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request("/metrics", false).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let response = request("/metrics", true).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body = std::str::from_utf8(&body).unwrap();
    assert!(
        body.contains(&format!(
            r#"muster_requests_total{{command="doctor",result="ok"}} {asked}"#
        )),
        "{body}"
    );
    assert!(
        body.contains(r#"muster_requests_total{command="ready",result="8"} 1"#),
        "{body}"
    );
    // A read that ran out of time isn't counted, and two reports had none.
    let reads = r#"muster_transaction_duration_seconds_count{operation="live_schema_drift"} "#;
    let reads = body.split_once(reads).and_then(|(_, rest)| {
        let count = rest.lines().next()?;
        count.parse::<u32>().ok()
    });
    assert!(reads.is_some_and(|n| (2..=asked).contains(&n)), "{body}");
}

// ---- Refused credentials: exit 78 without retrying ------------------------------------

#[test]
fn a_refused_sign_in_is_status_78_after_one_attempt() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let mut options = as_user(&proxy.address(), server.musterd().unwrap());
        options.credentials = Credentials::Database {
            username: "musterd".into(),
            password: Password::new("deliberately-wrong-password"),
        };
        // A try that runs out of time is retried, so none may on a loaded machine.
        options.transaction_timeout = Duration::from_secs(60);
        let error = tokio::time::timeout(Duration::from_secs(60), open_store(options, FAST))
            .await
            .expect("a refused sign-in ends startup instead of retrying")
            .unwrap_err();
        assert!(
            matches!(error, StartupError::SignInRejected(_)),
            "{error:?}"
        );
        assert_eq!(error.exit_code(), 78);
        assert_eq!(
            proxy.connections(),
            1,
            "only the rejected sign-in connected"
        );
    });
}

#[test]
fn the_binary_exits_78_on_refused_sign_in_and_names_the_user_and_password_file() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let url = format!("ws://{}", proxy.address());
        let wrong_password = "deliberately-wrong-password";
        let (status, log) = tokio::task::spawn_blocking(move || run_musterd(&url, wrong_password))
            .await
            .unwrap();
        assert_eq!(status.code(), Some(78), "{log}");
        assert!(log.contains("SurrealDB refused the sign-in"), "{log}");
        let refusal = log
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|event| event["fields"]["password_file"].is_string())
            .expect("the refusal names the password file");
        assert_eq!(refusal["fields"]["user"], "musterd", "{log}");
        assert!(
            refusal["fields"]["password_file"]
                .as_str()
                .unwrap()
                .ends_with("/credentials/musterd.pass"),
            "{log}"
        );
        assert!(
            !log.contains(wrong_password),
            "the password must stay secret"
        );
        assert!(!log.contains("can't connect to SurrealDB yet"), "{log}");
        assert!(
            !log.contains("\"message\":\"listening\""),
            "HTTP API never served: {log}"
        );
        assert_eq!(proxy.connections(), 1, "no retry: {log}");
    });
}

// ---- SurrealDB down at the start: retried --------------------------------------------

#[test]
fn an_unreachable_server_is_retried_until_it_answers() {
    runtime().block_on(async {
        let Some(mut server) = migrated(Storage::SurrealKv).await else {
            return;
        };
        server.kill().unwrap();
        let options = musterd_options(&server);
        let opening = tokio::spawn(open_store(options, FAST));
        // Down: the first attempts fail, and it keeps trying.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!opening.is_finished());
        server.restart().await.unwrap();
        let store = tokio::time::timeout(Duration::from_secs(60), opening)
            .await
            .expect("it connects once the server answers")
            .unwrap()
            .unwrap();
        check_schema(&store).await.unwrap();
    });
}

#[test]
fn a_port_that_refuses_is_retried_and_never_answers() {
    runtime().block_on(async {
        let port = RefusingPort::hold();
        let options = ConnectOptions::new(
            format!("ws://{}", port.addr()),
            NAMESPACE,
            DATABASE,
            Credentials::Database {
                username: "musterd".into(),
                password: Password::new("x"),
            },
        );
        let opening = open_store(options, FAST);
        assert!(
            tokio::time::timeout(Duration::from_millis(700), opening)
                .await
                .is_err(),
            "still retrying"
        );
    });
}

// ---- A store timeout during the start: exit 6 ----------------------------------------

#[test]
fn a_schema_check_that_times_out_is_status_6() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let store = open_store(as_user(&proxy.address(), server.musterd().unwrap()), FAST)
            .await
            .unwrap();
        // SurrealDB stops answering after the connection opened.
        proxy.drop_traffic();
        let started = Instant::now();
        let error = tokio::time::timeout(Duration::from_secs(60), check_schema(&store))
            .await
            .expect("the store gives up by itself")
            .unwrap_err();
        let took = started.elapsed();
        assert!(matches!(error, StartupError::Unavailable(_)), "{error:?}");
        assert_eq!(error.exit_code(), 6);
        // The store's own deadline, 2 s, ended it.
        assert!(took >= Duration::from_millis(1_900), "{took:?}");
        proxy.forward();
    });
}

#[test]
fn the_binary_exits_6_when_its_schema_check_gets_no_answer() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        // The answer to the schema check's table read is lost: the store has opened (the
        // version check also sends `INFO FOR DB`, so the needle is the table read's own), and
        // the check gets no answer: its connection is cut.
        proxy.lose_answer(ProxyRequest::surreal_query(" STRUCTURE;"));
        let url = format!("ws://{}", proxy.address());
        let password = server.musterd().unwrap().password.clone();
        let (status, log) = tokio::task::spawn_blocking(move || run_musterd(&url, &password))
            .await
            .unwrap();
        assert_eq!(proxy.lost_answers().len(), 1, "{log}");
        assert_eq!(status.code(), Some(6), "{log}");
        assert!(log.contains("musterd can't serve"), "{log}");
        assert!(log.contains("the database didn't answer"), "{log}");
        assert!(log.contains("connected to SurrealDB"), "{log}");
        assert!(
            !log.contains("\"message\":\"listening\""),
            "HTTP API never served: {log}"
        );
    });
}

// ---- The clock guard over the real feed ----------------------------------------------

fn rsp<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 201,
        content_type: "application/json".into(),
        body: b"{}".to_vec(),
    }
}

#[test]
fn a_write_is_refused_while_the_clock_is_behind_the_feed_and_served_after() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let store = Arc::new(start_store(musterd_options(&server), FAST).await.unwrap());
        // `musterd`'s clock, `offset` ms from the wall clock.
        let offset = Arc::new(AtomicI64::new(0));
        let shift = Arc::clone(&offset);
        let clock = Arc::new(move || {
            Timestamp::now() + SignedDuration::from_millis(shift.load(Ordering::SeqCst))
        });
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 7070));
        let state =
            AppState::new(Arc::clone(&store), config(bind, "ws://unused")).with_clock(clock);
        let auth = Arc::new(Auth::for_config(
            whois(),
            state.config(),
            Arc::new(tokens()),
        ));
        let app = router(state.clone(), auth);

        // A project and a task, so the feed holds a commit at the wall clock.
        let ctx = |key: &str| WriteContext {
            agent: "debian:orch".parse().unwrap(),
            idempotency: key.parse().unwrap(),
            request_hash: RequestHash([7; 32]),
            now: Timestamp::now(),
        };
        let _ = store
            .create_project(
                &ctx("p"),
                "uwb".parse().unwrap(),
                "UWB".parse().unwrap(),
                &rsp,
            )
            .await
            .unwrap();
        let new = NewTask {
            project: "uwb".parse().unwrap(),
            title: Title::new("in the feed").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: std::collections::BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let _ = store.create_task(&ctx("t"), new, &rsp).await.unwrap();

        let write = |key: &str| {
            let mut request = Request::post("/v1/tasks")
                .header(header::AUTHORIZATION, "Bearer debian-token")
                .header(header::CONTENT_TYPE, "application/json")
                .header("muster-agent", "debian:orch")
                .header("idempotency-key", format!("\"{key}\""))
                .body(Body::from(r#"{"project": "uwb", "title": "a write"}"#))
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 40000))));
            app.clone().oneshot(request)
        };

        // Ten seconds back: behind the task's commit.
        offset.store(-10_000, Ordering::SeqCst);
        let check = reaper::check_clock(&state).await.unwrap().check;
        assert!(
            matches!(check, ClockCheck::Behind { by } if by > SignedDuration::from_secs(9)),
            "{check:?}"
        );
        assert_eq!(state.vitals().clock(), ClockState::BehindFeed);
        let refused = write("k1").await.unwrap();
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()[header::RETRY_AFTER], "1");
        let body = refused.into_body().collect().await.unwrap().to_bytes();
        let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(problem["code"], 5, "{problem}");

        // Back to the wall clock, a moment on: in step, and the write goes through.
        offset.store(0, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(
            reaper::check_clock(&state).await.unwrap().check,
            ClockCheck::Ahead
        );
        assert_eq!(state.vitals().clock(), ClockState::InStep);
        let accepted = write("k2").await.unwrap();
        assert_eq!(accepted.status(), StatusCode::CREATED);
    });
}

// ---- Fresh host with no machine-token file -------------------------------------------

/// Kills and reaps a spawned `musterd` process when dropped, so a panicking test leaves
/// no child behind.
struct ChildGuard(Child);

impl ChildGuard {
    fn stop(mut self) -> String {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let mut log = String::new();
        if let Some(mut stderr) = self.0.stderr.take() {
            let _ = stderr.read_to_string(&mut log);
        }
        log
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn status_over(stream: &mut (impl std::io::Read + std::io::Write), token: &str) -> String {
    write!(
        stream,
        "GET /v1/status HTTP/1.1\r\nHost: musterd\r\nConnection: close\r\n\
         Authorization: Bearer {token}\r\nMuster-Agent: debian:human\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

#[test]
fn peer_check_local_starts_with_no_token_and_accepts_the_first_one_rotated() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let url = format!("ws://{}", server.address());
        let password = server.musterd().unwrap().password.clone();
        tokio::task::spawn_blocking(move || {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let tokens_path = dir.path().join("state/machine-tokens.toml");
            assert!(!tokens_path.parent().unwrap().exists());
            let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, block_port()));
            let config = dir.path().join("musterd.toml");
            let sandbox = Sandbox::new(dir.path());
            let api_socket = sandbox.home().join("api/muster.sock");
            let settings = config_text(bind, &url, &tokens_path).replace(
                r#"allowed_peers = ["host-a"]"#,
                "peer_check = \"local\"\nsocket = \"~/api/muster.sock\"",
            );
            std::fs::write(&config, settings).unwrap();
            let credentials = dir.path().join("credentials");
            std::fs::create_dir(&credentials).unwrap();
            write_secret(&credentials.join("musterd.pass"), format!("{password}\n"));

            let mut child = ChildGuard(
                sandbox
                    .command(env!("CARGO_BIN_EXE_musterd"))
                    .arg("--config")
                    .arg(&config)
                    .arg("serve")
                    .env("CREDENTIALS_DIRECTORY", &credentials)
                    .env("RUST_LOG", "info")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );

            wait_until_ready(bind, &mut child);
            let admin_dir = sandbox.runtime_dir().join("musterd");
            assert_eq!(std::fs::metadata(admin_dir).unwrap().mode() & 0o777, 0o700);
            assert!(
                !tokens_path.exists(),
                "starting with no token file writes none until the first rotation"
            );

            let rotate = run_admin_cli(&config, &sandbox, &["admin", "token", "rotate", "debian"]);
            let stderr = String::from_utf8_lossy(&rotate.stderr);
            assert!(rotate.status.success(), "{stderr}");
            let stdout = String::from_utf8(rotate.stdout).unwrap();
            let token = stdout.strip_suffix('\n').unwrap();
            assert_eq!(token.len(), 64, "{stdout:?}");
            assert!(
                token
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{stdout:?}"
            );

            let mode = std::fs::metadata(&tokens_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
            let loaded = musterd::admin::load_machine_tokens(&tokens_path).unwrap();
            assert_eq!(
                loaded.verify(token),
                Some("debian".parse().unwrap()),
                "the first rotated token was saved and loads back"
            );

            let mut tcp = TcpStream::connect(bind).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
            let mut unix = StdUnixStream::connect(api_socket).unwrap();
            unix.set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            for reply in [status_over(&mut tcp, token), status_over(&mut unix, token)] {
                assert_eq!(reply.split_whitespace().nth(1), Some("200"), "{reply}");
                assert_eq!(
                    header_of(&reply, "muster-schema-version"),
                    Some(muster_store::schema::latest().0.to_string()),
                    "{reply}"
                );
            }

            let _log = child.stop();
        })
        .await
        .unwrap();
    });
}

#[test]
fn an_invalid_existing_token_file_still_prevents_startup() {
    let dir = tempfile::tempdir().unwrap();
    let tokens_path = dir.path().join("machine-tokens.toml");
    std::fs::write(&tokens_path, "[machines]\nmac = \"not-a-hash\"\n").unwrap();
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, block_port()));
    let config = dir.path().join("musterd.toml");
    std::fs::write(&config, config_text(bind, "ws://127.0.0.1:1", &tokens_path)).unwrap();
    let credentials = dir.path().join("credentials");
    std::fs::create_dir(&credentials).unwrap();
    write_secret(&credentials.join("musterd.pass"), "secret\n");

    let output = Sandbox::new(dir.path())
        .command(env!("CARGO_BIN_EXE_musterd"))
        .arg("--config")
        .arg(&config)
        .arg("serve")
        .env("CREDENTIALS_DIRECTORY", &credentials)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("reading the machine-token file"),
        "{stderr}"
    );
}

#[test]
fn musterd_serve_refuses_a_password_file_others_may_read_and_says_chmod_600() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let tokens_path = dir.path().join("machine-tokens.toml");
    let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, block_port()));
    let config = dir.path().join("musterd.toml");
    std::fs::write(&config, config_text(bind, "ws://127.0.0.1:1", &tokens_path)).unwrap();
    let credentials = dir.path().join("credentials");
    std::fs::create_dir(&credentials).unwrap();
    let password = credentials.join("musterd.pass");
    write_secret(&password, "s3cret\n");
    std::fs::set_permissions(&password, std::fs::Permissions::from_mode(0o644)).unwrap();

    let output = Sandbox::new(dir.path())
        .command(env!("CARGO_BIN_EXE_musterd"))
        .arg("--config")
        .arg(&config)
        .arg("serve")
        .env("CREDENTIALS_DIRECTORY", &credentials)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("mode 0644"), "{stderr}");
    assert!(
        stderr.contains(&format!("chmod 600 {}", password.display())),
        "{stderr}"
    );
    assert!(!stderr.contains("s3cret"), "password leaked in {stderr}");
}

#[test]
fn musterd_serve_refuses_invalid_password_files_before_connecting() {
    for (label, contents, expected) in [
        ("two newlines", "s3cret\n\n", "control character"),
        ("control character", "s3c\tret\n", "control character"),
        ("empty", "\n", "is empty"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let tokens_path = dir.path().join("machine-tokens.toml");
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, block_port()));
        let config = dir.path().join("musterd.toml");
        std::fs::write(&config, config_text(bind, "ws://127.0.0.1:1", &tokens_path)).unwrap();
        let credentials = dir.path().join("credentials");
        std::fs::create_dir(&credentials).unwrap();
        write_secret(&credentials.join("musterd.pass"), contents);

        let output = Sandbox::new(dir.path())
            .command(env!("CARGO_BIN_EXE_musterd"))
            .arg("--config")
            .arg(&config)
            .arg("serve")
            .env("CREDENTIALS_DIRECTORY", &credentials)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{label}: {stderr}");
        assert!(stderr.contains(expected), "{label}: {stderr}");
        assert!(
            !stderr.contains("s3cret") && !stderr.contains("s3c\tret"),
            "{label}: password leaked in {stderr}"
        );
    }
}

// ---- Admin socket during startup -----------------------------------------------------

fn wait_for_admin_socket(socket_path: &Path, child: &mut ChildGuard) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("musterd exited early ({status})");
        }
        if StdUnixStream::connect(socket_path).is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "admin socket {} never started answering",
            socket_path.display()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn run_admin_cli(config: &Path, sandbox: &Sandbox, args: &[&str]) -> std::process::Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_musterd"))
        .arg("--config")
        .arg(config)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn wait_for_tcp_listener(bind: SocketAddr, child: &mut ChildGuard) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("musterd exited early ({status})");
        }
        if TcpStream::connect_timeout(&bind, Duration::from_millis(100)).is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "musterd never started listening on {bind}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until `/readyz` answers 200. The listener accepts connections before then:
/// `/readyz` answers 503 until the clock guard's first reading (ADR 0004).
fn wait_until_ready(bind: SocketAddr, child: &mut ChildGuard) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("musterd exited early ({status})");
        }
        let answer = readyz(bind);
        if answer == Some(200) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "/readyz on {bind} never answered 200; last: {answer:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

async fn wait_for_lock_claim(log_path: &Path, child: &mut ChildGuard, timeout: Duration) -> String {
    wait_for_startup_log(
        log_path,
        child,
        &["the admin socket lock is held", "admin socket listening"],
        timeout,
    )
    .await
}

async fn wait_for_startup_log(
    log_path: &Path,
    child: &mut ChildGuard,
    messages: &[&str],
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let log = std::fs::read_to_string(log_path).unwrap();
        if messages.iter().any(|message| log.contains(message)) {
            return log;
        }
        assert!(child.0.try_wait().unwrap().is_none(), "{log}");
        assert!(
            Instant::now() < deadline,
            "musterd never logged any of {messages:?}: {log}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[test]
fn during_a_slow_start_migrate_is_refused_and_socket_commands_answer_starting() {
    runtime().block_on(async {
        let Some(mut server) = migrated(Storage::SurrealKv).await else {
            return;
        };
        let url = format!("ws://{}", server.address());
        let musterd_pw = server.musterd().unwrap().password.clone();
        let admin_pw = server.muster_admin().unwrap().password.clone();
        // Stop SurrealDB before musterd starts so musterd stays in its slow-start
        // retry loop while holding the admin socket.
        server.kill().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let tokens_path = dir.path().join("state/machine-tokens.toml");
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, block_port()));
        let config = dir.path().join("musterd.toml");
        std::fs::write(&config, config_text(bind, &url, &tokens_path)).unwrap();
        write_secret(&dir.path().join("admin.pass"), format!("{admin_pw}\n"));
        let credentials = dir.path().join("credentials");
        std::fs::create_dir(&credentials).unwrap();
        write_secret(&credentials.join("musterd.pass"), format!("{musterd_pw}\n"));
        let sandbox = Sandbox::new(dir.path());

        // Leave a stale socket behind: musterd must replace it before connecting.
        let socket_path = sandbox.admin_socket();
        std::fs::create_dir_all(socket_path.parent().unwrap()).unwrap();
        drop(StdUnixListener::bind(&socket_path).unwrap());
        assert!(socket_path.exists());

        let mut child = ChildGuard(
            sandbox
                .command(env!("CARGO_BIN_EXE_musterd"))
                .arg("--config")
                .arg(&config)
                .arg("serve")
                .env("CREDENTIALS_DIRECTORY", &credentials)
                .env("RUST_LOG", "info")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );

        let socket_for_wait = socket_path.clone();
        child = tokio::task::spawn_blocking(move || {
            wait_for_admin_socket(&socket_for_wait, &mut child);
            child
        })
        .await
        .unwrap();

        // Commands needing musterd stopped see it running (exit 1); socket commands get
        // exit 6 ("starting") without touching exports or machine-tokens.toml.
        let (cfg, run) = (config.clone(), sandbox.clone());
        tokio::task::spawn_blocking(move || {
            for args in [
                &["admin", "migrate"][..],
                &["admin", "expire-all", "--direct"][..],
            ] {
                let output = run_admin_cli(&cfg, &run, args);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(1), "{stderr}");
                assert!(stderr.contains("stop `musterd` first"), "{stderr}");
            }
            for args in [
                &["admin", "expire-all"][..],
                &["admin", "token", "rotate", "debian"][..],
            ] {
                let output = run_admin_cli(&cfg, &run, args);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(6), "{stderr}");
                assert!(stderr.contains("starting"), "{stderr}");
            }
        })
        .await
        .unwrap();
        assert!(!sandbox.home().join(".local/share/muster/exports").exists());
        assert!(!tokens_path.exists());

        // Bring SurrealDB back: musterd finishes connecting and transitions the same
        // socket to ready so `token rotate` succeeds.
        server.restart().await.unwrap();
        let (cfg, run) = (config.clone(), sandbox.clone());
        child = tokio::task::spawn_blocking(move || {
            wait_for_tcp_listener(bind, &mut child);
            let rotate = run_admin_cli(&cfg, &run, &["admin", "token", "rotate", "debian"]);
            let stderr = String::from_utf8_lossy(&rotate.stderr);
            assert!(rotate.status.success(), "{stderr}");
            child
        })
        .await
        .unwrap();
        assert!(tokens_path.exists());
        let _log = child.stop();
    });
}

#[test]
fn musterd_waits_for_a_running_migrate_before_serving() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        // Hold the real migration at its own schema version check, after the export completed:
        // the second such read, since the first is for the export's name, before it.
        let (proxy, gate) = FaultProxy::start_gated(
            server.addr(),
            ProxyRequest::surreal_query("applied_at FROM schema_migration"),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, block_port()));
        let config = dir.path().join("musterd.toml");
        let tokens = dir.path().join("machine-tokens.toml");
        let sandbox = Sandbox::new(dir.path());
        let socket_path = sandbox.admin_socket();
        let password = &server.muster_admin().unwrap().password;
        write_secret(&dir.path().join("admin.pass"), format!("{password}\n"));
        std::fs::write(
            &config,
            config_text(bind, &format!("ws://{}", proxy.address()), &tokens),
        )
        .unwrap();
        let mut migration =
            tokio::process::Command::from(sandbox.command(env!("CARGO_BIN_EXE_musterd")));
        let mut migration = migration
            .arg("--config")
            .arg(&config)
            .args(["admin", "migrate"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let reached_schema = tokio::time::timeout(Duration::from_secs(15), async {
            for read in 1..=2 {
                while gate.arrived() < read {
                    if migration.try_wait().unwrap().is_some() {
                        return false;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                if read == 1 {
                    gate.release(1);
                }
            }
            true
        })
        .await
        .expect("migrate never checked the schema");
        if !reached_schema {
            let output = migration.wait_with_output().await.unwrap();
            panic!(
                "migrate exited before checking the schema: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        // Serve connects straight to SurrealDB, so only the admin lock can keep it waiting.
        std::fs::write(
            &config,
            config_text(bind, &format!("ws://{}", server.address()), &tokens),
        )
        .unwrap();
        let password = &server.musterd().unwrap().password;
        write_secret(&dir.path().join("musterd.pass"), format!("{password}\n"));
        let log_path = dir.path().join("musterd.log");
        let mut child = ChildGuard(
            sandbox
                .command(env!("CARGO_BIN_EXE_musterd"))
                .arg("--config")
                .arg(&config)
                .arg("serve")
                .env("CREDENTIALS_DIRECTORY", dir.path())
                .env("RUST_LOG", "info")
                .stdin(Stdio::null())
                .stderr(File::create(&log_path).unwrap())
                .spawn()
                .unwrap(),
        );
        let log = wait_for_lock_claim(&log_path, &mut child, Duration::from_secs(15)).await;
        assert!(
            log.contains("the admin socket lock is held by an admin command"),
            "{log}"
        );
        assert!(!socket_path.exists(), "{log}");
        assert!(TcpStream::connect_timeout(&bind, Duration::from_millis(100)).is_err());

        gate.release(1);
        let output = tokio::time::timeout(Duration::from_secs(15), migration.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("the database is up to date"));
        wait_for_tcp_listener(bind, &mut child);
    });
}

#[test]
fn a_second_musterd_waits_for_a_live_socket_before_connecting_to_surrealdb() {
    const LISTENING: &str = r#""message":"listening""#;

    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let url = format!("ws://{}", proxy.address());
        let password = server.musterd().unwrap().password.clone();

        let dir = tempfile::tempdir().unwrap();
        let tokens_path = dir.path().join("state/machine-tokens.toml");
        let credentials = dir.path().join("credentials");
        std::fs::create_dir(&credentials).unwrap();
        write_secret(&credentials.join("musterd.pass"), format!("{password}\n"));
        let sandbox = Sandbox::new(dir.path());
        let socket_path = sandbox.admin_socket();
        let serve = |name: &str, database_url: &str| {
            // Let the kernel assign each HTTP port. Read readiness from the child's own
            // log, since a TCP probe on a preselected port could reach another test.
            let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
            let config = dir.path().join(format!("{name}.toml"));
            std::fs::write(&config, config_text(bind, database_url, &tokens_path)).unwrap();
            let log = dir.path().join(format!("{name}.log"));
            let child = sandbox
                .command(env!("CARGO_BIN_EXE_musterd"))
                .arg("--config")
                .arg(&config)
                .arg("serve")
                .env("CREDENTIALS_DIRECTORY", &credentials)
                .env("RUST_LOG", "info")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(File::create(&log).unwrap())
                .spawn()
                .unwrap();
            (ChildGuard(child), log)
        };

        // A real daemon holds the lock. It connects directly, so the proxy below sees
        // only the second daemon's connections.
        let startup_guard = Duration::from_secs(60);
        let direct_url = format!("ws://{}", server.address());
        let (mut first, first_log) = serve("first", &direct_url);
        wait_for_startup_log(&first_log, &mut first, &[LISTENING], startup_guard).await;
        let lock = File::open(socket_path.with_added_extension("lock")).unwrap();
        assert!(matches!(
            lock.try_lock_shared(),
            Err(TryLockError::WouldBlock)
        ));
        let original_inode = std::fs::symlink_metadata(&socket_path).unwrap().ino();

        let (mut child, log_path) = serve("second", &url);

        // Observe the claim attempt before testing that it could not take the socket.
        let log = wait_for_lock_claim(&log_path, &mut child, startup_guard).await;
        assert!(first.0.try_wait().unwrap().is_none());
        assert!(child.0.try_wait().unwrap().is_none());
        assert_eq!(
            std::fs::symlink_metadata(&socket_path).unwrap().ino(),
            original_inode,
            "a live admin socket is never replaced: {log}"
        );
        assert!(log.contains("the admin socket lock is held"), "{log}");
        assert_eq!(
            proxy.connections(),
            0,
            "musterd waits for the live admin socket before connecting to SurrealDB"
        );

        // Killing the first daemon releases its lock and leaves the stale socket behind.
        // The second can now take over and connect to SurrealDB.
        let _log = first.stop();
        let log = wait_for_startup_log(&log_path, &mut child, &[LISTENING], startup_guard).await;
        assert!(proxy.connections() >= 1, "{log}");
    });
}

#[test]
fn a_failed_startup_removes_the_admin_socket_before_exiting() {
    runtime().block_on(async {
        let Some(server) = migrated(Storage::Memory).await else {
            return;
        };
        let url = format!("ws://{}", server.address());
        tokio::task::spawn_blocking(move || {
            let dir = tempfile::tempdir().unwrap();
            let tokens_path = dir.path().join("state/machine-tokens.toml");
            let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, block_port()));
            let config = dir.path().join("musterd.toml");
            std::fs::write(&config, config_text(bind, &url, &tokens_path)).unwrap();
            let credentials = dir.path().join("credentials");
            std::fs::create_dir(&credentials).unwrap();
            write_secret(&credentials.join("musterd.pass"), "wrong-password\n");
            let sandbox = Sandbox::new(dir.path());
            let socket_path = sandbox.admin_socket();

            let output = sandbox
                .command(env!("CARGO_BIN_EXE_musterd"))
                .arg("--config")
                .arg(&config)
                .arg("serve")
                .env("CREDENTIALS_DIRECTORY", &credentials)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(78), "{stderr}");
            assert!(
                !socket_path.exists(),
                "admin socket must be removed before musterd exits on startup failure"
            );
        })
        .await
        .unwrap();
    });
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
