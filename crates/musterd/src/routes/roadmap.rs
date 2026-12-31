//! A project's roadmap (docs/living-roadmap.md, "Contract and schema"): what it shows and what
//! changes it. The rules are `muster-core`'s; what is here reads the request and writes the
//! answer.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{RoadmapBody, RoadmapChanges, RoadmapParams, RoadmapView};
use muster_core::{PlanView, RoadmapRequest};
use muster_store::{RoadmapChanged, RoadmapQuery, RoadmapWrite, Store, Written};

use super::support::{Launcher, ProjectPath, Query, Seen, Write, bad_input, json, reply, stored};
use crate::AppState;
use crate::error::{ApiError, ApiResult};

fn params(mut q: Query) -> ApiResult<RoadmapParams> {
    let params = RoadmapParams {
        under: q.one("under")?,
        closed: q.flag("closed")?,
        at: q.one("at")?,
        since: q.one("since")?,
        summary: q.flag("summary")?,
    };
    q.finish()?;
    if params.at.is_some() || params.since.is_some() {
        return Err(bad_input(
            "at and since aren't built yet (living roadmap, slice 7)",
        ));
    }
    if params.summary && (params.under.is_some() || params.closed) {
        return Err(bad_input(
            "summary leaves the tasks out, so it takes no under or closed",
        ));
    }
    Ok(params)
}

/// `GET /v1/projects/{key}/roadmap`. It takes a turn of the page gate's, as the project's graph
/// does: it reads as many tasks and more.
pub(super) async fn read<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    ProjectPath(project): ProjectPath,
    query: Query,
) -> ApiResult<Response> {
    let params = params(query)?;
    let query = RoadmapQuery {
        project,
        view: if params.summary {
            PlanView::Summary
        } else {
            PlanView::Plan {
                under: params.under,
                closed: params.closed,
            }
        },
    };
    let _turn = state.pages().graph().await?;
    let roadmap = state.store().roadmap(&query, state.now()).await?;
    let view = RoadmapView::try_from(&roadmap).map_err(|e| ApiError::internal(e.to_string()))?;
    json(&view)
}

/// `POST /v1/projects/{key}/roadmap`.
pub(super) async fn change<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    ProjectPath(project): ProjectPath,
    Launcher(launcher): Launcher,
    Write { ctx, body }: Write<RoadmapBody>,
) -> ApiResult<Response> {
    let dry_run = body.dry_run;
    let request = RoadmapRequest::try_from(body).map_err(|e| bad_input(e.to_string()))?;
    let write = RoadmapWrite {
        project,
        request,
        dry_run,
        launcher,
    };
    let respond = stored(StatusCode::OK, |changed: &RoadmapChanged| {
        let RoadmapWrite {
            project,
            request,
            dry_run,
            ..
        } = &changed.write;
        RoadmapChanges::new(
            project.clone(),
            &request.reason,
            *dry_run,
            &changed.decision,
        )
    });
    let written = state.store().change_roadmap(&ctx, &write, &respond).await?;
    if let Written::Fresh(changed) = &written
        && !dry_run
    {
        // What has new text to search: a root, a gate and a closing report.
        let decision = &changed.decision;
        let root = decision.root.iter().map(|root| &root.epic.id);
        for id in root.chain(&decision.gated).chain(&decision.closed) {
            state.search().changed(id);
        }
    }
    Ok(reply(written, &respond))
}
