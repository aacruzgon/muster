//! Creates, edits and links: numbering from `project.next_number` in one query with the
//! `CREATE`, the cycle check, `counter:graph`, and both ends' `rev`. Roadmap task **S3**
//! fills these in; each is a stub until then.
//!
//! Every write goes through [`SurrealStore::write_once`], which stores the idempotency record
//! with it.
//!
//! Until then each stub runs its operation's transaction, as S3 will (a read-only one for a
//! read, [`SurrealStore::write_once`] for a keyed write), with a body that refuses with
//! [`crate::NotImplemented`], so nothing is written.

use muster_core::{Link, Task, TaskId};

use crate::surreal::{SurrealStore, pending};
use crate::{
    EditGuard, NewTask, PendingTask, Respond, StoreResult, TaskPatch, WriteContext, Written,
};

/// [`crate::Store::create_task`]. Stub until **S3**.
pub(crate) async fn create_task(
    store: &SurrealStore,
    ctx: &WriteContext,
    _task: NewTask,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S3, "create_task")))
        })
        .await
}

/// [`crate::Store::edit_task`]. Stub until **S3**.
pub(crate) async fn edit_task(
    store: &SurrealStore,
    ctx: &WriteContext,
    _id: &TaskId,
    _patch: TaskPatch,
    _guard: EditGuard,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S3, "edit_task")))
        })
        .await
}

/// [`crate::Store::link`]. Stub until **S3**.
pub(crate) async fn link(
    store: &SurrealStore,
    ctx: &WriteContext,
    _link: Link,
    respond: Respond<'_, Link>,
) -> StoreResult<Written<Link>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S3, "link")))
        })
        .await
}

/// [`crate::Store::unlink`]. Stub until **S3**.
pub(crate) async fn unlink(
    store: &SurrealStore,
    ctx: &WriteContext,
    _link: Link,
    respond: Respond<'_, ()>,
) -> StoreResult<Written<()>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S3, "unlink")))
        })
        .await
}
