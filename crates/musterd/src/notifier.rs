//! The notifier: the change feed read with its overlap and the set of delivered stamps, the
//! cursor in the state directory, batching (a `muster-core` rule), the "became ready" scan,
//! and the notices sent with `rex-agent tell`: task R4, Phase 3 (docs/roadmap.md). R4 fills
//! this file and `stream.rs`.

use muster_store::Store;

use crate::AppState;

/// The notifier, beside the reaper: R4. [`crate::serve_with_store`] runs it beside the API
/// from the start, and drops it when the API stops, so every `await` in it must be safe to
/// stop at. It never returns while the server runs: if it does, with an error or without,
/// the server stops too.
///
/// # Errors
/// Until it is built, never: it waits until the server stops.
pub async fn run<S: Store + 'static>(state: AppState<S>) -> anyhow::Result<()> {
    let _ = state;
    std::future::pending().await
}
