#![doc = include_str!("../README.md")]

// The modules of every store task are declared here, so S2 to S6 fill their own files and
// never edit this one or `surreal.rs` (docs/roadmap.md, "One owner per crate root").
mod claim;
mod feed;
mod lifecycle;
mod meta;
pub mod migrate;
mod read;
mod request;
pub mod schema;
mod surreal;
mod write;

// The integration tests' support, shared with the unit tests.
#[cfg(test)]
#[path = "../tests/support/runtime.rs"]
mod test_runtime;
#[cfg(test)]
#[path = "../tests/support/server.rs"]
mod test_server;

pub use surreal::{
    ClockReading, ConnectOptions, Connection, Credentials, Password, RetryPolicy, SERVER_MACHINE,
    SessionPolicy, SurrealStore,
};

use core::future::Future;
use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, AgentKind, BlockedOn, ClaimEpoch, ClaimMode, ClaimToken, Credential, ExitCode,
    HistoryEntry, HolderRefusal, IdempotencyKey, InvariantViolation, LeaseLost, Link, NotReady,
    Note, NoteKind, Outcome, Priority, Project, ProjectKey, RenewMode, Repeat, RepoMatch,
    RuleViolation, SearchField, SearchText, Status, Subscription, Task, TaskId, TaskKind, Title,
    Versionstamp,
};
use serde::{Deserialize, Serialize};

/// A store result.
pub type StoreResult<T> = Result<T, StoreError>;

/// A SHA-256 over a write request's method, path, agent and body, stored with its
/// idempotency key so the same key reused for a different request is refused
/// (docs/concurrency.md, "Retries and timeouts"). The record's id is
/// `request:[agent, key]`, so two agents, or two machines, never share one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestHash(pub [u8; 32]);

/// Who is writing, when, and how the write is made safe to retry. One per request.
#[derive(Debug, Clone)]
pub struct WriteContext {
    /// The agent making the request; its machine matches the request's token.
    pub agent: AgentId,
    /// The client's idempotency key.
    pub idempotency: IdempotencyKey,
    /// The hash of the request's method, path, agent and body.
    pub request_hash: RequestHash,
    /// `musterd`'s clock when the request arrived.
    pub now: Timestamp,
}

/// An HTTP response as first sent: what a repeated idempotency key gets back
/// byte for byte, as the IETF draft describes. Stored in the `request` record in
/// the same transaction as the write, so no crash can separate them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredResponse {
    /// The HTTP status.
    pub status: u16,
    /// The `Content-Type`.
    pub content_type: String,
    /// The body.
    pub body: Vec<u8>,
}

/// Turns a write's result into the response `musterd` will send, so the store can
/// keep it with the write. Called inside the transaction, once, after the write's
/// decision; it must not fail or do I/O.
pub type Respond<'a, T> = &'a (dyn Fn(&T) -> StoredResponse + Send + Sync);

/// A write's result: done now, or done before under the same key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum Written<T> {
    /// The write ran now, and this is its result; its response was stored.
    Fresh(T),
    /// The key was used before by this agent with the same request: nothing was
    /// written, and this is the response sent the first time.
    Replayed(StoredResponse),
}

/// What `ready` lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyQuery {
    /// One project, or all.
    pub project: Option<ProjectKey>,
    /// Only tasks with all of these labels.
    pub labels: BTreeSet<String>,
    /// At most this many, by priority, then age.
    pub limit: NonZeroU32,
}

/// What `list` lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskFilter {
    /// One project, or all.
    pub project: Option<ProjectKey>,
    /// Any of these statuses; empty means all.
    pub statuses: BTreeSet<Status>,
    /// Only tasks with all of these labels.
    pub labels: BTreeSet<String>,
    /// Only tasks claimed by this agent.
    pub claimed_by: Option<AgentId>,
}

/// A task to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    /// Its project.
    pub project: ProjectKey,
    /// Its title.
    pub title: Title,
    /// Its brief.
    pub body: String,
    /// Its kind.
    pub kind: TaskKind,
    /// Its priority.
    pub priority: Priority,
    /// Its labels.
    pub labels: BTreeSet<String>,
    /// Its acceptance criteria.
    pub acceptance: Vec<String>,
    /// File hints.
    pub files: Vec<String>,
    /// Tasks the new task blocks.
    pub blocks: Vec<TaskId>,
    /// Its parent epic.
    pub parent: Option<TaskId>,
}

/// Field changes to a task; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPatch {
    /// A new title.
    pub title: Option<Title>,
    /// A new brief.
    pub body: Option<String>,
    /// A new priority.
    pub priority: Option<Priority>,
    /// Labels to add.
    pub add_labels: BTreeSet<String>,
    /// Labels to remove.
    pub remove_labels: BTreeSet<String>,
    /// New acceptance criteria.
    pub acceptance: Option<Vec<String>>,
    /// New file hints.
    pub files: Option<Vec<String>>,
}

/// Whether an edit respects another agent's claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EditGuard {
    /// Refuse while another agent holds the task.
    RespectClaim,
    /// Edit anyway (`muster edit --force`).
    Force,
}

/// Which task a claim is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimTarget {
    /// This task.
    Task(TaskId),
    /// The top ready task, moving on past ones lost to a race (docs/concurrency.md,
    /// claim step 4). Epics are never handed out.
    NextReady(ReadyQuery),
}

/// A claim request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRequest {
    /// The task, or how to pick one.
    pub target: ClaimTarget,
    /// The lease length asked for.
    pub lease: SignedDuration,
}

/// A granted claim. The token goes back to the claimer and nowhere else: no other
/// response, and no event, carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct ClaimGranted {
    /// The task claimed.
    pub task: TaskId,
    /// The holder's secret.
    pub token: ClaimToken,
    /// The claim's epoch.
    pub epoch: ClaimEpoch,
    /// When the lease runs out unless renewed.
    pub lease_until: Timestamp,
    /// Whether the claim took over an expired lease.
    pub mode: ClaimMode,
    /// Whether this was a repeat by the holder, renewing and returning its claim.
    pub repeat: Repeat,
}

/// A renewed lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct Renewed {
    /// The new end of the lease.
    pub lease_until: Timestamp,
    /// Whether the lease was extended or an expired claim revived.
    pub mode: RenewMode,
}

/// A close request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseRequest {
    /// The task.
    pub task: TaskId,
    /// The holder's token, `--force`, or nothing for an unclaimed task.
    pub credential: Credential,
    /// How it ends.
    pub outcome: Outcome,
    /// The closing report.
    pub report: Option<String>,
}

/// A block request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockRequest {
    /// The task.
    pub task: TaskId,
    /// The holder's token, `--force`, or nothing for an unclaimed task.
    pub credential: Credential,
    /// What it waits on.
    pub on: BlockedOn,
    /// Why.
    pub reason: String,
}

/// A claim ended as expired, by the reaper ([`Store::expire_leases`]) or by
/// `musterd admin expire-all` ([`Store::expire_all`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredLease {
    /// The task, now open again.
    pub task: TaskId,
    /// Who held it.
    pub holder: AgentId,
}

/// One task that `search` found, and where it matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// The task. A task found through several of its notes is one hit.
    pub task: TaskId,
    /// Where it matched: its title, its body, its notes, or several. Never empty.
    pub matched: BTreeSet<SearchField>,
}

/// One commit read from the change feed: its versionstamp and the events it wrote,
/// in the order it wrote them. `SHOW CHANGES ... LIMIT` counts these, one per commit.
///
/// A create appears in the feed as `update`, with no before-image, and a table's
/// first entry is its own `define_table`, which is never returned: what happened
/// comes from the `event` rows (ADR 0004).
#[derive(Debug, Clone, PartialEq)]
pub struct ChangeSet {
    /// The commit's versionstamp, the same in every table it wrote.
    pub versionstamp: Versionstamp,
    /// The events it recorded.
    pub entries: Vec<HistoryEntry>,
}

/// The schema version: the newest migration applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SchemaVersion(pub u32);

/// What `/readyz`, `muster status` and the version headers need from the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseStatus {
    /// SurrealDB's version.
    pub surrealdb_version: String,
    /// The schema version.
    pub schema_version: SchemaVersion,
}

/// What an agent reports about itself on each request (the `Muster-Agent-*`
/// headers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentReport<'a> {
    /// The agent.
    pub agent: &'a AgentId,
    /// What it is.
    pub kind: AgentKind,
    /// The model it runs, if it says.
    pub model: Option<&'a str>,
    /// Its `rex-agent` run, for a worker.
    pub run: Option<&'a str>,
}

/// What wasn't found.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Missing {
    /// A task.
    #[error("task {0}")]
    Task(TaskId),
    /// A project.
    #[error("project {0}")]
    Project(ProjectKey),
    /// An edge.
    #[error("{} {} {}", .0.from(), .0.kind(), .0.to())]
    Link(Link),
    /// A ready task, for a claim with no id.
    #[error("a ready task")]
    ReadyTask,
    /// A project mapped to the repository.
    #[error("a project for this repository")]
    RepoProject,
}

/// Why a store operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// Something doesn't exist.
    #[error("not found: {0}")]
    NotFound(Missing),
    /// The lifecycle doesn't allow the action.
    #[error(transparent)]
    Rule(#[from] RuleViolation),
    /// Another agent holds the task: a claim, or an edit, close or block without its
    /// token or `--force`.
    #[error("already claimed by {holder}")]
    AlreadyClaimed {
        /// The holder.
        holder: AgentId,
    },
    /// The caller's lease is gone.
    #[error("lease lost: {0}")]
    LeaseLost(LeaseLost),
    /// The task can't be claimed now.
    #[error("task isn't ready to claim: {0}")]
    NotReady(NotReady),
    /// Renewing and releasing need a claim token.
    #[error("a claim token is required")]
    TokenRequired,
    /// `--force` blocks or closes; it never renews or releases.
    #[error("--force can't do that")]
    ForceNotAllowed,
    /// A body gave both a claim token and `--force`.
    #[error("give a claim token or --force, not both")]
    TokenAndForce,
    /// Closing as `duplicate` needs a `duplicates` edge from the task.
    #[error("closing as duplicate needs a duplicates edge")]
    DuplicateWithoutEdge,
    /// Unlinking the `duplicates` edge of a task closed as `duplicate`.
    #[error("a closed duplicate keeps its duplicates edge")]
    DuplicateEdgeKept,
    /// A project with this key exists.
    #[error("project {0} exists")]
    ProjectExists(ProjectKey),
    /// The edge exists.
    #[error("the edge exists")]
    LinkExists,
    /// A task can't link to itself.
    #[error(transparent)]
    Link(#[from] muster_core::LinkError),
    /// The link would close a cycle.
    #[error("link would close a cycle")]
    Cycle,
    /// A task may have only one parent.
    #[error("task already has a parent")]
    SecondParent,
    /// A commit conflict outlasted the retries.
    #[error("busy: a conflicting write outlasted the retries")]
    Busy,
    /// The idempotency key was used before with a different request.
    #[error("idempotency key reused with a different request")]
    KeyReused,
    /// A record breaks an invariant; a bug, reported loudly.
    #[error(transparent)]
    Invariant(#[from] InvariantViolation),
    /// The database couldn't be reached or failed.
    #[error("database unavailable")]
    Unavailable(#[source] Box<dyn core::error::Error + Send + Sync>),
}

impl StoreError {
    /// The CLI exit code this error ends in (docs/cli-and-api.md).
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::NotFound(_) => ExitCode::NotFound,
            Self::AlreadyClaimed { .. } => ExitCode::AlreadyClaimed,
            Self::LeaseLost(_) => ExitCode::LeaseLost,
            Self::Busy => ExitCode::Busy,
            Self::Unavailable(_) => ExitCode::Unreachable,
            // A record that breaks an invariant, found as it is read or as readiness is
            // assessed: a bug in Muster (exit 9).
            Self::Invariant(_) | Self::NotReady(NotReady::Inconsistent) => ExitCode::Internal,
            Self::Rule(_)
            | Self::NotReady(_)
            | Self::TokenRequired
            | Self::ForceNotAllowed
            | Self::TokenAndForce
            | Self::DuplicateWithoutEdge
            | Self::DuplicateEdgeKept
            | Self::ProjectExists(_)
            | Self::LinkExists
            | Self::Link(_)
            | Self::Cycle
            | Self::SecondParent
            | Self::KeyReused => ExitCode::BadInput,
        }
    }
}

impl From<HolderRefusal> for StoreError {
    fn from(r: HolderRefusal) -> Self {
        match r {
            HolderRefusal::LeaseLost(why) => Self::LeaseLost(why),
            HolderRefusal::HeldBy { holder } => Self::AlreadyClaimed { holder },
            HolderRefusal::TokenRequired { .. } => Self::TokenRequired,
            HolderRefusal::ForceNotAllowed { .. } => Self::ForceNotAllowed,
            HolderRefusal::Rule(v) => Self::Rule(v),
            // `HolderRefusal` is non_exhaustive; a new refusal is a rule refusal
            // until it gets its own variant.
            _ => Self::Rule(RuleViolation::DoneNeedsClaim),
        }
    }
}

/// The store task that will implement an operation, for [`NotImplemented`]. Each names a
/// row of docs/roadmap.md's Phase 1 table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PendingTask {
    /// Reads.
    S2,
    /// Creates, edits and links.
    S3,
    /// Claims, renewals, releases and expiry.
    S4,
    /// Close, block, unblock, reopen, defer and notes.
    S5,
    /// Search, the change feed, projects, subscriptions and agents.
    S6,
}

impl core::fmt::Display for PendingTask {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::S2 => "S2",
            Self::S3 => "S3",
            Self::S4 => "S4",
            Self::S5 => "S5",
            Self::S6 => "S6",
        })
    }
}

/// A [`SurrealStore`] operation whose roadmap task hasn't landed yet. It reaches callers as
/// the source of [`StoreError::Unavailable`], the one variant that carries a cause without a
/// change to the trait's error type, so `musterd` answers it as a failure of the store, never
/// as a refusal of the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not implemented ({task}): {operation}")]
pub struct NotImplemented {
    /// The task that will implement it.
    pub task: PendingTask,
    /// The [`Store`] method, by name.
    pub operation: &'static str,
}

/// The error a stub returns until its task lands.
pub(crate) fn not_implemented(task: PendingTask, operation: &'static str) -> StoreError {
    StoreError::Unavailable(Box::new(NotImplemented { task, operation }))
}

/// Every read and write `musterd` makes. Each write is one transaction: it first
/// reads the `request:[agent, key]` record (a repeat with the same hash returns
/// [`Written::Replayed`]; a different hash is [`StoreError::KeyReused`]), then reads
/// the facts, asks `muster-core` for the decision, writes the records that make
/// conflicting writes conflict (docs/concurrency.md, "Write skew"), stores the
/// `request` record with the response `respond` gives, and appends the event, then
/// commits. Two concurrent requests with one key both write that record, so one
/// conflicts and its retry finds the stored response.
///
/// The store holds no lifecycle rule of its own. In particular it never works out a
/// task's `last_claim`: every decision that changes it carries the new value, and the
/// store writes it as given ([`muster_core::ClaimDecision::Take`],
/// [`muster_core::RenewDecision::Revive`], [`muster_core::HolderDecision`],
/// [`muster_core::ExpiryDecision::Expire`]). A write whose decision carries none, such
/// as a lease extended, leaves `last_claim` as it is.
///
/// # Rules for the SurrealDB implementation
///
/// From the Phase 0 spikes P0.1 and P0.5 (docs/concurrency.md, "How `muster-store`
/// talks to SurrealDB", and docs/data-model.md):
///
/// - **Conflicts are classified by kind:** `QueryError::TransactionConflict`, wherever
///   it appears, retries the whole transaction from `begin` to `commit` under the one
///   retry policy; a conflict that outlasts it is [`StoreError::Busy`]. No other error
///   is retried as a conflict.
/// - **Every statement is checked** (`.check()`), and any statement error cancels the
///   transaction: a client-side transaction doesn't abort on a failed statement, and
///   `commit()` would keep the rest.
/// - **Sessions are token sessions:** one password sign-in, a `clone()` of the token
///   session per transaction, and a new connection before the token's 1-hour expiry.
///   Expiry is detected by kind (`TokenExpired`, `SessionExpired`), never by text.
/// - **Protected names are never bound:** not `$token`, `$auth`, `$session` or
///   `$access`; the claim token binds as `$claim_token`.
/// - **Ids:** no task is ever deleted; tasks are written with `CREATE`, never `UPSERT`;
///   a task number is always an integer; the project counter's read, increment and
///   the `CREATE` go in one query, issuing the value before the increment.
/// - **Order is asked for:** every read that needs id order says `ORDER BY id`; a
///   range scan's order is not relied on.
/// - **Every event has its place:** a commit that records an event about a task
///   writes that task and bumps its `rev`, and stores the new revision in the event
///   as `task_rev`, with `task_seq` counting the commit's events about that task
///   from 0 ([`muster_core::HistoryPosition`]).
///
/// Implementations write these methods as `async fn` (docs/development/rust-style.md,
/// rule 15).
pub trait Store: Send + Sync {
    /// Tasks that can be claimed now, by priority, then age.
    fn ready(
        &self,
        query: &ReadyQuery,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<Task>>> + Send;
    /// One task.
    fn task(&self, id: &TaskId) -> impl Future<Output = StoreResult<Task>> + Send;
    /// Tasks matching a filter, in id order (`ORDER BY id`: project, then number).
    fn tasks(&self, filter: &TaskFilter) -> impl Future<Output = StoreResult<Vec<Task>>> + Send;
    /// Full-text search over titles, bodies and notes (`title @1@ $q OR body @2@ $q`
    /// on `task`, `body @1@ $q` on `note`), one hit per task. Hits are ranked by where
    /// they matched, the first of [`SearchHit::matched`] in [`SearchField`]'s order
    /// (title, then body, then notes only); within that, by the BM25 score
    /// (`search::score`) of that field, the best of its notes for a notes-only hit,
    /// highest first; then by task id (`ORDER BY id`).
    fn search(
        &self,
        project: Option<&ProjectKey>,
        text: &SearchText,
        limit: NonZeroU32,
    ) -> impl Future<Output = StoreResult<Vec<SearchHit>>> + Send;
    /// The edges around a task, to `depth` hops.
    fn links(
        &self,
        id: &TaskId,
        depth: NonZeroU32,
    ) -> impl Future<Output = StoreResult<Vec<Link>>> + Send;
    /// A task's notes, oldest first.
    fn notes(&self, id: &TaskId) -> impl Future<Output = StoreResult<Vec<Note>>> + Send;
    /// A task's events, in commit order: by the task's revision after each commit,
    /// then by their place in the commit (`ORDER BY task_rev, task_seq`, through the
    /// `event_task` index; [`muster_core::HistoryPosition`]).
    fn events(&self, id: &TaskId) -> impl Future<Output = StoreResult<Vec<HistoryEntry>>> + Send;

    /// Creates a task, numbering it from its project. Its `blocks` and `parent` edges
    /// follow the rules of [`Store::link`].
    fn create_task(
        &self,
        ctx: &WriteContext,
        task: NewTask,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Changes fields other than status.
    fn edit_task(
        &self,
        ctx: &WriteContext,
        id: &TaskId,
        patch: TaskPatch,
        guard: EditGuard,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Adds an edge; refuses cycles, second parents and existing edges. Bumps `rev` on
    /// both ends and `counter:graph`.
    fn link(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, Link>,
    ) -> impl Future<Output = StoreResult<Written<Link>>> + Send;
    /// Removes an edge, bumping `rev` on both ends and `counter:graph`; refuses the
    /// `duplicates` edge of a task closed as `duplicate`.
    fn unlink(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, ()>,
    ) -> impl Future<Output = StoreResult<Written<()>>> + Send;

    /// Claims a task (docs/concurrency.md, "How a claim stays atomic"), deciding with
    /// [`muster_core::decide_claim`] and writing the `last_claim` its decision
    /// carries: on a takeover, the claim taken over, as expired.
    fn claim(
        &self,
        ctx: &WriteContext,
        request: ClaimRequest,
        respond: Respond<'_, ClaimGranted>,
    ) -> impl Future<Output = StoreResult<Written<ClaimGranted>>> + Send;
    /// Extends a lease or revives an expired one ([`muster_core::decide_renewal`]). A
    /// revive writes a `revived` event and the `last_claim` its decision carries
    /// (none, since that record is the live claim again).
    fn renew(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        lease: SignedDuration,
        respond: Respond<'_, Renewed>,
    ) -> impl Future<Output = StoreResult<Written<Renewed>>> + Send;
    /// Gives a claimed task back, with an optional note
    /// ([`muster_core::decide_holder_action`]), writing the `last_claim` the decision
    /// carries: the claim, as released. Releasing a claim the reaper already ended
    /// succeeds and marks that `last_claim` released, so a renewal still in flight
    /// can't revive it; a token that matches no claim is "lease lost".
    fn release(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        note: Option<String>,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Closes a task ([`muster_core::decide_holder_action`]), writing the
    /// `last_claim` the decision carries: a claim it ends, or an expired last claim,
    /// becomes released. Bumps `rev` on each direct dependant.
    fn close(
        &self,
        ctx: &WriteContext,
        request: CloseRequest,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Blocks a task ([`muster_core::decide_holder_action`]), writing the
    /// `last_claim` the decision carries: a claim it ends, or an expired last claim,
    /// becomes released. Bumps `rev` on each direct dependant and child.
    fn block(
        &self,
        ctx: &WriteContext,
        request: BlockRequest,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Unblocks a task.
    fn unblock(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Reopens a closed task; `why` becomes a note. Bumps `rev` on each direct
    /// dependant and child.
    fn reopen(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        why: String,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Hides an open task from `ready` until `until`, or clears its deferral with
    /// `None`. Bumps `rev` on each direct child.
    fn defer(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        until: Option<Timestamp>,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Attaches a note, bumping the task's `rev`, as every write that records an
    /// event about a task does, so the `note_added` event has its own place in the
    /// task's history.
    fn add_note(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        kind: NoteKind,
        body: String,
        respond: Respond<'_, Note>,
    ) -> impl Future<Output = StoreResult<Written<Note>>> + Send;

    /// Releases every lease that ran out by `now` (the reaper), one transaction per
    /// task, so one conflict never undoes the whole pass. Each transaction reads the
    /// task again and decides with [`muster_core::decide_expiry`]: it writes the
    /// `last_claim` an expiry carries (the claim, as expired), and skips a task whose
    /// lease was renewed or ended since the pass looked.
    fn expire_leases(
        &self,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<ExpiredLease>>> + Send;
    /// Ends every claim, live leases included (`musterd admin expire-all`, after a
    /// restore: docs/backup-and-recovery.md, step 7), in **one transaction**. It reads
    /// every `in_progress` task and decides each with
    /// [`muster_core::decide_expire_all`]. For each task the decision ends, it writes
    /// what the reaper's expiry writes: `status` back to `open`, the claim removed, the
    /// `last_claim` the decision carries (the claim, as expired, so a holder still
    /// alive revives it by renewing), `claim_epoch` unchanged, a bumped `rev`, and an
    /// `expired` event naming the holder, at `now`, with
    /// [`muster_core::SystemActor::Admin`] as its actor (`updated_at` is the schema's
    /// `VALUE time::now()`, as for every write). A task the decision keeps is not
    /// written.
    ///
    /// All-or-nothing, unlike [`Store::expire_leases`]: its job is that no claim
    /// survives, so either every claim the snapshot held ends or none does, and a
    /// failure ([`StoreError::Busy`], [`StoreError::Unavailable`]) leaves every claim as
    /// it was, safe to run again. The reaper's reason for a transaction per task, making
    /// progress under live traffic every 30 seconds, doesn't apply: expire-all runs
    /// rarely, usually with `musterd` stopped (`--direct`), and writes only the tasks
    /// that hold a claim, one record and one event each, not the whole table. A
    /// conflict with a concurrent write to one of those tasks retries the whole
    /// transaction under the one retry policy. A claim its snapshot didn't see, made
    /// while it ran on a task that was not `in_progress`, or after it, is a new claim,
    /// and stays.
    ///
    /// Returns the claims it ended, in task id order (`ORDER BY id`); empty when nobody
    /// held a task.
    fn expire_all(
        &self,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<ExpiredLease>>> + Send;
    /// The change sets at or after `since` (`SHOW CHANGES ... SINCE` includes its
    /// start; [`Versionstamp::ZERO`] reads the whole feed), in versionstamp order, at
    /// most `limit` commits' worth (1000 at most).
    ///
    /// Stamp order is commit order, but visibility order isn't: SurrealDB takes a
    /// commit's stamp when the commit starts and shows its changes when it finishes,
    /// so a stamp below one already returned can appear later (docs/spikes/p0-4.md).
    /// The notifier therefore re-reads an overlap before the newest stamp it has seen
    /// and drops stamps it has delivered (ADR 0004). The same call is the startup
    /// clock guard's read: a change set at or after [`Versionstamp::at`]`(now)` means
    /// the clock is behind the feed ([`muster_core::check_clock`]).
    fn changes_since(
        &self,
        since: Versionstamp,
        limit: NonZeroU32,
    ) -> impl Future<Output = StoreResult<Vec<ChangeSet>>> + Send;
    /// Open tasks whose deferral, or whose parent's, ended in `(after, until]`: the
    /// notifier's "became ready" scan, since a deferral ending writes nothing.
    fn deferrals_ended(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<TaskId>>> + Send;

    /// SurrealDB's version and the schema version, from one read that must answer
    /// within 500 ms for `/readyz`.
    fn status(&self) -> impl Future<Output = StoreResult<DatabaseStatus>> + Send;

    /// Every project.
    fn projects(&self) -> impl Future<Output = StoreResult<Vec<Project>>> + Send;
    /// One project.
    fn project(&self, key: &ProjectKey) -> impl Future<Output = StoreResult<Project>> + Send;
    /// The project a repository maps to.
    fn project_for_repo(
        &self,
        repo: &RepoMatch,
    ) -> impl Future<Output = StoreResult<Project>> + Send;
    /// Creates a project.
    fn create_project(
        &self,
        ctx: &WriteContext,
        key: ProjectKey,
        name: String,
        respond: Respond<'_, Project>,
    ) -> impl Future<Output = StoreResult<Written<Project>>> + Send;
    /// Maps a repository to a project.
    fn map_repo(
        &self,
        ctx: &WriteContext,
        key: &ProjectKey,
        repo: RepoMatch,
        respond: Respond<'_, Project>,
    ) -> impl Future<Output = StoreResult<Written<Project>>> + Send;
    /// Adds or replaces the subscription for its address and project.
    fn subscribe(
        &self,
        ctx: &WriteContext,
        subscription: Subscription,
        respond: Respond<'_, Subscription>,
    ) -> impl Future<Output = StoreResult<Written<Subscription>>> + Send;
    /// Removes the subscription for an address and project.
    fn unsubscribe(
        &self,
        ctx: &WriteContext,
        address: &AgentId,
        project: Option<&ProjectKey>,
        respond: Respond<'_, ()>,
    ) -> impl Future<Output = StoreResult<Written<()>>> + Send;
    /// Every live subscription.
    fn subscriptions(
        &self,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<Subscription>>> + Send;
    /// Deletes `request` records written before `before` (24 hours ago); returns how
    /// many.
    fn purge_requests(&self, before: Timestamp) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Marks retired the agents unseen since `before` (30 days ago); their rows stay.
    fn retire_agents(
        &self,
        before: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<AgentId>>> + Send;
    /// Records an agent on its first request and refreshes `last_seen` at most every
    /// minute.
    fn touch_agent(
        &self,
        report: AgentReport<'_>,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<()>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_read_in_wire_spelling_not_rust_debug() {
        let id: TaskId = "uwb-17".parse().unwrap();
        assert_eq!(
            StoreError::NotFound(Missing::Task(id)).to_string(),
            "not found: task uwb-17"
        );
        assert_eq!(
            StoreError::LeaseLost(LeaseLost::ClaimedSince).to_string(),
            "lease lost: the task was claimed since"
        );
        assert_eq!(
            StoreError::NotReady(NotReady::WaitingOnBlockers { open: 2 }).to_string(),
            "task isn't ready to claim: waiting on 2 open blockers"
        );
        let link = Link::new(
            muster_core::LinkKind::ParentOf,
            "uwb-1".parse().unwrap(),
            "uwb-2".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(
            StoreError::NotFound(Missing::Link(link)).to_string(),
            "not found: uwb-1 parent_of uwb-2"
        );
    }

    #[test]
    fn holder_refusals_keep_their_exit_codes() {
        let holder: AgentId = "mac:w1".parse().unwrap();
        assert_eq!(
            StoreError::from(HolderRefusal::LeaseLost(LeaseLost::Released)).exit_code(),
            ExitCode::LeaseLost
        );
        assert_eq!(
            StoreError::from(HolderRefusal::HeldBy { holder }).exit_code(),
            ExitCode::AlreadyClaimed
        );
    }

    #[test]
    fn every_error_maps_to_its_documented_exit_code() {
        use ExitCode::{
            AlreadyClaimed, BadInput, Busy, Internal, LeaseLost as Lost, NotFound, Unreachable,
        };
        let key: ProjectKey = "uwb".parse().unwrap();
        // One of each variant, with the code docs/cli-and-api.md gives it.
        let table = [
            (StoreError::NotFound(Missing::ReadyTask), NotFound),
            (StoreError::Rule(RuleViolation::DoneNeedsClaim), BadInput),
            (
                StoreError::AlreadyClaimed {
                    holder: "mac:w1".parse().unwrap(),
                },
                AlreadyClaimed,
            ),
            (StoreError::LeaseLost(LeaseLost::Released), Lost),
            (StoreError::NotReady(NotReady::Blocked), BadInput),
            // A record that breaks an invariant is a bug in Muster, not bad input.
            (StoreError::NotReady(NotReady::Inconsistent), Internal),
            (StoreError::TokenRequired, BadInput),
            (StoreError::ForceNotAllowed, BadInput),
            (StoreError::TokenAndForce, BadInput),
            (StoreError::DuplicateWithoutEdge, BadInput),
            (StoreError::DuplicateEdgeKept, BadInput),
            (StoreError::ProjectExists(key), BadInput),
            (StoreError::LinkExists, BadInput),
            (StoreError::Link(muster_core::LinkError::ToItself), BadInput),
            (StoreError::Cycle, BadInput),
            (StoreError::SecondParent, BadInput),
            (StoreError::Busy, Busy),
            (StoreError::KeyReused, BadInput),
            (
                StoreError::Invariant(InvariantViolation::StatusAndClaim),
                Internal,
            ),
            (
                StoreError::Unavailable("connection refused".into()),
                Unreachable,
            ),
        ];
        for (err, want) in table {
            assert_eq!(err.exit_code(), want, "{err}");
        }
    }
}
