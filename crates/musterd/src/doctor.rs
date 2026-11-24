//! `GET /v1/doctor` and the checks behind `muster doctor` (docs/operations.md, "Health and
//! observability"): task O2, Phase 2 (docs/roadmap.md). O2 fills this file.

use axum::Router;
use muster_store::Store;

use crate::AppState;

/// The doctor route, which `lib.rs` merges behind the peer and token checks, beside D2's
/// `/v1` routes. Until O2 there is none.
pub fn router<S: Store + 'static>() -> Router<AppState<S>> {
    Router::new()
}
