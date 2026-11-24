//! The server's own state: `status`.

use axum::extract::State;
use axum::response::Response;
use muster_api::{API_VERSION, ServerStatus};
use muster_store::Store;

use super::support::{Query, Seen, json};
use crate::error::ApiResult;
use crate::{AppState, MIN_CLI_VERSION};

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
