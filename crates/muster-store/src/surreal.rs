//! The SurrealDB store: the connection, its token sessions, the one transaction loop every
//! read and write goes through, the clock guard's read, and `impl Store`.
//!
//! The rules here are `muster-store`'s contract with the 4.0.1 SDK (docs/concurrency.md, "How
//! `muster-store` talks to SurrealDB"; docs/spikes/p0-5.md):
//!
//! - a conflict is `QueryError::TransactionConflict`, wherever it surfaces, and retries the
//!   whole transaction from `begin` to `commit` ([`RetryPolicy`]);
//! - every statement is checked ([`Tx::run`]), and any error cancels the transaction, since a
//!   client-side transaction doesn't abort on a failed statement;
//! - one password sign-in gives a token, the working connection authenticates with it, each
//!   transaction runs on a `clone()` of that token session, and a new connection with a fresh
//!   token replaces it before the token expires, or when it is found expired;
//! - no parameter is named `$token`, `$auth`, `$session` or `$access` ([`Param`]).
//!
//! `impl Store` calls one function per method, in the module of the task that fills it in
//! (docs/roadmap.md, "One owner per crate root"), so those tasks never edit this file.

use core::fmt;
use core::future::Future;
use core::num::NonZeroU32;
use core::time::Duration;
use std::borrow::Cow;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use jiff::Timestamp;
use muster_core::{
    ClaimToken, ClockCheck, HistoryEntry, Lease, Link, Note, NoteKind, Project, ProjectKey,
    ProjectName, RepoMatch, SearchText, Subscription, Task, TaskId, Versionstamp, check_clock,
};
use surrealdb::Surreal;
use surrealdb::engine::any::{self, Any};
use surrealdb::method::Transaction;
use surrealdb::opt::auth;
use surrealdb::types::{AuthError, Datetime, NotAllowedError, QueryError, SurrealValue, Value};
use tokio::time::Instant;

use crate::{
    AgentReport, BlockRequest, ChangeSet, ClaimGranted, ClaimRequest, CloseRequest, DatabaseStatus,
    EditGuard, ExpiredLease, NewNote, NewTask, PendingTask, ReadyQuery, Renewed, Respond,
    SearchHit, Store, StoreError, StoreResult, TaskFilter, TaskPatch, WriteContext, Written, claim,
    feed, lifecycle, meta, not_implemented, read, request, write,
};

/// The machine recorded on events `musterd` makes itself, with no request behind them: the
/// reaper's expiries, cleanup, and `musterd admin` (docs/data-model.md, `event.machine`). Their
/// actor is the [`muster_core::SystemActor`] that made them. Reserved: no client machine has
/// this name.
pub const SERVER_MACHINE: &str = "musterd";

// ---------------------------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------------------------

/// How to reach SurrealDB, and as whom.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// The endpoint: `ws://127.0.0.1:8000` in production (docs/topology.md); `mem://` or
    /// `surrealkv://<dir>` in tests, with the `embedded` feature.
    pub endpoint: String,
    /// The namespace: `muster` in production.
    pub namespace: String,
    /// The database: `main` in production.
    pub database: String,
    /// Who signs in.
    pub credentials: Credentials,
    /// When a token session is replaced.
    pub session: SessionPolicy,
    /// How commit conflicts are retried.
    pub retry: RetryPolicy,
}

impl ConnectOptions {
    /// Options for `endpoint`, namespace and database, signing in with `credentials`, with
    /// the default session and retry policies.
    pub fn new(
        endpoint: impl Into<String>,
        namespace: impl Into<String>,
        database: impl Into<String>,
        credentials: Credentials,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            namespace: namespace.into(),
            database: database.into(),
            credentials,
            session: SessionPolicy::default(),
            retry: RetryPolicy::default(),
        }
    }
}

/// Who a connection signs in as (docs/security.md, "SurrealDB credentials").
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Credentials {
    /// A database-level user on the namespace and database: `musterd` (editor) for the
    /// server, `muster_admin` (owner) for migrations.
    Database {
        /// The user's name.
        username: String,
        /// Its password.
        password: Password,
    },
    /// The root user, for setup and restores only.
    Root {
        /// The root user's name.
        username: String,
        /// Its password.
        password: Password,
    },
    /// No sign-in at all: an embedded engine (`mem://`, `surrealkv://`), which runs without
    /// authentication. A server refuses such a connection.
    Unauthenticated,
}

/// A password. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(String);

impl Password {
    /// Wraps a password.
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(<redacted>)")
    }
}

/// When the store replaces its token session with a new connection and a fresh token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionPolicy {
    /// How long a token lasts: the user's `DURATION FOR TOKEN`, 1 hour by default for a
    /// database user (docs/spikes/p0-5.md, SDK 3).
    pub token_lifetime: Duration,
    /// How long before the token expires the store opens the new connection. Transactions
    /// already running on the old one finish on it.
    pub renew_before: Duration,
}

impl SessionPolicy {
    /// How long after its sign-in a session is replaced: `token_lifetime - renew_before`, or
    /// at once when the margin is the whole lifetime.
    pub fn renew_after(self) -> Duration {
        self.token_lifetime.saturating_sub(self.renew_before)
    }
}

impl Default for SessionPolicy {
    fn default() -> Self {
        Self {
            token_lifetime: Duration::from_hours(1),
            renew_before: Duration::from_mins(5),
        }
    }
}

/// The single retry policy for commit conflicts (docs/concurrency.md, "Retries and timeouts"):
/// up to 3 retries, the `n`th after a jittered wait of `base << (n - 1)` to five times that,
/// so 5–25, 10–50 and 20–100 ms, 175 ms at most, inside the 200 ms budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retries after the first attempt.
    pub retries: u32,
    /// The shortest wait before the first retry.
    pub base: Duration,
}

impl RetryPolicy {
    /// The wait before retry `n` (from 1): uniform in `[base << (n - 1), 5 × that]`.
    fn backoff(self, n: u32) -> Duration {
        let low = self.base.saturating_mul(1 << n.saturating_sub(1).min(16));
        let spread = low.saturating_mul(4);
        let nanos = u64::try_from(spread.as_nanos()).unwrap_or(u64::MAX);
        low.saturating_add(Duration::from_nanos(fastrand::u64(0..=nanos)))
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            retries: 3,
            base: Duration::from_millis(5),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Errors from the SDK, classified by kind
// ---------------------------------------------------------------------------------------------

/// What an SDK error means to the transaction loop. Classified by kind, never by text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    /// A commit conflict: retry the whole transaction.
    Conflict,
    /// The token or session expired: open a new connection and retry.
    Expired,
    /// Anything else.
    Other,
}

pub(crate) fn classify(e: &surrealdb::Error) -> ErrorKind {
    if matches!(e.query_details(), Some(QueryError::TransactionConflict)) {
        return ErrorKind::Conflict;
    }
    if matches!(
        e.not_allowed_details(),
        Some(NotAllowedError::Auth(
            AuthError::TokenExpired | AuthError::SessionExpired
        ))
    ) {
        return ErrorKind::Expired;
    }
    ErrorKind::Other
}

/// Why one attempt at a transaction stopped: the database failed (and the loop classifies
/// it), or the transaction's own logic refused, which ends the call as it is.
#[derive(Debug)]
pub(crate) enum Fail {
    /// An SDK error: a conflict, an expiry, or the database failing.
    Db(surrealdb::Error),
    /// A refusal or a typed failure: returned to the caller, never retried.
    Store(StoreError),
}

impl From<surrealdb::Error> for Fail {
    fn from(e: surrealdb::Error) -> Self {
        Self::Db(e)
    }
}

impl From<StoreError> for Fail {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

/// A stub's refusal: the operation's task hasn't landed ([`crate::NotImplemented`]).
pub(crate) fn pending(task: PendingTask, operation: &'static str) -> Fail {
    Fail::Store(not_implemented(task, operation))
}

/// An SDK error that isn't retried, as the trait reports it.
pub(crate) fn unavailable(e: surrealdb::Error) -> StoreError {
    StoreError::Unavailable(Box::new(e))
}

/// An instant SurrealDB's `datetime` can't hold. jiff's range (years -9999 to 9999) is inside
/// it, so this is never expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0} is outside the database's datetime range")]
pub(crate) struct TimeOutOfRange(pub(crate) Timestamp);

impl From<TimeOutOfRange> for Fail {
    fn from(e: TimeOutOfRange) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}

/// A `musterd` instant as a SurrealDB `datetime`, to the nanosecond.
pub(crate) fn to_datetime(t: Timestamp) -> Result<Datetime, TimeOutOfRange> {
    const NANOS: i128 = 1_000_000_000;
    let ns = t.as_nanosecond();
    let secs = i64::try_from(ns.div_euclid(NANOS)).map_err(|_| TimeOutOfRange(t))?;
    let nanos = u32::try_from(ns.rem_euclid(NANOS)).map_err(|_| TimeOutOfRange(t))?;
    Datetime::from_timestamp(secs, nanos).ok_or(TimeOutOfRange(t))
}

/// A SurrealDB `datetime` as an instant, or `None` outside jiff's range.
pub(crate) fn from_datetime(d: &Datetime) -> Option<Timestamp> {
    let ns = i128::from(d.timestamp()) * 1_000_000_000 + i128::from(d.timestamp_subsec_nanos());
    Timestamp::from_nanosecond(ns).ok()
}

// ---------------------------------------------------------------------------------------------
// Statements and parameters
// ---------------------------------------------------------------------------------------------

/// A query parameter's name. Built only by [`Param::new`], which refuses the names SurrealDB
/// won't bind (`$token`, `$auth`, `$session`, `$access`) and the ones a clause, field or event
/// binds itself and would shadow (`$value`, `$before`, `$after`, ...). Declared as constants,
/// a refused name fails the build:
///
/// ```ignore
/// const CLAIM_TOKEN: Param = Param::new("claim_token");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Param(&'static str);

/// SurrealDB 4.0.1's `PROTECTED_PARAM_NAMES` (`surrealdb-cnf`), refused at bind time.
const PROTECTED: [&str; 4] = ["access", "auth", "token", "session"];
/// 4.0.1's `SYSTEM_BOUND_PARAM_NAMES`: bound by each clause, field and event, so a request
/// variable of the same name is shadowed there.
const SYSTEM_BOUND: [&str; 8] = [
    "this", "self", "parent", "value", "input", "before", "after", "event",
];

const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Whether `name` may be bound: not protected, not system-bound, and not empty.
pub(crate) const fn bindable(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let mut i = 0;
    while i < PROTECTED.len() {
        if str_eq(name, PROTECTED[i]) {
            return false;
        }
        i += 1;
    }
    let mut i = 0;
    while i < SYSTEM_BOUND.len() {
        if str_eq(name, SYSTEM_BOUND[i]) {
            return false;
        }
        i += 1;
    }
    true
}

impl Param {
    /// A parameter named `name`, without the `$`.
    ///
    /// # Panics
    ///
    /// On a name [`bindable`] refuses. Declared as a `const`, that panic is a build error.
    pub(crate) const fn new(name: &'static str) -> Self {
        assert!(bindable(name), "a protected or system-bound parameter name");
        Self(name)
    }

    /// The name, without the `$`.
    pub(crate) const fn name(self) -> &'static str {
        self.0
    }
}

/// One query sent as one request: its text and its parameters.
#[derive(Debug, Clone)]
pub(crate) struct Stmt {
    sql: Cow<'static, str>,
    vars: Vec<(Param, Value)>,
}

/// A table with a change feed (`CHANGEFEED 30d`, docs/data-model.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FeedTable {
    /// `task`.
    Task,
    /// `event`.
    Event,
}

impl FeedTable {
    /// Both, in the order the clock guard reads them.
    pub(crate) const ALL: [Self; 2] = [Self::Task, Self::Event];

    const fn name(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Event => "event",
        }
    }
}

impl Stmt {
    /// A query with no parameters yet. The text is a literal: values go in as parameters,
    /// never into the text.
    pub(crate) fn new(sql: &'static str) -> Self {
        Self {
            sql: Cow::Borrowed(sql),
            vars: Vec::new(),
        }
    }

    /// `SHOW CHANGES FOR TABLE <table> SINCE <since> LIMIT <limit>`. 4.0.1's parser takes
    /// only a literal stamp after `SINCE`, not a parameter, so this writes the number into the
    /// text: a `u64`, a `u32` and a fixed table name, nothing a caller spells.
    pub(crate) fn show_changes(table: FeedTable, since: Versionstamp, limit: NonZeroU32) -> Self {
        Self {
            sql: Cow::Owned(format!(
                "SHOW CHANGES FOR TABLE {} SINCE {} LIMIT {limit}",
                table.name(),
                since.get()
            )),
            vars: Vec::new(),
        }
    }

    /// Binds `param` to `value`.
    #[must_use]
    pub(crate) fn bind(mut self, param: Param, value: impl SurrealValue) -> Self {
        self.vars.push((param, value.into_value()));
        self
    }
}

/// A client-side transaction on a clone of the token session.
#[derive(Debug)]
pub(crate) struct Tx {
    inner: Transaction<Any>,
}

impl Tx {
    /// Runs a statement and checks every result in it: any statement error is returned, and
    /// the transaction loop then cancels the transaction.
    pub(crate) async fn run(&self, stmt: Stmt) -> Result<surrealdb::IndexedResults, Fail> {
        let mut q = self.inner.query(stmt.sql);
        for (param, value) in stmt.vars {
            q = q.bind((param.name(), value));
        }
        Ok(q.await?.check()?)
    }
}

/// What a transaction body hands back: the transaction, so the loop can commit or cancel it,
/// and its result.
///
/// A body is `FnMut(Tx) -> impl Future<Output = Step<T>>`: it owns the transaction while it
/// runs and returns it, which keeps its future free of a borrow of the loop's state, so it is
/// `Send` whenever what it captures is. Bodies are written as
///
/// ```ignore
/// store.write(|tx| async move {
///     let result = async { tx.run(stmt).await?; Ok(value) }.await;
///     (tx, result)
/// })
/// ```
pub(crate) type Step<T> = (Tx, Result<T, Fail>);

/// Whether a transaction may write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    /// `BEGIN READ ONLY`: a write in it fails (docs/concurrency.md, "Reads run as `BEGIN READ
    /// ONLY` transactions"). Cancelled when done.
    ReadOnly,
    /// A write: committed when the body succeeds.
    ReadWrite,
}

/// Commits a transaction whose body succeeded, for a write; cancels it otherwise.
async fn finish<T>(tx: Tx, result: Result<T, Fail>, access: Access) -> Result<T, Fail> {
    match (result, access) {
        (Ok(value), Access::ReadWrite) => {
            tx.inner.commit().await?;
            Ok(value)
        }
        (Ok(value), Access::ReadOnly) => {
            cancel(tx).await;
            Ok(value)
        }
        (Err(e), _) => {
            cancel(tx).await;
            Err(e)
        }
    }
}

/// Cancels a transaction after an error or a read. A failed cancel is only logged: the error
/// that led here is the one that matters, and the server rolls back a transaction its session
/// abandons.
async fn cancel(tx: Tx) {
    if let Err(e) = tx.inner.cancel().await {
        tracing::debug!(error = %e, "cancelling a transaction failed");
    }
}

// ---------------------------------------------------------------------------------------------
// Connections and sessions
// ---------------------------------------------------------------------------------------------

/// An open, signed-in connection: the token session that every transaction clones. Also what
/// the migration runner takes ([`crate::migrate::migrate`]).
#[derive(Debug, Clone)]
pub struct Connection {
    db: Surreal<Any>,
    /// Whether the session expires: false only for an embedded engine without sign-in.
    expires: bool,
}

impl Connection {
    /// Opens a connection to `options.endpoint` and selects the namespace and database. With
    /// a password, it signs in once on a connection of its own, takes the token, and opens
    /// this one with `authenticate(token)`, so that a `clone()` replays the token, not the
    /// password (docs/spikes/p0-5.md, SDK 1).
    ///
    /// # Errors
    ///
    /// [`StoreError::Unavailable`] when SurrealDB can't be reached or refuses the sign-in.
    pub async fn open(options: &ConnectOptions) -> StoreResult<Self> {
        Self::open_raw(options).await.map_err(unavailable)
    }

    async fn open_raw(options: &ConnectOptions) -> surrealdb::Result<Self> {
        let token = match &options.credentials {
            Credentials::Unauthenticated => None,
            Credentials::Database { username, password } => {
                let signin = any::connect(options.endpoint.as_str()).await?;
                let token = signin
                    .signin(auth::Database {
                        namespace: options.namespace.clone(),
                        database: options.database.clone(),
                        username: username.clone(),
                        password: password.expose().to_owned(),
                    })
                    .await?;
                Some(token)
            }
            Credentials::Root { username, password } => {
                let signin = any::connect(options.endpoint.as_str()).await?;
                let token = signin
                    .signin(auth::Root {
                        username: username.clone(),
                        password: password.expose().to_owned(),
                    })
                    .await?;
                Some(token)
            }
        };
        let db = any::connect(options.endpoint.as_str()).await?;
        let expires = token.is_some();
        if let Some(token) = token {
            db.authenticate(token.access).await?;
        }
        db.use_ns(options.namespace.as_str())
            .use_db(options.database.as_str())
            .await?;
        Ok(Self { db, expires })
    }

    /// Begins a transaction on a clone of this session.
    async fn begin(&self, access: Access) -> Result<Tx, Fail> {
        let begin = self.db.clone().begin();
        let inner = match access {
            Access::ReadOnly => begin.read_only().await?,
            Access::ReadWrite => begin.await?,
        };
        Ok(Tx { inner })
    }

    /// Runs `body` in one transaction, once: commits on success for [`Access::ReadWrite`],
    /// cancels on any error and for [`Access::ReadOnly`].
    async fn once<T, F, Fut>(&self, access: Access, body: F) -> Result<T, Fail>
    where
        F: FnOnce(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        let tx = self.begin(access).await?;
        let (tx, result) = body(tx).await;
        finish(tx, result, access).await
    }

    /// Runs one statement outside any client-side transaction: the migration runner's reads
    /// and records. Every statement is checked.
    pub(crate) async fn run(&self, stmt: Stmt) -> surrealdb::Result<surrealdb::IndexedResults> {
        let mut q = self.db.query(stmt.sql);
        for (param, value) in stmt.vars {
            q = q.bind((param.name(), value));
        }
        q.await?.check()
    }

    /// Runs a query text that is not a literal, a migration file's request, outside any
    /// client-side transaction: 4.0.1 refuses some definitions inside one
    /// (docs/versioning.md). Every statement is checked.
    pub(crate) async fn run_text(&self, sql: &str) -> surrealdb::Result<surrealdb::IndexedResults> {
        self.db.query(sql.to_owned()).await?.check()
    }
}

/// The working session, and when to replace it.
#[derive(Debug)]
struct Session {
    conn: Connection,
    /// Counts the sessions this store has opened, from 1.
    generation: u64,
    /// When to open the next one, [`SessionPolicy::renew_after`] the sign-in; `None` for a
    /// session that never expires (an embedded engine, where a new connection would open a
    /// new, empty database).
    renew_at: Option<Instant>,
}

/// What the clock guard found on a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockReading {
    /// `musterd`'s clock when it read.
    pub at: Timestamp,
    /// The first change-feed stamp at or after `at`, in `task` or `event`, if any: present
    /// exactly when the clock is behind the feed.
    pub stamp: Option<Versionstamp>,
    /// The verdict ([`muster_core::check_clock`]).
    pub check: ClockCheck,
    /// The session it was read on, counting from 1.
    pub generation: u64,
}

#[derive(Debug)]
struct Shared {
    options: ConnectOptions,
    session: RwLock<Arc<Session>>,
    /// Held while a new session is opened, so concurrent callers open one between them.
    reconnecting: tokio::sync::Mutex<()>,
    clock: Mutex<ClockReading>,
}

/// The SurrealDB implementation of [`Store`]. Cheap to clone: clones share the connection.
#[derive(Debug, Clone)]
pub struct SurrealStore {
    shared: Arc<Shared>,
}

/// One change set's stamp, as `SHOW CHANGES` returns it; its changes are S6's to read.
#[derive(Debug, SurrealValue)]
struct StampRow {
    versionstamp: u64,
}

/// The first change-feed stamp at or after `at` in `task` and `event`, read in one
/// read-only transaction on `conn`: the clock guard's read (ADR 0004, "Startup clock guard").
async fn first_stamp_at_or_after(
    conn: &Connection,
    at: Timestamp,
) -> Result<Option<Versionstamp>, Fail> {
    // An instant before the epoch is behind every stamp: read from the start of the feed.
    let since = Versionstamp::at(at).unwrap_or(Versionstamp::ZERO);
    conn.once(Access::ReadOnly, |tx| async move {
        let result = async {
            let mut first: Option<Versionstamp> = None;
            for table in FeedTable::ALL {
                let mut res = tx
                    .run(Stmt::show_changes(table, since, NonZeroU32::MIN))
                    .await?;
                let rows: Vec<StampRow> = res.take(0)?;
                for row in rows {
                    // A table's first entry is its own `define_table`, which is a commit too:
                    // a stamp at or after `at` is one either way.
                    let v = Versionstamp::from_raw(row.versionstamp);
                    first = Some(first.map_or(v, |f| f.min(v)));
                }
            }
            Ok(first)
        }
        .await;
        (tx, result)
    })
    .await
}

/// Reads the clock guard on `conn` now, as session `generation`.
async fn read_clock(conn: &Connection, generation: u64) -> Result<ClockReading, Fail> {
    let at = Timestamp::now();
    let stamp = first_stamp_at_or_after(conn, at).await?;
    let reading = ClockReading {
        at,
        stamp,
        check: check_clock(at, stamp),
        generation,
    };
    if let ClockCheck::Behind { by } = reading.check {
        tracing::warn!(%by, "the clock is behind the change feed; writes must wait");
    }
    Ok(reading)
}

fn fail_to_store(e: Fail) -> StoreError {
    match e {
        Fail::Db(e) => unavailable(e),
        Fail::Store(e) => e,
    }
}

/// The retry policy's state over one call: what it has spent, and what to do next.
#[derive(Debug)]
struct Retries {
    policy: RetryPolicy,
    conflicts: u32,
    renewed: bool,
}

impl Retries {
    fn new(policy: RetryPolicy) -> Self {
        Self {
            policy,
            conflicts: 0,
            renewed: false,
        }
    }

    /// After a failed attempt on session `generation`: `Ok` to try again (having waited, or
    /// replaced the session), or the error the call ends with. A conflict retries up to
    /// [`RetryPolicy::retries`] times, then is [`StoreError::Busy`]; an expired token or
    /// session opens a new connection and retries, once per call; any other database error is
    /// [`StoreError::Unavailable`], and a [`Fail::Store`] is returned as it is.
    async fn after(&mut self, store: &SurrealStore, generation: u64, e: Fail) -> StoreResult<()> {
        let e = match e {
            Fail::Store(e) => return Err(e),
            Fail::Db(e) => e,
        };
        match classify(&e) {
            ErrorKind::Conflict if self.conflicts < self.policy.retries => {
                self.conflicts += 1;
                tracing::debug!(conflicts = self.conflicts, "commit conflict; retrying");
                tokio::time::sleep(self.policy.backoff(self.conflicts)).await;
                Ok(())
            }
            ErrorKind::Conflict => Err(StoreError::Busy),
            ErrorKind::Expired if !self.renewed => {
                self.renewed = true;
                tracing::debug!(generation, "session expired; opening a new one");
                store.replace(generation).await.map(drop)
            }
            ErrorKind::Expired | ErrorKind::Other => Err(unavailable(e)),
        }
    }
}

impl SurrealStore {
    /// Connects as `options` says and runs the clock guard's read on the new connection.
    ///
    /// # Errors
    ///
    /// [`StoreError::Unavailable`] when SurrealDB can't be reached, refuses the sign-in, or
    /// fails the read.
    pub async fn open(options: ConnectOptions) -> StoreResult<Self> {
        let conn = Connection::open(&options).await?;
        Self::from_connection(conn, options).await
    }

    /// A store on a connection already open, such as one that was just migrated: the
    /// session is counted from now, so pass a connection opened moments before. It runs the
    /// clock guard's read on it. New connections, when they are due, are opened with
    /// `options`.
    ///
    /// # Errors
    ///
    /// [`StoreError::Unavailable`] when the clock guard's read fails.
    pub async fn from_connection(conn: Connection, options: ConnectOptions) -> StoreResult<Self> {
        let clock = read_clock(&conn, 1).await.map_err(fail_to_store)?;
        let renew_at = conn
            .expires
            .then(|| Instant::now() + options.session.renew_after());
        Ok(Self {
            shared: Arc::new(Shared {
                options,
                session: RwLock::new(Arc::new(Session {
                    conn,
                    generation: 1,
                    renew_at,
                })),
                reconnecting: tokio::sync::Mutex::new(()),
                clock: Mutex::new(clock),
            }),
        })
    }

    /// What the clock guard read on the newest connection, or by the latest
    /// [`SurrealStore::check_clock`]. `musterd` refuses writes while its check is
    /// [`ClockCheck::Behind`] (ADR 0004; roadmap D3).
    pub fn clock(&self) -> ClockReading {
        *self
            .shared
            .clock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs the clock guard's read again, now, on the current session, and records it.
    ///
    /// # Errors
    ///
    /// [`StoreError::Unavailable`] when the read fails.
    pub async fn check_clock(&self) -> StoreResult<ClockReading> {
        let mut retries = Retries::new(self.shared.options.retry);
        loop {
            let session = self.session().await?;
            match read_clock(&session.conn, session.generation).await {
                Ok(reading) => {
                    self.record_clock(reading);
                    return Ok(reading);
                }
                Err(e) => retries.after(self, session.generation, e).await?,
            }
        }
    }

    /// How many sessions this store has opened: 1 after [`SurrealStore::open`], one more for
    /// each replacement.
    pub fn generation(&self) -> u64 {
        self.current().generation
    }

    fn record_clock(&self, reading: ClockReading) {
        let mut clock = self
            .shared
            .clock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // A reading from an older session never replaces a newer one's.
        if reading.generation >= clock.generation {
            *clock = reading;
        }
    }

    fn current(&self) -> Arc<Session> {
        Arc::clone(
            &self
                .shared
                .session
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// The session to run on: the current one, or a new one if it is due.
    async fn session(&self) -> StoreResult<Arc<Session>> {
        let current = self.current();
        match current.renew_at {
            Some(at) if Instant::now() >= at => self.replace(current.generation).await,
            _ => Ok(current),
        }
    }

    /// Replaces session `stale` with a new connection and a fresh token, unless another
    /// caller already has, and runs the clock guard's read on it. Transactions running on the
    /// old session finish on it; its connection closes when the last of them drops it.
    async fn replace(&self, stale: u64) -> StoreResult<Arc<Session>> {
        let _guard = self.shared.reconnecting.lock().await;
        let current = self.current();
        if current.generation != stale {
            return Ok(current);
        }
        let options = &self.shared.options;
        let conn = Connection::open(options).await?;
        let renew_at = conn
            .expires
            .then(|| Instant::now() + options.session.renew_after());
        let generation = stale + 1;
        let clock = read_clock(&conn, generation).await.map_err(fail_to_store)?;
        let session = Arc::new(Session {
            conn,
            generation,
            renew_at,
        });
        *self
            .shared
            .session
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::clone(&session);
        self.record_clock(clock);
        tracing::debug!(generation, "opened a new store session");
        Ok(session)
    }

    /// Runs `body` as one transaction under the retry policy ([`Retries::after`]):
    /// committed when it returns `Ok` (for a write), cancelled on any error, retried whole on
    /// a conflict.
    async fn transact<T, F, Fut>(&self, access: Access, mut body: F) -> StoreResult<T>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        let mut retries = Retries::new(self.shared.options.retry);
        loop {
            let session = self.session().await?;
            match session.conn.once(access, &mut body).await {
                Ok(value) => return Ok(value),
                Err(e) => retries.after(self, session.generation, e).await?,
            }
        }
    }

    /// Runs `body` as one write transaction under the retry policy: committed when it
    /// returns `Ok`, cancelled on any error, retried whole on a conflict ([`Step`] shows how
    /// a body is written).
    pub(crate) async fn write<T, F, Fut>(&self, body: F) -> StoreResult<T>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        self.transact(Access::ReadWrite, body).await
    }

    /// Runs `body` as one `BEGIN READ ONLY` transaction under the same policy.
    pub(crate) async fn read<T, F, Fut>(&self, body: F) -> StoreResult<T>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        self.transact(Access::ReadOnly, body).await
    }

    /// Runs one idempotent write (docs/concurrency.md, "Idempotency is stored with the
    /// write"). In one transaction it reads `request:[agent, key]` first: a repeat with the
    /// same hash returns [`Written::Replayed`] and writes nothing, and a different hash is
    /// [`StoreError::KeyReused`]. Otherwise it runs `body`, stores the response `respond`
    /// gives for its result beside the write, and commits. Two concurrent requests with one
    /// key both create the record, so one conflicts, and its retry finds the response.
    pub(crate) async fn write_once<T, F, Fut>(
        &self,
        ctx: &WriteContext,
        respond: Respond<'_, T>,
        mut body: F,
    ) -> StoreResult<Written<T>>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        let mut retries = Retries::new(self.shared.options.retry);
        loop {
            let session = self.session().await?;
            let attempt = async {
                let tx = session.conn.begin(Access::ReadWrite).await?;
                let found = request::lookup(&tx, ctx).await;
                let (tx, result) = match found {
                    Err(e) => (tx, Err(e)),
                    Ok(request::Lookup::Reused) => (tx, Err(Fail::Store(StoreError::KeyReused))),
                    Ok(request::Lookup::Replay(stored)) => {
                        // Nothing is written: cancel, and answer as the first time.
                        cancel(tx).await;
                        return Ok(Written::Replayed(stored));
                    }
                    Ok(request::Lookup::New) => {
                        let (tx, result) = body(tx).await;
                        let result = match result {
                            Ok(value) => request::store(&tx, ctx, &respond(&value))
                                .await
                                .map(|()| Written::Fresh(value)),
                            Err(e) => Err(e),
                        };
                        (tx, result)
                    }
                };
                finish(tx, result, Access::ReadWrite).await
            };
            match attempt.await {
                Ok(written) => return Ok(written),
                Err(e) => retries.after(self, session.generation, e).await?,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The Store
// ---------------------------------------------------------------------------------------------

impl Store for SurrealStore {
    async fn ready(&self, query: &ReadyQuery, now: Timestamp) -> StoreResult<Vec<Task>> {
        read::ready(self, query, now).await
    }

    async fn task(&self, id: &TaskId) -> StoreResult<Task> {
        read::task(self, id).await
    }

    async fn tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        read::tasks(self, filter).await
    }

    async fn search(
        &self,
        project: Option<&ProjectKey>,
        text: &SearchText,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<SearchHit>> {
        feed::search(self, project, text, limit).await
    }

    async fn links(&self, id: &TaskId, depth: NonZeroU32) -> StoreResult<Vec<Link>> {
        read::links(self, id, depth).await
    }

    async fn notes(&self, id: &TaskId) -> StoreResult<Vec<Note>> {
        read::notes(self, id).await
    }

    async fn events(&self, id: &TaskId) -> StoreResult<Vec<HistoryEntry>> {
        read::events(self, id).await
    }

    async fn create_task(
        &self,
        ctx: &WriteContext,
        task: NewTask,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        write::create_task(self, ctx, task, respond).await
    }

    async fn edit_task(
        &self,
        ctx: &WriteContext,
        id: &TaskId,
        patch: TaskPatch,
        guard: EditGuard,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        write::edit_task(self, ctx, id, patch, guard, respond).await
    }

    async fn link(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, Link>,
    ) -> StoreResult<Written<Link>> {
        write::link(self, ctx, link, respond).await
    }

    async fn unlink(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        write::unlink(self, ctx, link, respond).await
    }

    async fn claim(
        &self,
        ctx: &WriteContext,
        request: ClaimRequest,
        respond: Respond<'_, ClaimGranted>,
    ) -> StoreResult<Written<ClaimGranted>> {
        claim::claim(self, ctx, request, respond).await
    }

    async fn renew(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        lease: Lease,
        respond: Respond<'_, Renewed>,
    ) -> StoreResult<Written<Renewed>> {
        claim::renew(self, ctx, task, token, lease, respond).await
    }

    async fn release(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        note: Option<NewNote>,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        claim::release(self, ctx, task, token, note, respond).await
    }

    async fn close(
        &self,
        ctx: &WriteContext,
        request: CloseRequest,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        lifecycle::close(self, ctx, request, respond).await
    }

    async fn block(
        &self,
        ctx: &WriteContext,
        request: BlockRequest,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        lifecycle::block(self, ctx, request, respond).await
    }

    async fn unblock(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        lifecycle::unblock(self, ctx, task, respond).await
    }

    async fn reopen(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        why: String,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        lifecycle::reopen(self, ctx, task, why, respond).await
    }

    async fn defer(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        until: Option<Timestamp>,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        lifecycle::defer(self, ctx, task, until, respond).await
    }

    async fn add_note(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        kind: NoteKind,
        body: String,
        respond: Respond<'_, Note>,
    ) -> StoreResult<Written<Note>> {
        lifecycle::add_note(self, ctx, task, kind, body, respond).await
    }

    async fn expire_leases(&self, now: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        claim::expire_leases(self, now).await
    }

    async fn expire_all(&self, now: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        claim::expire_all(self, now).await
    }

    async fn changes_since(
        &self,
        since: Versionstamp,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<ChangeSet>> {
        feed::changes_since(self, since, limit).await
    }

    async fn deferrals_ended(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> StoreResult<Vec<TaskId>> {
        feed::deferrals_ended(self, after, until).await
    }

    async fn status(&self) -> StoreResult<DatabaseStatus> {
        read::status(self).await
    }

    async fn projects(&self) -> StoreResult<Vec<Project>> {
        meta::projects(self).await
    }

    async fn project(&self, key: &ProjectKey) -> StoreResult<Project> {
        meta::project(self, key).await
    }

    async fn project_for_repo(&self, repo: &RepoMatch) -> StoreResult<Project> {
        meta::project_for_repo(self, repo).await
    }

    async fn create_project(
        &self,
        ctx: &WriteContext,
        key: ProjectKey,
        name: ProjectName,
        respond: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        meta::create_project(self, ctx, key, name, respond).await
    }

    async fn map_repo(
        &self,
        ctx: &WriteContext,
        key: &ProjectKey,
        repo: RepoMatch,
        respond: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        meta::map_repo(self, ctx, key, repo, respond).await
    }

    async fn subscribe(
        &self,
        ctx: &WriteContext,
        subscription: Subscription,
        respond: Respond<'_, Subscription>,
    ) -> StoreResult<Written<Subscription>> {
        meta::subscribe(self, ctx, subscription, respond).await
    }

    async fn unsubscribe(
        &self,
        ctx: &WriteContext,
        address: &muster_core::AgentId,
        project: Option<&ProjectKey>,
        respond: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        meta::unsubscribe(self, ctx, address, project, respond).await
    }

    async fn subscriptions(&self, now: Timestamp) -> StoreResult<Vec<Subscription>> {
        meta::subscriptions(self, now).await
    }

    async fn purge_requests(&self, before: Timestamp) -> StoreResult<u64> {
        request::purge(self, before).await
    }

    async fn retire_agents(&self, before: Timestamp) -> StoreResult<Vec<muster_core::AgentId>> {
        meta::retire_agents(self, before).await
    }

    async fn touch_agent(&self, report: AgentReport<'_>, now: Timestamp) -> StoreResult<()> {
        meta::touch_agent(self, report, now).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use core::sync::atomic::{AtomicU32, Ordering};

    use muster_core::{AgentId, IdempotencyKey};
    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngSeed};
    use surrealdb::types::ErrorDetails;

    use super::*;
    use crate::RequestHash;
    use crate::test_runtime::run;
    use crate::test_server::{Server, User};

    pub(crate) fn mem_options() -> ConnectOptions {
        ConnectOptions::new("mem://", "muster", "main", Credentials::Unauthenticated)
    }

    /// A store on `options`' database, migrated first.
    pub(crate) async fn migrated(options: ConnectOptions) -> SurrealStore {
        let conn = Connection::open(&options).await.unwrap();
        let _ = crate::migrate::migrate(&conn).await.unwrap();
        SurrealStore::from_connection(conn, options).await.unwrap()
    }

    /// A migrated store on a fresh `mem://` database.
    pub(crate) async fn mem_store() -> SurrealStore {
        migrated(mem_options()).await
    }

    /// The store's own session, for writes made outside a transaction.
    pub(crate) fn raw(store: &SurrealStore) -> Connection {
        store.current().conn.clone()
    }

    pub(crate) fn ctx(agent: &str, key: &str, hash: u8, now: Timestamp) -> WriteContext {
        WriteContext {
            agent: agent.parse::<AgentId>().unwrap(),
            idempotency: IdempotencyKey::new(key).unwrap(),
            request_hash: RequestHash([hash; 32]),
            now,
        }
    }

    const N: Param = Param::new("n");

    async fn set_counter(store: &SurrealStore, n: i64) {
        raw(store)
            .run(Stmt::new("UPSERT counter:c SET n = $n").bind(N, n))
            .await
            .unwrap();
    }

    pub(crate) async fn counter(conn: &Connection, id: &'static str) -> i64 {
        let mut res = conn.run(Stmt::new(id)).await.unwrap();
        let n: Option<i64> = res.take(0).unwrap();
        n.unwrap()
    }

    async fn counter_c(store: &SurrealStore) -> i64 {
        counter(&raw(store), "SELECT VALUE n FROM ONLY counter:c").await
    }

    /// A write that reads `counter:c`, writes it plus one, and, on the attempts `interfere`
    /// picks, has another session add 100 to it before committing: a forced conflict.
    async fn increment(
        store: &SurrealStore,
        attempts: &AtomicU32,
        interfere: impl Fn(u32) -> bool,
    ) -> StoreResult<i64> {
        let outside = raw(store);
        let (outside, interfere) = (&outside, &interfere);
        store
            .write(|tx| async move {
                let result = async {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    let mut res = tx
                        .run(Stmt::new("SELECT VALUE n FROM ONLY counter:c"))
                        .await?;
                    let seen: Option<i64> = res.take(0)?;
                    let seen = seen.unwrap_or_default();
                    tx.run(Stmt::new("UPDATE counter:c SET n = $n").bind(N, seen + 1))
                        .await?;
                    if interfere(attempt) {
                        // Commits now, after this transaction began and wrote the record.
                        outside
                            .run(Stmt::new("UPDATE counter:c SET n += 100"))
                            .await?;
                    }
                    Ok(seen)
                }
                .await;
                (tx, result)
            })
            .await
    }

    async fn conflict_is_retried_whole(store: SurrealStore) {
        set_counter(&store, 0).await;
        let attempts = AtomicU32::new(0);
        let seen = increment(&store, &attempts, |a| a == 1).await.unwrap();
        // The first attempt conflicted at commit; the retry ran the whole body again from a
        // new snapshot, which saw the other session's write, and nothing was lost.
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(seen, 100);
        assert_eq!(counter_c(&store).await, 101);
    }

    async fn a_conflict_that_outlasts_the_retries_is_busy(store: SurrealStore) {
        set_counter(&store, 0).await;
        let attempts = AtomicU32::new(0);
        let started = Instant::now();
        let e = increment(&store, &attempts, |_| true).await.unwrap_err();
        assert!(matches!(e, StoreError::Busy), "{e:?}");
        assert_eq!(e.exit_code(), muster_core::ExitCode::Busy);
        // The first attempt and three retries, each of which reached its commit.
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        // Only the other session's writes committed.
        assert_eq!(counter_c(&store).await, 400);
        // The waits between them were the policy's: at least 5 + 10 + 20 ms.
        assert!(started.elapsed() >= Duration::from_millis(35));
    }

    #[test]
    fn a_conflict_is_retried_whole_on_mem() {
        run(|| async { conflict_is_retried_whole(mem_store().await).await });
    }

    #[test]
    fn a_conflict_is_retried_whole_on_surrealkv() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = format!("surrealkv://{}", dir.path().join("db").display());
        run(move || async move {
            let options =
                ConnectOptions::new(endpoint, "muster", "main", Credentials::Unauthenticated);
            conflict_is_retried_whole(migrated(options).await).await;
        });
    }

    #[test]
    fn a_conflict_that_outlasts_the_retries_is_busy_on_mem() {
        run(|| async { a_conflict_that_outlasts_the_retries_is_busy(mem_store().await).await });
    }

    /// A store on a throwaway server, signed in as `musterd`, the editor, after `muster_admin`
    /// migrated the database.
    async fn server_store(server: &Server, token: &str, session: SessionPolicy) -> SurrealStore {
        server
            .define_users(
                "muster",
                "main",
                &[
                    User {
                        name: "musterd",
                        password: "musterd-pass",
                        role: "EDITOR",
                        token,
                    },
                    User {
                        name: "muster_admin",
                        password: "admin-pass",
                        role: "OWNER",
                        token: "1h",
                    },
                ],
            )
            .await;
        let admin = ConnectOptions::new(
            server.endpoint(),
            "muster",
            "main",
            Credentials::Database {
                username: "muster_admin".into(),
                password: Password::new("admin-pass"),
            },
        );
        let conn = Connection::open(&admin).await.unwrap();
        let _ = crate::migrate::migrate(&conn).await.unwrap();
        let mut options = ConnectOptions::new(
            server.endpoint(),
            "muster",
            "main",
            Credentials::Database {
                username: "musterd".into(),
                password: Password::new("musterd-pass"),
            },
        );
        options.session = session;
        SurrealStore::open(options).await.unwrap()
    }

    #[test]
    #[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
    fn a_conflict_is_retried_whole_on_the_server() {
        run(|| async {
            let server = Server::start();
            let store = server_store(&server, "1h", SessionPolicy::default()).await;
            conflict_is_retried_whole(store.clone()).await;
            a_conflict_that_outlasts_the_retries_is_busy(store.clone()).await;
            // Retried as conflicts, on the same session: never taken for an expiry, whose
            // path would open a new one.
            assert_eq!(store.generation(), 1);
        });
    }

    #[test]
    fn a_failed_statement_cancels_the_transaction() {
        run(|| async {
            let store = mem_store().await;
            set_counter(&store, 0).await;
            let attempts = AtomicU32::new(0);
            let attempts = &attempts;
            let e = store
                .write(|tx| async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    // The UPDATE succeeds inside the transaction and the THROW fails after
                    // it, in the same request: a client-side transaction would commit the
                    // UPDATE (P0.5, SDK 2), so the loop must cancel instead.
                    let result = tx
                        .run(Stmt::new("UPDATE counter:c SET n = 5; THROW 'nope';"))
                        .await
                        .map(drop);
                    (tx, result)
                })
                .await
                .unwrap_err();
            let StoreError::Unavailable(source) = &e else {
                panic!("{e:?}");
            };
            let source = source.downcast_ref::<surrealdb::Error>().unwrap();
            assert!(source.is_thrown(), "{source:?}");
            assert_eq!(attempts.load(Ordering::SeqCst), 1, "not retried");
            assert_eq!(counter_c(&store).await, 0, "the UPDATE was not committed");
        });
    }

    #[test]
    fn a_refusal_cancels_and_is_returned_as_it_is() {
        run(|| async {
            let store = mem_store().await;
            set_counter(&store, 0).await;
            let e = store
                .write(|tx| async move {
                    let result = async {
                        tx.run(Stmt::new("UPDATE counter:c SET n = 7")).await?;
                        Err::<(), _>(Fail::Store(StoreError::LinkExists))
                    }
                    .await;
                    (tx, result)
                })
                .await
                .unwrap_err();
            assert!(matches!(e, StoreError::LinkExists), "{e:?}");
            assert_eq!(counter_c(&store).await, 0);
        });
    }

    #[test]
    fn a_read_cannot_write() {
        run(|| async {
            let store = mem_store().await;
            set_counter(&store, 0).await;
            let e = store
                .read(|tx| async move {
                    let result = tx
                        .run(Stmt::new("UPDATE counter:c SET n = 9"))
                        .await
                        .map(drop);
                    (tx, result)
                })
                .await
                .unwrap_err();
            assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
            assert_eq!(counter_c(&store).await, 0);
            // A read that only reads succeeds.
            let n = store
                .read(|tx| async move {
                    let result = async {
                        let mut res = tx
                            .run(Stmt::new("SELECT VALUE n FROM ONLY counter:c"))
                            .await?;
                        let n: Option<i64> = res.take(0)?;
                        Ok(n)
                    }
                    .await;
                    (tx, result)
                })
                .await
                .unwrap();
            assert_eq!(n, Some(0));
        });
    }

    fn sdk_error(details: ErrorDetails) -> surrealdb::Error {
        surrealdb::Error::from_details("an error".to_owned(), details)
    }

    #[test]
    fn errors_are_classified_by_kind_not_text() {
        let conflict = sdk_error(ErrorDetails::Query(Some(QueryError::TransactionConflict)));
        assert_eq!(classify(&conflict), ErrorKind::Conflict);
        for auth in [AuthError::TokenExpired, AuthError::SessionExpired] {
            let e = sdk_error(ErrorDetails::NotAllowed(Some(NotAllowedError::Auth(auth))));
            assert_eq!(classify(&e), ErrorKind::Expired);
        }
        let other = [
            ErrorDetails::Query(None),
            ErrorDetails::Query(Some(QueryError::TimedOut {
                duration: Duration::from_secs(1),
            })),
            ErrorDetails::NotAllowed(Some(NotAllowedError::Auth(AuthError::InvalidAuth))),
            ErrorDetails::Thrown,
            ErrorDetails::Internal,
        ];
        for details in other {
            assert_eq!(
                classify(&sdk_error(details.clone())),
                ErrorKind::Other,
                "{details:?}"
            );
        }
        // The conflict's text, given to an error of another kind, is not a conflict.
        let text = surrealdb::Error::from_details(
            "Transaction conflict: Transaction write conflict. This transaction can be retried"
                .to_owned(),
            ErrorDetails::Internal,
        );
        assert_eq!(classify(&text), ErrorKind::Other);
    }

    #[test]
    fn protected_and_system_names_are_never_bound() {
        // Declared as a constant, an accepted name is usable as it is.
        const CLAIM_TOKEN: Param = Param::new("claim_token");
        assert_eq!(CLAIM_TOKEN.name(), "claim_token");
        for name in PROTECTED.iter().chain(&SYSTEM_BOUND) {
            assert!(!bindable(name), "{name}");
        }
        assert!(!bindable(""));
        for name in [
            "claim_token",
            "tok",
            "since",
            "id",
            "token_hash",
            "before_time",
        ] {
            assert!(bindable(name), "{name}");
        }
    }

    #[test]
    #[should_panic(expected = "a protected or system-bound parameter name")]
    fn binding_token_is_refused() {
        let name = String::from("token");
        let _ = Param::new(name.leak());
    }

    #[test]
    fn the_protected_list_is_the_sdks() {
        // The engine refuses exactly these at bind time (surrealdb-cnf 4.0.1).
        let mut ours = PROTECTED.to_vec();
        ours.sort_unstable();
        assert_eq!(ours, ["access", "auth", "session", "token"]);
    }

    #[test]
    fn the_default_policies_match_the_docs() {
        let retry = RetryPolicy::default();
        assert_eq!(retry.retries, 3);
        let worst: Duration = (1..=retry.retries)
            .map(|n| retry.base * (5 << (n - 1)))
            .sum();
        // 25 + 50 + 100 ms: inside the 200 ms budget (docs/concurrency.md).
        assert_eq!(worst, Duration::from_millis(175));
        let session = SessionPolicy::default();
        assert_eq!(session.token_lifetime, Duration::from_secs(3600));
        assert!(session.renew_after() < session.token_lifetime);
        let all = SessionPolicy {
            token_lifetime: Duration::from_secs(1),
            renew_before: Duration::from_secs(5),
        };
        assert_eq!(all.renew_after(), Duration::ZERO);
    }

    #[test]
    fn a_password_is_never_printed() {
        let p = Password::new("hunter2-secret");
        assert!(!format!("{p:?}").contains("hunter2"));
        let c = Credentials::Database {
            username: "musterd".into(),
            password: p,
        };
        assert!(!format!("{c:?}").contains("hunter2"));
    }

    proptest! {
        #![proptest_config(Config {
            rng_seed: RngSeed::Fixed(0x5_0002),
            ..Config::default()
        })]

        /// Retry `n` waits between `base << (n - 1)` and five times that, whatever the jitter.
        #[test]
        fn the_backoff_stays_in_its_window(n in 1u32..=3, seed in any::<u64>()) {
            fastrand::seed(seed);
            let policy = RetryPolicy::default();
            let low = policy.base * (1 << (n - 1));
            let wait = policy.backoff(n);
            prop_assert!(wait >= low && wait <= low * 5, "{wait:?}");
        }

        /// Every instant `musterd` can hold survives the trip to a SurrealDB `datetime` and
        /// back, to the nanosecond, before the epoch too.
        #[test]
        fn instants_survive_the_datetime_round_trip(
            ns in Timestamp::MIN.as_nanosecond()..=Timestamp::MAX.as_nanosecond()
        ) {
            let t = Timestamp::from_nanosecond(ns).unwrap();
            let d = to_datetime(t).unwrap();
            prop_assert_eq!(from_datetime(&d), Some(t));
        }
    }

    #[test]
    fn the_clock_guard_sees_a_stamp_after_the_clock() {
        run(|| async {
            let store = mem_store().await;
            // Freshly migrated: the feed holds only the tables' own definitions, all earlier.
            let reading = store.clock();
            assert_eq!(reading.generation, 1);
            assert_eq!(reading.stamp, None);
            assert_eq!(reading.check, ClockCheck::Ahead);

            let before = Timestamp::now();
            tokio::time::sleep(Duration::from_millis(5)).await;
            raw(&store)
                .run(Stmt::new(
                    "CREATE event SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                     at = time::now()",
                ))
                .await
                .unwrap();
            // A clock reading `before` is behind that commit's stamp.
            let stamp = first_stamp_at_or_after(&raw(&store), before)
                .await
                .unwrap()
                .expect("the event's commit is at or after `before`");
            assert!(stamp >= Versionstamp::at(before).unwrap());
            let lag = i128::from(stamp.unix_millis()) - i128::from(before.as_millisecond());
            assert!(
                (0..5_000).contains(&lag),
                "the stamp is the wall clock: {lag} ms"
            );
            assert!(matches!(
                check_clock(before, Some(stamp)),
                ClockCheck::Behind { .. }
            ));

            // Now the clock is past it again.
            tokio::time::sleep(Duration::from_millis(5)).await;
            let reading = store.check_clock().await.unwrap();
            assert_eq!(reading.stamp, None);
            assert_eq!(reading.check, ClockCheck::Ahead);
            assert_eq!(store.clock(), reading);
        });
    }

    #[test]
    fn the_clock_guard_reads_tasks_as_well_as_events() {
        run(|| async {
            let store = mem_store().await;
            let before = Timestamp::now();
            tokio::time::sleep(Duration::from_millis(5)).await;
            raw(&store)
                .run(Stmt::new(
                    "CREATE project:uwb SET name = 'uwb'; \
                     CREATE task:['uwb', 1] SET project = project:uwb, title = 'a task';",
                ))
                .await
                .unwrap();
            assert!(
                first_stamp_at_or_after(&raw(&store), before)
                    .await
                    .unwrap()
                    .is_some()
            );
        });
    }

    /// `SHOW CHANGES` on a table that was never defined answers with no change sets, not an
    /// error (unlike a `SELECT`), so a store opens on a database without the schema and its
    /// clock guard finds an empty feed. Refusing such a database is the schema version's job
    /// (`Store::status`, `musterd admin migrate`), not the clock guard's.
    #[test]
    fn the_clock_guard_on_a_database_without_the_schema_finds_an_empty_feed() {
        run(|| async {
            let store = SurrealStore::open(mem_options()).await.unwrap();
            assert_eq!(store.clock().stamp, None);
            assert_eq!(store.clock().check, ClockCheck::Ahead);
        });
    }

    #[test]
    fn an_embedded_session_is_never_replaced() {
        run(|| async {
            let options = ConnectOptions {
                session: SessionPolicy {
                    token_lifetime: Duration::ZERO,
                    renew_before: Duration::ZERO,
                },
                ..mem_options()
            };
            let store = migrated(options).await;
            store.check_clock().await.unwrap();
            // A new `mem://` connection would be a new, empty database.
            assert_eq!(store.generation(), 1);
        });
    }

    /// With the token lasting 2 s and the store told so, the store replaces its session
    /// before the token expires, and transactions keep working across the replacement.
    #[test]
    #[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
    fn a_session_is_replaced_before_its_token_expires() {
        run(|| async {
            let server = Server::start();
            let policy = SessionPolicy {
                token_lifetime: Duration::from_secs(2),
                renew_before: Duration::from_secs(1),
            };
            let store = server_store(&server, "2s", policy).await;
            set_counter(&store, 0).await;
            let attempts = AtomicU32::new(0);
            for round in 0..4 {
                increment(&store, &attempts, |_| false).await.unwrap();
                assert!(store.check_clock().await.is_ok(), "round {round}");
                tokio::time::sleep(Duration::from_millis(1500)).await;
            }
            increment(&store, &attempts, |_| false).await.unwrap();
            // Six seconds of 2-second tokens: replaced at least twice, never failing.
            assert!(store.generation() >= 3, "generation {}", store.generation());
            assert_eq!(counter_c(&store).await, 5);
            assert_eq!(store.clock().generation, store.generation());
        });
    }

    /// The replacement is made before the token expires, not when a transaction finds it
    /// expired: with a 6-second token and the store told to renew 5 seconds early, a write
    /// 1.5 s after the sign-in, while the old token is still good for over 3 s (its `exp` is
    /// whole seconds), already runs on a new session. Without the early replacement only the
    /// expired-token path would ever replace it, and only after 6 s.
    #[test]
    #[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
    fn a_session_is_replaced_while_its_token_is_still_good() {
        run(|| async {
            let server = Server::start();
            let policy = SessionPolicy {
                token_lifetime: Duration::from_secs(6),
                renew_before: Duration::from_secs(5),
            };
            let store = server_store(&server, "6s", policy).await;
            set_counter(&store, 0).await;
            let attempts = AtomicU32::new(0);
            increment(&store, &attempts, |_| false).await.unwrap();
            assert_eq!(store.generation(), 1);
            tokio::time::sleep(Duration::from_millis(1500)).await;
            increment(&store, &attempts, |_| false).await.unwrap();
            assert_eq!(store.generation(), 2, "replaced before the token expired");
            // The new session read the clock guard too.
            assert_eq!(store.clock().generation, 2);
            assert_eq!(attempts.load(Ordering::SeqCst), 2, "no attempt failed");
            assert_eq!(counter_c(&store).await, 2);
        });
    }

    /// With the token lasting 2 s but the store expecting an hour, a transaction finds the
    /// token expired, by kind; the store opens a new connection and retries it, once.
    #[test]
    #[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
    fn an_expired_token_opens_a_new_session_and_retries() {
        run(|| async {
            let server = Server::start();
            let store = server_store(&server, "2s", SessionPolicy::default()).await;
            set_counter(&store, 0).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            // The working session's token has expired; the write still goes through.
            let attempts = AtomicU32::new(0);
            store
                .write(|tx| async move {
                    let result = tx
                        .run(Stmt::new("UPDATE counter:c SET n += 1"))
                        .await
                        .map(drop);
                    (tx, result)
                })
                .await
                .unwrap();
            assert_eq!(store.generation(), 2);
            assert_eq!(counter_c(&store).await, 1);
            increment(&store, &attempts, |_| false).await.unwrap();
            assert_eq!(store.generation(), 2);
        });
    }

    #[test]
    #[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
    fn the_clock_guard_reads_on_the_server() {
        run(|| async {
            let server = Server::start();
            let store = server_store(&server, "1h", SessionPolicy::default()).await;
            assert_eq!(store.clock().check, ClockCheck::Ahead);
            let before = Timestamp::now();
            tokio::time::sleep(Duration::from_millis(5)).await;
            raw(&store)
                .run(Stmt::new(
                    "CREATE event SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                     at = time::now()",
                ))
                .await
                .unwrap();
            let stamp = first_stamp_at_or_after(&raw(&store), before)
                .await
                .unwrap()
                .expect("the event's commit");
            assert!(matches!(
                check_clock(before, Some(stamp)),
                ClockCheck::Behind { .. }
            ));
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert_eq!(store.check_clock().await.unwrap().check, ClockCheck::Ahead);
        });
    }
}
