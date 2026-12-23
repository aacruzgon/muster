//! The operations that aren't built yet: they answer, as problems, that they aren't
//! available, so the router's routes are still exactly `OPERATIONS`.
//!
//! - `GET /v1/events`: R4 (docs/roadmap.md). ADR 0004 serves it from the notifier's read,
//!   the same one as `GET /v1/stream`, so that a commit that becomes visible late is
//!   repeated rather than skipped; a page read straight from the change feed would skip it.

use axum::response::Response;
use muster_core::ExitCode;

use super::support::Seen;
use crate::error::{ApiError, ApiResult};

/// `GET /v1/events`, until R4 serves it from the notifier's read (ADR 0004).
pub(super) async fn events(_: Seen) -> ApiResult<Response> {
    Err(ApiError::new(
        ExitCode::Unreachable,
        "the event feed isn't built yet (roadmap task R4)",
    ))
}

/// Procedure operations awaiting the store and server implementation.
pub(super) async fn procedure_post(
    _: Seen,
    _: super::support::Write<serde_json::Value>,
) -> ApiResult<Response> {
    Err(ApiError::new(
        ExitCode::Unreachable,
        "procedure operations await muster-288",
    ))
}

/// Procedure operations awaiting the store and server implementation.
pub(super) async fn procedure_get(_: Seen) -> ApiResult<Response> {
    Err(ApiError::new(
        ExitCode::Unreachable,
        "procedure operations await muster-288",
    ))
}
