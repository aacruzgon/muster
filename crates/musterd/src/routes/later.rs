//! The operations whose store support isn't built yet: they answer, as problems, that they
//! aren't available, so the router's routes are still exactly `OPERATIONS`.
//!
//! - `GET /v1/export`: B1 (docs/roadmap.md) writes it, with the store's export, which is a
//!   contract change. B1 replaces [`export`] here with its own `routes/export.rs`.
//! - `POST /v1/import`: Phase 4, and the `Store` has no import yet.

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
