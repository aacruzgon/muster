//! The operations that aren't built yet: they answer, as problems, that they aren't
//! available, so the router's routes are still exactly `OPERATIONS`. So do the parameters of
//! operations that are built, as bad input: what the caller asked for would not be done.
//!
//! - `GET /v1/events`: R4 (docs/roadmap.md). ADR 0004 serves it from the notifier's read,
//!   the same one as `GET /v1/stream`, so that a commit that becomes visible late is
//!   repeated rather than skipped; a page read straight from the change feed would skip it.
//! - The living roadmap's, by the slice that builds each (docs/living-roadmap.md, "Building
//!   it"): its two operations and an import's roadmap (2), `by=roadmap` (4), the `plan` notice
//!   (5), and `at` and `since` (7).

use std::collections::BTreeSet;

use axum::response::Response;
use muster_api::{PickOrder, RoadmapBody, RoadmapParams};
use muster_core::{ExitCode, NoticeKind, RoadmapRequest};

use super::support::{ProjectPath, Query, Seen, Write, bad_input};
use crate::error::{ApiError, ApiResult};

/// `GET /v1/events`, until R4 serves it from the notifier's read (ADR 0004).
pub(super) async fn events(_: Seen) -> ApiResult<Response> {
    Err(ApiError::new(
        ExitCode::Unreachable,
        "the event feed isn't built yet (roadmap task R4)",
    ))
}

fn no_roadmap() -> ApiError {
    ApiError::new(
        ExitCode::Unreachable,
        "the roadmap isn't built yet (living roadmap, slice 2)",
    )
}

fn roadmap_params(mut q: Query) -> ApiResult<RoadmapParams> {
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

/// `GET /v1/projects/{key}/roadmap`, until slice 2 reads it.
pub(super) async fn roadmap(_: Seen, _: ProjectPath, query: Query) -> ApiResult<Response> {
    roadmap_params(query)?;
    Err(no_roadmap())
}

/// `POST /v1/projects/{key}/roadmap`, until slice 2 writes it.
pub(super) async fn change_roadmap(
    _: Seen,
    _: ProjectPath,
    Write { body, .. }: Write<RoadmapBody>,
) -> ApiResult<Response> {
    RoadmapRequest::try_from(body).map_err(|e| bad_input(e.to_string()))?;
    Err(no_roadmap())
}

/// Refuses to list or pick by the roadmap, until slice 4 does.
pub(super) fn by_roadmap(by: Option<PickOrder>) -> ApiResult<()> {
    match by {
        None => Ok(()),
        Some(PickOrder::Roadmap) => Err(bad_input(
            "by=roadmap isn't built yet (living roadmap, slice 4)",
        )),
    }
}

/// Refuses a subscription that would wait for notices nothing sends, until slice 5 does.
pub(super) fn plan_notices(notices: &BTreeSet<NoticeKind>) -> ApiResult<()> {
    if notices.contains(&NoticeKind::Plan) {
        return Err(bad_input(
            "plan notices aren't built yet (living roadmap, slice 5)",
        ));
    }
    Ok(())
}

/// Why an import refuses a file with a roadmap, until slice 2 writes one: leaving it out would
/// lose the plan without a word.
pub(super) const NO_ROADMAP_IMPORT: &str =
    "importing a roadmap isn't built yet (living roadmap, slice 2)";
