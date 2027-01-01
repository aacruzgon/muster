//! `GET /v1/export`: every project, task, edge and note as `application/x-ndjson` lines of
//! [`ExportLine`] (roadmap **B1**).
//!
//! Each line is a compact JSON object followed by `\n`: projects first, then the procedure
//! definitions, then tasks (without claim tokens, through [`TaskView`]), then edges, then
//! notes, all from one read-only store snapshot. An empty database answers `200 OK` with an
//! empty body.
//!
//! **Definitions are sent only with `?procedures=true`**, since a CLI from before procedures
//! takes no record it doesn't know (docs/procedures.md, "Export"). `?project=P` narrows the
//! export to one project, with every edge that has an end among its tasks.
//!
//! The answer streams (GitHub #392): the store reads the export a page of [`EXPORT_PAGE`]
//! records at a time ([`Store::export`]), and each page is written to the answer before the
//! next is read, so `musterd` holds a few pages, never the database. A page of tasks or notes
//! is cut at [`PAGE_BYTES`] of text too (GitHub #444), so large records don't make large
//! pages. The first page, the
//! projects, is read before the answer starts, so a store that can't be read is a problem
//! (503, exit 6) as for any other read. A page that fails later can no longer change the
//! status: the answer is cut off without its last chunk, which the client reads as a broken
//! transfer, never as a whole export.

use core::num::NonZeroU32;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::Response;
use futures_util::stream::{self, StreamExt as _};
use muster_api::{ExportLine, LinkView, NoteView, ProjectView, TaskView};
use muster_store::{ExportPage, ExportPages, ExportScope, Store, StoreError};

use super::procedures::view;
use super::support::{Query, Seen};
use super::tasks::PAGE_BYTES;
use crate::AppState;
use crate::error::{ApiError, ApiResult};

/// The media type of `GET /v1/export` (`openapi.yaml`).
const NDJSON: &str = "application/x-ndjson";

/// How many records the store reads in one page of an export: at N4's scale a page of tasks
/// is about 1 MB of JSON, read in well under the 2-second deadline.
const EXPORT_PAGE: NonZeroU32 = NonZeroU32::new(1000).expect("not zero");

/// Why an export's answer was cut off after it started.
#[derive(Debug, thiserror::Error)]
enum CutOff {
    /// A page couldn't be read.
    #[error("an export page could not be read")]
    Store(#[source] StoreError),
    /// A line couldn't be written.
    #[error("an export line could not be written")]
    Line(#[source] serde_json::Error),
}

/// A page's lines, each a compact [`ExportLine`] and `\n`.
pub(crate) fn lines(page: &ExportPage) -> Result<Bytes, serde_json::Error> {
    let mut body = Vec::new();
    let mut push = |line: &ExportLine| -> Result<(), serde_json::Error> {
        serde_json::to_writer(&mut body, line)?;
        body.push(b'\n');
        Ok(())
    };
    match page {
        ExportPage::Projects(projects) => {
            for project in projects {
                push(&ExportLine::Project(ProjectView::from(project)))?;
            }
        }
        ExportPage::Procedure(procedure) => {
            push(&ExportLine::Procedure(Box::new(view(procedure))))?;
        }
        ExportPage::Tasks(tasks) => {
            for task in tasks {
                push(&ExportLine::Task(Box::new(TaskView::exported(task))))?;
            }
        }
        ExportPage::Links(links) => {
            for link in links {
                push(&ExportLine::Link(LinkView::from(link)))?;
            }
        }
        ExportPage::Notes(notes) => {
            for note in notes {
                push(&ExportLine::Note(NoteView::whole(note)))?;
            }
        }
    }
    Ok(Bytes::from(body))
}

/// The chunks of the answer after the first: one a page, until the pages end or one fails.
fn rest(pages: ExportPages) -> impl futures_util::Stream<Item = Result<Bytes, CutOff>> + Send {
    stream::unfold(Some(pages), |pages| async move {
        let mut pages = pages?;
        let chunk = match pages.next().await? {
            Ok(page) => lines(&page).map_err(CutOff::Line),
            Err(e) => Err(CutOff::Store(e)),
        };
        if let Err(e) = &chunk {
            tracing::warn!(error = %e, "cutting off an export");
            return Some((chunk, None));
        }
        Some((chunk, Some(pages)))
    })
}

/// `GET /v1/export`.
pub(super) async fn export<S: Store>(
    _: Seen,
    State(state): State<AppState<S>>,
    mut query: Query,
) -> ApiResult<Response> {
    let scope = ExportScope {
        project: query.one("project")?,
        procedures: query.flag("procedures")?,
    };
    query.finish()?;
    let mut pages = state.store().export_scoped(scope, EXPORT_PAGE, PAGE_BYTES);
    let first = pages
        .next()
        .await
        .ok_or_else(|| ApiError::internal("an export ended before its first page"))??;
    let first =
        lines(&first).map_err(|_| ApiError::internal("an export line could not be written"))?;
    // Fused: hyper may poll a body again after its end, and neither part may be polled then.
    let body = stream::once(async { Ok::<_, CutOff>(first) })
        .chain(rest(pages))
        .fuse();
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    Ok(response)
}
