//! Projects, the repositories mapped to them, and subscriptions.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{
    CreateProjectBody, LinkView, MapRepoBody, PROJECT_GRAPH_MAX_HOPS, ProjectGraph,
    ProjectGraphParams, ProjectGraphTask, ProjectList, ProjectView, SubscribeBody,
    SubscriptionList, SubscriptionView, SubtaskCounts, UnsubscribeParams,
};
use muster_core::{DisplayStatus, Project, RepoMatch, Subscription};
use muster_store::{ProjectGraphQuery, Store};

use super::support::{ProjectPath, Query, Seen, Write, bad_input, json, no_content, reply, stored};
use crate::AppState;
use crate::error::{ApiError, ApiResult};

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

/// The hops of a project's graph whose request names none: what the UI's graph opens with.
const GRAPH_HOPS: u8 = 2;

fn graph_params(mut q: Query) -> ApiResult<ProjectGraphParams> {
    // By name, not through serde, whose message would offer `closed` too.
    let frontier = q
        .all::<String>("frontier")?
        .iter()
        .map(|name| {
            if *name == DisplayStatus::Closed.to_string() {
                return Err(bad_input("frontier: closed work is on no frontier"));
            }
            on_a_frontier()
                .find(|status| status.to_string() == *name)
                .ok_or_else(|| {
                    let known: Vec<String> = on_a_frontier().map(|s| s.to_string()).collect();
                    bad_input(format!("frontier is one of {}", known.join(", ")))
                })
        })
        .collect::<ApiResult<_>>()?;
    let hops = q
        .number("hops")?
        .map(|hops| {
            u8::try_from(hops)
                .ok()
                .filter(|hops| *hops <= PROJECT_GRAPH_MAX_HOPS)
                .ok_or_else(|| bad_input(format!("hops is at most {PROJECT_GRAPH_MAX_HOPS}")))
        })
        .transpose()?;
    q.finish()?;
    Ok(ProjectGraphParams { frontier, hops })
}

/// The display statuses a frontier can be asked for.
fn on_a_frontier() -> impl Iterator<Item = DisplayStatus> {
    let all = DisplayStatus::ALL.into_iter();
    all.filter(|status| *status != DisplayStatus::Closed)
}

/// `GET /v1/projects/{key}/graph`: the project's frontier and what is near it, bounded. It takes
/// a turn of the page gate's: it reads up to a few thousand tasks, as pages of `list` do.
pub(super) async fn graph<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    ProjectPath(project): ProjectPath,
    query: Query,
) -> ApiResult<Response> {
    let mut params = graph_params(query)?;
    if params.frontier.is_empty() {
        params.frontier.extend(DisplayStatus::FRONTIER);
    }
    let query = ProjectGraphQuery {
        project,
        frontier: params.frontier,
        hops: params.hops.unwrap_or(GRAPH_HOPS),
    };
    let _turn = state.pages().graph().await?;
    let graph = state.store().project_graph(&query, state.now()).await?;
    let count = |n: usize| u32::try_from(n).map_err(|e| ApiError::internal(e.to_string()));
    let tasks = graph
        .tasks
        .into_iter()
        .map(|t| {
            let subtasks = t
                .subtasks
                .map(|s| {
                    Ok::<_, ApiError>(SubtaskCounts {
                        closed: count(s.closed)?,
                        total: count(s.total)?,
                    })
                })
                .transpose()?;
            Ok(ProjectGraphTask {
                id: t.task.id,
                title: t.task.title,
                kind: t.task.kind.into(),
                status: t.task.status.into(),
                display: t.display.into(),
                claimed_by: t.task.claimed_by,
                blocked_on: t.task.blocked_on.map(Into::into),
                downstream_open: count(t.downstream_open)?,
                subtasks,
            })
        })
        .collect::<ApiResult<_>>()?;
    json(&ProjectGraph {
        project: query.project,
        tasks,
        links: graph.links.iter().map(LinkView::from).collect(),
        truncated: graph.truncated,
        chains_truncated: graph.chains_truncated,
        closed_truncated: graph.closed_truncated,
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
    super::later::unsent_notices(&notices)?;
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
