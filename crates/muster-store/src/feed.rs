//! The change feed (`changes_since`, by versionstamp, with P0.4's load test), the notifier's
//! `deferrals_ended` scan, and full-text `search`. Roadmap task **S6** fills these in; each
//! is a stub until then.
//!
//! The clock guard's read on each new connection is not here: it is the connection's own
//! (`surreal.rs`), so it works before S6 lands.
//!
//! Until then each stub runs its operation's transaction, as S6 will (a read-only one for a
//! read, [`SurrealStore::write_once`] for a keyed write), with a body that refuses with
//! [`crate::NotImplemented`], so nothing is written.

use core::num::NonZeroU32;

use jiff::Timestamp;
use muster_core::{ProjectKey, SearchText, TaskId, Versionstamp};

use crate::surreal::{SurrealStore, pending};
use crate::{ChangeSet, PendingTask, SearchHit, StoreResult};

/// [`crate::Store::search`]. Stub until **S6**.
pub(crate) async fn search(
    store: &SurrealStore,
    _project: Option<&ProjectKey>,
    _text: &SearchText,
    _limit: NonZeroU32,
) -> StoreResult<Vec<SearchHit>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S6, "search"))) })
        .await
}

/// [`crate::Store::changes_since`]. Stub until **S6**.
pub(crate) async fn changes_since(
    store: &SurrealStore,
    _since: Versionstamp,
    _limit: NonZeroU32,
) -> StoreResult<Vec<ChangeSet>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S6, "changes_since"))) })
        .await
}

/// [`crate::Store::deferrals_ended`]. Stub until **S6**.
pub(crate) async fn deferrals_ended(
    store: &SurrealStore,
    _after: Timestamp,
    _until: Timestamp,
) -> StoreResult<Vec<TaskId>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S6, "deferrals_ended"))) })
        .await
}
