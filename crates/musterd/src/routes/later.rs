//! The operations that aren't built yet: they answer, as problems, that they aren't
//! available, so the router's routes are still exactly `OPERATIONS`.
//!
//! - `GET /v1/export`: B1 (docs/roadmap.md) writes it, with the store's export, which is a
//!   contract change. B1 replaces [`export`] here with its own `routes/export.rs`.
//! - `POST /v1/import`: Phase 4, and the `Store` has no import yet.
//! - `GET /v1/tasks/{id}/graph`: Phase 4 (docs/roadmap.md, "How parallel work is
//!   organised").
//! - `GET /v1/events`: R4 (docs/roadmap.md). ADR 0004 serves it from the notifier's read,
//!   the same one as `GET /v1/stream`, so that a commit that becomes visible late is
//!   repeated rather than skipped; a page read straight from the change feed would skip it.

use axum::response::Response;
use muster_core::ExitCode;

use super::support::Seen;
use crate::error::{ApiError, ApiResult};

/// `GET /v1/export`, until B1.
pub(super) async fn export(_: Seen) -> ApiResult<Response> {
    Err(ApiError::new(
        ExitCode::Unreachable,
        "export isn't built yet (roadmap task B1)",
    ))
}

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
