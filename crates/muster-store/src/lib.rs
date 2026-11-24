#![doc = include_str!("../README.md")]

use core::future::Future;
use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, AgentKind, BlockedOn, ClaimEpoch, ClaimMode, ClaimToken, Event, ExitCode,
    IdempotencyKey, InvariantViolation, LeaseLost, Link, Note, NoteKind, Outcome, Priority,
    Project, ProjectKey, RepoMatch, RuleViolation, Status, Subscription, Task, TaskId, TaskKind,
    Title,
};
use serde::{Deserialize, Serialize};

/// A store result.
pub type StoreResult<T> = Result<T, StoreError>;

/// A SHA-256 of a write request's body, stored with its idempotency key so the same
/// key with a different body is refused (docs/concurrency.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestHash(pub [u8; 32]);

/// Who is writing, when, and how the write is made safe to retry. One per request.
#[derive(Debug, Clone)]
pub struct WriteContext {
    /// The agent making the request; its machine matches the request's token.
    pub agent: AgentId,
    /// The client's idempotency key.
    pub idempotency: IdempotencyKey,
    /// The hash of the request body.
    pub request_hash: RequestHash,
    /// `musterd`'s clock when the request arrived.
    pub now: Timestamp,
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
    /// claim step 4).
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

/// A granted claim. The token goes back to the claimer and nowhere else.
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
    /// Whether this was a repeat by the holder, returning its existing claim.
    pub repeat: Repeat,
}

/// Whether a claim was new or a repeat of the caller's own (claim step 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    /// A new claim.
    New,
    /// The caller already held the task; its existing token is returned.
    AlreadyYours,
}

/// A close request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseRequest {
    /// The task.
    pub task: TaskId,
    /// The claim token, required while the task is claimed.
    pub token: Option<ClaimToken>,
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
    /// The claim token, required while the task is claimed.
    pub token: Option<ClaimToken>,
    /// What it waits on.
    pub on: BlockedOn,
    /// Why.
    pub reason: String,
}

/// A lease the reaper released.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredLease {
    /// The task, now open again.
    pub task: TaskId,
    /// Who held it.
    pub holder: AgentId,
}

/// A position in the change feed (a SurrealDB versionstamp), saved by the notifier
/// after each batch (ADR 0004).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChangeCursor(pub String);

/// One committed change, in commit order.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    /// Where the feed stands after this change.
    pub cursor: ChangeCursor,
    /// The event it recorded.
    pub event: Event,
}

/// What wasn't found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Missing {
    /// A task.
    Task(TaskId),
    /// A project.
    Project(ProjectKey),
    /// An edge.
    Link(Link),
}

/// Why a store operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// Something doesn't exist.
    #[error("not found: {0:?}")]
    NotFound(Missing),
    /// The lifecycle doesn't allow the action.
    #[error(transparent)]
    Rule(#[from] RuleViolation),
    /// Another agent holds the task.
    #[error("already claimed by {holder}")]
    AlreadyClaimed {
        /// The holder.
        holder: AgentId,
    },
    /// The caller's lease is gone.
    #[error("lease lost: {0:?}")]
    LeaseLost(LeaseLost),
    /// The task isn't ready: a blocker is open or it is deferred.
    #[error("task isn't ready to claim")]
    NotReady,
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
            Self::Rule(_)
            | Self::NotReady
            | Self::Cycle
            | Self::SecondParent
            | Self::KeyReused
            | Self::Invariant(_) => ExitCode::BadInput,
        }
    }
}

/// Every read and write `musterd` makes. Each write is one transaction: it reads the
/// facts, asks `muster-core` for the decision, writes the records that make
/// conflicting writes conflict (docs/concurrency.md, "Write skew"), stores the
/// idempotency record and appends the event, then commits.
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
    /// Tasks matching a filter.
    fn tasks(&self, filter: &TaskFilter) -> impl Future<Output = StoreResult<Vec<Task>>> + Send;
    /// Full-text search over titles, bodies and notes.
    fn search(
        &self,
        project: Option<&ProjectKey>,
        text: &str,
        limit: NonZeroU32,
    ) -> impl Future<Output = StoreResult<Vec<TaskId>>> + Send;
    /// The edges around a task, to `depth` hops.
    fn links(
        &self,
        id: &TaskId,
        depth: NonZeroU32,
    ) -> impl Future<Output = StoreResult<Vec<Link>>> + Send;
    /// A task's notes, oldest first.
    fn notes(&self, id: &TaskId) -> impl Future<Output = StoreResult<Vec<Note>>> + Send;
    /// A task's events, in commit order.
    fn events(&self, id: &TaskId) -> impl Future<Output = StoreResult<Vec<Event>>> + Send;

    /// Creates a task, numbering it from its project.
    fn create_task(
        &self,
        ctx: &WriteContext,
        task: NewTask,
    ) -> impl Future<Output = StoreResult<Task>> + Send;
    /// Changes fields other than status.
    fn edit_task(
        &self,
        ctx: &WriteContext,
        id: &TaskId,
        patch: TaskPatch,
        guard: EditGuard,
    ) -> impl Future<Output = StoreResult<Task>> + Send;
    /// Adds an edge; refuses cycles and second parents.
    fn link(&self, ctx: &WriteContext, link: Link) -> impl Future<Output = StoreResult<()>> + Send;
    /// Removes an edge.
    fn unlink(
        &self,
        ctx: &WriteContext,
        link: Link,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// Claims a task (docs/concurrency.md, "How a claim stays atomic").
    fn claim(
        &self,
        ctx: &WriteContext,
        request: ClaimRequest,
    ) -> impl Future<Output = StoreResult<ClaimGranted>> + Send;
    /// Extends or revives a lease; the new end of the lease.
    fn renew(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        lease: SignedDuration,
    ) -> impl Future<Output = StoreResult<Timestamp>> + Send;
    /// Gives a claimed task back, with an optional note.
    fn release(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        note: Option<String>,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Closes a task.
    fn close(
        &self,
        ctx: &WriteContext,
        request: CloseRequest,
    ) -> impl Future<Output = StoreResult<Task>> + Send;
    /// Blocks a task, giving up any claim.
    fn block(
        &self,
        ctx: &WriteContext,
        request: BlockRequest,
    ) -> impl Future<Output = StoreResult<Task>> + Send;
    /// Unblocks a task.
    fn unblock(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
    ) -> impl Future<Output = StoreResult<Task>> + Send;
    /// Reopens a closed task; `why` becomes a note.
    fn reopen(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        why: String,
    ) -> impl Future<Output = StoreResult<Task>> + Send;
    /// Hides a task from `ready` until `until`.
    fn defer(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        until: Timestamp,
    ) -> impl Future<Output = StoreResult<Task>> + Send;
    /// Attaches a note.
    fn add_note(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        kind: NoteKind,
        body: String,
    ) -> impl Future<Output = StoreResult<Note>> + Send;

    /// Releases every lease that ran out by `now` (the reaper).
    fn expire_leases(
        &self,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<ExpiredLease>>> + Send;
    /// Changes after `cursor` (or from the start of the feed), in commit order.
    fn changes_since(
        &self,
        cursor: Option<&ChangeCursor>,
        limit: NonZeroU32,
    ) -> impl Future<Output = StoreResult<Vec<Change>>> + Send;

    /// Every project.
    fn projects(&self) -> impl Future<Output = StoreResult<Vec<Project>>> + Send;
    /// Creates a project.
    fn create_project(
        &self,
        ctx: &WriteContext,
        key: ProjectKey,
        name: String,
    ) -> impl Future<Output = StoreResult<Project>> + Send;
    /// Maps a repository to a project.
    fn map_repo(
        &self,
        ctx: &WriteContext,
        key: &ProjectKey,
        repo: RepoMatch,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Adds or replaces a subscription.
    fn subscribe(
        &self,
        ctx: &WriteContext,
        subscription: Subscription,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Every live subscription.
    fn subscriptions(
        &self,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<Subscription>>> + Send;
    /// Records an agent on its first request and refreshes `last_seen` at most every
    /// minute.
    fn touch_agent(
        &self,
        agent: &AgentId,
        kind: AgentKind,
        model: Option<&str>,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<()>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_maps_to_its_documented_exit_code() {
        assert_eq!(StoreError::Busy.exit_code(), ExitCode::Busy);
        assert_eq!(StoreError::Cycle.exit_code(), ExitCode::BadInput);
        assert_eq!(
            StoreError::AlreadyClaimed {
                holder: "mac:w1".parse().unwrap()
            }
            .exit_code(),
            ExitCode::AlreadyClaimed
        );
        assert_eq!(
            StoreError::LeaseLost(LeaseLost::ClaimedSince).exit_code(),
            ExitCode::LeaseLost
        );
    }
}
