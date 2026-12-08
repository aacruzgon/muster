//! Query parameters of `/v1`'s reads, and response bodies other than the views.

use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    AgentId, ClaimEpoch, ClaimMode, ClaimToken, RenewMode, Repeat, SearchField, SearchText, Status,
    TaskId,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::Growing;
use crate::body::ImportFormat;
use crate::schema;
use crate::view::{HistoryView, LinkView, NoteView, ProjectView, TaskView};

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
}

/// `GET /v1/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct SearchParams {
    /// The words to find in titles, bodies and notes: a task matches only when every
    /// word appears somewhere in it, in any combination of those fields. Empty or
    /// blank text is refused (exit 1).
    #[param(value_type = String, min_length = 1)]
    pub q: SearchText,
    /// One project, or every project.
    #[param(value_type = Option<schema::ProjectKeyParam>, inline)]
    pub project: Option<muster_core::ProjectKey>,
    /// At most this many; 20 when absent.
    #[param(value_type = Option<u32>, minimum = 1)]
    pub limit: Option<NonZeroU32>,
}

/// `GET /v1/tasks/{id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ShowParams {
    /// Include the task's events.
    #[serde(default)]
    pub events: bool,
    /// Include the task's notes.
    #[serde(default)]
    pub notes: bool,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ImportParams {
    /// The file's format; `muster` when absent.
    #[serde(default)]
    #[param(value_type = Option<ImportFormat>, inline)]
    pub from: ImportFormat,
}

/// `DELETE /v1/subscriptions/{address}`'s query: which of the address's subscriptions
/// to remove.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct UnsubscribeParams {
    /// The project whose subscription ends; the one for every project when absent.
    #[param(value_type = Option<schema::ProjectKeyParam>, inline)]
    pub project: Option<muster_core::ProjectKey>,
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
}

/// `GET /v1/tasks/{id}`: one task with its links, and its notes and history when
/// asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct TaskDetail {
    /// The task.
    pub task: TaskView,
    /// Its edges, both directions.
    pub links: Vec<LinkView>,
    /// Its notes, in commit order, when asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<Vec<NoteView>>,
    /// Its events, in commit order, when asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<HistoryView>>,
}

/// `GET /v1/tasks/{id}/graph`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Graph {
    /// The task at the root.
    #[schema(schema_with = schema::task_id)]
    pub root: TaskId,
    /// The `blocks` and `parent_of` edges within the depth asked for.
    pub links: Vec<LinkView>,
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

/// One item of `GET /v1/stream` (`text/event-stream`). The SSE `id` is the event's
/// id, and `cursor` resumes the stream (`Last-Event-ID`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StreamItem {
    /// Where the change feed stands after this change.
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

/// `POST /v1/import`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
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
}

/// One line of `GET /v1/export` (`application/x-ndjson`), and of a Muster import: a view
/// with a `record` field naming which. The view is open, as every view is, so a line from
/// a newer Muster reads here with the fields this version doesn't know ignored, and a
/// value of a set that grew kept as [`Growing::Unknown`], which an import (Phase 4) can't
/// store and must refuse.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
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

/// The checks `musterd` runs for `muster doctor` (docs/operations.md). The CLI adds
/// its own clock-skew and version checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DoctorCheck {
    /// SurrealDB answers, with its version.
    Database,
    /// The schema is at the version this `musterd` expects.
    Schema,
    /// Claims held by agents retired or unseen for longer than a lease.
    StaleClaims,
    /// Age of the last hourly export.
    HourlyExport,
    /// The last export's `restore-test`.
    RestoreTest,
    /// Age of the last verified copy on the P7.
    P7Copy,
    /// Age of the last passed weekly decrypt drill.
    Drill,
    /// Free disk on the PC.
    DiskFree,
    /// Commit conflicts over the last hour.
    ConflictRate,
    /// Token-shaped strings in text written since the last scan.
    SecretScan,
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
