//! Claims: claim, renew, release, the reaper's expiry and `musterd admin expire-all`, with
//! `claim_epoch`, `last_claim` and how it ended, as `muster-core` decides them. Roadmap task
//! **S4** fills these in; each is a stub until then.
//!
//! The claim token binds as `$claim_token`, never `$token` ([`crate::surreal`]'s `Param`).
//! Events `musterd` makes itself record [`crate::SERVER_MACHINE`] as their machine.
//!
//! Until then each stub runs its operation's transaction, as S4 will (a read-only one for a
//! read, [`SurrealStore::write_once`] for a keyed write), with a body that refuses with
//! [`crate::NotImplemented`], so nothing is written.

use jiff::{SignedDuration, Timestamp};
use muster_core::{ClaimToken, Task, TaskId};

use crate::surreal::{SurrealStore, pending};
use crate::{
    ClaimGranted, ClaimRequest, ExpiredLease, PendingTask, Renewed, Respond, StoreResult,
    WriteContext, Written,
};

/// [`crate::Store::claim`]. Stub until **S4**.
pub(crate) async fn claim(
    store: &SurrealStore,
    ctx: &WriteContext,
    _request: ClaimRequest,
    respond: Respond<'_, ClaimGranted>,
) -> StoreResult<Written<ClaimGranted>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S4, "claim")))
        })
        .await
}

/// [`crate::Store::renew`]. Stub until **S4**.
pub(crate) async fn renew(
    store: &SurrealStore,
    ctx: &WriteContext,
    _task: &TaskId,
    _token: &ClaimToken,
    _lease: SignedDuration,
    respond: Respond<'_, Renewed>,
) -> StoreResult<Written<Renewed>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S4, "renew")))
        })
        .await
}

/// [`crate::Store::release`]. Stub until **S4**.
pub(crate) async fn release(
    store: &SurrealStore,
    ctx: &WriteContext,
    _task: &TaskId,
    _token: &ClaimToken,
    _note: Option<String>,
    respond: Respond<'_, Task>,
) -> StoreResult<Written<Task>> {
    store
        .write_once(ctx, respond, |tx| async move {
            (tx, Err(pending(PendingTask::S4, "release")))
        })
        .await
}

/// [`crate::Store::expire_leases`], the reaper's pass: one transaction per task. Stub until
/// **S4**.
pub(crate) async fn expire_leases(
    store: &SurrealStore,
    _now: Timestamp,
) -> StoreResult<Vec<ExpiredLease>> {
    store
        .write(|tx| async move { (tx, Err(pending(PendingTask::S4, "expire_leases"))) })
        .await
}

/// [`crate::Store::expire_all`], `musterd admin expire-all`: every claim in one transaction,
/// decided by [`muster_core::decide_expire_all`]. Stub until **S4**.
pub(crate) async fn expire_all(
    store: &SurrealStore,
    _now: Timestamp,
) -> StoreResult<Vec<ExpiredLease>> {
    store
        .write(|tx| async move { (tx, Err(pending(PendingTask::S4, "expire_all"))) })
        .await
}
