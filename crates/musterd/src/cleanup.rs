//! `request` row cleanup after 24 hours and agent retirement after 30 days: task D3
//! (docs/roadmap.md; docs/data-model.md); notices deleted after 30 days: R4; machine samples
//! deleted after six hours (GitHub #227); the compact feed's copies of events after 30 days
//! (GitHub #620).
//!
//! All go by `musterd`'s clock: a `request` row (an idempotency record) written more than
//! [`REQUEST_RETENTION`] ago is deleted ([`Store::purge_requests`]), a notice created more than
//! [`NOTICE_RETENTION`] ago is deleted from its inbox ([`Store::purge_notices`]), a machine sample
//! taken more than [`MachineSample::RETENTION`] ago is deleted ([`Store::purge_machine_samples`]),
//! an agent with no request for [`Agent::RETIRE_AFTER`] is marked retired, its row kept so the
//! history still resolves ([`Store::retire_agents`]), and the compact feed's copy of an event
//! recorded more than [`FEED_COPY_RETENTION`] ago is deleted ([`Store::purge_feed_copies`]). A pass runs [`CLEANUP_DELAY`] after the start and
//! then every [`CLEANUP_INTERVAL`]; a pass that fails, or that the clock guard holds, is
//! tried again after [`CLEANUP_RETRY`].

use core::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_core::{Agent, AgentId, MachineSample};
use muster_store::{FEED_COPY_RETENTION, NOTICE_RETENTION, Store, StoreError, StoreResult};

use crate::{AppState, ClockState};

/// How long an idempotency record is kept (docs/concurrency.md): a repeat of a request
/// within it gets the first answer back.
pub const REQUEST_RETENTION: SignedDuration = SignedDuration::from_hours(24);

/// How often a pass runs. Neither cutoff is tight: a record or an agent is at most this
/// much past it when the pass finds it.
pub const CLEANUP_INTERVAL: Duration = Duration::from_hours(1);

/// How long after the start the first pass runs: well after the clock guard's first
/// reading, so the first pass isn't held by its cautious start.
pub const CLEANUP_DELAY: Duration = Duration::from_secs(60);

/// How long after a failed or held pass the next one runs.
pub const CLEANUP_RETRY: Duration = Duration::from_secs(60);

/// The cleanup, beside the API from the start (see the module's documentation).
/// [`crate::serve_with_store`] drops it when the API stops: every `await` in it is a sleep
/// or a store call, and dropping it there loses nothing, since each pass starts again from
/// the store's state. It never returns while the server runs.
///
/// # Errors
/// Never: a failed pass is logged and tried again.
pub async fn run<S: Store + 'static>(state: AppState<S>) -> anyhow::Result<()> {
    tokio::time::sleep(CLEANUP_DELAY).await;
    loop {
        let wait = match clean(&state).await {
            Ok(CleanupPass::Cleaned(cleaned)) => {
                log_cleaned(&cleaned);
                CLEANUP_INTERVAL
            }
            Ok(CleanupPass::Held) => {
                tracing::debug!("the cleanup is held: the clock is behind the change feed");
                CLEANUP_RETRY
            }
            Err(error @ (StoreError::Busy | StoreError::Unavailable(_))) => {
                tracing::warn!(error = %error, "the cleanup failed; trying again shortly");
                CLEANUP_RETRY
            }
            Err(error) => {
                tracing::error!(error = %error, "the cleanup failed");
                CLEANUP_RETRY
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// What one pass of the cleanup did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub enum CleanupPass {
    /// Nothing was read or written: the clock is behind the change feed, or not yet
    /// checked.
    Held,
    /// The pass ran.
    Cleaned(Cleaned),
}

/// What a pass that ran removed and retired.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Cleaned {
    /// The pass's `now`, `musterd`'s clock.
    pub at: Timestamp,
    /// How many `request` rows it deleted.
    pub requests: u64,
    /// How many notices it deleted.
    pub notices: u64,
    /// How many machine samples it deleted.
    pub machine_samples: u64,
    /// The agents it marked retired.
    pub retired: Vec<AgentId>,
    /// How many of the compact feed's copies of events it deleted.
    pub feed_copies: u64,
}

/// One pass at `musterd`'s clock now: deletes the `request` rows written before
/// `now - `[`REQUEST_RETENTION`], the notices created before `now - `[`NOTICE_RETENTION`] and
/// the machine samples taken before `now - `[`MachineSample::RETENTION`], marks retired the
/// agents unseen since `now - `[`Agent::RETIRE_AFTER`], then deletes the compact feed's copies of
/// the events recorded before `now - `[`FEED_COPY_RETENTION`]: last, since it can read the most.
/// Held while the clock guard's verdict is [`ClockState::BehindFeed`], since each writes.
///
/// # Errors
/// The store's, from the first step that fails; the steps before it have committed, and the
/// next pass does every one again.
pub async fn clean<S: Store>(state: &AppState<S>) -> StoreResult<CleanupPass> {
    if state.vitals().clock() == ClockState::BehindFeed {
        return Ok(CleanupPass::Held);
    }
    let at = state.now();
    let requests = state
        .store()
        .purge_requests(cutoff(at, REQUEST_RETENTION))
        .await?;
    let notices = state
        .store()
        .purge_notices(cutoff(at, NOTICE_RETENTION))
        .await?;
    let machine_samples = state
        .store()
        .purge_machine_samples(cutoff(at, MachineSample::RETENTION))
        .await?;
    let retired = state
        .store()
        .retire_agents(cutoff(at, Agent::RETIRE_AFTER))
        .await?;
    let feed_copies = state
        .store()
        .purge_feed_copies(cutoff(at, FEED_COPY_RETENTION))
        .await?;
    Ok(CleanupPass::Cleaned(Cleaned {
        at,
        requests,
        notices,
        machine_samples,
        retired,
        feed_copies,
    }))
}

/// `at - age`, or the earliest instant there is when that is out of range: nothing is that
/// old, so nothing is cleaned.
fn cutoff(at: Timestamp, age: SignedDuration) -> Timestamp {
    at.checked_sub(age).unwrap_or(Timestamp::MIN)
}

fn log_cleaned(cleaned: &Cleaned) {
    for agent in &cleaned.retired {
        tracing::info!(%agent, "agent retired after 30 days without a request");
    }
    tracing::info!(
        requests = cleaned.requests,
        notices = cleaned.notices,
        machine_samples = cleaned.machine_samples,
        retired = cleaned.retired.len(),
        feed_copies = cleaned.feed_copies,
        "cleanup done"
    );
}

#[cfg(test)]
mod tests;
