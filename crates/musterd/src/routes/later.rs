//! The operation that isn't built yet: it answers, as a problem, that it isn't available, so
//! the router's routes are still exactly `OPERATIONS`. So do the parameters of operations that
//! are built, as bad input: what the caller asked for would not be done.
//!
//! - `GET /v1/events`: R4 (docs/roadmap.md). ADR 0004 serves it from the notifier's read,
//!   the same one as `GET /v1/stream`, so that a commit that becomes visible late is
//!   repeated rather than skipped; a page read straight from the change feed would skip it.
//! - The living roadmap's, by the slice that builds each (docs/living-roadmap.md, "Building
//!   it"): `by=roadmap` (4) and the `plan` notice (5). Its reads' `at` and `since` (7) are
//!   refused where the rest of their parameters are read (`roadmap.rs`).
//! - The comments', by slice 6 (docs/ci-events.md, "Building it > Phase 1b: the comments"):
//!   the `comment` notice, `outside=true`, and a note of kind `outside`, whose text every
//!   reader of the task would get until `musterd` withholds it.

use std::collections::BTreeSet;

use axum::response::Response;
use muster_api::PickOrder;
use muster_core::{ExitCode, NoteKind, NoticeKind};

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

/// Refuses a subscription that would wait for notices nothing sends: `plan`, until the living
/// roadmap's slice 5 does, and `comment`, until the comments' slice 6 does.
pub(super) fn unsent_notices(notices: &BTreeSet<NoticeKind>) -> ApiResult<()> {
    if notices.contains(&NoticeKind::Plan) {
        return Err(bad_input(
            "plan notices aren't built yet (living roadmap, slice 5)",
        ));
    }
    if notices.contains(&NoticeKind::Comment) {
        return Err(bad_input(
            "comment notices aren't built yet (CI results as events, slice 6)",
        ));
    }
    Ok(())
}

/// Refuses to write a note from outside, until slice 6 withholds its text.
pub(super) fn outside_note(kind: NoteKind) -> ApiResult<()> {
    if kind == NoteKind::Outside && false {
        return Err(bad_input(
            "outside notes aren't built yet (CI results as events, slice 6)",
        ));
    }
    Ok(())
}

/// Refuses to show the text of notes from outside, until slice 6 knows who may see it.
pub(super) fn outside_text(outside: bool) -> ApiResult<()> {
    if outside {
        return Err(bad_input(
            "outside=true isn't built yet (CI results as events, slice 6)",
        ));
    }
    Ok(())
}
