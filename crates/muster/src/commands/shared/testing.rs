//! The commands' test rig: `musterd`'s real router over T0's `MemStore`, served on a
//! loopback port, and the real command line run against it.
//!
//! [`Rig::run`] parses its arguments with C1's `Cli::parse_with_claim`, builds the
//! `Context` from a throwaway config directory (a `config.toml` naming the server, a token
//! file of mode 600), and runs the command the arguments name, with the standard input a
//! test gives and its output captured. So what a test sees is what the binary does, minus
//! the process.
//!
//! The server's clock is a stopped `MemClock`, which a test moves with [`Rig::advance`].
//! On a stopped clock `check_clock` reports `Behind` right after a write (#29's audit), so
//! every [`Rig::run`] moves it on by 10 ms first.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_api::{ClaimResponse, TaskView};
use muster_core::{ExitCode, TaskId};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::proxy::FaultProxy;
use musterd::auth::{Auth, FixedPeers, MachineTokens, TokenHash, UserId};
use musterd::config::Config;
use musterd::{AppState, ClockState, Vitals, serve};
use serde::de::DeserializeOwned;

use super::Host;
use crate::cli::{Cli, Command};
use crate::commands::{
    Context, agents, block, claim, close, create, defer, edit, export, graph, host, import, inbox,
    link, list, note, project, push, ready, release, renew, reopen, search, show, status, unblock,
    unlink, watch,
};
use crate::config::{EnvClaim, Environment};
use crate::error::CliError;

/// The machine token this rig's machine, `mac`, presents.
const MACHINE_TOKEN: &str = "rig-machine-token-0123456789";
const OWNER: UserId = UserId(1001);
/// The time a [`Rig::patient`] rig's requests are given beyond the CLI's own 2.5 s an attempt
/// and 5 s in all. The server is a debug build beside the test, and on a loaded machine it took
/// longer than that over a 20 MB answer (GitHub #749). The CLI's own times are
/// `crate::client`'s to test.
const PATIENCE: Duration = Duration::from_secs(60);

/// The PC, whose address `musterd` binds: its own node is how the owner is known.
const PC: Ipv4Addr = Ipv4Addr::new(100, 99, 23, 103);

/// The environment a command runs in, besides its arguments.
#[derive(Debug, Default, Clone)]
pub struct Env {
    /// `MUSTER_PROJECT`.
    pub project: Option<String>,
    /// `MUSTER_TASK`.
    pub task: Option<String>,
    /// `MUSTER_TOKEN`.
    pub token: Option<String>,
}

impl Env {
    /// What `rex-agent` sets for a worker spawned from `task`.
    pub fn worker(task: &str, token: &str) -> Self {
        Self {
            task: Some(task.to_owned()),
            token: Some(token.to_owned()),
            ..Self::default()
        }
    }
}

/// What a command did.
#[derive(Debug)]
pub struct Outcome {
    /// How it ended.
    pub result: Result<(), CliError>,
    /// What it printed on stdout.
    pub stdout: String,
    /// What it warned of on stderr. The problem a command fails with is [`Outcome::problem`].
    pub stderr: String,
}

impl Outcome {
    /// The exit code.
    pub fn code(&self) -> ExitCode {
        self.result
            .as_ref()
            .map_or_else(CliError::exit_code, |()| ExitCode::Ok)
    }

    /// Stdout, of a command that succeeded.
    ///
    /// # Panics
    /// When the command failed.
    #[track_caller]
    pub fn out(&self) -> &str {
        if let Err(e) = &self.result {
            panic!("the command failed: {:?}", e.problem());
        }
        &self.stdout
    }

    /// Stdout parsed as `T`, of a command that succeeded with `--json`.
    ///
    /// # Panics
    /// When the command failed or printed something else.
    #[track_caller]
    pub fn json<T: DeserializeOwned>(&self) -> T {
        serde_json::from_str(self.out().trim_end())
            .unwrap_or_else(|e| panic!("{e}: {:?}", self.stdout))
    }

    /// The problem the command ended in.
    ///
    /// # Panics
    /// When the command succeeded.
    #[track_caller]
    pub fn problem(&self) -> muster_api::Problem {
        match &self.result {
            Err(e) => e.problem(),
            Ok(()) => panic!("the command succeeded: {:?}", self.stdout),
        }
    }
}

/// A server, a clock and a throwaway home for the CLI.
#[derive(Debug)]
pub struct Rig {
    runtime: tokio::runtime::Runtime,
    addr: SocketAddr,
    /// `musterd`'s clock.
    pub clock: MemClock,
    /// The store behind the server.
    pub store: Arc<MemStore>,
    home: tempfile::TempDir,
    proxy: Option<FaultProxy>,
    /// What a request is given beyond the CLI's own times.
    patience: Duration,
    vitals: Arc<Vitals>,
}

impl Rig {
    /// A server on a free loopback port, and a home whose `config.toml` points at it.
    ///
    /// # Panics
    /// When the rig can't be set up.
    pub fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let clock = MemClock::new("2026-11-24T00:00:00Z".parse().unwrap());
        let store = Arc::new(MemStore::new(clock.clone()));
        let (addr, vitals) = serve_on_loopback(&runtime, &clock, &store);
        let rig = Self {
            runtime,
            addr,
            clock,
            store,
            home: tempfile::tempdir().unwrap(),
            proxy: None,
            patience: Duration::ZERO,
            vitals,
        };
        rig.point_at(addr);
        std::fs::create_dir_all(rig.work()).unwrap();
        rig
    }

    /// As [`Rig::new`], with a fault proxy between the CLI and the server.
    ///
    /// # Panics
    /// When the proxy can't start.
    pub fn behind_proxy() -> Self {
        let mut rig = Self::new();
        let proxy = rig.runtime.block_on(FaultProxy::start(rig.addr)).unwrap();
        rig.point_at(proxy.addr());
        rig.proxy = Some(proxy);
        rig
    }

    /// This rig, its requests given [`PATIENCE`] more: for a test whose answers are big. A
    /// test of what the CLI does with no answer keeps the CLI's own times.
    #[must_use]
    pub fn patient(mut self) -> Self {
        self.patience = PATIENCE;
        self
    }

    /// `ctx`, its requests given this rig's patience.
    fn with_patience(&self, ctx: Context) -> Context {
        Context {
            client: ctx.client.waiting(self.patience),
            ..ctx
        }
    }

    /// Makes the server's clock guard say its clock is behind the change feed, or in step
    /// again: while it is behind, the server refuses writes as busy (exit 5), as a
    /// restarted `musterd` does until its first reading of the feed.
    pub fn clock_behind_feed(&self, behind: bool) {
        self.vitals.set_clock(if behind {
            ClockState::BehindFeed
        } else {
            ClockState::InStep
        });
    }

    /// The fault proxy.
    ///
    /// # Panics
    /// When the rig has none.
    pub fn proxy(&self) -> &FaultProxy {
        self.proxy.as_ref().expect("a rig behind a proxy")
    }

    /// Points the CLI at `other`'s server instead, keeping this rig's home, working
    /// directory and cache: a machine whose `config.toml` changed servers.
    ///
    /// # Panics
    /// When the config can't be written.
    pub fn point_at_server_of(&self, other: &Self) {
        self.point_at(other.addr);
    }

    /// Points the CLI at `addr`: a port that refuses, or a server a test stands in.
    ///
    /// # Panics
    /// When the config can't be written.
    pub fn point_at(&self, addr: SocketAddr) {
        let dir = self.home.path().join("muster");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("config.toml"),
            format!("server = \"http://{addr}\"\nmachine = \"mac\"\n"),
        )
        .unwrap();
        let token = dir.join("token");
        std::fs::write(&token, MACHINE_TOKEN).unwrap();
        std::fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
    }

    /// The directory commands run in. It is not in a repository until [`Rig::init_repo`].
    ///
    /// # Panics
    /// When the directory can't be made.
    pub fn work(&self) -> PathBuf {
        let dir = self.home.path().join("work");
        std::fs::create_dir_all(&dir).unwrap();
        // The path git reports for it, with symlinks (`/var` on macOS) resolved.
        std::fs::canonicalize(dir).unwrap()
    }

    /// The directory of the project cache: `$XDG_CACHE_HOME/muster`, where the
    /// environment the rig gives a command puts it.
    pub fn cache(&self) -> PathBuf {
        self.home.path().join("cache").join("muster")
    }

    /// Makes the working directory a git repository, with an `origin` remote if given.
    ///
    /// # Panics
    /// When `git` fails.
    pub fn init_repo(&self, origin: Option<&str>) {
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(self.work())
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        if let Some(url) = origin {
            git(&["remote", "add", "origin", url]);
        }
    }

    /// Moves the server's clock on.
    ///
    /// # Panics
    /// When the clock would overflow.
    pub fn advance(&self, by: SignedDuration) {
        self.clock.advance(by).unwrap();
    }

    /// The server's clock now.
    pub fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// Runs `muster args`, with no standard input and no environment.
    pub fn run(&self, args: &[&str]) -> Outcome {
        self.run_in(args, "", &Env::default())
    }

    /// Runs `muster args` with `stdin` and `env`.
    ///
    /// # Panics
    /// When the arguments don't parse: a test that wants that checks `Cli` directly.
    pub fn run_in(&self, args: &[&str], stdin: &str, env: &Env) -> Outcome {
        self.advance(SignedDuration::from_millis(10));
        let claim = EnvClaim::new(env.task.clone(), env.token.clone());
        let words = std::iter::once("muster").chain(args.iter().copied());
        let cli = Cli::parse_with_claim(words, &claim)
            .unwrap_or_else(|e| panic!("the arguments {args:?} don't parse: {e}"));
        let environment = Environment {
            home: Some(self.home.path().to_owned()),
            xdg_config_home: Some(self.home.path().to_owned()),
            xdg_cache_home: Some(self.home.path().join("cache")),
            project: env.project.clone(),
            claim,
            ..Environment::default()
        };
        let work = self.work();
        let cache = self.cache();
        let mut input = stdin.as_bytes();
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        let environment = crate::commands::host::environment(&cli.command, &environment);
        let result = Context::load(&cli.globals, &environment)
            .map(|ctx| self.with_patience(ctx))
            .and_then(|ctx| {
                let mut host = Host {
                    stdin: &mut input,
                    stdout: &mut output,
                    stderr: &mut errors,
                    dir: &work,
                    cache: Some(&cache),
                };
                dispatch(&ctx, &cli.command, &mut host)
            });
        Outcome {
            result,
            stdout: String::from_utf8(output).unwrap(),
            stderr: String::from_utf8(errors).unwrap(),
        }
    }

    /// Runs `command` as a command's `execute`, with arguments the command line would
    /// have refused, in `env` and with no standard input.
    ///
    /// # Errors
    /// What `command` fails with.
    ///
    /// # Panics
    /// When the settings can't be loaded.
    pub fn execute_with(
        &self,
        env: &Env,
        command: impl FnOnce(&Context, &mut Host<'_>) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        self.advance(SignedDuration::from_millis(10));
        let environment = Environment {
            home: Some(self.home.path().to_owned()),
            xdg_config_home: Some(self.home.path().to_owned()),
            xdg_cache_home: Some(self.home.path().join("cache")),
            project: env.project.clone(),
            claim: EnvClaim::new(env.task.clone(), env.token.clone()),
            ..Environment::default()
        };
        let cli = Cli::parse_with_claim(["muster", "status"], &environment.claim).unwrap();
        let ctx = self.with_patience(Context::load(&cli.globals, &environment).unwrap());
        let (work, cache) = (self.work(), self.cache());
        let (mut input, mut output) = (&b""[..], Vec::new());
        command(
            &ctx,
            &mut Host {
                stdin: &mut input,
                stdout: &mut output,
                stderr: &mut std::io::sink(),
                dir: &work,
                cache: Some(&cache),
            },
        )
    }

    /// A `Context` for the default agent, for tests that call a command's `execute`
    /// without the command line.
    ///
    /// # Panics
    /// When the settings can't be loaded.
    pub fn context(&self) -> Context {
        let environment = Environment {
            home: Some(self.home.path().to_owned()),
            xdg_config_home: Some(self.home.path().to_owned()),
            xdg_cache_home: Some(self.home.path().join("cache")),
            ..Environment::default()
        };
        let cli = Cli::parse_with_claim(["muster", "status"], &environment.claim).unwrap();
        self.with_patience(Context::load(&cli.globals, &environment).unwrap())
    }

    /// Adds project `key` through the CLI.
    pub fn add_project(&self, key: &str) {
        let r = self.run(&["project", "add", key, "--name", &key.to_uppercase()]);
        r.out();
    }

    /// Creates a task in `project` through the CLI, and its id.
    pub fn create(&self, project: &str, title: &str) -> TaskId {
        let r = self.run(&["--json", "--project", project, "create", title]);
        r.json::<TaskView>().id
    }

    /// Claims `id` as `agent` through the CLI.
    pub fn claim_as(&self, agent: &str, id: &TaskId) -> ClaimResponse {
        let id = id.to_string();
        self.run(&["--json", "--agent", agent, "claim", &id]).json()
    }

    /// One task, as `show` gives it.
    pub fn task(&self, id: &TaskId) -> TaskView {
        let id = id.to_string();
        let detail: muster_api::TaskDetail = self.run(&["--json", "show", &id]).json();
        detail.task
    }
}

impl Default for Rig {
    fn default() -> Self {
        Self::new()
    }
}

/// Serves `musterd`'s router over a `MemStore` on a loopback port.
fn serve_on_loopback(
    runtime: &tokio::runtime::Runtime,
    clock: &MemClock,
    store: &Arc<MemStore>,
) -> (SocketAddr, Arc<Vitals>) {
    let config = Config::parse(
        r#"
bind = "100.99.23.103:7070"
allowed_peers = ["alans-macbook-pro", "acruzdebian"]
machine_tokens = "/home/acruzgon/.local/state/musterd/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
"#,
        Path::new("musterd.toml"),
        None,
    )
    .unwrap();
    let auth = Arc::new(Auth::for_config(
        FixedPeers::new()
            .with(IpAddr::V4(PC), "acruzdebian", Some(OWNER))
            .with(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                "alans-macbook-pro",
                Some(OWNER),
            ),
        &config,
        Arc::new(MachineTokens::new([(
            "mac".parse().unwrap(),
            TokenHash::of(MACHINE_TOKEN),
        )])),
    ));
    let shared = clock.clone();
    let state = AppState::new(Arc::clone(store), config).with_clock(Arc::new(move || shared.now()));
    let vitals = Arc::clone(state.vitals());
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let _enter = runtime.enter();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    runtime.spawn(serve(listener, state, auth, std::future::pending()));
    (addr, vitals)
}

/// Runs the command `command` names, as `commands::run` would, with `host`.
fn dispatch(ctx: &Context, command: &Command, host: &mut Host<'_>) -> Result<(), CliError> {
    match command {
        Command::Ready(a) => ready::execute(ctx, a, host),
        Command::Graph(a) => graph::execute(ctx, a, host),
        Command::Show(a) => show::execute(ctx, a, host),
        Command::List(a) => list::execute(ctx, a, host),
        Command::Search(a) => search::execute(ctx, a, host),
        Command::Create(a) => create::execute(ctx, a, host),
        Command::Edit(a) => edit::execute(ctx, a, host),
        Command::Link(a) => link::execute(ctx, a, host),
        Command::Unlink(a) => unlink::execute(ctx, a, host),
        Command::Claim(a) => claim::execute(ctx, a, host),
        Command::Renew(a) => renew::execute(ctx, a, host),
        Command::Release(a) => release::execute(ctx, a, host),
        Command::Close(a) => close::execute(ctx, a, host),
        Command::Block(a) => block::execute(ctx, a, host),
        Command::Unblock(a) => unblock::execute(ctx, a, host),
        Command::Reopen(a) => reopen::execute(ctx, a, host),
        Command::Defer(a) => defer::execute(ctx, a, host),
        Command::Note(a) => note::execute(ctx, a, host),
        Command::Project(a) => project::execute(ctx, a, host),
        Command::Status => status::execute(ctx, host),
        Command::Import(a) => import::execute(ctx, a, host),
        Command::Export(a) => export::execute(ctx, a, host),
        Command::Watch(a) => watch::execute(ctx, a, host),
        Command::Inbox(a) => inbox::execute(ctx, a, host),
        Command::Push(a) => push::execute(ctx, a, host),
        Command::Agents(a) => agents::execute(ctx, a, host),
        Command::Host(a) => host::execute(ctx, a, host),
        other => panic!("the rig doesn't run {other:?}"),
    }
}
