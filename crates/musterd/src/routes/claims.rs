//! A task's life with an agent: claiming, renewing, releasing, closing, blocking, unblocking,
//! reopening, deferring, and notes.
//!
//! The claim token comes in the request's body, from the agent that holds it, and goes out
//! only in [`ClaimResponse`]. It is never logged: nothing here formats a body, and a
//! refusal names the task and the holder, not the token.

use core::num::NonZeroU32;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{
    BlockBody, ClaimBody, ClaimResponse, CloseBody, DeferBody, NextClaimBody, NoteBody, NoteView,
    ReleaseBody, RenewBody, RenewResponse, ReopenBody,
};
use muster_core::{ExitCode, Lease, Note};
use muster_store::{
    BlockRequest, ClaimGranted, ClaimRequest, ClaimTarget, CloseRequest, NewNote, ReadyQuery,
    Renewed, Store,
};

use super::support::{NoBody, Seen, TaskPath, Write, reply, stored, task_view};
use crate::AppState;
use crate::error::{ApiError, ApiResult};

/// How many ready tasks a claim with no id may try before it gives up (docs/concurrency.md,
/// "How a claim stays atomic", step 4).
const NEXT_CANDIDATES: NonZeroU32 = NonZeroU32::new(5).unwrap();

/// The lease a request asked for, or the policy's default.
pub(super) fn lease_of<S>(state: &AppState<S>, asked: Option<Lease>) -> ApiResult<Lease> {
    match asked {
        Some(lease) => Ok(lease),
        None => Lease::new(state.config().leases.lease).map_err(|e| {
            ApiError::internal(format!("the configured default lease is unusable: {e}"))
        }),
    }
}

fn granted(g: &ClaimGranted) -> ClaimResponse {
    ClaimResponse {
        task: g.task.clone(),
        token: g.token.clone(),
        epoch: g.epoch,
        lease_until: g.lease_until,
        lease: g.lease,
        mode: g.mode,
        repeat: g.repeat,
    }
}

/// `POST /v1/tasks/{id}/claim`. The answer, a repeat of it included, carries the token: a
/// claimer whose answer was lost asks again with the same key and gets it back.
pub(super) async fn claim<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<ClaimBody>,
) -> ApiResult<Response> {
    let request = ClaimRequest {
        target: ClaimTarget::Task(id),
        lease: lease_of(&state, body.lease)?,
    };
    let respond = stored(StatusCode::OK, granted);
    let written = state.store().claim(&ctx, request, &respond).await?;
    Ok(reply(written, &respond))
}

/// `POST /v1/claims`: the top ready task.
pub(super) async fn claim_next<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<NextClaimBody>,
) -> ApiResult<Response> {
    super::later::by_roadmap(body.by)?;
    let request = ClaimRequest {
        target: ClaimTarget::NextReady(ReadyQuery {
            project: body.project,
            labels: body.labels,
            limit: NEXT_CANDIDATES,
        }),
        lease: lease_of(&state, body.lease)?,
    };
    let respond = stored(StatusCode::OK, granted);
    let written = state.store().claim(&ctx, request, &respond).await?;
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/renew`.
pub(super) async fn renew<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<RenewBody>,
) -> ApiResult<Response> {
    let lease = lease_of(&state, body.lease)?;
    let respond = stored(StatusCode::OK, |r: &Renewed| RenewResponse {
        lease_until: r.lease_until,
        lease: r.lease,
        mode: r.mode,
    });
    let written = state
        .store()
        .renew(&ctx, &id, &body.token, lease, &respond)
        .await?;
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/release`, with the note it leaves, if any.
pub(super) async fn release<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<ReleaseBody>,
) -> ApiResult<Response> {
    let note = body.note().map(|(kind, text)| NewNote {
        kind,
        body: text.to_owned(),
    });
    let respond = stored(StatusCode::OK, task_view);
    let written = state
        .store()
        .release(&ctx, &id, &body.token, note, &respond)
        .await?;
    // Each write that may add a note hands its task to the search index once committed.
    state.search().changed(&id);
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/close`.
pub(super) async fn close<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<CloseBody>,
) -> ApiResult<Response> {
    let credential = body
        .credential()
        .map_err(|e| ApiError::new(ExitCode::BadInput, e.to_string()))?;
    let request = CloseRequest {
        task: id.clone(),
        credential,
        outcome: body.outcome,
        duplicate_of: body.duplicate_of,
        report: body.report,
    };
    let respond = stored(StatusCode::OK, task_view);
    let written = state.store().close(&ctx, request, &respond).await?;
    state.search().changed(&id);
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/block`.
pub(super) async fn block<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<BlockBody>,
) -> ApiResult<Response> {
    let credential = body
        .credential()
        .map_err(|e| ApiError::new(ExitCode::BadInput, e.to_string()))?;
    let request = BlockRequest {
        task: id.clone(),
        credential,
        on: body.on,
        reason: body.reason,
    };
    let respond = stored(StatusCode::OK, task_view);
    let written = state.store().block(&ctx, request, &respond).await?;
    state.search().changed(&id);
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/unblock`.
pub(super) async fn unblock<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body: NoBody }: Write<NoBody>,
) -> ApiResult<Response> {
    let respond = stored(StatusCode::OK, task_view);
    let written = state.store().unblock(&ctx, &id, &respond).await?;
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/reopen`.
pub(super) async fn reopen<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<ReopenBody>,
) -> ApiResult<Response> {
    let respond = stored(StatusCode::OK, task_view);
    let written = state.store().reopen(&ctx, &id, body.why, &respond).await?;
    state.search().changed(&id);
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/defer`: hides the task until a date, or, with `null`, clears that.
pub(super) async fn defer<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<DeferBody>,
) -> ApiResult<Response> {
    let respond = stored(StatusCode::OK, task_view);
    let written = state.store().defer(&ctx, &id, body.until, &respond).await?;
    Ok(reply(written, &respond))
}

/// `POST /v1/tasks/{id}/notes`. The author is the caller, never the body. One with a `source`
/// that a note of the task has writes nothing, and is answered with that note. The answer to one
/// from outside is without its text, whichever of the two it is ([`NoteView::from`]).
pub(super) async fn add_note<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<NoteBody>,
) -> ApiResult<Response> {
    let respond = stored(StatusCode::CREATED, |n: &Note| NoteView::from(n));
    let written = state
        .store()
        .add_note(&ctx, &id, body.kind, body.body, body.source, &respond)
        .await?;
    state.search().changed(&id);
    Ok(reply(written, &respond))
}
