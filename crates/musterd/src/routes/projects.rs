//! Projects, the repositories mapped to them, and subscriptions.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{
    CreateProjectBody, MapRepoBody, ProjectList, ProjectView, SubscribeBody, SubscriptionView,
    UnsubscribeParams,
};
use muster_core::{NoticeKind, Project, RepoMatch, Subscription};
use muster_store::Store;

use super::support::{
    AddressPath, ProjectPath, Query, Seen, Write, json, no_content, reply, stored,
};
use crate::AppState;
use crate::error::ApiResult;

/// `GET /v1/projects`.
pub(super) async fn list<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
) -> ApiResult<Response> {
    let projects = state.store().projects().await?;
    json(&ProjectList {
        projects: projects.iter().map(ProjectView::from).collect(),
    })
}

/// `POST /v1/projects`. The key and name are checked as the body is read, so a name that is
/// blank, too long or has a control character never reaches the store.
pub(super) async fn add<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<CreateProjectBody>,
) -> ApiResult<Response> {
    let respond = stored(StatusCode::CREATED, |p: &Project| ProjectView::from(p));
    let written = state
        .store()
        .create_project(&ctx, body.key, body.name, &respond)
        .await?;
    Ok(reply(written, &respond))
}

/// `POST /v1/projects/{key}/repos`.
pub(super) async fn map_repo<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    ProjectPath(key): ProjectPath,
    Write { ctx, body }: Write<MapRepoBody>,
) -> ApiResult<Response> {
    let respond = stored(StatusCode::OK, |p: &Project| ProjectView::from(p));
    let repo = RepoMatch::from(body.repo);
    let written = state.store().map_repo(&ctx, &key, repo, &respond).await?;
    Ok(reply(written, &respond))
}

/// `POST /v1/subscriptions`: adds or replaces the subscription for the address and
/// project. No notices asked for means all four.
pub(super) async fn subscribe<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<SubscribeBody>,
) -> ApiResult<Response> {
    let notices = if body.notices.is_empty() {
        NoticeKind::DEFAULT.into_iter().collect()
    } else {
        body.notices
    };
    let subscription = Subscription {
        address: body.address,
        project: body.project,
        notices,
        expires_at: body.expires_at,
    };
    let respond = stored(StatusCode::OK, |s: &Subscription| SubscriptionView::from(s));
    let written = state
        .store()
        .subscribe(&ctx, subscription, &respond)
        .await?;
    Ok(reply(written, &respond))
}

/// `DELETE /v1/subscriptions/{address}`, for the project named by the `project` query
/// parameter, or for every project when it names none.
pub(super) async fn unsubscribe<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    AddressPath(address): AddressPath,
    mut query: Query,
    Write {
        ctx,
        body: super::support::NoBody,
    }: Write<super::support::NoBody>,
) -> ApiResult<Response> {
    let params = UnsubscribeParams {
        project: query.one("project")?,
    };
    query.finish()?;
    let respond = no_content();
    let written = state
        .store()
        .unsubscribe(&ctx, &address, params.project.as_ref(), &respond)
        .await?;
    Ok(reply(written, &respond))
}
