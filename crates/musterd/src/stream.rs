//! `GET /v1/stream`, the server-sent event stream of task changes (docs/cli-and-api.md, "The
//! HTTP API"): task R4, Phase 3 (docs/roadmap.md). R4 fills this file and `notifier.rs`.

use axum::Router;
use muster_store::Store;

use crate::AppState;

/// The stream route, which `lib.rs` merges behind the peer and token checks, beside D2's
/// `/v1` routes. Until R4 there is none.
pub fn router<S: Store + 'static>() -> Router<AppState<S>> {
    Router::new()
}
