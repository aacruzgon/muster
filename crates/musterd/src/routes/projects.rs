//! Projects, the repositories mapped to them, and subscriptions.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{
    CreateProjectBody, MapRepoBody, ProjectList, ProjectView, SubscribeBody, SubscriptionList,
    SubscriptionView, UnsubscribeParams,
};
use muster_core::{Project, RepoMatch, Subscription};
use muster_store::Store;

use super::support::{ProjectPath, Query, Seen, Write, bad_input, json, no_content, reply, stored};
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

/// `POST /v1/subscriptions`: adds or replaces the calling agent's subscription to the
/// project, or, with `add`, adds the notices to it in the store's transaction and answers
/// the whole of it. No notices asked for means the default four; a holder's kind is refused.
pub(super) async fn subscribe<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<SubscribeBody>,
) -> ApiResult<Response> {
    let notices = Subscription::wanted(body.notices).map_err(|e| bad_input(e.to_string()))?;
    if body.add && body.expires_at.is_some() {
        return Err(bad_input(
            "add keeps when the subscription lapses, so it takes no expires_at",
        ));
    }
    let respond = stored(StatusCode::OK, |s: &Subscription| SubscriptionView::from(s));
    let written = if body.add {
        state
            .store()
            .extend_subscription(&ctx, body.project.as_ref(), notices, &respond)
            .await?
    } else {
        let subscription = Subscription {
            agent: ctx.agent.clone(),
            project: body.project,
            notices,
            expires_at: body.expires_at,
        };
        state
            .store()
            .subscribe(&ctx, subscription, &respond)
            .await?
    };
    Ok(reply(written, &respond))
}

/// `GET /v1/subscriptions`: the calling agent's own live subscriptions, the one to every
/// project first, then by project; never another agent's. The store reads every live
/// subscription, a handful of records, and this keeps the caller's.
pub(super) async fn list_subscriptions<S: Store + 'static>(
    State(state): State<AppState<S>>,
    Seen(agent): Seen,
) -> ApiResult<Response> {
    let subscriptions = state.store().subscriptions(state.now()).await?;
    let mut own: Vec<&Subscription> = subscriptions.iter().filter(|s| s.agent == agent).collect();
    own.sort_by(|a, b| a.project.cmp(&b.project));
    json(&SubscriptionList {
        subscriptions: own.into_iter().map(SubscriptionView::from).collect(),
    })
}

/// `DELETE /v1/subscriptions`: removes the calling agent's subscription to the project
/// named by the `project` query parameter, or to every project when it names none.
pub(super) async fn unsubscribe<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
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
        .unsubscribe(&ctx, &ctx.agent, params.project.as_ref(), &respond)
        .await?;
    Ok(reply(written, &respond))
}
