//! Query parameters of `/v1`'s reads, and response bodies other than the views.

use core::fmt;
use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    AgentId, BlockedOn, ClaimEpoch, ClaimMode, ClaimToken, DisplayStatus, InboxWait, Lease,
    NoticeNumber, ProjectKey, PushTarget, RenewMode, Repeat, SearchField, SearchText, Status,
    TaskId, TaskKind, Title,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::Growing;
use crate::body::ImportFormat;
use crate::schema;
use crate::view::{
    AgentView, HistoryView, LinkView, NoteView, NoticeView, ProjectView, SubscriptionView, TaskView,
};

/// `GET /v1/ready`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ReadyParams {
    /// One project, or every project.
    #[param(value_type = Option<schema::ProjectKeyParam>, inline)]
    pub project: Option<muster_core::ProjectKey>,
    /// Only tasks with all of these labels; repeat the parameter for each.
    #[serde(default)]
    pub label: Vec<String>,
    /// At most this many; 20 when absent.
    #[param(value_type = Option<u32>, minimum = 1)]
    pub limit: Option<NonZeroU32>,
    /// List by this order instead of by priority, then age: `roadmap`, which needs a `project`.
    /// Not built yet, and refused until it is (exit 1).
    #[param(value_type = Option<crate::PickOrder>, inline)]
    pub by: Option<crate::PickOrder>,
}

/// The most tasks `list` or `search` may return in one answer.
pub const MAX_TASKS: NonZeroU32 = NonZeroU32::new(500).unwrap();

/// A request for more tasks than one answer may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("limit is at most {MAX_TASKS}")]
pub struct TaskLimitExceeded;

/// Checks the limit for the list route and the search CLI. The search route
/// accepts larger requests and returns at most [`MAX_TASKS`] hits.
///
/// # Errors
/// [`TaskLimitExceeded`] for a limit above 500.
pub fn check_task_limit(limit: Option<NonZeroU32>) -> Result<(), TaskLimitExceeded> {
    if limit.is_some_and(|n| n > MAX_TASKS) {
        return Err(TaskLimitExceeded);
    }
    Ok(())
}

/// `GET /v1/tasks`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ListParams {
    /// One project, or every project.
    #[param(value_type = Option<schema::ProjectKeyParam>, inline)]
    pub project: Option<muster_core::ProjectKey>,
    /// Any of these statuses; every status when absent. Repeat for each.
    #[serde(default)]
    #[param(value_type = Vec<schema::StatusParam>, inline)]
    pub status: BTreeSet<Status>,
    /// Only tasks with all of these labels; repeat for each.
    #[serde(default)]
    pub label: Vec<String>,
    /// Only tasks this agent holds (`muster list --mine` sends its own agent).
    #[param(value_type = Option<schema::AgentIdParam>, inline)]
    pub claimed_by: Option<AgentId>,
    /// At most this many; 100 when absent. More than 500 is refused.
    #[param(value_type = Option<u32>, minimum = 1, maximum = 500)]
    pub limit: Option<NonZeroU32>,
    /// Only tasks after this one, in id order: the `next` of the page before.
    #[param(value_type = Option<schema::TaskIdParam>, inline)]
    pub after: Option<TaskId>,
}

/// `GET /v1/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct SearchParams {
    /// The words to find in titles, bodies and notes: a task matches only when every
    /// word appears somewhere in it, in any combination of those fields. Stopwords
    /// such as `the` and `in` are ignored. Empty or blank text, text with no letter or
    /// digit, text of stopwords alone, and text of more than 64 words or 4,096 bytes are
    /// refused (exit 1).
    #[param(value_type = String, min_length = 1)]
    pub q: SearchText,
    /// One project, or every project.
    #[param(value_type = Option<schema::ProjectKeyParam>, inline)]
    pub project: Option<muster_core::ProjectKey>,
    /// At most this many hits, default 20. The server accepts larger limits but returns at most 500 hits.
    #[param(value_type = Option<u32>, minimum = 1)]
    pub limit: Option<NonZeroU32>,
    /// Take `q` as a title, and find the tasks of `project`, which is then required, with a
    /// similar one: those `POST /v1/tasks` would name for a new task with that title, up to
    /// `limit` and never more than 50, the most similar first. Each hit's `matched` is `title`.
    #[serde(default)]
    pub similar: bool,
}

/// The most notes, or events, one answer of `GET /v1/tasks/{id}` holds, and how many it
/// holds when the request names no limit.
pub const MAX_HISTORY: NonZeroU32 = NonZeroU32::new(500).unwrap();

/// `GET /v1/tasks/{id}`. Its notes and events come in pages, each with a limit and a cursor of
/// its own; a page is cut by its text as well as by its limit, at 4 MiB of characters, and
/// holds an entry whenever one is left.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ShowParams {
    /// Include the task's events.
    #[serde(default)]
    pub events: bool,
    /// Include the task's notes.
    #[serde(default)]
    pub notes: bool,
    /// With `events`, at most this many of them; 500 when absent, 500 at most.
    #[param(value_type = Option<u32>, minimum = 1, maximum = 500)]
    pub events_limit: Option<NonZeroU32>,
    /// With `events`, continue after this cursor (a previous answer's `events_next`).
    pub events_after: Option<String>,
    /// With `notes`, at most this many of them; 500 when absent, 500 at most.
    #[param(value_type = Option<u32>, minimum = 1, maximum = 500)]
    pub notes_limit: Option<NonZeroU32>,
    /// With `notes`, continue after this cursor (a previous answer's `notes_next`).
    pub notes_after: Option<String>,
    /// With `notes`, give the text of the notes from outside (kind `outside`), which is
    /// withheld otherwise. Only a person may ask.
    #[serde(default)]
    pub outside: bool,
}

/// `GET /v1/tasks/{id}/graph`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct GraphParams {
    /// How many hops; 3 when absent.
    #[param(value_type = Option<u32>, minimum = 1)]
    pub depth: Option<NonZeroU32>,
}

/// `GET /v1/projects/{key}/graph`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ProjectGraphParams {
    /// The display statuses of the project's tasks to start from; `claimed`, `on_person` and
    /// `ready` when absent. Repeat for each. `closed` is refused.
    #[serde(default)]
    #[param(value_type = Vec<schema::FrontierParam>, inline)]
    pub frontier: BTreeSet<DisplayStatus>,
    /// How many `blocks` links away from those the tasks go, either way; 2 when absent, and
    /// more than 6 is refused.
    #[param(value_type = Option<u32>, minimum = 0, maximum = 6)]
    pub hops: Option<u8>,
}

/// `GET /v1/events`: every task's history, in commit order.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct EventsParams {
    /// Continue after this cursor (the previous page's `next`).
    pub after: Option<String>,
    /// At most this many; 100 when absent, 1000 at most.
    #[param(value_type = Option<u32>, minimum = 1, maximum = 1000)]
    pub limit: Option<NonZeroU32>,
}

/// `POST /v1/import`'s query.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ImportParams {
    /// The file's format; `muster` when absent.
    #[serde(default)]
    #[param(value_type = Option<ImportFormat>, inline)]
    pub from: ImportFormat,
    /// The project to create from a `beads` or `markdown` file, which names none: required
    /// for these, and refused for `muster`, whose file names its projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[param(value_type = Option<schema::ProjectKeyParam>, inline)]
    pub project: Option<ProjectKey>,
}

/// `DELETE /v1/subscriptions`'s query: which of the calling agent's subscriptions to
/// remove.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct UnsubscribeParams {
    /// The project whose subscription ends; the one for every project when absent.
    #[param(value_type = Option<schema::ProjectKeyParam>, inline)]
    pub project: Option<muster_core::ProjectKey>,
}

/// `GET /v1/inbox`: the calling agent's notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct InboxParams {
    /// The notices numbered after this one; after the agent's read position when absent.
    #[param(value_type = Option<schema::NoticeNumberParam>, inline)]
    pub after: Option<NoticeNumber>,
    /// With no notice to answer, hold the request until one is written or this runs out:
    /// humantime text up to `60s`; no wait when absent.
    #[param(value_type = Option<schema::InboxWaitParam>, inline)]
    pub wait: Option<InboxWait>,
}

/// `GET /v1/inbox`'s answer: a page of the calling agent's inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct InboxPage {
    /// The notices, oldest first, at most 100.
    pub notices: Vec<NoticeView>,
    /// The agent's read position: the number of the last notice it read, 0 for none.
    /// Reading the inbox doesn't move it.
    #[schema(schema_with = schema::notice_number)]
    pub read: NoticeNumber,
    /// Whether more notices follow the last one here.
    pub more: bool,
}

/// `POST /v1/inbox/read`'s answer: the read position, which only moves forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct InboxPosition {
    /// The number of the last notice the agent read, 0 for none.
    #[schema(schema_with = schema::notice_number)]
    pub read: NoticeNumber,
}

/// `GET` and `POST /v1/push`'s answer, and what `muster push --off` prints: the calling
/// agent's push target, absent when its notices only wait in its inbox. After a `POST` with
/// `if_unset`, it is the target in force, which may be one the agent had already.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PushView {
    /// `rex` or `webhook:<name>`; absent for none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::push_target_view, required = false)]
    pub target: Option<Growing<PushTarget>>,
}

/// What a `muster` webhook is sent: one recipient's notices, as `GET /v1/inbox` shows
/// them, signed in `Muster-Signature` (docs/notices.md, "Webhook formats"). The
/// document's `webhooks` name it `noticesPushed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct NoticeBatch {
    /// The recipient.
    #[schema(schema_with = schema::agent_id)]
    pub agent: AgentId,
    /// Its notices, oldest first.
    pub notices: Vec<NoticeView>,
}

/// `GET /v1/search`'s answer: one hit per task that has every word of the query
/// somewhere in its title, body or notes, ranked by its summed BM25 score, highest
/// first, then by id. The ranking is tested only against SurrealDB (roadmap S6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SearchResults {
    /// The hits, best first.
    pub hits: Vec<SearchHitView>,
}

/// One task a search found. A task found only through its notes is shown as the
/// task, once, however many of its notes matched, with `matched` saying so.
/// `matched` lists the fields in which any word was found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SearchHitView {
    /// The task, without its claim token.
    pub task: TaskView,
    /// Where it matched.
    #[schema(schema_with = schema::search_fields)]
    pub matched: BTreeSet<Growing<SearchField>>,
}

/// A list of tasks: `ready` and `list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TaskList {
    /// The tasks, without claim tokens.
    pub tasks: Vec<TaskView>,
    /// `list` only, and only when more tasks follow: the last task of this page. Send it as
    /// `after` for the next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id)]
    pub next: Option<TaskId>,
}

/// `GET /v1/tasks/{id}`: one task with its links, and its notes and history when
/// asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TaskDetail {
    /// The task.
    pub task: TaskView,
    /// Its edges, both directions.
    pub links: Vec<LinkView>,
    /// Its notes, in commit order, when asked for: the page from `notes_after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<Vec<NoteView>>,
    /// Its events, in commit order, when asked for: the page from `events_after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<HistoryView>>,
    /// Only when more notes follow this page: send it as `notes_after` for the next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_next: Option<String>,
    /// Only when more events follow this page: send it as `events_after` for the next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_next: Option<String>,
    /// Where the task is in its project's roadmap; absent when it isn't in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub place: Option<crate::PlaceView>,
}

/// `GET /v1/tasks/{id}/graph`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Graph {
    /// The task at the root.
    #[schema(schema_with = schema::task_id)]
    pub root: TaskId,
    /// The root and every task a link names, in id order.
    pub tasks: Vec<GraphTask>,
    /// The `blocks` and `parent_of` edges within the depth asked for, up from the root (what
    /// blocks it, its parent, and so on) and down from it (what it blocks, its children, and
    /// so on).
    pub links: Vec<LinkView>,
    /// True when the walk omitted edges to stay within 512 tasks (root included) or 2048 links.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// A task of a [`Graph`]: what a tree or a picture needs, without its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GraphTask {
    /// The id.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// The title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// The kind.
    #[schema(schema_with = schema::kind)]
    pub kind: Growing<TaskKind>,
    /// The status.
    #[schema(schema_with = schema::status)]
    pub status: Growing<Status>,
    /// Who holds it, when it is claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::agent_id, required = false)]
    pub claimed_by: Option<AgentId>,
    /// What it waits on, when it is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::blocked_on, required = false)]
    pub blocked_on: Option<Growing<BlockedOn>>,
}

/// `GET /v1/projects/{key}/graph`: the project's tasks on the frontier asked for, those within
/// the hops asked for of one, in any project, and the parents of all of those, theirs, and so
/// on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProjectGraph {
    /// The project.
    #[schema(schema_with = schema::project_key)]
    pub project: ProjectKey,
    /// The tasks, in id order: at most 2048, the open ones first, then the parents, then the
    /// closed, the nearest and then the latest changed first.
    pub tasks: Vec<ProjectGraphTask>,
    /// Every `blocks` edge between two of the tasks, and the `parent_of` edge that arrives at
    /// each: at most 8192, those between open tasks first.
    pub links: Vec<LinkView>,
    /// True when open tasks, or links between open tasks, may be missing: they didn't fit,
    /// the project has more than 2048 open tasks, a task has more than 8192 `blocks` links one
    /// way, a count went past as many tasks, or links, again, or time ran out. A
    /// `downstream_open` may then be low. A graph cut because time ran out can be cut elsewhere
    /// the next time, though the project hasn't changed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// True when a chain through other projects took more reads, or more time, than it may. A
    /// `downstream_open` may then be low, but no task or link is missing for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chains_truncated: bool,
    /// True when closed tasks or their links may have been left out, and with them open tasks
    /// that only a closed one leads to. No `downstream_open` is low for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed_truncated: bool,
}

/// A task of a [`ProjectGraph`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProjectGraphTask {
    /// The id.
    #[schema(schema_with = schema::task_id)]
    pub id: TaskId,
    /// The title.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// The kind.
    #[schema(schema_with = schema::kind)]
    pub kind: Growing<TaskKind>,
    /// The status.
    #[schema(schema_with = schema::status)]
    pub status: Growing<Status>,
    /// The state a supervisor reasons with: the status, with the open tasks told apart by the
    /// server's readiness rule and the blocked by whether a person is what they wait on.
    #[schema(schema_with = schema::display_status)]
    pub display: Growing<DisplayStatus>,
    /// Who holds it, when it is claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::agent_id, required = false)]
    pub claimed_by: Option<AgentId>,
    /// What it waits on, when it is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::blocked_on, required = false)]
    pub blocked_on: Option<Growing<BlockedOn>>,
    /// How many open tasks it blocks, directly or through other open tasks, in any project,
    /// here or not; 0 for a closed task.
    pub downstream_open: u32,
    /// Of an epic, how much of it is closed; absent for another task, and for an epic with too
    /// many subtasks to count, or more than there was time to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub subtasks: Option<SubtaskCounts>,
}

/// The tasks whose nearest epic is this one, epics aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SubtaskCounts {
    /// How many are closed.
    pub closed: u32,
    /// How many there are.
    pub total: u32,
}

/// `GET /v1/events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct EventPage {
    /// The events, in commit order.
    pub events: Vec<HistoryView>,
    /// The cursor to continue from, when there may be more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// One item of `GET /v1/stream` (`text/event-stream`): one event of one change set. The
/// SSE `id` is the item's `cursor`, which a standard SSE client sends back as
/// `Last-Event-ID`, and which resumes the stream; the event's own id is `entry.id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StreamItem {
    /// Where the change feed stands after this change: its change set's versionstamp and the
    /// event's place in it, `<stamp>.<index>`.
    pub cursor: String,
    /// The change.
    pub entry: HistoryView,
}

/// A granted claim: the only response that carries a token, and only to the claimer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ClaimResponse {
    /// The task.
    #[schema(schema_with = schema::task_id)]
    pub task: TaskId,
    /// The claim token.
    #[schema(schema_with = schema::token)]
    pub token: ClaimToken,
    /// The claim's epoch.
    #[schema(value_type = u32)]
    pub epoch: ClaimEpoch,
    /// The end of the lease.
    #[schema(schema_with = schema::timestamp)]
    pub lease_until: Timestamp,
    /// How long the lease is: the length asked for, or the server's default.
    #[schema(schema_with = schema::lease)]
    pub lease: Lease,
    /// Whether it took an open task or an expired lease.
    #[schema(schema_with = schema::claim_mode)]
    pub mode: ClaimMode,
    /// Whether it was new or the caller's own, renewed and returned again.
    #[schema(schema_with = schema::repeat)]
    pub repeat: Repeat,
}

/// A renewed lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RenewResponse {
    /// The new end of the lease.
    #[schema(schema_with = schema::timestamp)]
    pub lease_until: Timestamp,
    /// How long the lease is: the length asked for, or the server's default.
    #[schema(schema_with = schema::lease)]
    pub lease: Lease,
    /// Whether the lease was extended or an expired claim revived.
    #[schema(schema_with = schema::renew_mode)]
    pub mode: RenewMode,
}

/// `GET /v1/projects`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProjectList {
    /// Every project.
    pub projects: Vec<ProjectView>,
}

/// `GET /v1/subscriptions` (`muster watch --show`): the calling agent's own live
/// subscriptions, never another agent's, the subscription to every project first, then by
/// project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SubscriptionList {
    /// Each subscription: its project (none for every project), the notices it wants and
    /// when it lapses.
    pub subscriptions: Vec<SubscriptionView>,
}

/// `GET /v1/agents` (`muster agents`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct AgentsParams {
    /// List the agents marked retired too (unseen for 30 days); only those not retired
    /// when absent.
    #[serde(default)]
    pub retired: bool,
}

/// `GET /v1/agents`'s answer: the agents Muster has recorded, every machine's, in id
/// order (machine, then name), each with the tasks it holds now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AgentList {
    /// Each agent.
    pub agents: Vec<AgentView>,
}

/// `POST /v1/import`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ImportReport {
    /// Tasks created.
    #[schema(schema_with = schema::count)]
    pub tasks: u32,
    /// Edges created; each passed the cycle check.
    #[schema(schema_with = schema::count)]
    pub links: u32,
    /// Notes created.
    #[schema(schema_with = schema::count)]
    pub notes: u32,
    /// Procedure definitions created: one the database already held, or an earlier line of the
    /// file gave, isn't counted. Absent from a server that doesn't count them.
    #[serde(default)]
    #[schema(schema_with = schema::count, required = false)]
    pub procedures: u32,
    /// Links left out because a task in another project hasn't been imported yet.
    #[serde(default)]
    pub skipped_links: Vec<LinkView>,
    /// Tasks whose rank, their place among their siblings, was left out because no task they are
    /// under was imported or is here. The other project's file doesn't bring it back. Absent when
    /// there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(schema_with = schema::skipped_ranks, required = false)]
    pub skipped_ranks: Vec<TaskId>,
    /// What a Beads file or a Markdown plan holds that wasn't imported, in words, each with
    /// its line where it has one. Absent when there is nothing, as for a Muster export.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
}

/// One line of `GET /v1/export` (`application/x-ndjson`), and of a Muster import: a view
/// with a `record` field naming which. The view is open, as every view is, so a line from
/// a newer Muster reads here with the fields this version doesn't know ignored, and a
/// value of a set that grew kept as [`Growing::Unknown`], which an import can't
/// store and must refuse.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case", tag = "record")]
pub enum ExportLine {
    /// A project.
    Project(ProjectView),
    /// A task, without tokens.
    Task(Box<TaskView>),
    /// An edge.
    Link(LinkView),
    /// A note.
    Note(NoteView),
    /// A versioned procedure definition, opt-in for older clients.
    Procedure(Box<crate::ProcedureView>),
    /// A record added by a newer server, retained for export.
    #[serde(untagged, skip_deserializing)]
    Unknown(serde_json::Map<String, serde_json::Value>),
}

impl<'de> Deserialize<'de> for ExportLine {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let fields = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let tag = fields
            .get("record")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| D::Error::custom("expected an export record name"))?;
        match tag {
            "project" => serde_json::from_value(fields.into()).map(Self::Project),
            "task" => serde_json::from_value(fields.into()).map(Self::Task),
            "link" => serde_json::from_value(fields.into()).map(Self::Link),
            "note" => serde_json::from_value(fields.into()).map(Self::Note),
            "procedure" => serde_json::from_value(fields.into()).map(Self::Procedure),
            _ => return Ok(Self::Unknown(fields)),
        }
        .map_err(D::Error::custom)
    }
}

/// `GET /v1/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServerStatus {
    /// The API's major version.
    pub api_version: u16,
    /// The schema version, the newest migration applied.
    pub schema_version: u32,
    /// `musterd`'s version.
    pub server_version: String,
    /// SurrealDB's version.
    pub surrealdb_version: String,
    /// The oldest CLI version this server supports.
    pub min_cli_version: String,
    /// `musterd`'s clock, for the skew check.
    #[schema(schema_with = schema::timestamp)]
    pub now: Timestamp,
    /// How much lease is left when a holder gets a `lease_expiring` notice (`[leases]
    /// warn_before`), humantime text such as `5m`. Absent from a server older than this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::lease_warn_before, required = false)]
    pub lease_warn_before: Option<String>,
}

/// How a doctor check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckLevel {
    /// Fine.
    Ok,
    /// Worth a look; `muster doctor` still exits 0.
    Warn,
    /// Broken; `muster doctor` exits non-zero.
    Fail,
}

/// The checks `musterd` runs for `muster doctor` (docs/operations.md, "Health and
/// observability"). The CLI adds its own reachability, version, clock-skew and
/// down-server checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DoctorCheck {
    /// SurrealDB answers a read within 500 ms, as `/readyz` checks, with its version
    /// (docs/operations.md, "Health and observability").
    Database,
    /// The schema is at the version this `musterd` expects (docs/operations.md, "Health
    /// and observability").
    Schema,
    /// Live `INFO FOR DB` and `INFO FOR TABLE` definitions match what this `musterd`'s
    /// schema version expects, repeating the startup check (docs/operations.md, "Health
    /// and observability").
    SchemaDefinitions,
    /// Claims held by agents that are retired, were never seen, or are unseen for over a minute
    /// longer than the claim's own lease (docs/operations.md, "Health and observability").
    StaleClaims,
    /// Age of the newest hourly export, from its manifest (docs/operations.md, "Health
    /// and observability").
    HourlyExport,
    /// The newest manifest's `restore-test` result and the age of the last passed
    /// restore test (docs/operations.md, "Health and observability").
    RestoreTest,
    /// Age of the last verified copy on the P7, from its receipt (docs/operations.md,
    /// "Health and observability").
    P7Copy,
    /// Age of the last passed weekly decrypt drill, from the P7 receipt
    /// (docs/operations.md, "Health and observability").
    Drill,
    /// Free disk space on the server host (docs/operations.md, "Health and
    /// observability").
    DiskFree,
    /// Systemd user lingering for the `musterd` user (`loginctl show-user ... -p Linger`)
    /// (docs/operations.md, "Health and observability").
    Lingering,
    /// Whether the server clock is behind the newest change-feed versionstamp
    /// (`muster_core::check_clock`), which refuses writes (docs/operations.md, "Health
    /// and observability").
    ClockFeed,
    /// Whether any allowed Tailscale node's key has an expiry, checked via `LocalAPI` in
    /// `tailscale` mode (docs/operations.md, "Health and observability").
    TailscaleKeys,
    /// Commit conflicts over the last hour (docs/operations.md, "Health and
    /// observability").
    ConflictRate,
    /// Token-shaped strings in text written since the last scan (docs/operations.md,
    /// "Health and observability").
    SecretScan,
    /// Hourly p95 server latency for `ready` and `show` against N2's 50 ms target
    /// (docs/operations.md, "Latency against N2 and N3").
    ReadLatency,
    /// Hourly p99 server latency for `ready` and `show` against the 100 ms warning
    /// threshold (docs/operations.md, "Latency against N2 and N3").
    ReadLatencyP99,
    /// Hourly p95 server latency for `claim` and `close` against N3's 100 ms target
    /// (docs/operations.md, "Latency against N2 and N3").
    WriteLatency,
    /// Hourly p99 server latency for `claim` and `close` against the 200 ms warning
    /// threshold (docs/operations.md, "Latency against N2 and N3").
    WriteLatencyP99,
    /// Hourly p95 lag from a commit's versionstamp to its notice written in an inbox
    /// (docs/operations.md, "Quiet failures").
    NotifierLag,
    /// Hourly p99 lag from a commit's versionstamp to its notice written in an inbox
    /// (docs/operations.md, "Quiet failures").
    NotifierLagP99,
    /// How long the oldest commit to `task` or `event` has waited for the notifier's
    /// saved cursor to pass it (docs/operations.md, "Quiet failures").
    NotifierCursor,
    /// Unread notice depth for recently active agents without a push target
    /// (docs/operations.md, "Quiet failures").
    UnreadInboxes,
    /// Age of the reaper's last successful pass against four reaper intervals and
    /// `[leases] warn_before` (docs/operations.md, "Quiet failures").
    Reaper,
    /// Store calls that hit the 2-second deadline over the last hour
    /// (docs/operations.md, "Quiet failures").
    StoreDeadline,
    /// `musterd` and SurrealDB working-set memory against their N9 limits
    /// (docs/operations.md, "Memory").
    Memory,
    /// Automatic systemd restarts of `musterd` and `muster-surreal` within the last
    /// hour, naming `oom-kill` where the journal reports it (docs/operations.md,
    /// "Restarts").
    Restarts,
    /// Hourly failed, timed-out or paused batches per webhook and sustained `rex`
    /// push failures per destination machine (docs/operations.md, "Quiet failures").
    PushFailures,
    /// Notices whose push is still owed, and those whose push the notifier gave up in the
    /// last 24 hours, after five tries or a day (docs/operations.md, "Quiet failures").
    PendingPushes,
    /// Whether at least one live subscription names `health` so health notices reach a
    /// subscriber (docs/operations.md, "Health and observability").
    HealthWatch,
    /// Machines whose samples show CPU, memory, disk or GPU memory strained for the last
    /// 10 minutes (`muster_core::assess_machine`; docs/operations.md, "Machines").
    MachinePressure,
    /// Age of the last monthly full-text table compaction (`ALTER TABLE task/note COMPACT`),
    /// from `compaction.json` in the export directory (docs/operations.md, "Health and
    /// observability").
    Compaction,
    /// Whether a run has waited over 15 minutes at a step that names `checks` while none of
    /// the reporters `[health] reporters` lists was seen (docs/ci-events.md, "When it goes
    /// wrong").
    Reporters,
}

impl DoctorCheck {
    /// The check's wire name in `/v1/doctor` and health notices, such as `notifier_lag`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Database => "database",
            Self::Schema => "schema",
            Self::SchemaDefinitions => "schema_definitions",
            Self::StaleClaims => "stale_claims",
            Self::HourlyExport => "hourly_export",
            Self::RestoreTest => "restore_test",
            Self::P7Copy => "p7_copy",
            Self::Drill => "drill",
            Self::DiskFree => "disk_free",
            Self::Lingering => "lingering",
            Self::ClockFeed => "clock_feed",
            Self::TailscaleKeys => "tailscale_keys",
            Self::ConflictRate => "conflict_rate",
            Self::SecretScan => "secret_scan",
            Self::ReadLatency => "read_latency",
            Self::ReadLatencyP99 => "read_latency_p99",
            Self::WriteLatency => "write_latency",
            Self::WriteLatencyP99 => "write_latency_p99",
            Self::NotifierLag => "notifier_lag",
            Self::NotifierLagP99 => "notifier_lag_p99",
            Self::NotifierCursor => "notifier_cursor",
            Self::UnreadInboxes => "unread_inboxes",
            Self::Reaper => "reaper",
            Self::StoreDeadline => "store_deadline",
            Self::Memory => "memory",
            Self::Restarts => "restarts",
            Self::PushFailures => "push_failures",
            Self::PendingPushes => "pending_pushes",
            Self::HealthWatch => "health_watch",
            Self::MachinePressure => "machine_pressure",
            Self::Compaction => "compaction",
            Self::Reporters => "reporters",
        }
    }
}

impl fmt::Display for DoctorCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One doctor result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CheckResult {
    /// The check.
    #[schema(value_type = DoctorCheck)]
    pub check: Growing<DoctorCheck>,
    /// How it came out.
    pub level: CheckLevel,
    /// What was found, in words.
    pub detail: String,
}

/// `GET /v1/doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DoctorReport {
    /// Every check, in the order of docs/operations.md.
    pub checks: Vec<CheckResult>,
}
