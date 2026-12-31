//! The operation that isn't built yet: it answers, as a problem, that it isn't available, so
//! the router's routes are still exactly `OPERATIONS`. So do the parameters of operations that
//! are built, as bad input: what the caller asked for would not be done.
//!
//! - `GET /v1/events`: R4 (docs/roadmap.md). ADR 0004 serves it from the notifier's read,
//!   the same one as `GET /v1/stream`, so that a commit that becomes visible late is
//!   repeated rather than skipped; a page read straight from the change feed would skip it.
//! - The living roadmap's, by the slice that builds each (docs/living-roadmap.md, "Building
//!   it"): an import's roadmap (2), `by=roadmap` (4) and the `plan` notice (5). Its reads' `at` and `since` (7) are
//!   refused where the rest of their parameters are read (`roadmap.rs`).

use std::collections::BTreeSet;

use axum::response::Response;
use muster_api::PickOrder;
use muster_core::{ExitCode, NoticeKind};

use super::support::{Seen, bad_input};
use crate::error::{ApiError, ApiResult};

/// `GET /v1/events`, until R4 serves it from the notifier's read (ADR 0004).
pub(super) async fn events(_: Seen) -> ApiResult<Response> {
    Err(ApiError::new(
        ExitCode::Unreachable,
        "the event feed isn't built yet (roadmap task R4)",
    ))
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
