//! The machines row (GitHub #227; docs/cli-and-api.md, "The HTTP API").
//!
//! - `POST /v1/machines` (`muster host report`): the caller's machine, the machine of its
//!   token, reports its load. The body holds numbers only and is closed, so nothing else is
//!   ever taken; a figure that can't be one is refused (exit 1) before the store sees it. The
//!   sample is stamped with `musterd`'s clock, never one the client sends. One machine gets
//!   one sample per [`MachineSample::MIN_GAP`]: a report sooner than that writes nothing and
//!   answers the sample already kept ([`Reports`]).
//! - `GET /v1/machines` (`muster host list`): every machine's samples of the last six hours
//!   ([`MachineSample::RETENTION`]), or from `since` within them.
//!
//! **Who may report and list whom:** a machine reports only for itself, since the machine is
//! its token's; any caller with a machine token lists every machine, as `GET /v1/agents`
//! does. The trust boundary is the machine (docs/security.md).

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use muster_api::{MachineList, MachineReport, MachineView};
use muster_core::{Machine, MachineReading, MachineSample};
use muster_store::{Store, Written};

use super::support::{Query, Seen, Write, bad_input, json, reply, stored};
use crate::AppState;
use crate::error::ApiResult;

/// Each machine's last kept sample, which caps how often one machine's reports are written.
/// It is this process's memory only: after a restart the next report is written.
#[derive(Debug, Default)]
pub(crate) struct Reports(Mutex<HashMap<Machine, MachineSample>>);

impl Reports {
    /// Takes `sample`'s machine's turn: `None` when the sample may be written, and then it
    /// is the machine's last; else the last one, less than [`MachineSample::MIN_GAP`] from
    /// it (either way, so a clock stepped back holds no machine off).
    fn take(&self, sample: &MachineSample) -> Option<MachineSample> {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kept) = last.get(&sample.machine)
            && sample.at.duration_since(kept.at).abs() < MachineSample::MIN_GAP
        {
            return Some(kept.clone());
        }
        last.insert(sample.machine.clone(), sample.clone());
        None
    }

    /// Gives the turn back, when `sample` wasn't written after all.
    fn give_back(&self, sample: &MachineSample) {
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if last.get(&sample.machine) == Some(sample) {
            last.remove(&sample.machine);
        }
    }
}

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
    let sample = MachineSample {
        machine: ctx.agent.machine().clone(),
        at: ctx.now,
        reading: reading.clone(),
    };
    if let Some(kept) = state.reports().take(&sample) {
        return Ok(reply(Written::Fresh(kept), &respond));
    }
    let written = state
        .store()
        .record_machine_sample(&ctx, reading, &respond)
        .await;
    // A refused write, or a retry answered from its record, stored nothing now.
    if !matches!(written, Ok(Written::Fresh(_))) {
        state.reports().give_back(&sample);
    }
    Ok(reply(written?, &respond))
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
