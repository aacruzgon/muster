//! `GET /metrics`, Prometheus counters and histograms, behind the machine token: task O2,
//! Phase 2 (docs/roadmap.md). O2 fills this file.

use axum::Router;
use muster_store::Store;

use crate::AppState;

/// The `/metrics` route, which `lib.rs` merges behind the peer and token checks (the token
/// is required, the `Muster-Agent` header isn't: docs/cli-and-api.md). Until O2 there is
/// none.
pub fn router<S: Store + 'static>() -> Router<AppState<S>> {
    Router::new()
}

/// The layer that measures every request, which `lib.rs` puts around every route and the
/// fallbacks, outside the peer and token checks so refusals are counted too. Until O2 it
/// does nothing.
pub fn layer() -> tower::layer::util::Identity {
    tower::layer::util::Identity::new()
}
