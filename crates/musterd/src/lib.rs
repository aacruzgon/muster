//! `musterd`: the Muster server on the Debian PC (docs/operations.md), and `musterd admin`,
//! the administration commands that need the store (docs/cli-and-api.md, "Administration").
//!
//! Everything is here, in the library; `main.rs` only parses the command line and calls
//! [`run`]. The server runs over any [`Store`]: [`router`] builds it from a store, a
//! configuration and the authentication checks, with no socket, so tests drive it with
//! `tower::ServiceExt::oneshot` or serve it on a loopback listener ([`serve`]).
//!
//! # Where the tasks plug in
//!
//! D1 (this file, `config`, `auth`, `error`) declares every module, so the tasks after it
//! never edit `lib.rs` or `main.rs`:
//!
//! - [`routes`], the `/v1` handlers, D2;
//! - [`reaper`] and [`cleanup`], D3, whose [`reaper::run`] and [`cleanup::run`]
//!   [`serve_with_store`] runs beside the API. D3 also wrote the startup wiring in
//!   `serve_command`: open the real store ([`start_store`]), then call [`serve_with_store`];
//! - [`admin`], D5, behind `musterd admin`, and the admin socket the server runs
//!   ([`admin::serve_socket`]);
//! - [`doctor`] and [`metrics`], O2 in Phase 2: [`router`] merges their routes beside D2's,
//!   and puts `metrics::layer` around every route;
//! - [`notifier`] and [`stream`], R4 in Phase 3: [`serve_with_store`] runs
//!   [`notifier::run`] beside the reaper, and [`router`] merges the stream's route; with
//!   them [`inbox`], the inbox's long poll, and [`push`], the push adapters;
//! - `compression`, D7: its two layers in [`router`];
//! - [`health`], O3: the health timer, which [`serve_with_store`] runs beside the notifier;
//! - [`search_index`], the search index's keeper (GitHub #455), which [`serve_with_store`]
//!   runs beside the notifier, and which the routes hand their writes to.
//!
//! # The request path
//!
//! Outermost first: a request id (`X-Request-Id`, set if absent and echoed), one access log
//! line per request, the version headers (`Muster-API-Version`, `Muster-Schema-Version`,
//! `Muster-Min-CLI-Version`) on every response, the metrics, compression of the answer when
//! the request asks, [`auth::authenticate`] (the peer check in Tailscale mode and the machine
//! token off the health checks), the refusal of a `muster` CLI older than [`MIN_CLI_VERSION`]
//! before anything is read or written, and the refusal of a body in an encoding `musterd`
//! doesn't take. Every error is `application/problem+json` ([`error::ApiError`]).

pub mod admin;
pub mod auth;
pub mod cleanup;
mod compression;
pub mod config;
pub mod doctor;
pub mod error;
pub mod feed;
pub mod health;
pub mod inbox;
pub mod metrics;
pub mod notifier;
pub mod push;
pub mod reaper;
pub mod routes;
pub mod search_index;
pub mod stream;

use std::future::Future;
use std::io;
use std::net::{SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use clap::{Parser, Subcommand};
use jiff::Timestamp;
use muster_api::{
    API_VERSION, CliVersion, HEADER_API_VERSION, HEADER_CLI_VERSION, HEADER_MIN_CLI_VERSION,
    HEADER_SCHEMA_VERSION, cli_too_old,
};
use muster_core::ExitCode as Exit;
use muster_store::migrate::WrongSchemaVersion;
use muster_store::schema::SchemaDifference;
use muster_store::{
    ConnectOptions, Credentials, FeedPaging, Password, SchemaVersion, Store, StoreError,
    SurrealStore,
};
use serde::Serialize;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tower_http::request_id::{
    MakeRequestId, PropagateRequestIdLayer, RequestId, SetRequestIdLayer,
};

use crate::auth::{Auth, Caller, MachineTokens, WhoIs};
use crate::config::{BindAddressError, Config, check_bind_address};
use crate::error::{ApiError, ApiResult};

/// The oldest `muster` CLI this server supports, sent as `Muster-Min-CLI-Version` on every
/// response: a request from an older one is refused before it does anything, and the CLI
/// exits 7 (docs/cli-and-api.md, "The HTTP API"). 0.2.0 is the first
/// that follows `show`'s cursors: an older one would take the first page of a task's notes or
/// events for all of them (GitHub #463).
pub const MIN_CLI_VERSION: &str = "0.2.0";

/// How long `/readyz` waits for the database before it fails (docs/operations.md).
pub const READYZ_TIMEOUT: Duration = Duration::from_millis(500);

// ---- The command line ---------------------------------------------------------------

/// The Muster server.
#[derive(Debug, Parser)]
#[command(name = "musterd", version)]
pub struct Cli {
    /// The configuration file.
    #[arg(long, global = true, default_value = config::DEFAULT_CONFIG_PATH)]
    pub config: PathBuf,
    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

/// What `musterd` does.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Serve the API, run the reaper and the notifier (the systemd unit's command).
    Serve,
    /// Administration on the PC.
    #[command(subcommand)]
    Admin(admin::Admin),
}

/// Runs the command and says how it ended. Errors go to stderr, once, with their causes.
pub fn run(cli: Cli) -> ExitCode {
    init_tracing();
    match execute(cli) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("musterd: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Structured JSON log lines on stderr, which journald collects
/// (`journalctl --user -u musterd`); `RUST_LOG` sets the level, `info` by default.
fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // A second call (a test binary that runs `run` twice) keeps the first subscriber.
    let _ = tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .try_init();
}

fn execute(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        Command::Serve => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("starting the async runtime")?
            .block_on(serve_command(&cli.config)),
        Command::Admin(command) => admin::run(&command, &cli.config),
    }
}

/// `musterd serve`: reads the configuration, the machine tokens and the database password,
/// claims the admin socket (answering "starting" until the store is ready so `migrate`
/// sees `musterd` as running), opens the store ([`start_store`]: connect with backoff, then
/// the schema check), and serves over it ([`serve_with_admin_socket`]). A drifted schema or
/// a database at another schema version, or a refused sign-in, ends it with status 78, which
/// the unit doesn't restart; the store failing to answer in time during the start, with
/// status 6 ([`StartupError::exit_code`]).
async fn serve_command(config_path: &std::path::Path) -> anyhow::Result<ExitCode> {
    let config = Config::load(config_path).context("reading the configuration")?;
    let tokens = admin::load_machine_tokens(&config.machine_tokens)
        .context("reading the machine-token file")?;
    let credentials = std::env::var_os(CREDENTIALS_DIRECTORY)
        .map(PathBuf::from)
        .context("$CREDENTIALS_DIRECTORY isn't set: start musterd from its systemd unit")?;
    let password_path = credentials.join(PASSWORD_CREDENTIAL);
    let password = read_password(&password_path)?.into_password();
    let options = connect_options(&config, password);

    let mut admin = tokio::select! {
        bound = admin::AdminSocket::bind() => bound?,
        () = shutdown_signal() => {
            tracing::info!("stopped before binding the admin socket");
            return Ok(ExitCode::SUCCESS);
        }
    };
    let store = tokio::select! {
        opened = start_store(options.clone(), Backoff::DEFAULT) => opened,
        never = admin.serve_starting() => match never {},
        () = shutdown_signal() => {
            tracing::info!("stopped while waiting for SurrealDB");
            return Ok(ExitCode::SUCCESS);
        }
    };
    let store = match store {
        Ok(store) => store,
        Err(error) => {
            if matches!(error, StartupError::SignInRejected(_)) {
                tracing::error!(
                    user = %config.database_user,
                    password_file = %password_path.display(),
                    "SurrealDB refused the sign-in; check the database user and password file"
                );
            }
            log_startup_failure(&error);
            return Ok(ExitCode::from(error.exit_code()));
        }
    };
    // The change feed's connection, apart from the one the requests share: the notifier's, and
    // every read of the feed (the stream's, the search index keeper's and the clock guard's). The SDK answers a reply past
    // its limit by resetting the connection it came on, failing every call in flight there, so
    // the feed's reads, whose change sets grow with the data, can't fail requests (GitHub
    // #459). The schema was checked on the first.
    let feed_store = tokio::select! {
        opened = open_store(options, Backoff::DEFAULT) => opened,
        never = admin.serve_starting() => match never {},
        () = shutdown_signal() => {
            tracing::info!("stopped while waiting for SurrealDB");
            return Ok(ExitCode::SUCCESS);
        }
    };
    let feed_store = match feed_store {
        Ok(store) => store,
        Err(error) => {
            log_startup_failure(&error);
            return Ok(ExitCode::from(error.exit_code()));
        }
    };
    // Once serving, a store call that times out fails its request with exit 6 and is tried
    // again by the reaper's and the cleanup's next pass; it never stops the server.
    serve_with_admin_socket(
        Arc::new(store),
        Arc::new(feed_store),
        config,
        auth::local_whois(),
        tokens,
        admin,
    )
    .await?;
    Ok(ExitCode::SUCCESS)
}

// ---- The startup wiring: `musterd` on the real store (D3) ----------------------------

/// The exit status for a database whose schema isn't this binary's or whose sign-in is
/// refused (`EX_CONFIG` in sysexits): the unit's `RestartPreventExitStatus=78` leaves `musterd` down, since a restart
/// can't cure it (docs/operations.md, "Services on the PC").
pub const EXIT_SCHEMA: u8 = 78;

/// The SurrealDB namespace `musterd` serves.
pub const NAMESPACE: &str = "muster";

/// The SurrealDB database `musterd` serves.
pub const DATABASE: &str = "main";

/// The variable systemd's `LoadCredential=` names the credentials directory in.
pub const CREDENTIALS_DIRECTORY: &str = "CREDENTIALS_DIRECTORY";

/// The credential holding the `musterd` database user's password
/// (docs/security.md, "SurrealDB credentials").
pub const PASSWORD_CREDENTIAL: &str = "musterd.pass";

/// A password read from its file. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    #[cfg(test)]
    pub(crate) fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// The password's text, for the caller that sends it.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Converts the secret into a [`Password`] for [`muster_store`].
    pub fn into_password(self) -> Password {
        Password::new(self.0)
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Why a password file can't be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PasswordFileError {
    /// The file couldn't be read or isn't UTF-8.
    #[error("can't read the password file {}", .path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// The file holds no password.
    #[error("the password file {} is empty", .0.display())]
    Empty(PathBuf),
    /// The password holds a control character, such as a second line.
    #[error("the password in {} holds a control character or a second line", .0.display())]
    ControlCharacter(PathBuf),
    /// Group or others may read or change the file: its mode has a bit in `0o077`.
    #[error(
        "the password file {path} has mode {mode:04o}, so other users may read it: \
         make it yours alone with `chmod 600 {path}`",
        path = .path.display()
    )]
    Exposed {
        /// The file.
        path: PathBuf,
        /// Its permission bits.
        mode: u32,
    },
    /// The file belongs to another user than the one reading it, and not to root.
    #[error(
        "the password file {path} belongs to uid {owner}, not to this user (uid {user}) or \
         root, so that user may read or change it: give it to this user with \
         `chown {user} {path}`, then `chmod 600 {path}`",
        path = .path.display()
    )]
    Owner {
        /// The file.
        path: PathBuf,
        /// Its owner.
        owner: u32,
        /// The effective user reading it.
        user: u32,
    },
}

/// Whether a password file with `mode` and `owner`, read by the effective user `user`, is
/// private enough to use (docs/security.md, "Password file format"): no permission bit for
/// group or others, and owned by `user` or by root. Root may read any user's file: that is
/// `sudo musterd admin define-users`, which reads the user's own `musterd.pass`, `admin.pass`
/// and `backup.pass` beside root's `/etc/muster/root.pass`.
///
/// # Errors
/// [`PasswordFileError::Exposed`] or [`PasswordFileError::Owner`].
pub fn check_password_file(
    path: &std::path::Path,
    mode: u32,
    owner: u32,
    user: u32,
) -> Result<(), PasswordFileError> {
    if mode & 0o077 != 0 {
        return Err(PasswordFileError::Exposed {
            path: path.to_owned(),
            mode: mode & 0o7777,
        });
    }
    if owner != user && owner != 0 && user != 0 {
        return Err(PasswordFileError::Owner {
            path: path.to_owned(),
            owner,
            user,
        });
    }
    Ok(())
}

/// Reads a password from `path`: the file's text without at most one trailing `\n` or `\r\n`
/// (docs/security.md, "SurrealDB credentials"). Both `musterd serve` and `musterd admin`
/// use this reader so every password file follows one rule. The file must be private
/// ([`check_password_file`]), as the opened file's own metadata says, so a file replaced
/// between the check and the read can't slip through.
///
/// # Errors
/// [`PasswordFileError::Read`] when the file can't be read or isn't UTF-8;
/// [`PasswordFileError::Exposed`] or [`PasswordFileError::Owner`] when it isn't private;
/// [`PasswordFileError::Empty`] when nothing remains after dropping one trailing newline;
/// [`PasswordFileError::ControlCharacter`] when any control character (including a second
/// newline or a lone `\r`) remains.
pub fn read_password(path: &std::path::Path) -> Result<Secret, PasswordFileError> {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    let unreadable = |source| PasswordFileError::Read {
        path: path.to_owned(),
        source,
    };
    let mut file = std::fs::File::open(path).map_err(unreadable)?;
    let metadata = file.metadata().map_err(unreadable)?;
    check_password_file(
        path,
        metadata.mode(),
        metadata.uid(),
        rustix::process::geteuid().as_raw(),
    )?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(unreadable)?;
    let password = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    if password.is_empty() {
        return Err(PasswordFileError::Empty(path.to_owned()));
    }
    if password.chars().any(char::is_control) {
        return Err(PasswordFileError::ControlCharacter(path.to_owned()));
    }
    Ok(Secret(password.to_owned()))
}

/// How `musterd` connects: to `config.database_url`, namespace [`NAMESPACE`] and database
/// [`DATABASE`], as `config.database_user`, with the store's default session, retry and
/// timeout policies.
pub fn connect_options(config: &Config, password: Password) -> ConnectOptions {
    ConnectOptions::new(
        config.database_url.as_str(),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: config.database_user.clone(),
            password,
        },
    )
}

/// Why `musterd` can't serve over the store.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StartupError {
    /// The database records another schema version than this binary's
    /// ([`WrongSchemaVersion`], the error's source).
    #[error("the database's schema version isn't this binary's")]
    WrongVersion(#[source] StoreError),
    /// The database's definitions differ from the ones this binary's schema version
    /// expects; each difference is logged.
    #[error("the database's schema differs from this binary's in {} definitions", .0.len())]
    Drift(Vec<SchemaDifference>),
    /// SurrealDB rejected the configured credentials; retrying cannot fix them.
    #[error("SurrealDB refused the database user's sign-in")]
    SignInRejected(#[source] StoreError),
    /// The store didn't answer in time, or failed, after it had connected.
    #[error("the database didn't answer")]
    Unavailable(#[source] StoreError),
}

impl StartupError {
    /// The status `musterd` exits with: [`EXIT_SCHEMA`] (78) for a schema or credential
    /// configuration a restart can't cure, and 6 ([`muster_core::ExitCode::Unreachable`]) for
    /// a store that didn't answer, which the unit restarts.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::WrongVersion(_) | Self::Drift(_) | Self::SignInRejected(_) => EXIT_SCHEMA,
            Self::Unavailable(_) => Exit::Unreachable.code(),
        }
    }
}

/// Opens the store and checks its schema before anything is served: [`open_store`], then
/// [`check_schema`].
///
/// # Errors
/// As those two.
pub async fn start_store(
    options: ConnectOptions,
    backoff: Backoff,
) -> Result<SurrealStore, StartupError> {
    let store = open_store(options, backoff).await?;
    check_schema(&store).await?;
    Ok(store)
}

/// Connects to SurrealDB, retrying with `backoff` (each failure logged at `warn`) until it
/// answers: `musterd`'s user unit can't be ordered after SurrealDB's system unit, so it waits
/// for it here (docs/operations.md). An unreachable or busy server, or a read that timed
/// out, is retried; a wrong schema version or refused sign-in is a configuration error.
///
/// # Errors
/// [`StartupError::WrongVersion`] when the database is at another schema version than this
/// binary's ([`WrongSchemaVersion::of`]), or [`StartupError::SignInRejected`] when SurrealDB
/// rejects the credentials ([`muster_store::SignInRejected::of`]). Neither is retried.
pub async fn open_store(
    options: ConnectOptions,
    backoff: Backoff,
) -> Result<SurrealStore, StartupError> {
    let mut wait = backoff.first;
    let mut attempts = 0_u32;
    loop {
        attempts = attempts.saturating_add(1);
        match SurrealStore::open(options.clone()).await {
            Ok(store) => {
                tracing::info!(
                    endpoint = options.endpoint,
                    attempts,
                    "connected to SurrealDB"
                );
                return Ok(store);
            }
            Err(error) if WrongSchemaVersion::of(&error).is_some() => {
                return Err(StartupError::WrongVersion(error));
            }
            Err(error) if muster_store::SignInRejected::of(&error).is_some() => {
                return Err(StartupError::SignInRejected(error));
            }
            Err(error) => {
                tracing::warn!(
                    endpoint = options.endpoint,
                    error = with_causes(&error),
                    retry_in = ?wait,
                    "can't connect to SurrealDB yet"
                );
                tokio::time::sleep(wait).await;
                wait = wait.saturating_mul(2).min(backoff.max);
            }
        }
    }
}

/// S1b's schema check: compares the database's definitions with the ones this binary's
/// schema version expects ([`SurrealStore::schema_drift`]).
///
/// # Errors
/// [`StartupError::Drift`] with every difference; [`StartupError::Unavailable`] when the
/// read fails or runs out of time.
pub async fn check_schema(store: &SurrealStore) -> Result<(), StartupError> {
    let drift = store
        .schema_drift()
        .await
        .map_err(StartupError::Unavailable)?;
    if drift.is_empty() {
        Ok(())
    } else {
        Err(StartupError::Drift(drift))
    }
}

/// Logs why the start failed, once, with each difference of a drifted schema on a line of
/// its own, which `muster doctor` reads back from the journal.
fn log_startup_failure(error: &StartupError) {
    if let StartupError::Drift(drift) = error {
        for difference in drift {
            tracing::error!(%difference, "schema drift");
        }
    }
    tracing::error!(
        error = with_causes(error),
        status = error.exit_code(),
        "musterd can't serve"
    );
}

/// An error and its causes on one line, as `{:#}` shows an `anyhow::Error`.
fn with_causes(error: &dyn core::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

// ---- The application ----------------------------------------------------------------

/// Whether `musterd`'s clock has passed the newest versionstamp in the change feed. While it
/// hasn't, writes are refused (exit 5) and `/readyz` fails (docs/topology.md, "When
/// something is down"; ADR 0004). The clock guard (D3) sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClockState {
    /// The clock is ahead of the feed: all is well.
    InStep,
    /// The clock is behind the newest versionstamp.
    BehindFeed,
}

/// What the running server knows about itself, shared by every request: the schema version
/// last read from the database (for `Muster-Schema-Version`) and the clock guard's verdict.
#[derive(Debug)]
pub struct Vitals {
    schema: Mutex<Option<SchemaVersion>>,
    clock: AtomicU8,
}

impl Default for Vitals {
    fn default() -> Self {
        Self {
            schema: Mutex::new(None),
            clock: AtomicU8::new(Self::IN_STEP),
        }
    }
}

impl Vitals {
    const IN_STEP: u8 = 0;
    const BEHIND: u8 = 1;

    /// The schema version the database last reported, if it has been read.
    pub fn schema_version(&self) -> Option<SchemaVersion> {
        *self.schema.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records the schema version the database reported.
    pub fn set_schema_version(&self, version: SchemaVersion) {
        *self.schema.lock().unwrap_or_else(PoisonError::into_inner) = Some(version);
    }

    /// The clock guard's last verdict.
    pub fn clock(&self) -> ClockState {
        match self.clock.load(Ordering::Acquire) {
            Self::BEHIND => ClockState::BehindFeed,
            _ => ClockState::InStep,
        }
    }

    /// Records the clock guard's verdict.
    pub fn set_clock(&self, state: ClockState) {
        let value = match state {
            ClockState::BehindFeed => Self::BEHIND,
            _ => Self::IN_STEP,
        };
        self.clock.store(value, Ordering::Release);
    }
}

/// `musterd`'s clock: every lease, event and deferral takes its time from here, never from a
/// client (docs/operations.md). Tests substitute their own.
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// What every handler shares: the store, the configuration, the clock and the vitals.
pub struct AppState<S> {
    store: Arc<S>,
    feed_store: Arc<S>,
    guard_paging: Arc<FeedPaging>,
    config: Arc<Config>,
    clock: Clock,
    vitals: Arc<Vitals>,
    started: Arc<OnceLock<Timestamp>>,
    metrics: Arc<metrics::Metrics>,
    notices: Arc<notifier::Hub>,
    reports: Arc<routes::Reports>,
    searches: Arc<routes::SearchGate>,
    pages: Arc<routes::PageGate>,
    imports: Arc<routes::ImportGate>,
    writes: Arc<routes::WriteGate>,
    search: Arc<search_index::Indexer>,
    stopping: Arc<tokio::sync::watch::Sender<bool>>,
}

impl<S> Clone for AppState<S> {
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            feed_store: Arc::clone(&self.feed_store),
            guard_paging: Arc::clone(&self.guard_paging),
            config: Arc::clone(&self.config),
            clock: Arc::clone(&self.clock),
            vitals: Arc::clone(&self.vitals),
            started: Arc::clone(&self.started),
            metrics: Arc::clone(&self.metrics),
            notices: Arc::clone(&self.notices),
            reports: Arc::clone(&self.reports),
            searches: Arc::clone(&self.searches),
            pages: Arc::clone(&self.pages),
            imports: Arc::clone(&self.imports),
            writes: Arc::clone(&self.writes),
            search: Arc::clone(&self.search),
            stopping: Arc::clone(&self.stopping),
        }
    }
}

impl<S> std::fmt::Debug for AppState<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("config", &self.config)
            .field("vitals", &self.vitals)
            .finish_non_exhaustive()
    }
}

impl<S> AppState<S> {
    /// State over a store, with the system clock.
    pub fn new(store: Arc<S>, config: Config) -> Self {
        let search = Arc::new(search_index::Indexer::for_config(&config));
        Self {
            feed_store: Arc::clone(&store),
            guard_paging: Arc::default(),
            store,
            config: Arc::new(config),
            clock: Arc::new(Timestamp::now),
            vitals: Arc::new(Vitals::default()),
            started: Arc::new(OnceLock::from(Timestamp::now())),
            metrics: Arc::new(metrics::Metrics::new()),
            notices: Arc::new(notifier::Hub::new()),
            reports: Arc::default(),
            searches: Arc::default(),
            pages: Arc::default(),
            imports: Arc::default(),
            writes: Arc::default(),
            search,
            stopping: Arc::new(tokio::sync::watch::Sender::new(false)),
        }
    }

    /// The same state with the change feed's readers on `store`: the notifier, the stream, the
    /// search index's keeper and the clock guard. In `musterd serve` it is a connection of their own, so that a reply too
    /// large for the SDK, which resets the connection it came on and fails every call in
    /// flight there, can't fail the requests' calls (GitHub #459).
    #[must_use]
    pub fn with_feed_store(mut self, store: Arc<S>) -> Self {
        self.feed_store = store;
        self
    }

    /// The same state with another clock, for tests that need a time they control.
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.started = Arc::new(OnceLock::new());
        self.clock = clock;
        self
    }

    pub(crate) fn metrics(&self) -> &Arc<metrics::Metrics> {
        &self.metrics
    }

    /// What the notifier shares with the requests and the reaper: the inbox's wake-ups, the
    /// scans' notices on their way to the notifier's write, and its settings.
    pub fn notices(&self) -> &Arc<notifier::Hub> {
        &self.notices
    }

    /// The store.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// The store the notifier reads and writes through, and the stream, the search index's
    /// keeper and the clock guard read the change feed through: [`AppState::store`] unless [`AppState::with_feed_store`]
    /// gave it another.
    pub fn feed_store(&self) -> &S {
        &self.feed_store
    }

    /// The clock guard's paging of the change feed, its own as each reader's is
    /// ([`Store::changes_since_paged`]).
    pub(crate) fn guard_paging(&self) -> &FeedPaging {
        &self.guard_paging
    }

    /// The configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// `musterd`'s clock now.
    pub fn now(&self) -> Timestamp {
        let now = (self.clock)();
        // An injected clock is first read by the operation that needs it.
        self.started.get_or_init(|| now);
        now
    }

    /// When each machine last had a load sample kept.
    pub(crate) fn reports(&self) -> &routes::Reports {
        &self.reports
    }

    /// The search index's keeper, which the routes hand their writes to and a search asks for
    /// the index ([`search_index::Indexer`]).
    pub fn search(&self) -> &Arc<search_index::Indexer> {
        &self.search
    }

    /// The cap on searches across every project at once ([`routes::SearchGate`]).
    pub(crate) fn searches(&self) -> &routes::SearchGate {
        &self.searches
    }

    /// The shared cap on task lists and task histories.
    pub(crate) fn pages(&self) -> &routes::PageGate {
        &self.pages
    }

    /// What bounds the memory of all imports together.
    pub(crate) fn imports(&self) -> &routes::ImportGate {
        &self.imports
    }

    /// What bounds the memory of all other writes together.
    pub(crate) fn writes(&self) -> &routes::WriteGate {
        &self.writes
    }

    /// The shared vitals.
    pub fn vitals(&self) -> &Arc<Vitals> {
        &self.vitals
    }

    /// Tells the requests that would otherwise outlast a stop, `GET /v1/stream` and the
    /// inbox's long poll, that the server is stopping, so each ends or answers at once and the
    /// graceful drain isn't held up by them (GitHub #216). [`serve`] and the API's listeners
    /// call it on their shutdown signal.
    pub fn stop(&self) {
        self.stopping.send_replace(true);
    }

    /// Completes once [`Self::stop`] has been called, at once if it already has.
    pub fn stopping(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut stopping = self.stopping.subscribe();
        async move {
            // The sender lives as long as any state does, so an error is only a state gone.
            let _ = stopping.wait_for(|stopping| *stopping).await;
        }
    }
}

/// The whole server as a router, with no socket: the `/v1` routes ([`routes::router`]),
/// `/v1/doctor` ([`doctor::router`]), `/v1/stream` ([`stream::router`]), `/metrics`
/// ([`metrics::router`]), the health checks, the problem fallbacks and the layers of the
/// request path, `metrics::layer` among them. In Tailscale mode, it needs the request's
/// peer address in its extensions (`ConnectInfo<SocketAddr>`), which [`serve`] supplies.
pub fn router<S, W>(state: AppState<S>, auth: Arc<Auth<W>>) -> Router
where
    S: Store + 'static,
    W: WhoIs + 'static,
{
    let vitals = Arc::clone(&state.vitals);
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz::<S>))
        .merge(routes::router::<S>())
        .merge(doctor::router::<S>())
        .merge(metrics::router::<S>())
        .merge(stream::router::<S>())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            routes::validate_query::<S>,
        ))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        // Inside authentication, so an unauthorized caller is told only that.
        .layer(middleware::from_fn(compression::refuse_unknown_codings))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            refuse_old_cli::<S>,
        ))
        .layer(middleware::from_fn_with_state(
            auth,
            auth::authenticate::<W>,
        ))
        .layer(middleware::from_fn(compression::answers))
        .layer(middleware::from_fn_with_state(
            Arc::clone(state.metrics()),
            metrics::layer,
        ))
        .layer(middleware::from_fn_with_state(vitals, version_headers))
        .layer(middleware::from_fn(access_log))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(RandomRequestId))
        .with_state(state)
}

/// Serves `router` on `listener` until `shutdown` completes, then ends the open streams and
/// long polls ([`AppState::stop`]) and lets in-flight requests finish. Each connection's peer
/// address goes to the peer check.
///
/// # Errors
/// When the listener fails.
pub async fn serve<S, W>(
    listener: TcpListener,
    state: AppState<S>,
    auth: Arc<Auth<W>>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()>
where
    S: Store + 'static,
    W: WhoIs + 'static,
{
    let stopping = state.clone();
    axum::serve(
        listener,
        router(state, auth).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.await;
        stopping.stop();
    })
    .await
}

/// Binds the configured listeners and serves over `store` until `SIGTERM` or `SIGINT`, with
/// the background tasks beside it from the start: the admin socket
/// ([`admin::serve_socket`]), the reaper ([`reaper::run`]), the cleanup ([`cleanup::run`]),
/// the notifier ([`notifier::run`]) and the health timer ([`health::run`]). They are dropped
/// when the API stops; any of them returning first stops the server.
///
/// # Errors
/// When the address can't be bound, the server fails, or a background task fails or stops.
pub async fn serve_with_store<S, W>(
    store: Arc<S>,
    config: Config,
    whois: W,
    tokens: MachineTokens,
) -> anyhow::Result<()>
where
    S: Store + 'static,
    W: WhoIs + 'static,
{
    let auth = Arc::new(Auth::for_config(whois, &config, Arc::new(tokens)));
    let state = AppState::new(store, config);
    prepare_to_serve(&state).await;
    let admin = admin::serve_socket(state.clone(), Arc::clone(auth.tokens()));
    run_server(state, auth, admin).await
}

/// Like [`serve_with_store`], using an [`admin::AdminSocket`] already bound before the
/// store connected, with the change feed's readers on `feed_store`
/// ([`AppState::with_feed_store`]). While startup preparation sets the cautious clock state and reads the
/// initial schema version, the socket keeps answering `"starting"`; once ready, it serves
/// full requests on the same listener with no gap.
///
/// # Errors
/// When the address can't be bound, the server fails, or a background task fails or stops.
pub async fn serve_with_admin_socket<S, W>(
    store: Arc<S>,
    feed_store: Arc<S>,
    config: Config,
    whois: W,
    tokens: MachineTokens,
    mut admin: admin::AdminSocket,
) -> anyhow::Result<()>
where
    S: Store + 'static,
    W: WhoIs + 'static,
{
    let auth = Arc::new(Auth::for_config(whois, &config, Arc::new(tokens)));
    let state = AppState::new(store, config).with_feed_store(feed_store);
    tokio::select! {
        () = prepare_to_serve(&state) => {}
        never = admin.serve_starting() => match never {},
    }
    let admin = admin.serve(state.clone(), Arc::clone(auth.tokens()));
    run_server(state, auth, admin).await
}

async fn run_server<S, W, A>(state: AppState<S>, auth: Arc<Auth<W>>, admin: A) -> anyhow::Result<()>
where
    S: Store + 'static,
    W: WhoIs + 'static,
    A: Future<Output = anyhow::Result<()>>,
{
    let metrics = Arc::clone(state.metrics());
    let reaper = Box::pin(metrics.observe_store(reaper::run(state.clone())));
    let cleanup = Box::pin(metrics.observe_store(cleanup::run(state.clone())));
    let notifier = Box::pin(metrics.observe_store(notifier::run(state.clone())));
    let health = Box::pin(metrics.observe_store(health::run(state.clone())));
    let search = Box::pin(metrics.observe_store(search_index::run(state.clone())));
    let admin = Box::pin(metrics.observe_store(admin));
    let api = Box::pin(serve_api(state, auth, |_| (), shutdown_signal()));
    tokio::select! {
        served = api => served?,
        () = metrics::sample(Arc::clone(&metrics)) => unreachable!("metrics sampler stopped"),
        ended = admin => return Err(stopped("the admin socket", ended)),
        ended = reaper => return Err(stopped("the reaper", ended)),
        ended = cleanup => return Err(stopped("the cleanup", ended)),
        ended = notifier => return Err(stopped("the notifier", ended)),
        ended = health => return Err(stopped("the health timer", ended)),
        ended = search => return Err(stopped("the search index's keeper", ended)),
    }
    tracing::info!("stopped");
    Ok(())
}

/// Binds the validated TCP address and/or Unix socket before serving either listener.
/// `listening` is told the TCP address it got, once both listen: a test's `bind` asks for port
/// 0, so that no port is picked and freed for this to bind again.
async fn serve_api<S, W>(
    state: AppState<S>,
    auth: Arc<Auth<W>>,
    listening: impl FnOnce(SocketAddr) + Send,
    shutdown: impl Future<Output = ()> + Send,
) -> anyhow::Result<()>
where
    S: Store + 'static,
    W: WhoIs + 'static,
{
    let peer_check = &state.config().peer_check;
    let unix = if let Some(path) = peer_check.socket() {
        Some(admin::bind_api(path).await?)
    } else {
        None
    };
    let tcp = if let Some(addr) = peer_check.bind() {
        let listener =
            bind_validated_with(addr, Retry::for_platform(), Backoff::DEFAULT, bind_once).await?;
        tracing::info!(address = %addr, "listening");
        listening(listener.local_addr()?);
        Some(listener)
    } else {
        None
    };

    // The same shutdown signal drains both listeners, including when they start together,
    // and ends the open streams and long polls, which would hold up the drain.
    let (stop, mut tcp_stop) = tokio::sync::watch::channel(());
    let mut unix_stop = stop.subscribe();
    let stopping = state.clone();
    let app = router(state, auth);
    let tcp = async {
        if let Some(listener) = tcp {
            axum::serve(
                listener,
                app.clone()
                    .into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = tcp_stop.changed().await;
            })
            .await?;
        }
        io::Result::Ok(())
    };
    let unix = async {
        if let Some(listener) = unix {
            axum::serve(listener, app.clone())
                .with_graceful_shutdown(async move {
                    let _ = unix_stop.changed().await;
                })
                .await?;
        }
        io::Result::Ok(())
    };
    let serve = async { tokio::try_join!(tcp, unix).map(|_| ()) };
    tokio::pin!(serve);
    tokio::select! {
        result = &mut serve => result?,
        () = shutdown => {
            stopping.stop();
            let _ = stop.send(());
            serve.await?;
        }
    }
    Ok(())
}

/// Holds writes before any background future is polled or listener bound. The reaper's
/// clock guard releases the hold only after its first successful reading.
///
/// Reads the database's status once before anything is served, so the schema version is in
/// the log at the start and `Muster-Schema-Version` is on every response from the first
/// (docs/cli-and-api.md, "Versions"), not only once `/readyz` or `/v1/status` has read it.
/// A failed read is logged, and the server starts anyway: `/readyz` reads it again.
async fn prepare_to_serve<S: Store>(state: &AppState<S>) {
    state.vitals().set_clock(ClockState::BehindFeed);
    match state.store().status().await {
        Ok(db) => {
            state.vitals().set_schema_version(db.schema_version);
            tracing::info!(
                schema_version = db.schema_version.0,
                surrealdb_version = db.surrealdb_version,
                "the database's versions"
            );
        }
        Err(error) => tracing::warn!(
            error = %error,
            "can't read the database's schema version at the start; /readyz reads it again"
        ),
    }
}

/// Why the server stops when a background task ended while the API still ran: its error,
/// or that it stopped at all, which it never should.
fn stopped(task: &str, ended: anyhow::Result<()>) -> anyhow::Error {
    match ended {
        Ok(()) => anyhow::anyhow!("{task} stopped while the server ran"),
        Err(error) => error.context(format!("{task} failed")),
    }
}

/// Completes on `SIGTERM` (systemd's stop) or `SIGINT` (Ctrl-C).
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let term = signal(SignalKind::terminate());
    let interrupt = signal(SignalKind::interrupt());
    match (term, interrupt) {
        (Ok(mut term), Ok(mut interrupt)) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = interrupt.recv() => {}
            }
        }
        // Without signal handlers the server could never be stopped cleanly: run until
        // killed, and say so.
        (term, interrupt) => {
            tracing::error!(?term, ?interrupt, "can't listen for stop signals");
            std::future::pending::<()>().await;
        }
    }
}

// ---- The layers and the health checks -----------------------------------------------

/// Random 64-bit request ids, as hex.
#[derive(Debug, Clone, Copy)]
struct RandomRequestId;

impl MakeRequestId for RandomRequestId {
    fn make_request_id<B>(&mut self, _request: &axum::http::Request<B>) -> Option<RequestId> {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).ok()?;
        HeaderValue::from_str(&hex::encode(bytes))
            .ok()
            .map(RequestId::new)
    }
}

const REQUEST_ID: &str = "x-request-id";

/// One log line per request, with its id, agent, method, path, status and latency
/// (docs/operations.md, "Health and observability").
async fn access_log(request: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let request_id = header_text(request.headers(), REQUEST_ID).map(str::to_owned);
    let response = next.run(request).await;
    let agent = response
        .extensions()
        .get::<Caller>()
        .and_then(|caller| caller.agent.as_ref())
        .map(ToString::to_string);
    tracing::info!(
        request_id,
        agent,
        %method,
        path,
        status = response.status().as_u16(),
        latency_us = started.elapsed().as_micros(),
        "request"
    );
    response
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Refuses a `muster` CLI older than [`MIN_CLI_VERSION`] before anything is read or written
/// (426, exit 7). The CLI checks the minimum itself only once it has the answer, which is
/// too late for a claim or a create. Only a request whose `Muster-CLI-Version` is a version
/// is judged: one without the header (curl, a script, a generated client) or with something
/// else in it is served.
async fn refuse_old_cli<S: Store + 'static>(
    State(state): State<AppState<S>>,
    request: Request,
    next: Next,
) -> Response {
    let theirs = header_text(request.headers(), HEADER_CLI_VERSION).and_then(CliVersion::parse);
    match (theirs, CliVersion::parse(MIN_CLI_VERSION)) {
        (Some(theirs), Some(min)) if theirs < min => {
            // Taken before the answer: a client still sending a large body would otherwise
            // see the connection close instead of the refusal.
            state.writes().discard(request.into_body()).await;
            ApiError::new(Exit::VersionMismatch, cli_too_old(&min, &theirs)).into_response()
        }
        _ => next.run(request).await,
    }
}

/// `Muster-API-Version`, `Muster-Schema-Version` (once the database has been read) and
/// `Muster-Min-CLI-Version` on every response, errors included.
async fn version_headers(
    State(vitals): State<Arc<Vitals>>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let mut put = |name: &'static str, value: HeaderValue| {
        // The names are constants, which are valid header names.
        if let Ok(name) = HeaderName::from_bytes(name.as_bytes()) {
            headers.insert(name, value);
        }
    };
    put(HEADER_API_VERSION, HeaderValue::from(API_VERSION));
    put(
        HEADER_MIN_CLI_VERSION,
        HeaderValue::from_static(MIN_CLI_VERSION),
    );
    if let Some(schema) = vitals.schema_version() {
        put(HEADER_SCHEMA_VERSION, HeaderValue::from(schema.0));
    }
    response
}

/// An unknown path: not found, as a problem.
async fn not_found() -> ApiError {
    ApiError::new(Exit::NotFound, "no such route")
}

/// A known path with the wrong method: a refused request, as a problem.
async fn method_not_allowed() -> ApiError {
    ApiError::new(Exit::BadInput, "method not allowed")
}

/// `GET /healthz`: 200 while the process runs.
async fn healthz() -> &'static str {
    "ok"
}

/// What `/readyz` says when the database answers.
#[derive(Debug, Serialize)]
struct ReadyReport {
    status: &'static str,
    surrealdb_version: String,
    schema_version: u32,
}

/// `GET /readyz`: 200 only when the database answers a read within [`READYZ_TIMEOUT`] and
/// the clock is ahead of the change feed.
async fn readyz<S: Store + 'static>(
    State(state): State<AppState<S>>,
) -> ApiResult<Json<ReadyReport>> {
    if state.vitals.clock() == ClockState::BehindFeed {
        return Err(ApiError::new(
            Exit::Busy,
            "the clock is behind the change feed; writes are refused",
        ));
    }
    let status = tokio::time::timeout(READYZ_TIMEOUT, state.store.status())
        .await
        .map_err(|_| ApiError::new(Exit::Unreachable, "the database didn't answer in time"))??;
    state.vitals.set_schema_version(status.schema_version);
    Ok(Json(ReadyReport {
        status: "ready",
        surrealdb_version: status.surrealdb_version,
        schema_version: status.schema_version.0,
    }))
}

// ---- The bind -----------------------------------------------------------------------

/// How long to wait between bind attempts that fail with "address not available": from
/// `first`, doubling, up to `max` (docs/topology.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// The first wait.
    pub first: Duration,
    /// The longest wait.
    pub max: Duration,
}

impl Backoff {
    /// 1 second, doubling to 10.
    pub const DEFAULT: Self = Self {
        first: Duration::from_secs(1),
        max: Duration::from_secs(10),
    };
}

/// Whether a bind that fails with `EADDRNOTAVAIL` is retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Retry {
    /// Wait and try again, until Tailscale has brought the address up (macOS, which has no
    /// `IP_FREEBIND`). Any other error is still fatal.
    OnAddressNotAvailable,
    /// Fail at once (Linux: `IP_FREEBIND` makes the bind succeed whatever the address).
    Never,
}

impl Retry {
    /// What this platform needs.
    pub const fn for_platform() -> Self {
        if cfg!(target_os = "linux") {
            Self::Never
        } else {
            Self::OnAddressNotAvailable
        }
    }
}

/// Why the listener couldn't be built.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BindError {
    /// The address isn't one `musterd` listens on.
    #[error(transparent)]
    Address(#[from] BindAddressError),
    /// The operating system refused the bind or the listen.
    #[error("can't listen on {addr}")]
    Io {
        /// The address.
        addr: SocketAddrV4,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
}

/// One bind attempt: IPv4, `SO_REUSEADDR`, and on Linux `IP_FREEBIND`, so the bind succeeds
/// before Tailscale has brought the address up and the listener keeps working when the
/// address leaves and returns (spike P0.9). The socket is non-blocking, for tokio.
fn bind_once(addr: SocketAddrV4) -> io::Result<std::net::TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    #[cfg(target_os = "linux")]
    socket.set_freebind_v4(true)?;
    socket.bind(&addr.into())?;
    // Some nonzero IPv4 addresses can have wildcard binding semantics on Linux.
    if socket
        .local_addr()?
        .as_socket_ipv4()
        .is_some_and(|local| local.ip().is_unspecified())
    {
        return Err(io::Error::other(
            "the bind resolved to the wildcard address",
        ));
    }
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Builds the listener for `addr`: checks the address ([`check_bind_address`]), then binds
/// it, retrying as `retry` says, with `backoff` between attempts and each failure logged at
/// `warn` with the address. It never falls back to another address, `0.0.0.0` least of all.
///
/// # Errors
/// [`BindError::Address`] for an address outside Tailscale's range and `127.0.0.1`;
/// [`BindError::Io`] for any error that isn't retried, such as `EADDRINUSE` or `EACCES`.
pub async fn bind_listener(
    addr: SocketAddrV4,
    retry: Retry,
    backoff: Backoff,
) -> Result<TcpListener, BindError> {
    bind_with(addr, retry, backoff, bind_once).await
}

async fn bind_with(
    addr: SocketAddrV4,
    retry: Retry,
    backoff: Backoff,
    attempt: impl FnMut(SocketAddrV4) -> io::Result<std::net::TcpListener>,
) -> Result<TcpListener, BindError> {
    check_bind_address(*addr.ip())?;
    bind_validated_with(addr, retry, backoff, attempt).await
}

async fn bind_validated_with(
    addr: SocketAddrV4,
    retry: Retry,
    backoff: Backoff,
    mut attempt: impl FnMut(SocketAddrV4) -> io::Result<std::net::TcpListener>,
) -> Result<TcpListener, BindError> {
    let mut wait = backoff.first;
    loop {
        match attempt(addr).and_then(TcpListener::from_std) {
            Ok(listener) => return Ok(listener),
            Err(source)
                if source.kind() == io::ErrorKind::AddrNotAvailable
                    && retry == Retry::OnAddressNotAvailable =>
            {
                tracing::warn!(
                    address = %addr,
                    error = %source,
                    retry_in = ?wait,
                    "can't bind yet: the address isn't available"
                );
                tokio::time::sleep(wait).await;
                wait = wait.saturating_mul(2).min(backoff.max);
            }
            Err(source) => return Err(BindError::Io { addr, source }),
        }
    }
}

#[cfg(test)]
mod tests;
