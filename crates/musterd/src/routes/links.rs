//! Edges between tasks.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{LinkBody, LinkView};
use muster_core::Link;
use muster_store::Store;

use super::support::{LinkPath, NoBody, Seen, TaskPath, Write, no_content, reply, stored};
use crate::AppState;
use crate::error::{ApiError, ApiResult};

/// `POST /v1/tasks/{id}/links`: an edge from the task in the path to `to`. The store
/// refuses a cycle, a second parent, an edge that exists, and a task linked to itself.
pub(super) async fn link<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(from): TaskPath,
    Write { ctx, body }: Write<LinkBody>,
) -> ApiResult<Response> {
    let link = Link::new(body.kind, from, body.to)
        .map_err(|e| ApiError::new(muster_core::ExitCode::BadInput, e.to_string()))?;
    let respond = stored(StatusCode::CREATED, |link: &Link| LinkView::from(link));
    let written = state.store().link(&ctx, link, &respond).await?;
    Ok(reply(written, &respond))
}

/// `DELETE /v1/tasks/{id}/links/{kind}/{to}`.
pub(super) async fn unlink<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    LinkPath(link): LinkPath,
    Write { ctx, body: NoBody }: Write<NoBody>,
) -> ApiResult<Response> {
    let respond = no_content();
    let written = state.store().unlink(&ctx, link, &respond).await?;
    Ok(reply(written, &respond))
}
