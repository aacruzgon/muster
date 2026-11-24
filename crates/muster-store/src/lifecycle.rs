//! Close, block (with `--force`), unblock, reopen, defer and notes, with the dependants' and
//! children's `rev` bumps (docs/concurrency.md, "Write skew"). Roadmap task **S5** fills
//! these in; each is a stub until then.
//!
//! Until then each stub runs its operation's transaction, as S5 will (a read-only one for a
//! read, [`SurrealStore::write_once`] for a keyed write), with a body that refuses with
//! [`crate::NotImplemented`], so nothing is written.

use jiff::Timestamp;
use muster_core::{Note, NoteKind, Task, TaskId};

use crate::surreal::{SurrealStore, pending};
use crate::{BlockRequest, CloseRequest, PendingTask, Respond, StoreResult, WriteContext, Written};

/// [`crate::Store::close`]. Stub until **S5**.
pub(crate) async fn close(
    store: &SurrealStore,
    ctx: &WriteContext,
    _request: CloseRequest,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S5, "close")))
        })
        .await
}

/// [`crate::Store::block`]. Stub until **S5**.
pub(crate) async fn block(
    store: &SurrealStore,
    ctx: &WriteContext,
    _request: BlockRequest,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S5, "block")))
        })
        .await
}

/// [`crate::Store::unblock`]. Stub until **S5**.
pub(crate) async fn unblock(
    store: &SurrealStore,
    ctx: &WriteContext,
    _task: &TaskId,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S5, "unblock")))
        })
        .await
}

/// [`crate::Store::reopen`]. Stub until **S5**.
pub(crate) async fn reopen(
    store: &SurrealStore,
    ctx: &WriteContext,
    _task: &TaskId,
    _why: String,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S5, "reopen")))
        })
        .await
}

/// [`crate::Store::defer`]. Stub until **S5**.
pub(crate) async fn defer(
    store: &SurrealStore,
    ctx: &WriteContext,
    _task: &TaskId,
    _until: Option<Timestamp>,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S5, "defer")))
        })
        .await
}

/// [`crate::Store::add_note`]. Stub until **S5**.
pub(crate) async fn add_note(
    store: &SurrealStore,
    ctx: &WriteContext,
    _task: &TaskId,
    _kind: NoteKind,
    _body: String,
    respond: Respond<'_, Note>,
) -> StoreResult<Written<Note>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S5, "add_note")))
        })
        .await
}
