//! The operations that aren't built yet: they answer, as problems, that they aren't
//! available, so the router's routes are still exactly `OPERATIONS`.
//!
//! - `POST /v1/import`: Phase 4, and the `Store` has no import yet.
//! - `GET /v1/tasks/{id}/graph`: Phase 4 (docs/roadmap.md, "How parallel work is
//!   organised").
//! - `GET /v1/events`: R4 (docs/roadmap.md). ADR 0004 serves it from the notifier's read,
//!   the same one as `GET /v1/stream`, so that a commit that becomes visible late is
//!   repeated rather than skipped; a page read straight from the change feed would skip it.
//! - The inbox and push (`GET /v1/inbox`, `POST /v1/inbox/read`, `POST` and
//!   `DELETE /v1/push`): R4, which builds the notice table, the inbox's long poll and the
//!   push adapters on K11's contract (docs/notices.md). The writes still read their
//!   idempotency key and body first, so a request that is malformed is refused as it
//!   will be.

use axum::response::Response;
use muster_core::ExitCode;

use muster_api::{MarkReadBody, PushBody};

use super::support::{NoBody, Seen, Write};
use crate::error::{ApiError, ApiResult};

/// `POST /v1/import`, until Phase 4.
pub(super) async fn import(_: Seen) -> ApiResult<Response> {
    Err(ApiError::new(
        ExitCode::Unreachable,
        "import isn't built yet (roadmap Phase 4)",
    ))
}

/// `GET /v1/events`, until R4 serves it from the notifier's read (ADR 0004).
pub(super) async fn events(_: Seen) -> ApiResult<Response> {
    Err(ApiError::new(
        ExitCode::Unreachable,
        "the event feed isn't built yet (roadmap task R4)",
    ))
}

/// `GET /v1/tasks/{id}/graph`, until Phase 4.
pub(super) async fn graph(_: Seen) -> ApiResult<Response> {
    Err(ApiError::new(
        ExitCode::Unreachable,
        "graph isn't built yet (roadmap Phase 4)",
    ))
}

/// What the inbox and push operations answer until R4 builds them.
fn notices_not_built() -> ApiError {
    ApiError::new(
        ExitCode::Unreachable,
        "the inbox and push aren't built yet (roadmap task R4)",
    )
}

/// `GET /v1/inbox`, until R4.
pub(super) async fn list_inbox(_: Seen) -> ApiResult<Response> {
    Err(notices_not_built())
}

/// `POST /v1/inbox/read`, until R4.
pub(super) async fn mark_inbox_read(_: Seen, _: Write<MarkReadBody>) -> ApiResult<Response> {
    Err(notices_not_built())
}

/// `POST /v1/push`, until R4.
pub(super) async fn set_push(_: Seen, _: Write<PushBody>) -> ApiResult<Response> {
    Err(notices_not_built())
}

/// `DELETE /v1/push`, until R4.
pub(super) async fn clear_push(_: Seen, _: Write<NoBody>) -> ApiResult<Response> {
    Err(notices_not_built())
}
