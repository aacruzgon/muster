//! The health timer (docs/operations.md, "The health timer"): task O3.
//!
//! Every [`EVERY`] it reads the gauges that need a read (the unread inboxes, the memory and
//! the backups' ages), so a scrape of `/metrics` makes no store read; runs the server's
//! doctor checks, the ones `GET /v1/doctor` answers; and turns each
//! change of a check's level, recovery included, into a `health` notice to every agent whose
//! subscription names `health`, one per agent (docs/notices.md, "Health notices"). The
//! notices go through the notifier's write, so they are pushed like any other.
//!
//! A level counts once [`HELD`] passes in a row have found it, so a check judged at one
//! instant, such as a database read that just missed its 500 ms, can't send a notice a
//! minute. The level last told of each check lives in memory, and every check starts at
//! `ok`: after a start, the second pass tells of each check that both found at one other
//! level. A check a pass doesn't run keeps its level.
//!
//! A change that can't be written, because the database is what failed, is kept in memory,
//! up to [`MOST_UNSENT`] of them, and written by a later pass. The store writes a notice
//! once per recipient and source, so a retry of a write that did commit adds nothing. A
//! restart loses what is still kept.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use jiff::Timestamp;
use muster_api::{CheckLevel, CheckResult};
use muster_core::{HealthChange, HealthLevel, NewNotice, NoticeKind, subscribers};
use muster_store::Store;
use tokio::time::MissedTickBehavior;

use crate::metrics::Gauges;
use crate::{AppState, doctor};

/// How often the checks run.
pub const EVERY: Duration = Duration::from_secs(60);

/// The passes in a row that must find a check at a new level before the change is told.
const HELD: u32 = 2;

/// The most changes kept while they can't be written; the oldest go first.
const MOST_UNSENT: usize = 200;

/// The health timer, beside the notifier: the first pass at once, then one every [`EVERY`].
///
/// # Errors
/// None: a pass that can't read or write logs it, and the next tries again.
pub async fn run<S: Store + 'static>(state: AppState<S>) -> anyhow::Result<()> {
    let mut watch = Watch::default();
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        watch.pass(&state).await;
    }
}

/// What the timer remembers between passes.
#[derive(Debug, Default)]
struct Watch {
    /// Each check's levels, by its wire name; one never seen is `ok`.
    levels: BTreeMap<String, Levels>,
    /// The changes not yet written, oldest first, each with the instant of its pass.
    unsent: VecDeque<(HealthChange, Timestamp)>,
}

/// One check's level as its subscribers know it, and what the passes since have found.
#[derive(Debug, Clone, Copy)]
struct Levels {
    /// The level last told; `ok` before any change.
    told: HealthLevel,
    /// Another level, and how many passes in a row have found it.
    found: Option<(HealthLevel, u32)>,
}

impl Default for Levels {
    fn default() -> Self {
        Self {
            told: HealthLevel::Ok,
            found: None,
        }
    }
}

impl Levels {
    /// Records the level a pass found, and answers the level left when this pass makes it
    /// the check's level.
    fn find(&mut self, level: HealthLevel) -> Option<HealthLevel> {
        if level == self.told {
            self.found = None;
            return None;
        }
        let passes = match self.found {
            Some((found, passes)) if found == level => passes + 1,
            _ => 1,
        };
        if passes < HELD {
            self.found = Some((level, passes));
            return None;
        }
        self.found = None;
        Some(core::mem::replace(&mut self.told, level))
    }
}

impl Watch {
    async fn pass<S: Store + 'static>(&mut self, state: &AppState<S>) {
        // Read once, for the gauge and for `unread_inboxes`.
        let unread = doctor::read_unread(state).await;
        refresh_gauges(state, &unread).await;
        let at = state.now();
        let checks = doctor::checks(state, core::future::ready(unread)).await;
        self.observe(&checks, at);
        self.send(state).await;
    }

    /// Records the levels a pass found at `at`, and keeps each change that now holds, to be
    /// sent.
    fn observe(&mut self, checks: &[CheckResult], at: Timestamp) {
        for result in checks {
            let Some(check) = wire_name(result) else {
                continue;
            };
            let level = match result.level {
                CheckLevel::Ok => HealthLevel::Ok,
                CheckLevel::Warn => HealthLevel::Warn,
                CheckLevel::Fail => HealthLevel::Fail,
            };
            let Some(was) = self.levels.entry(check.clone()).or_default().find(level) else {
                continue;
            };
            if self.unsent.len() == MOST_UNSENT {
                self.unsent.pop_front();
            }
            let change = HealthChange {
                check,
                level,
                was,
                detail: result.detail.clone(),
            };
            self.unsent.push_back((change, at));
        }
    }

    /// Writes a notice of each unsent change to each agent that asks to hear of health.
    async fn send<S: Store>(&mut self, state: &AppState<S>) {
        if self.unsent.is_empty() {
            return;
        }
        let now = state.now();
        let subscriptions = match state.store().subscriptions(now).await {
            Ok(subscriptions) => subscriptions,
            Err(error) => {
                tracing::warn!(%error, "can't read who hears of health; the next pass tries again");
                return;
            }
        };
        let agents = subscribers(&subscriptions, None, NoticeKind::Health, now);
        let notices: Vec<NewNotice> = self
            .unsent
            .iter()
            .flat_map(|(change, at)| {
                agents.iter().map(move |agent| NewNotice {
                    agent: agent.clone(),
                    kind: NoticeKind::Health,
                    task: None,
                    event: None,
                    source: format!("{}@{at}", change.check),
                    created_at: *at,
                    health: Some(change.clone()),
                })
            })
            .collect();
        // With no one to tell, the change is over: `health_watch` warns of that.
        if notices.is_empty() || state.notices().write(notices).await {
            self.unsent.clear();
        }
    }
}

/// The check's name as the API spells it, such as `notifier_lag`.
fn wire_name(result: &CheckResult) -> Option<String> {
    match serde_json::to_value(&result.check) {
        Ok(serde_json::Value::String(name)) => Some(name),
        _ => None,
    }
}

/// Sets the gauges that need a read, from the pass's read of the unread inboxes and its own
/// of the rest. One that can't be read isn't exported until a pass reads it, rather than
/// shown as it last was.
async fn refresh_gauges<S>(state: &AppState<S>, unread: &doctor::Unread) {
    let (memory, backups) = tokio::join!(
        doctor::host::memory(state.config()),
        doctor::host::backups(state.config()),
    );
    let unread = match unread {
        Ok(Ok(unread)) => unread.clone().unwrap_or_default(),
        Ok(Err(error)) => {
            tracing::warn!(%error, "can't count the unread inboxes");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!("can't count the unread inboxes: no answer in time");
            Vec::new()
        }
    };
    state.metrics().set_gauges(Gauges {
        unread,
        memory,
        backups: backups.ok(),
    });
}

#[cfg(test)]
mod tests;
