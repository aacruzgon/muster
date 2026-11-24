//! The `/v1` routes over the `Store` trait, following `muster_api::OPERATIONS`: task D2
//! (docs/roadmap.md). D2 fills this directory; `lib.rs` merges [`router`] into the server
//! and puts the peer and token checks in front of it, so a handler here sees only a request
//! from an allowed peer with a machine's token, and a [`crate::auth::Caller`] in its
//! extensions.

use axum::Router;
use muster_store::Store;

use crate::AppState;

/// The `/v1` routes. Until D2 there are none.
pub fn router<S: Store + 'static>() -> Router<AppState<S>> {
    Router::new()
}
