//! A throwaway SurrealDB, started on a free port in a temporary directory and stopped
//! when dropped (docs/testing.md).
//!
//! [`ScratchServer`] runs the pinned `surreal start` the way production does (loopback only,
//! the flags of docs/security.md, [`SERVER_FLAGS`]), with a random root password given through
//! the environment, and by default defines the same namespace, `STRICT` database and users as
//! production (`muster`/`main`, `musterd`, `muster_admin`, `muster_backup`, with explicit token
//! durations), so token sessions work against it as they do for real.
//!
//! The binary comes from `MUSTER_SURREAL_BIN`, then from `surreal` on `PATH`. A test that
//! needs a server calls [`ScratchServer::start_or_skip`]: with no binary it prints why and
//! returns `None`, unless `MUSTER_REQUIRE_SURREAL=1`, which CI sets, and then it panics.
//! The binary's version must be [`PINNED_VERSION`] (ADR 0001), unless `MUSTER_SURREAL_VERSION`
//! names another, which is how the upgrade matrix runs the suite on the newest release.

use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use muster_store::ConnectOptions;
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep, timeout, timeout_at};

/// The SurrealDB version the workspace pins (ADR 0001).
pub const PINNED_VERSION: &str = "4.0.1";
/// The environment variable naming the `surreal` binary to run.
pub const BIN_ENV: &str = "MUSTER_SURREAL_BIN";
/// The environment variable that turns a missing binary from a skip into a failure.
pub const REQUIRE_ENV: &str = "MUSTER_REQUIRE_SURREAL";
/// The environment variable naming the version to expect instead of [`PINNED_VERSION`].
pub const VERSION_ENV: &str = "MUSTER_SURREAL_VERSION";
/// The namespace production uses (docs/security.md).
pub const NAMESPACE: &str = "muster";
/// The database production uses (docs/security.md).
pub const DATABASE: &str = "main";
/// The deadline a test's store call gets instead of production's 2 seconds
/// ([`muster_store::TRANSACTION_TIMEOUT`]). A debug build on a starved runner passes 2 seconds
/// on ordinary writes, and a test that isn't about the deadline fails there with nothing wrong
/// (GitHub #851). A test of the deadline sets its own.
pub const TEST_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(60);

/// `options` with [`TEST_TRANSACTION_TIMEOUT`] as their deadline.
pub fn patient(mut options: ConnectOptions) -> ConnectOptions {
    options.transaction_timeout = TEST_TRANSACTION_TIMEOUT;
    options
}

/// The flags production's `muster-surreal` unit gives `surreal start`, besides its address and
/// data path (docs/security.md, docs/operations.md): no default namespace or database, the
/// network functions and scripting refused, arbitrary queries refused to guests and record
/// users, and the HTTP routes Muster never uses closed. A value list takes its `=`.
pub const SERVER_FLAGS: [&str; 5] = [
    "--no-defaults",
    "--deny-net",
    "--deny-scripting",
    "--deny-arbitrary-query=guest,record",
    "--deny-http=mcp,graphql,gql,key,signup,api,bucket",
];

/// The token and session durations `musterd admin define-users` writes for every user, the
/// lifetime `muster-store`'s session policy assumes (docs/security.md, review N20).
pub const USER_DURATIONS: &str = "DURATION FOR TOKEN 1h, FOR SESSION NONE";

/// How long a started server may take to answer before the start is given up.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a request may take before the server is given up. It is no part of what a test
/// checks, only an end for a server that never answers: a test's largest writes, of tens of
/// thousands of rows, took over 30 s on a loaded CI runner (GitHub #749).
const ANSWER_TIMEOUT: Duration = Duration::from_mins(5);
/// How many times a start is retried when the port it was given was taken meanwhile.
const START_ATTEMPTS: usize = 5;

/// A username and password.
#[derive(Clone, PartialEq, Eq)]
pub struct Login {
    /// The user's name.
    pub username: String,
    /// The user's password.
    pub password: String,
}

impl fmt::Debug for Login {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Login")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Where the server keeps its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Storage {
    /// `memory`: nothing on disk, and gone when the process is.
    Memory,
    /// `surrealkv:` in the server's temporary directory, the engine production uses. It
    /// survives a kill, so [`ScratchServer::restart`] works.
    SurrealKv,
}

/// Whether to define production's namespace, database and users after the first start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Provision {
    /// `muster`/`main`, the database `STRICT`, with `musterd` (editor), `muster_admin` (owner)
    /// and `muster_backup` (viewer), each with [`USER_DURATIONS`], as `musterd admin
    /// define-users` defines them in production (docs/security.md).
    Muster,
    /// Nothing beyond the root user.
    Bare,
}

/// Whether a missing `surreal` binary fails a test or skips it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Requirement {
    /// A missing binary skips the test with a message.
    Optional,
    /// A missing binary fails the test (`MUSTER_REQUIRE_SURREAL=1`, set in CI).
    Required,
}

/// The binary was not found, with what was looked at and whether that is fatal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryMissing {
    /// Whether this fails the test or skips it.
    pub requirement: Requirement,
    /// The path `MUSTER_SURREAL_BIN` named, when it named one that is not an executable file.
    pub named: Option<PathBuf>,
}

impl fmt::Display for BinaryMissing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.named {
            Some(path) => write!(
                f,
                "{BIN_ENV} names {}, which is not an executable file",
                path.display()
            ),
            None => write!(f, "no `surreal` on PATH and {BIN_ENV} is not set"),
        }
    }
}

/// Where to find the binary and what version to expect. [`Locator::from_env`] reads the
/// process environment; [`Locator::new`] takes the values, so a test needs no environment.
#[derive(Debug, Clone)]
pub struct Locator {
    bin: Option<OsString>,
    path: Option<OsString>,
    requirement: Requirement,
    expected_version: String,
}

impl Locator {
    /// A locator from explicit values: the `MUSTER_SURREAL_BIN` value, the `PATH` value, the
    /// requirement and the version to expect.
    pub fn new(
        bin: Option<OsString>,
        path: Option<OsString>,
        requirement: Requirement,
        expected_version: impl Into<String>,
    ) -> Self {
        Self {
            bin,
            path,
            requirement,
            expected_version: expected_version.into(),
        }
    }

    /// A locator from `MUSTER_SURREAL_BIN`, `PATH`, `MUSTER_REQUIRE_SURREAL` (`1` means
    /// required) and `MUSTER_SURREAL_VERSION`.
    pub fn from_env() -> Self {
        let requirement = match std::env::var(REQUIRE_ENV).as_deref() {
            Ok("1") => Requirement::Required,
            _ => Requirement::Optional,
        };
        let expected = std::env::var(VERSION_ENV)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| PINNED_VERSION.to_owned());
        Self::new(
            std::env::var_os(BIN_ENV),
            std::env::var_os("PATH"),
            requirement,
            expected,
        )
    }

    /// The requirement this locator applies to a missing binary.
    pub fn requirement(&self) -> Requirement {
        self.requirement
    }

    /// The version the binary must report.
    pub fn expected_version(&self) -> &str {
        &self.expected_version
    }

    /// The binary: the path in `MUSTER_SURREAL_BIN` if it is set and not empty (and, when it
    /// is set, no other is tried, so a wrong override never runs a different server), else the
    /// first executable `surreal` on `PATH`.
    ///
    /// # Errors
    ///
    /// [`BinaryMissing`] when there is none.
    pub fn resolve(&self) -> Result<PathBuf, BinaryMissing> {
        if let Some(named) = self.bin.as_ref().filter(|v| !v.is_empty()) {
            let named = PathBuf::from(named);
            return if is_executable(&named) {
                Ok(named)
            } else {
                Err(BinaryMissing {
                    requirement: self.requirement,
                    named: Some(named),
                })
            };
        }
        self.path
            .iter()
            .flat_map(std::env::split_paths)
            .map(|dir| dir.join("surreal"))
            .find(|candidate| is_executable(candidate))
            .ok_or(BinaryMissing {
                requirement: self.requirement,
                named: None,
            })
    }
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Why a throwaway server could not be started, stopped or queried.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SurrealError {
    /// There is no `surreal` binary.
    #[error("{0}")]
    BinaryMissing(BinaryMissing),
    /// The binary reports another version than the one expected.
    #[error("surreal reports version {found}, expected {expected}")]
    VersionMismatch {
        /// What `surreal version` printed.
        found: String,
        /// What was expected.
        expected: String,
    },
    /// `surreal version` printed nothing that looks like a version.
    #[error("could not read a version from `surreal version`: {output:?}")]
    VersionUnreadable {
        /// The command's output.
        output: String,
    },
    /// The server did not answer on its port in time, or exited before it did.
    #[error("the server did not become ready; its log:\n{log}")]
    NotReady {
        /// The tail of the server's log.
        log: String,
    },
    /// The server is not running, and the call needs it.
    #[error("the server is not running")]
    NotRunning,
    /// The server is already running, and the call needs it stopped.
    #[error("the server is still running")]
    StillRunning,
    /// Memory storage has nothing to restart on.
    #[error("a server on memory storage keeps no data to restart on")]
    NotRestartable,
    /// A query was refused or one of its statements failed.
    #[error("statement {index} failed: {reported}")]
    Query {
        /// The statement's position in the request.
        index: usize,
        /// What the server reported.
        reported: String,
    },
    /// The HTTP answer was not what `/sql` sends.
    #[error("unexpected answer from the server: status {status}, body {body:?}")]
    Answer {
        /// The HTTP status.
        status: u16,
        /// The body, as text.
        body: String,
    },
    /// An operating-system error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The settings for a throwaway server; the defaults are a `surrealkv` server provisioned like
/// production, with the binary found in the environment.
#[derive(Debug, Clone)]
pub struct ScratchConfig {
    /// Where the data lives.
    pub storage: Storage,
    /// What to define after the first start.
    pub provision: Provision,
    /// Where the binary comes from and what version it must be.
    pub locator: Locator,
}

impl ScratchConfig {
    /// The defaults, with `storage`.
    pub fn new(storage: Storage) -> Self {
        Self {
            storage,
            provision: Provision::Muster,
            locator: Locator::from_env(),
        }
    }
}

/// The users defined by [`Provision::Muster`].
#[derive(Debug, Clone)]
struct MusterUsers {
    musterd: Login,
    muster_admin: Login,
    muster_backup: Login,
}

/// A running (or killed) `surreal start`, on a free loopback port, in a temporary directory.
///
/// Dropping it kills the server it started, by that child's own pid, and removes its data.
#[derive(Debug)]
pub struct ScratchServer {
    // The child is killed in `Drop`, before the directory is removed.
    child: Option<Child>,
    binary: PathBuf,
    storage: Storage,
    addr: SocketAddr,
    root: Login,
    users: Option<MusterUsers>,
    dir: TempDir,
}

impl ScratchServer {
    /// Starts a server on `storage`, provisioned like production, with the binary from the
    /// environment.
    ///
    /// # Errors
    ///
    /// [`SurrealError`] when the binary is missing or the wrong version, or the server
    /// doesn't become ready.
    pub async fn start(storage: Storage) -> Result<Self, SurrealError> {
        Self::start_with(&ScratchConfig::new(storage)).await
    }

    /// Starts a server as `config` says.
    ///
    /// # Errors
    ///
    /// As [`ScratchServer::start`].
    pub async fn start_with(config: &ScratchConfig) -> Result<Self, SurrealError> {
        let binary = config
            .locator
            .resolve()
            .map_err(SurrealError::BinaryMissing)?;
        check_version(&binary, config.locator.expected_version()).await?;
        let dir = tempfile::Builder::new()
            .prefix("muster-surreal-")
            .tempdir()?;
        let root = Login {
            username: "root".to_owned(),
            password: random_password()?,
        };
        let mut server = Self {
            child: None,
            binary,
            storage: config.storage,
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            root,
            users: None,
            dir,
        };
        server.spawn(None).await?;
        if config.provision == Provision::Muster {
            server.provision().await?;
        }
        Ok(server)
    }

    /// Starts a server for a test: `None`, with a message on stderr, when there is no binary
    /// and `MUSTER_REQUIRE_SURREAL` is not `1`.
    ///
    /// # Panics
    ///
    /// When the binary is missing and required, or the server can't be started.
    pub async fn start_or_skip(storage: Storage) -> Option<Self> {
        Self::start_or_skip_with(&ScratchConfig::new(storage)).await
    }

    /// [`ScratchServer::start_or_skip`] with `config`.
    ///
    /// # Panics
    ///
    /// As [`ScratchServer::start_or_skip`].
    pub async fn start_or_skip_with(config: &ScratchConfig) -> Option<Self> {
        match Self::start_with(config).await {
            Ok(server) => Some(server),
            Err(SurrealError::BinaryMissing(missing))
                if missing.requirement == Requirement::Optional =>
            {
                eprintln!("SKIPPED: {missing}; set {REQUIRE_ENV}=1 to make this a failure");
                None
            }
            Err(error) => panic!("cannot start a throwaway SurrealDB: {error}"),
        }
    }

    /// The server's loopback address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The address as `host:port`, the form the SDK's `Ws` engine takes.
    pub fn address(&self) -> String {
        self.addr.to_string()
    }

    /// The root login.
    pub fn root(&self) -> &Login {
        &self.root
    }

    /// The `musterd` user (editor on `muster`/`main`), when provisioned.
    pub fn musterd(&self) -> Option<&Login> {
        self.users.as_ref().map(|u| &u.musterd)
    }

    /// The `muster_admin` user (owner on `muster`/`main`), when provisioned.
    pub fn muster_admin(&self) -> Option<&Login> {
        self.users.as_ref().map(|u| &u.muster_admin)
    }

    /// The `muster_backup` user (viewer on `muster`/`main`), when provisioned.
    pub fn muster_backup(&self) -> Option<&Login> {
        self.users.as_ref().map(|u| &u.muster_backup)
    }

    /// The server's data directory, `None` on memory storage.
    pub fn data_dir(&self) -> Option<PathBuf> {
        match self.storage {
            Storage::Memory => None,
            Storage::SurrealKv => Some(self.dir.path().join("db")),
        }
    }

    /// The directory holding the data and the server's log; removed on drop.
    pub fn scratch_dir(&self) -> &Path {
        self.dir.path()
    }

    /// The server's process id, `None` while it is killed.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Whether the server's process is still running.
    pub fn is_running(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// Kills the server with `SIGKILL`, mid-run and without a clean shutdown, and waits for the
    /// process to go. The data stays, so [`ScratchServer::restart`] can reopen it.
    ///
    /// # Errors
    ///
    /// [`SurrealError::NotRunning`] when it is already killed.
    pub fn kill(&mut self) -> Result<(), SurrealError> {
        let mut child = self.child.take().ok_or(SurrealError::NotRunning)?;
        // `Child::kill` is SIGKILL, sent to this child's own pid and no other.
        child.kill()?;
        child.wait()?;
        Ok(())
    }

    /// Starts the server again on the data it had, on the same port, after
    /// [`ScratchServer::kill`].
    ///
    /// # Errors
    ///
    /// [`SurrealError::StillRunning`] if it was not killed, [`SurrealError::NotRestartable`]
    /// on memory storage, or a failed start.
    pub async fn restart(&mut self) -> Result<(), SurrealError> {
        if self.is_running() {
            return Err(SurrealError::StillRunning);
        }
        if self.storage == Storage::Memory {
            return Err(SurrealError::NotRestartable);
        }
        self.child = None;
        self.spawn(Some(self.addr.port())).await
    }

    /// Runs `query` as root on `muster`/`main` and returns each statement's result.
    ///
    /// # Errors
    ///
    /// [`SurrealError::Query`] naming the first statement that failed, or the transport's
    /// error.
    pub async fn sql(&self, query: &str) -> Result<Vec<Value>, SurrealError> {
        sql_over_http(
            self.addr,
            basic(&self.root),
            Some((NAMESPACE, DATABASE)),
            query,
        )
        .await
    }

    /// Runs `query` as `login`, a database user, on `muster`/`main`.
    ///
    /// # Errors
    ///
    /// As [`ScratchServer::sql`].
    pub async fn sql_as(&self, login: &Login, query: &str) -> Result<Vec<Value>, SurrealError> {
        let token = self.signin_database(NAMESPACE, DATABASE, login).await?;
        sql_over_http(
            self.addr,
            format!("Bearer {token}"),
            Some((NAMESPACE, DATABASE)),
            query,
        )
        .await
    }

    /// Signs `login` in as a root user over `/signin` and returns its token: how a test shows
    /// which root logins this server accepts.
    ///
    /// # Errors
    ///
    /// [`SurrealError::Answer`] when the sign-in is refused, or the transport's error.
    pub async fn signin_root(&self, login: &Login) -> Result<String, SurrealError> {
        signin(
            self.addr,
            serde_json::json!({"user": login.username, "pass": login.password}),
        )
        .await
    }

    /// Signs `login` in as a database user of `namespace`/`database` over `/signin` and
    /// returns its token, as `musterd`'s connection does.
    ///
    /// # Errors
    ///
    /// As [`ScratchServer::signin_root`].
    pub async fn signin_database(
        &self,
        namespace: &str,
        database: &str,
        login: &Login,
    ) -> Result<String, SurrealError> {
        signin(
            self.addr,
            serde_json::json!({
                "ns": namespace,
                "db": database,
                "user": login.username,
                "pass": login.password,
            }),
        )
        .await
    }

    /// Starts the process, on `port` if one is given, else on a free one, and waits until it
    /// answers.
    async fn spawn(&mut self, port: Option<u16>) -> Result<(), SurrealError> {
        let mut last = SurrealError::NotRunning;
        for _ in 0..START_ATTEMPTS {
            let port = match port {
                Some(port) => port,
                None => server_port()?,
            };
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            let log = self.dir.path().join("server.log");
            let log_file = File::options().create(true).append(true).open(&log)?;
            let path_arg = match self.storage {
                Storage::Memory => "memory".to_owned(),
                Storage::SurrealKv => format!(
                    "surrealkv:{}?sync=every&block_cache_capacity=134217728&max_memtable_size=67108864",
                    self.dir.path().join("db").display()
                ),
            };
            // The root login goes in through the environment, as production's unit gives it
            // (docs/security.md), never on the command line, where any local user can read it.
            let child = Command::new(&self.binary)
                .env("SURREAL_USER", &self.root.username)
                .env("SURREAL_PASS", &self.root.password)
                .args(["start", "--bind", &addr.to_string(), "--log", "info"])
                .args(SERVER_FLAGS)
                .arg(path_arg)
                .stdin(Stdio::null())
                .stdout(log_file.try_clone()?)
                .stderr(log_file)
                .spawn()?;
            self.child = Some(child);
            self.addr = addr;
            match self.wait_ready(&log).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    // The child is dead or hung; its port may have been taken in the gap
                    // between choosing it and binding it, or not yet released after a kill.
                    if let Some(mut child) = self.child.take() {
                        child.kill().ok();
                        child.wait().ok();
                    }
                    last = error;
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
        Err(last)
    }

    /// Polls the server, as its own root, until it answers a query, or fails if it exits or
    /// times out.
    ///
    /// The poll signs in rather than asking `/health`: if another listener took the port in
    /// the gap (another test's server, after a kill or before the first bind), this child
    /// fails to bind and exits only some 80 ms later, and meanwhile the other listener's
    /// `/health` would answer `200`. Only this server knows this root password.
    async fn wait_ready(&mut self, log: &Path) -> Result<(), SurrealError> {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            let exited = match self.child.as_mut() {
                Some(child) => child.try_wait()?.is_some(),
                None => true,
            };
            if exited || Instant::now() >= deadline {
                return Err(SurrealError::NotReady { log: log_tail(log) });
            }
            if answers_by(deadline, self.addr, basic(&self.root)).await {
                return Ok(());
            }
            sleep(Duration::from_millis(25)).await;
        }
    }

    /// Defines production's namespace, database and users, once, as root.
    async fn provision(&mut self) -> Result<(), SurrealError> {
        let users = MusterUsers {
            musterd: Login {
                username: "musterd".to_owned(),
                password: random_password()?,
            },
            muster_admin: Login {
                username: "muster_admin".to_owned(),
                password: random_password()?,
            },
            muster_backup: Login {
                username: "muster_backup".to_owned(),
                password: random_password()?,
            },
        };
        let query = format!(
            "DEFINE NAMESPACE {NAMESPACE}; USE NS {NAMESPACE}; DEFINE DATABASE {DATABASE} STRICT; \
             USE DB {DATABASE}; \
             DEFINE USER musterd ON DATABASE PASSWORD '{}' ROLES EDITOR {USER_DURATIONS}; \
             DEFINE USER muster_admin ON DATABASE PASSWORD '{}' ROLES OWNER {USER_DURATIONS}; \
             DEFINE USER muster_backup ON DATABASE PASSWORD '{}' ROLES VIEWER {USER_DURATIONS};",
            users.musterd.password, users.muster_admin.password, users.muster_backup.password,
        );
        sql_over_http(self.addr, basic(&self.root), None, &query).await?;
        self.users = Some(users);
        Ok(())
    }
}

impl Drop for ScratchServer {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().ok();
            child.wait().ok();
        }
        // `self.dir` is removed after this, when the fields drop.
    }
}

/// Where [`server_port`] looks: Muster's port block on the PC (docs/testing.md, "Ports").
/// It lies below the operating systems' ephemeral ranges (Linux's starts at 32768,
/// macOS's at 49152), where a bind of port 0 never lands, and clear of common services
/// (Syncthing's 22000, Barrier's 24800, MongoDB's 27017, Kubernetes' 30000 and up). Its 1,500
/// ports leave each pick a free one many times over, with every test on the PC running at once.
const SERVER_PORTS: core::ops::Range<u16> = 23_000..24_500;
const _: () = assert!(
    SERVER_PORTS.start < SERVER_PORTS.end && SERVER_PORTS.end <= 32_768,
    "below Linux's default ephemeral range, and so below macOS's"
);

/// A free loopback port for a server, from [`SERVER_PORTS`] (cut below Linux's ephemeral range
/// where that is configured lower).
///
/// The port is freed again before `surreal` binds it, since `surreal` can't take a listener
/// handed to it or report a port 0 gave it. Choosing it outside the ephemeral range is what
/// holds it: every other listener in the tests (a [`FaultProxy`](crate::proxy::FaultProxy), a
/// rig's server, a [`RefusingPort`](crate::net::RefusingPort)) binds port 0, so none can be
/// given this port in the gap, and a poll of it never reaches another test's proxy and takes
/// that proxy's armed cut (#51's audit). Only another `ScratchServer` can take it in between;
/// this one then fails to bind, and `wait_ready` never mistakes the other one
/// for it, since only this one knows its root password.
fn server_port() -> Result<u16, io::Error> {
    let ports = SERVER_PORTS.start..SERVER_PORTS.end.min(first_ephemeral_port());
    if ports.is_empty() {
        // An unusual ephemeral range: take the old way, a port 0 gave out.
        let listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        return Ok(listener.local_addr()?.port());
    }
    let mut random = os_seeded()?;
    for _ in 0..64 {
        let port = random.u16(ports.clone());
        if StdTcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return Ok(port);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "no free port in Muster's port block, 23000 to 24499",
    ))
}

/// The first port of Linux's ephemeral range, or `u16::MAX` where there is no such file (on
/// macOS the range starts at 49152, above [`SERVER_PORTS`]).
fn first_ephemeral_port() -> u16 {
    std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse().ok())
        .unwrap_or(u16::MAX)
}

/// A generator seeded by the operating system, for what must differ between two servers
/// started at once. `fastrand`'s own seed is a hash of the clock and the thread's number, so
/// tests in two processes can share it, and with it a port and a root password: then
/// [`ScratchServer::wait_ready`] takes the other test's server for its own (GitHub #749).
fn os_seeded() -> Result<fastrand::Rng, io::Error> {
    Ok(fastrand::Rng::with_seed(getrandom::u64()?))
}

fn random_password() -> Result<String, io::Error> {
    let mut random = os_seeded()?;
    Ok((0..32).map(|_| random.alphanumeric()).collect())
}

fn log_tail(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(30)..].join("\n")
}

/// Runs `surreal version` and checks the version against `expected`.
async fn check_version(binary: &Path, expected: &str) -> Result<(), SurrealError> {
    let out = tokio::process::Command::new(binary)
        .arg("version")
        .output()
        .await?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    // "4.0.1 for linux on x86_64"
    let found = text
        .split_whitespace()
        .next()
        .filter(|v| v.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .ok_or(SurrealError::VersionUnreadable {
            output: text.clone(),
        })?;
    if found == expected {
        Ok(())
    } else {
        Err(SurrealError::VersionMismatch {
            found: found.to_owned(),
            expected: expected.to_owned(),
        })
    }
}

/// Whether the server at `addr` answers a query before `deadline`. The deadline holds the
/// request too: a listener that accepts and never answers would otherwise hold it for
/// [`ANSWER_TIMEOUT`].
async fn answers_by(deadline: Instant, addr: SocketAddr, auth: String) -> bool {
    let query = sql_over_http(addr, auth, None, "RETURN 1");
    matches!(timeout_at(deadline, query).await, Ok(Ok(_)))
}

/// One HTTP/1.0 request, so the answer is neither chunked nor kept alive; returns the status
/// and the body.
async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, String)],
    body: &str,
) -> Result<(u16, String), SurrealError> {
    let work = async {
        let mut stream = TcpStream::connect(addr).await?;
        let head = headers
            .iter()
            .map(|(name, value)| [name, ": ", value, "\r\n"].concat())
            .collect::<String>();
        let request = format!(
            "{method} {path} HTTP/1.0\r\nHost: {addr}\r\n{head}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await?;
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await?;
        Ok::<_, io::Error>(answer)
    };
    let answer = timeout(ANSWER_TIMEOUT, work)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the server did not answer"))??;
    let text = String::from_utf8_lossy(&answer);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| SurrealError::Answer {
            status: 0,
            body: text.to_string(),
        })?;
    Ok((status, body.to_owned()))
}

/// Posts `query` to `/sql` with the `Authorization` header value, on `scope` (namespace and database) if given.
async fn sql_over_http(
    addr: SocketAddr,
    authorization: String,
    scope: Option<(&str, &str)>,
    query: &str,
) -> Result<Vec<Value>, SurrealError> {
    let mut headers = vec![
        ("Authorization", authorization),
        ("Accept", "application/json".to_owned()),
        ("Content-Type", "text/plain".to_owned()),
    ];
    if let Some((ns, db)) = scope {
        headers.push(("Surreal-NS", ns.to_owned()));
        headers.push(("Surreal-DB", db.to_owned()));
    }
    let (status, body) = http(addr, "POST", "/sql", &headers, query).await?;
    let Ok(Value::Array(statements)) = serde_json::from_str::<Value>(&body) else {
        return Err(SurrealError::Answer { status, body });
    };
    if status != 200 {
        return Err(SurrealError::Answer { status, body });
    }
    let mut results = Vec::with_capacity(statements.len());
    for (index, statement) in statements.iter().enumerate() {
        if statement.get("status").and_then(Value::as_str) != Some("OK") {
            let reported = statement.get("result").map_or_else(
                || statement.to_string(),
                |r| r.as_str().map_or_else(|| r.to_string(), str::to_owned),
            );
            return Err(SurrealError::Query { index, reported });
        }
        results.push(statement.get("result").cloned().unwrap_or(Value::Null));
    }
    Ok(results)
}

/// The `Authorization` header value for root, who may use basic authentication.
fn basic(login: &Login) -> String {
    format!(
        "Basic {}",
        base64(format!("{}:{}", login.username, login.password).as_bytes())
    )
}

/// Posts `credentials` to `/signin` and returns the token. Basic authentication is root's
/// alone; a database user holds a token, as `musterd` does.
async fn signin(addr: SocketAddr, credentials: Value) -> Result<String, SurrealError> {
    let headers = [
        ("Accept", "application/json".to_owned()),
        ("Content-Type", "application/json".to_owned()),
    ];
    let (status, body) = http(addr, "POST", "/signin", &headers, &credentials.to_string()).await?;
    serde_json::from_str::<Value>(&body)
        .ok()
        .filter(|_| status == 200)
        .and_then(|v| v.get("token").and_then(Value::as_str).map(str::to_owned))
        .ok_or(SurrealError::Answer { status, body })
}

/// Standard base64 with padding, for the `Authorization: Basic` header.
fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(
                    ALPHABET[usize::try_from((n >> shift) & 63).unwrap_or(0)],
                ));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use core::net::{Ipv4Addr, SocketAddr};

    use tokio::net::TcpListener;
    use tokio::time::{Duration, Instant, timeout};

    use super::{answers_by, base64};

    /// A listener that accepts and never answers holds a readiness poll only until the
    /// deadline, not for `ANSWER_TIMEOUT`.
    #[tokio::test]
    async fn a_poll_of_a_silent_listener_ends_at_the_deadline() {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_millis(200);
        let poll = answers_by(deadline, addr, "Basic eDp5".to_owned());
        // Far past the deadline and far short of `ANSWER_TIMEOUT`, on any machine.
        let answered = timeout(Duration::from_secs(60), poll).await;
        assert_eq!(answered.ok(), Some(false));
    }

    #[test]
    fn base64_matches_the_rfc_4648_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }
}
