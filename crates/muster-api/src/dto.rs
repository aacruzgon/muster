//! Request and response bodies of `/v1`. Field names are the wire names; types from
//! `muster-core` keep their validation on the way in.

use jiff::Timestamp;
use muster_core::{
    BlockedOn, ClaimEpoch, ClaimMode, ClaimToken, LinkKind, NoteKind, Outcome, Priority,
    ProjectKey, Task, TaskId, TaskKind, Title,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// `POST /v1/tasks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTaskBody {
    /// The project's key.
    #[schema(value_type = String, example = "uwb")]
    pub project: ProjectKey,
    /// The title, 1 to 200 characters.
    #[schema(value_type = String)]
    pub title: Title,
    /// The brief.
    #[serde(default)]
    pub body: String,
    /// The kind.
    #[serde(default)]
    #[schema(value_type = String, example = "task")]
    pub kind: TaskKind,
    /// The priority, 0 to 4.
    #[serde(default)]
    #[schema(value_type = u8)]
    pub priority: Priority,
    /// Labels.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Acceptance criteria.
    #[serde(default)]
    pub acceptance: Vec<String>,
    /// File hints.
    #[serde(default)]
    pub files: Vec<String>,
    /// Tasks the new one blocks.
    #[serde(default)]
    #[schema(value_type = Vec<String>)]
    pub blocks: Vec<TaskId>,
    /// The parent epic.
    #[schema(value_type = Option<String>)]
    pub parent: Option<TaskId>,
}

/// `POST /v1/tasks/{id}/claim`, or `POST /v1/claims` for the next ready task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ClaimBody {
    /// The lease asked for, in humantime text such as `15m`; the server's default
    /// when absent.
    pub lease: Option<String>,
}

/// A granted claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ClaimResponse {
    /// The task.
    #[schema(value_type = String, example = "uwb-17")]
    pub task: TaskId,
    /// The claim token, 64 hex digits. Sent to the claimer only.
    #[schema(value_type = String)]
    pub token: ClaimToken,
    /// The claim's epoch.
    #[schema(value_type = u32)]
    pub epoch: ClaimEpoch,
    /// The end of the lease.
    #[schema(value_type = String, format = DateTime)]
    pub lease_until: Timestamp,
    /// Whether it took over an expired lease.
    #[schema(value_type = String)]
    pub mode: ClaimMode,
    /// Whether the caller already held it and got its existing token back.
    pub already_yours: bool,
}

/// `POST /v1/tasks/{id}/renew`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RenewBody {
    /// The claim token.
    #[schema(value_type = String)]
    pub token: ClaimToken,
    /// The lease asked for, humantime text.
    pub lease: Option<String>,
}

/// A renewed lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RenewResponse {
    /// The new end of the lease.
    #[schema(value_type = String, format = DateTime)]
    pub lease_until: Timestamp,
    /// Whether a released or reaped lease was revived.
    pub revived: bool,
}

/// `POST /v1/tasks/{id}/release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBody {
    /// The claim token.
    #[schema(value_type = String)]
    pub token: ClaimToken,
    /// A note to leave.
    pub note: Option<String>,
}

/// `POST /v1/tasks/{id}/close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CloseBody {
    /// The claim token, required while the task is claimed.
    #[schema(value_type = Option<String>)]
    pub token: Option<ClaimToken>,
    /// How it ends.
    #[schema(value_type = String, example = "done")]
    pub outcome: Outcome,
    /// The report.
    pub report: Option<String>,
}

/// `POST /v1/tasks/{id}/block`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BlockBody {
    /// The claim token, required while the task is claimed.
    #[schema(value_type = Option<String>)]
    pub token: Option<ClaimToken>,
    /// What it waits on.
    #[schema(value_type = String, example = "person")]
    pub on: BlockedOn,
    /// Why.
    pub reason: String,
}

/// `POST /v1/tasks/{id}/links`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkBody {
    /// `blocks`, `parent-of`, `relates-to` or `duplicates`.
    #[schema(value_type = String, example = "blocks")]
    pub kind: LinkKind,
    /// The other task.
    #[schema(value_type = String)]
    pub to: TaskId,
}

/// `POST /v1/tasks/{id}/notes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NoteBody {
    /// What the note records.
    #[schema(value_type = String, example = "progress")]
    pub kind: NoteKind,
    /// The text.
    pub body: String,
}

/// A list of tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TaskList {
    /// The tasks.
    #[schema(value_type = Vec<Object>)]
    pub tasks: Vec<Task>,
}
