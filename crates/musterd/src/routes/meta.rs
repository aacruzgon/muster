//! The server's own state: `status`, and the events of every task.

use axum::extract::State;
use axum::response::Response;
use muster_api::{API_VERSION, EventPage, EventsParams, HistoryView, ServerStatus};
use muster_core::{ExitCode, Versionstamp};
use muster_store::Store;

use super::support::{Query, Seen, json};
use crate::error::{ApiError, ApiResult};
use crate::{AppState, MIN_CLI_VERSION};

/// How many events a page holds when the request names no limit.
const DEFAULT_PAGE: u32 = 100;
/// The most events a page may hold, and the most commits the store reads at once.
const MAX_PAGE: u32 = 1000;

/// `GET /v1/status`.
pub(super) async fn status<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    query: Query,
) -> ApiResult<Response> {
    query.finish()?;
    let db = state.store().status().await?;
    state.vitals().set_schema_version(db.schema_version);
    json(&ServerStatus {
        api_version: API_VERSION,
        schema_version: db.schema_version.0,
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        surrealdb_version: db.surrealdb_version,
        min_cli_version: MIN_CLI_VERSION.to_owned(),
        now: state.now(),
    })
}

fn events_params(mut q: Query) -> ApiResult<EventsParams> {
    let params = EventsParams {
        after: q.one("after")?,
        limit: q.count("limit")?,
    };
    q.finish()?;
    Ok(params)
}

/// A page cursor: the versionstamp of the last commit the page holds.
fn cursor(text: &str) -> ApiResult<Versionstamp> {
    text.parse::<u64>()
        .map(Versionstamp::from_raw)
        .map_err(|_| {
            ApiError::new(
                ExitCode::BadInput,
                "after isn't a cursor from a previous page",
            )
        })
}

/// `GET /v1/events`: every task's history, in commit order, a page at a time.
///
/// A page holds whole commits, as many as fit in `limit` events (one, if that commit alone
/// has more: a commit is never split, or its cursor couldn't say where to resume). `next` is
/// the stamp of the page's last commit while more may follow, and the next page starts after
/// it.
pub(super) async fn events<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    query: Query,
) -> ApiResult<Response> {
    let params = events_params(query)?;
    let limit = params
        .limit
        .map_or(DEFAULT_PAGE, core::num::NonZeroU32::get);
    if limit > MAX_PAGE {
        return Err(ApiError::new(
            ExitCode::BadInput,
            format!("limit is at most {MAX_PAGE}"),
        ));
    }
    let after = params.after.as_deref().map(cursor).transpose()?;
    // The feed's start is inclusive, so a page after a cursor reads the cursor's own commit
    // again and drops it. Each commit holds at least one event, so `limit` commits are
    // enough to fill a page of `limit` events.
    let asked = limit.saturating_add(1).min(MAX_PAGE);
    let asked = core::num::NonZeroU32::new(asked).unwrap_or(core::num::NonZeroU32::MIN);
    let sets = state
        .store()
        .changes_since(after.unwrap_or(Versionstamp::ZERO), asked)
        .await?;
    let read = sets.len();
    let mut events = Vec::new();
    let mut last = None;
    let mut more = false;
    let budget = usize::try_from(limit).unwrap_or(usize::MAX);
    for set in sets
        .into_iter()
        .filter(|set| Some(set.versionstamp) > after)
    {
        let fits = events.len().saturating_add(set.entries.len()) <= budget;
        if !fits && !events.is_empty() {
            more = true;
            break;
        }
        events.extend(set.entries.iter().map(HistoryView::from));
        last = Some(set.versionstamp);
    }
    // A full read may have left commits behind.
    more |= read >= usize::try_from(asked.get()).unwrap_or(usize::MAX);
    json(&EventPage {
        events,
        next: last.filter(|_| more).map(|stamp| stamp.to_string()),
    })
}
