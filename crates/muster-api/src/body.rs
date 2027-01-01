//! Request bodies of `/v1`'s writes. Every write also carries an `Idempotency-Key`
//! header ([`crate::HEADER_IDEMPOTENCY_KEY`]).

use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{
    BlockedOn, ClaimToken, Credential, Lease, LinkKind, NoteKind, NoteSource, NoticeKind,
    NoticeNumber, Outcome, Priority, ProjectKey, ProjectName, PushTarget, TaskId, TaskKind, Title,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::schema;
use crate::view::RepoView;

/// `POST /v1/tasks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTaskBody {
    /// Procedure to start atomically with creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procedure: Option<String>,
    /// Initial evidence for the procedure.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[schema(value_type = std::collections::BTreeMap<String, crate::FieldValue>)]
    pub evidence: muster_core::Evidence,
    /// The project's key.
    #[schema(schema_with = schema::project_key)]
    pub project: ProjectKey,
    /// The title, 1 to 200 characters.
    #[schema(schema_with = schema::title)]
    pub title: Title,
    /// The brief.
    #[serde(default)]
    pub body: String,
    /// The kind.
    #[serde(default)]
    #[schema(schema_with = schema::kind, required = false)]
    pub kind: TaskKind,
    /// The priority, 0 to 4.
    #[serde(default)]
    #[schema(schema_with = schema::priority, required = false)]
    pub priority: Priority,
    /// Labels.
    #[serde(default)]
    pub labels: BTreeSet<String>,
    /// Acceptance criteria.
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// File hints.
    #[serde(default)]
    pub files: Vec<String>,
    /// Tasks the new one blocks; added under the same rules as `link`.
    #[serde(default)]
    #[schema(value_type = Vec<String>)]
    pub blocks: Vec<TaskId>,
    /// The parent epic; added under the same rules as `link`.
    #[serde(default)]
    #[schema(schema_with = schema::task_id_or_null, required = false)]
    pub parent: Option<TaskId>,
}

/// `PATCH /v1/tasks/{id}`. Absent fields are left as they are.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EditTaskBody {
    /// A new title.
    #[serde(default)]
    #[schema(schema_with = schema::title_or_null, required = false)]
    pub title: Option<Title>,
    /// A new brief.
    #[serde(default)]
    pub body: Option<String>,
    /// A new priority.
    #[serde(default)]
    #[schema(schema_with = schema::priority_or_null, required = false)]
    pub priority: Option<Priority>,
    /// Labels to add.
    #[serde(default)]
    pub add_labels: BTreeSet<String>,
    /// Labels to remove.
    #[serde(default)]
    pub remove_labels: BTreeSet<String>,
    /// New acceptance criteria.
    #[serde(default)]
    pub acceptance: Option<Vec<String>>,
    /// New file hints.
    #[serde(default)]
    pub files: Option<Vec<String>>,
    /// Edit even while another agent holds the task (`muster edit --force`).
    #[serde(default)]
    pub force: bool,
}

/// `POST /v1/tasks/{id}/claim`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ClaimBody {
    /// The lease asked for; the server's default when absent.
    #[serde(default)]
    #[schema(schema_with = schema::lease_or_null, required = false)]
    pub lease: Option<Lease>,
}

/// `POST /v1/claims`: claim the top ready task, moving past ones lost to a race.
/// Epics are never handed out.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NextClaimBody {
    /// One project, or every project.
    #[serde(default)]
    #[schema(schema_with = schema::project_key_or_null, required = false)]
    pub project: Option<ProjectKey>,
    /// Only tasks with all of these labels.
    #[serde(default)]
    pub labels: BTreeSet<String>,
    /// The lease asked for; the server's default when absent.
    #[serde(default)]
    #[schema(schema_with = schema::lease_or_null, required = false)]
    pub lease: Option<Lease>,
    /// Pick by this order instead of by priority, then age: `roadmap`, which needs a `project`.
    /// Not built yet, and refused until it is (exit 1). The CLI sends it only when asked for,
    /// so a server older than it reads every other request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::pick_order_or_null, required = false)]
    pub by: Option<crate::PickOrder>,
}

/// `POST /v1/tasks/{id}/renew`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RenewBody {
    /// The claim token.
    #[schema(schema_with = schema::token)]
    pub token: ClaimToken,
    /// The lease asked for; the server's default when absent.
    #[serde(default)]
    #[schema(schema_with = schema::lease_or_null, required = false)]
    pub lease: Option<Lease>,
}

/// `POST /v1/tasks/{id}/release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBody {
    /// The claim token.
    #[schema(schema_with = schema::token)]
    pub token: ClaimToken,
    /// A note to leave, written in the release's commit.
    #[serde(default)]
    pub note: Option<String>,
    /// The note's kind; `progress` when absent. `rex-agent close` leaves the worker's
    /// last report as a `report` note (docs/rex-agent-integration.md).
    #[serde(default = "progress")]
    #[schema(schema_with = schema::release_note_kind, required = false)]
    pub note_kind: NoteKind,
}

/// The kind of a release's note when the request names none.
const fn progress() -> NoteKind {
    NoteKind::Progress
}

impl ReleaseBody {
    /// The note to leave, with its kind, if the body gives one.
    pub fn note(&self) -> Option<(NoteKind, &str)> {
        self.note.as_deref().map(|body| (self.note_kind, body))
    }
}

/// A body that gives both a token and `force`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("give a claim token or force, not both")]
pub struct TokenAndForce;

pub(crate) fn credential(
    token: Option<&ClaimToken>,
    force: bool,
) -> Result<Credential, TokenAndForce> {
    match (token, force) {
        (Some(_), true) => Err(TokenAndForce),
        (Some(t), false) => Ok(Credential::Token(t.clone())),
        (None, true) => Ok(Credential::Force),
        (None, false) => Ok(Credential::NoToken),
    }
}

/// `POST /v1/tasks/{id}/close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloseBody {
    /// The claim token, while the caller holds the task.
    #[serde(default)]
    #[schema(schema_with = schema::token_or_null, required = false)]
    pub token: Option<ClaimToken>,
    /// Close without a claim token (`--force`) with any outcome, including `done`,
    /// whether another agent holds the task or nobody does. Any claim ends as released.
    #[serde(default)]
    pub force: bool,
    /// How it ends.
    #[schema(schema_with = schema::outcome)]
    pub outcome: Outcome,
    /// With outcome `duplicate`, link to this task and close in one transaction.
    /// The target must not be a closed duplicate or lead back through `duplicates`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id_or_null, required = false)]
    pub duplicate_of: Option<TaskId>,
    /// The report.
    #[serde(default)]
    pub report: Option<String>,
}

impl CloseBody {
    /// What the caller presents.
    ///
    /// # Errors
    /// When the body gives both a token and `force`.
    pub fn credential(&self) -> Result<Credential, TokenAndForce> {
        credential(self.token.as_ref(), self.force)
    }
}

/// `POST /v1/tasks/{id}/block`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BlockBody {
    /// The claim token, while the caller holds the task.
    #[serde(default)]
    #[schema(schema_with = schema::token_or_null, required = false)]
    pub token: Option<ClaimToken>,
    /// Block a task another agent holds, without its token (`--force`). The holder's
    /// claim ends as released.
    #[serde(default)]
    pub force: bool,
    /// What it waits on.
    #[schema(schema_with = schema::blocked_on)]
    pub on: BlockedOn,
    /// Why.
    pub reason: String,
}

impl BlockBody {
    /// What the caller presents.
    ///
    /// # Errors
    /// When the body gives both a token and `force`.
    pub fn credential(&self) -> Result<Credential, TokenAndForce> {
        credential(self.token.as_ref(), self.force)
    }
}

/// `POST /v1/tasks/{id}/reopen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReopenBody {
    /// Why; kept as a note.
    pub why: String,
}

/// `POST /v1/tasks/{id}/defer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeferBody {
    /// Hide the task from `ready` until then; `null`, or no `until`, clears the
    /// deferral. Only an `open` task can be deferred.
    #[schema(schema_with = schema::timestamp_or_null)]
    pub until: Option<Timestamp>,
}

/// `POST /v1/tasks/{id}/links`: an edge from the task in the path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkBody {
    /// `blocks`, `parent_of`, `relates_to` or `duplicates`.
    #[schema(schema_with = schema::link_kind)]
    pub kind: LinkKind,
    /// The other task; never the same one.
    #[schema(schema_with = schema::task_id)]
    pub to: TaskId,
}

/// `POST /v1/tasks/{id}/notes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NoteBody {
    /// What the note records.
    #[schema(schema_with = schema::note_kind)]
    pub kind: NoteKind,
    /// The text.
    pub body: String,
    /// What the note was made from, such as a comment's link and the time of its last edit.
    /// If the task has a note of this source already, nothing is written and the answer is
    /// that note, whatever this one says. The CLI sends it only when there is one, so a server
    /// older than it reads every other request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::note_source_or_null, required = false)]
    pub source: Option<NoteSource>,
}

/// `POST /v1/projects`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateProjectBody {
    /// The key and task-id prefix.
    #[schema(schema_with = schema::project_key)]
    pub key: ProjectKey,
    /// A readable name, 1 to 100 characters, with no control characters.
    #[schema(schema_with = schema::project_name)]
    pub name: ProjectName,
}

/// `POST /v1/projects/{key}/repos`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MapRepoBody {
    /// The repository, read closed: a field its form doesn't declare is refused.
    #[serde(deserialize_with = "RepoView::deserialize_closed")]
    #[schema(schema_with = RepoView::closed_schema)]
    pub repo: RepoView,
}

/// `POST /v1/subscriptions`: adds or replaces the calling agent's subscription to a
/// project, or to every project, or, with `add`, adds notices to it. The agent is the
/// caller (`Muster-Agent`), never one the body names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeBody {
    /// One project, or every project.
    #[serde(default)]
    #[schema(schema_with = schema::project_key_or_null, required = false)]
    pub project: Option<ProjectKey>,
    /// The notices wanted, subscriber kinds only; `ready`, `blocked`, `closed` and
    /// `expired` when empty. A holder's kind is refused (exit 1).
    #[serde(default)]
    #[schema(schema_with = schema::notices)]
    pub notices: BTreeSet<NoticeKind>,
    /// When it lapses; never, when absent. A client's time, which only bounds a
    /// convenience, never a lease.
    #[serde(default)]
    #[schema(schema_with = schema::timestamp_or_null, required = false)]
    pub expires_at: Option<Timestamp>,
    /// Add `notices` to the subscription the agent has, in one transaction, instead of
    /// replacing it: the kinds it had and when it lapses are kept, even those another
    /// request sets at the same moment (`muster watch --add`). One the agent doesn't have,
    /// or that has lapsed, is made, with no end. The answer is the whole subscription
    /// afterwards. Refused with `expires_at` (exit 1), which it would leave unused. Absent is
    /// `false`, and the CLI sends it only when `true`, so a server older than it reads every
    /// other request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub add: bool,
}

/// `POST /v1/inbox/read`: advances the calling agent's read position through a notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkReadBody {
    /// The number of the last notice read. A number behind the read position leaves it
    /// where it is; one no notice has had yet is refused (exit 1).
    #[schema(schema_with = schema::notice_number)]
    pub through: NoticeNumber,
}

/// `POST /v1/push`: sets the calling agent's push target, or, with `if_unset`, sets it only
/// if the agent has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PushBody {
    /// `rex`, or `webhook:<name>` for a webhook `musterd.toml` defines; another name is
    /// refused (exit 1).
    #[schema(schema_with = schema::push_target)]
    pub target: PushTarget,
    /// Set `target` only if the agent has no push target, in the same transaction as the
    /// check; a target it has is left as it is (`muster push --if-unset`). The answer is
    /// the target in force afterwards, whichever it is. Absent is `false`, and the CLI
    /// sends it only when `true`, so a server older than it reads every other request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub if_unset: bool,
}

/// The formats `POST /v1/import` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImportFormat {
    /// Muster's own export lines ([`crate::ExportLine`]).
    #[default]
    Muster,
    /// A Beads `issues.jsonl` ([`crate::BeadsIssue`]), as one new project.
    Beads,
    /// A plan written in Markdown, as one new project (docs/cli-and-api.md, "Markdown plans").
    Markdown,
}
