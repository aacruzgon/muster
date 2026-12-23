//! The server's own state: `status`.

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::response::Response;
use muster_api::{API_VERSION, ServerStatus};
use muster_core::ExitCode;
use muster_store::Store;
use tokio::time::timeout;

use super::support::{Seen, json};
use crate::error::{ApiError, ApiResult};
use crate::{AppState, MIN_CLI_VERSION, READYZ_TIMEOUT};

/// `GET /v1/status`.
pub(super) async fn status<S: Store + 'static>(
    State(state): State<AppState<S>>,
    mut parts: Parts,
) -> ApiResult<Response> {
    // The CLI needs the database problem before its attempt times out, so it can
    // continue to /doctor. Don't spend a store deadline recording the agent first.
    let (seen, db) = tokio::join!(
        timeout(READYZ_TIMEOUT, Seen::from_request_parts(&mut parts, &state)),
        timeout(READYZ_TIMEOUT, state.store().status()),
    );
    match seen {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => return Err(error),
        Err(_) => tracing::warn!("timed out recording the agent for /v1/status"),
    }
    let db = db.map_err(|_| {
        ApiError::new(ExitCode::Unreachable, "the database didn't answer in time")
    })??;
    state.vitals().set_schema_version(db.schema_version);
    json(&ServerStatus {
        api_version: API_VERSION,
        schema_version: db.schema_version.0,
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        surrealdb_version: db.surrealdb_version,
        min_cli_version: MIN_CLI_VERSION.to_owned(),
        now: state.now(),
        lease_warn_before: Some(format!("{:#}", state.config().leases.warn_before())),
    })
}
