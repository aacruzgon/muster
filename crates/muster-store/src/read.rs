//! Reads: `ready`, `task`, `tasks`, `links`, `notes`, `events` and `status`. Roadmap task
//! **S2** fills these in; each is a stub until then.
//!
//! Every read runs in [`SurrealStore::read`], a `BEGIN READ ONLY` transaction, and every read
//! that needs id order says `ORDER BY id` (docs/data-model.md).
//!
//! Until then each stub runs its operation's transaction, as S2 will (a read-only one for a
//! read, [`SurrealStore::write_once`] for a keyed write), with a body that refuses with
//! [`crate::NotImplemented`], so nothing is written.

use core::num::NonZeroU32;

use jiff::Timestamp;
use muster_core::{HistoryEntry, Link, Note, Task, TaskId};

use crate::surreal::{SurrealStore, pending};
use crate::{DatabaseStatus, PendingTask, ReadyQuery, StoreResult, TaskFilter};

/// [`crate::Store::ready`]. Stub until **S2**.
pub(crate) async fn ready(
    store: &SurrealStore,
    _query: &ReadyQuery,
    _now: Timestamp,
) -> StoreResult<Vec<Task>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S2, "ready"))) })
        .await
}

/// [`crate::Store::task`]. Stub until **S2**.
pub(crate) async fn task(store: &SurrealStore, _id: &TaskId) -> StoreResult<Task> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S2, "task"))) })
        .await
}

/// [`crate::Store::tasks`]. Stub until **S2**.
pub(crate) async fn tasks(store: &SurrealStore, _filter: &TaskFilter) -> StoreResult<Vec<Task>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S2, "tasks"))) })
        .await
}

/// [`crate::Store::links`]. Stub until **S2**.
pub(crate) async fn links(
    store: &SurrealStore,
    _id: &TaskId,
    _depth: NonZeroU32,
) -> StoreResult<Vec<Link>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S2, "links"))) })
        .await
}

/// [`crate::Store::notes`]. Stub until **S2**.
pub(crate) async fn notes(store: &SurrealStore, _id: &TaskId) -> StoreResult<Vec<Note>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S2, "notes"))) })
        .await
}

/// [`crate::Store::events`]. Stub until **S2**.
pub(crate) async fn events(store: &SurrealStore, _id: &TaskId) -> StoreResult<Vec<HistoryEntry>> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S2, "events"))) })
        .await
}

/// [`crate::Store::status`]. Stub until **S2**. The schema version is the newest
/// `schema_migration` record, as [`crate::migrate::applied`] reads them.
pub(crate) async fn status(store: &SurrealStore) -> StoreResult<DatabaseStatus> {
    store
        .read(|tx| async move { (tx, Err(pending(PendingTask::S2, "status"))) })
        .await
}
