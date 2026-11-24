//! Tasks: the lists and searches, one task with its history, its graph, and creating and
//! editing one.

use core::num::NonZeroU32;
use std::collections::BTreeSet;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{
    CreateTaskBody, EditTaskBody, Graph, GraphParams, HistoryView, LinkView, ListParams, NoteView,
    ReadyParams, SearchHitView, SearchParams, SearchResults, ShowParams, TaskDetail, TaskList,
    TaskView,
};
use muster_core::{Link, LinkKind, Task, TaskId};
use muster_store::{EditGuard, NewTask, ReadyQuery, Store, TaskFilter, TaskPatch};

use super::support::{Query, Seen, TaskPath, Write, json, reply, stored, task_view};
use crate::AppState;
use crate::error::ApiResult;

/// How many tasks `ready` and `search` list when the request names no limit.
const DEFAULT_LIMIT: NonZeroU32 = NonZeroU32::new(20).unwrap();
/// How many hops `graph` follows when the request names no depth.
const DEFAULT_DEPTH: NonZeroU32 = NonZeroU32::new(3).unwrap();

fn views(tasks: &[Task]) -> Vec<TaskView> {
    tasks.iter().map(TaskView::from).collect()
}

fn ready_params(mut q: Query) -> ApiResult<ReadyParams> {
    let params = ReadyParams {
        project: q.one("project")?,
        label: q.all("label")?,
        limit: q.count("limit")?,
    };
    q.finish()?;
    Ok(params)
}

fn list_params(mut q: Query) -> ApiResult<ListParams> {
    let params = ListParams {
        project: q.one("project")?,
        status: q.all("status")?.into_iter().collect(),
        label: q.all("label")?,
        claimed_by: q.one("claimed_by")?,
    };
    q.finish()?;
    Ok(params)
}

fn search_params(mut q: Query) -> ApiResult<SearchParams> {
    let text = q.one("q")?;
    let params = SearchParams {
        q: text.ok_or_else(|| {
            crate::error::ApiError::new(muster_core::ExitCode::BadInput, "q: search text is needed")
        })?,
        project: q.one("project")?,
        limit: q.count("limit")?,
    };
    q.finish()?;
    Ok(params)
}

fn show_params(mut q: Query) -> ApiResult<ShowParams> {
    let params = ShowParams {
        events: q.flag("events")?,
        notes: q.flag("notes")?,
    };
    q.finish()?;
    Ok(params)
}

fn graph_params(mut q: Query) -> ApiResult<GraphParams> {
    let params = GraphParams {
        depth: q.count("depth")?,
    };
    q.finish()?;
    Ok(params)
}

/// `GET /v1/ready`.
pub(super) async fn ready<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    query: Query,
) -> ApiResult<Response> {
    let params = ready_params(query)?;
    let query = ReadyQuery {
        project: params.project,
        labels: params.label.into_iter().collect(),
        limit: params.limit.unwrap_or(DEFAULT_LIMIT),
    };
    let tasks = state.store().ready(&query, state.now()).await?;
    json(&TaskList {
        tasks: views(&tasks),
    })
}

/// `GET /v1/tasks`.
pub(super) async fn list<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    query: Query,
) -> ApiResult<Response> {
    let params = list_params(query)?;
    let filter = TaskFilter {
        project: params.project,
        statuses: params.status,
        labels: params.label.into_iter().collect(),
        claimed_by: params.claimed_by,
    };
    let tasks = state.store().tasks(&filter).await?;
    json(&TaskList {
        tasks: views(&tasks),
    })
}

/// `GET /v1/search`: one hit per task, as the store ranks them.
pub(super) async fn search<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    query: Query,
) -> ApiResult<Response> {
    let params = search_params(query)?;
    let found = state
        .store()
        .search(
            params.project.as_ref(),
            &params.q,
            params.limit.unwrap_or(DEFAULT_LIMIT),
        )
        .await?;
    let mut hits = Vec::with_capacity(found.len());
    for hit in found {
        let task = state.store().task(&hit.task).await?;
        hits.push(SearchHitView {
            task: TaskView::from(&task),
            matched: hit.matched,
        });
    }
    json(&SearchResults { hits })
}

/// `GET /v1/tasks/{id}`: the task, its edges in both directions, and its notes and events
/// when asked for.
pub(super) async fn show<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    query: Query,
) -> ApiResult<Response> {
    let params = show_params(query)?;
    let store = state.store();
    let task = store.task(&id).await?;
    let links = store.links(&id, NonZeroU32::MIN).await?;
    let notes = if params.notes {
        Some(store.notes(&id).await?.iter().map(NoteView::from).collect())
    } else {
        None
    };
    let events = if params.events {
        Some(
            store
                .events(&id)
                .await?
                .iter()
                .map(HistoryView::from)
                .collect(),
        )
    } else {
        None
    };
    json(&TaskDetail {
        task: TaskView::from(&task),
        links: links.iter().map(LinkView::from).collect(),
        notes,
        events,
    })
}

/// The `blocks` and `parent_of` edges reached from `root` through such edges alone, within
/// `depth` hops. The store's walk follows every kind, so an edge it reached through a
/// `relates_to` or `duplicates` hop is dropped here, not just the hop itself; no walk that
/// stays on these two kinds is longer than the store's, so none is missed.
fn graph_edges(root: &TaskId, links: &[Link], depth: NonZeroU32) -> Vec<Link> {
    let tree: Vec<&Link> = links
        .iter()
        .filter(|link| matches!(link.kind(), LinkKind::Blocks | LinkKind::ParentOf))
        .collect();
    let mut seen = BTreeSet::from([root.clone()]);
    let mut frontier = vec![root.clone()];
    let mut kept = BTreeSet::new();
    for _ in 0..depth.get() {
        let mut next = Vec::new();
        for (i, link) in tree.iter().enumerate() {
            let ends = [link.from(), link.to()];
            if ends.iter().any(|end| frontier.contains(end)) {
                kept.insert(i);
                for end in ends {
                    if seen.insert(end.clone()) {
                        next.push(end.clone());
                    }
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    kept.into_iter().map(|i| tree[i].clone()).collect()
}

/// `GET /v1/tasks/{id}/graph`: the `blocks` and `parent_of` edges within the depth.
pub(super) async fn graph<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    query: Query,
) -> ApiResult<Response> {
    let params = graph_params(query)?;
    let depth = params.depth.unwrap_or(DEFAULT_DEPTH);
    let links = state.store().links(&id, depth).await?;
    json(&Graph {
        links: graph_edges(&id, &links, depth)
            .iter()
            .map(LinkView::from)
            .collect(),
        root: id,
    })
}

/// `POST /v1/tasks`.
pub(super) async fn create<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<CreateTaskBody>,
) -> ApiResult<Response> {
    let new = NewTask {
        project: body.project,
        title: body.title,
        body: body.body,
        kind: body.kind,
        priority: body.priority,
        labels: body.labels,
        acceptance: body.acceptance,
        files: body.files,
        blocks: body.blocks,
        parent: body.parent,
    };
    let respond = stored(StatusCode::CREATED, task_view);
    let written = state.store().create_task(&ctx, new, &respond).await?;
    Ok(reply(written, &respond))
}

/// `PATCH /v1/tasks/{id}`: refused while another agent holds the claim, unless `force`.
pub(super) async fn edit<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<EditTaskBody>,
) -> ApiResult<Response> {
    let guard = if body.force {
        EditGuard::Force
    } else {
        EditGuard::RespectClaim
    };
    let patch = TaskPatch {
        title: body.title,
        body: body.body,
        priority: body.priority,
        add_labels: body.add_labels,
        remove_labels: body.remove_labels,
        acceptance: body.acceptance,
        files: body.files,
    };
    let respond = stored(StatusCode::OK, task_view);
    let written = state
        .store()
        .edit_task(&ctx, &id, patch, guard, &respond)
        .await?;
    Ok(reply(written, &respond))
}
