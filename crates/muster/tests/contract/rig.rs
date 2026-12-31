//! The contract tests' rig: `musterd`'s real router over T0's `MemStore`, served on a
//! loopback port, and the real `muster` binary run against it.
//!
//! Where the commands' own tests (`commands/shared/testing.rs`) run the command line
//! in-process, these run the binary, so what is checked is what an agent gets: the bytes
//! on stdout and stderr, and the exit code.
//!
//! The server's clock is a stopped `MemClock`, moved on by 10 ms before every run, which
//! is what `check_clock` needs after a write (#29's audit). Everything the server makes
//! is therefore the same on every run, except the claim tokens, which are random.

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use std::time::Duration;

use jiff::SignedDuration;
use muster_store::{
    ConnectOptions, Connection, Credentials, Password, Store, SurrealStore, migrate,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use musterd::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use musterd::config::Config;
use musterd::{AppState, Backoff, serve, start_store};

use super::ending::end_helpers;

/// The machine token the rig's machine, `mac`, presents.
pub(crate) const MACHINE_TOKEN: &str = "rig-machine-token-0123456789";
const OWNER: UserId = UserId(1001);
const PC: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 1);

/// Whether the commands' requests go through the connection helper. These tests are built twice,
/// as `contract` and as `contract_helper`, and must hold in both.
pub(crate) const THROUGH_HELPER: bool =
    matches!(env!("CARGO_CRATE_NAME").as_bytes(), b"contract_helper");

/// What one run of the binary did.
#[derive(Debug)]
pub(crate) struct Run {
    /// The exit code.
    pub(crate) code: i32,
    /// Standard output.
    pub(crate) stdout: String,
    /// Standard error.
    pub(crate) stderr: String,
}

impl Run {
    /// Stdout as the one JSON document a command prints with `--json`: one line, ending
    /// in a newline.
    #[track_caller]
    pub(crate) fn document(&self) -> serde_json::Value {
        assert_eq!(self.code, 0, "{self:?}");
        assert!(self.stderr.is_empty(), "{self:?}");
        one_line(&self.stdout)
    }

    /// Stderr as the problem object a failing command prints with `--json`.
    #[track_caller]
    pub(crate) fn problem(&self) -> serde_json::Value {
        assert_ne!(self.code, 0, "{self:?}");
        assert!(self.stdout.is_empty(), "{self:?}");
        one_line(&self.stderr)
    }
}

#[track_caller]
fn one_line(text: &str) -> serde_json::Value {
    let body = text
        .strip_suffix('\n')
        .unwrap_or_else(|| panic!("no newline: {text:?}"));
    assert!(!body.contains('\n'), "more than one line: {text:?}");
    serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {text:?}"))
}

/// What the rig's server keeps its tasks in.
#[derive(Debug)]
enum Backend {
    /// T0's `MemStore`, which keeps no procedures.
    Mem(Arc<MemStore>),
    /// The real store on a throwaway SurrealDB 4.0.1, which `muster procedure`, `step` and
    /// `decision` need: the server lives as long as the rig.
    Surreal {
        #[expect(dead_code, reason = "held so the database lives as long as the rig")]
        server: Box<ScratchServer>,
        store: Arc<SurrealStore>,
    },
}

/// A server, a clock and a throwaway home for the binary.
#[derive(Debug)]
pub(crate) struct Rig {
    /// Runs the server for as long as the rig lives.
    runtime: tokio::runtime::Runtime,
    server: String,
    clock: MemClock,
    store: Backend,
    /// The helper the commands go through, with [`THROUGH_HELPER`].
    helper: Option<Child>,
    home: tempfile::TempDir,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(helper) = &mut self.helper {
            let _ = helper.kill();
            let _ = helper.wait();
            // One that couldn't connect, as to a server that isn't there, has ended, and a later
            // command has started another.
            let config = self.home.path().join("muster");
            end_helpers(&self.state().join("muster/helper"), &config);
        }
    }
}

impl Rig {
    /// A server on a free loopback port, and a home whose `config.toml` points at it.
    pub(crate) fn new() -> Self {
        Self::mem(None)
    }

    /// A loopback server with a search index in the test's scratch directory.
    pub(crate) fn indexed(index: &Path) -> Self {
        Self::mem(Some(index))
    }

    fn mem(index: Option<&Path>) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let clock = MemClock::new("2026-11-24T00:00:00Z".parse().unwrap());
        let store = Arc::new(MemStore::new(clock.clone()));
        let addr = serve_on_loopback(&runtime, &clock, Arc::clone(&store), index);
        Self::serving(runtime, clock, addr, Backend::Mem(store))
    }

    /// The same over the real store, on a migrated throwaway SurrealDB 4.0.1, for the
    /// procedure commands, which `MemStore` doesn't keep. `None` without a `surreal` binary,
    /// unless `MUSTER_REQUIRE_SURREAL=1`, which makes that a failure.
    pub(crate) fn surreal() -> Option<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let clock = MemClock::new("2026-11-24T00:00:00Z".parse().unwrap());
        let server = runtime.block_on(ScratchServer::start_or_skip(Storage::Memory))?;
        let login = |login: &Login| {
            muster_testkit::surreal::patient(ConnectOptions::new(
                format!("ws://{}", server.address()),
                NAMESPACE,
                DATABASE,
                Credentials::Database {
                    username: login.username.clone(),
                    password: Password::new(login.password.clone()),
                },
            ))
        };
        let store = runtime.block_on(async {
            let admin = Connection::open(&login(server.muster_admin().unwrap()))
                .await
                .unwrap();
            let _ = migrate::migrate(&admin).await.unwrap();
            let backoff = Backoff {
                first: Duration::from_millis(50),
                max: Duration::from_millis(200),
            };
            start_store(login(server.musterd().unwrap()), backoff)
                .await
                .unwrap()
        });
        let store = Arc::new(store);
        let addr = serve_on_loopback(&runtime, &clock, Arc::clone(&store), None);
        let server = Box::new(server);
        Some(Self::serving(
            runtime,
            clock,
            addr,
            Backend::Surreal { server, store },
        ))
    }

    fn serving(
        runtime: tokio::runtime::Runtime,
        clock: MemClock,
        addr: SocketAddr,
        store: Backend,
    ) -> Self {
        let mut rig = Self {
            runtime,
            server: format!("http://{addr}"),
            clock,
            store,
            helper: None,
            home: tempfile::tempdir().unwrap(),
        };
        rig.point_at(&rig.server, MACHINE_TOKEN);
        std::fs::create_dir_all(rig.work()).unwrap();
        if THROUGH_HELPER {
            rig.start_helper();
        }
        rig
    }

    /// Where a command that is given this rig's home, and nothing else, finds its helper: the
    /// rig's own, whatever environment a test runs the command in.
    pub(crate) fn state(&self) -> PathBuf {
        self.home.path().join(".local/state")
    }

    /// Starts the helper of this rig's home and waits until it listens.
    fn start_helper(&mut self) {
        let log = std::fs::File::create(self.home.path().join("helper.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_muster"))
            .args(["helper", "--verbose"])
            .env_clear()
            .env("XDG_CONFIG_HOME", self.home.path())
            .env("HOME", self.home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        self.helper = Some(child);
        let socket = self.state().join("muster/helper/helper.sock");
        let began = std::time::Instant::now();
        while std::os::unix::net::UnixStream::connect(&socket).is_err() {
            assert!(began.elapsed() < Duration::from_mins(1), "no helper");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The requests the helper has forwarded, a line each.
    pub(crate) fn forwarded(&self) -> Vec<String> {
        std::fs::read_to_string(self.home.path().join("helper.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Writes a lease warning and a `health` notice into `agent`'s inbox, as the notifier
    /// would: the rig serves the routes, not the notifier.
    pub(crate) fn notices_for(&self, agent: &str) {
        let now = self.clock.now();
        let notice = |kind, task: Option<&str>, source: String, health| muster_core::NewNotice {
            agent: agent.parse().unwrap(),
            kind,
            task: task.map(|t| t.parse().unwrap()),
            event: None,
            source,
            created_at: now,
            health,
            detail: None,
        };
        let until = now + jiff::SignedDuration::from_mins(4);
        let Backend::Mem(store) = &self.store else {
            panic!("the rig writes notices into MemStore only");
        };
        let _ = store.deliver(vec![
            notice(
                muster_core::NoticeKind::LeaseExpiring,
                Some("uwb-1"),
                until.to_string(),
                None,
            ),
            notice(
                muster_core::NoticeKind::Health,
                None,
                format!("notifier_lag@{now}"),
                Some(muster_core::HealthChange {
                    check: "notifier_lag".into(),
                    level: muster_core::HealthLevel::Warn,
                    was: muster_core::HealthLevel::Ok,
                    detail: "p95 22 s (120 notices)".into(),
                }),
            ),
        ]);
    }

    /// Writes a `step` notice about `task` into `agent`'s inbox on the real store, as the
    /// notifier would.
    pub(crate) fn step_notice_for(&self, agent: &str, task: &str) {
        let Backend::Surreal { store, .. } = &self.store else {
            panic!("a rig over MemStore has `notices_for`");
        };
        let notice = muster_core::NewNotice {
            agent: agent.parse().unwrap(),
            kind: muster_core::NoticeKind::Step,
            task: Some(task.parse().unwrap()),
            event: None,
            source: "a test".into(),
            created_at: self.clock.now(),
            health: None,
            detail: Some(muster_core::NoticeDetail::new("pr: build → ci")),
        };
        let written = self.runtime.block_on(store.write_notices(vec![notice]));
        assert_eq!(written.unwrap().len(), 1);
    }

    /// The server's clock.
    pub(crate) fn now(&self) -> jiff::Timestamp {
        self.clock.now()
    }

    /// The rig's own server, `http://127.0.0.1:PORT`.
    pub(crate) fn server(&self) -> &str {
        &self.server
    }

    /// Points the binary at `server`, presenting `token`.
    pub(crate) fn point_at(&self, server: &str, token: &str) {
        let dir = self.home.path().join("muster");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            format!(
                "server = \"{server}\"\nmachine = \"mac\"\n{}",
                // The rig's servers are on loopback, which goes directly otherwise.
                if THROUGH_HELPER {
                    "helper = \"always\"\n"
                } else {
                    ""
                }
            ),
        )
        .unwrap();
        let file = dir.join("token");
        std::fs::write(&file, token).unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
    }

    /// `XDG_CONFIG_HOME`, the directory with `muster/config.toml` in it.
    pub(crate) fn config_home(&self) -> &str {
        self.home.path().to_str().unwrap()
    }

    /// The directory commands run in. Not a repository until [`Rig::init_repo`].
    pub(crate) fn work(&self) -> PathBuf {
        let dir = self.home.path().join("work");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    /// Makes the working directory a repository, with an `origin` remote.
    pub(crate) fn init_repo(&self, origin: &str) {
        for args in [&["init", "-q"][..], &["remote", "add", "origin", origin]] {
            let status = Command::new("git")
                .arg("-C")
                .arg(self.work())
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
    }

    /// Moves the server's clock on.
    pub(crate) fn advance(&self, by: SignedDuration) {
        self.clock.advance(by).unwrap();
    }

    /// Runs `muster args`: no standard input, an empty environment but the rig's own
    /// directories.
    pub(crate) fn run(&self, args: &[&str]) -> Run {
        self.run_with(args, "", &[])
    }

    /// Runs `muster args` with `stdin` and `env` set besides the rig's own variables; an
    /// entry with an empty value removes that variable.
    pub(crate) fn run_with(&self, args: &[&str], stdin: &str, env: &[(&str, &str)]) -> Run {
        let mut command = Command::new(env!("CARGO_BIN_EXE_muster"));
        command.args(args);
        self.finish(command, stdin, env)
    }

    /// Runs `muster args` in a working directory that has been removed under it.
    pub(crate) fn run_in_removed_directory(&self, args: &[&str]) -> Run {
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "mkdir gone && cd gone && rmdir ../gone && exec \"$0\" \"$@\"",
                env!("CARGO_BIN_EXE_muster"),
            ])
            .args(args);
        self.finish(command, "", &[])
    }

    /// Runs `muster args` with `fd3` on descriptor 3, as a caller hands the claim token
    /// to `--token-fd 3`: the binary's standard input is empty.
    pub(crate) fn run_with_fd3(&self, args: &[&str], fd3: &str) -> Run {
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "exec \"$0\" \"$@\" 3<&0 0</dev/null",
                env!("CARGO_BIN_EXE_muster"),
            ])
            .args(args);
        self.finish(command, fd3, &[])
    }

    fn finish(&self, mut command: Command, stdin: &str, env: &[(&str, &str)]) -> Run {
        self.advance(SignedDuration::from_millis(10));
        command
            .env_clear()
            // `git`, for the repo-mapping lookup.
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path())
            .env("XDG_CACHE_HOME", self.home.path().join("cache"));
        for (name, value) in env {
            if value.is_empty() {
                command.env_remove(name);
            } else {
                command.env(name, value);
            }
        }
        if THROUGH_HELPER && env.iter().any(|(name, _)| *name == "HOME") {
            // Still this rig's helper, which nothing else would end.
            command.env("XDG_STATE_HOME", self.state());
        }
        let mut child = command
            .current_dir(self.work())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        Run {
            code: out.status.code().expect("the binary ended by a signal"),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        }
    }

    /// Runs `muster --json args`, which must succeed, and its document.
    #[track_caller]
    pub(crate) fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        self.run(&all).document()
    }

    /// Adds project `key`.
    #[track_caller]
    pub(crate) fn add_project(&self, key: &str) {
        self.json(&["project", "add", key, "--name", &key.to_uppercase()]);
    }

    /// Creates a task in `project`; its id.
    #[track_caller]
    pub(crate) fn create(&self, project: &str, title: &str) -> String {
        let task = self.json(&["--project", project, "create", title]);
        task["id"].as_str().unwrap().to_owned()
    }

    /// Claims `id` as `agent`; the claim's token.
    #[track_caller]
    pub(crate) fn claim(&self, agent: &str, id: &str) -> String {
        let answer = self.json(&["--agent", agent, "claim", id]);
        answer["token"].as_str().unwrap().to_owned()
    }
}

/// Serves `musterd`'s router over `store` on a loopback port.
fn serve_on_loopback<S: Store + 'static>(
    runtime: &tokio::runtime::Runtime,
    clock: &MemClock,
    store: Arc<S>,
    index: Option<&Path>,
) -> SocketAddr {
    let mut config = Config::parse(
        r#"
bind = "100.64.0.1:7070"
allowed_peers = ["host-b", "host-a"]
machine_tokens = "/home/me/.local/state/musterd/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
"#,
        Path::new("musterd.toml"),
        None,
    )
    .unwrap();
    config.search_index = index.map(Path::to_path_buf);
    let auth = Arc::new(Auth::for_config(
        FixedPeers::new()
            .with(IpAddr::V4(PC), "host-a", Some(OWNER))
            .with(IpAddr::V4(Ipv4Addr::LOCALHOST), "host-b", Some(OWNER)),
        &config,
        Arc::new(MachineTokens::new([(
            "mac".parse().unwrap(),
            TokenHash::of(MACHINE_TOKEN),
        )])),
    ));
    let shared = clock.clone();
    let state = AppState::new(store, config).with_clock(Arc::new(move || shared.now()));
    if index.is_some() {
        drop(runtime.spawn(musterd::search_index::run(state.clone())));
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(30), state.search().wait_ready())
                .await
                .expect("the index is ready in time")
                .unwrap();
        });
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let _enter = runtime.enter();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    runtime.spawn(serve(listener, state, auth, std::future::pending()));
    addr
}

/// A server that answers every request with the same canned response: for what the real
/// one never says (busy, an internal error, a newer API version).
pub(crate) struct Stub {
    /// Its address, `http://127.0.0.1:PORT`.
    pub(crate) url: String,
    requests: Arc<AtomicUsize>,
}

impl Stub {
    /// Starts a server answering `status`, with `headers` and `body`, to every request.
    pub(crate) fn answering(status: &str, headers: &[(&str, &str)], body: &str) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        for (k, v) in headers {
            write!(head, "{k}: {v}\r\n").unwrap();
        }
        write!(head, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let head = head.clone();
                let counted = Arc::clone(&counted);
                std::thread::spawn(move || {
                    let _ = read_request(&stream).and_then(|()| {
                        counted.fetch_add(1, Ordering::SeqCst);
                        (&stream).write_all(head.as_bytes())
                    });
                });
            }
        });
        Self { url, requests }
    }

    /// How many requests it has answered.
    pub(crate) fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// A proxy in front of a rig's server that answers busy (503, exit 5, `Retry-After: 1`) to
/// the requests whose first line contains a text, as `musterd` does to a read that waited too
/// long for a turn, and forwards every other request. Each connection carries one request:
/// the proxy asks the server to close it, and closes its own side after the answer.
pub(crate) struct Busy {
    /// Its address, `http://127.0.0.1:PORT`.
    pub(crate) url: String,
    left: Arc<AtomicUsize>,
    answered: Arc<AtomicUsize>,
}

impl Busy {
    /// Answers busy to the next `times` requests whose first line contains `matching`, and
    /// forwards everything else to `upstream`, `http://HOST:PORT`.
    pub(crate) fn before(upstream: &str, matching: &'static str, times: usize) -> Self {
        let upstream = upstream.trim_start_matches("http://").to_owned();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let left = Arc::new(AtomicUsize::new(times));
        let answered = Arc::new(AtomicUsize::new(0));
        let (counted, shared) = (Arc::clone(&answered), Arc::clone(&left));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (upstream, counted, left) =
                    (upstream.clone(), Arc::clone(&counted), Arc::clone(&shared));
                std::thread::spawn(move || {
                    let _ = relay(&stream, &upstream, matching, &left, &counted);
                });
            }
        });
        Self {
            url,
            left,
            answered,
        }
    }

    /// How many requests it has answered busy.
    pub(crate) fn answered(&self) -> usize {
        self.answered.load(Ordering::SeqCst)
    }

    /// How many busy answers it has left to give.
    pub(crate) fn left(&self) -> usize {
        self.left.load(Ordering::SeqCst)
    }
}

/// One request of `client`'s: answered busy, or sent to `upstream` and its answer back.
fn relay(
    client: &TcpStream,
    upstream: &str,
    matching: &str,
    left: &AtomicUsize,
    answered: &AtomicUsize,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(client);
    let mut head = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line.trim_end().is_empty() {
            break;
        }
        let name = line.split_once(':').map(|(k, _)| k.trim());
        if name.is_some_and(|k| k.eq_ignore_ascii_case("content-length")) {
            length = line.split_once(':').unwrap().1.trim().parse().unwrap_or(0);
        }
        if !name.is_some_and(|k| k.eq_ignore_ascii_case("connection")) {
            head.push_str(&line);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let first = head.lines().next().unwrap_or_default();
    let busy = first.contains(matching)
        && left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
    let mut client = client;
    if busy {
        answered.fetch_add(1, Ordering::SeqCst);
        let problem = muster_api::Problem::new(
            muster_core::ExitCode::Busy,
            "too many task lists or histories at once: try again",
        )
        .unwrap();
        let problem = serde_json::to_string(&problem).unwrap();
        return write!(
            client,
            "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nRetry-After: 1\r\n\
             Content-Type: application/problem+json\r\nMuster-API-Version: 1\r\n\
             Muster-Min-CLI-Version: 0.1.0\r\nContent-Length: {}\r\n\r\n{problem}",
            problem.len()
        );
    }
    let mut server = TcpStream::connect(upstream)?;
    head.push_str("Connection: close\r\n\r\n");
    server.write_all(head.as_bytes())?;
    server.write_all(&body)?;
    std::io::copy(&mut server, &mut client)?;
    Ok(())
}

fn read_request(stream: &TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)
}

/// The contract tests run the binary in an empty environment but the rig's own; the
/// caller's `MUSTER_*` and `XDG_*` variables must not reach it (#207).
#[test]
fn the_rigs_binary_gets_none_of_the_test_processs_environment() {
    let rig = Rig::new();
    let out = rig.finish(
        Command::new("/usr/bin/env"),
        "",
        &[("MUSTER_TASK", "uwb-1")],
    );
    let names: Vec<&str> = out
        .stdout
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, _)| k)
        .collect();
    for name in &names {
        assert!(
            *name == "MUSTER_TASK" || !name.starts_with("MUSTER_"),
            "{name} leaked into the binary's environment: {names:?}"
        );
        assert!(
            !name.starts_with("XDG_") || ["XDG_CONFIG_HOME", "XDG_CACHE_HOME"].contains(name),
            "{name} leaked into the binary's environment: {names:?}"
        );
    }
    assert!(names.contains(&"MUSTER_TASK"), "{names:?}");
}

/// What the two builds of these tests differ in: every request of a command goes through the
/// helper in one, and none does in the other.
#[test]
fn the_requests_go_through_the_helper_in_the_build_that_says_so() {
    let rig = Rig::new();
    rig.add_project("uwb");
    rig.create("uwb", "a task");
    let forwarded = rig.forwarded();
    let ways: Vec<&str> = forwarded
        .iter()
        .map(|line| line.rsplit_once(' ').unwrap().0)
        .collect();
    if THROUGH_HELPER {
        assert_eq!(
            ways,
            ["POST /v1/projects 201 new", "POST /v1/tasks 201 reused"]
        );
    } else {
        assert!(ways.is_empty(), "{ways:?}");
        assert!(!rig.state().exists(), "a helper was started");
    }
}
