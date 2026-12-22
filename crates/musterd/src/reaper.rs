//! The lease reaper (its decision is `muster_core::decide_expiry`) and the clock guard
//! (writes refused while the clock is behind the change feed, ADR 0004): task D3
//! (docs/roadmap.md).
//!
//! # The clock guard
//!
//! A versionstamp is the PC's wall clock, so after a clock step back and a SurrealDB
//! restart new commits could get stamps below ones the notifier already delivered, and be
//! skipped for good. `musterd` therefore makes no write while its clock is behind the
//! newest stamp in the change feed ([`muster_core::check_clock`]): every request write is
//! refused with exit 5 (the routes read [`Vitals::clock`](crate::Vitals::clock)), `/readyz`
//! fails, and the reaper and the cleanup hold their passes. The guard reads the feed
//! every [`GUARD_INTERVAL`] ([`check_clock`]) and lets writes through again once the clock
//! has passed every stamp.
//!
//! The `Store` trait doesn't say when the store opens a new connection, so rather than
//! checking on each one (ADR 0004), the guard checks every second, which covers a new
//! connection within a second, and a step back the notifier hasn't seen yet as well.
//!
//! Until its first reading the guard counts the clock as behind, so no write slips in
//! between the start of the API and the first reading.
//!
//! # The reaper
//!
//! Every `leases.reaper_interval` (30 seconds by default) it ends the leases that ran out
//! by `musterd`'s clock ([`Store::expire_leases`], one transaction per task, each deciding
//! with [`muster_core::decide_expiry`] on the task as it reads it then), so a lease renewed
//! since the pass began is kept. A failed pass is logged and tried again on the next one
//! (docs/concurrency.md, "Retries and timeouts").
//!
//! On the same pass it warns each holder whose lease has less than `[leases] warn_before`
//! left ([`muster_core::lease_warning_due`]): a `lease_expiring` notice, handed to the
//! notifier's write ([`crate::notifier::Hub::submit`]). Its source is the lease end it warns
//! of, so the next pass finds the same lease and writes nothing, and a lease renewed and left
//! to run out again warns again (R4).

use core::num::NonZeroU32;
use core::time::Duration;

use anyhow::Context;
use jiff::Timestamp;
use std::collections::BTreeSet;

use muster_core::{ClockCheck, Status, Versionstamp, lease_expiring, lease_warning_due};
use muster_store::{ExpiredLease, FeedPaging, Store, StoreError, StoreResult, TaskFilter};
use tokio::time::MissedTickBehavior;

use crate::{AppState, ClockState};

/// How often the clock guard reads the change feed.
pub const GUARD_INTERVAL: Duration = Duration::from_secs(1);

/// The longest wait before sampling the clock again for a stamp close to it.
const GUARD_RECHECK_LIMIT: Duration = Duration::from_millis(2);

/// The most change sets one page of the guard's read asks for. A clock in step finds only
/// the commits made while the read ran, a handful; a clock behind finds one at least.
const GUARD_PAGE: NonZeroU32 = NonZeroU32::new(100).expect("not zero");

/// The most pages one reading reads before it judges by what it has. Ten full pages are a
/// thousand commits made while the read ran, which the PC doesn't reach; a clock stepped
/// back past more commits than that is still behind, and its lag is reported as a lower
/// bound ([`GuardReading::lag_is_lower_bound`]).
const GUARD_PAGES: u32 = 10;

/// What one reading of the clock guard found ([`check_clock`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct GuardReading {
    /// The verdict ([`muster_core::check_clock`]) from the final clock sample after reading
    /// the feed.
    pub check: ClockCheck,
    /// The newest stamp at or after the clock that the read reached, if any.
    pub newest: Option<Versionstamp>,
    /// Whether the read stopped paging (at `GUARD_PAGES` pages) before the end of the feed, so
    /// `newest` is the newest it reached, not the newest there is, and the lag is at least
    /// what [`ClockCheck::Behind`] says, as `muster_store::ClockReading::lag_is_lower_bound`
    /// says of the store's own reading. One stamp at or after the clock is enough to be
    /// behind.
    pub lag_is_lower_bound: bool,
}

/// The reaper and the clock guard, beside the API from the start (see the module's
/// documentation). [`crate::serve_with_store`] drops it when the API stops: every `await` in
/// it is a timer tick or a store call, and dropping it there loses nothing, since each
/// pass starts again from the store's state. It never returns while the server runs.
///
/// # Errors
/// When `leases.reaper_interval` can't be a timer's period; [`crate::config::Config`] has
/// already refused one that isn't positive.
pub async fn run<S: Store + 'static>(state: AppState<S>) -> anyhow::Result<()> {
    let period = Duration::try_from(state.config().leases.reaper_interval)
        .context("the reaper interval isn't a positive duration")?;
    anyhow::ensure!(!period.is_zero(), "the reaper interval is zero");
    // No write until the guard's first reading says the clock is in step.
    state.vitals().set_clock(ClockState::BehindFeed);
    let mut guard = tokio::time::interval(GUARD_INTERVAL);
    guard.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut reaper = tokio::time::interval(period);
    reaper.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        // Both fire at once at the start: the guard's reading goes first, so the first pass
        // isn't held by the cautious start above.
        tokio::select! {
            biased;
            _ = guard.tick() => {
                if let Err(error) = check_clock(&state).await {
                    tracing::warn!(
                        error = %error,
                        clock = ?state.vitals().clock(),
                        "the clock guard couldn't read the change feed; keeping its last verdict"
                    );
                }
            }
            _ = reaper.tick() => log_pass(reap(&state).await),
        }
    }
}

/// One reading of the clock guard: is `musterd`'s clock past every stamp in the change
/// feed? It records the verdict in the vitals ([`Vitals::set_clock`](crate::Vitals::set_clock))
/// and logs each change of verdict.
///
/// It reads the change sets at or after the clock ([`Store::changes_since`] from
/// [`Versionstamp::at`]`(now)`) and samples the clock again. If the read reached the end
/// of the feed and the clock needs at most 2 ms to pass the newest stamp it found, the
/// guard waits that long and checks the clock again before recording its verdict. This
/// gives a clock in step time to pass a commit stamped in its own millisecond. Writes
/// still require a clock reading strictly past the stamp's millisecond.
///
/// It reads through the feed's store ([`AppState::feed_store`]), with paging of its own
/// ([`Store::changes_since_paged`]), as each reader of the feed does (GitHub #459). A read
/// cut short ([`muster_store::FeedPaging::cut_short`]) is not the feed's end: the guard reads
/// on past it as past a full page.
///
/// It reads at most `GUARD_PAGES` pages of `GUARD_PAGE` change sets; past them the lag is a lower bound
/// ([`GuardReading::lag_is_lower_bound`]), which the log line that shows the lag carries.
///
/// # Errors
/// The store's, when the read fails; the vitals keep their last verdict.
pub async fn check_clock<S: Store>(state: &AppState<S>) -> StoreResult<GuardReading> {
    let (now, reading) = read_clock(state, state.guard_paging()).await?;
    let GuardReading {
        check,
        newest,
        lag_is_lower_bound,
    } = reading;
    let verdict = match check {
        ClockCheck::Ahead => ClockState::InStep,
        // A verdict the core adds later is not one to write by.
        _ => ClockState::BehindFeed,
    };
    let before = state.vitals().clock();
    state.vitals().set_clock(verdict);
    match (before, check) {
        (ClockState::InStep, ClockCheck::Behind { by }) => tracing::error!(
            %by,
            lag_is_lower_bound,
            %now,
            stamp = ?newest,
            "the clock is behind the change feed; refusing writes until it passes it"
        ),
        (ClockState::BehindFeed, ClockCheck::Ahead) => {
            tracing::info!(%now, "the clock is ahead of the change feed; writes go ahead");
        }
        _ => {}
    }
    Ok(reading)
}

/// The read of [`check_clock`] with a paging of its own, and no verdict recorded: doctor's,
/// which runs beside the guard's and may run beside another of its own, so none clears
/// another's [`muster_store::FeedPaging::cut_short`] (GitHub #527).
pub(crate) async fn read_clock_apart<S: Store>(
    state: &AppState<S>,
) -> StoreResult<(Timestamp, GuardReading)> {
    read_clock(state, &FeedPaging::new()).await
}

/// The read of [`check_clock`], without recording its verdict, paged by `paging`.
pub(crate) async fn read_clock<S: Store>(
    state: &AppState<S>,
    paging: &FeedPaging,
) -> StoreResult<(Timestamp, GuardReading)> {
    let start = state.now();
    // An instant before the epoch is behind every stamp: read from the start of the feed.
    let mut since = Versionstamp::at(start).unwrap_or(Versionstamp::ZERO);
    let mut newest = None;
    // Whether the read reached the end of the feed; not when it stopped at the page cap.
    let mut complete = false;
    for _ in 0..GUARD_PAGES {
        let page = state
            .feed_store()
            .changes_since_paged(since, GUARD_PAGE, paging)
            .await?;
        // A read cut short ended before the feed did, as a full page does.
        let full =
            paging.cut_short() || u32::try_from(page.len()).is_ok_and(|n| n >= GUARD_PAGE.get());
        let Some(last) = page.iter().map(|set| set.versionstamp).max() else {
            complete = true;
            break;
        };
        newest = Some(newest.map_or(last, |n: Versionstamp| n.max(last)));
        match last.next() {
            Some(next) if full => since = next,
            _ => {
                complete = true;
                break;
            }
        }
    }
    let lag_is_lower_bound = newest.is_some() && !complete;
    let mut now = state.now();
    let mut check = muster_core::check_clock(now, newest);
    // A capped read may have left later stamps unseen. Only retry against a known newest stamp.
    if complete
        && newest.is_some()
        && let ClockCheck::Behind { by } = check
        && let Ok(wait) = Duration::try_from(by)
        && wait <= GUARD_RECHECK_LIMIT
    {
        tokio::time::sleep(wait).await;
        now = state.now();
        check = muster_core::check_clock(now, newest);
    }
    Ok((
        now,
        GuardReading {
            check,
            newest,
            lag_is_lower_bound,
        },
    ))
}

/// What one pass of the reaper did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub enum ReaperPass {
    /// Nothing was read or written: the clock is behind the change feed, or not yet
    /// checked.
    Held,
    /// The claims whose leases had run out at the pass's `now` were ended, in task id
    /// order; empty when none had.
    Expired(Vec<ExpiredLease>),
}

/// One pass of the reaper, at `musterd`'s clock now: ends every lease that ran out
/// ([`Store::expire_leases`], which decides each task with
/// [`muster_core::decide_expiry`]: a lease ends at, not after, its `lease_until`, and one
/// renewed since the pass looked is kept). Held while the clock guard's verdict is
/// [`ClockState::BehindFeed`].
///
/// # Errors
/// The store's; the pass may have ended some leases before it failed, and the next pass
/// carries on from there.
pub async fn reap<S: Store>(state: &AppState<S>) -> StoreResult<ReaperPass> {
    if state.vitals().clock() == ClockState::BehindFeed {
        return Ok(ReaperPass::Held);
    }
    let now = state.now();
    let expired = state.store().expire_leases(now).await?;
    warn_leases(state, now).await?;
    state.metrics().reaper_succeeded(state.now());
    Ok(ReaperPass::Expired(expired))
}

/// The `lease_expiring` scan: a notice to each holder whose live lease has less than
/// `[leases] warn_before` left at `now`, handed to the notifier's write, which writes each
/// lease end's warning once. Returns how many it handed over.
///
/// # Errors
/// The store's.
pub async fn warn_leases<S: Store>(state: &AppState<S>, now: Timestamp) -> StoreResult<usize> {
    let held = state
        .store()
        .tasks(&TaskFilter {
            statuses: BTreeSet::from([Status::InProgress]),
            ..TaskFilter::default()
        })
        .await?;
    let warn_before = state.config().leases.warn_before();
    let notices: Vec<_> = held
        .iter()
        .filter_map(|task| {
            let claim = task.claim()?;
            lease_warning_due(claim, warn_before, now).then(|| lease_expiring(&task.id, claim, now))
        })
        .collect();
    let count = notices.len();
    state.notices().submit(notices);
    Ok(count)
}

/// Logs a pass: each ended claim at `info`, a failure at `warn` when the next pass may
/// cure it and at `error` when it is a bug.
fn log_pass(pass: StoreResult<ReaperPass>) {
    match pass {
        Ok(ReaperPass::Held) => {
            tracing::debug!("the reaper's pass is held: the clock is behind the change feed");
        }
        Ok(ReaperPass::Expired(expired)) => {
            for lease in expired {
                tracing::info!(task = %lease.task, holder = %lease.holder, "lease expired");
            }
        }
        Err(error @ (StoreError::Busy | StoreError::Unavailable(_))) => {
            tracing::warn!(error = %error, "the reaper's pass failed; the next one tries again");
        }
        Err(error) => tracing::error!(error = %error, "the reaper's pass failed"),
    }
}

#[cfg(test)]
mod tests;
