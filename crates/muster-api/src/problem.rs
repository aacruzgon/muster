//! RFC 9457 problem details, with Muster's `code` and `task` extensions (ADR 0002).

use muster_core::{ExitCode, TaskId};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::schema;

/// An error response: `application/problem+json`. `type`, `title` and `status` all
/// follow from `code`, so they are private and can't disagree with it, and there is
/// no problem for exit code 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ProblemWire", into = "ProblemWire")]
pub struct Problem {
    code: ExitCode,
    detail: String,
    task: Option<TaskId>,
}

/// The documented JSON of a problem, and its schema. Open, as RFC 9457 allows extension
/// members: a field this version doesn't know is ignored.
#[derive(Serialize, Deserialize, ToSchema)]
#[schema(as = Problem)]
pub(crate) struct ProblemWire {
    /// A URI naming the problem type, such as `https://muster.local/errors/already-claimed`.
    #[serde(rename = "type")]
    kind: String,
    /// A short, fixed summary of the problem type.
    title: String,
    /// The HTTP status.
    status: u16,
    /// This occurrence, in words.
    detail: String,
    /// The CLI exit code the problem ends in, 1 to 9.
    #[schema(value_type = u8, minimum = 1, maximum = 9)]
    code: ExitCode,
    /// The task concerned, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id, required = false)]
    task: Option<TaskId>,
}

/// Exit code 0, which is no problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("exit code 0 isn't a problem")]
pub struct NotAProblem;

/// Problem JSON whose `type`, `title` or `status` doesn't follow from its `code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProblemError {
    /// The code is 0.
    #[error(transparent)]
    NotAProblem(#[from] NotAProblem),
    /// `type`, `title` or `status` doesn't match the code.
    #[error("problem's type, title or status doesn't match its code")]
    Mismatch,
}

/// Exit code 9's type, title and status, which also stand in for exit code 0, the
/// code [`Problem::new`] refuses.
const INTERNAL: (&str, &str, u16) = ("internal", "Internal error", 500);

const fn parts(code: ExitCode) -> Option<(&'static str, &'static str, u16)> {
    Some(match code {
        ExitCode::Ok => return None,
        ExitCode::BadInput => ("bad-input", "Bad input or a refused rule", 422),
        ExitCode::NotFound => ("not-found", "Not found", 404),
        ExitCode::AlreadyClaimed => ("already-claimed", "Already claimed", 409),
        ExitCode::LeaseLost => ("lease-lost", "Lease lost", 409),
        ExitCode::Busy => ("busy", "Busy, retry later", 503),
        ExitCode::Unreachable => ("unreachable", "Database unreachable", 503),
        ExitCode::VersionMismatch => ("version-mismatch", "Version mismatch", 426),
        ExitCode::Unauthorized => ("unauthorized", "Not authorized", 401),
        ExitCode::Internal => INTERNAL,
    })
}

impl Problem {
    /// A problem for an exit code.
    ///
    /// # Errors
    /// For exit code 0.
    pub fn new(code: ExitCode, detail: impl Into<String>) -> Result<Self, NotAProblem> {
        parts(code).ok_or(NotAProblem)?;
        Ok(Self {
            code,
            detail: detail.into(),
            task: None,
        })
    }

    /// The same problem, naming the task concerned.
    #[must_use]
    pub fn with_task(mut self, task: TaskId) -> Self {
        self.task = Some(task);
        self
    }

    /// The exit code.
    pub const fn code(&self) -> ExitCode {
        self.code
    }

    /// The HTTP status.
    pub const fn status(&self) -> u16 {
        match parts(self.code) {
            Some((_, _, status)) => status,
            None => INTERNAL.2,
        }
    }

    /// The problem type's URI.
    pub fn kind(&self) -> String {
        let slug = parts(self.code).map_or(INTERNAL.0, |(slug, _, _)| slug);
        format!("https://muster.local/errors/{slug}")
    }

    /// The problem type's fixed title.
    pub const fn title(&self) -> &'static str {
        match parts(self.code) {
            Some((_, title, _)) => title,
            None => INTERNAL.1,
        }
    }

    /// This occurrence, in words.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// The task concerned, if any.
    pub const fn task(&self) -> Option<&TaskId> {
        self.task.as_ref()
    }
}

impl TryFrom<ProblemWire> for Problem {
    type Error = ProblemError;
    fn try_from(w: ProblemWire) -> Result<Self, ProblemError> {
        let p = Self::new(w.code, w.detail)?;
        if w.kind != p.kind() || w.title != p.title() || w.status != p.status() {
            return Err(ProblemError::Mismatch);
        }
        Ok(Self { task: w.task, ..p })
    }
}

impl From<Problem> for ProblemWire {
    fn from(p: Problem) -> Self {
        Self {
            kind: p.kind(),
            title: p.title().to_owned(),
            status: p.status(),
            detail: p.detail,
            code: p.code,
            task: p.task,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_no_problem_for_exit_code_0() {
        assert_eq!(Problem::new(ExitCode::Ok, "fine"), Err(NotAProblem));
    }

    #[test]
    fn problems_round_trip_and_json_that_disagrees_with_its_code_is_refused() {
        for code in ExitCode::ALL.into_iter().skip(1) {
            let p = Problem::new(code, "x")
                .unwrap()
                .with_task("uwb-1".parse().unwrap());
            let json = serde_json::to_value(&p).unwrap();
            assert_eq!(json["code"], code.code());
            assert_eq!(serde_json::from_value::<Problem>(json).unwrap(), p);
        }
        let internal = Problem::new(ExitCode::Internal, "status and claim disagree").unwrap();
        assert_eq!(internal.status(), 500);
        assert_eq!(internal.kind(), "https://muster.local/errors/internal");
        let mut j = serde_json::to_value(Problem::new(ExitCode::NotFound, "x").unwrap()).unwrap();
        j["status"] = 200.into();
        assert!(serde_json::from_value::<Problem>(j).is_err());
    }
}
