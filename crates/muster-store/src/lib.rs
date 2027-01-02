#![doc = include_str!("../README.md")]

// The modules of every store task are declared here, so S2 to S6 fill their own files and
// never edit this one or `surreal.rs` (docs/roadmap.md, "One owner per crate root").
mod archive;
mod claim;
mod commit;
mod export;
mod feed;
mod graph;
mod heads;
mod import;
mod index_text;
mod lifecycle;
mod machine;
mod meta;
mod notice;
mod procedure;
mod project_graph;
pub use procedure::{
    DecisionAnswer, DecisionQuestion, LiveRun, ProcedureStart, ProcedureVersion, RunFilter,
    RunStanding, StepOutcome, StepRequest,
};
mod read;
mod request;
mod roadmap;
pub use roadmap::{RoadmapChanged, RoadmapQuery, RoadmapWrite};
mod run;
pub mod schema;
mod surreal;
pub mod telemetry;
mod write;

// The integration tests' support, shared with the unit tests.
#[cfg(test)]
#[path = "../tests/support/runtime.rs"]
mod test_runtime;

pub use archive::{ARCHIVE_DELETE_TIMEOUT, ARCHIVE_SELECT_TIMEOUT};
pub use feed::FeedPaging;
pub use graph::{DependencyGraph, DependencyTask, GraphWalk, Walked};
pub use heads::{TaskHead, survivors};
pub use import::{
    Existing, ImportError, ImportFile, ImportPlan, Imported, ProcedureKey, standing_events,
};
pub use project_graph::{
    Direction, JudgedTasks, LinkCounts, ProjectGraph, ProjectGraphQuery, ProjectGraphReads,
    ProjectGraphTask, Subtask, SubtaskCounts, project_graph,
};
pub use read::MalformedTaskKeys;
pub use surreal::{
    ClockReading, ConnectOptions, Connection, Credentials, EXPORT_TIMEOUT, MAX_REPLY, Password,
    RetryPolicy, SERVER_MACHINE, SessionPolicy, SignInRejected, SurrealStore, TRANSACTION_TIMEOUT,
    TransactionTimedOut, migrate,
};

use core::future::Future;
use core::num::{NonZeroU32, NonZeroU64};
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
pub use muster_core::EditGuard;
use muster_core::{
    Agent, AgentId, AgentKind, BlockedOn, ClaimEpoch, ClaimMode, ClaimToken, Credential,
    DecisionError, EditRefusal, EventId, ExitCode, GateError, HistoryEntry, HistoryPosition,
    HolderRefusal, IdempotencyKey, InvariantViolation, Lease, LeaseLost, Link, LinkKind,
    MachineReading, MachineSample, NewNotice, NotReady, Note, NoteKind, NoteSource, Notice,
    NoticeKind, NoticeNumber, NoticeShape, Outcome, Place, Priority, Project, ProjectKey,
    ProjectName, PushTarget, RenewMode, Repeat, RepoMatch, RoadmapError, RuleViolation,
    SearchField, SearchText, Status, Subscription, Task, TaskId, TaskKind, TaskNumber, TaskText,
    Title, Versionstamp,
};
use serde::{Deserialize, Serialize};

/// A store result.
pub type StoreResult<T> = Result<T, StoreError>;

/// A SHA-256 over a write request's method, its path, its query string decoded and sorted,
/// its agent and its parsed body, stored with its idempotency key so the same key reused for
/// a different request is refused (docs/concurrency.md, "Retries and timeouts"; `musterd`
/// computes it, roadmap D2). Two requests that differ only in how their query or body is
/// spelled hash the same. The record's id is `request:[agent, key]`, so two agents, or two
/// machines, never share one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestHash(pub [u8; 32]);

/// Who is writing, when, and how the write is made safe to retry. One per request.
#[derive(Debug, Clone)]
pub struct WriteContext {
    /// The agent making the request; its machine matches the request's token.
    pub agent: AgentId,
    /// The client's idempotency key.
    pub idempotency: IdempotencyKey,
    /// The hash of the request's method, path, decoded and sorted query, agent and parsed
    /// body ([`RequestHash`]).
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
    /// Only tasks after this one in id order: the last task of the page before.
    pub after: Option<TaskId>,
    /// At most this many, in id order; all of them when absent.
    pub limit: Option<NonZeroU32>,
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
    /// The lease length asked for, within [`Lease`]'s bounds; `musterd` fills in the
    /// policy's default when the request names none.
    pub lease: Lease,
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
    /// How long the lease granted is.
    pub lease: Lease,
    /// Whether the claim took over an expired lease. A repeat claim by the holder is
    /// [`ClaimMode::Fresh`], since it takes nothing over; [`ClaimGranted::repeat`]
    /// marks it.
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
    /// How long the lease granted is.
    pub lease: Lease,
    /// Whether the lease was extended or an expired claim revived.
    pub mode: RenewMode,
}

/// A note written as part of another write, such as `release`'s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewNote {
    /// What it records.
    pub kind: NoteKind,
    /// The text.
    pub body: String,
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
    /// With outcome `duplicate`, ensure this edge exists in the close's transaction.
    pub duplicate_of: Option<TaskId>,
    /// The closing report. It is kept in the task's closure and, in the same commit,
    /// as a [`NoteKind::Report`] note, so it outlives a reopen (docs/lifecycle.md).
    pub report: Option<String>,
}

impl CloseRequest {
    /// The edge requested by `--duplicate-of`, checking the outcome and both ends
    /// before either store looks at the graph.
    ///
    /// # Errors
    /// A different outcome or a link to the task itself.
    pub fn duplicate_link(&self) -> StoreResult<Option<Link>> {
        let Some(target) = &self.duplicate_of else {
            return Ok(None);
        };
        if self.outcome != Outcome::Duplicate {
            return Err(StoreError::DuplicateOutcome);
        }
        Ok(Some(Link::new(
            LinkKind::Duplicates,
            self.task.clone(),
            target.clone(),
        )?))
    }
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

/// What [`Store::inbox`] reads: one agent's notices after a number, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxQuery {
    /// Whose inbox.
    pub agent: AgentId,
    /// The notices numbered after this one; after the agent's read position when absent.
    pub after: Option<NoticeNumber>,
    /// At most this many ([`muster_core::INBOX_PAGE`] for `GET /v1/inbox`).
    pub limit: NonZeroU32,
}

/// A page of one agent's inbox ([`Store::inbox`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inbox {
    /// The notices, oldest first.
    pub notices: Vec<Notice>,
    /// The agent's read position: the number of the last notice it read, or
    /// [`NoticeNumber::NONE`].
    pub read: NoticeNumber,
    /// Whether more notices follow the last one here.
    pub more: bool,
}

/// A notice whose push is still owed ([`Store::pending_pushes`]): written for an agent
/// with a push target and neither pushed, filtered out nor given up yet (docs/notices.md,
/// "Delivery guarantees").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPush {
    /// The notice.
    pub notice: Notice,
    /// The pushes of it that failed, timed out or were paused so far.
    pub tries: u32,
}

/// A recipient that owes a push, as [`Store::owing_recipients`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owing {
    /// The agent the owed notices were written for.
    pub agent: AgentId,
    /// The lowest number of its notices whose push is owed. None numbered below it can come to
    /// be owed later: a notice is owed only from its write, numbered above every one before it.
    pub first: NoticeNumber,
    /// The earliest creation time among its owed notices. After a clock step back this
    /// can belong to a notice numbered above [`Self::first`].
    pub oldest: Timestamp,
}

/// How a push of some notices ended, as [`Store::settle_pushes`] records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushSettled {
    /// Pushed, or filtered out by the target's kinds, urgency or quiet hours, or the agent
    /// has no push target now: nothing is owed.
    Done,
    /// Failed, timed out or paused: still owed, one more try counted.
    Failed,
    /// Given up at this instant, after too many tries or too long: no longer owed, and
    /// recorded for `muster doctor`'s `pending_pushes`.
    GaveUp(Timestamp),
}

/// The pushes owed and given up, as `muster doctor` reports them ([`Store::push_backlog`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct PushBacklog {
    /// Notices whose push is still owed.
    pub pending: u64,
    /// Pushes given up at or after the cutoff, grouped by recipient.
    pub gave_up: Vec<GivenUpPushes>,
}

impl PushBacklog {
    /// How many pushes were given up across all recipients.
    #[must_use]
    pub fn gave_up_count(&self) -> u64 {
        self.gave_up.iter().map(|group| group.count).sum()
    }
}

/// One recipient's pushes given up in the window of [`Store::push_backlog`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GivenUpPushes {
    /// The recipient of the notices.
    pub agent: AgentId,
    /// How many of their pushes were given up.
    pub count: u64,
    /// When the notifier last gave up a push for this recipient.
    pub latest: Timestamp,
}

/// The most unread notices [`Store::unread_inboxes`] counts in one inbox, so one that is
/// never read, such as a pushed agent's, costs no more than this. Far past the 100 that
/// `unread_inboxes` warns over.
pub const UNREAD_COUNTED: u32 = 1_000;

/// An agent that isn't retired and has notices it hasn't read ([`Store::unread_inboxes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadInbox {
    /// Whose inbox.
    pub agent: AgentId,
    /// How many notices are numbered after its read position, counted up to
    /// [`UNREAD_COUNTED`].
    pub unread: u64,
    /// Where its notices are pushed, if anywhere.
    pub push: Option<PushTarget>,
    /// Its latest request, as recorded ([`muster_core::Agent::last_seen`]).
    pub last_seen: Timestamp,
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
    /// Projects to index again when following the compact background feed: an import's
    /// new projects, without its quiet history entries. Empty on the public event feed.
    pub projects: Vec<ProjectKey>,
}

/// One page of `list` ([`Store::task_page`]): its tasks, in id order, and whether a task the
/// filter keeps follows the last of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPage {
    /// The page's tasks.
    pub tasks: Vec<Task>,
    /// Whether more follow: the next page starts after the last of [`TaskPage::tasks`].
    pub more: bool,
}

impl TaskPage {
    /// The page `tasks` make, cut at `limit` (none: no count) and at `bytes`
    /// ([`within_bytes`]). `tasks` holds one task more than the page when another follows.
    pub fn cut(mut tasks: Vec<Task>, limit: Option<NonZeroU32>, bytes: NonZeroU64) -> Self {
        let limit = limit.map_or(usize::MAX, |n| {
            usize::try_from(n.get()).unwrap_or(usize::MAX)
        });
        let keep = within_bytes(tasks.iter().map(Task::text_len), bytes).min(limit);
        let more = tasks.len() > keep;
        tasks.truncate(keep);
        Self { tasks, more }
    }
}

/// The most tasks one page of [`Store::index_texts`] holds.
pub const INDEX_PAGE: NonZeroU32 = NonZeroU32::new(200).expect("not zero");

/// A task's text for the search index, from its notes newest first: as many as
/// [`TaskText::add_older_note`] keeps.
pub fn task_text<'a>(task: &Task, newest_first: impl IntoIterator<Item = &'a str>) -> TaskText {
    let mut text = TaskText::new(task.id.clone(), task.title.as_str(), task.body.clone());
    for note in newest_first {
        if !text.add_older_note(note) {
            break;
        }
    }
    text
}

/// The bytes of a task's text the index holds: its title's, its body's and its notes'.
pub fn text_bytes(text: &TaskText) -> u64 {
    [text.title.len(), text.body.len(), text.notes().len()]
        .into_iter()
        .map(|n| u64::try_from(n).unwrap_or(u64::MAX))
        .fold(0, u64::saturating_add)
}

/// How many of the leading items of a page with these sizes fit in `bytes`: each item whose
/// predecessors' sizes add up to less than `bytes`. So the page ends with the item that takes
/// the total to `bytes` or past it, and it holds its first item however large (GitHub #393).
pub fn within_bytes(sizes: impl IntoIterator<Item = u64>, bytes: NonZeroU64) -> usize {
    let mut total = 0_u64;
    sizes
        .into_iter()
        .take_while(|size| {
            let fits = total < bytes.get();
            total = total.saturating_add(*size);
            fits
        })
        .count()
}

/// One list of a task's history, its notes or its events, as [`Store::show`] is asked for
/// it: a page of at most `limit` of the entries after `after`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryRequest {
    /// The page starts after this position; at the first entry when absent.
    pub after: Option<HistoryPosition>,
    /// At most this many.
    pub limit: NonZeroU32,
}

impl HistoryRequest {
    /// Every entry, as far as a count goes.
    pub const ALL: Self = Self {
        after: None,
        limit: NonZeroU32::MAX,
    };
}

/// What [`Store::show`] reads with a task and its edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShowRequest {
    /// The page of notes; none are read when absent.
    pub notes: Option<HistoryRequest>,
    /// The page of events; none are read when absent.
    pub events: Option<HistoryRequest>,
    /// Each of the two pages is cut by its own text as well ([`history_cut`]).
    pub bytes: NonZeroU64,
}

impl ShowRequest {
    /// Every note and event.
    pub const WHOLE: Self = Self {
        notes: Some(HistoryRequest::ALL),
        events: Some(HistoryRequest::ALL),
        bytes: NonZeroU64::MAX,
    };
}

/// How a page of history is cut, for every store. `entries` are each entry's position and
/// text ([`Note::text_len`], [`HistoryEntry::text_len`]), in commit order, from the first
/// after the request's cursor, and at least one past `limit` when there are that many. The
/// page keeps the first of them, at most `limit` and cut by their text ([`within_bytes`]);
/// answered are how many, and the position the next page starts after when more follow.
pub fn history_cut(
    entries: &[(HistoryPosition, u64)],
    limit: NonZeroU32,
    bytes: NonZeroU64,
) -> (usize, Option<HistoryPosition>) {
    let limit = usize::try_from(limit.get()).unwrap_or(usize::MAX);
    let keep = within_bytes(entries.iter().map(|(_, size)| *size), bytes).min(limit);
    let next = (entries.len() > keep)
        .then(|| entries.get(..keep).and_then(<[_]>::last))
        .flatten()
        .map(|(position, _)| *position);
    (keep, next)
}

/// One task with everything `muster show` prints, read in one snapshot ([`Store::show`]);
/// `musterd` answers it as `muster_api::TaskDetail`.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskSnapshot {
    /// The task.
    pub task: Task,
    /// Its edges, both directions, one hop out, in the order [`Store::links`] gives.
    pub links: Vec<Link>,
    /// The page of its notes asked for, in commit order, as [`Store::notes`] gives them.
    pub notes: Vec<Note>,
    /// Where the next page of notes starts, when more follow this one.
    pub notes_next: Option<HistoryPosition>,
    /// The page of its events asked for, in commit order, as [`Store::events`] gives them.
    pub events: Vec<HistoryEntry>,
    /// Where the next page of events starts, when more follow this one.
    pub events_next: Option<HistoryPosition>,
    /// Where the task is in its project's roadmap ([`muster_core::place_of`]), if it is there.
    pub place: Option<Place>,
}

/// How long a notice stays in its inbox: 30 days (docs/notices.md, "The inbox"), after
/// which the reaper's cleanup deletes it ([`Store::purge_notices`]).
pub const NOTICE_RETENTION: SignedDuration = SignedDuration::from_hours(30 * 24);

/// How long the compact feed's copy of an event is kept: the 30 days its change feed is read
/// back (`CHANGEFEED 30d` in `schema/migrations/0011_background_change.surql`), after which the
/// cleanup deletes it ([`Store::purge_feed_copies`]).
pub const FEED_COPY_RETENTION: SignedDuration = SignedDuration::from_hours(30 * 24);

/// How long events stay in the live database: 365 days (docs/backup-and-recovery.md, "Event
/// retention").
///
/// It equals the `365d` of the schema's `append_only` guard (`schema/migrations/`, the newest
/// that defines it): a change to one changes the other, in the same migration.
pub const EVENT_RETENTION: SignedDuration = SignedDuration::from_hours(365 * 24);

/// The archive's cut-off, `now` less [`EVENT_RETENTION`], from `musterd`'s clock `now`:
/// only an event older than it may be archived. [`Timestamp::MIN`] if that is out of range,
/// since nothing is older.
#[must_use]
pub fn event_archive_cutoff(now: Timestamp) -> Timestamp {
    now.checked_sub(EVENT_RETENTION).unwrap_or(Timestamp::MIN)
}

/// The events the archive may move out of the live database ([`Store::archivable_events`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ArchivableEvents {
    /// The cut-off they were selected by: [`event_archive_cutoff`] of `musterd`'s clock.
    pub cutoff: Timestamp,
    /// Events with `at` before `cutoff`, by `at`, then id, never a task's newest event (its
    /// highest `(task_rev, task_seq)`) nor its newest that records its status, its run, its
    /// decisions or its place ([`Store::archivable_events`]), whatever their age.
    pub events: Vec<HistoryEntry>,
    /// Whether more may remain after this batch. Some do, unless the selection ended for its
    /// time.
    pub has_more: bool,
    /// The task to select the next batch from, when there is more. None starts over.
    pub next: Option<TaskId>,
}

/// What an export holds ([`Store::export_scoped`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportScope {
    /// One project: its record, its definitions, its tasks and their notes, and every edge
    /// with an end among its tasks. Every project when `None`.
    pub project: Option<ProjectKey>,
    /// Whether the procedure definitions are in it, every version of each.
    pub procedures: bool,
}

impl ExportScope {
    /// The whole database.
    pub const WHOLE: Self = Self {
        project: None,
        procedures: true,
    };
}

/// Every project, definition, task, edge and note in the store, from one read-only snapshot: an
/// export's pages ([`Store::export`]) gathered by [`ExportPages::collect`]. `musterd` never
/// gathers them; it answers each page as `application/x-ndjson` lines of
/// `muster_api::ExportLine` as it comes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSnapshot {
    /// Every project, in key order (`ORDER BY id`).
    pub projects: Vec<Project>,
    /// Every version of every procedure, by project, name and version.
    pub procedures: Vec<ProcedureVersion>,
    /// Every task, in id order (`ORDER BY id`).
    pub tasks: Vec<Task>,
    /// Every edge across all four link tables, in order of kind, then `from`, then `to`.
    pub links: Vec<Link>,
    /// Every note across all tasks, in task id order, then commit order (`task_rev`,
    /// `task_seq`).
    pub notes: Vec<Note>,
}

/// One page of an export ([`Store::export`]): at most the page size asked for of one kind of
/// record, except [`ExportPage::Projects`], which holds every project. A page of tasks or of
/// notes is cut by its text as well ([`within_bytes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportPage {
    /// Every project, in key order. Always the first page, sent even when there are none.
    Projects(Vec<Project>),
    /// The next definition, by project, name and version. One can be as large as a request, so
    /// each is a page.
    Procedure(Box<ProcedureVersion>),
    /// The next tasks, in id order.
    Tasks(Vec<Task>),
    /// The next edges, in order of kind, then `from`, then `to`.
    Links(Vec<Link>),
    /// The next notes, in task id order, then commit order.
    Notes(Vec<Note>),
}

/// How many pages an export holds ready ahead of its reader: with the one being written, a
/// store's export holds at most three pages in memory, however large the database.
const EXPORT_PAGES_AHEAD: usize = 2;

/// The pages of one export, in order: the projects, the definitions, the tasks, the edges and
/// the notes, from one read-only snapshot ([`Store::export`]). A page that fails ends the export: it is
/// the last item.
///
/// Dropping it ends the export early: the store stops reading and lets the snapshot go.
#[derive(Debug)]
pub struct ExportPages {
    pages: tokio::sync::mpsc::Receiver<StoreResult<ExportPage>>,
}

/// The sending side of [`ExportPages`], for a [`Store`] that reads its export page by page.
#[derive(Debug, Clone)]
pub struct ExportSender {
    pages: tokio::sync::mpsc::Sender<StoreResult<ExportPage>>,
}

impl ExportSender {
    /// Hands `page` to the reader, waiting while it is two pages behind.
    /// False when the reader has gone: the export should stop.
    pub async fn send(&self, page: StoreResult<ExportPage>) -> bool {
        self.pages.send(page).await.is_ok()
    }
}

impl ExportPages {
    /// A reader and its sender, holding at most two pages between them.
    pub fn channel() -> (ExportSender, Self) {
        let (tx, rx) = tokio::sync::mpsc::channel(EXPORT_PAGES_AHEAD);
        (ExportSender { pages: tx }, Self { pages: rx })
    }

    /// An export whose pages are all read already: a store that holds its data in memory.
    pub fn ready(pages: Vec<StoreResult<ExportPage>>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(pages.len().max(1));
        for page in pages {
            // The channel has room for every page, and its reader is `rx`, held here.
            let _ = tx.try_send(page);
        }
        Self { pages: rx }
    }

    /// The next page, or `None` once the export has ended.
    pub async fn next(&mut self) -> Option<StoreResult<ExportPage>> {
        self.pages.recv().await
    }

    /// Every page, gathered into one [`ExportSnapshot`]: for tests and small stores, since it
    /// holds the whole export in memory.
    ///
    /// # Errors
    /// The first page that failed.
    pub async fn collect(mut self) -> StoreResult<ExportSnapshot> {
        let mut snapshot = ExportSnapshot {
            projects: Vec::new(),
            procedures: Vec::new(),
            tasks: Vec::new(),
            links: Vec::new(),
            notes: Vec::new(),
        };
        while let Some(page) = self.next().await {
            match page? {
                ExportPage::Projects(p) => snapshot.projects.extend(p),
                ExportPage::Procedure(p) => snapshot.procedures.push(*p),
                ExportPage::Tasks(t) => snapshot.tasks.extend(t),
                ExportPage::Links(l) => snapshot.links.extend(l),
                ExportPage::Notes(n) => snapshot.notes.extend(n),
            }
        }
        Ok(snapshot)
    }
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
    /// What started it (`Muster-Agent-Launcher`), if it says.
    pub launcher: Option<&'a str>,
    /// The launcher's id for its run (`Muster-Agent-Run`), if it says.
    pub run: Option<&'a str>,
    /// The agent that orchestrates it (`Muster-Agent-Orchestrator`), if it says.
    pub orchestrator: Option<&'a AgentId>,
}

/// Which agents [`Store::agents`] lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentScope {
    /// Those not marked retired.
    NotRetired,
    /// Every agent recorded, the retired ones too.
    WithRetired,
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
    /// A procedure of the project, by name and, if one was asked for, version.
    #[error("procedure {name}{} in project {project}", .version.map(|v| format!(" version {v}")).unwrap_or_default())]
    Procedure {
        /// The project.
        project: ProjectKey,
        /// The procedure's name.
        name: String,
        /// The version asked for, or the latest.
        version: Option<NonZeroU32>,
    },
    /// A decision of the task, by its number.
    #[error("decision {n} of task {task}")]
    Decision {
        /// The task.
        task: TaskId,
        /// The number.
        n: u32,
    },
}

/// Why a store operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// A refusal inside a file. The whole transaction rolls back.
    #[error("line {line}: {source}")]
    Import {
        /// One-based line in the input file.
        line: usize,
        /// The rule the line broke.
        #[source]
        source: ImportError,
    },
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
    /// A target was supplied for a different outcome.
    #[error("duplicate_of requires outcome duplicate")]
    DuplicateOutcome,
    /// The target is already closed as a duplicate.
    #[error("{target} is already closed as a duplicate of {original}")]
    DuplicateTarget {
        /// The proposed target.
        target: TaskId,
        /// A task it points to.
        original: TaskId,
    },
    /// A closed duplicate imported without its edge cannot be the target either.
    #[error("{0} is already closed as a duplicate")]
    DuplicateTargetWithoutEdge(TaskId),
    /// The target's duplicates edges lead back to the task being closed.
    #[error("the target's duplicates edges lead back to the task being closed")]
    DuplicateCycle,
    /// Unlinking the `duplicates` edge of a task closed as `duplicate`.
    #[error("a closed duplicate keeps its duplicates edge")]
    DuplicateEdgeKept,
    /// A project with this key exists.
    #[error("project {0} exists")]
    ProjectExists(ProjectKey),
    /// The repository is mapped to another project, which this names: a remote maps to
    /// one project, and a path on one machine to one ([`Store::map_repo`]).
    #[error("already mapped to project {0}")]
    RepoMapped(ProjectKey),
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
    /// The archive's delete named an event the retention keeps: one no older than the
    /// cut-off, or its task's newest event, or the newest that records its status, its run, its
    /// decisions or its place. Nothing was deleted.
    #[error(
        "event {0} is kept by the 365-day retention, or as its task's newest event or newest \
         record of its status, its procedure run, its decisions or its place in the plan"
    )]
    Retained(EventId),
    /// The archive's delete found a marker already committed in the `event_archive` table,
    /// which only some other write leaves there; while its cut-off is under a minute past the
    /// retention, it opens plain deletes of events. The delete stopped; a person must find
    /// what wrote it and remove it (exit 9).
    #[error(
        "a committed archive marker is left in the event_archive table, which the archive \
         never leaves there: find what wrote it, then delete it"
    )]
    ArchiveMarkerLeft,
    /// The archive's cut-off, from `musterd`'s clock, isn't one the database allows by its
    /// own: `musterd`'s clock is ahead of SurrealDB's, or a minute or more behind it. The
    /// delete stopped; a person must look at the clocks (exit 9).
    #[error(
        "musterd's clock and SurrealDB's disagree: the archive's delete needs musterd's not \
         ahead, and less than a minute behind"
    )]
    ArchiveClock,
    /// The oldest archivable event is too large for one reply from the database, so the
    /// archive can't move past it; a person saves it and deletes it by its id (exit 9;
    /// docs/backup-and-recovery.md, "Event retention").
    #[error(
        "event {id} is too large to read in one reply (about {bytes} bytes): the archive can't \
         move past it; see \"Event retention\" in docs/backup-and-recovery.md"
    )]
    EventTooLarge {
        /// The event.
        id: EventId,
        /// Its estimated size in a reply.
        bytes: u64,
    },
    /// The inbox's advance named a number no notice has had yet, at or beyond
    /// `counter:notices` ([`Store::mark_inbox_read`]).
    #[error("notice {0} hasn't been written yet")]
    NoticeUnwritten(NoticeNumber),
    /// A notice to write doesn't agree with its kind ([`NewNotice::check`]); a bug in
    /// whatever made it, reported loudly, and nothing was written.
    #[error(transparent)]
    Notice(#[from] NoticeShape),
    /// A record breaks an invariant; a bug, reported loudly.
    #[error(transparent)]
    Invariant(#[from] InvariantViolation),
    /// [`Store::expire_all`] failed after it had ended some claims, which stay ended. When it
    /// failed before ending any, it returns the failure itself.
    #[error("expire-all stopped part way, after ending {} claim(s)", ended.len())]
    ExpireAllStopped {
        /// The claims it ended, in task id order.
        ended: Vec<ExpiredLease>,
        /// Why it stopped.
        #[source]
        source: Box<Self>,
    },
    /// A step's gate, or a definition's rules, refused the request. A lost lease is
    /// [`Self::LeaseLost`], as everywhere.
    #[error(transparent)]
    Gate(GateError),
    /// A decision isn't raised or answered.
    #[error(transparent)]
    Decision(DecisionError),
    /// The plan isn't read or changed. What doesn't exist, what somebody holds and what would
    /// close a cycle are [`Self::NotFound`], [`Self::AlreadyClaimed`] and [`Self::Cycle`], as
    /// everywhere.
    #[error(transparent)]
    Roadmap(RoadmapError),
    /// Closing a task as `done` while its run is live.
    #[error("the run is at {step}: only its last step closes the task as done")]
    RunLive {
        /// The run's current step.
        step: String,
    },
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
            Self::ExpireAllStopped { source, .. } => source.exit_code(),
            // A record that breaks an invariant, found as it is read or as readiness is
            // assessed: a bug in Muster (exit 9). So is what the archive's delete can't
            // square: a marker left committed, or clocks that disagree.
            Self::Invariant(_)
            | Self::NotReady(NotReady::Inconsistent)
            | Self::ArchiveMarkerLeft
            | Self::ArchiveClock
            | Self::EventTooLarge { .. }
            | Self::Notice(_)
            | Self::Gate(GateError::DefinitionMismatch) => ExitCode::Internal,
            Self::Rule(_)
            | Self::Import { .. }
            | Self::NotReady(_)
            | Self::TokenRequired
            | Self::ForceNotAllowed
            | Self::TokenAndForce
            | Self::DuplicateWithoutEdge
            | Self::DuplicateOutcome
            | Self::DuplicateTarget { .. }
            | Self::DuplicateTargetWithoutEdge(_)
            | Self::DuplicateCycle
            | Self::DuplicateEdgeKept
            | Self::ProjectExists(_)
            | Self::RepoMapped(_)
            | Self::LinkExists
            | Self::Link(_)
            | Self::Cycle
            | Self::SecondParent
            | Self::KeyReused
            | Self::Retained(_)
            | Self::Gate(_)
            | Self::Decision(_)
            | Self::Roadmap(_)
            | Self::RunLive { .. }
            | Self::NoticeUnwritten(_) => ExitCode::BadInput,
        }
    }
}

impl From<EditRefusal> for StoreError {
    fn from(r: EditRefusal) -> Self {
        match r {
            EditRefusal::HeldBy { holder } => Self::AlreadyClaimed { holder },
            EditRefusal::Rule(v) => Self::Rule(v),
            // `EditRefusal` is non_exhaustive; a new refusal is a rule refusal until it
            // gets its own variant.
            _ => Self::Rule(RuleViolation::DoneNeedsClaim),
        }
    }
}

impl From<GateError> for StoreError {
    fn from(e: GateError) -> Self {
        match e {
            GateError::LeaseLost(why) => Self::LeaseLost(why),
            e => Self::Gate(e),
        }
    }
}

impl From<RoadmapError> for StoreError {
    fn from(e: RoadmapError) -> Self {
        match e {
            RoadmapError::NoTask(id) => Self::NotFound(Missing::Task(id)),
            RoadmapError::Held { holder, .. } => Self::AlreadyClaimed { holder },
            RoadmapError::Cycle(_) => Self::Cycle,
            e => Self::Roadmap(e),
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
            HolderRefusal::LiveRun { step } => Self::RunLive { step },
            HolderRefusal::Rule(v) => Self::Rule(v),
            // `HolderRefusal` is non_exhaustive; a new refusal is a rule refusal
            // until it gets its own variant.
            _ => Self::Rule(RuleViolation::DoneNeedsClaim),
        }
    }
}

/// The store task that will implement an operation, for [`NotImplemented`]. Each names a
/// row of docs/roadmap.md's tables.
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
    /// The notifier, the inbox and push targets (Phase 3).
    R4,
    /// Procedure transactions (muster-288).
    Procedures,
    /// The roadmap's reads and writes (docs/living-roadmap.md, "Building it", slice 2).
    Roadmap,
}

impl core::fmt::Display for PendingTask {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::S2 => "S2",
            Self::S3 => "S3",
            Self::S4 => "S4",
            Self::S5 => "S5",
            Self::S6 => "S6",
            Self::R4 => "R4",
            Self::Procedures => "muster-288",
            Self::Roadmap => "living roadmap, slice 2",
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
/// # Who an event names
///
/// An event's actor is whoever made the change: the agent whose request it was
/// ([`WriteContext::agent`]), with that request's machine. That holds for an event
/// a request causes about a claim it doesn't hold, too: a takeover's `expired` event
/// names the claimer, and a `--force` close or block names the caller, with the
/// holder in `before`. [`muster_core::SystemActor::Reaper`] and
/// [`muster_core::SystemActor::Admin`], with the machine `musterd`, are only for work
/// `musterd` does on its own: [`Store::expire_leases`] and [`Store::expire_all`].
///
/// # Reads of a project
///
/// A read that names a project ([`Store::ready`], [`Store::tasks`], [`Store::search`],
/// [`Store::project`], and a claim of the next ready task in one project) answers
/// [`StoreError::NotFound`]`(`[`Missing::Project`]`)` for a project that doesn't
/// exist, never an empty list: a typo in `--project` would otherwise read as "nothing
/// ready", and tell an orchestrator to wait.
///
/// # Records that break a rule
///
/// A stored task is decoded into `muster-core`'s flat [`muster_core::TaskRecord`], then
/// converted to a [`Task`]. A row that doesn't decode (a field that doesn't fit its type,
/// such as a title of only spaces or an agent id that doesn't parse) is
/// [`StoreError::Unavailable`]; a record that decodes and breaks an invariant (`in_progress`
/// with no claim, a claim from another epoch) is [`StoreError::Invariant`] (exit 9). Both are
/// bugs, reported loudly, and the rule is the same in reads and writes: [`Store::task`],
/// [`Store::tasks`], [`Store::show`] and any write that reads the task return the error.
/// [`Store::ready`] skips and logs such a record, and lists the rest: it is never
/// handed out ([`NotReady::Inconsistent`]), and one bad record can't hide all the work.
/// [`Store::changes_since`] skips and logs an event that doesn't decode, and keeps the rest
/// of its change set: one bad event can't stall the notifier.
///
/// # Whose clock
///
/// Every timestamp that matters comes from `musterd`'s clock ([`WriteContext::now`]), with
/// two exceptions, both the database's, `VALUE time::now()` in the schema: a task's
/// `created_at` and `updated_at`, set by SurrealDB on every write of the record, and a
/// project's `created_at`, set when [`Store::create_project`] writes it
/// (docs/development/rust-style.md, rule 8). `MemStore`'s clock stands in for it. Both
/// clocks are the one PC's, so they agree.
///
/// # Validated input
///
/// Lease lengths come in as [`Lease`] (1 second to 24 hours) and project names as
/// [`ProjectName`], so neither store checks them again, and a bad value can't reach
/// SurrealDB's `ASSERT`s.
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
///   range scan's order is not relied on, except where a statement pages it: one
///   project's page of [`Store::tasks`], whose plan test pins the order
///   (docs/testing.md, "A project's page is read in key order").
/// - **Every event has its place:** a commit that records an event about a task
///   writes that task and bumps its `rev`, and stores the new revision in the event
///   as `task_rev`, with `task_seq` counting the commit's events about that task
///   from 0 ([`muster_core::HistoryPosition`]).
///
/// Implementations write these methods as `async fn` (docs/development/rust-style.md,
/// rule 15).
pub trait Store: Send + Sync {
    /// Defines a procedure: checks it ([`muster_core::ProcedureDef::validate`]) and creates the
    /// next version of its name in the project, which nothing changes afterwards. Two defines
    /// of one name at once each create `[project, name, version + 1]`, so one conflicts and its
    /// retry takes the next number.
    fn define_procedure(
        &self,
        _ctx: &WriteContext,
        _project: &ProjectKey,
        _definition: &muster_core::ProcedureDef,
        _respond: Respond<'_, ProcedureVersion>,
    ) -> impl Future<Output = StoreResult<Written<ProcedureVersion>>> + Send {
        procedure::pending("define_procedure")
    }

    /// The latest version of each of the project's procedures, by name.
    fn list_procedures(
        &self,
        _project: &ProjectKey,
    ) -> impl Future<Output = StoreResult<Vec<ProcedureVersion>>> + Send {
        procedure::pending("list_procedures")
    }

    /// One version of a procedure, or its latest.
    fn get_procedure(
        &self,
        _project: &ProjectKey,
        _name: &str,
        _version: Option<NonZeroU32>,
    ) -> impl Future<Output = StoreResult<ProcedureVersion>> + Send {
        procedure::pending("get_procedure")
    }

    /// [`Store::create_task`], with a run of the procedure started in the same transaction: a
    /// start that is refused creates no task.
    fn create_task_with_run(
        &self,
        _ctx: &WriteContext,
        _task: NewTask,
        _start: &ProcedureStart,
        _respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send {
        procedure::pending("create_task_with_run")
    }

    /// Starts a run of the latest version of a procedure ([`muster_core::Run::start`]) on a
    /// task that has no live one. A run that had ended is replaced; it stays in the task's
    /// events.
    fn start_procedure(
        &self,
        _ctx: &WriteContext,
        _task: &TaskId,
        _start: &ProcedureStart,
        _respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send {
        procedure::pending("start_procedure")
    }

    /// Ends the task's live run as `detached` and leaves the task as it is, voiding the round
    /// the run awaits as [`Store::report_step`] does.
    fn detach_procedure(
        &self,
        _ctx: &WriteContext,
        _task: &TaskId,
        _reason: &str,
        _respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send {
        procedure::pending("detach_procedure")
    }

    /// A step's pass, failure or retry, or a new head ([`muster_core::decide_step`]), written
    /// in one transaction with all it does (docs/procedures.md, "Gates"):
    ///
    /// - the run, and an event for each change of it;
    /// - the task a `task` step spawns, which `serves` the run;
    /// - the task of the round it voids: closed as `superseded` if nobody holds it, and
    ///   otherwise its `rev` bumped, so a claim, a release or an expiry of it that read the
    ///   round as live conflicts;
    /// - the claim it revives, if the token's had expired and nobody claimed the task since;
    /// - the task's close as `done` with the run's report, once the last step passes.
    ///
    /// A report the run already has writes nothing and answers with the task as it is.
    fn report_step(
        &self,
        _ctx: &WriteContext,
        _request: StepRequest,
        _respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send {
        procedure::pending("report_step")
    }

    /// Whether the run is at `step` with every earlier gate passed for its current head, and
    /// `agent`, started by `launcher` if any, may report it ([`muster_core::check_gate`]), and
    /// why not. It reads one snapshot and writes nothing.
    fn check_gate(
        &self,
        _agent: &AgentId,
        _launcher: Option<&str>,
        _task: &TaskId,
        _step: &str,
    ) -> impl Future<Output = StoreResult<Result<(), GateError>>> + Send {
        procedure::pending("check_gate")
    }

    /// Raises a decision on a task ([`muster_core::raise_decision`]), with or without a run.
    fn raise_decision(
        &self,
        _ctx: &WriteContext,
        _task: &TaskId,
        _question: &DecisionQuestion,
        _respond: Respond<'_, muster_core::Decision>,
    ) -> impl Future<Output = StoreResult<Written<muster_core::Decision>>> + Send {
        procedure::pending("raise_decision")
    }

    /// Answers a decision ([`muster_core::answer_decision`]). In the same transaction, the last
    /// open one's answer passes the `decision` step the run waits at, and one that sends the
    /// run back fails that step, which it may do only there.
    fn answer_decision(
        &self,
        _ctx: &WriteContext,
        _task: &TaskId,
        _answer: &DecisionAnswer,
        _respond: Respond<'_, muster_core::Decision>,
    ) -> impl Future<Output = StoreResult<Written<muster_core::Decision>>> + Send {
        procedure::pending("answer_decision")
    }

    /// The live runs matching the filter, the longest at its step first.
    fn list_runs(
        &self,
        _filter: &RunFilter,
    ) -> impl Future<Output = StoreResult<Vec<LiveRun>>> + Send {
        procedure::pending("list_runs")
    }

    /// What a task's readiness depends on of runs: its own and the one it serves. [`Store::task`]
    /// doesn't say, since both need the runs' definitions or another task.
    fn run_standing(
        &self,
        _task: &TaskId,
    ) -> impl Future<Output = StoreResult<RunStanding>> + Send {
        procedure::pending("run_standing")
    }

    /// A project's roadmap at `now` ([`muster_core::roadmap`]), from one snapshot. An unknown
    /// project is [`Missing::Project`] and an unknown task to look under [`Missing::Task`]; a
    /// project with no roadmap has its counts and what is next.
    ///
    /// For a date ([`RoadmapQuery::time`]) it is worked out from each task's events since
    /// ([`muster_core::dated_roadmap`]), which the store keeps for [`EVENT_RETENTION`]: a
    /// plan of an older date would be wrong and not say so, so a caller refuses it first.
    ///
    /// It is bounded as [`Store::project_graph`] is: at most
    /// [`muster_core::PROJECT_GRAPH_MAX_TASKS`] open tasks, and what is left out is said
    /// ([`muster_core::Roadmap::truncated`], [`muster_core::Progress::cut`]).
    fn roadmap(
        &self,
        _query: &RoadmapQuery,
        _now: Timestamp,
    ) -> impl Future<Output = StoreResult<muster_core::Roadmap>> + Send {
        roadmap::pending("roadmap")
    }

    /// Changes a project's plan ([`muster_core::decide_roadmap`]): every change of the request
    /// in one transaction, or none.
    ///
    /// - A new root is created as [`Store::create_task`] creates an epic, and named, with a
    ///   `placed` event about it ([`muster_core::NewRoot::event`]).
    /// - Each task whose place or rank changed is written, with one `placed` event
    ///   ([`muster_core::Placed::event`]), in the decision's order, and `rev` is bumped on the
    ///   epic it left and the one it is in, which that event says. That is what makes two moves
    ///   under one epic conflict, so that the second is decided on the new order.
    /// - A phase that is given a gate has an `edited` event, the links have theirs as
    ///   [`Store::link`]'s do, and a replaced task is closed as [`Store::close`] closes one,
    ///   as `superseded` with the reason as its report.
    ///
    /// The SurrealDB store refuses a change whose tasks are too large together for the change feed
    /// to be read past its commit ([`RoadmapError::TooLarge`]).
    ///
    /// A dry run answers the same and writes nothing, its idempotency record included, so the
    /// same key can then make the change. So does a request that the plan already meets, but
    /// for that record.
    fn change_roadmap(
        &self,
        _ctx: &WriteContext,
        _write: &RoadmapWrite,
        _respond: Respond<'_, RoadmapChanged>,
    ) -> impl Future<Output = StoreResult<Written<RoadmapChanged>>> + Send {
        roadmap::pending("change_roadmap")
    }

    /// How long a call may take, including retries. A search shares this budget
    /// with the reads of the tasks it finds.
    fn transaction_timeout(&self) -> core::time::Duration {
        TRANSACTION_TIMEOUT
    }

    /// Compares live database definitions against this binary's schema.
    ///
    /// Stores without live database definitions return `None`.
    fn live_schema_drift(
        &self,
    ) -> impl Future<Output = StoreResult<Option<Vec<schema::SchemaDifference>>>> + Send {
        async { Ok(None) }
    }

    /// The claims that nobody seems to keep at `now`, in key order
    /// ([`muster_core::is_stale_claim`]), each judged by its own lease, or by `default_lease` if
    /// its length isn't recorded.
    ///
    /// Stores without agent records return `None`.
    fn stale_claims(
        &self,
        _now: Timestamp,
        _default_lease: SignedDuration,
    ) -> impl Future<Output = StoreResult<Option<Vec<TaskId>>>> + Send {
        async { Ok(None) }
    }

    /// Tasks that can be claimed now, by priority, then age. An unknown project in the
    /// query is [`Missing::Project`]. A record that breaks an invariant or doesn't decode is
    /// skipped and logged, never listed and never counted against the limit (see "Records
    /// that break a rule" above). The SurrealDB store prunes tasks deferred past `now` in its
    /// query, since [`muster_core::assess`] refuses them anyway.
    fn ready(
        &self,
        query: &ReadyQuery,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<Task>>> + Send;
    /// One task. A record that breaks an invariant is [`StoreError::Invariant`], one that
    /// doesn't decode [`StoreError::Unavailable`].
    fn task(&self, id: &TaskId) -> impl Future<Output = StoreResult<Task>> + Send;
    /// Tasks matching a filter, in id order (project, then number). An
    /// unknown project in the filter is [`Missing::Project`]. One record the filter keeps
    /// that breaks an invariant, or doesn't decode, fails the whole call, as for
    /// [`Store::task`].
    fn tasks(&self, filter: &TaskFilter) -> impl Future<Output = StoreResult<Vec<Task>>> + Send;
    /// One page of `list`: [`Store::tasks`] for `filter`, at most `filter.limit` tasks (every
    /// one when absent) and cut by their text ([`Task::text_len`], [`within_bytes`]), so it
    /// ends with the task that takes the page to `bytes` or past it. It holds a task whenever
    /// one is left, however large. The SurrealDB store reads the tasks' sizes first and then
    /// only the page's tasks whole, so a page of large tasks costs about `bytes`, not `limit`
    /// tasks (GitHub #393).
    fn task_page(
        &self,
        filter: &TaskFilter,
        bytes: NonZeroU64,
    ) -> impl Future<Output = StoreResult<TaskPage>> + Send {
        async move {
            let one_more = TaskFilter {
                limit: filter.limit.and_then(|n| n.checked_add(1)),
                ..filter.clone()
            };
            let tasks = self.tasks(&one_more).await?;
            Ok(TaskPage::cut(tasks, filter.limit, bytes))
        }
    }
    /// [`Store::ready`], cut by the tasks' text as well ([`within_bytes`]), as
    /// [`Store::task_page`] cuts a page.
    fn ready_within(
        &self,
        query: &ReadyQuery,
        now: Timestamp,
        bytes: NonZeroU64,
    ) -> impl Future<Output = StoreResult<Vec<Task>>> + Send {
        async move {
            let mut tasks = self.ready(query, now).await?;
            tasks.truncate(within_bytes(tasks.iter().map(Task::text_len), bytes));
            Ok(tasks)
        }
    }
    /// The open tasks [`Store::ready`] lists at `now` in every project, each with its
    /// revision, in id order: what the notifier's scan at a start with no cursor needs. The
    /// SurrealDB store reads them without their large fields (body, report, acceptance,
    /// files), so the reply grows with how many tasks are ready and not with their text:
    /// hundreds of ready tasks with 1 MiB bodies, read whole, were a reply past the SDK's
    /// 64 MiB limit, which reset the connection every request shared (GitHub #459). It also
    /// gives each page of them a call's time, not the whole list ([`EXPORT_TIMEOUT`] bounds
    /// that), so a database with many live tasks can still be scanned (GitHub #353).
    fn ready_revisions(
        &self,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<(TaskId, muster_core::Revision)>>> + Send {
        async move {
            let query = ReadyQuery {
                project: None,
                labels: BTreeSet::new(),
                limit: NonZeroU32::MAX,
            };
            let mut ready: Vec<_> = self
                .ready(&query, now)
                .await?
                .into_iter()
                .filter(|t| t.status() == Status::Open)
                .map(|t| (t.id, t.rev))
                .collect();
            ready.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(ready)
        }
    }
    /// Each task's text ([`Task::text_len`]), in the order of `ids`, without handing out the
    /// tasks. A task that doesn't exist is [`Missing::Task`].
    fn text_lens(&self, ids: &[TaskId]) -> impl Future<Output = StoreResult<Vec<u64>>> + Send {
        async move {
            let mut lens = Vec::with_capacity(ids.len());
            for id in ids {
                lens.push(self.task(id).await?.text_len());
            }
            Ok(lens)
        }
    }
    /// Each of `ids` that exists without its large fields ([`TaskHead`]), in id order: what a
    /// lookup of similar tasks judges its candidates by (docs/duplicate-tasks.md).
    fn task_heads(
        &self,
        ids: &[TaskId],
    ) -> impl Future<Output = StoreResult<Vec<TaskHead>>> + Send {
        async move {
            let mut heads = Vec::with_capacity(ids.len());
            for id in ids {
                match self.task(id).await {
                    Ok(task) => heads.push(TaskHead::of(&task)),
                    Err(StoreError::NotFound(Missing::Task(_))) => {}
                    Err(e) => return Err(e),
                }
            }
            heads.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(heads)
        }
    }
    /// The `duplicates` edges that leave `ids`: each one's `from`, and the task it leads to, in
    /// order of `from`, then `to`. One hop of [`survivors`].
    fn duplicate_targets(
        &self,
        ids: &[TaskId],
    ) -> impl Future<Output = StoreResult<Vec<(TaskId, TaskHead)>>> + Send {
        async move {
            let mut targets = Vec::new();
            for id in ids {
                for link in self.links(id, NonZeroU32::MIN).await? {
                    if link.kind() == LinkKind::Duplicates && link.from() == id {
                        let to = self.task(link.to()).await?;
                        targets.push((id.clone(), TaskHead::of(&to)));
                    }
                }
            }
            targets.sort_by(|a, b| (&a.0, &a.1.id).cmp(&(&b.0, &b.1.id)));
            Ok(targets)
        }
    }
    /// Each task's text as the search index holds it ([`TaskText`], docs/search-index.md): its
    /// title, its body and its newest notes up to [`muster_core::NOTES_BYTES`] (of the body and
    /// of each note, the [`muster_core::indexed_part`]), for each of
    /// `ids` that exists, in that order, from one snapshot; a task that doesn't exist is left
    /// out. `musterd`'s indexer reads a task again after each write to it.
    fn task_texts(
        &self,
        ids: &[TaskId],
    ) -> impl Future<Output = StoreResult<Vec<TaskText>>> + Send {
        async move {
            let mut texts = Vec::with_capacity(ids.len());
            for id in ids {
                let task = match self.task(id).await {
                    Ok(task) => task,
                    Err(StoreError::NotFound(Missing::Task(_))) => continue,
                    Err(e) => return Err(e),
                };
                let notes = self.notes(id).await?;
                texts.push(task_text(
                    &task,
                    notes.iter().rev().map(|n| n.body.as_str()),
                ));
            }
            Ok(texts)
        }
    }

    /// A page of one project's tasks' text, as [`Store::task_texts`] reads each, to build the
    /// search index from: the tasks numbered after `after` (from the project's first when
    /// absent), in number order, each once, as many as fit in `bytes` of text (title, body
    /// and the notes kept, as [`within_bytes`] fits them, so at least one), and at most
    /// [`INDEX_PAGE`]; none once no task is left. A store may count characters for bytes. An
    /// unknown project is [`Missing::Project`].
    fn index_texts(
        &self,
        project: &ProjectKey,
        after: Option<TaskNumber>,
        bytes: NonZeroU64,
    ) -> impl Future<Output = StoreResult<Vec<TaskText>>> + Send {
        async move {
            let filter = TaskFilter {
                project: Some(project.clone()),
                after: after.map(|number| TaskId {
                    project: project.clone(),
                    number,
                }),
                limit: Some(INDEX_PAGE),
                ..TaskFilter::default()
            };
            let mut texts = Vec::new();
            let mut total = 0_u64;
            for task in self.tasks(&filter).await? {
                if total >= bytes.get() {
                    break;
                }
                let notes = self.notes(&task.id).await?;
                let text = task_text(&task, notes.iter().rev().map(|n| n.body.as_str()));
                total = total.saturating_add(text_bytes(&text));
                texts.push(text);
            }
            Ok(texts)
        }
    }

    /// The stamp of the oldest change the change feed holds, the tables' own definitions
    /// included; `None` when it holds none, or the store can't tell. A database restored from
    /// an export has a feed that starts when it was restored: `surreal import` writes no
    /// change of the records it loads, only each table's definition (tested on 4.0.1). So
    /// `musterd`'s search index, whose position is older than the start of the feed, knows
    /// the database isn't the one it was kept from (docs/search-index.md, "The keeper").
    fn feed_start(&self) -> impl Future<Output = StoreResult<Option<Versionstamp>>> + Send {
        async { Ok(None) }
    }

    /// Full-text search over titles, bodies and notes, one hit per task. A task is a
    /// hit only when **every word** of `text` appears somewhere in it: in its title,
    /// its body or one of its notes, in any combination, so a task titled "Relay
    /// restart" whose body says "after the outage" is a hit for `relay outage`. Words
    /// are split at whitespace, a repeated word counts once, and the order of the words
    /// doesn't matter. Each hit says where its words matched ([`SearchHit::matched`]).
    ///
    /// `text` has at least one letter or digit and a word that is no stopword
    /// ([`SearchText`]), so there is always a word to look for. Punctuation is dropped, as
    /// the `words` analyzer drops it: a word of only punctuation among real words is
    /// dropped, so `relay ?!` searches for `relay` alone, and a word's own punctuation too,
    /// so `fail?` finds "The relay fails". Punctuation never makes a task fail to match.
    /// Stopwords ([`muster_core::STOPWORDS`], such as `the` and `in`) are neither indexed
    /// nor looked for, so `restart the relay` searches for `restart` and `relay`.
    ///
    /// Hits are ranked by their summed BM25 score (`search::score`), highest first:
    /// for each word, the scores of its title, its body and its best-scoring note,
    /// added over the words; then by task id (`ORDER BY id`). `limit` applies after
    /// the ranking. An unknown project is [`Missing::Project`].
    ///
    /// The ranking, and what the `words` analyzer matches (stemming, tokenizing), are
    /// tested only against SurrealDB (roadmap S6). Another store, such as the testkit's
    /// in-memory one, may approximate them, so a test against it relies only on which
    /// tasks match (every word, anywhere in the task) and on where each hit matched,
    /// never on the order of hits beyond that, on scores or on stems.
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
    /// What blocks a task and what it blocks, in one snapshot: follow only `blocks` and
    /// `parent_of`, breadth first, for `depth` hops, up from the task (the links that arrive)
    /// and down from it (the links that leave), never turning round ([`GraphWalk`]). Each
    /// hop's links are taken by kind, from and to until the next would exceed 512 tasks
    /// (root included) or 2048 links. An unknown root is [`Missing::Task`].
    fn graph(
        &self,
        id: &TaskId,
        depth: NonZeroU32,
    ) -> impl Future<Output = StoreResult<DependencyGraph>> + Send;
    /// A project's tasks on the frontier `query` names and what is near them, at `now`, in one
    /// snapshot ([`project_graph`] has the rules):
    ///
    /// - The project's tasks with a display status of [`ProjectGraphQuery::frontier`], those
    ///   within [`ProjectGraphQuery::hops`] `blocks` links of one, either way and in any
    ///   project, and the parents of all of those, theirs, and so on.
    /// - Each with its display status at `now` ([`muster_core::DisplayStatus::of`]); how many
    ///   open tasks it holds up, wherever they are, in the graph or not; and, of an epic, how
    ///   many of the tasks whose nearest epic it is are closed.
    /// - Every `blocks` link between two of them, and each one's `parent_of` link.
    ///
    /// It holds at most [`muster_core::PROJECT_GRAPH_MAX_TASKS`] tasks and
    /// [`muster_core::PROJECT_GRAPH_MAX_LINKS`] links. Open tasks come first, then the parents,
    /// then the closed tasks, the nearest and then the latest changed first; what is left out
    /// is said ([`ProjectGraph::truncated`], [`ProjectGraph::closed_truncated`]), and so is
    /// a chain through other projects too long to count
    /// ([`ProjectGraph::chains_truncated`]). An epic whose subtasks don't fit in as many reads
    /// as there may be links has no counts. An unknown project is [`Missing::Project`].
    fn project_graph(
        &self,
        query: &ProjectGraphQuery,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<ProjectGraph>> + Send;
    /// A task's notes, in commit order: each note has its `note_added` event's place in
    /// the task's history (`task_rev`, `task_seq`), and notes are read
    /// `ORDER BY task_rev, task_seq, id`, so the order holds when the clock stands still or
    /// steps back, and for two notes of one commit.
    fn notes(&self, id: &TaskId) -> impl Future<Output = StoreResult<Vec<Note>>> + Send;
    /// A task's events, in commit order: by the task's revision after each commit,
    /// then by their place in the commit (`ORDER BY task_rev, task_seq`, through the
    /// `event_task` index; [`muster_core::HistoryPosition`]).
    fn events(&self, id: &TaskId) -> impl Future<Output = StoreResult<Vec<HistoryEntry>>> + Send;
    /// A task with its edges one hop out, and the pages of its notes and events that
    /// `request` asks for, read in **one read-only transaction**, so they are one snapshot:
    /// [`Store::task`], [`Store::links`] at depth 1, and of [`Store::notes`] and
    /// [`Store::events`] those after the request's cursor, cut at its limit and by their
    /// text ([`history_cut`]). So a page holds an entry whenever one is left, however large,
    /// and a list not asked for is empty and not read. The SurrealDB store reads the
    /// entries' sizes first and then only the page's whole (GitHub #443). A task that
    /// doesn't exist is [`Missing::Task`]; a bad record is reported as by [`Store::task`].
    fn show(
        &self,
        id: &TaskId,
        request: &ShowRequest,
    ) -> impl Future<Output = StoreResult<TaskSnapshot>> + Send;
    /// The whole database: [`Store::export_scoped`] of [`ExportScope::WHOLE`].
    fn export(&self, page: NonZeroU32, bytes: NonZeroU64) -> ExportPages {
        self.export_scoped(ExportScope::WHOLE, page, bytes)
    }

    /// Every project, definition, task, edge and note in `scope`, read in **one read-only
    /// transaction**, so they are one consistent snapshot for `GET /v1/export` and
    /// `muster export` (roadmap B1), and handed out in pages of at most `page` records as
    /// they are read ([`ExportPages`]), so memory is bounded by a few pages, not the
    /// database. A record that doesn't decode or breaks a core invariant fails the export,
    /// as for [`Store::tasks`] and [`Store::projects`]: its error is the last page.
    ///
    /// A page of tasks or notes also ends with the record that takes its text
    /// ([`Task::text_len`], [`Note::text_len`]) to `bytes` or past it ([`within_bytes`]), so
    /// large records don't make large pages (GitHub #444). The SurrealDB store reads the
    /// records' sizes first, then only the next page's records whole.
    ///
    /// An unknown project is [`Missing::Project`], as the first page.
    ///
    /// Called from within a Tokio runtime: a store may read on a task of its own.
    fn export_scoped(&self, scope: ExportScope, page: NonZeroU32, bytes: NonZeroU64)
    -> ExportPages;

    /// Create the file's projects, definitions, tasks (with their runs and decisions), notes
    /// and links atomically, then name the projects' roots. Recheck on each conflict. Every event
    /// carries the importing agent and `after.imported = true`. None of the file's tasks gets a
    /// `placed` one, since the file says where a task is and not how it got there. A task already
    /// here that a link of the file puts under one of its tasks does, as from [`Store::link`].
    fn import(
        &self,
        ctx: &WriteContext,
        file: &ImportFile,
        respond: Respond<'_, Imported>,
    ) -> impl Future<Output = StoreResult<Written<Imported>>> + Send;
    /// The archive's selection (roadmap B3; docs/backup-and-recovery.md, "Event
    /// retention"): at most `limit` of the events older than [`event_archive_cutoff`]`(now)`,
    /// `now` being `musterd`'s clock, leaving out every task's newest event (its highest
    /// `(task_rev, task_seq)`) and its newest that records its status
    /// ([`muster_core::EventVerb::records_status`]), its procedure run (`records_run`), its
    /// decisions (`records_decisions`) and its place in the plan (`records_place`), whatever
    /// their age.
    ///
    /// It takes them task by task, in the order of the tasks' ids, from `from` on; without it,
    /// from the start, where the events of no task come first. A batch is in the order of its
    /// events' times. The SurrealDB store answers at most 1000 events, and fewer to bound its
    /// reply's size: one too large for any reply is [`StoreError::EventTooLarge`]. It may also
    /// end for its time, and then with no event at all if it found none, so a batch is the last
    /// one only when [`ArchivableEvents::has_more`] is false. One read-only snapshot; it changes
    /// nothing.
    fn archivable_events(
        &self,
        now: Timestamp,
        from: Option<&TaskId>,
        limit: NonZeroU32,
    ) -> impl Future<Output = StoreResult<ArchivableEvents>> + Send;
    /// The archive's delete, of events already written to an archive: the only delete of an
    /// event, and the only one the schema's `append_only` guard allows. Its cut-off is
    /// [`event_archive_cutoff`]`(now)`, taken once from `musterd`'s clock `now` before
    /// anything is deleted, never the database's clock and never per row.
    ///
    /// Refuses the whole call with [`StoreError::Retained`], deleting nothing, if one of `ids`
    /// is no older than the cut-off, or is its task's newest event, or the newest that records
    /// its status, its procedure run, its decisions or its place in the plan. An id that is no
    /// longer there is skipped, so a delete repeated after a crash deletes the rest and no more.
    /// Answers how many events it deleted.
    ///
    /// A store with a database of its own also refuses with [`StoreError::ArchiveClock`] when
    /// `now` is ahead of the database's clock, or a minute or more behind it, and with
    /// [`StoreError::ArchiveMarkerLeft`] when the delete's marker is already committed.
    fn delete_archived_events(
        &self,
        now: Timestamp,
        ids: &[EventId],
    ) -> impl Future<Output = StoreResult<u64>> + Send;

    /// Creates a task, numbering it from its project. Its `blocks` and `parent` edges
    /// follow the rules of [`Store::link`], and one with a parent has a `placed` event last.
    fn create_task(
        &self,
        ctx: &WriteContext,
        task: NewTask,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Changes fields other than status, deciding with [`muster_core::decide_edit`]:
    /// refused while another agent holds the claim, even one whose lease ran out and
    /// which the reaper hasn't ended yet, unless the guard is [`EditGuard::Force`].
    fn edit_task(
        &self,
        ctx: &WriteContext,
        id: &TaskId,
        patch: TaskPatch,
        guard: EditGuard,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Adds an edge; refuses cycles, second parents and existing edges. Bumps `rev` on
    /// both ends, and writes a `linked` event about **each** end,
    /// `from`'s first, then `to`'s, with the edge as its `after`: both tasks' `rev`
    /// moves, and it is `to`'s readiness that changes, so each task's history explains
    /// its own revision. A `parent_of` edge moves `to` in the plan, so `to` has a `placed` event
    /// after those ([`muster_core::ParentChange`]); a roadmap's root is put under nothing
    /// ([`RoadmapError::IsRoot`]).
    fn link(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, Link>,
    ) -> impl Future<Output = StoreResult<Written<Link>>> + Send;
    /// Removes an edge, bumping `rev` on both ends, and writes an
    /// `unlinked` event about each end, `from`'s first, with the edge as its `before`,
    /// as [`Store::link`] does; refuses the `duplicates` edge of a task closed as
    /// `duplicate`. Without its `parent_of` edge, `to` has no rank either, and a `placed` event.
    fn unlink(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, ()>,
    ) -> impl Future<Output = StoreResult<Written<()>>> + Send;

    /// Claims a task (docs/concurrency.md, "How a claim stays atomic"), deciding with
    /// [`muster_core::decide_claim`] and writing the `last_claim` its decision
    /// carries: on a takeover, the claim taken over, as expired.
    ///
    /// A takeover writes an `expired` event, then the `claimed` event. The `expired`
    /// event's actor is the claimer, whose request ended the old claim (see "Who an
    /// event names" above); its `before` is the task with the old claim, and its
    /// `after` the task with the new one, since the task goes straight from one holder
    /// to the other and is never `open` between them.
    ///
    /// A repeat claim by the holder ([`muster_core::ClaimDecision::AlreadyYours`])
    /// extends the lease, as [`Store::renew`] would, writes no event, and answers
    /// [`ClaimMode::Fresh`] with [`Repeat::AlreadyYours`].
    ///
    /// A claim of the next ready task in a project that doesn't exist is
    /// [`Missing::Project`]; with nothing ready, [`Missing::ReadyTask`].
    ///
    /// **A claim of a task whose live run is at a `work` step records the claimer as an author**
    /// ([`muster_core::Run::add_author`]) and writes the run in the same transaction. Without
    /// it, a worker that dies and is forced past could audit its own work. A run that already
    /// has 64 other authors can't record one more, so the claim is refused, and a claim of the
    /// next ready task passes over it.
    ///
    /// **A claim of a task that serves a run bumps the served task's `rev`**, so it conflicts
    /// with a report that makes its claimer an author, or that voids its round.
    fn claim(
        &self,
        ctx: &WriteContext,
        request: ClaimRequest,
        respond: Respond<'_, ClaimGranted>,
    ) -> impl Future<Output = StoreResult<Written<ClaimGranted>>> + Send;
    /// Extends a lease or revives an expired one ([`muster_core::decide_renewal`]). A
    /// revive writes a `revived` event and the `last_claim` its decision carries
    /// (none, since that record is the live claim again), and sets the claim's
    /// `claimed_at` to its own `now` ([`muster_core::Claim::claimed_at`]).
    ///
    /// A revive at a `work` step records the holder as an author, as [`Store::claim`] does its
    /// claimer: the run may have started after the claim expired.
    fn renew(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        lease: Lease,
        respond: Respond<'_, Renewed>,
    ) -> impl Future<Output = StoreResult<Written<Renewed>>> + Send;
    /// Gives a claimed task back, with an optional note
    /// ([`muster_core::decide_holder_action`]), writing the `last_claim` the decision
    /// carries: the claim, as released. Releasing a claim the reaper already ended
    /// succeeds and marks that `last_claim` released, so a renewal still in flight
    /// can't revive it; a token that matches no claim is "lease lost".
    ///
    /// The note is written in the same commit, with the kind the request names:
    /// `rex-agent close` leaves the worker's last report as a [`NoteKind::Report`]
    /// note (docs/rex-agent-integration.md), and `musterd` passes
    /// [`NoteKind::Progress`] when the request names no kind.
    fn release(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        note: Option<NewNote>,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Closes a task ([`muster_core::decide_holder_action`]), writing the
    /// `last_claim` the decision carries: a claim it ends, or an expired last claim,
    /// becomes released. Bumps `rev` on each direct dependant. A report is also kept
    /// as a [`NoteKind::Report`] note, in the same commit, so it outlives a reopen.
    /// With `duplicate_of`, the same commit adds the missing `duplicates` edge and
    /// records its events. Even for an existing edge, the target may not be closed
    /// as a duplicate or reach the task through `duplicates`.
    ///
    /// A [`muster_core::HolderDecision::Revive`] writes a `revived` event before the
    /// `closed` one. The revived claim ends in the same commit and its lease isn't
    /// known (`last_claim` doesn't keep it), so the `revived` event's `after` names the
    /// claim's agent and epoch and has no `lease_until`; no default lease stands in.
    /// [`Store::block`] does the same.
    ///
    /// A revival at a run's `work` step, by a close or a block, records the revived claim's
    /// holder as an author, as [`Store::renew`] does: the run may have started after the claim
    /// expired, and the holder's work may be in what it goes on to check.
    ///
    /// A live run ends as `abandoned` with its task's close, and the round it awaits is void
    /// ([`Store::report_step`]); a close as `done` is refused while it is live. The close of a
    /// task that serves a run bumps the served task's `rev`, as a claim of it does.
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
    /// Reopens a closed task; `why` becomes a [`NoteKind::Progress`] note, the
    /// commit's second event about the task. Bumps `rev` on each direct dependant and
    /// child, and on the task whose run it serves, if it serves one: a spawned task whose
    /// round is void isn't reopened.
    fn reopen(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        why: String,
        respond: Respond<'_, Task>,
    ) -> impl Future<Output = StoreResult<Written<Task>>> + Send;
    /// Hides an open task from `ready` until `until`, or clears its deferral with
    /// `None`. Bumps `rev` on each direct child, whose readiness a parent's deferral
    /// decides (docs/lifecycle.md), and not on its dependants: a deferred task is still
    /// `open`, so it blocks them exactly as before.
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
    ///
    /// A `source` is written once: when the task has a note of it already, nothing is
    /// written, no event and no `rev` either, and the answer is that note, whoever wrote
    /// it and whatever `kind` and `body` say now (docs/ci-events.md, "Edits, deletions
    /// and repeats").
    fn add_note(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        kind: NoteKind,
        body: String,
        source: Option<NoteSource>,
        respond: Respond<'_, Note>,
    ) -> impl Future<Output = StoreResult<Written<Note>>> + Send;

    /// Releases every lease that ran out by `now` (the reaper), one transaction per
    /// task, so one conflict never undoes the whole pass. Each transaction reads the
    /// task again and decides with [`muster_core::decide_expiry`]. For each task the
    /// decision ends, it writes what [`Store::expire_all`] writes: `status` back to
    /// `open`, the claim removed, the `last_claim` the decision carries (the claim, as
    /// expired, so its holder can revive it by renewing), `claim_epoch` unchanged, a
    /// bumped `rev`, and an `expired` event naming the holder, at `now`, with
    /// [`muster_core::SystemActor::Reaper`] as its actor and `musterd` as its machine.
    /// A task whose lease was renewed or ended since the pass looked is skipped and
    /// not written.
    ///
    /// Returns the claims it ended, in task id order (`ORDER BY id`); empty when no
    /// lease had run out.
    fn expire_leases(
        &self,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<ExpiredLease>>> + Send;
    /// Ends every claim, live leases included (`musterd admin expire-all`, after a
    /// restore: docs/backup-and-recovery.md, step 7), **one transaction per task**. It
    /// reads which tasks are `in_progress`, then for each, in its own transaction, reads
    /// the task again and decides with [`muster_core::decide_expire_all`]. For each task
    /// the decision ends, it writes what the reaper's expiry writes: `status` back to
    /// `open`, the claim removed, the `last_claim` the decision carries (the claim, as
    /// expired, so a holder still alive revives it by renewing), `claim_epoch`
    /// unchanged, a bumped `rev`, and an `expired` event naming the holder, at `now`,
    /// with [`muster_core::SystemActor::Admin`] as its actor and `musterd` as its
    /// machine (`updated_at` is the schema's `VALUE time::now()`, the database's clock,
    /// as for every write: see "Whose clock" above). A task the decision keeps, such as
    /// one released since the list was read, is not written.
    ///
    /// Each task's expiry is atomic, its record and its event together; the whole is not.
    /// One transaction for every held task was one commit, a change set of `task`'s feed
    /// holding each of those tasks whole, which past the SDK's 64 MiB limit on a reply
    /// no reader of the feed could read (GitHub #459). A failure, such as
    /// [`StoreError::Busy`], [`StoreError::Unavailable`] or a record that breaks an
    /// invariant, ends the call at the task it failed on: the claims ended before it stay
    /// ended, the rest are as they were, and running it again ends those (a task nobody
    /// holds is kept). When any claim had ended, the failure comes as
    /// [`StoreError::ExpireAllStopped`], which names them. A claim made while it runs, on a
    /// task it has passed or that was not `in_progress` when it read the list, is a new
    /// claim, and stays; with `musterd` stopped (`--direct`), as after a restore, there is
    /// none.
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
    ///
    /// An event that doesn't decode is skipped and logged, and its change set is returned
    /// with the rest of its entries, so the notifier's cursor moves past it (see "Records
    /// that break a rule" above).
    fn changes_since(
        &self,
        since: Versionstamp,
        limit: NonZeroU32,
    ) -> impl Future<Output = StoreResult<Vec<ChangeSet>>> + Send;
    /// [`Store::changes_since`] for a reader that keeps its own [`FeedPaging`] from one read
    /// to the next: the notifier, each `GET /v1/stream`, the search index's keeper, the clock
    /// guard. `SHOW CHANGES` returns whole change sets, as many as asked for, so each of its
    /// pages asks for as many as fit a budget at the size of the largest the reader's last
    /// page held, and at most twice as many as that page held (GitHub #459).
    ///
    /// A page that fails after the read has commits, perhaps because its reply passed the
    /// SDK's limit, ends the read with those commits, as does a read that has used half its
    /// time; [`FeedPaging::cut_short`] then says so. So fewer than `limit` commits is the
    /// feed's end only when the read wasn't cut short: a reader goes on from the last commit
    /// of a read cut short as after a full one. After a failed page the reader's pages ask
    /// for one change set each until they are past where it failed, so its next read makes
    /// progress.
    ///
    /// [`Store::changes_since`] reads with paging of its own, which starts small again on
    /// every call. A store whose replies have no size limit ignores `paging`, as the default
    /// does, and is never cut short.
    fn changes_since_paged(
        &self,
        since: Versionstamp,
        limit: NonZeroU32,
        paging: &FeedPaging,
    ) -> impl Future<Output = StoreResult<Vec<ChangeSet>>> + Send {
        let _ = paging;
        self.changes_since(since, limit)
    }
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
    /// The project a repository maps to: for a remote, the project that maps an equal
    /// [`RepoRemote`](muster_core::RepoRemote) (`==`, which is [`Store::map_repo`]'s rule: the host ignoring case,
    /// the path ignoring it only on `github.com`, `gitlab.com`, `codeberg.org` and
    /// `bitbucket.org`); for a path, the project that maps that path on that machine.
    /// A remote is parsed before it gets here, so a store never compares text.
    ///
    /// # Errors
    /// [`StoreError::NotFound`] when no project maps it.
    fn project_for_repo(
        &self,
        repo: &RepoMatch,
    ) -> impl Future<Output = StoreResult<Project>> + Send;
    /// Creates a project.
    fn create_project(
        &self,
        ctx: &WriteContext,
        key: ProjectKey,
        name: ProjectName,
        respond: Respond<'_, Project>,
    ) -> impl Future<Output = StoreResult<Written<Project>>> + Send;
    /// Maps a repository to a project.
    ///
    /// **A remote maps to one project, and so does a path on one machine.** Two remotes
    /// are one when they differ only in the transport, the user, the port, a trailing
    /// `/` or `.git`, or case: always in the host, and in the path only on `github.com`,
    /// `gitlab.com`, `codeberg.org` and `bitbucket.org`, since any other host, a
    /// self-hosted server above all, may be case-sensitive. A remote arrives as a
    /// [`RepoRemote`](muster_core::RepoRemote), parsed once and refused if it isn't a remote URL, so every store
    /// compares them with `==` and none can compare text. A path is unique per machine
    /// and path, compared exactly. Mapping what is already mapped to the same project
    /// changes nothing; mapping what another project maps is refused.
    ///
    /// # Errors
    /// - [`StoreError::NotFound`] when the project doesn't exist;
    /// - [`StoreError::RepoMapped`], naming the other project, when it maps the
    ///   repository already (exit code 1, as a project that exists).
    fn map_repo(
        &self,
        ctx: &WriteContext,
        key: &ProjectKey,
        repo: RepoMatch,
        respond: Respond<'_, Project>,
    ) -> impl Future<Output = StoreResult<Written<Project>>> + Send;
    /// Adds or replaces the subscription for its agent and project. The caller names
    /// subscriber kinds only ([`Subscription::wanted`]); `musterd` subscribes the calling
    /// agent, never another.
    ///
    /// # Errors
    /// [`StoreError::NotFound`]`(`[`Missing::Project`]`)` when it names a project that
    /// doesn't exist; a subscription to every project names none.
    fn subscribe(
        &self,
        ctx: &WriteContext,
        subscription: Subscription,
        respond: Respond<'_, Subscription>,
    ) -> impl Future<Output = StoreResult<Written<Subscription>>> + Send;
    /// Adds `notices` to the calling agent's subscription to `project`, or to every project,
    /// reading it and writing it in one transaction, and returns the subscription that
    /// leaves ([`Subscription::added_to`]): the kinds it had and these, until the end it had.
    /// One the agent doesn't have, or that has lapsed at the request's time, is made, with
    /// these kinds and no end (`POST /v1/subscriptions` with `add`, docs/notices.md, "Who is
    /// told"). So of two adds at the same moment both are kept, and an add and a
    /// [`Store::subscribe`] or [`Store::unsubscribe`] leave what one order of the two would.
    /// The caller names subscriber kinds only ([`Subscription::wanted`]).
    ///
    /// # Errors
    /// [`StoreError::NotFound`]`(`[`Missing::Project`]`)` when the project doesn't exist.
    fn extend_subscription(
        &self,
        ctx: &WriteContext,
        project: Option<&ProjectKey>,
        notices: BTreeSet<NoticeKind>,
        respond: Respond<'_, Subscription>,
    ) -> impl Future<Output = StoreResult<Written<Subscription>>> + Send;
    /// Removes an agent's subscription to a project, or to every project. Removing one
    /// that doesn't exist changes nothing.
    fn unsubscribe(
        &self,
        ctx: &WriteContext,
        agent: &AgentId,
        project: Option<&ProjectKey>,
        respond: Respond<'_, ()>,
    ) -> impl Future<Output = StoreResult<Written<()>>> + Send;
    /// Every live subscription, ordered by agent, then project, every-project first.
    fn subscriptions(
        &self,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<Subscription>>> + Send;
    /// Writes notices into their recipients' inboxes, in one transaction, in the order
    /// given, each numbered from `counter:notices`, which it bumps; returns the notices
    /// written now, numbered. A notice whose recipient, kind, task and source another
    /// already has, written before or earlier in `notices`, is not written again
    /// (`notice_once`), so the notifier's overlap, or a batch a restart repeats, adds
    /// nothing (docs/notices.md, "The inbox"). That holds for a `health` notice, which
    /// names no task, too: the health timer's retry of a write that did commit adds
    /// nothing, though the schema's index can't enforce it. A notice written for an
    /// agent with a push target is owed a push until [`Store::settle_pushes`] settles it.
    /// The notifier's write (R4) alone calls this.
    ///
    /// # Errors
    /// [`StoreError::Notice`] when a notice doesn't agree with its kind
    /// ([`NewNotice::check`]); nothing is written.
    fn write_notices(
        &self,
        notices: Vec<NewNotice>,
    ) -> impl Future<Output = StoreResult<Vec<Notice>>> + Send;
    /// Raises `counter:notices` so the next notice is numbered at least `next`; never
    /// lowers it. A notifier that starts with no cursor raises it to `musterd`'s clock in
    /// Unix milliseconds, so no number issued before a restore is issued again
    /// (docs/notices.md, "Delivery guarantees").
    fn raise_notice_counter(
        &self,
        next: NoticeNumber,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// The number the next notice will be given, `counter:notices`: [`NoticeNumber::FIRST`]
    /// when none has been given. Every notice written before this read is numbered below
    /// it, and every one written after at or above it, whatever the clock says: the
    /// notifier reads it as it starts, to tell the owed pushes made before the start from
    /// those it makes itself (docs/notices.md, "Delivery guarantees").
    fn notice_counter(&self) -> impl Future<Output = StoreResult<NoticeNumber>> + Send;
    /// A page of an agent's inbox: its notices numbered after [`InboxQuery::after`], or
    /// after its read position, oldest first, at most [`InboxQuery::limit`], with its
    /// read position and whether more follow. An agent with no notices, or none the store
    /// has seen, has an empty inbox and has read nothing. It moves nothing: reading and
    /// advancing are two operations, so a client can look without marking anything read.
    fn inbox(&self, query: &InboxQuery) -> impl Future<Output = StoreResult<Inbox>> + Send;
    /// Advances the calling agent's read position through `through`, if that is past
    /// it, and returns the position, which only moves forward (docs/data-model.md).
    ///
    /// # Errors
    /// [`StoreError::NoticeUnwritten`] for a number no notice has had yet, at or beyond
    /// `counter:notices` (exit 1).
    fn mark_inbox_read(
        &self,
        ctx: &WriteContext,
        through: NoticeNumber,
        respond: Respond<'_, NoticeNumber>,
    ) -> impl Future<Output = StoreResult<Written<NoticeNumber>>> + Send;
    /// Sets the calling agent's push target, or clears it with `None`, so its notices
    /// only wait in its inbox; returns what it is now. An agent sets only its own. Whether
    /// a webhook's name is one `musterd.toml` defines is `musterd`'s to check, before this.
    fn set_push(
        &self,
        ctx: &WriteContext,
        target: Option<PushTarget>,
        respond: Respond<'_, Option<PushTarget>>,
    ) -> impl Future<Output = StoreResult<Written<Option<PushTarget>>>> + Send;
    /// Sets the calling agent's push target to `target` only if it has none, checking and
    /// setting in one transaction, and returns the target in force afterwards: `target`
    /// when it had none, else the one it had, unchanged (`POST /v1/push` with `if_unset`,
    /// docs/notices.md, "Push adapters"). So a target another request sets at the same
    /// moment is never overwritten: whichever commits second finds it. None only for an
    /// agent the store hasn't seen, which `set_push` doesn't set either. Whether a
    /// webhook's name is one `musterd.toml` defines is `musterd`'s to check, before this.
    fn set_push_if_unset(
        &self,
        ctx: &WriteContext,
        target: PushTarget,
        respond: Respond<'_, Option<PushTarget>>,
    ) -> impl Future<Output = StoreResult<Written<Option<PushTarget>>>> + Send;
    /// An agent's push target; none when it has none, or the store hasn't seen it.
    fn push_target(
        &self,
        agent: &AgentId,
    ) -> impl Future<Output = StoreResult<Option<PushTarget>>> + Send;
    /// Deletes `request` records written before `before` (24 hours ago); returns how
    /// many.
    fn purge_requests(&self, before: Timestamp) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Deletes notices created before `before` (30 days ago: [`NOTICE_RETENTION`]); returns
    /// how many. The reaper's cleanup alone calls it (docs/notices.md, "The inbox").
    fn purge_notices(&self, before: Timestamp) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Deletes the compact feed's copies of events recorded before `before` (30 days ago:
    /// [`FEED_COPY_RETENTION`]), some at a time, each batch in a transaction of its own;
    /// returns how many. The events stay, and so does the feed: its readers read the change
    /// feed, never the copies, so they lose nothing (GitHub #620). The cleanup alone calls it.
    /// A store whose feed has no copies deletes none.
    fn purge_feed_copies(&self, before: Timestamp)
    -> impl Future<Output = StoreResult<u64>> + Send;
    /// The agents that owe a push, each once, in id order, with the lowest number and
    /// earliest creation time of their owed notices:
    /// the recipients of the notices whose push is still owed, which the notifier's sweep
    /// retries (docs/notices.md, "Delivery guarantees"). One read of the owed notices alone,
    /// however many notices the inboxes hold. A notice is owed from its write, when its
    /// recipient has a push target then ([`Store::write_notices`]), until
    /// [`Store::settle_pushes`] records it done or given up.
    fn owing_recipients(&self) -> impl Future<Output = StoreResult<Vec<Owing>>> + Send;
    /// Up to `limit` of `agent`'s notices whose push is still owed, numbered after `after`,
    /// in number order: a page of what the notifier retries ([`Store::owing_recipients`]).
    /// It reads `agent`'s inbox from `after` on, never another agent's, so a read from just
    /// before [`Owing::first`] reads what is owed and what was written after it.
    fn pending_pushes(
        &self,
        agent: &AgentId,
        after: NoticeNumber,
        limit: NonZeroU32,
    ) -> impl Future<Output = StoreResult<Vec<PendingPush>>> + Send;
    /// Records how a push of `agent`'s notices `numbers` ended. Only notices still owed
    /// change: a number that isn't, or that no notice has, is passed over.
    fn settle_pushes(
        &self,
        agent: &AgentId,
        numbers: &[NoticeNumber],
        settled: PushSettled,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// How many notices' pushes are owed, and the count and latest time per recipient
    /// of pushes given up at or after `since`.
    fn push_backlog(
        &self,
        since: Timestamp,
    ) -> impl Future<Output = StoreResult<PushBacklog>> + Send;
    /// The agents that aren't retired and have unread notices, in id order, with each
    /// one's push target and latest request: what `muster_inbox_unread` and
    /// `muster doctor`'s `unread_inboxes` read (docs/operations.md, "Quiet failures").
    ///
    /// Stores without agent records return `None`.
    fn unread_inboxes(&self) -> impl Future<Output = StoreResult<Option<Vec<UnreadInbox>>>> + Send {
        async { Ok(None) }
    }
    /// Marks retired the agents unseen since `before` (30 days ago); their rows stay.
    fn retire_agents(
        &self,
        before: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<AgentId>>> + Send;
    /// The agents recorded, in id order (machine, then name), each as its record holds it:
    /// those not retired, or every one (`GET /v1/agents`, docs/cli-and-api.md). It reads
    /// only the `agent` table, so it says nothing of claims.
    fn agents(&self, scope: AgentScope) -> impl Future<Output = StoreResult<Vec<Agent>>> + Send;
    /// Records an agent on its first request and refreshes `last_seen` at most every
    /// minute.
    fn touch_agent(
        &self,
        report: AgentReport<'_>,
        now: Timestamp,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Keeps `reading` as a sample of the calling agent's machine, the machine of its
    /// token, at [`WriteContext::now`], `musterd`'s clock, and returns the sample
    /// (`POST /v1/machines`, GitHub #227). A sample of the same machine at the same instant
    /// is replaced. Whether `reading` holds figures that can be is `musterd`'s to check,
    /// before this ([`muster_core::MachineReading::check`]).
    fn record_machine_sample(
        &self,
        ctx: &WriteContext,
        reading: MachineReading,
        respond: Respond<'_, MachineSample>,
    ) -> impl Future<Output = StoreResult<Written<MachineSample>>> + Send;
    /// Every machine's samples taken at or after `since`, by machine, then oldest first
    /// (`GET /v1/machines`).
    fn machine_samples(
        &self,
        since: Timestamp,
    ) -> impl Future<Output = StoreResult<Vec<MachineSample>>> + Send;
    /// Deletes the samples taken before `before` (six hours ago:
    /// [`MachineSample::RETENTION`]); returns how many. The reaper's cleanup alone calls it.
    fn purge_machine_samples(
        &self,
        before: Timestamp,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_ends_with_the_item_that_reaches_the_budget() {
        let b = |n| NonZeroU64::new(n).unwrap();
        // Before each item the total is under 10: 0, 4, 8; then 12 is past it.
        assert_eq!(within_bytes([4, 4, 4, 4], b(10)), 3);
        // Reaching the budget exactly ends the page there too.
        assert_eq!(within_bytes([5, 5, 5], b(10)), 2);
        // The first item always fits, however large.
        assert_eq!(within_bytes([1000, 1], b(10)), 1);
        assert_eq!(within_bytes([], b(10)), 0);
        assert_eq!(within_bytes([0; 7], b(1)), 7);
        assert_eq!(within_bytes([u64::MAX, u64::MAX], b(u64::MAX)), 1);
    }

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
            (StoreError::DuplicateOutcome, BadInput),
            (
                StoreError::DuplicateTarget {
                    target: "uwb-1".parse().unwrap(),
                    original: "uwb-2".parse().unwrap(),
                },
                BadInput,
            ),
            (
                StoreError::DuplicateTargetWithoutEdge("uwb-1".parse().unwrap()),
                BadInput,
            ),
            (StoreError::DuplicateCycle, BadInput),
            (StoreError::DuplicateEdgeKept, BadInput),
            (StoreError::ProjectExists(key.clone()), BadInput),
            (StoreError::RepoMapped(key), BadInput),
            (StoreError::LinkExists, BadInput),
            (StoreError::Link(muster_core::LinkError::ToItself), BadInput),
            (StoreError::Cycle, BadInput),
            (StoreError::SecondParent, BadInput),
            (StoreError::Busy, Busy),
            // The cause's.
            (
                StoreError::ExpireAllStopped {
                    ended: Vec::new(),
                    source: Box::new(StoreError::Busy),
                },
                Busy,
            ),
            (StoreError::KeyReused, BadInput),
            (StoreError::from(RoadmapError::NoChange), BadInput),
            (
                StoreError::from(RoadmapError::NoTask("uwb-1".parse().unwrap())),
                NotFound,
            ),
            (
                StoreError::from(RoadmapError::Held {
                    task: "uwb-1".parse().unwrap(),
                    holder: "mac:w1".parse().unwrap(),
                }),
                AlreadyClaimed,
            ),
            (StoreError::NoticeUnwritten(NoticeNumber::new(7)), BadInput),
            (StoreError::Notice(NoticeShape::HealthWithTask), Internal),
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
