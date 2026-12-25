//! Problem details on the wire: the one place where an error becomes an HTTP response
//! (docs/development/rust-style.md, rule 14).
//!
//! Every error `musterd` sends is `application/problem+json` ([RFC 9457]), built from a
//! [`muster_api::Problem`], whose `type`, `title` and `status` follow from its exit code, so
//! the two can't disagree (docs/cli-and-api.md, "Output and exit codes").
//!
//! [RFC 9457]: https://www.rfc-editor.org/rfc/rfc9457

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use muster_api::{PROBLEM_JSON, Problem};
use muster_core::{ExitCode, TaskId};
use muster_store::{MalformedTaskKeys, Missing, StoreError};

use crate::compression::REQUEST_CODINGS;

/// The seconds a busy answer asks the client to wait (`Retry-After`; docs/cli-and-api.md,
/// "The HTTP API").
const RETRY_AFTER_SECS: &str = "1";

/// An error response in the making. It is returned from handlers and middleware, and
/// becomes `application/problem+json` with the status its exit code maps to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct ApiError {
    problem: Problem,
}

/// What a problem for exit code 0 stands in for: a caller that asks for one has a bug.
const NOT_AN_ERROR: &str = "an error was raised for exit code 0, which is no error";

impl ApiError {
    /// An error for an exit code. Exit code 0 is no error: asking for one is a bug in
    /// `musterd`, and answers as exit code 9 (internal).
    pub fn new(code: ExitCode, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        let problem = Problem::new(code, detail.clone())
            .unwrap_or_else(|_| internal(format!("{NOT_AN_ERROR}: {detail}")));
        Self { problem }
    }

    /// An internal error (exit 9, HTTP 500): a bug in Muster, never the caller's fault.
    pub fn internal(detail: impl Into<String>) -> Self {
        Self {
            problem: internal(detail),
        }
    }

    /// The same error, naming the task concerned.
    pub fn with_task(mut self, task: TaskId) -> Self {
        self.problem = self.problem.with_task(task);
        self
    }

    /// The problem that will be sent.
    pub const fn problem(&self) -> &Problem {
        &self.problem
    }
}

/// A problem for exit code 9, which [`Problem::new`] accepts for every detail.
fn internal(detail: impl Into<String>) -> Problem {
    Problem::new(ExitCode::Internal, detail)
        .expect("Problem::new refuses only exit code 0, and this is exit code 9")
}

impl From<Problem> for ApiError {
    fn from(problem: Problem) -> Self {
        Self { problem }
    }
}

impl From<StoreError> for ApiError {
    /// The store's error with the exit code it maps to ([`StoreError::exit_code`]). A
    /// missing task is named in the problem's `task`. Of a database failure's source the answer
    /// tells only [`MalformedTaskKeys`], which names the records an operator has to remove.
    fn from(e: StoreError) -> Self {
        let task = match &e {
            StoreError::NotFound(Missing::Task(id)) => Some(id.clone()),
            _ => None,
        };
        let malformed = match &e {
            StoreError::Unavailable(source) => source.downcast_ref::<MalformedTaskKeys>(),
            _ => None,
        };
        let detail = malformed.map_or_else(|| e.to_string(), ToString::to_string);
        let error = Self::new(e.exit_code(), detail);
        match task {
            Some(id) => error.with_task(id),
            None => error,
        }
    }
}

/// The body sent when a problem can't be serialised, which it always can; it keeps the
/// response a problem even so.
const FALLBACK_BODY: &str = concat!(
    r#"{"type":"https://muster.local/errors/internal","title":"Internal error","#,
    r#""status":500,"detail":"the problem could not be written","code":9}"#
);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, body) = match serde_json::to_vec(&self.problem) {
            Ok(body) => (self.problem.status(), body),
            Err(_) => (500, FALLBACK_BODY.as_bytes().to_vec()),
        };
        let mut response = Response::new(body.into());
        *response.status_mut() =
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        response.extensions_mut().insert(self.problem.code());
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(PROBLEM_JSON));
        match self.problem.code() {
            ExitCode::Busy => {
                headers.insert(
                    header::RETRY_AFTER,
                    HeaderValue::from_static(RETRY_AFTER_SECS),
                );
            }
            ExitCode::Unauthorized => {
                headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            }
            _ => {}
        }
        // A 415 names the codings the server does take (RFC 7694).
        if response.status() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
            response.headers_mut().insert(
                header::ACCEPT_ENCODING,
                HeaderValue::from_static(REQUEST_CODINGS),
            );
        }
        response
    }
}

/// A handler's result.
pub type ApiResult<T> = Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn read(response: Response) -> (StatusCode, axum::http::HeaderMap, Problem) {
        let (parts, body) = response.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        let problem = serde_json::from_slice(&bytes).unwrap();
        (parts.status, parts.headers, problem)
    }

    #[tokio::test]
    async fn every_exit_code_has_its_documented_status_and_problem_type() {
        // docs/cli-and-api.md and `muster_api::Problem`: one type and status per code.
        let table = [
            (ExitCode::BadInput, 422, "bad-input"),
            (ExitCode::NotFound, 404, "not-found"),
            (ExitCode::AlreadyClaimed, 409, "already-claimed"),
            (ExitCode::LeaseLost, 409, "lease-lost"),
            (ExitCode::Busy, 503, "busy"),
            (ExitCode::Unreachable, 503, "unreachable"),
            (ExitCode::VersionMismatch, 426, "version-mismatch"),
            (ExitCode::Unauthorized, 401, "unauthorized"),
            (ExitCode::Internal, 500, "internal"),
        ];
        assert_eq!(table.len(), ExitCode::ALL.len() - 1, "every code but 0");
        for (code, status, slug) in table {
            let response = ApiError::new(code, "because").into_response();
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/problem+json"
            );
            let (got, _, problem) = read(response).await;
            assert_eq!(got.as_u16(), status, "{code:?}");
            assert_eq!(problem.code(), code);
            assert_eq!(
                problem.kind(),
                format!("https://muster.local/errors/{slug}")
            );
            assert_eq!(problem.detail(), "because");
        }
    }

    #[tokio::test]
    async fn busy_asks_to_retry_and_unauthorized_names_its_scheme() {
        let (_, headers, _) = read(ApiError::new(ExitCode::Busy, "x").into_response()).await;
        assert_eq!(headers[header::RETRY_AFTER], "1");
        let (_, headers, _) =
            read(ApiError::new(ExitCode::Unauthorized, "x").into_response()).await;
        assert_eq!(headers[header::WWW_AUTHENTICATE], "Bearer");
        assert!(headers.get(header::RETRY_AFTER).is_none());
        let (_, headers, _) = read(ApiError::new(ExitCode::NotFound, "x").into_response()).await;
        assert!(headers.get(header::RETRY_AFTER).is_none());
        assert!(headers.get(header::WWW_AUTHENTICATE).is_none());
    }

    #[tokio::test]
    async fn exit_code_0_is_never_sent_as_success() {
        let (status, _, problem) = read(ApiError::new(ExitCode::Ok, "fine").into_response()).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(problem.code(), ExitCode::Internal);
        assert!(problem.detail().contains("fine"));
    }

    #[tokio::test]
    async fn a_store_error_keeps_its_exit_code_and_a_missing_task_is_named() {
        let id: TaskId = "uwb-17".parse().unwrap();
        let (status, _, problem) =
            read(ApiError::from(StoreError::NotFound(Missing::Task(id.clone()))).into_response())
                .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(problem.task(), Some(&id));
        assert_eq!(problem.detail(), "not found: task uwb-17");

        let (status, _, problem) = read(ApiError::from(StoreError::Busy).into_response()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(problem.code(), ExitCode::Busy);
        assert_eq!(problem.task(), None);

        // The database's own error stays out of the answer: it says only that it is down.
        let down = StoreError::Unavailable("connect to 127.0.0.1:8000 refused".into());
        let (_, _, problem) = read(ApiError::from(down).into_response()).await;
        assert_eq!(problem.code(), ExitCode::Unreachable);
        assert_eq!(problem.detail(), "database unavailable");
    }

    #[tokio::test]
    async fn malformed_task_keys_are_named_to_the_caller() {
        let bad = MalformedTaskKeys {
            count: 50,
            first: vec![r#"type::record('task', "odd")"#.to_owned()],
        };
        let e = StoreError::Unavailable(Box::new(bad.clone()));
        let (status, _, problem) = read(ApiError::from(e).into_response()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(problem.code(), ExitCode::Unreachable);
        assert_eq!(problem.detail(), bad.to_string());
        assert!(problem.detail().contains(r#"type::record('task', "odd")"#));
    }
}
