//! The inbox and the push target (docs/notices.md, "Fetching" and "Push adapters"): R4.
//!
//! - `GET /v1/inbox`: the caller's notices after `after` (its read position when absent), at
//!   most 100, oldest first; with `wait`, held until the notifier writes a notice for the
//!   caller or the wait (at most 60 seconds) runs out ([`crate::inbox::read`]).
//! - `POST /v1/inbox/read`: the read position advanced through a number, its own operation.
//! - `GET /v1/push`: the caller's own push target, by its adapter and name only (`rex`,
//!   `webhook:<name>`): never a webhook's URL or secret, and never another agent's.
//! - `POST` and `DELETE /v1/push`: the caller's push target. A webhook must be one
//!   `musterd.toml` defines; another name is refused (exit 1). With `if_unset`, `POST` sets
//!   it only if the caller has none, in the store's transaction, and answers the target in
//!   force, which may be the one it had.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{Growing, InboxPosition, MarkReadBody, PushBody, PushView};
use muster_core::{InboxWait, NoticeNumber, PushTarget};
use muster_store::{Store, StoredResponse};

use super::support::{NoBody, Query, Seen, Write, bad_input, json, reply, stored};
use crate::AppState;
use crate::error::ApiResult;

/// `GET /v1/inbox`.
pub(super) async fn list_inbox<S: Store + 'static>(
    State(state): State<AppState<S>>,
    Seen(agent): Seen,
    mut query: Query,
) -> ApiResult<Response> {
    let after = query.number("after")?.map(NoticeNumber::new);
    let wait = query
        .values_of("wait")?
        .map(|text| text.parse::<InboxWait>())
        .transpose()
        .map_err(|e| bad_input(format!("wait: {e}")))?;
    query.finish()?;
    let inbox = crate::inbox::read(&state, &agent, after, wait).await?;
    json(&crate::inbox::page(&inbox))
}

/// `POST /v1/inbox/read`.
pub(super) async fn mark_inbox_read<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<MarkReadBody>,
) -> ApiResult<Response> {
    let respond = stored(StatusCode::OK, |read: &NoticeNumber| InboxPosition {
        read: *read,
    });
    let written = state
        .store()
        .mark_inbox_read(&ctx, body.through, &respond)
        .await?;
    Ok(reply(written, &respond))
}

/// `GET /v1/push`: the caller's push target, as `POST /v1/push` answers it; no `target` when
/// its notices only wait in its inbox. It names no agent: the agent is the caller.
pub(super) async fn get_push<S: Store + 'static>(
    State(state): State<AppState<S>>,
    Seen(agent): Seen,
) -> ApiResult<Response> {
    let target = state.store().push_target(&agent).await?;
    json(&PushView {
        target: target.map(Growing::Known),
    })
}

/// `POST /v1/push`.
pub(super) async fn set_push<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<PushBody>,
) -> ApiResult<Response> {
    if let PushTarget::Webhook(name) = &body.target
        && !state.config().push.webhook.contains_key(name)
    {
        return Err(bad_input(format!(
            "no webhook named {name} is configured in musterd.toml"
        )));
    }
    let respond = stored(StatusCode::OK, |target: &Option<PushTarget>| PushView {
        target: target.clone().map(Growing::Known),
    });
    let written = if body.if_unset {
        state
            .store()
            .set_push_if_unset(&ctx, body.target, &respond)
            .await?
    } else {
        state
            .store()
            .set_push(&ctx, Some(body.target), &respond)
            .await?
    };
    Ok(reply(written, &respond))
}

/// `DELETE /v1/push`: the caller's notices then only wait in its inbox.
pub(super) async fn clear_push<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body: NoBody }: Write<NoBody>,
) -> ApiResult<Response> {
    let respond = |_: &Option<PushTarget>| StoredResponse {
        status: StatusCode::NO_CONTENT.as_u16(),
        content_type: String::new(),
        body: Vec::new(),
    };
    let written = state.store().set_push(&ctx, None, &respond).await?;
    Ok(reply(written, &respond))
}
