//! `GET /v1/doctor` and the checks behind `muster doctor` (docs/operations.md, "Health and
//! observability"): task O2, Phase 2 (docs/roadmap.md). O2 fills this file.

use axum::Router;
use axum::routing::get;
use muster_store::Store;

use crate::AppState;

/// The doctor route, which `lib.rs` merges beside D2's `/v1` routes. Until O2 it
/// answers 404 after the shared authentication and query checks.
pub fn router<S: Store + 'static>() -> Router<AppState<S>> {
    Router::new().route(
        "/v1/doctor",
        get(crate::not_found).fallback(crate::not_found),
    )
}
