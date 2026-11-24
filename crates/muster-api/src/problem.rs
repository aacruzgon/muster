//! RFC 9457 problem details, with Muster's `code` and `task` extensions (ADR 0002).

use muster_core::{ExitCode, TaskId};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// An error response: `application/problem+json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Problem {
    /// A URI naming the problem type, such as `https://muster.local/errors/already-claimed`.
    #[serde(rename = "type")]
    pub kind: String,
    /// A short, fixed summary of the problem type.
    pub title: String,
    /// The HTTP status.
    pub status: u16,
    /// This occurrence, in words.
    pub detail: String,
    /// The CLI exit code the problem ends in.
    #[schema(value_type = u8)]
    pub code: ExitCode,
    /// The task concerned, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, example = "uwb-17")]
    pub task: Option<TaskId>,
}

impl Problem {
    /// A problem for an exit code, with its type, title and HTTP status filled in.
    pub fn new(code: ExitCode, detail: impl Into<String>) -> Self {
        let (slug, title, status) = match code {
            ExitCode::Ok => ("ok", "No problem", 200),
            ExitCode::BadInput => ("bad-input", "Bad input or a refused rule", 422),
            ExitCode::NotFound => ("not-found", "Not found", 404),
            ExitCode::AlreadyClaimed => ("already-claimed", "Already claimed", 409),
            ExitCode::LeaseLost => ("lease-lost", "Lease lost", 409),
            ExitCode::Busy => ("busy", "Busy, retry later", 503),
            ExitCode::Unreachable => ("unreachable", "Database unreachable", 503),
            ExitCode::VersionMismatch => ("version-mismatch", "Version mismatch", 426),
        };
        Self {
            kind: format!("https://muster.local/errors/{slug}"),
            title: title.to_owned(),
            status,
            detail: detail.into(),
            code,
            task: None,
        }
    }

    /// The same problem, naming the task concerned.
    #[must_use]
    pub fn with_task(mut self, task: TaskId) -> Self {
        self.task = Some(task);
        self
    }
}
