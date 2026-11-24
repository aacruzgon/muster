//! Leases and renewal (docs/concurrency.md "Leases", ADR 0003).

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::ids::{ClaimEpoch, ClaimToken};
use crate::readiness::{NotReady, Readiness};
use crate::task::{Claim, LastClaim};

/// How long leases last and how often they are renewed and reaped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeasePolicy {
    /// A lease's length when the claimer doesn't ask for another.
    pub lease: SignedDuration,
    /// How often `rex-agent` renews while a worker runs.
    pub renew_every: SignedDuration,
    /// How often the reaper releases expired leases.
    pub reaper_interval: SignedDuration,
}

impl Default for LeasePolicy {
    fn default() -> Self {
        Self {
            lease: SignedDuration::from_mins(15),
            renew_every: SignedDuration::from_mins(5),
            reaper_interval: SignedDuration::from_secs(30),
        }
    }
}

/// Why a renewal failed: the CLI's exit code 4, "lease lost".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "because")]
#[non_exhaustive]
pub enum LeaseLost {
    /// Another agent holds the task now.
    HeldByAnother,
    /// The task was claimed since, by anyone, even if released again: the epoch moved.
    ClaimedSince,
    /// The token matches no claim of this task.
    UnknownToken,
    /// The lease ran out and the task can't be claimed any more (closed, blocked,
    /// deferred, or a blocker reopened). A struct variant, so `why` keeps its own
    /// `because` tag instead of repeating this one's.
    NoLongerClaimable {
        /// Why the task can't be claimed.
        why: NotReady,
    },
}

/// The outcome of a renewal request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision")]
#[must_use]
pub enum RenewDecision {
    /// The live claim is extended to `until`.
    Extend {
        /// The new end of the lease.
        until: Timestamp,
    },
    /// A released or reaped claim is restored, with the same token and epoch.
    Revive {
        /// The new end of the lease.
        until: Timestamp,
    },
    /// The holder has lost the task and must stop.
    Lost(LeaseLost),
}

/// Decides a renewal by the holder of `token`.
///
/// `epoch` is the task's current claim epoch and `readiness` its readiness now,
/// assessed as if unclaimed is irrelevant: pass [`crate::assess`]'s answer for the
/// task as stored.
pub fn decide_renewal(
    token: &ClaimToken,
    claim: Option<&Claim>,
    last_claim: Option<&LastClaim>,
    epoch: ClaimEpoch,
    readiness: Readiness,
    now: Timestamp,
    policy: &LeasePolicy,
) -> RenewDecision {
    let until = now + policy.lease;
    match (claim, last_claim) {
        (Some(c), _) if c.token != *token => RenewDecision::Lost(LeaseLost::HeldByAnother),
        (Some(c), _) if !c.is_expired(now) => RenewDecision::Extend { until },
        // Expired but not yet reaped: renewable while the task could still be claimed.
        (Some(_), _) => match readiness {
            Readiness::Ready(_) => RenewDecision::Extend { until },
            Readiness::NotReady(why) => RenewDecision::Lost(LeaseLost::NoLongerClaimable { why }),
        },
        (None, Some(last)) if last.token == *token => {
            if last.epoch == epoch {
                match readiness {
                    Readiness::Ready(_) => RenewDecision::Revive { until },
                    Readiness::NotReady(why) => {
                        RenewDecision::Lost(LeaseLost::NoLongerClaimable { why })
                    }
                }
            } else {
                RenewDecision::Lost(LeaseLost::ClaimedSince)
            }
        }
        // `last_claim` only keeps the most recent claim: an older holder's token
        // matching nothing means someone claimed the task after it.
        (None, Some(_)) => RenewDecision::Lost(LeaseLost::ClaimedSince),
        (None, None) => RenewDecision::Lost(LeaseLost::UnknownToken),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::ClaimMode;

    fn t(s: &str) -> Timestamp {
        s.parse().unwrap()
    }
    fn tok(c: char) -> ClaimToken {
        ClaimToken::from_hex(c.to_string().repeat(64)).unwrap()
    }
    fn epoch(n: u32) -> ClaimEpoch {
        (0..n).fold(ClaimEpoch::NEVER, |e, _| e.next().unwrap())
    }
    fn claim(token: char, e: u32, until: &str) -> Claim {
        Claim {
            agent: "mac:a".parse().unwrap(),
            token: tok(token),
            epoch: epoch(e),
            claimed_at: t("2026-11-24T00:00:00Z"),
            lease_until: t(until),
        }
    }
    const READY: Readiness = Readiness::Ready(ClaimMode::Fresh);

    #[test]
    fn a_live_lease_is_extended_by_its_holder_only() {
        let p = LeasePolicy::default();
        let now = t("2026-11-24T00:10:00Z");
        let c = claim('a', 1, "2026-11-24T00:15:00Z");
        assert_eq!(
            decide_renewal(&tok('a'), Some(&c), None, epoch(1), READY, now, &p),
            RenewDecision::Extend {
                until: now + p.lease
            }
        );
        assert_eq!(
            decide_renewal(&tok('b'), Some(&c), None, epoch(1), READY, now, &p),
            RenewDecision::Lost(LeaseLost::HeldByAnother)
        );
    }

    #[test]
    fn a_reaped_lease_revives_only_if_nobody_claimed_since() {
        let p = LeasePolicy::default();
        let now = t("2026-11-24T01:00:00Z");
        let last = LastClaim {
            agent: "mac:a".parse().unwrap(),
            token: tok('a'),
            epoch: epoch(1),
        };
        assert_eq!(
            decide_renewal(&tok('a'), None, Some(&last), epoch(1), READY, now, &p),
            RenewDecision::Revive {
                until: now + p.lease
            }
        );
        // B claimed (epoch 2) and released: last_claim is now B's, so A's token is unknown.
        let b_last = LastClaim {
            agent: "mac:b".parse().unwrap(),
            token: tok('b'),
            epoch: epoch(2),
        };
        assert_eq!(
            decide_renewal(&tok('a'), None, Some(&b_last), epoch(2), READY, now, &p),
            RenewDecision::Lost(LeaseLost::ClaimedSince)
        );
    }

    #[test]
    fn an_expired_lease_on_a_task_that_cant_be_claimed_is_lost() {
        let p = LeasePolicy::default();
        let now = t("2026-11-24T01:00:00Z");
        let c = claim('a', 1, "2026-11-24T00:15:00Z");
        let not_ready = Readiness::NotReady(NotReady::WaitingOnBlockers { open: 1 });
        assert_eq!(
            decide_renewal(&tok('a'), Some(&c), None, epoch(1), not_ready, now, &p),
            RenewDecision::Lost(LeaseLost::NoLongerClaimable {
                why: NotReady::WaitingOnBlockers { open: 1 }
            })
        );
    }

    #[test]
    fn lease_lost_round_trips_through_json() {
        let lost = LeaseLost::NoLongerClaimable {
            why: NotReady::WaitingOnBlockers { open: 1 },
        };
        let json = serde_json::to_string(&lost).unwrap();
        assert_eq!(
            json,
            r#"{"because":"no_longer_claimable","why":{"because":"waiting_on_blockers","open":1}}"#
        );
        assert_eq!(serde_json::from_str::<LeaseLost>(&json).unwrap(), lost);
        for lost in [LeaseLost::HeldByAnother, LeaseLost::ClaimedSince] {
            let json = serde_json::to_string(&lost).unwrap();
            assert_eq!(serde_json::from_str::<LeaseLost>(&json).unwrap(), lost);
        }
    }
}
