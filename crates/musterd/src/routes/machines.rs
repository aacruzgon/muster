//! The machines row (GitHub #227; docs/cli-and-api.md, "The HTTP API").
//!
//! - `POST /v1/machines` (`muster host report`): the caller's machine, the machine of its
//!   token, reports its load. The body holds numbers only and is closed, so nothing else is
//!   ever taken; a figure that can't be one is refused (exit 1) before the store sees it. The
//!   sample is stamped with `musterd`'s clock, never one the client sends.
//! - `GET /v1/machines` (`muster host list`): every machine's samples of the last six hours
//!   ([`MachineSample::RETENTION`]), or from `since` within them.
//!
//! **Who may report and list whom:** a machine reports only for itself, since the machine is
//! its token's; any caller with a machine token lists every machine, as `GET /v1/agents`
//! does. The trust boundary is the machine (docs/security.md).

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use muster_api::{MachineList, MachineReport, MachineView};
use muster_core::{MachineReading, MachineSample};
use muster_store::Store;

use super::support::{Query, Seen, Write, bad_input, json, reply, stored};
use crate::AppState;
use crate::error::ApiResult;

/// `POST /v1/machines`.
pub(super) async fn report<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<MachineReport>,
) -> ApiResult<Response> {
    let reading = MachineReading::from(body);
    reading.check().map_err(|e| bad_input(e.to_string()))?;
    let respond = stored(StatusCode::OK, |sample: &MachineSample| MachineView {
        machine: sample.machine.clone(),
        samples: vec![sample.into()],
    });
    let written = state
        .store()
        .record_machine_sample(&ctx, reading, &respond)
        .await?;
    Ok(reply(written, &respond))
}

/// `GET /v1/machines`.
pub(super) async fn list<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    mut query: Query,
) -> ApiResult<Response> {
    let since: Option<Timestamp> = query.one("since")?;
    query.finish()?;
    let kept = state
        .now()
        .checked_sub(MachineSample::RETENTION)
        .unwrap_or(Timestamp::MIN);
    let since = since.map_or(kept, |since| since.max(kept));
    let samples = state.store().machine_samples(since).await?;
    json(&MachineList::of(&samples))
}
