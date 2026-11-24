//! `request` row cleanup after 24 hours and agent retirement after 30 days: task D3
//! (docs/roadmap.md). D3 fills this file.

use muster_store::Store;

use crate::AppState;

/// The cleanup of `request` rows and the retirement of agents: D3.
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
