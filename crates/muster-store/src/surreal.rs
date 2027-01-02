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
//!   token replaces it before the token expires, or when it is found expired, or when a
//!   transaction's `begin` is refused because the user was defined again ([`Fail::SignedOut`]);
//! - no parameter is named `$token`, `$auth`, `$session` or `$access` ([`Param`]);
//! - [`Tx::run`] sends no query whose text holds a `DEFINE`, `ALTER` or `REMOVE` statement,
//!   however it was built: only migrations change the schema;
//! - every store call has a deadline, [`ConnectOptions::transaction_timeout`] (2 seconds), over
//!   its transaction and conflict retries; a transaction still running when it passes is
//!   cancelled, and the call ends in [`StoreError::Unavailable`] (docs/concurrency.md, "Retries
//!   and timeouts");
//! - a store opens only on a database at this binary's schema version
//!   ([`migrate::WrongSchemaVersion`]).
//!
//! Only this module and its child [`migrate`] run statements outside a transaction
//! (`Connection::run` is private to them, and `Connection::run_text`, which the migrations go
//! through and which takes any text, to [`migrate`]), so the store tasks' modules, which get a
//! [`SurrealStore`] and never a [`Connection`], can't bypass the read-only, cancel-on-error
//! and no-schema-statement rules.
//!
//! `impl Store` calls one function per method, in the module of the task that fills it in
//! (docs/roadmap.md, "One owner per crate root"), so those tasks never edit this file.

#[path = "migrate.rs"]
pub mod migrate;

use core::fmt;
use core::future::Future;
use core::num::{NonZeroU32, NonZeroU64};
use core::time::Duration;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::SystemTime;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    ClaimToken, ClockCheck, EventId, HistoryEntry, InvariantViolation, Lease, Link, Note, NoteKind,
    NoteSource, Project, ProjectKey, ProjectName, RepoMatch, SearchText, Subscription, Task,
    TaskId, Versionstamp, check_clock,
};
use surrealdb::Surreal;
use surrealdb::engine::any::{self, Any};
use surrealdb::method::Transaction;
use surrealdb::opt::auth;
use surrealdb::types::{AuthError, Datetime, NotAllowedError, QueryError, SurrealValue, Value};
use tokio::time::{Instant, timeout, timeout_at};

use crate::feed::{ChangeRow, FeedPaging};
use crate::{
    AgentReport, ArchivableEvents, BlockRequest, ChangeSet, ClaimGranted, ClaimRequest,
    CloseRequest, DatabaseStatus, DecisionAnswer, DecisionQuestion, EditGuard, ExpiredLease,
    ExportPages, LiveRun, NewNote, NewTask, ProcedureStart, ProcedureVersion, ReadyQuery, Renewed,
    Respond, RunFilter, RunStanding, SearchHit, ShowRequest, StepRequest, Store, StoreError,
    StoreResult, TaskFilter, TaskPage, TaskPatch, TaskSnapshot, UnreadInbox, WriteContext, Written,
    archive, claim, export, feed, lifecycle, machine, meta, notice, read, request, write,
};

/// The machine recorded on events `musterd` makes itself, with no request behind them: the
/// reaper's expiries, cleanup, and `musterd admin` (docs/data-model.md, `event.machine`). Their
/// actor is the [`muster_core::SystemActor`] that made them. Reserved: no client machine has
/// this name.
pub const SERVER_MACHINE: &str = "musterd";

/// How long one store call may take, from its first `begin` to its last `commit`, conflict
/// retries and reads included (docs/concurrency.md, "Every store call has a deadline"): under
/// the CLI's 2.5-second attempt, far above a healthy transaction.
pub const TRANSACTION_TIMEOUT: Duration = Duration::from_secs(2);

/// How long an export, or the notifier's ready scan (`Store::ready_revisions`), may hold its
/// read-only snapshot open, from its `begin` to its last page (docs/concurrency.md, "Every store call has a deadline"): each of its pages is still
/// one read within [`ConnectOptions::transaction_timeout`]. It is a minute under the 5 minutes
/// of [`SessionPolicy::renew_before`]'s default: the session an export begins on has that long
/// left, less the few seconds its sign-in and `begin` may take, so its token outlives the
/// export. At N4's scale an export took 23 to 36 seconds.
pub const EXPORT_TIMEOUT: Duration = Duration::from_mins(4);

/// How long an import may take, its one transaction and every conflict retry included
/// (docs/procedures.md, "takes up to 10,000 tasks"): far past [`TRANSACTION_TIMEOUT`], since
/// one commit writes the whole file.
const IMPORT_TIMEOUT: Duration = Duration::from_secs(60);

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
    /// How long one store call may take, its transaction from `begin` to `commit` and every
    /// conflict retry included: [`TRANSACTION_TIMEOUT`] by default. It bounds the opening of a
    /// new session too, and each step of [`SurrealStore::open`]. A transaction still running
    /// when it passes is cancelled, and the call ends in [`StoreError::Unavailable`], with
    /// [`TransactionTimedOut`] as its source. Migrations aren't bounded by it: an index build
    /// may take longer.
    pub transaction_timeout: Duration,
    /// The largest reply the connection takes, in bytes: [`MAX_REPLY`] by default, the SDK's
    /// own limit on one WebSocket message. A reply past it fails every call in flight on the
    /// connection, since the SDK resets it (GitHub #459), so reads whose replies could grow
    /// with the data are sized to stay under it: a page of the change feed or of the archive
    /// comes to about an eighth of it, and an archived event too large for a page is read
    /// alone, up to fifteen sixteenths of it. Tests set it low to reach it with a few tasks.
    /// An embedded engine has no messages and ignores it.
    pub max_reply: usize,
}

/// The SDK's limit on one WebSocket message, 64 MiB: [`ConnectOptions::max_reply`]'s default.
pub const MAX_REPLY: usize = 64 << 20;

/// The bytes a page of several records should come to, of a connection whose largest reply is
/// `max_reply`: an eighth of it.
pub(crate) const fn page_budget(max_reply: u64) -> u64 {
    max_reply / 8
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
            transaction_timeout: TRANSACTION_TIMEOUT,
            max_reply: MAX_REPLY,
        }
    }

    /// The bytes a change-feed page should come to ([`page_budget`]).
    pub(crate) fn feed_budget(&self) -> u64 {
        page_budget(u64::try_from(self.max_reply).unwrap_or(u64::MAX))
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
    /// How long before the token expires the store opens the new connection, by the wall
    /// clock too, so time the machine slept counts. Transactions already running on the old
    /// one finish on it.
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
///
/// The one exception is a claim of the next ready task, which moves on to the next candidate
/// on each conflict and tries up to 5 (docs/concurrency.md, "How a claim stays atomic", step
/// 4): 4 retries, the fourth after 40–200 ms, so 375 ms of waiting at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retries after the first attempt.
    pub retries: u32,
    /// Retries after the first attempt of a claim of the next ready task.
    pub next_ready_retries: u32,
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
            next_ready_retries: 4,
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
    /// The session's token was refused before the transaction began ([`Fail::SignedOut`]):
    /// open a new connection and retry.
    SignedOut,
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
/// it), the session's token was refused before anything ran, or the transaction's own logic
/// refused, which ends the call as it is.
#[derive(Debug)]
pub(crate) enum Fail {
    /// An SDK error: a conflict, an expiry, or the database failing.
    Db(surrealdb::Error),
    /// The transaction's `begin` was refused with `NotAllowed(Auth(InvalidAuth))`: the
    /// session's token no longer authenticates. Each transaction runs on a `clone()` of the
    /// token session, and the SDK sends a clone's first request, the `begin`, only after
    /// replaying `authenticate(token)` on it. A token is signed with a key that every
    /// `DEFINE USER` replaces, even one that keeps the password (`musterd admin define-users`
    /// at an install or a restore), so after one the server refuses that replay, and the
    /// `begin` fails without reaching it. Nothing of the transaction ran, so a write is as safe
    /// to retry on a new session as a read (issue #131).
    SignedOut(surrealdb::Error),
    /// A refusal or a typed failure: returned to the caller, never retried.
    Store(StoreError),
}

impl Fail {
    /// An SDK error from a transaction's `begin`: [`Fail::SignedOut`] when it refused the
    /// session's token, [`Fail::Db`] otherwise.
    fn at_begin(e: surrealdb::Error) -> Self {
        if matches!(
            e.not_allowed_details(),
            Some(NotAllowedError::Auth(AuthError::InvalidAuth))
        ) {
            Self::SignedOut(e)
        } else {
            Self::Db(e)
        }
    }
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

/// A store call, its transaction, its retries or the opening of a session, ran past
/// [`ConnectOptions::transaction_timeout`]: SurrealDB didn't answer in time. The source of
/// [`StoreError::Unavailable`], which `musterd` answers as 503, exit 6. The transaction was
/// cancelled, unless its commit had been sent, in which case it may have committed: an
/// idempotent write's retry then gets the first answer back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("no answer from the database within {after:?}")]
pub struct TransactionTimedOut {
    /// The bound that ran out.
    pub after: Duration,
}

pub(crate) fn timed_out(after: Duration) -> Fail {
    Fail::Store(StoreError::Unavailable(Box::new(TransactionTimedOut {
        after,
    })))
}

/// When one store call must be done by: [`ConnectOptions::transaction_timeout`] from its
/// start. It bounds the whole call, its conflict retries, their waits and the opening of a new
/// session included (docs/concurrency.md, "Every transaction has a deadline").
#[derive(Debug, Clone, Copy)]
struct Deadline {
    at: Instant,
    after: Duration,
}

impl Deadline {
    fn starting_now(after: Duration) -> Self {
        Self {
            at: Instant::now() + after,
            after,
        }
    }

    /// `work`, or [`TransactionTimedOut`] if the deadline passes first.
    async fn bound<T, E: From<Fail>>(
        self,
        work: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        timeout_at(self.at, work)
            .await
            .unwrap_or_else(|_| Err(E::from(timed_out(self.after))))
    }
}

/// An SDK error that isn't retried, as the trait reports it.
pub(crate) fn unavailable(e: surrealdb::Error) -> StoreError {
    StoreError::Unavailable(Box::new(e))
}

/// SurrealDB rejected the credentials while opening a connection. The source of
/// [`StoreError::Unavailable`], distinguished from an unreachable or busy server by the
/// SDK's typed `AuthError::InvalidAuth` or `AuthError::InvalidPass` details.
/// `musterd` treats it as a configuration error (exit 78), without retrying.
#[derive(Debug, thiserror::Error)]
#[error("SurrealDB rejected the sign-in credentials")]
pub struct SignInRejected(#[source] surrealdb::Error);

impl SignInRejected {
    /// The refused sign-in behind an opening error, or `None` for any other failure.
    pub fn of(error: &StoreError) -> Option<&Self> {
        match error {
            StoreError::Unavailable(source) => source.downcast_ref::<Self>(),
            _ => None,
        }
    }
}

/// Keeps a credential rejection distinct from transient opening failures.
fn opening_error(error: surrealdb::Error) -> StoreError {
    if matches!(
        error.not_allowed_details(),
        Some(NotAllowedError::Auth(
            AuthError::InvalidAuth | AuthError::InvalidPass
        ))
    ) {
        StoreError::Unavailable(Box::new(SignInRejected(error)))
    } else {
        unavailable(error)
    }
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
    /// Compact task pointers and normal events for background readers.
    Background,
}

impl FeedTable {
    /// Both, in the order the clock guard reads them.
    pub(crate) const ALL: [Self; 2] = [Self::Task, Self::Event];

    const fn name(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Event => "event",
            Self::Background => "background_change",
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

    /// `statement` once for each of `count` items, each `#` in it the item's place from 0, as
    /// one request: `... = $wanted[#].agent`. The planner serves each from its index, as it does
    /// a statement sent alone, where a closure over the items (`$wanted.map(|$w| SELECT ...)`)
    /// scans the table for each on 4.0.1. The places are all it writes into the text.
    pub(crate) fn for_each(statement: &'static str, count: usize) -> Self {
        let each = |place: usize| statement.replace('#', &place.to_string());
        Self {
            sql: Cow::Owned((0..count).map(each).collect::<Vec<_>>().join("; ")),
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

// ---------------------------------------------------------------------------------------------
// Schema statements
// ---------------------------------------------------------------------------------------------

/// The SurrealQL verbs that change the schema.
const SCHEMA_VERBS: [&str; 3] = ["DEFINE", "ALTER", "REMOVE"];

/// Every word SurrealDB 4.0.1's parser takes right after one of [`SCHEMA_VERBS`]
/// (`surrealdb-parser-next`, `parse/stmt/{define,alter,remove}.rs`, with the aliases `NS`,
/// `DB` and `TB`), for the three verbs together. Before any other word, a verb is no statement.
const SCHEMA_TARGETS: [&str; 22] = [
    "ACCESS",
    "ANALYZER",
    "API",
    "BUCKET",
    "CONFIG",
    "DATABASE",
    "DB",
    "EVENT",
    "EXTENSION",
    "FIELD",
    "FUNCTION",
    "INDEX",
    "MODULE",
    "NAMESPACE",
    "NS",
    "PARAM",
    "SEQUENCE",
    "SYSTEM",
    "TABLE",
    "TB",
    "TYPE",
    "USER",
];

/// The first schema statement in a query's text, as its verb and what it changes: a `DEFINE`,
/// `ALTER` or `REMOVE`, in any case, with one of [`SCHEMA_TARGETS`] after it and only
/// whitespace and comments between. It counts anywhere, not only where a statement starts,
/// since SurrealDB runs one wherever it takes a value (`RETURN REMOVE TABLE x`,
/// `IF true THEN DEFINE ... END`).
///
/// Words in string literals, comments, escaped names (`` `...` ``, `⟨...⟩`) and parameter
/// names don't count, read as 4.0.1's lexer reads them. The body of an `r"..."` string is read
/// as query text, since the database parses it as a record id, whose key may hold statements.
///
/// Its limits:
///
/// - A `/` may open a regex literal, and `function(` a script, neither of which this lexes. A
///   query with one of them outside its strings and comments is refused if the words of a
///   statement are anywhere in it, in a string or a comment too.
/// - It reads the query's text, not what the database parses from a value while it runs it
///   (`eval::surql`, `type::field`, a script's own queries).
fn schema_statement(sql: &str) -> Option<(&'static str, &'static str)> {
    let mut rest = skip_trivia(sql);
    // The word just read, when the last token was one.
    let mut word_before: Option<&str> = None;
    while let Some((lexeme, after)) = first_lexeme(rest) {
        let before = word_before.take();
        match lexeme {
            Lexeme::Word(word) => {
                if let Some(verb) = before.and_then(schema_verb)
                    && let Some(target) = schema_target(word)
                {
                    return Some((verb, target));
                }
                word_before = Some(word);
            }
            Lexeme::Quoted(body) => {
                if before.is_some_and(|w| spells(w, "r"))
                    && let Some(found) = schema_statement(&unescape(body))
                {
                    return Some(found);
                }
            }
            Lexeme::Symbol('/') => return schema_words_anywhere(sql),
            Lexeme::Symbol('(') if before.is_some_and(|w| spells(w, "function")) => {
                return schema_words_anywhere(sql);
            }
            Lexeme::Name | Lexeme::Symbol(_) => {}
        }
        rest = skip_trivia(after);
    }
    None
}

/// The first schema verb followed by a target anywhere in `sql`, whatever it is inside, as
/// written or with its backslash escapes read: [`schema_statement`]'s answer for text it can't
/// lex.
fn schema_words_anywhere(sql: &str) -> Option<(&'static str, &'static str)> {
    let find = |mut text: &str| {
        while let Some(start) = text.find(is_word) {
            let (word, after) = split_word(&text[start..]);
            if let Some(verb) = schema_verb(word)
                && let Some(target) = schema_target(split_word(skip_trivia(after)).0)
            {
                return Some((verb, target));
            }
            text = after;
        }
        None
    };
    find(sql).or_else(|| find(&unescape(sql)))
}

/// Whether `word` is `keyword`, in any case, as 4.0.1 may lex it: alone, or at the end of a
/// run that starts with a digit, since in a record key such as `a:-1xDEFINE` the lexer drops
/// the letter after the digits and reads the keyword on its own.
fn spells(word: &str, keyword: &str) -> bool {
    word.eq_ignore_ascii_case(keyword)
        || (word.starts_with(|c: char| c.is_ascii_digit())
            && word
                .len()
                .checked_sub(keyword.len())
                .and_then(|at| word.get(at..))
                .is_some_and(|end| end.eq_ignore_ascii_case(keyword)))
}

fn schema_verb(word: &str) -> Option<&'static str> {
    SCHEMA_VERBS.into_iter().find(|verb| spells(word, verb))
}

fn schema_target(word: &str) -> Option<&'static str> {
    SCHEMA_TARGETS
        .into_iter()
        .find(|target| word.eq_ignore_ascii_case(target))
}

/// One token of a query, as far as [`schema_statement`] tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lexeme<'a> {
    /// A run of ASCII letters, digits and `_`: a keyword, a name or a number.
    Word(&'a str),
    /// A string literal's contents, between its quotes. A prefix such as `r` is a
    /// [`Lexeme::Word`] before it.
    Quoted(&'a str),
    /// An escaped name or a parameter, never a keyword.
    Name,
    /// Any other character.
    Symbol(char),
}

/// A character of a keyword or an unescaped name: 4.0.1's are ASCII.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The word `text` starts with, empty if it starts with none, and the text after it.
fn split_word(text: &str) -> (&str, &str) {
    text.split_at(text.find(|c| !is_word(c)).unwrap_or(text.len()))
}

/// `text` after its leading whitespace and comments, as 4.0.1 skips them: ASCII whitespace
/// (vertical tab and form feed included) and U+00A0; `#`, `--` and `//` up to a newline, and
/// no other line break; `/* */`, which doesn't nest.
fn skip_trivia(mut text: &str) -> &str {
    loop {
        text = text.trim_start_matches([' ', '\t', '\n', '\r', '\u{b}', '\u{c}', '\u{a0}']);
        if text.starts_with('#') || text.starts_with("--") || text.starts_with("//") {
            text = text.find('\n').map_or("", |end| &text[end..]);
        } else if let Some(comment) = text.strip_prefix("/*") {
            text = comment.split_once("*/").map_or("", |(_, after)| after);
        } else {
            return text;
        }
    }
}

/// The contents of a string or escaped name that `text` is inside, up to the first `close` no
/// backslash escapes, and the text after it. An unclosed one takes the rest.
fn split_delimited(text: &str, close: char) -> (&str, &str) {
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if c == close {
            return (&text[..at], &text[at + c.len_utf8()..]);
        }
    }
    (text, "")
}

/// The token `text` starts with, which is not whitespace or a comment, and the text after it.
fn first_lexeme(text: &str) -> Option<(Lexeme<'_>, &str)> {
    let mut chars = text.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    Some(match first {
        '\'' | '"' => {
            let (body, after) = split_delimited(rest, first);
            (Lexeme::Quoted(body), after)
        }
        '`' => (Lexeme::Name, split_delimited(rest, '`').1),
        '⟨' => (Lexeme::Name, split_delimited(rest, '⟩').1),
        // `$define` is a parameter. A name starts with a letter or `_`; `` $`...` `` is a `$`
        // and an escaped name.
        '$' if rest.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') => {
            (Lexeme::Name, split_word(rest).1)
        }
        c if is_word(c) => {
            let (word, after) = split_word(text);
            (Lexeme::Word(word), after)
        }
        c => (Lexeme::Symbol(c), rest),
    })
}

/// `body`, a string's contents, with its escapes read as 4.0.1 reads them: what the database
/// parses when it reads an `r"..."` string. An escape it would refuse is left as a character.
fn unescape(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('0') => out.push('\0'),
            Some('b') => out.push('\u{8}'),
            Some('f') => out.push('\u{c}'),
            // `\uXXXX` or `\u{...}`.
            Some('u') => {
                let rest = chars.as_str();
                let (hex, after) = match rest.strip_prefix('{') {
                    Some(braced) => braced.split_once('}').unwrap_or((braced, "")),
                    None => rest.split_at_checked(4).unwrap_or((rest, "")),
                };
                let escaped = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
                out.push(escaped.unwrap_or(char::REPLACEMENT_CHARACTER));
                chars = after.chars();
            }
            // A backslash or a quote: itself.
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------------------------

/// A client-side transaction on a clone of the token session.
///
/// The SDK's transaction sits in a slot the transaction loop shares, so when the deadline runs
/// out while a body holds the `Tx`, the loop can still take the transaction and cancel it.
#[derive(Debug)]
pub(crate) struct Tx {
    slot: Arc<tokio::sync::Mutex<Option<Transaction<Any>>>>,
    /// Whether this transaction wrote a table with a change feed ([`Tx::wrote_feed`]).
    feed: AtomicBool,
}

/// The transaction was already taken to be committed or cancelled: a body that keeps using
/// its `Tx` after handing it back. Never expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the transaction has ended")]
pub(crate) struct Ended;

impl Tx {
    fn new(inner: Transaction<Any>) -> Self {
        Self {
            slot: Arc::new(tokio::sync::Mutex::new(Some(inner))),
            feed: AtomicBool::new(false),
        }
    }

    /// Records that this transaction writes `task` or `event`, the tables with a change
    /// feed, so its commit is reported ([`crate::telemetry::StoreEvent::FeedCommit`]).
    /// Every statement that writes either table calls this beside it.
    pub(crate) fn wrote_feed(&self) {
        self.feed.store(true, Ordering::Relaxed);
    }

    /// Runs a statement and checks every result in it: any statement error is returned, and
    /// the transaction loop then cancels the transaction.
    ///
    /// A query whose text holds a `DEFINE`, `ALTER` or `REMOVE` statement
    /// ([`schema_statement`]), however the text was built, is refused before it is sent, as
    /// [`StoreError::Invariant`] ([`InvariantViolation::SchemaStatement`], exit 9):
    /// `musterd`'s editor role could run it, and only migrations change the schema. Bound
    /// parameters aren't part of the text. The migrations don't come this way
    /// ([`migrate`]).
    pub(crate) async fn run(&self, stmt: Stmt) -> Result<surrealdb::IndexedResults, Fail> {
        if let Some((verb, target)) = schema_statement(&stmt.sql) {
            tracing::error!(
                verb,
                target,
                "refusing a store query with a schema statement: only migrations change the schema"
            );
            return Err(Fail::Store(StoreError::Invariant(
                InvariantViolation::SchemaStatement,
            )));
        }
        let slot = self.slot.lock().await;
        let inner = slot
            .as_ref()
            .ok_or(Fail::Store(StoreError::Unavailable(Box::new(Ended))))?;
        let mut q = inner.query(stmt.sql);
        for (param, value) in stmt.vars {
            q = q.bind((param.name(), value));
        }
        Ok(q.await?.check()?)
    }

    /// `work` on this transaction, or [`TransactionTimedOut`] if it takes longer than
    /// `bound`: a page of a long read ([`SurrealStore::read_snapshot`]). On a timeout the
    /// transaction is cancelled ([`abandon`]), so nothing more runs on it.
    pub(crate) async fn within<T>(
        &self,
        bound: Duration,
        work: impl Future<Output = Result<T, Fail>>,
    ) -> Result<T, Fail> {
        if let Ok(result) = timeout(bound, work).await {
            result
        } else {
            tracing::warn!(after = ?bound, "a page of a long read ran out of time; cancelling it");
            abandon(Arc::clone(&self.slot), bound);
            Err(timed_out(bound))
        }
    }

    /// The server's version, as its `version` RPC reports it (`4.0.1`): SurrealQL has no
    /// function for it. Asked on the transaction's own session, so [`Store::status`] reads it
    /// beside the schema version, under the call's one deadline.
    pub(crate) async fn server_version(&self) -> Result<String, Fail> {
        let slot = self.slot.lock().await;
        let inner = slot
            .as_ref()
            .ok_or(Fail::Store(StoreError::Unavailable(Box::new(Ended))))?;
        Ok(inner.client().version().await?.to_string())
    }

    /// The SDK's transaction, to commit or cancel; `None` once taken.
    async fn take(&self) -> Option<Transaction<Any>> {
        self.slot.lock().await.take()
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
            let feed = tx.feed.load(Ordering::Relaxed);
            let inner = tx
                .take()
                .await
                .ok_or(Fail::Store(StoreError::Unavailable(Box::new(Ended))))?;
            let sent = Timestamp::now();
            inner.commit().await?;
            if feed {
                crate::telemetry::event(crate::telemetry::StoreEvent::FeedCommit { sent });
            }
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
    if let Some(inner) = tx.take().await
        && let Err(e) = inner.cancel().await
    {
        tracing::debug!(error = %e, "cancelling a transaction failed");
    }
}

/// Cancels the transaction in `slot` after its deadline ran out, on a task of its own and
/// bounded by `bound` too, since a server that didn't answer the transaction may not answer the
/// cancel either. If the commit had already taken it, its fate is the server's.
fn abandon(slot: Arc<tokio::sync::Mutex<Option<Transaction<Any>>>>, bound: Duration) {
    tokio::spawn(async move {
        let Some(inner) = slot.lock().await.take() else {
            return;
        };
        match timeout(bound, inner.cancel()).await {
            Ok(Ok(_)) => tracing::debug!("cancelled a transaction that ran out of time"),
            Ok(Err(e)) => tracing::debug!(error = %e, "cancelling a timed-out transaction failed"),
            Err(_) => tracing::debug!("cancelling a timed-out transaction got no answer"),
        }
    });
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
    /// The bytes a page of the clock guard's read should come to
    /// ([`ConnectOptions::feed_budget`]).
    feed_budget: u64,
}

impl Connection {
    /// Opens a connection to `options.endpoint` and selects the namespace and database. With
    /// a password, it signs in once on a connection of its own, takes the token, and opens
    /// this one with `authenticate(token)`, so that a `clone()` replays the token, not the
    /// password (docs/spikes/p0-5.md, SDK 1).
    ///
    /// # Errors
    ///
    /// [`StoreError::Unavailable`] when SurrealDB can't be reached or refuses the sign-in
    /// (then its source is [`SignInRejected`]).
    pub async fn open(options: &ConnectOptions) -> StoreResult<Self> {
        Self::open_raw(options).await.map_err(opening_error)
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
        let websocket = surrealdb::opt::WebsocketConfig::new().max_message_size(options.max_reply);
        let config = surrealdb::opt::Config::new().websocket(websocket)?;
        let db = any::connect((options.endpoint.as_str(), config)).await?;
        let expires = token.is_some();
        if let Some(token) = token {
            db.authenticate(token.access).await?;
        }
        db.use_ns(options.namespace.as_str())
            .use_db(options.database.as_str())
            .await?;
        Ok(Self {
            db,
            expires,
            feed_budget: options.feed_budget(),
        })
    }

    /// Begins a transaction on a clone of this session. A refused token is
    /// [`Fail::SignedOut`].
    async fn begin(&self, access: Access) -> Result<Tx, Fail> {
        let begin = self.db.clone().begin();
        let inner = match access {
            Access::ReadOnly => begin.read_only().await,
            Access::ReadWrite => begin.await,
        }
        .map_err(Fail::at_begin)?;
        Ok(Tx::new(inner))
    }

    /// Runs `work` on a new transaction before `deadline`, from `begin` to whatever `work`
    /// ends with (it commits or cancels). If the deadline passes first, the transaction is
    /// cancelled ([`abandon`]) and the attempt is [`TransactionTimedOut`].
    async fn bounded<T, F, Fut>(
        &self,
        access: Access,
        deadline: Deadline,
        work: F,
    ) -> Result<T, Fail>
    where
        F: FnOnce(Tx) -> Fut,
        Fut: Future<Output = Result<T, Fail>>,
    {
        let tx = deadline.bound(self.begin(access)).await?;
        let slot = Arc::clone(&tx.slot);
        if let Ok(result) = timeout_at(deadline.at, work(tx)).await {
            result
        } else {
            tracing::warn!(after = ?deadline.after, "a transaction ran out of time; cancelling it");
            abandon(slot, deadline.after);
            Err(timed_out(deadline.after))
        }
    }

    /// Runs `body` in one transaction, once, before `deadline`: commits on success for
    /// [`Access::ReadWrite`], cancels on any error and for [`Access::ReadOnly`].
    async fn once<T, F, Fut>(&self, access: Access, deadline: Deadline, body: F) -> Result<T, Fail>
    where
        F: FnOnce(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        self.bounded(access, deadline, |tx| async move {
            let (tx, result) = body(tx).await;
            finish(tx, result, access).await
        })
        .await
    }

    /// Runs one statement outside any client-side transaction: the migration runner's reads
    /// and records. Every statement is checked. Private to this module and [`migrate`], so no
    /// store task's code can write outside a transaction.
    async fn run(&self, stmt: Stmt) -> surrealdb::Result<surrealdb::IndexedResults> {
        let mut q = self.db.query(stmt.sql);
        for (param, value) in stmt.vars {
            q = q.bind((param.name(), value));
        }
        q.await?.check()
    }
}

/// When a session is due to be replaced, [`SessionPolicy::renew_after`] its sign-in, on two
/// clocks, whichever gets there first. Its token expires by the wall clock, which goes on
/// while the machine sleeps; tokio's clock, `std`'s monotonic one, stops then
/// (`CLOCK_UPTIME_RAW` on macOS, `CLOCK_MONOTONIC` on Linux). The monotonic deadline is for a
/// wall clock that is set back.
#[derive(Debug, Clone, Copy)]
struct RenewAt {
    monotonic: Instant,
    wall: SystemTime,
}

impl RenewAt {
    fn starting_now(after: Duration) -> Self {
        Self {
            monotonic: Instant::now() + after,
            wall: SystemTime::now() + after,
        }
    }

    fn is_due(self) -> bool {
        Instant::now() >= self.monotonic || SystemTime::now() >= self.wall
    }
}

/// The working session, and when to replace it.
#[derive(Debug)]
struct Session {
    conn: Connection,
    /// Counts the sessions this store has opened, from 1.
    generation: u64,
    /// When to open the next one; `None` for a session that never expires (an embedded
    /// engine, where a new connection would open a new, empty database).
    renew_at: Option<RenewAt>,
}

/// What the clock guard found on a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockReading {
    /// `musterd`'s clock when it read.
    pub at: Timestamp,
    /// A change-feed stamp at or after `at`, in `task` or `event`, if any: present exactly
    /// when the clock is behind the feed. It is the newest such stamp, so
    /// [`ClockCheck::Behind`]'s lag is the whole wait (ADR 0004), unless
    /// [`ClockReading::lag_is_lower_bound`].
    pub stamp: Option<Versionstamp>,
    /// Whether the read stopped paging (at 32 pages for each table, growing twofold from one
    /// change set to 1,000: about 23,000 change sets of small commits) before the end of the
    /// feed, so
    /// `stamp` is the newest it reached, not the newest there is, and the lag is at least
    /// what [`ClockCheck::Behind`] says. The verdict is exact either way: one stamp at or
    /// after the clock is enough to be behind.
    pub lag_is_lower_bound: bool,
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

/// The most change sets one page of the clock guard's read asks for: `SHOW CHANGES`' cap. A
/// page asks for fewer when the change sets are large, and the first pages fewer as they grow
/// from one, at most twofold a page ([`FeedPaging`]).
const STAMP_PAGE: NonZeroU32 = NonZeroU32::new(1000).expect("not zero");

/// The most pages the clock guard reads of one table's feed. A page costs about 11 ms over a
/// WebSocket, and the whole read must fit the transaction's 2 s bound, which about 170,000
/// change sets past the clock would exceed and fail `open` as unavailable instead of
/// reporting [`ClockCheck::Behind`]. With this cap the read costs under 0.8 s for both
/// tables, and a longer lag is reported as a lower bound ([`ClockReading::lag_is_lower_bound`]).
const MAX_STAMP_PAGES: u32 = 32;

/// How the clock guard pages through a table's feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Paging {
    /// The most change sets one page asks for.
    page: NonZeroU32,
    /// The most pages it reads of one table.
    max_pages: u32,
}

/// The clock guard's paging.
const CLOCK_PAGING: Paging = Paging {
    page: STAMP_PAGE,
    max_pages: MAX_STAMP_PAGES,
};

/// What the clock guard's read of the feed found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NewestStamp {
    /// The newest stamp at or after the clock that the read reached, if any.
    stamp: Option<Versionstamp>,
    /// Whether the read reached the end of both feeds; if not, `stamp` is a lower bound.
    complete: bool,
    /// The pages it read, of both tables.
    pages: u32,
}

/// The newest change-feed stamp at or after `at` in `task` and `event`, read in one read-only
/// transaction on `conn` before `deadline`: the clock guard's read (ADR 0004, "Startup clock
/// guard"). Its verdict needs only whether there is one; the lag it reports is to the newest,
/// so the read pages through the change sets from `at` on, at most `paging.max_pages` pages of
/// each table, and says when it stopped short.
async fn newest_stamp_at_or_after(
    conn: &Connection,
    at: Timestamp,
    deadline: Deadline,
    paging: Paging,
) -> Result<NewestStamp, Fail> {
    // An instant before the epoch is behind every stamp: read from the start of the feed.
    let start = Versionstamp::at(at).unwrap_or(Versionstamp::ZERO);
    let budget = conn.feed_budget;
    conn.once(Access::ReadOnly, deadline, |tx| async move {
        let result = async {
            let mut newest: Option<Versionstamp> = None;
            let mut complete = true;
            let mut read = 0_u32;
            for table in FeedTable::ALL {
                let mut since = start;
                let mut pages = 0_u32;
                // `SHOW CHANGES` returns the whole change sets, `task`'s with every task its
                // commit wrote: a page asks for as many as fit the budget (GitHub #459).
                let sizes = FeedPaging::new();
                loop {
                    let [size, _] = sizes.sizes(budget, paging.page, since);
                    let mut res = tx.run(Stmt::show_changes(table, since, size)).await?;
                    let rows: Vec<ChangeRow> = res.take(0)?;
                    sizes.read_pages(&[&rows]);
                    pages += 1;
                    read += 1;
                    // A table's first entry is its own `define_table`, which is a commit too:
                    // a stamp at or after `at` is one either way.
                    let page = rows
                        .iter()
                        .map(|row| Versionstamp::from_raw(row.versionstamp))
                        .max();
                    if let Some(v) = page {
                        newest = Some(newest.map_or(v, |n| n.max(v)));
                    }
                    let full = u32::try_from(rows.len()).is_ok_and(|n| n >= size.get());
                    match page {
                        Some(v) if full && v.get() < u64::MAX => {
                            if pages >= paging.max_pages {
                                complete = false;
                                break;
                            }
                            since = Versionstamp::from_raw(v.get() + 1);
                        }
                        _ => break,
                    }
                }
            }
            Ok(NewestStamp {
                stamp: newest,
                complete,
                pages: read,
            })
        }
        .await;
        (tx, result)
    })
    .await
}

/// Reads the clock guard on `conn` now, as session `generation`, before `deadline`.
async fn read_clock(
    conn: &Connection,
    generation: u64,
    deadline: Deadline,
) -> Result<ClockReading, Fail> {
    read_clock_at(conn, Timestamp::now(), generation, deadline, CLOCK_PAGING).await
}

/// [`read_clock`] with `musterd`'s clock reading `at`, paging by `paging`.
async fn read_clock_at(
    conn: &Connection,
    at: Timestamp,
    generation: u64,
    deadline: Deadline,
    paging: Paging,
) -> Result<ClockReading, Fail> {
    let found = newest_stamp_at_or_after(conn, at, deadline, paging).await?;
    let reading = ClockReading {
        at,
        stamp: found.stamp,
        lag_is_lower_bound: found.stamp.is_some() && !found.complete,
        check: check_clock(at, found.stamp),
        generation,
    };
    if let ClockCheck::Behind { by } = reading.check {
        tracing::warn!(
            %by,
            lag_is_lower_bound = reading.lag_is_lower_bound,
            "the clock is behind the change feed; writes must wait"
        );
    }
    Ok(reading)
}

fn fail_to_store(e: Fail) -> StoreError {
    match e {
        Fail::Db(e) | Fail::SignedOut(e) => unavailable(e),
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

    /// Whether no attempt of this call has been retried yet.
    fn on_first_attempt(&self) -> bool {
        self.conflicts == 0 && !self.renewed
    }

    /// The policy's state over one call that retries a conflict up to `retries` times.
    fn up_to(policy: RetryPolicy, retries: u32) -> Self {
        Self::new(RetryPolicy { retries, ..policy })
    }

    /// After a failed attempt on session `generation`: `Ok` to try again (having waited, or
    /// replaced the session), or the error the call ends with. A conflict retries up to
    /// [`RetryPolicy::retries`] times, then is [`StoreError::Busy`]; an expired token or
    /// session, or a token refused at `begin` ([`Fail::SignedOut`]), opens a new connection
    /// and retries, once per call; any other database error is [`StoreError::Unavailable`],
    /// as is a sign-in the new connection is refused ([`SignInRejected`]), and a
    /// [`Fail::Store`] is returned as it is.
    ///
    /// The wait and the new session are bounded by the call's `deadline`.
    async fn after(
        &mut self,
        store: &SurrealStore,
        generation: u64,
        e: Fail,
        deadline: Deadline,
    ) -> StoreResult<()> {
        let (e, kind) = match e {
            Fail::Store(e) => return Err(e),
            Fail::SignedOut(e) => (e, ErrorKind::SignedOut),
            Fail::Db(e) => {
                let kind = classify(&e);
                (e, kind)
            }
        };
        if matches!(kind, ErrorKind::Conflict) {
            crate::telemetry::attempt(crate::telemetry::StoreEvent::Conflict);
        }
        match kind {
            ErrorKind::Conflict if self.conflicts < self.policy.retries => {
                self.conflicts += 1;
                tracing::debug!(conflicts = self.conflicts, "commit conflict; retrying");
                let wait = Instant::now() + self.policy.backoff(self.conflicts);
                if wait >= deadline.at {
                    return Err(fail_to_store(timed_out(deadline.after)));
                }
                tokio::time::sleep_until(wait).await;
                crate::telemetry::attempt(crate::telemetry::StoreEvent::Retry);
                Ok(())
            }
            ErrorKind::Conflict => Err(StoreError::Busy),
            ErrorKind::Expired if !self.renewed => {
                self.renewed = true;
                tracing::debug!(generation, "session expired; opening a new one");
                store.replace(generation, deadline).await.map(drop)
            }
            ErrorKind::SignedOut if !self.renewed => {
                self.renewed = true;
                tracing::warn!(
                    generation,
                    "the database refused the session's token (was the user defined again?); \
                     signing in again"
                );
                store.replace(generation, deadline).await.map(drop)
            }
            ErrorKind::Expired | ErrorKind::SignedOut | ErrorKind::Other => Err(unavailable(e)),
        }
    }
}

/// Checks the schema version on `conn` before `deadline` ([`migrate::check_version`]).
async fn check_schema_version(conn: &Connection, deadline: Deadline) -> StoreResult<()> {
    match timeout_at(deadline.at, migrate::check_version(conn)).await {
        Err(_) => Err(fail_to_store(timed_out(deadline.after))),
        Ok(Err(e)) => Err(StoreError::Unavailable(Box::new(e))),
        Ok(Ok(Err(wrong))) => {
            tracing::error!(error = %wrong, "refusing the database's schema version");
            Err(StoreError::Unavailable(Box::new(wrong)))
        }
        Ok(Ok(Ok(()))) => Ok(()),
    }
}

impl SurrealStore {
    /// [`Store::import`] within `limit`, which a test sets past [`IMPORT_TIMEOUT`] when what it
    /// checks isn't how long the commit takes: a loaded CI runner took more than 30 seconds to
    /// commit the largest file, which an idle PC committed in 19 (#570).
    pub(crate) async fn import_within(
        &self,
        ctx: &WriteContext,
        file: &crate::ImportFile,
        respond: Respond<'_, crate::Imported>,
        limit: Duration,
    ) -> StoreResult<Written<crate::Imported>> {
        let deadline = Deadline::starting_now(limit);
        let write = self.write_once_retrying(
            ctx,
            respond,
            self.shared.options.retry.retries,
            deadline,
            |tx| async move {
                let result = crate::import::apply(&tx, ctx, file).await;
                (tx, result)
            },
        );
        crate::telemetry::observe("import", write).await
    }
}

impl SurrealStore {
    /// Connects as `options` says, refuses a database at another schema version than this
    /// binary's, and runs the clock guard's read on the new connection. Each step is bounded by
    /// [`ConnectOptions::transaction_timeout`].
    ///
    /// # Errors
    ///
    /// [`StoreError::Unavailable`] (exit 6) when SurrealDB can't be reached, refuses the
    /// sign-in, fails a read or doesn't answer in time ([`TransactionTimedOut`]), or when the
    /// database's recorded schema version isn't [`crate::schema::latest`]: missing, older or
    /// newer, or records that disagree with this binary's migrations. The source is then a
    /// [`migrate::WrongSchemaVersion`].
    ///
    /// **A wrong schema version or refused sign-in is fatal.** `musterd` exits 78 and stays
    /// down on either, and retries other opening failures with backoff (docs/operations.md).
    /// All come back as `Unavailable`; distinguish the fatal causes with
    /// [`migrate::WrongSchemaVersion::of`] and [`SignInRejected::of`]. `open` keeps its
    /// signature, so the `Store` trait and its other callers stay as they are.
    pub async fn open(options: ConnectOptions) -> StoreResult<Self> {
        let deadline = Deadline::starting_now(options.transaction_timeout);
        let conn = timeout_at(deadline.at, Connection::open(&options))
            .await
            .map_err(|_| fail_to_store(timed_out(deadline.after)))??;
        Self::from_connection(conn, options).await
    }

    /// A store on a connection already open, such as one that was just migrated: the
    /// session is counted from now, so pass a connection opened moments before. It refuses a
    /// database at another schema version, as [`SurrealStore::open`] does, and runs the clock
    /// guard's read on it. New connections, when they are due, are opened with `options`.
    ///
    /// # Errors
    ///
    /// [`StoreError::Unavailable`] when the schema version is refused, or the version's or the
    /// clock guard's read fails or runs out of time.
    pub async fn from_connection(conn: Connection, options: ConnectOptions) -> StoreResult<Self> {
        check_schema_version(&conn, Deadline::starting_now(options.transaction_timeout)).await?;
        let clock = read_clock(
            &conn,
            1,
            Deadline::starting_now(options.transaction_timeout),
        )
        .await
        .map_err(fail_to_store)?;
        let renew_at = conn
            .expires
            .then(|| RenewAt::starting_now(options.session.renew_after()));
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

    /// How the database's definitions differ from the ones this binary's schema version
    /// expects ([`migrate::schema_drift`]), read on the store's session within
    /// [`ConnectOptions::transaction_timeout`]: empty when they match. `musterd` calls it at
    /// startup and refuses to serve on any difference; `muster doctor` reports them.
    ///
    /// # Errors
    ///
    /// [`StoreError::Unavailable`] when the reads fail or run out of time.
    pub async fn schema_drift(&self) -> StoreResult<Vec<crate::schema::SchemaDifference>> {
        let deadline = self.deadline();
        let session = self.session(deadline).await?;
        match timeout_at(deadline.at, migrate::schema_drift(&session.conn)).await {
            Err(_) => Err(fail_to_store(timed_out(deadline.after))),
            Ok(result) => result.map_err(|e| StoreError::Unavailable(Box::new(e))),
        }
    }

    /// How long one store call may take ([`ConnectOptions::transaction_timeout`]), for a
    /// statement to bound itself on the server too (the search's `TIMEOUT $bound`).
    pub(crate) fn transaction_timeout(&self) -> Duration {
        self.shared.options.transaction_timeout
    }

    /// The bytes a page of the change feed should come to ([`ConnectOptions::feed_budget`]).
    pub(crate) fn feed_budget(&self) -> u64 {
        self.shared.options.feed_budget()
    }

    /// The largest reply the connection takes ([`ConnectOptions::max_reply`]).
    pub(crate) fn max_reply(&self) -> u64 {
        u64::try_from(self.shared.options.max_reply).unwrap_or(u64::MAX)
    }

    /// A new call's deadline.
    fn deadline(&self) -> Deadline {
        Deadline::starting_now(self.shared.options.transaction_timeout)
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
        let deadline = self.deadline();
        let mut retries = Retries::new(self.shared.options.retry);
        loop {
            let session = self.session(deadline).await?;
            match read_clock(&session.conn, session.generation, deadline).await {
                Ok(reading) => {
                    self.record_clock(reading);
                    return Ok(reading);
                }
                Err(e) => retries.after(self, session.generation, e, deadline).await?,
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

    /// The session to run on: the current one, or a new one if it is due, opened before the
    /// deadline.
    async fn session(&self, deadline: Deadline) -> StoreResult<Arc<Session>> {
        let current = self.current();
        match current.renew_at {
            Some(at) if at.is_due() => self.replace(current.generation, deadline).await,
            _ => Ok(current),
        }
    }

    /// Replaces session `stale` with a new connection and a fresh token, unless another
    /// caller already has, and runs the clock guard's read on it. Transactions running on the
    /// old session finish on it; its connection closes when the last of them drops it.
    async fn replace(&self, stale: u64, deadline: Deadline) -> StoreResult<Arc<Session>> {
        timeout_at(deadline.at, self.replace_unbounded(stale, deadline))
            .await
            .map_err(|_| fail_to_store(timed_out(deadline.after)))?
    }

    async fn replace_unbounded(&self, stale: u64, deadline: Deadline) -> StoreResult<Arc<Session>> {
        let _guard = self.shared.reconnecting.lock().await;
        let current = self.current();
        if current.generation != stale {
            return Ok(current);
        }
        let options = &self.shared.options;
        let conn = Connection::open(options).await.inspect_err(|e| {
            // The caller logs only "database unavailable": say why here, once per attempt.
            if let Some(refused) = SignInRejected::of(e) {
                tracing::error!(
                    generation = stale,
                    error = %refused.0,
                    "SurrealDB refused the sign-in for a new session: the user was removed, or \
                     its password changed since this process read it at startup; restart with \
                     the new password"
                );
            }
        })?;
        let renew_at = conn
            .expires
            .then(|| RenewAt::starting_now(options.session.renew_after()));
        let generation = stale + 1;
        let clock = read_clock(&conn, generation, deadline)
            .await
            .map_err(fail_to_store)?;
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
    /// a conflict. The whole call, retries included, has one deadline; a transaction still
    /// running when it passes is cancelled, and the call ends in [`TransactionTimedOut`].
    async fn transact<T, F, Fut>(
        &self,
        access: Access,
        deadline: Deadline,
        mut body: F,
    ) -> StoreResult<T>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        let mut retries = Retries::new(self.shared.options.retry);
        loop {
            let session = self.session(deadline).await?;
            let result = session.conn.once(access, deadline, &mut body).await;
            if access == Access::ReadWrite {
                observe_write_attempt(&result, &retries);
            }
            match result {
                Ok(value) => return Ok(value),
                Err(e) => retries.after(self, session.generation, e, deadline).await?,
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
        self.transact(Access::ReadWrite, self.deadline(), body)
            .await
    }

    /// [`Self::write`] with `whole` for its deadline, rather than
    /// [`ConnectOptions::transaction_timeout`]: the archive's delete.
    pub(crate) async fn write_within<T, F, Fut>(&self, whole: Duration, body: F) -> StoreResult<T>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        self.transact(Access::ReadWrite, Deadline::starting_now(whole), body)
            .await
    }

    /// Runs `body` as one `BEGIN READ ONLY` transaction under the same policy.
    pub(crate) async fn read<T, F, Fut>(&self, body: F) -> StoreResult<T>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        self.transact(Access::ReadOnly, self.deadline(), body).await
    }

    /// [`Self::read`] with `whole` for its deadline, as [`Self::write_within`].
    pub(crate) async fn read_within<T, F, Fut>(&self, whole: Duration, body: F) -> StoreResult<T>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        self.transact(Access::ReadOnly, Deadline::starting_now(whole), body)
            .await
    }

    /// Runs `body` on one `BEGIN READ ONLY` transaction held for up to `whole`, for a read
    /// too large for one call's deadline: the export, and the archive's selection. Its `begin` is bounded and retried as
    /// any call's (a refused or expired token opens a new session), but `body` runs once,
    /// never retried, since it may already have handed out what it read. Each statement
    /// `body` runs must be bounded, by [`ConnectOptions::transaction_timeout`] (the `bound` it
    /// is given) or a bound of its own, with [`Tx::within`], so that a SurrealDB that stops answering
    /// ends the read within that. Past `whole`, the transaction is cancelled and the read
    /// ends in [`StoreError::Unavailable`].
    pub(crate) async fn read_snapshot<T, F, Fut>(&self, whole: Duration, body: F) -> StoreResult<T>
    where
        F: FnOnce(Tx, Duration) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        let deadline = self.deadline();
        let mut retries = Retries::new(self.shared.options.retry);
        let tx = loop {
            let session = self.session(deadline).await?;
            match deadline.bound(session.conn.begin(Access::ReadOnly)).await {
                Ok(tx) => break tx,
                Err(e) => retries.after(self, session.generation, e, deadline).await?,
            }
        };
        let bound = deadline.after;
        let slot = Arc::clone(&tx.slot);
        if let Ok((tx, result)) = timeout(whole, body(tx, bound)).await {
            // A cancel that gets no answer is the server's to clean up.
            let _ = timeout(bound, cancel(tx)).await;
            result.map_err(fail_to_store)
        } else {
            tracing::warn!(after = ?whole, "a long read ran out of time; cancelling it");
            abandon(slot, bound);
            Err(fail_to_store(timed_out(whole)))
        }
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
        body: F,
    ) -> StoreResult<Written<T>>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        let retries = self.shared.options.retry.retries;
        self.write_once_retrying(ctx, respond, retries, self.deadline(), body)
            .await
    }

    /// [`Self::write_once`] for a claim of the next ready task, which retries a conflict up to
    /// [`RetryPolicy::next_ready_retries`] times, each retry reading the candidates again.
    pub(crate) async fn write_once_next_ready<T, F, Fut>(
        &self,
        ctx: &WriteContext,
        respond: Respond<'_, T>,
        body: F,
    ) -> StoreResult<Written<T>>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        let retries = self.shared.options.retry.next_ready_retries;
        self.write_once_retrying(ctx, respond, retries, self.deadline(), body)
            .await
    }

    /// [`Self::write_once`], retrying a conflict up to `retries` times.
    async fn write_once_retrying<T, F, Fut>(
        &self,
        ctx: &WriteContext,
        respond: Respond<'_, T>,
        retries: u32,
        deadline: Deadline,
        mut body: F,
    ) -> StoreResult<Written<T>>
    where
        F: FnMut(Tx) -> Fut,
        Fut: Future<Output = Step<T>>,
    {
        let mut retries = Retries::up_to(self.shared.options.retry, retries);
        loop {
            let session = self.session(deadline).await?;
            let attempt = session
                .conn
                .bounded(Access::ReadWrite, deadline, |tx| async {
                    let found = request::lookup(&tx, ctx).await;
                    let (tx, result) = match found {
                        Err(e) => (tx, Err(e)),
                        Ok(request::Lookup::Reused) => {
                            (tx, Err(Fail::Store(StoreError::KeyReused)))
                        }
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
                });
            let result = attempt.await;
            observe_write_attempt(&result, &retries);
            match result {
                Ok(written) => return Ok(written),
                Err(e) => retries.after(self, session.generation, e, deadline).await?,
            }
        }
    }
}

/// Reports one attempt of a write, before `retries` decides whether there is another.
fn observe_write_attempt<T>(result: &Result<T, Fail>, retries: &Retries) {
    let conflicted =
        matches!(result, Err(Fail::Db(error)) if classify(error) == ErrorKind::Conflict);
    crate::telemetry::event(crate::telemetry::StoreEvent::WriteAttempt {
        conflicted,
        first: retries.on_first_attempt(),
    });
}

// ---------------------------------------------------------------------------------------------
// The Store
// ---------------------------------------------------------------------------------------------

impl Store for SurrealStore {
    fn transaction_timeout(&self) -> Duration {
        Self::transaction_timeout(self)
    }

    async fn define_procedure(
        &self,
        ctx: &WriteContext,
        project: &ProjectKey,
        definition: &muster_core::ProcedureDef,
        respond: Respond<'_, ProcedureVersion>,
    ) -> StoreResult<Written<ProcedureVersion>> {
        crate::procedure::define_procedure(self, ctx, project, definition, respond).await
    }

    async fn list_procedures(&self, project: &ProjectKey) -> StoreResult<Vec<ProcedureVersion>> {
        crate::procedure::list_procedures(self, project).await
    }

    async fn get_procedure(
        &self,
        project: &ProjectKey,
        name: &str,
        version: Option<NonZeroU32>,
    ) -> StoreResult<ProcedureVersion> {
        crate::procedure::get_procedure(self, project, name, version).await
    }

    async fn create_task_with_run(
        &self,
        ctx: &WriteContext,
        task: NewTask,
        start: &ProcedureStart,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::run::create_task_with_run(self, ctx, task, start, respond).await
    }

    async fn start_procedure(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        start: &ProcedureStart,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::run::start_procedure(self, ctx, task, start, respond).await
    }

    async fn detach_procedure(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        reason: &str,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::run::detach_procedure(self, ctx, task, reason, respond).await
    }

    async fn report_step(
        &self,
        ctx: &WriteContext,
        request: StepRequest,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::run::report_step(self, ctx, request, respond).await
    }

    async fn check_gate(
        &self,
        agent: &muster_core::AgentId,
        launcher: Option<&str>,
        task: &TaskId,
        step: &str,
    ) -> StoreResult<Result<(), muster_core::GateError>> {
        crate::run::check_step_gate(self, agent, launcher, task, step).await
    }

    async fn raise_decision(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        question: &DecisionQuestion,
        respond: Respond<'_, muster_core::Decision>,
    ) -> StoreResult<Written<muster_core::Decision>> {
        crate::run::raise_decision(self, ctx, task, question, respond).await
    }

    async fn answer_decision(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        answer: &DecisionAnswer,
        respond: Respond<'_, muster_core::Decision>,
    ) -> StoreResult<Written<muster_core::Decision>> {
        crate::run::answer_decision(self, ctx, task, answer, respond).await
    }

    async fn list_runs(&self, filter: &RunFilter) -> StoreResult<Vec<LiveRun>> {
        crate::run::list_runs(self, filter).await
    }

    async fn run_standing(&self, task: &TaskId) -> StoreResult<RunStanding> {
        crate::run::run_standing(self, task).await
    }

    async fn live_schema_drift(&self) -> StoreResult<Option<Vec<crate::schema::SchemaDifference>>> {
        crate::telemetry::observe("live_schema_drift", self.schema_drift())
            .await
            .map(Some)
    }

    async fn stale_claims(
        &self,
        now: Timestamp,
        default_lease: SignedDuration,
    ) -> StoreResult<Option<Vec<TaskId>>> {
        let read = claim::stale_claims(self, now, default_lease);
        crate::telemetry::observe("stale_claims", read)
            .await
            .map(Some)
    }

    async fn ready(&self, query: &ReadyQuery, now: Timestamp) -> StoreResult<Vec<Task>> {
        crate::telemetry::observe("ready", read::ready(self, query, now, None)).await
    }

    async fn ready_within(
        &self,
        query: &ReadyQuery,
        now: Timestamp,
        bytes: NonZeroU64,
    ) -> StoreResult<Vec<Task>> {
        crate::telemetry::observe("ready", read::ready(self, query, now, Some(bytes))).await
    }

    async fn ready_revisions(
        &self,
        now: Timestamp,
    ) -> StoreResult<Vec<(TaskId, muster_core::Revision)>> {
        crate::telemetry::observe("ready_revisions", read::ready_revisions(self, now)).await
    }

    async fn task(&self, id: &TaskId) -> StoreResult<Task> {
        crate::telemetry::observe("task", read::task(self, id)).await
    }

    async fn tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        crate::telemetry::observe("tasks", read::tasks(self, filter)).await
    }

    async fn task_page(&self, filter: &TaskFilter, bytes: NonZeroU64) -> StoreResult<TaskPage> {
        crate::telemetry::observe("tasks", read::task_page(self, filter, bytes)).await
    }

    async fn text_lens(&self, ids: &[TaskId]) -> StoreResult<Vec<u64>> {
        crate::telemetry::observe("text_lens", read::text_lens(self, ids)).await
    }

    async fn task_heads(&self, ids: &[TaskId]) -> StoreResult<Vec<crate::TaskHead>> {
        crate::telemetry::observe("task_heads", read::task_heads(self, ids)).await
    }

    async fn duplicate_targets(
        &self,
        ids: &[TaskId],
    ) -> StoreResult<Vec<(TaskId, crate::TaskHead)>> {
        crate::telemetry::observe("duplicate_targets", read::duplicate_targets(self, ids)).await
    }

    async fn task_texts(&self, ids: &[TaskId]) -> StoreResult<Vec<muster_core::TaskText>> {
        crate::telemetry::observe("task_texts", crate::index_text::task_texts(self, ids)).await
    }

    async fn index_texts(
        &self,
        project: &ProjectKey,
        after: Option<muster_core::TaskNumber>,
        bytes: NonZeroU64,
    ) -> StoreResult<Vec<muster_core::TaskText>> {
        crate::telemetry::observe(
            "index_texts",
            crate::index_text::index_texts(self, project, after, bytes),
        )
        .await
    }

    async fn feed_start(&self) -> StoreResult<Option<Versionstamp>> {
        crate::telemetry::observe("feed_start", feed::feed_start(self)).await
    }

    async fn search(
        &self,
        project: Option<&ProjectKey>,
        text: &SearchText,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<SearchHit>> {
        crate::telemetry::observe("search", feed::search(self, project, text, limit)).await
    }

    async fn links(&self, id: &TaskId, depth: NonZeroU32) -> StoreResult<Vec<Link>> {
        crate::telemetry::observe("links", read::links(self, id, depth)).await
    }

    async fn graph(&self, id: &TaskId, depth: NonZeroU32) -> StoreResult<crate::DependencyGraph> {
        crate::telemetry::observe("graph", read::graph(self, id, depth)).await
    }

    async fn project_graph(
        &self,
        query: &crate::ProjectGraphQuery,
        now: Timestamp,
    ) -> StoreResult<crate::ProjectGraph> {
        crate::telemetry::observe("project_graph", read::project_graph(self, query, now)).await
    }

    async fn roadmap(
        &self,
        query: &crate::RoadmapQuery,
        now: Timestamp,
    ) -> StoreResult<muster_core::Roadmap> {
        crate::telemetry::observe("roadmap", crate::roadmap::roadmap(self, query, now)).await
    }

    async fn change_roadmap(
        &self,
        ctx: &WriteContext,
        write: &crate::RoadmapWrite,
        respond: Respond<'_, crate::RoadmapChanged>,
    ) -> StoreResult<Written<crate::RoadmapChanged>> {
        crate::telemetry::observe(
            "change_roadmap",
            crate::roadmap::change_roadmap(self, ctx, write, respond),
        )
        .await
    }

    async fn notes(&self, id: &TaskId) -> StoreResult<Vec<Note>> {
        crate::telemetry::observe("notes", read::notes(self, id)).await
    }

    async fn events(&self, id: &TaskId) -> StoreResult<Vec<HistoryEntry>> {
        crate::telemetry::observe("events", read::events(self, id)).await
    }

    async fn show(&self, id: &TaskId, request: &ShowRequest) -> StoreResult<TaskSnapshot> {
        crate::telemetry::observe("show", read::show(self, id, request)).await
    }

    fn export_scoped(
        &self,
        scope: crate::ExportScope,
        page: NonZeroU32,
        bytes: NonZeroU64,
    ) -> ExportPages {
        export::export(self, scope, page, bytes)
    }

    async fn import(
        &self,
        ctx: &WriteContext,
        file: &crate::ImportFile,
        respond: Respond<'_, crate::Imported>,
    ) -> StoreResult<Written<crate::Imported>> {
        self.import_within(ctx, file, respond, IMPORT_TIMEOUT).await
    }

    async fn archivable_events(
        &self,
        now: Timestamp,
        from: Option<&TaskId>,
        limit: NonZeroU32,
    ) -> StoreResult<ArchivableEvents> {
        archive::archivable_events(self, now, from, limit).await
    }

    async fn delete_archived_events(&self, now: Timestamp, ids: &[EventId]) -> StoreResult<u64> {
        archive::delete_archived_events(self, now, ids).await
    }

    async fn create_task(
        &self,
        ctx: &WriteContext,
        task: NewTask,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::telemetry::observe("create_task", write::create_task(self, ctx, task, respond)).await
    }

    async fn edit_task(
        &self,
        ctx: &WriteContext,
        id: &TaskId,
        patch: TaskPatch,
        guard: EditGuard,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::telemetry::observe(
            "edit_task",
            write::edit_task(self, ctx, id, patch, guard, respond),
        )
        .await
    }

    async fn link(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, Link>,
    ) -> StoreResult<Written<Link>> {
        crate::telemetry::observe("link", write::link(self, ctx, link, respond)).await
    }

    async fn unlink(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        crate::telemetry::observe("unlink", write::unlink(self, ctx, link, respond)).await
    }

    async fn claim(
        &self,
        ctx: &WriteContext,
        request: ClaimRequest,
        respond: Respond<'_, ClaimGranted>,
    ) -> StoreResult<Written<ClaimGranted>> {
        crate::telemetry::observe("claim", claim::claim(self, ctx, request, respond)).await
    }

    async fn renew(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        lease: Lease,
        respond: Respond<'_, Renewed>,
    ) -> StoreResult<Written<Renewed>> {
        let renewal = crate::telemetry::observe(
            "renew",
            claim::renew(self, ctx, task, token, lease, respond),
        )
        .await?;
        if let Written::Fresh(renewed) = &renewal {
            crate::telemetry::event(crate::telemetry::StoreEvent::Renewal(renewed.mode));
        }
        Ok(renewal)
    }

    async fn release(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        note: Option<NewNote>,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::telemetry::observe(
            "release",
            claim::release(self, ctx, task, token, note, respond),
        )
        .await
    }

    async fn close(
        &self,
        ctx: &WriteContext,
        request: CloseRequest,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::telemetry::observe("close", lifecycle::close(self, ctx, request, respond)).await
    }

    async fn block(
        &self,
        ctx: &WriteContext,
        request: BlockRequest,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::telemetry::observe("block", lifecycle::block(self, ctx, request, respond)).await
    }

    async fn unblock(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::telemetry::observe("unblock", lifecycle::unblock(self, ctx, task, respond)).await
    }

    async fn reopen(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        why: String,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::telemetry::observe("reopen", lifecycle::reopen(self, ctx, task, why, respond)).await
    }

    async fn defer(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        until: Option<Timestamp>,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        crate::telemetry::observe("defer", lifecycle::defer(self, ctx, task, until, respond)).await
    }

    async fn add_note(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        kind: NoteKind,
        body: String,
        source: Option<NoteSource>,
        respond: Respond<'_, Note>,
    ) -> StoreResult<Written<Note>> {
        crate::telemetry::observe(
            "add_note",
            lifecycle::add_note(self, ctx, task, kind, body, source, respond),
        )
        .await
    }

    async fn expire_leases(&self, now: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        crate::telemetry::observe("expire_leases", claim::expire_leases(self, now)).await
    }

    async fn expire_all(&self, now: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        let mut ended = Vec::new();
        let result =
            crate::telemetry::observe("expire_all", claim::expire_all(self, now, &mut ended)).await;
        crate::telemetry::event(crate::telemetry::StoreEvent::Expired(ended.len() as u64));
        match result {
            Ok(()) => Ok(ended),
            Err(source) if ended.is_empty() => Err(source),
            Err(source) => Err(StoreError::ExpireAllStopped {
                ended,
                source: Box::new(source),
            }),
        }
    }

    async fn changes_since(
        &self,
        since: Versionstamp,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<ChangeSet>> {
        let paging = FeedPaging::new();
        self.changes_since_paged(since, limit, &paging).await
    }

    async fn changes_since_paged(
        &self,
        since: Versionstamp,
        limit: NonZeroU32,
        paging: &FeedPaging,
    ) -> StoreResult<Vec<ChangeSet>> {
        crate::telemetry::observe(
            "changes_since",
            feed::changes_since(self, since, limit, paging),
        )
        .await
    }

    async fn deferrals_ended(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> StoreResult<Vec<TaskId>> {
        crate::telemetry::observe("deferrals_ended", feed::deferrals_ended(self, after, until))
            .await
    }

    async fn status(&self) -> StoreResult<DatabaseStatus> {
        crate::telemetry::observe("status", read::status(self)).await
    }

    async fn projects(&self) -> StoreResult<Vec<Project>> {
        crate::telemetry::observe("projects", meta::projects(self)).await
    }

    async fn project(&self, key: &ProjectKey) -> StoreResult<Project> {
        crate::telemetry::observe("project", meta::project(self, key)).await
    }

    async fn project_for_repo(&self, repo: &RepoMatch) -> StoreResult<Project> {
        crate::telemetry::observe("project_for_repo", meta::project_for_repo(self, repo)).await
    }

    async fn create_project(
        &self,
        ctx: &WriteContext,
        key: ProjectKey,
        name: ProjectName,
        respond: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        crate::telemetry::observe(
            "create_project",
            meta::create_project(self, ctx, key, name, respond),
        )
        .await
    }

    async fn map_repo(
        &self,
        ctx: &WriteContext,
        key: &ProjectKey,
        repo: RepoMatch,
        respond: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        crate::telemetry::observe("map_repo", meta::map_repo(self, ctx, key, repo, respond)).await
    }

    async fn subscribe(
        &self,
        ctx: &WriteContext,
        subscription: Subscription,
        respond: Respond<'_, Subscription>,
    ) -> StoreResult<Written<Subscription>> {
        crate::telemetry::observe(
            "subscribe",
            meta::subscribe(self, ctx, subscription, respond),
        )
        .await
    }

    async fn extend_subscription(
        &self,
        ctx: &WriteContext,
        project: Option<&ProjectKey>,
        notices: std::collections::BTreeSet<muster_core::NoticeKind>,
        respond: Respond<'_, Subscription>,
    ) -> StoreResult<Written<Subscription>> {
        crate::telemetry::observe(
            "extend_subscription",
            meta::extend_subscription(self, ctx, project, notices, respond),
        )
        .await
    }

    async fn unsubscribe(
        &self,
        ctx: &WriteContext,
        agent: &muster_core::AgentId,
        project: Option<&ProjectKey>,
        respond: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        crate::telemetry::observe(
            "unsubscribe",
            meta::unsubscribe(self, ctx, agent, project, respond),
        )
        .await
    }

    async fn subscriptions(&self, now: Timestamp) -> StoreResult<Vec<Subscription>> {
        crate::telemetry::observe("subscriptions", meta::subscriptions(self, now)).await
    }

    async fn write_notices(
        &self,
        notices: Vec<muster_core::NewNotice>,
    ) -> StoreResult<Vec<muster_core::Notice>> {
        crate::telemetry::observe("write_notices", notice::write_notices(self, notices)).await
    }

    async fn raise_notice_counter(&self, next: muster_core::NoticeNumber) -> StoreResult<()> {
        crate::telemetry::observe(
            "raise_notice_counter",
            notice::raise_notice_counter(self, next),
        )
        .await
    }

    async fn notice_counter(&self) -> StoreResult<muster_core::NoticeNumber> {
        crate::telemetry::observe("notice_counter", notice::notice_counter(self)).await
    }

    async fn inbox(&self, query: &crate::InboxQuery) -> StoreResult<crate::Inbox> {
        crate::telemetry::observe("inbox", notice::inbox(self, query)).await
    }

    async fn mark_inbox_read(
        &self,
        ctx: &WriteContext,
        through: muster_core::NoticeNumber,
        respond: Respond<'_, muster_core::NoticeNumber>,
    ) -> StoreResult<Written<muster_core::NoticeNumber>> {
        crate::telemetry::observe(
            "mark_inbox_read",
            notice::mark_inbox_read(self, ctx, through, respond),
        )
        .await
    }

    async fn set_push(
        &self,
        ctx: &WriteContext,
        target: Option<muster_core::PushTarget>,
        respond: Respond<'_, Option<muster_core::PushTarget>>,
    ) -> StoreResult<Written<Option<muster_core::PushTarget>>> {
        crate::telemetry::observe("set_push", notice::set_push(self, ctx, target, respond)).await
    }

    async fn set_push_if_unset(
        &self,
        ctx: &WriteContext,
        target: muster_core::PushTarget,
        respond: Respond<'_, Option<muster_core::PushTarget>>,
    ) -> StoreResult<Written<Option<muster_core::PushTarget>>> {
        crate::telemetry::observe(
            "set_push_if_unset",
            notice::set_push_if_unset(self, ctx, target, respond),
        )
        .await
    }

    async fn push_target(
        &self,
        agent: &muster_core::AgentId,
    ) -> StoreResult<Option<muster_core::PushTarget>> {
        crate::telemetry::observe("push_target", notice::push_target(self, agent)).await
    }

    async fn purge_requests(&self, before: Timestamp) -> StoreResult<u64> {
        crate::telemetry::observe("purge_requests", request::purge(self, before)).await
    }

    async fn purge_notices(&self, before: Timestamp) -> StoreResult<u64> {
        crate::telemetry::observe("purge_notices", notice::purge_notices(self, before)).await
    }

    async fn owing_recipients(&self) -> StoreResult<Vec<crate::Owing>> {
        crate::telemetry::observe("owing_recipients", notice::owing_recipients(self)).await
    }

    async fn pending_pushes(
        &self,
        agent: &muster_core::AgentId,
        after: muster_core::NoticeNumber,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<crate::PendingPush>> {
        crate::telemetry::observe(
            "pending_pushes",
            notice::pending_pushes(self, agent, after, limit),
        )
        .await
    }

    async fn settle_pushes(
        &self,
        agent: &muster_core::AgentId,
        numbers: &[muster_core::NoticeNumber],
        settled: crate::PushSettled,
    ) -> StoreResult<()> {
        crate::telemetry::observe(
            "settle_pushes",
            notice::settle_pushes(self, agent, numbers, settled),
        )
        .await
    }

    async fn push_backlog(&self, since: Timestamp) -> StoreResult<crate::PushBacklog> {
        crate::telemetry::observe("push_backlog", notice::push_backlog(self, since)).await
    }

    async fn unread_inboxes(&self) -> StoreResult<Option<Vec<UnreadInbox>>> {
        crate::telemetry::observe("unread_inboxes", notice::unread_inboxes(self))
            .await
            .map(Some)
    }

    async fn purge_feed_copies(&self, before: Timestamp) -> StoreResult<u64> {
        crate::telemetry::observe("purge_feed_copies", feed::purge_copies(self, before)).await
    }

    async fn retire_agents(&self, before: Timestamp) -> StoreResult<Vec<muster_core::AgentId>> {
        crate::telemetry::observe("retire_agents", meta::retire_agents(self, before)).await
    }

    async fn agents(&self, scope: crate::AgentScope) -> StoreResult<Vec<muster_core::Agent>> {
        crate::telemetry::observe("agents", meta::agents(self, scope)).await
    }

    async fn touch_agent(&self, report: AgentReport<'_>, now: Timestamp) -> StoreResult<()> {
        crate::telemetry::observe("touch_agent", meta::touch_agent(self, report, now)).await
    }

    async fn record_machine_sample(
        &self,
        ctx: &WriteContext,
        reading: muster_core::MachineReading,
        respond: Respond<'_, muster_core::MachineSample>,
    ) -> StoreResult<Written<muster_core::MachineSample>> {
        crate::telemetry::observe(
            "record_machine_sample",
            machine::record_machine_sample(self, ctx, reading, respond),
        )
        .await
    }

    async fn machine_samples(
        &self,
        since: Timestamp,
    ) -> StoreResult<Vec<muster_core::MachineSample>> {
        crate::telemetry::observe("machine_samples", machine::machine_samples(self, since)).await
    }

    async fn purge_machine_samples(&self, before: Timestamp) -> StoreResult<u64> {
        crate::telemetry::observe(
            "purge_machine_samples",
            machine::purge_machine_samples(self, before),
        )
        .await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use core::sync::atomic::{AtomicU32, Ordering};

    use muster_core::{AgentId, IdempotencyKey};
    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngSeed};
    use surrealdb::types::ErrorDetails;

    use muster_testkit::surreal::{ScratchServer, Storage, USER_DURATIONS};

    use super::*;
    use crate::RequestHash;
    use crate::test_runtime::run;

    pub(crate) fn mem_options() -> ConnectOptions {
        patient(ConnectOptions::new(
            "mem://",
            "muster",
            "main",
            Credentials::Unauthenticated,
        ))
    }

    /// `options` with a test's deadline, not production's
    /// ([`muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT`]); a test of the deadline sets
    /// its own.
    pub(crate) fn patient(mut options: ConnectOptions) -> ConnectOptions {
        options.transaction_timeout = muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT;
        options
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

    /// The store's own session, for the tests' writes and reads made outside a transaction.
    /// Test code only: outside this module and [`migrate`], nothing else can run a statement
    /// outside a transaction.
    #[derive(Debug, Clone)]
    pub(crate) struct Raw(Connection);

    impl core::ops::Deref for Raw {
        type Target = Connection;

        fn deref(&self) -> &Connection {
            &self.0
        }
    }

    impl Raw {
        /// [`Connection::run`], for a test.
        pub(crate) async fn run(&self, stmt: Stmt) -> surrealdb::Result<surrealdb::IndexedResults> {
            self.0.run(stmt).await
        }

        /// Explains the statement with its original parameter bindings.
        pub(crate) async fn explain(&self, mut stmt: Stmt) -> String {
            stmt.sql = Cow::Owned(format!("EXPLAIN {}", stmt.sql));
            self.run(stmt)
                .await
                .unwrap()
                .take::<Option<String>>(0)
                .unwrap()
                .unwrap()
        }

        /// Any query text, schema statements included, for a test's setup and controls: sent
        /// outside a transaction as it is, and every statement's result checked.
        pub(crate) async fn run_text(
            &self,
            sql: &str,
        ) -> surrealdb::Result<surrealdb::IndexedResults> {
            self.0.db.query(sql.to_owned()).await?.check()
        }
    }

    pub(crate) fn raw(store: &SurrealStore) -> Raw {
        Raw(store.current().conn.clone())
    }

    /// A connection of the tests' own, outside any store, for the same.
    pub(crate) fn raw_conn(conn: &Connection) -> Raw {
        Raw(conn.clone())
    }

    pub(crate) fn ctx(agent: &str, key: &str, hash: u8, now: Timestamp) -> WriteContext {
        WriteContext {
            agent: agent.parse::<AgentId>().unwrap(),
            idempotency: IdempotencyKey::new(key).unwrap(),
            request_hash: RequestHash([hash; 32]),
            now,
        }
    }

    /// What `send` answers once it isn't busy. A busy write wrote nothing (docs/concurrency.md,
    /// "Retries and timeouts"), so it is sent again, as its caller would. Fifty sends only end a
    /// hang. `send` uses one idempotency key, so a busy write that was stored is answered
    /// [`Written::Replayed`], which its test must refuse where it expects a write.
    pub(crate) async fn answered<T, Fut>(send: impl Fn() -> Fut) -> StoreResult<Written<T>>
    where
        Fut: Future<Output = StoreResult<Written<T>>>,
    {
        for _ in 1..50 {
            match send().await {
                Err(StoreError::Busy) => tokio::time::sleep(Duration::from_millis(20)).await,
                answer => return answer,
            }
        }
        send().await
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
            let options = patient(ConnectOptions::new(
                endpoint,
                "muster",
                "main",
                Credentials::Unauthenticated,
            ));
            conflict_is_retried_whole(migrated(options).await).await;
        });
    }

    #[test]
    fn a_conflict_that_outlasts_the_retries_is_busy_on_mem() {
        run(|| async { a_conflict_that_outlasts_the_retries_is_busy(mem_store().await).await });
    }

    /// `muster doctor` divides conflicts by writes (docs/operations.md), so each write call
    /// reports exactly one first attempt, however often it is retried, on both write paths.
    #[test]
    fn a_retried_write_is_observed_as_one_write() {
        use crate::telemetry::{StoreEvent, with_observer};
        run(|| async {
            let store = mem_store().await;
            set_counter(&store, 0).await;
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let events = Arc::clone(&seen);
            let observer = Arc::new(move |event| {
                if let StoreEvent::WriteAttempt { conflicted, first } = event {
                    events.lock().unwrap().push((first, conflicted));
                }
            });
            // The first two attempts conflict, so the third commits.
            let expected = [(true, true), (false, true), (false, false)];

            let plain = AtomicU32::new(0);
            with_observer(observer.clone(), increment(&store, &plain, |a| a <= 2))
                .await
                .unwrap();
            assert_eq!(*seen.lock().unwrap(), expected);
            seen.lock().unwrap().clear();

            // An idempotent write retries in a loop of its own.
            let (outside, attempts) = (raw(&store), AtomicU32::new(0));
            let (outside, attempts) = (&outside, &attempts);
            let ctx = ctx("mac:writer", "observed-once", 1, Timestamp::now());
            let respond = |&(): &()| crate::StoredResponse {
                status: 204,
                content_type: "application/json".to_owned(),
                body: Vec::new(),
            };
            let write = store.write_once(&ctx, &respond, |tx| async move {
                let result = async {
                    tx.run(Stmt::new("UPDATE counter:c SET n += 1")).await?;
                    if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                        outside
                            .run(Stmt::new("UPDATE counter:c SET n += 100"))
                            .await?;
                    }
                    Ok(())
                }
                .await;
                (tx, result)
            });
            let _ = with_observer(observer, write).await.unwrap();
            assert_eq!(*seen.lock().unwrap(), expected);
        });
    }

    /// The throwaway server's endpoint, for the store.
    pub(crate) fn endpoint(server: &ScratchServer) -> String {
        format!("ws://{}", server.address())
    }

    /// Options for `server`'s `muster`/`main` as one of its database users.
    pub(crate) fn as_user(
        server: &ScratchServer,
        login: &muster_testkit::surreal::Login,
    ) -> ConnectOptions {
        patient(ConnectOptions::new(
            endpoint(server),
            muster_testkit::surreal::NAMESPACE,
            muster_testkit::surreal::DATABASE,
            Credentials::Database {
                username: login.username.clone(),
                password: Password::new(login.password.clone()),
            },
        ))
    }

    /// A store on a throwaway server (T1's `ScratchServer`, provisioned like production),
    /// signed in as `musterd`, the editor, after `muster_admin` migrated the database.
    /// `musterd`'s token lasts `token` (SurrealQL, such as `2s`): it is defined again, as root,
    /// with that duration. `None` when there is no `surreal` binary and it isn't required.
    async fn server_store(
        token: &str,
        session: SessionPolicy,
    ) -> Option<(ScratchServer, SurrealStore)> {
        let server = ScratchServer::start_or_skip(Storage::Memory).await?;
        let musterd = server.musterd().unwrap().clone();
        let durations = USER_DURATIONS.replace("TOKEN 1h", &format!("TOKEN {token}"));
        server
            .sql(&format!(
                "DEFINE USER OVERWRITE musterd ON DATABASE PASSWORD '{}' ROLES EDITOR {durations};",
                musterd.password
            ))
            .await
            .unwrap();
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let mut options = as_user(&server, &musterd);
        options.session = session;
        let store = SurrealStore::open(options).await.unwrap();
        Some((server, store))
    }

    #[test]
    fn a_conflict_is_retried_whole_on_the_server() {
        run(|| async {
            let Some((_server, store)) = server_store("1h", SessionPolicy::default()).await else {
                return;
            };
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
    fn only_typed_credential_rejections_make_opening_fatal() {
        for auth in [AuthError::InvalidAuth, AuthError::InvalidPass] {
            let error = opening_error(sdk_error(ErrorDetails::NotAllowed(Some(
                NotAllowedError::Auth(auth),
            ))));
            assert!(SignInRejected::of(&error).is_some(), "{error:?}");
        }
        for auth in [
            AuthError::UnexpectedAuth,
            AuthError::TokenMakingFailed,
            AuthError::TokenExpired,
            AuthError::SessionExpired,
        ] {
            let error = opening_error(sdk_error(ErrorDetails::NotAllowed(Some(
                NotAllowedError::Auth(auth),
            ))));
            assert!(SignInRejected::of(&error).is_none(), "{error:?}");
        }
        let error = opening_error(surrealdb::Error::from_details(
            "Authentication failed".into(),
            ErrorDetails::Internal,
        ));
        assert!(SignInRejected::of(&error).is_none());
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
        let worst =
            |retries: u32| -> Duration { (1..=retries).map(|n| retry.base * (5 << (n - 1))).sum() };
        // 25 + 50 + 100 ms: inside the 200 ms budget (docs/concurrency.md).
        assert_eq!(worst(retry.retries), Duration::from_millis(175));
        // A claim of the next ready task tries up to 5 candidates, and waits 175 + 200 ms at
        // most, inside the 2-second deadline.
        assert_eq!(retry.next_ready_retries, 4);
        assert_eq!(worst(retry.next_ready_retries), Duration::from_millis(375));
        let session = SessionPolicy::default();
        assert_eq!(session.token_lifetime, Duration::from_secs(3600));
        assert!(session.renew_after() < session.token_lifetime);
        let all = SessionPolicy {
            token_lifetime: Duration::from_secs(1),
            renew_before: Duration::from_secs(5),
        };
        assert_eq!(all.renew_after(), Duration::ZERO);
    }

    /// An export begins on a session with the renewal margin left, less what passed between
    /// its sign-in and the store starting to count, and less the `begin`. At its longest, on
    /// the session [`SurrealStore::open`] makes, that is the connect, the schema version's
    /// read, the clock's read and then the `begin`, each within the call deadline: the bound
    /// leaves room for all four, so the token outlives the snapshot (GitHub #421).
    #[test]
    fn an_export_ends_before_its_token_does() {
        let margin = SessionPolicy::default().renew_before;
        assert_eq!(margin, Duration::from_mins(5));
        assert!(
            EXPORT_TIMEOUT + 4 * TRANSACTION_TIMEOUT < margin,
            "{EXPORT_TIMEOUT:?} against {margin:?}"
        );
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
        fn the_backoff_stays_in_its_window(n in 1u32..=4, seed in any::<u64>()) {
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
            let stamp = newest_stamp_at_or_after(
                &raw(&store),
                before,
                Deadline::starting_now(muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT),
                CLOCK_PAGING,
            )
            .await
            .unwrap()
            .stamp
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
                newest_stamp_at_or_after(
                    &raw(&store),
                    before,
                    Deadline::starting_now(muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT),
                    CLOCK_PAGING,
                )
                .await
                .unwrap()
                .stamp
                .is_some()
            );
        });
    }

    /// The wrong schema version's refusal, as `open` reports it: `Unavailable` (exit 6) with
    /// the version's verdict as its source.
    fn refusal(e: &StoreError) -> &migrate::WrongSchemaVersion {
        assert_eq!(e.exit_code(), muster_core::ExitCode::Unreachable);
        let StoreError::Unavailable(source) = e else {
            panic!("{e:?}");
        };
        source
            .downcast_ref::<migrate::WrongSchemaVersion>()
            .unwrap_or_else(|| panic!("{source:?}"))
    }

    /// A store refuses a database no migration ran on, rather than failing request by request:
    /// `SHOW CHANGES` on an undefined table answers with no change sets, so the clock guard
    /// alone wouldn't notice.
    #[test]
    fn a_store_refuses_a_database_that_was_never_migrated() {
        run(|| async {
            let e = SurrealStore::open(mem_options()).await.unwrap_err();
            assert!(
                matches!(
                    refusal(&e),
                    migrate::WrongSchemaVersion::NotMigrated {
                        binary
                    } if *binary == crate::schema::latest()
                ),
                "{e:?}"
            );
        });
    }

    /// A store refuses a database a newer `musterd` migrated, and one whose records disagree
    /// with this binary's migrations; from the same connection, once the records are right
    /// again, it opens.
    #[test]
    fn a_store_refuses_a_newer_or_inconsistent_database() {
        run(|| async {
            let conn = Connection::open(&mem_options()).await.unwrap();
            let _ = migrate::migrate(&conn).await.unwrap();
            let raw = raw_conn(&conn);
            raw.run(Stmt::new(
                "CREATE schema_migration:24 SET name = '0024_future', applied_at = time::now()",
            ))
            .await
            .unwrap();
            let e = SurrealStore::from_connection(conn.clone(), mem_options())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    refusal(&e),
                    migrate::WrongSchemaVersion::Newer {
                        database: crate::SchemaVersion(24),
                        binary: crate::SchemaVersion(23),
                    }
                ),
                "{e:?}"
            );
            raw.run(Stmt::new(
                "DELETE schema_migration:24; UPDATE schema_migration:1 SET name = '0001_other'",
            ))
            .await
            .unwrap();
            let e = SurrealStore::from_connection(conn.clone(), mem_options())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    refusal(&e),
                    migrate::WrongSchemaVersion::Records(
                        migrate::MigrateError::NameMismatch { .. }
                    )
                ),
                "{e:?}"
            );
            raw.run(Stmt::new(
                "UPDATE schema_migration:1 SET name = '0001_init'",
            ))
            .await
            .unwrap();
            SurrealStore::from_connection(conn, mem_options())
                .await
                .unwrap();
        });
    }

    /// The clock guard reports its lag to the newest stamp after the clock, not the first
    /// (ADR 0004), and pages past `SHOW CHANGES`' 1000 change sets to find it.
    #[test]
    fn the_clock_guard_reports_the_lag_to_the_newest_stamp() {
        run(|| async {
            let store = mem_store().await;
            let before = Timestamp::now();
            tokio::time::sleep(Duration::from_millis(5)).await;
            // 1,100 commits, one per statement, the last some 50 ms after the first.
            let create = "CREATE event SET actor = 'admin', machine = 'musterd', \
                          verb = 'expired', at = time::now();";
            let first: String = create.repeat(1_099);
            let raw = raw(&store);
            raw.run_text(&first).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            raw.run_text(create).await.unwrap();
            let mut res = raw
                .run(Stmt::new(
                    "SHOW CHANGES FOR TABLE event SINCE 0 LIMIT 1000; \
                     SHOW CHANGES FOR TABLE event SINCE 0 LIMIT 1000",
                ))
                .await
                .unwrap();
            let rows: Vec<ChangeRow> = res.take(0).unwrap();
            let all = rows.len();
            assert_eq!(all, 1000, "more change sets than one page holds");
            let found = newest_stamp_at_or_after(
                &raw,
                before,
                Deadline::starting_now(muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT),
                CLOCK_PAGING,
            )
            .await
            .unwrap();
            assert!(found.complete);
            let stamp = found.stamp.unwrap();
            // The newest is the last create's, past the first page and 50 ms after the rest.
            let first_page_newest = rows
                .iter()
                .map(|r| Versionstamp::from_raw(r.versionstamp))
                .max()
                .unwrap();
            assert!(stamp > first_page_newest, "{stamp:?} {first_page_newest:?}");
            let gap = i128::from(stamp.unix_millis()) - i128::from(first_page_newest.unix_millis());
            assert!(gap >= 40, "the last commit's stamp: {gap} ms later");
            let ClockCheck::Behind { by } = check_clock(before, Some(stamp)) else {
                panic!("behind");
            };
            assert!(by.as_millis() >= 50, "{by:?}");
        });
    }

    /// A lag too long to page through is still `Behind`, with the lag a stated lower bound:
    /// the read stops at its page cap, reports `complete` as false, and its stamp is one the
    /// clock is behind but not the newest (ADR 0004; S1b's audit: at about 170,000 change sets
    /// the unbounded read ran past the 2 s bound and failed `open` as unavailable instead).
    #[test]
    fn a_lag_too_long_to_page_is_reported_as_a_lower_bound() {
        run(|| async {
            let store = mem_store().await;
            let before = Timestamp::now();
            tokio::time::sleep(Duration::from_millis(5)).await;
            // 2,100 commits in `event`, and `task` has none. The pages grow twofold from one
            // change set to 512, 1,023 in ten pages, and the rest ask for 1,000 each, these
            // being small: twelve pages.
            let create = "CREATE event SET actor = 'admin', machine = 'musterd', \
                          verb = 'expired', at = time::now();";
            let raw = raw(&store);
            raw.run_text(&create.repeat(2_099)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            raw.run_text(create).await.unwrap();
            let deadline =
                || Deadline::starting_now(muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT);

            let pages = |max_pages| Paging {
                page: STAMP_PAGE,
                max_pages,
            };
            let all = newest_stamp_at_or_after(&raw, before, deadline(), pages(12))
                .await
                .unwrap();
            assert!(all.complete, "twelve pages reach the end");
            let capped = newest_stamp_at_or_after(&raw, before, deadline(), pages(11))
                .await
                .unwrap();
            assert!(!capped.complete, "eleven pages stop short");
            let (all, capped) = (all.stamp.unwrap(), capped.stamp.unwrap());
            assert!(capped < all, "{capped:?} is short of {all:?}");
            // Either way the verdict is behind, and the capped lag is the shorter.
            let behind = |stamp| match check_clock(before, Some(stamp)) {
                ClockCheck::Behind { by } => by,
                other => panic!("{other:?}"),
            };
            assert!(behind(capped) > jiff::SignedDuration::ZERO);
            assert!(behind(capped) < behind(all));
            // An empty feed past the clock is complete, and the production cap is no lower
            // than the 1,000-per-page the lower bound is stated in.
            let none = newest_stamp_at_or_after(&raw, Timestamp::MAX, deadline(), pages(1))
                .await
                .unwrap();
            assert_eq!(
                none,
                NewestStamp {
                    stamp: None,
                    complete: true,
                    pages: 2
                }
            );
        });
    }

    /// The guard's pages are as long as fit the feed's budget, an eighth of
    /// [`ConnectOptions::max_reply`], at the size of the largest change set the last page
    /// held: `SHOW CHANGES` returns change sets whole, and a page of 1,000 commits of large
    /// tasks was a reply past the SDK's limit, which failed `open` (GitHub #459). Twelve
    /// commits of 20 KB each, with a budget of 64 KiB, take several pages of `event`.
    #[test]
    fn the_clock_guard_pages_by_the_size_of_the_change_sets() {
        run(|| async {
            let mut options = mem_options();
            options.max_reply = 512 << 10;
            let store = migrated(options).await;
            let before = Timestamp::now();
            tokio::time::sleep(Duration::from_millis(5)).await;
            let create = "CREATE event SET actor = 'admin', machine = 'musterd', \
                          verb = 'expired', at = time::now(), \
                          after = { text: string::repeat('m', 20000) };";
            let raw = raw(&store);
            raw.run_text(&create.repeat(12)).await.unwrap();
            let found = newest_stamp_at_or_after(
                &raw,
                before,
                Deadline::starting_now(muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT),
                CLOCK_PAGING,
            )
            .await
            .unwrap();
            assert!(found.complete && found.stamp.is_some(), "{found:?}");
            // One page of `task`, and more than one of `event`: one change set, then as many
            // of 20 KB as fit 64 KiB.
            assert!(found.pages >= 5, "{found:?}");
        });
    }

    /// The guard's own cap: its read stops after [`MAX_STAMP_PAGES`] pages of a table, still
    /// `Behind` and saying its lag is a lower bound, and one page more reaches the end. Pages
    /// of one change set stand in for the production 1,000, which would take 32,001 commits.
    /// The cap keeps the read inside the transaction's bound at S1b's measured 11 ms a page.
    #[test]
    fn the_clock_guard_stops_at_its_page_cap() {
        assert_eq!(CLOCK_PAGING.page, STAMP_PAGE);
        let per_page = Duration::from_millis(11);
        assert!(per_page * CLOCK_PAGING.max_pages * 2 < TRANSACTION_TIMEOUT / 2);
        run(|| async {
            let store = mem_store().await;
            let before = Timestamp::now();
            tokio::time::sleep(Duration::from_millis(5)).await;
            let create = "CREATE event SET actor = 'admin', machine = 'musterd', \
                          verb = 'expired', at = time::now();";
            let raw = raw(&store);
            let past_the_cap = usize::try_from(MAX_STAMP_PAGES + 1).unwrap();
            raw.run_text(&create.repeat(past_the_cap)).await.unwrap();
            let deadline =
                || Deadline::starting_now(muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT);
            let small = |max_pages| Paging {
                page: NonZeroU32::MIN,
                max_pages,
            };

            let capped = newest_stamp_at_or_after(&raw, before, deadline(), small(MAX_STAMP_PAGES))
                .await
                .unwrap();
            // `task` has no change set after `before`: one page. `event` stops at the cap.
            assert_eq!(capped.pages, 1 + MAX_STAMP_PAGES, "{capped:?}");
            assert!(!capped.complete);
            let more =
                newest_stamp_at_or_after(&raw, before, deadline(), small(MAX_STAMP_PAGES + 2))
                    .await
                    .unwrap();
            assert!(more.complete, "{more:?}");
            assert!(more.stamp > capped.stamp);

            let reading = read_clock_at(&raw, before, 7, deadline(), small(MAX_STAMP_PAGES))
                .await
                .unwrap();
            assert!(reading.lag_is_lower_bound, "{reading:?}");
            assert_eq!(reading.stamp, capped.stamp);
            assert!(
                matches!(reading.check, ClockCheck::Behind { .. }),
                "{reading:?}"
            );
            let reading = read_clock_at(&raw, before, 7, deadline(), small(MAX_STAMP_PAGES + 2))
                .await
                .unwrap();
            assert!(!reading.lag_is_lower_bound, "{reading:?}");
            // With the clock past the feed there's no stamp, so nothing to bound.
            let ahead = read_clock_at(&raw, Timestamp::now(), 7, deadline(), CLOCK_PAGING)
                .await
                .unwrap();
            assert!(!ahead.lag_is_lower_bound);
            assert_eq!(ahead.check, ClockCheck::Ahead);
        });
    }

    /// A transaction that outlasts the deadline is cancelled and ends in `Unavailable`, with
    /// [`TransactionTimedOut`] as its source, within the deadline and a margin; it isn't
    /// retried, and what it wrote isn't committed.
    #[test]
    fn a_transaction_past_its_deadline_is_cancelled() {
        run(|| async {
            let deadline = Duration::from_millis(200);
            let options = ConnectOptions {
                transaction_timeout: deadline,
                ..mem_options()
            };
            let store = migrated(options).await;
            assert_eq!(Store::transaction_timeout(&store), deadline);
            set_counter(&store, 0).await;
            let attempts = AtomicU32::new(0);
            let attempts = &attempts;
            let started = Instant::now();
            let e = store
                .write(|tx| async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    let result = async {
                        tx.run(Stmt::new("UPDATE counter:c SET n = 5")).await?;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        Ok(())
                    }
                    .await;
                    (tx, result)
                })
                .await
                .unwrap_err();
            let elapsed = started.elapsed();
            assert!(
                elapsed >= deadline && elapsed < deadline * 3,
                "gave up after {elapsed:?}"
            );
            assert_eq!(e.exit_code(), muster_core::ExitCode::Unreachable);
            let StoreError::Unavailable(source) = &e else {
                panic!("{e:?}");
            };
            assert_eq!(
                source.downcast_ref::<TransactionTimedOut>(),
                Some(&TransactionTimedOut { after: deadline })
            );
            assert_eq!(attempts.load(Ordering::SeqCst), 1, "not retried");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(counter_c(&store).await, 0, "the UPDATE was not committed");
            // The store goes on working.
            increment(&store, &AtomicU32::new(0), |_| false)
                .await
                .unwrap();
            assert_eq!(counter_c(&store).await, 1);
        });
    }

    /// The deadline against a server that stops answering mid-transaction (Q7): through T1's
    /// fault proxy, the transaction's first statement lands, then traffic stops, and its second
    /// statement reaches the proxy and goes no further. The call gives up by itself at
    /// its 2-second bound with `Unavailable`, and the transaction isn't committed, then or once
    /// traffic flows again.
    #[test]
    fn a_transaction_stalled_mid_way_ends_at_the_deadline_uncommitted() {
        use core::sync::atomic::AtomicU64;
        use muster_testkit::proxy::FaultProxy;
        run(|| async {
            let Some((server, _direct)) = server_store("1h", SessionPolicy::default()).await else {
                return;
            };
            let proxy = FaultProxy::start(server.addr()).await.unwrap();
            let mut options = as_user(&server, server.musterd().unwrap());
            options.endpoint = format!("ws://{}", proxy.address());
            options.transaction_timeout = TRANSACTION_TIMEOUT;
            let store = SurrealStore::open(options).await.unwrap();
            set_counter(&store, 0).await;
            let sent_before_second = AtomicU64::new(0);
            let (proxy, sent) = (&proxy, &sent_before_second);
            let started = Instant::now();
            // Bounded from outside too, so a store without its deadline fails here, not hangs.
            let call = store.write(|tx| async move {
                let result = async {
                    tx.run(Stmt::new("UPDATE counter:c SET n = 5")).await?;
                    proxy.drop_traffic();
                    sent.store(proxy.bytes_from_client(), Ordering::SeqCst);
                    tx.run(Stmt::new("UPDATE counter:c SET n = 6")).await?;
                    Ok(())
                }
                .await;
                (tx, result)
            });
            let e = timeout(Duration::from_secs(60), call)
                .await
                .expect("the store gave up by itself")
                .unwrap_err();
            let elapsed = started.elapsed();
            assert!(elapsed >= TRANSACTION_TIMEOUT, "gave up after {elapsed:?}");
            let StoreError::Unavailable(source) = &e else {
                panic!("{e:?}");
            };
            assert_eq!(
                source.downcast_ref::<TransactionTimedOut>(),
                Some(&TransactionTimedOut {
                    after: TRANSACTION_TIMEOUT
                })
            );
            // The fault was applied: the second statement reached the proxy, and was held.
            assert!(proxy.bytes_from_client() > sent.load(Ordering::SeqCst));
            let n = || async {
                server
                    .sql("SELECT VALUE n FROM ONLY counter:c")
                    .await
                    .unwrap()
            };
            assert_eq!(n().await, [serde_json::json!(0)], "nothing committed");
            // Traffic flows again: the held statement and the cancel arrive; still nothing.
            proxy.forward();
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(n().await, [serde_json::json!(0)], "nothing committed after");
            // And the store works on.
            increment(&store, &AtomicU32::new(0), |_| false)
                .await
                .unwrap();
            assert_eq!(n().await, [serde_json::json!(1)]);
        });
    }

    /// Changes the bound on a test store before its next call, keeping the same session.
    fn set_transaction_timeout(store: &mut SurrealStore, timeout: Duration) {
        Arc::get_mut(&mut store.shared)
            .expect("the test owns the store")
            .options
            .transaction_timeout = timeout;
    }

    /// A transaction that runs out of time is released on the server, not left open: each
    /// store transaction runs on a `clone()` of the session, an attached session of its own,
    /// and a WebSocket connection takes at most 256 of them (`SURREAL_WEBSOCKET_MAX_ATTACHED_SESSIONS`,
    /// review N11). 270 timed-out transactions in a row, each with a write in it (a call whose
    /// deadline passes in `begin` doesn't count), are more than that, so if a timed-out transaction kept its session (neither cancelled nor
    /// dropped) the next clone couldn't attach and the store would fail until its session was
    /// replaced; here the same session goes on working, and nothing was committed.
    #[test]
    fn timed_out_transactions_are_released_on_the_server() {
        run(|| async {
            let Some((server, mut store)) = server_store("1h", SessionPolicy::default()).await
            else {
                return;
            };
            set_counter(&store, 0).await;
            set_transaction_timeout(&mut store, Duration::from_millis(60));
            let wrote = AtomicU32::new(0);
            let wrote = &wrote;
            let mut calls = 0;
            while wrote.load(Ordering::SeqCst) < 270 {
                calls += 1;
                assert!(
                    calls < 2000,
                    "only {} of {calls} calls wrote",
                    wrote.load(Ordering::SeqCst)
                );
                let e = store
                    .write(|tx| async move {
                        let result = async {
                            tx.run(Stmt::new("UPDATE counter:c SET n = 5")).await?;
                            wrote.fetch_add(1, Ordering::SeqCst);
                            core::future::pending::<Result<(), Fail>>().await
                        }
                        .await;
                        (tx, result)
                    })
                    .await
                    .unwrap_err();
                let StoreError::Unavailable(source) = &e else {
                    panic!("call {calls}: {e:?}");
                };
                assert!(
                    source.downcast_ref::<TransactionTimedOut>().is_some(),
                    "call {calls}: {source:?}"
                );
            }
            set_transaction_timeout(
                &mut store,
                muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT,
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            increment(&store, &AtomicU32::new(0), |_| false)
                .await
                .unwrap();
            assert_eq!(store.generation(), 1, "on the same session");
            assert_eq!(
                server
                    .sql("SELECT VALUE n FROM ONLY counter:c")
                    .await
                    .unwrap(),
                [serde_json::json!(1)],
                "no timed-out write committed"
            );
        });
    }

    /// A store on `server` as `musterd` through a fault proxy of its own, with `policy` and
    /// `musterd`'s token lasting `token`.
    async fn proxied_store(
        token: &str,
        policy: SessionPolicy,
        transaction_timeout: Duration,
    ) -> Option<(
        ScratchServer,
        muster_testkit::proxy::FaultProxy,
        SurrealStore,
    )> {
        let (server, _direct) = server_store(token, policy).await?;
        let proxy = muster_testkit::proxy::FaultProxy::start(server.addr())
            .await
            .unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        options.session = policy;
        options.transaction_timeout = transaction_timeout;
        let store = SurrealStore::open(options).await.unwrap();
        Some((server, proxy, store))
    }

    /// Waits until the store's own session answers again after a cut: the SDK reconnects by
    /// itself, about a second later at most.
    async fn until_reconnected(store: &SurrealStore) {
        for _ in 0..100 {
            if raw(store).run_text("RETURN 1").await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the SDK never reconnected");
    }

    /// The SDK reconnects on its own after a cut (seen in S1b), replaying each session's
    /// `authenticate(token)` and `use`. What that does to the store (X1): the reconnected
    /// session is still `musterd`'s, with its token, never a guest and never more than the
    /// editor; and a transaction open across the cut is gone with the old connection, so its
    /// next statement fails, the call ends `Unavailable` and nothing it wrote is committed.
    #[test]
    fn a_reconnected_session_keeps_musterds_token_and_loses_its_transaction() {
        run(|| async {
            let Some((server, proxy, store)) =
                proxied_store("1h", SessionPolicy::default(), Duration::from_secs(15)).await
            else {
                return;
            };
            set_counter(&store, 0).await;
            let connections = proxy.connections();
            let (proxy, store_ref) = (&proxy, &store);
            let reached_second = AtomicU32::new(0);
            let reached_second = &reached_second;
            let e = store
                .write(|tx| async move {
                    let result = async {
                        tx.run(Stmt::new("UPDATE counter:c SET n = 5")).await?;
                        proxy.cut_all();
                        until_reconnected(store_ref).await;
                        reached_second.fetch_add(1, Ordering::SeqCst);
                        tx.run(Stmt::new("UPSERT counter:d SET n = 6")).await?;
                        Ok(())
                    }
                    .await;
                    (tx, result)
                })
                .await
                .unwrap_err();
            assert_eq!(reached_second.load(Ordering::SeqCst), 1, "{e:?}");
            assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
            assert!(proxy.cuts() >= 1 && proxy.connections() > connections);
            let rows = server.sql("SELECT id, n FROM counter").await.unwrap();
            assert_eq!(
                rows,
                [serde_json::json!([{"id": "counter:c", "n": 0}])],
                "neither statement committed"
            );

            // The reconnected session is the editor's: it reads what only a signed-in user can
            // (every table is PERMISSIONS NONE, and guests can't query at all), and it still
            // can't define a user, as root or an owner could.
            let conn = raw(&store);
            let mut res = conn
                .run(Stmt::new(
                    "SELECT VALUE name FROM schema_migration ORDER BY id",
                ))
                .await
                .unwrap();
            let names: Vec<String> = res.take(0).unwrap();
            assert_eq!(
                names,
                [
                    "0001_init",
                    "0002_task_status_first",
                    "0003_event_archive",
                    "0004_notices",
                    "0005_agents",
                    "0006_agy",
                    "0007_machines",
                    "0008_task_status_order",
                    "0009_stopwords",
                    "0010_search_long_text",
                    "0011_background_change",
                    "0012_procedures",
                    "0013_task_serves",
                    "0014_search_index_cap",
                    "0015_notice_detail",
                    "0016_claim_lease",
                    "0017_background_by_time",
                    "0018_task_created_by",
                    "0019_agent_orchestrator",
                    "0020_roadmap",
                    "0021_event_archive_later",
                    "0022_note_source",
                    "0023_outside_withheld"
                ]
            );
            let denied = conn
                .run_text("DEFINE USER intruder ON DATABASE PASSWORD 'x' ROLES OWNER")
                .await;
            assert!(
                denied.is_err(),
                "the reconnected session is more than the editor"
            );
            // It is the SDK's reconnect, not a new store session, and store calls work on it.
            assert_eq!(store.generation(), 1);
            increment(&store, &AtomicU32::new(0), |_| false)
                .await
                .unwrap();
            assert_eq!(counter_c(&store).await, 1);
        });
    }

    /// A reconnect after the token expired replays an expired token, which the server refuses,
    /// so the SDK fails that session for good (its error is `Internal`, not an auth expiry, so
    /// the expired-token path can't see it). The store's own replacement, due before the token
    /// expires when the session policy matches the user's `DURATION FOR TOKEN` (review N20),
    /// still opens a new session, and the next call goes through.
    #[test]
    fn after_a_reconnect_with_an_expired_token_the_store_replaces_its_session() {
        run(|| async {
            let policy = SessionPolicy {
                token_lifetime: Duration::from_secs(3),
                renew_before: Duration::from_secs(1),
            };
            let Some((_server, proxy, store)) = proxied_store(
                "3s",
                policy,
                muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT,
            )
            .await
            else {
                return;
            };
            set_counter(&store, 0).await;
            tokio::time::sleep(Duration::from_millis(3500)).await;
            proxy.cut_all();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            increment(&store, &AtomicU32::new(0), |_| false)
                .await
                .unwrap();
            assert_eq!(store.generation(), 2);
            assert_eq!(counter_c(&store).await, 1);
        });
    }

    /// The deadline bounds the whole call, conflict retries included, not each attempt: every
    /// attempt conflicts and takes 20 ms, well inside the 50 ms bound on its own, but the call
    /// is cut at 50 ms, in its third attempt. Bounded per attempt, all four would run and the
    /// call would end `Busy`.
    #[test]
    fn the_deadline_bounds_the_retries_too() {
        run(|| async {
            let deadline = Duration::from_millis(50);
            let options = ConnectOptions {
                transaction_timeout: deadline,
                retry: RetryPolicy {
                    retries: 3,
                    base: Duration::from_micros(200),
                    ..RetryPolicy::default()
                },
                ..mem_options()
            };
            let store = migrated(options).await;
            set_counter(&store, 0).await;
            let outside = raw(&store);
            let attempts = AtomicU32::new(0);
            let (outside, attempts) = (&outside, &attempts);
            let e = store
                .write(|tx| async move {
                    let result = async {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        tx.run(Stmt::new("UPDATE counter:c SET n += 1")).await?;
                        // Another session's commit on the same record: this attempt conflicts.
                        outside
                            .run(Stmt::new("UPDATE counter:c SET n += 100"))
                            .await?;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        Ok(())
                    }
                    .await;
                    (tx, result)
                })
                .await
                .unwrap_err();
            let StoreError::Unavailable(source) = &e else {
                panic!("not cut by the deadline: {e:?}");
            };
            assert!(
                source.downcast_ref::<TransactionTimedOut>().is_some(),
                "{source:?}"
            );
            // Fewer than the four a per-attempt bound would run (on a loaded machine the first
            // attempt alone can outrun the bound).
            let attempts = attempts.load(Ordering::SeqCst);
            assert!((1..4).contains(&attempts), "{attempts} attempts");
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
    fn a_session_is_replaced_before_its_token_expires() {
        run(|| async {
            let policy = SessionPolicy {
                token_lifetime: Duration::from_secs(2),
                renew_before: Duration::from_secs(1),
            };
            let Some((_server, store)) = server_store("2s", policy).await else {
                return;
            };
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
    fn a_session_is_replaced_while_its_token_is_still_good() {
        run(|| async {
            let policy = SessionPolicy {
                token_lifetime: Duration::from_secs(6),
                renew_before: Duration::from_secs(5),
            };
            let Some((_server, store)) = server_store("6s", policy).await else {
                return;
            };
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

    /// Either clock makes a session due: the wall clock after a sleep, the monotonic one
    /// after the wall clock was set back.
    #[test]
    fn a_session_is_due_on_whichever_clock_gets_there_first() {
        let hour = Duration::from_hours(1);
        let ahead = RenewAt::starting_now(hour);
        assert!(!ahead.is_due());
        let slept = RenewAt {
            wall: SystemTime::now() - Duration::from_secs(1),
            ..ahead
        };
        assert!(slept.is_due());
        let set_back = RenewAt {
            monotonic: Instant::now(),
            ..ahead
        };
        assert!(set_back.is_due());
        assert!(RenewAt::starting_now(Duration::ZERO).is_due());
    }

    /// [`run`] on one thread, the only runtime whose clock [`suspend`] can stop.
    pub(crate) fn run_on_one_thread<F, Fut>(f: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()>,
    {
        std::thread::Builder::new()
            .stack_size(crate::test_runtime::STACK)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("a test runtime")
                    .block_on(f());
            })
            .expect("a test thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    }

    /// The machine sleeps for `slept`: wall time passes, and the monotonic clock, which
    /// tokio's paused one stands for, doesn't move. Nothing is awaited while it is paused,
    /// or tokio would move it on by itself.
    fn suspend(slept: Duration) {
        tokio::time::pause();
        std::thread::sleep(slept);
        tokio::time::resume();
    }

    /// A sleep longer than the token's life, which the monotonic clock doesn't count: the
    /// first write after the wake already runs on a new session, with no attempt on the dead
    /// token. Timed on the monotonic clock alone, it was refused once and retried.
    #[test]
    fn a_write_after_a_sleep_never_meets_an_expired_token() {
        use crate::telemetry::{StoreEvent, with_observer};
        run_on_one_thread(|| async {
            let policy = SessionPolicy {
                token_lifetime: Duration::from_secs(4),
                renew_before: Duration::from_secs(1),
            };
            let Some((_server, store)) = server_store("4s", policy).await else {
                return;
            };
            set_counter(&store, 0).await;
            suspend(Duration::from_secs(6));
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let events = Arc::clone(&seen);
            let observer = Arc::new(move |event| {
                if let StoreEvent::WriteAttempt { conflicted, first } = event {
                    events.lock().unwrap().push((first, conflicted));
                }
            });
            let attempts = AtomicU32::new(0);
            with_observer(observer, increment(&store, &attempts, |_| false))
                .await
                .unwrap();
            assert_eq!(store.generation(), 2);
            assert_eq!(
                *seen.lock().unwrap(),
                [(true, false)],
                "no attempt on the expired token"
            );
            // The new session is due from its own sign-in: one replacement per wake.
            increment(&store, &attempts, |_| false).await.unwrap();
            assert_eq!(store.generation(), 2, "replaced again at once");
        });
    }

    /// The export's case: a sleep leaves the token less time than the read will take, though
    /// by the monotonic clock the session is new. A long read is never retried once it has
    /// begun, so it must begin on a new session, whose token outlives it.
    #[test]
    fn a_long_read_after_a_sleep_keeps_a_live_token() {
        run_on_one_thread(|| async {
            let policy = SessionPolicy {
                token_lifetime: Duration::from_secs(10),
                renew_before: Duration::from_secs(6),
            };
            let Some((_server, store)) = server_store("10s", policy).await else {
                return;
            };
            set_counter(&store, 0).await;
            suspend(Duration::from_secs(5));
            // The old token has under 5 s left, and the read takes 6.
            store
                .read_snapshot(Duration::from_secs(20), |tx, bound| async move {
                    tokio::time::sleep(Duration::from_secs(6)).await;
                    let result = tx
                        .within(bound, async {
                            tx.run(Stmt::new("SELECT * FROM counter:c")).await.map(drop)
                        })
                        .await;
                    (tx, result)
                })
                .await
                .unwrap();
            assert_eq!(store.generation(), 2);
        });
    }

    /// With the token lasting 2 s but the store expecting an hour, a transaction finds the
    /// token expired, by kind; the store opens a new connection and retries it, once.
    #[test]
    fn an_expired_token_opens_a_new_session_and_retries() {
        run(|| async {
            let Some((_server, store)) = server_store("2s", SessionPolicy::default()).await else {
                return;
            };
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

    /// What `musterd admin define-users` sends (`crates/musterd/src/admin/define_users.rs`),
    /// for `server`'s three users, with `musterd`'s password `musterd_password` and the
    /// others' as they are: every user defined again with `OVERWRITE`.
    fn define_users_again(server: &ScratchServer, musterd_password: &str) -> String {
        format!(
            "DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; \
             DEFINE DATABASE IF NOT EXISTS main STRICT; USE DB main; \
             DEFINE USER OVERWRITE musterd ON DATABASE PASSWORD '{musterd_password}' \
             ROLES EDITOR {USER_DURATIONS}; \
             DEFINE USER OVERWRITE muster_admin ON DATABASE PASSWORD '{}' \
             ROLES OWNER {USER_DURATIONS}; \
             DEFINE USER OVERWRITE muster_backup ON DATABASE PASSWORD '{}' \
             ROLES VIEWER {USER_DURATIONS};",
            server.muster_admin().unwrap().password,
            server.muster_backup().unwrap().password,
        )
    }

    /// `musterd admin define-users` run while the store is open, as `install-pc.sh` did on
    /// the PC (issue #131): it defines every user again with the same password, which
    /// replaces the key their tokens are signed with, so the server refuses the token each
    /// transaction's session replays before its `begin`. The store signs in again and retries
    /// the call, once: a write, applied once, whose refused attempt ran nothing, then a read
    /// and the clock guard on the new session. Before the fix, every call was `Unavailable`
    /// until `musterd` restarted.
    #[test]
    fn a_user_defined_again_signs_in_again_and_retries() {
        run(|| async {
            let Some((server, store)) = server_store("1h", SessionPolicy::default()).await else {
                return;
            };
            set_counter(&store, 0).await;
            let password = server.musterd().unwrap().password.clone();
            server
                .sql(&define_users_again(&server, &password))
                .await
                .unwrap();
            let attempts = AtomicU32::new(0);
            let seen = increment(&store, &attempts, |_| false).await.unwrap();
            assert_eq!(seen, 0);
            assert_eq!(store.generation(), 2, "signed in again");
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                1,
                "the refused attempt ran nothing"
            );
            assert_eq!(counter_c(&store).await, 1, "written once");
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
            assert_eq!(n, Some(1));
            assert_eq!(store.check_clock().await.unwrap().generation, 2);
            // Again: a read is retried the same way, and so is the clock guard.
            server
                .sql(&define_users_again(&server, &password))
                .await
                .unwrap();
            assert_eq!(store.check_clock().await.unwrap().generation, 3);
            server
                .sql(&define_users_again(&server, &password))
                .await
                .unwrap();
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
            assert_eq!(n, Some(1));
            assert_eq!(store.generation(), 4);
        });
    }

    /// A user defined again with another password: the new sign-in is refused, so the call is
    /// `Unavailable`, its source [`SignInRejected`], with nothing written, and the store
    /// keeps its session. It signs in once per call, and doesn't loop.
    #[test]
    fn a_user_defined_again_with_another_password_is_unavailable() {
        run(|| async {
            let Some((server, store)) = server_store("1h", SessionPolicy::default()).await else {
                return;
            };
            set_counter(&store, 0).await;
            server
                .sql(&define_users_again(&server, "another-password"))
                .await
                .unwrap();
            let attempts = AtomicU32::new(0);
            for _ in 0..2 {
                let e = increment(&store, &attempts, |_| false).await.unwrap_err();
                assert!(SignInRejected::of(&e).is_some(), "{e:?}");
            }
            assert_eq!(attempts.load(Ordering::SeqCst), 0, "nothing ran");
            assert_eq!(store.generation(), 1);
            // With the password back as the store has it, the next call signs in again.
            let password = server.musterd().unwrap().password.clone();
            server
                .sql(&define_users_again(&server, &password))
                .await
                .unwrap();
            increment(&store, &attempts, |_| false).await.unwrap();
            assert_eq!(store.generation(), 2);
            assert_eq!(counter_c(&store).await, 1);
        });
    }

    /// Only a `begin` refused with `InvalidAuth` is [`Fail::SignedOut`]: the same refusal
    /// from a later request, which may come after a write, stays a database error, and any
    /// other error at `begin` stays [`Fail::Db`].
    #[test]
    fn only_a_refused_begin_signs_in_again() {
        let invalid = || {
            sdk_error(ErrorDetails::NotAllowed(Some(NotAllowedError::Auth(
                AuthError::InvalidAuth,
            ))))
        };
        assert!(matches!(Fail::at_begin(invalid()), Fail::SignedOut(_)));
        assert_eq!(classify(&invalid()), ErrorKind::Other);
        for details in [
            ErrorDetails::NotAllowed(Some(NotAllowedError::Auth(AuthError::InvalidPass))),
            ErrorDetails::NotAllowed(Some(NotAllowedError::Auth(AuthError::TokenExpired))),
            ErrorDetails::Query(Some(QueryError::TransactionConflict)),
            ErrorDetails::Internal,
        ] {
            assert!(
                matches!(Fail::at_begin(sdk_error(details.clone())), Fail::Db(_)),
                "{details:?}"
            );
        }
    }

    /// Many calls signed out at once, as every call in flight is after `define-users`: each
    /// is refused at `begin` on the old session and ran nothing, each is retried once on a
    /// new session, and each write is applied once. The new sign-in is held until all of them
    /// have been refused, so the race is shown to have happened. (That they share one new
    /// sign-in is `replace`'s generation check, which this test can't see: every replacement
    /// of session 1 is numbered 2.)
    #[test]
    fn calls_signed_out_together_are_each_retried_once() {
        use crate::telemetry::{StoreEvent, with_observer};
        const CALLS: u32 = 16;
        run(|| async {
            let Some((server, store)) = server_store("1h", SessionPolicy::default()).await else {
                return;
            };
            let password = server.musterd().unwrap().password.clone();
            server
                .sql(&define_users_again(&server, &password))
                .await
                .unwrap();
            let firsts = Arc::new(AtomicU32::new(0));
            let retries = Arc::new(AtomicU32::new(0));
            let observer: Arc<dyn Fn(StoreEvent) + Send + Sync> = {
                let (firsts, retries) = (Arc::clone(&firsts), Arc::clone(&retries));
                Arc::new(move |event| {
                    if let StoreEvent::WriteAttempt { first, .. } = event {
                        let n = if first { &firsts } else { &retries };
                        n.fetch_add(1, Ordering::SeqCst);
                    }
                })
            };
            let bodies = Arc::new(AtomicU32::new(0));
            let signing_in = store.shared.reconnecting.lock().await;
            let mut calls = tokio::task::JoinSet::new();
            for _ in 0..CALLS {
                let (store, bodies) = (store.clone(), Arc::clone(&bodies));
                let write = async move {
                    store
                        .write(|tx| {
                            let bodies = Arc::clone(&bodies);
                            async move {
                                bodies.fetch_add(1, Ordering::SeqCst);
                                let result = tx
                                    .run(Stmt::new("CREATE counter SET n = 1"))
                                    .await
                                    .map(drop);
                                (tx, result)
                            }
                        })
                        .await
                };
                calls.spawn(with_observer(Arc::clone(&observer), write));
            }
            // Every first attempt is refused, and waits for the new sign-in.
            let until = Instant::now() + Duration::from_secs(10);
            while firsts.load(Ordering::SeqCst) < CALLS {
                assert!(Instant::now() < until, "the first attempts didn't all end");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(
                bodies.load(Ordering::SeqCst),
                0,
                "a refused attempt ran nothing"
            );
            drop(signing_in);
            for result in calls.join_all().await {
                result.unwrap();
            }
            assert_eq!(store.generation(), 2, "a new session");
            assert_eq!(retries.load(Ordering::SeqCst), CALLS);
            assert_eq!(bodies.load(Ordering::SeqCst), CALLS);
            let written = counter(
                &raw(&store),
                "SELECT VALUE count() FROM ONLY counter GROUP ALL",
            )
            .await;
            assert_eq!(written, i64::from(CALLS), "each write applied once");
        });
    }

    /// The retry on a new session is the same write, so it isn't another first attempt
    /// (`muster doctor` divides conflicts by writes, docs/operations.md).
    #[test]
    fn a_write_retried_on_a_new_session_is_observed_as_one_write() {
        use crate::telemetry::{StoreEvent, with_observer};
        run(|| async {
            let Some((_server, store)) = server_store("2s", SessionPolicy::default()).await else {
                return;
            };
            set_counter(&store, 0).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let events = Arc::clone(&seen);
            let observer = Arc::new(move |event| {
                if let StoreEvent::WriteAttempt { conflicted, first } = event {
                    events.lock().unwrap().push((first, conflicted));
                }
            });
            let attempts = AtomicU32::new(0);
            with_observer(observer, increment(&store, &attempts, |_| false))
                .await
                .unwrap();
            // The expired token's attempt, then the retry on the new session.
            assert_eq!(store.generation(), 2);
            assert_eq!(*seen.lock().unwrap(), [(true, false), (false, false)]);
        });
    }

    #[test]
    fn the_clock_guard_reads_on_the_server() {
        run(|| async {
            let Some((_server, store)) = server_store("1h", SessionPolicy::default()).await else {
                return;
            };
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
            let stamp = newest_stamp_at_or_after(
                &raw(&store),
                before,
                Deadline::starting_now(muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT),
                CLOCK_PAGING,
            )
            .await
            .unwrap()
            .stamp
            .expect("the event's commit");
            assert!(matches!(
                check_clock(before, Some(stamp)),
                ClockCheck::Behind { .. }
            ));
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert_eq!(store.check_clock().await.unwrap().check, ClockCheck::Ahead);
        });
    }

    /// [`Tx::run`] refuses a query with a schema statement. Every claim that a text is a
    /// statement is checked against the database: the same text, sent past the check, changes
    /// the definitions.
    mod schema_statements {
        use core::cell::Cell;
        use std::collections::BTreeSet;

        use muster_core::{ExitCode, Priority, TaskKind, Title};
        use proptest::strategy::ValueTree;
        use proptest::strategy::{BoxedStrategy, Just};
        use proptest::test_runner::TestRunner;

        use super::*;
        use crate::{StoredResponse, schema};

        /// A statement of each form, as its verb, its target and the rest, in an order a
        /// database takes them: defined, altered, removed.
        const FORMS: [(&str, &str, &str); 40] = [
            ("DEFINE", "NAMESPACE", "spare"),
            ("DEFINE", "NS", "spare_ns"),
            ("DEFINE", "DATABASE", "spare"),
            ("DEFINE", "DB", "spare_db"),
            ("DEFINE", "TABLE", "t SCHEMAFULL"),
            ("DEFINE", "TB", "spare_tb"),
            ("DEFINE", "FIELD", "f ON t TYPE string"),
            ("DEFINE", "INDEX", "i ON t FIELDS f"),
            ("DEFINE", "EVENT", "e ON t WHEN true THEN {}"),
            ("DEFINE", "ANALYZER", "a TOKENIZERS blank"),
            ("DEFINE", "FUNCTION", "fn::spare() { RETURN 1 }"),
            ("DEFINE", "PARAM", "$spare VALUE 1"),
            ("DEFINE", "USER", "u ON DATABASE PASSWORD 'x' ROLES VIEWER"),
            ("DEFINE", "ACCESS", "ac ON DATABASE TYPE BEARER FOR USER"),
            ("DEFINE", "SEQUENCE", "s"),
            ("DEFINE", "CONFIG", "GRAPHQL AUTO"),
            ("DEFINE", "API", "'/spare' FOR get THEN { RETURN 1 }"),
            ("ALTER", "SYSTEM", "QUERY_TIMEOUT 1m"),
            ("ALTER", "TABLE", "t SCHEMALESS"),
            ("ALTER", "TB", "t SCHEMAFULL"),
            ("ALTER", "FIELD", "f ON t TYPE any"),
            ("ALTER", "INDEX", "i ON t PREPARE REMOVE"),
            ("ALTER", "SEQUENCE", "s TIMEOUT 1s"),
            ("REMOVE", "EVENT", "e ON t"),
            ("REMOVE", "INDEX", "i ON t"),
            ("REMOVE", "FIELD", "f ON t"),
            ("REMOVE", "TB", "spare_tb"),
            ("REMOVE", "TABLE", "t"),
            ("REMOVE", "ANALYZER", "a"),
            ("REMOVE", "FUNCTION", "fn::spare"),
            ("REMOVE", "PARAM", "$spare"),
            ("REMOVE", "USER", "u ON DATABASE"),
            ("REMOVE", "ACCESS", "ac ON DATABASE"),
            ("REMOVE", "SEQUENCE", "s"),
            ("REMOVE", "CONFIG", "GRAPHQL"),
            ("REMOVE", "API", "'/spare'"),
            ("REMOVE", "DB", "spare_db"),
            ("REMOVE", "DATABASE", "spare"),
            ("REMOVE", "NS", "spare_ns"),
            ("REMOVE", "NAMESPACE", "spare"),
        ];

        /// Places a statement can stand, `«»`, other than a query's start: SurrealDB runs it
        /// in each.
        const PLACES: [&str; 32] = [
            "«»",
            "RETURN 1; «»",
            "RETURN 1;«»;",
            "{ «» }",
            "{«»}",
            "(«»)",
            "RETURN «»",
            "RETURN («»)",
            "LET $x = «»",
            "IF true THEN «» END",
            "IF false THEN 1 ELSE «» END",
            "IF true { «» }",
            "FOR $i IN [1] { «» }",
            "RETURN [«»]",
            "RETURN { k: «» }",
            "RETURN array::len([«»])",
            "RETURN 1 + array::len([«»])",
            "SELECT VALUE («») FROM [1]",
            "/* a note */ «»",
            "-- a note\n«»",
            "// a note\n«»",
            "# a note\n«»",
            "RETURN 'a \\' quote'; «»",
            "RETURN \"a \\\" quote\"; «»",
            "RETURN 'a backslash \\\\'; «»",
            // A regex literal holding a quote, and a division: the check reads these two
            // queries with nothing skipped.
            "RETURN /'/; «»; RETURN 'x'",
            "RETURN 4 / 2; «»",
            // A record id read from a string, whose key is run.
            "RETURN r\"a:[(«»)]\"",
            "RETURN r'a:[(«»)]'",
            "RETURN r\"a:{ k: («») }\"",
            // 4.0.1 drops the letter after a negative record key's digits, and a block's
            // first statement needs no `;`.
            "{ LET $a = a:-1x«» }",
            "RETURN `a`; «»",
        ];

        /// Statements spelled other ways: any case, any whitespace or comments between the
        /// verb and its target, and escapes inside a record string.
        const SPELLINGS: [&str; 11] = [
            "define table «»",
            "DeFiNe TaBlE «»",
            "DEFINE\nTABLE «»",
            "DEFINE\t\r\u{b}\u{c}\u{a0}TABLE «»",
            "DEFINE/* TABLE x */TABLE «»",
            "DEFINE/**//**/TABLE «»",
            "DEFINE -- a\n TABLE «»",
            "DEFINE # a\r still a note\n TABLE «»",
            "DEFINE // a\n /* b\n */ TABLE «»",
            "RETURN r\"a:[(\\u0044EFINE TABLE «»)]\"",
            "RETURN 4 / 2; RETURN r'a:[(\\u{44}EFINE TABLE «»)]'",
        ];

        /// A query built at run time, which the source check can't read.
        fn built(sql: String) -> Stmt {
            Stmt {
                sql: Cow::Owned(sql),
                vars: Vec::new(),
            }
        }

        fn refused(e: &Fail) -> bool {
            matches!(
                e,
                Fail::Store(StoreError::Invariant(InvariantViolation::SchemaStatement))
            )
        }

        /// Sends `sql` on `tx` without the check [`Tx::run`] makes: the control.
        async fn send_unchecked(tx: &Tx, sql: &str) -> surrealdb::Result<()> {
            let slot = tx.slot.lock().await;
            let inner = slot.as_ref().expect("an open transaction");
            inner.query(sql.to_owned()).await?.check().map(drop)
        }

        /// The database's definitions, and its tables' own: what a schema statement changes.
        async fn definitions(conn: &Connection) -> serde_json::Value {
            let mut res = conn
                .run(Stmt::new(
                    "INFO FOR DB; INFO FOR TABLE task; INFO FOR TABLE event",
                ))
                .await
                .unwrap();
            let all: Vec<serde_json::Value> = (0..3)
                .map(|i| res.take::<Value>(i).unwrap().into_json_value())
                .collect();
            all.into()
        }

        async fn tables(conn: &Connection) -> BTreeSet<String> {
            definitions(conn).await[0]["tables"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect()
        }

        /// A bare database, for the controls: `task` and `event` exist, with no schema.
        async fn bare() -> Connection {
            let conn = Connection::open(&mem_options()).await.unwrap();
            raw_conn(&conn)
                .run_text("DEFINE TABLE task; DEFINE TABLE event;")
                .await
                .unwrap();
            conn
        }

        #[test]
        fn each_form_is_a_statement_the_database_runs() {
            run(|| async {
                let conn = bare().await;
                for (verb, target, rest) in FORMS {
                    let sql = format!("{verb} {target} {rest}");
                    assert_eq!(schema_statement(&sql), Some((verb, target)), "{sql}");
                    raw_conn(&conn)
                        .run_text(&sql)
                        .await
                        .unwrap_or_else(|e| panic!("{sql}: {e}"));
                }
            });
        }

        /// Every verb before every target the parser takes, those the forms above leave out
        /// included.
        #[test]
        fn every_verb_is_found_before_every_target() {
            for verb in SCHEMA_VERBS {
                for target in SCHEMA_TARGETS {
                    let sql = format!("{} {} x", verb.to_lowercase(), target.to_lowercase());
                    assert_eq!(schema_statement(&sql), Some((verb, target)), "{sql}");
                }
            }
        }

        /// Each form, built with `format!`, is refused in a write transaction that then
        /// commits, and the definitions are as they were: nothing was sent.
        async fn each_form_is_refused_unsent(store: &SurrealStore) {
            let before = definitions(&raw(store)).await;
            store
                .write(|tx| async move {
                    let result = async {
                        let forms = FORMS
                            .iter()
                            .map(|(verb, target, rest)| format!("{verb} {target} {rest}"));
                        // And on the migrated tables, where a statement that ran would show.
                        let on_ours = [
                            format!("REMOVE TABLE {}", "task"),
                            format!("REMOVE EVENT append_only ON {}", "event"),
                            format!("DEFINE TABLE {} SCHEMALESS", "intruder"),
                        ];
                        for sql in forms.chain(on_ours) {
                            let e = tx.run(built(sql.clone())).await.expect_err(&sql);
                            assert!(refused(&e), "{sql}: {e:?}");
                        }
                        Ok(())
                    }
                    .await;
                    (tx, result)
                })
                .await
                .unwrap();
            assert_eq!(definitions(&raw(store)).await, before);

            // The control: the same session's transaction, sent past the check, defines a
            // table, so what was refused would have taken effect.
            store
                .write(|tx| async move {
                    let result = send_unchecked(&tx, "DEFINE TABLE intruder SCHEMALESS")
                        .await
                        .map_err(Fail::Db);
                    (tx, result)
                })
                .await
                .unwrap();
            assert!(tables(&raw(store)).await.contains("intruder"));
        }

        /// A refusal ends the call as it is: exit 9, one attempt, and the transaction's
        /// earlier writes cancelled; a read is refused too.
        async fn a_refusal_ends_the_call(store: &SurrealStore) {
            set_counter(store, 0).await;
            let attempts = AtomicU32::new(0);
            let attempts_ref = &attempts;
            let e = store
                .write(|tx| async move {
                    let result = async {
                        attempts_ref.fetch_add(1, Ordering::SeqCst);
                        tx.run(Stmt::new("UPDATE counter:c SET n = 7")).await?;
                        tx.run(built(format!("RETURN 1; REMOVE TABLE {}", "task")))
                            .await?;
                        Ok(())
                    }
                    .await;
                    (tx, result)
                })
                .await
                .unwrap_err();
            assert!(
                matches!(
                    e,
                    StoreError::Invariant(InvariantViolation::SchemaStatement)
                ),
                "{e:?}"
            );
            assert_eq!(e.exit_code(), ExitCode::Internal);
            assert_eq!(e.to_string(), "a store query holds a schema statement");
            assert_eq!(attempts.load(Ordering::SeqCst), 1);
            assert_eq!(counter_c(store).await, 0);
            assert!(tables(&raw(store)).await.contains("task"));

            let e = store
                .read(|tx| async move {
                    let result = tx
                        .run(built(format!("ALTER TABLE {} SCHEMALESS", "task")))
                        .await
                        .map(drop);
                    (tx, result)
                })
                .await
                .unwrap_err();
            assert!(matches!(e, StoreError::Invariant(_)), "{e:?}");
        }

        #[test]
        fn each_form_is_refused_unsent_on_mem() {
            run(|| async {
                let store = mem_store().await;
                a_refusal_ends_the_call(&store).await;
                each_form_is_refused_unsent(&store).await;
            });
        }

        #[test]
        fn each_form_is_refused_unsent_on_the_server_as_musterd() {
            run(|| async {
                let Some((_server, store)) = server_store("1h", SessionPolicy::default()).await
                else {
                    return;
                };
                a_refusal_ends_the_call(&store).await;
                // `musterd` is the editor, which the database lets define a table: the
                // control does.
                each_form_is_refused_unsent(&store).await;
            });
        }

        /// Wherever a statement can stand, however it is spelled: the database runs it, and
        /// [`Tx::run`] refuses it.
        async fn a_statement_is_refused_wherever_it_stands(store: &SurrealStore) {
            let outside = raw(store);
            let cases = PLACES
                .iter()
                .map(|place| place.replace("«»", "DEFINE TABLE «»"))
                .chain(SPELLINGS.iter().map(|&s| s.to_owned()));
            for (i, case) in cases.enumerate() {
                let probe = format!("probe_{i}");
                let sql = case.replace("«»", &probe);
                assert!(!tables(&outside).await.contains(&probe), "{sql:?}");
                outside
                    .run_text(&sql)
                    .await
                    .unwrap_or_else(|e| panic!("{sql:?}: {e}"));
                assert!(
                    tables(&outside).await.contains(&probe),
                    "the database didn't run {sql:?}"
                );
                outside
                    .run_text(&format!("REMOVE TABLE {probe}"))
                    .await
                    .unwrap();
                let sent = sql.clone();
                let e = store
                    .write(|tx| {
                        let sql = sent.clone();
                        async move {
                            let result = tx.run(built(sql)).await.map(drop);
                            (tx, result)
                        }
                    })
                    .await
                    .expect_err(&sql);
                assert!(
                    matches!(
                        e,
                        StoreError::Invariant(InvariantViolation::SchemaStatement)
                    ),
                    "{sql:?}: {e:?}"
                );
                assert!(!tables(&outside).await.contains(&probe), "{sql:?}");
            }
        }

        #[test]
        fn a_statement_is_refused_wherever_it_stands_on_mem() {
            run(|| async { a_statement_is_refused_wherever_it_stands(&mem_store().await).await });
        }

        #[test]
        fn a_statement_is_refused_wherever_it_stands_on_the_server() {
            run(|| async {
                let Some((_server, store)) = server_store("1h", SessionPolicy::default()).await
                else {
                    return;
                };
                a_statement_is_refused_wherever_it_stands(&store).await;
            });
        }

        /// More that the check reads past a plain lexing: a record string inside another, and a
        /// script, which a test database doesn't run.
        #[test]
        fn a_statement_behind_a_nested_record_string_or_a_script_is_found() {
            for sql in [
                r#"RETURN r"a:[(DEFINE\nTABLE x)]""#,
                r#"RETURN r"a:[(r'b:[(DEFINE TABLE x)]')]""#,
                // In a script, `--` and `#` are no comments, so the rest of the line is read.
                "RETURN function() { let i = 1; i--; return i; }; DEFINE TABLE x",
                "RETURN FUNCTION /* a */ () { class A { #n } return 1; }; DEFINE TABLE x",
            ] {
                assert_eq!(schema_statement(sql), Some(("DEFINE", "TABLE")), "{sql}");
            }
        }

        /// What the check can't read, a statement the database would build from a value while
        /// it runs the query, is refused by the server as production starts it: `eval::surql`
        /// isn't allowed, scripting is denied, and a string cast to a record is read as a value,
        /// whose key runs nothing. If a flag or an upgrade changes that, this fails.
        #[test]
        fn what_the_check_leaves_to_the_server_the_server_refuses() {
            run(|| async {
                let Some((_server, store)) = server_store("1h", SessionPolicy::default()).await
                else {
                    return;
                };
                let outside = raw(&store);
                for (i, form) in [
                    "RETURN eval::surql('DEF' + 'INE TABLE «»')",
                    "LET $q = 'DEF' + 'INE TABLE «»'; RETURN eval::surql($q)",
                    "RETURN function() { return surrealdb.query('DEF' + 'INE TABLE «»'); }",
                    "RETURN <record>'a:[(DEF' + 'INE TABLE «»)]'",
                    "RETURN type::record('a:[(DEF' + 'INE TABLE «»)]')",
                    "RETURN ('a:[(DEF' + 'INE TABLE «»)]').to_record()",
                ]
                .into_iter()
                .enumerate()
                {
                    let probe = format!("probe_{i}");
                    let sql = form.replace("«»", &probe);
                    assert_eq!(schema_statement(&sql), None, "{sql}");
                    let e = outside.run_text(&sql).await.expect_err(&sql);
                    assert!(!tables(&outside).await.contains(&probe), "{sql}: {e}");
                }
                // The control: the same session defines a table when the statement is written.
                outside
                    .run_text("DEFINE TABLE probe_control")
                    .await
                    .unwrap();
                assert!(tables(&outside).await.contains("probe_control"));
            });
        }

        /// Words that make no statement: in strings, comments, escaped names and parameters,
        /// and as names. Each runs through [`Tx::run`], and defines nothing.
        const WORDS: [&str; 23] = [
            "RETURN 'REMOVE TABLE task'",
            "RETURN \"define field x on y\"",
            "RETURN 'a \\'; REMOVE TABLE task; \\''",
            "RETURN \"a \\\"; ALTER TABLE task; \\\"\"",
            "RETURN 'a line\nDEFINE TABLE x'",
            "RETURN '/* ' + 'REMOVE TABLE task' + ' */'",
            "RETURN '-- '; RETURN 'DEFINE TABLE x'",
            "RETURN s'REMOVE TABLE task'",
            "RETURN r\"task:`REMOVE TABLE task`\"",
            "SELECT * FROM task WHERE title = 'ALTER TABLE task' -- DEFINE TABLE x",
            "/* REMOVE TABLE task */ RETURN 1",
            "RETURN 1 # DEFINE TABLE x",
            "RETURN 1 // DEFINE TABLE x\n",
            "RETURN { remove: 1, define: 2, alter: 3 }",
            "RETURN { `DEFINE TABLE x`: 1 }",
            "RETURN { ⟨REMOVE TABLE task⟩: 1 }",
            "RETURN [$remove, $define, $alter]",
            "LET $remove = 1; RETURN $remove",
            "SELECT title AS remove, title AS table FROM task",
            "UPDATE counter:words SET remove = 1, define = 2, table = 3",
            "RETURN 'defined tables'; RETURN 'removes the index'",
            "RETURN ['DEFINE', 'TABLE', 'remove', 'event']",
            "RETURN count(['REMOVE TABLE task'])",
        ];

        /// A parameter is never a keyword, whatever its name and whatever follows it. No query
        /// the database takes puts a target right after one, so the check alone reads these.
        #[test]
        fn a_parameter_named_like_a_verb_is_a_parameter() {
            for sql in [
                "$remove table",
                "$DEFINE field",
                "RETURN $alter /* a */ index",
            ] {
                assert_eq!(schema_statement(sql), None, "{sql}");
            }
        }

        #[test]
        fn words_that_make_no_statement_are_accepted() {
            run(|| async {
                let store = mem_store().await;
                let before = definitions(&raw(&store)).await;
                for sql in WORDS {
                    store
                        .write(|tx| async move {
                            let result = tx.run(built(sql.to_owned())).await.map(drop);
                            (tx, result)
                        })
                        .await
                        .unwrap_or_else(|e| panic!("{sql:?}: {e:?}"));
                }
                assert_eq!(definitions(&raw(&store)).await["tables"], before["tables"]);
            });
        }

        /// A task whose text holds the words goes in and comes back as written: its text is
        /// bound, never part of a query's.
        async fn a_task_about_schema_statements_is_accepted(store: &SurrealStore) {
            raw(store)
                .run(Stmt::new("CREATE project:uwb SET name = 'uwb'"))
                .await
                .unwrap();
            let text = "'; REMOVE TABLE task; DEFINE TABLE x; ALTER TABLE task -- /* `";
            let new = NewTask {
                project: "uwb".parse().unwrap(),
                title: Title::new("remove the define").unwrap(),
                body: text.to_owned(),
                kind: TaskKind::Task,
                priority: Priority::DEFAULT,
                labels: ["remove table".to_owned()].into(),
                acceptance: vec![text.to_owned()],
                files: vec!["define/alter/remove.rs".to_owned()],
                blocks: Vec::new(),
                parent: None,
            };
            let context = ctx("mac:w-1", "k-1", 1, Timestamp::now());
            let respond = |_: &Task| StoredResponse {
                status: 201,
                content_type: "application/json".into(),
                body: text.into(),
            };
            let written = store.create_task(&context, new, &respond).await.unwrap();
            let Written::Fresh(created) = written else {
                panic!("a first write: {written:?}");
            };
            let read = store.task(&created.id).await.unwrap();
            assert_eq!(read, created);
            assert_eq!(read.title.as_str(), "remove the define");
            assert_eq!(read.body, text);
            assert_eq!(read.acceptance, [text.to_owned()]);
        }

        #[test]
        fn a_task_about_schema_statements_is_accepted_on_mem() {
            run(|| async { a_task_about_schema_statements_is_accepted(&mem_store().await).await });
        }

        #[test]
        fn a_task_about_schema_statements_is_accepted_on_the_server() {
            run(|| async {
                let Some((_server, store)) = server_store("1h", SessionPolicy::default()).await
                else {
                    return;
                };
                a_task_about_schema_statements_is_accepted(&store).await;
            });
        }

        /// The migrations are schema statements, which [`Tx::run`] would refuse; their own
        /// path applies them as `muster_admin`, and the database then holds what this binary
        /// expects.
        #[test]
        fn the_migrations_still_apply_by_their_own_path_on_the_server() {
            run(|| async {
                for migration in schema::MIGRATIONS {
                    for request in migration.requests() {
                        assert!(schema_statement(request).is_some(), "{}", migration.name());
                    }
                }
                let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
                    return;
                };
                let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
                    .await
                    .unwrap();
                let report = migrate::migrate(&admin).await.unwrap();
                assert_eq!(report.applied.len(), schema::MIGRATIONS.len());
                assert_eq!(report.after, schema::latest());
                let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
                    .await
                    .unwrap();
                assert_eq!(store.schema_drift().await.unwrap(), []);
            });
        }

        /// Text with whatever might end a literal or a comment early, and the words.
        fn tricky_text() -> BoxedStrategy<String> {
            let piece = prop_oneof![
                Just("DEFINE TABLE x".to_owned()),
                Just("REMOVE TABLE task".to_owned()),
                Just("ALTER".to_owned()),
                proptest::sample::select(vec![
                    "'", "\"", "`", "⟨", "⟩", "\\", "/*", "*/", "--", "//", "#", "/", ";", "\n",
                    "\r", " ", "(", ")", "{", "}", "$", "r", "é", "\u{a0}", "\u{2028}",
                ])
                .prop_map(str::to_owned),
                "[ -~]{0,4}",
            ];
            proptest::collection::vec(piece, 0..10)
                .prop_map(|pieces| pieces.concat())
                .boxed()
        }

        /// A literal for `text`, quoted with `quote`.
        fn quoted(text: &str, quote: char) -> String {
            let escaped = text
                .replace('\\', "\\\\")
                .replace(quote, &format!("\\{quote}"));
            format!("{quote}{escaped}{quote}")
        }

        /// A comment holding `text`, in each of the four forms.
        fn comment(text: &str, form: u8) -> String {
            let line = text.replace('\n', " ");
            match form % 4 {
                0 => format!("/*{}*/", text.replace("*/", "* /")),
                1 => format!("--{line}\n"),
                2 => format!("//{line}\n"),
                _ => format!("#{line}\n"),
            }
        }

        /// Whitespace or a comment: what may stand between a verb and its target.
        fn trivia() -> BoxedStrategy<String> {
            prop_oneof![
                proptest::sample::select(vec![" ", "\n", "\t", "\r", "\u{b}", "\u{c}", "\u{a0}",])
                    .prop_map(str::to_owned),
                (tricky_text(), any::<u8>()).prop_map(|(text, form)| {
                    // A space first, or `DEFINE` and a `-- note` could read as one token.
                    format!(" {}", comment(&text, form))
                }),
            ]
            .boxed()
        }

        /// A statement with `case`'s letters swapped to the other case.
        fn cased(word: &str, case: u32) -> String {
            word.chars()
                .enumerate()
                .map(|(i, c)| {
                    if case & (1 << (i % 32)) == 0 {
                        c.to_ascii_uppercase()
                    } else {
                        c.to_ascii_lowercase()
                    }
                })
                .collect()
        }

        proptest! {
            #![proptest_config(Config {
                cases: 512,
                rng_seed: RngSeed::Fixed(0x1d_0001),
                ..Config::default()
            })]

            /// Whatever a literal, a comment or an escaped name holds, it is no statement.
            #[test]
            fn text_inside_a_literal_a_comment_or_a_name_is_accepted(
                text in tricky_text(),
                form in any::<u8>(),
            ) {
                for sql in [
                    format!("RETURN {}", quoted(&text, '\'')),
                    format!("RETURN {}", quoted(&text, '"')),
                    format!("{} RETURN 1", comment(&text, form)),
                    format!("RETURN {{ {}: 1 }}", quoted(&text, '`')),
                ] {
                    prop_assert_eq!(schema_statement(&sql), None, "{:?}", sql);
                }
            }

            /// A statement is found whatever literals and comments come before it, whatever
            /// is between its words, and in any case.
            #[test]
            fn a_statement_is_found_after_anything(
                before in proptest::collection::vec((tricky_text(), any::<u8>()), 0..3),
                between in proptest::collection::vec(trivia(), 1..3),
                verb in proptest::sample::select(SCHEMA_VERBS.to_vec()),
                target in proptest::sample::select(SCHEMA_TARGETS.to_vec()),
                case in any::<(u32, u32)>(),
            ) {
                let mut sql: String = before
                    .into_iter()
                    .map(|(text, form)| match form % 3 {
                        0 => format!("RETURN {}; ", quoted(&text, '\'')),
                        1 => format!("RETURN {}; ", quoted(&text, '"')),
                        _ => comment(&text, form / 3),
                    })
                    .collect();
                sql.push_str(&cased(verb, case.0));
                sql.push_str(&between.concat());
                sql.push_str(&cased(target, case.1));
                sql.push_str(" x");
                prop_assert_eq!(schema_statement(&sql), Some((verb, target)), "{:?}", sql);
            }
        }

        /// The property against the database's own reading: queries of a statement among
        /// openers and closers of every literal and comment, balanced and not. Whenever the
        /// database runs the statement, the check has found it.
        #[test]
        fn whatever_the_database_runs_the_check_finds() {
            const STATEMENT: &str = "DEFINE PARAM OVERWRITE $probe VALUE 1";
            let piece = prop_oneof![
                4 => Just(STATEMENT),
                8 => proptest::sample::select(vec![
                    ";", " ", "\n", "\r", "RETURN ", "1", "x", "(", ")", "{", "}", "[", "]",
                    "IF true THEN ", " END", "LET $x = ", "= ", ", ", ": ", "a:", "-", ".",
                ]),
                6 => proptest::sample::select(vec![
                    "'", "\"", "`", "⟨", "⟩", "\\", "/*", "*/", "--", "//", "#", "/", "r", "$",
                    "|", "<", ">", "\u{a0}", "function",
                ]),
                6 => proptest::sample::select(vec![
                    "'/*'", "\"--\"", "'\\''", "\"\\\\\"", "`'`", "⟨\"⟩", "/'/", "/\"/",
                    "/\\//", "-- '\n", "# \"\n", "/* ' */", "r\"a:1\"", "r'a:[(", ")]'",
                    "a:-1x", "RETURN 4 / 2;", "function() { return '}'; }", "|$v| ",
                ]),
            ];
            let query = proptest::collection::vec(piece, 1..9).prop_map(|p| p.concat());
            run(move || async move {
                let conn = Connection::open(&mem_options()).await.unwrap();
                let conn = raw_conn(&conn);
                let mut runner = TestRunner::new(Config {
                    rng_seed: RngSeed::Fixed(0x1d_0002),
                    ..Config::default()
                });
                let ran = Cell::new(0_u32);
                let mut hard = 0;
                for _ in 0..6000 {
                    let sql = query.new_tree(&mut runner).unwrap().current();
                    // A query that doesn't parse, or fails, may still have run a part.
                    drop(conn.run_text(&sql).await);
                    let mut res = conn.run(Stmt::new("INFO FOR DB")).await.unwrap();
                    let info: Value = res.take(0).unwrap();
                    if info.into_json_value()["params"].get("probe").is_none() {
                        continue;
                    }
                    ran.set(ran.get() + 1);
                    if sql.contains(['\'', '"', '`', '/', '#']) {
                        hard += 1;
                    }
                    assert!(schema_statement(&sql).is_some(), "ran unfound: {sql:?}");
                    conn.run_text("REMOVE PARAM $probe").await.unwrap();
                }
                // The database ran the statement often enough for this to mean something, and
                // often beside a quote, a comment or a slash.
                assert!(
                    ran.get() > 150 && hard > 30,
                    "ran {}, hard {hard}",
                    ran.get()
                );
            });
        }
    }
}
