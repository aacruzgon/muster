//! The lease reaper (its decision is `muster_core::decide_expiry`) and the clock guard
//! (writes refused while the clock is behind the change feed, ADR 0004): task D3
//! (docs/roadmap.md). D3 fills this file, and edits only the startup wiring in `lib.rs` and
//! `main.rs`.

use muster_store::Store;

use crate::AppState;

/// The reaper, every `leases.reaper_interval`, and the clock guard: D3.
/// [`crate::serve_with_store`] runs it beside the API from the start, and drops it when the
/// API stops, so every `await` in it must be safe to stop at. It never returns while the
/// server runs: if it does, with an error or without, the server stops too.
///
/// # Errors
/// Until it is built, never: it waits until the server stops.
pub async fn run<S: Store + 'static>(state: AppState<S>) -> anyhow::Result<()> {
    let _ = state;
    std::future::pending().await
}
