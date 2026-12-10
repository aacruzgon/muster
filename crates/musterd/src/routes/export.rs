//! `GET /v1/export`: every project, task, edge and note as `application/x-ndjson` lines of
//! [`ExportLine`] (roadmap **B1**).
//!
//! Each line is a compact JSON object followed by `\n`: projects first, then tasks (without
//! claim tokens, through [`TaskView`]), then edges, then notes, all from one read-only store
//! snapshot. An empty database answers `200 OK` with an empty body.

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::Response;
use muster_api::{ExportLine, LinkView, NoteView, ProjectView, TaskView};
use muster_store::Store;

use super::support::{Query, Seen};
use crate::AppState;
use crate::error::{ApiError, ApiResult};

/// The media type of `GET /v1/export` (`openapi.yaml`).
const NDJSON: &str = "application/x-ndjson";

/// `GET /v1/export`.
pub(super) async fn export<S: Store>(
    _: Seen,
    State(state): State<AppState<S>>,
    query: Query,
) -> ApiResult<Response> {
    query.finish()?;
    let snapshot = state.store().export().await?;
    let mut body = Vec::new();
    let mut push = |line: &ExportLine| -> ApiResult<()> {
        serde_json::to_writer(&mut body, line)
            .map_err(|_| ApiError::internal("an export line could not be written"))?;
        body.push(b'\n');
        Ok(())
    };
    for project in &snapshot.projects {
        push(&ExportLine::Project(ProjectView::from(project)))?;
    }
    for task in &snapshot.tasks {
        push(&ExportLine::Task(Box::new(TaskView::from(task))))?;
    }
    for link in &snapshot.links {
        push(&ExportLine::Link(LinkView::from(link)))?;
    }
    for note in &snapshot.notes {
        push(&ExportLine::Note(NoteView::from(note)))?;
    }
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    Ok(response)
}
