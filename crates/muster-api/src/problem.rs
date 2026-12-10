//! RFC 9457 problem details, with Muster's `code` and `task` extensions (ADR 0002).

use muster_core::{ExitCode, TaskId};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::schema;

/// An error response: `application/problem+json`. Each problem type specifies its
/// title, status and exit code. Exit code 1 has three problem types; exit code 0 has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ProblemWire", into = "ProblemWire")]
pub struct Problem {
    kind: ProblemKind,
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

const TOO_LARGE_STATUS: u16 = 413;
const UNSUPPORTED_ENCODING_STATUS: u16 = 415;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProblemKind {
    Exit(ExitCode),
    TooLarge,
    UnsupportedEncoding,
}

impl ProblemKind {
    const fn parts(self) -> (&'static str, &'static str, u16) {
        match self {
            Self::Exit(ExitCode::BadInput) => ("bad-input", "Bad input or a refused rule", 422),
            Self::Exit(ExitCode::NotFound) => ("not-found", "Not found", 404),
            Self::Exit(ExitCode::AlreadyClaimed) => ("already-claimed", "Already claimed", 409),
            Self::Exit(ExitCode::LeaseLost) => ("lease-lost", "Lease lost", 409),
            Self::Exit(ExitCode::Busy) => ("busy", "Busy, retry later", 503),
            Self::Exit(ExitCode::Unreachable) => ("unreachable", "Database unreachable", 503),
            Self::Exit(ExitCode::VersionMismatch) => ("version-mismatch", "Version mismatch", 426),
            Self::Exit(ExitCode::Unauthorized) => ("unauthorized", "Not authorized", 401),
            // `Problem::new` refuses exit code 0.
            Self::Exit(ExitCode::Ok | ExitCode::Internal) => ("internal", "Internal error", 500),
            Self::TooLarge => ("too-large", "Request body too large", TOO_LARGE_STATUS),
            Self::UnsupportedEncoding => (
                "unsupported-encoding",
                "Unsupported content encoding",
                UNSUPPORTED_ENCODING_STATUS,
            ),
        }
    }
}

impl Problem {
    /// The default problem for an exit code. Exit code 1 defaults to `bad-input`.
    ///
    /// # Errors
    /// For exit code 0.
    pub fn new(code: ExitCode, detail: impl Into<String>) -> Result<Self, NotAProblem> {
        if code == ExitCode::Ok {
            return Err(NotAProblem);
        }
        Ok(Self::of_kind(ProblemKind::Exit(code), detail))
    }

    /// A request body that exceeds the server's limit (HTTP 413, exit code 1).
    pub fn too_large(detail: impl Into<String>) -> Self {
        Self::of_kind(ProblemKind::TooLarge, detail)
    }

    /// A request body with an unsupported content encoding (HTTP 415, exit code 1).
    pub fn unsupported_encoding(detail: impl Into<String>) -> Self {
        Self::of_kind(ProblemKind::UnsupportedEncoding, detail)
    }

    fn of_kind(kind: ProblemKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            task: None,
        }
    }

    /// The same problem, naming the task concerned.
    #[must_use]
    pub fn with_task(mut self, task: TaskId) -> Self {
        self.task = Some(task);
        self
    }

    /// The exit code.
    pub const fn code(&self) -> ExitCode {
        match self.kind {
            ProblemKind::Exit(code) => code,
            ProblemKind::TooLarge | ProblemKind::UnsupportedEncoding => ExitCode::BadInput,
        }
    }

    /// The HTTP status.
    pub const fn status(&self) -> u16 {
        self.kind.parts().2
    }

    /// The problem type's URI.
    pub fn kind(&self) -> String {
        let (slug, _, _) = self.kind.parts();
        format!("https://muster.local/errors/{slug}")
    }

    /// The problem type's fixed title.
    pub const fn title(&self) -> &'static str {
        self.kind.parts().1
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
        let p = match (w.code, w.status) {
            (ExitCode::BadInput, TOO_LARGE_STATUS) => Self::too_large(w.detail),
            (ExitCode::BadInput, UNSUPPORTED_ENCODING_STATUS) => {
                Self::unsupported_encoding(w.detail)
            }
            _ => Self::new(w.code, w.detail)?,
        };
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
            code: p.code(),
            detail: p.detail,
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

    #[test]
    fn request_body_problems_round_trip_as_distinct_exit_code_1_problems() {
        let bad_input = Problem::new(ExitCode::BadInput, "invalid request").unwrap();
        assert_eq!(bad_input.status(), 422);
        let bad_input = serde_json::to_value(bad_input).unwrap();
        for (problem, kind, title, status) in [
            (
                Problem::too_large("over the body limit"),
                "https://muster.local/errors/too-large",
                "Request body too large",
                413,
            ),
            (
                Problem::unsupported_encoding("unknown encoding"),
                "https://muster.local/errors/unsupported-encoding",
                "Unsupported content encoding",
                415,
            ),
        ] {
            let problem = problem.with_task("uwb-1".parse().unwrap());
            assert_eq!(problem.code(), ExitCode::BadInput);
            let json = serde_json::to_value(&problem).unwrap();
            assert_eq!(json["type"], kind);
            assert_eq!(json["title"], title);
            assert_eq!(json["status"], status);
            assert_eq!(json["code"], 1);
            assert_eq!(
                serde_json::from_value::<Problem>(json.clone()).unwrap(),
                problem
            );

            for field in ["type", "title", "status"] {
                let mut mismatched = json.clone();
                mismatched[field] = bad_input[field].clone();
                assert!(
                    serde_json::from_value::<Problem>(mismatched).is_err(),
                    "{field}"
                );
            }
            let mut wrong_code = json;
            wrong_code["code"] = 2.into();
            assert!(serde_json::from_value::<Problem>(wrong_code).is_err());
        }
    }
}
