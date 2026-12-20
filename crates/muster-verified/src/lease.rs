//! Verified lease decisions, mirroring `muster_core::lease`.

use vstd::prelude::*;

#[cfg(verus_only)]
use crate::readiness::spec_assess;
use crate::readiness::{NotReady, Readiness, ReadinessFacts, assess};
#[cfg(verus_only)]
use crate::types::spec_transition;
use crate::types::{
    Action, AgentId, Claim, ClaimEnd, ClaimMode, ClaimToken, DurationMs, LastClaim, Outcome,
    RuleViolation, Status, TaskSnapshot, TimestampMs, transition,
};

verus! {

/// How long a lease lasts when renewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeasePolicy {
    /// A lease's length when the claimer or renewer doesn't ask for another.
    pub lease: DurationMs,
}

/// Why a holder lost its task: the CLI's exit code 4, "lease lost".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseLost {
    /// Another agent holds the task now.
    HeldByAnother,
    /// The task was claimed since, or the token matches no claim while a last claim exists.
    ClaimedSince,
    /// The token matches no claim of this task, which has never had one end.
    UnknownToken,
    /// The claim was released (by its holder, a close, a block, or `--force`).
    Released,
    /// The lease ran out and the task can't be claimed any more.
    NoLongerClaimable {
        /// Why the task can't be claimed.
        why: NotReady,
    },
}

/// Where the presenter of a claim token stands on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Holding {
    /// The token is the live claim's (live, or expired-unreaped while still claimable).
    Current,
    /// The token is the expired `last_claim`'s, epoch unchanged, and still claimable.
    Revivable,
    /// The presenter has lost the task.
    Lost(LeaseLost),
}

/// Spec helper: checks whether `readiness` allows keeping/reviving an expired claim.
pub open spec fn spec_claimable(readiness: Readiness, then: Holding) -> Holding {
    match readiness {
        Readiness::Ready(_) => then,
        Readiness::NotReady(why) => Holding::Lost(LeaseLost::NoLongerClaimable { why }),
    }
}

/// Spec version of `check_holder`.
pub open spec fn spec_check_holder(
    token: ClaimToken,
    task: TaskSnapshot,
    readiness: Readiness,
    now: TimestampMs,
) -> Holding {
    match (task.claim, task.last_claim) {
        (Some(c), _) => {
            if c.token != token {
                Holding::Lost(LeaseLost::HeldByAnother)
            } else if !c.spec_is_expired(now) {
                Holding::Current
            } else {
                spec_claimable(readiness, Holding::Current)
            }
        }
        (None, Some(last)) => {
            if last.token == token {
                match last.ended {
                    ClaimEnd::Released => Holding::Lost(LeaseLost::Released),
                    ClaimEnd::Expired => {
                        if last.epoch != task.claim_epoch {
                            Holding::Lost(LeaseLost::ClaimedSince)
                        } else {
                            spec_claimable(readiness, Holding::Revivable)
                        }
                    }
                }
            } else {
                Holding::Lost(LeaseLost::ClaimedSince)
            }
        }
        (None, None) => Holding::Lost(LeaseLost::UnknownToken),
    }
}

/// Decides where the presenter of `token` stands on `task` at `now`.
pub fn check_holder(
    token: ClaimToken,
    task: &TaskSnapshot,
    readiness: Readiness,
    now: TimestampMs,
) -> (out: Holding)
    ensures
        out == spec_check_holder(token, *task, readiness, now),
{
    match (task.claim, task.last_claim) {
        (Some(c), _) => {
            if c.token.0 != token.0 {
                Holding::Lost(LeaseLost::HeldByAnother)
            } else if !c.is_expired(now) {
                Holding::Current
            } else {
                match readiness {
                    Readiness::Ready(_) => Holding::Current,
                    Readiness::NotReady(why) => {
                        Holding::Lost(LeaseLost::NoLongerClaimable { why })
                    }
                }
            }
        }
        (None, Some(last)) => {
            if last.token.0 == token.0 {
                match last.ended {
                    ClaimEnd::Released => Holding::Lost(LeaseLost::Released),
                    ClaimEnd::Expired => {
                        if last.epoch.0 == task.claim_epoch.0 {
                            match readiness {
                                Readiness::Ready(_) => Holding::Revivable,
                                Readiness::NotReady(why) => {
                                    Holding::Lost(LeaseLost::NoLongerClaimable { why })
                                }
                            }
                        } else {
                            Holding::Lost(LeaseLost::ClaimedSince)
                        }
                    }
                }
            } else {
                Holding::Lost(LeaseLost::ClaimedSince)
            }
        }
        (None, None) => Holding::Lost(LeaseLost::UnknownToken),
    }
}

/// The outcome of a renewal request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum RenewDecision {
    /// The live claim is extended to `until`.
    Extend {
        /// The new end of the lease.
        until: TimestampMs,
    },
    /// An expired claim is restored, with `last_claim` cleared.
    Revive {
        /// The new end of the lease.
        until: TimestampMs,
        /// The task's `last_claim` afterwards (`None`).
        last_claim: Option<LastClaim>,
    },
    /// The holder has lost the task and must stop.
    Lost(LeaseLost),
}

/// Spec predicate: `now + lease` does not overflow `i64`.
pub open spec fn spec_add_in_bounds(now: TimestampMs, lease: DurationMs) -> bool {
    i64::MIN <= now.0 + lease.0 && now.0 + lease.0 <= i64::MAX
}

/// Spec version of `decide_renewal`.
pub open spec fn spec_decide_renewal(
    token: ClaimToken,
    task: TaskSnapshot,
    readiness: Readiness,
    now: TimestampMs,
    policy: LeasePolicy,
) -> RenewDecision
    recommends
        spec_add_in_bounds(now, policy.lease),
{
    let until = TimestampMs((now.0 + policy.lease.0) as i64);
    match spec_check_holder(token, task, readiness, now) {
        Holding::Current => RenewDecision::Extend {
            until: match task.claim {
                Some(c) => {
                    if c.lease_until.0 >= until.0 {
                        c.lease_until
                    } else {
                        until
                    }
                }
                None => until,
            },
        },
        Holding::Revivable => RenewDecision::Revive {
            until,
            last_claim: None,
        },
        Holding::Lost(why) => RenewDecision::Lost(why),
    }
}

/// Decides a renewal by the presenter of `token`.
///
/// A renewal never shortens a live lease, and only the holder with the current token
/// (or an expired, unreplaced `last_claim` token when claimable) can renew.
pub fn decide_renewal(
    token: ClaimToken,
    task: &TaskSnapshot,
    readiness: Readiness,
    now: TimestampMs,
    policy: &LeasePolicy,
) -> (out: RenewDecision)
    requires
        spec_add_in_bounds(now, policy.lease),
    ensures
        out == spec_decide_renewal(token, *task, readiness, now, *policy),
        // Property 2a: an extension never moves `lease_until` earlier and requires the holder's token.
        forall|u: TimestampMs|
            out == (RenewDecision::Extend { until: u }) ==> (
                exists|c: Claim|
                    task.claim == Some(c) && c.token == token && u.0 >= c.lease_until.0
                        && u.0 >= now.0 + policy.lease.0
            ),
        // Property 2b: a revive requires the matching expired last_claim token at the current epoch.
        forall|u: TimestampMs, lc: Option<LastClaim>|
            out == (RenewDecision::Revive { until: u, last_claim: lc }) ==> (
                task.claim.is_none() && lc.is_none() && u.0 == now.0 + policy.lease.0 && exists|
                    l: LastClaim,
                |
                    task.last_claim == Some(l) && l.token == token && l.ended == ClaimEnd::Expired
                        && l.epoch == task.claim_epoch
            ),
{
    let until = TimestampMs(now.0 + policy.lease.0);
    match check_holder(token, task, readiness, now) {
        Holding::Current => {
            let new_until = match task.claim {
                Some(c) => {
                    if c.lease_until.0 >= until.0 {
                        c.lease_until
                    } else {
                        until
                    }
                }
                None => until,
            };
            RenewDecision::Extend { until: new_until }
        }
        Holding::Revivable => RenewDecision::Revive {
            until,
            last_claim: None,
        },
        Holding::Lost(why) => RenewDecision::Lost(why),
    }
}

/// What a caller presents to act on a task that may be claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Credential {
    /// Nothing: allowed only on a task nobody holds.
    NoToken,
    /// A claim token: the holder's, or one it held before.
    Token(ClaimToken),
    /// `--force`: blocks or closes without a claim token.
    Force,
}

/// The actions a claim token, or `--force`, matters for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolderAction {
    /// Extend or revive the lease.
    Renew,
    /// Give the task back.
    Release,
    /// Finish the task.
    Close(Outcome),
    /// Wait on something Muster can't see.
    Block,
}

impl HolderAction {
    /// Spec conversion to `Action`.
    pub open spec fn spec_into_action(self) -> Action {
        match self {
            Self::Renew => Action::Renew,
            Self::Release => Action::Release,
            Self::Close(o) => Action::Close(o),
            Self::Block => Action::Block,
        }
    }

    /// Converts this holder action into its corresponding lifecycle [`Action`].
    pub const fn into_action(self) -> (out: Action)
        ensures
            out == self.spec_into_action(),
    {
        match self {
            Self::Renew => Action::Renew,
            Self::Release => Action::Release,
            Self::Close(o) => Action::Close(o),
            Self::Block => Action::Block,
        }
    }
}

/// What the store writes for a [`HolderAction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum HolderDecision {
    /// Apply the action to the task as it is; it moves to `to`.
    Apply {
        /// The new status.
        to: Status,
        /// The task's `last_claim` afterwards.
        last_claim: Option<LastClaim>,
    },
    /// Restore the expired last claim, then apply the action, in one transaction.
    Revive {
        /// The new status.
        to: Status,
        /// The task's `last_claim` afterwards.
        last_claim: Option<LastClaim>,
    },
    /// End `holder`'s claim without its token and apply the action.
    Force {
        /// The new status.
        to: Status,
        /// The agent whose claim ends.
        holder: AgentId,
        /// The holder's claim, as released.
        last_claim: LastClaim,
    },
    /// The holder releases a claim the reaper already ended.
    ReleaseExpired {
        /// The task's `last_claim` afterwards.
        last_claim: LastClaim,
    },
}

/// Spec version of `last_claim_after`.
pub open spec fn spec_last_claim_after(
    claim: Option<Claim>,
    last: Option<LastClaim>,
    to: Status,
) -> Option<LastClaim> {
    if to.spec_holds_claim() {
        last
    } else {
        match claim {
            Some(c) => Some(LastClaim::spec_of(c, ClaimEnd::Released)),
            None => match last {
                Some(l) => Some(LastClaim {
                    ended: ClaimEnd::Released,
                    ..l
                }),
                None => None,
            },
        }
    }
}

fn last_claim_after(
    claim: Option<Claim>,
    last: Option<LastClaim>,
    to: Status,
) -> (out: Option<LastClaim>)
    ensures
        out == spec_last_claim_after(claim, last, to),
{
    if to.holds_claim() {
        return last;
    }
    #[expect(
        clippy::manual_map,
        reason = "Verus verifies explicit match directly without closure specs for Option::map"
    )]
    match claim {
        Some(c) => Some(LastClaim::of(&c, ClaimEnd::Released)),
        None => match last {
            Some(l) => Some(LastClaim {
                ended: ClaimEnd::Released,
                ..l
            }),
            None => None,
        },
    }
}

/// Why a [`HolderAction`] is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolderRefusal {
    /// The caller's lease is gone (exit 4).
    LeaseLost(LeaseLost),
    /// Another agent holds the task, and the caller presented neither its token nor `--force`.
    HeldBy {
        /// The holder.
        holder: AgentId,
    },
    /// Renewing and releasing always need a token.
    TokenRequired {
        /// The action.
        action: Action,
    },
    /// `--force` blocks or closes; it never renews or releases.
    ForceNotAllowed {
        /// The action.
        action: Action,
    },
    /// The lifecycle doesn't allow the action.
    Rule(RuleViolation),
}

/// Spec version of `decide_holder_action`.
pub open spec fn spec_decide_holder_action(
    action: HolderAction,
    credential: Credential,
    task: TaskSnapshot,
    readiness: Readiness,
    now: TimestampMs,
) -> Result<HolderDecision, HolderRefusal> {
    let act = action.spec_into_action();
    let claimed = spec_transition(Status::InProgress, act);
    let release_readiness = match action {
        HolderAction::Release => Readiness::Ready(ClaimMode::Fresh),
        _ => readiness,
    };
    let unclaimed = spec_transition(task.status, act);
    match credential {
        Credential::Force => match action {
            HolderAction::Renew | HolderAction::Release => {
                Err(HolderRefusal::ForceNotAllowed { action: act })
            }
            HolderAction::Close(_) | HolderAction::Block => match task.claim {
                Some(c) => match claimed {
                    Ok(to) => Ok(HolderDecision::Force {
                        to,
                        holder: c.agent,
                        last_claim: LastClaim::spec_of(c, ClaimEnd::Released),
                    }),
                    Err(v) => Err(HolderRefusal::Rule(v)),
                },
                None => {
                    let eff = match unclaimed {
                        Err(RuleViolation::DoneNeedsClaim) => Ok(Status::Closed),
                        other => other,
                    };
                    match eff {
                        Ok(to) => Ok(HolderDecision::Apply {
                            to,
                            last_claim: spec_last_claim_after(None, task.last_claim, to),
                        }),
                        Err(v) => Err(HolderRefusal::Rule(v)),
                    }
                }
            },
        },
        Credential::NoToken => match action {
            HolderAction::Renew | HolderAction::Release => {
                Err(HolderRefusal::TokenRequired { action: act })
            }
            HolderAction::Close(_) | HolderAction::Block => match task.claim {
                Some(c) => Err(HolderRefusal::HeldBy { holder: c.agent }),
                None => match unclaimed {
                    Ok(to) => Ok(HolderDecision::Apply {
                        to,
                        last_claim: spec_last_claim_after(None, task.last_claim, to),
                    }),
                    Err(v) => Err(HolderRefusal::Rule(v)),
                },
            },
        },
        Credential::Token(token) => match spec_check_holder(token, task, release_readiness, now) {
            Holding::Current => match claimed {
                Ok(to) => Ok(HolderDecision::Apply {
                    to,
                    last_claim: spec_last_claim_after(task.claim, task.last_claim, to),
                }),
                Err(v) => Err(HolderRefusal::Rule(v)),
            },
            Holding::Revivable => match action {
                HolderAction::Release => match task.last_claim {
                    Some(l) => Ok(HolderDecision::ReleaseExpired {
                        last_claim: LastClaim {
                            ended: ClaimEnd::Released,
                            ..l
                        },
                    }),
                    None => Err(HolderRefusal::LeaseLost(LeaseLost::UnknownToken)),
                },
                HolderAction::Renew | HolderAction::Close(_) | HolderAction::Block => match claimed
                {
                    Ok(to) => {
                        let lc = match task.last_claim {
                            Some(l) if !to.spec_holds_claim() => Some(LastClaim {
                                ended: ClaimEnd::Released,
                                ..l
                            }),
                            _ => None,
                        };
                        Ok(HolderDecision::Revive { to, last_claim: lc })
                    }
                    Err(v) => Err(HolderRefusal::Rule(v)),
                },
            },
            Holding::Lost(why) => Err(HolderRefusal::LeaseLost(why)),
        },
    }
}

/// Decides an action that may need a claim token, on `task` as stored at `now`.
///
/// # Errors
/// Returns the [`HolderRefusal`] explaining why the action is refused.
pub fn decide_holder_action(
    action: HolderAction,
    credential: Credential,
    task: &TaskSnapshot,
    readiness: Readiness,
    now: TimestampMs,
) -> (out: Result<HolderDecision, HolderRefusal>)
    ensures
        out == spec_decide_holder_action(action, credential, *task, readiness, now),
{
    let act = action.into_action();
    let release_readiness = match action {
        HolderAction::Release => Readiness::Ready(ClaimMode::Fresh),
        HolderAction::Renew | HolderAction::Close(_) | HolderAction::Block => readiness,
    };
    match credential {
        Credential::Force => match action {
            HolderAction::Renew | HolderAction::Release => {
                Err(HolderRefusal::ForceNotAllowed { action: act })
            }
            HolderAction::Close(_) | HolderAction::Block => {
                if let Some(c) = task.claim {
                    match transition(Status::InProgress, act) {
                        Ok(to) => Ok(HolderDecision::Force {
                            to,
                            holder: c.agent,
                            last_claim: LastClaim::of(&c, ClaimEnd::Released),
                        }),
                        Err(v) => Err(HolderRefusal::Rule(v)),
                    }
                } else {
                    let eff = match transition(task.status, act) {
                        Err(RuleViolation::DoneNeedsClaim) => Ok(Status::Closed),
                        other => other,
                    };
                    match eff {
                        Ok(to) => Ok(HolderDecision::Apply {
                            to,
                            last_claim: last_claim_after(None, task.last_claim, to),
                        }),
                        Err(v) => Err(HolderRefusal::Rule(v)),
                    }
                }
            }
        },
        Credential::NoToken => match action {
            HolderAction::Renew | HolderAction::Release => {
                Err(HolderRefusal::TokenRequired { action: act })
            }
            HolderAction::Close(_) | HolderAction::Block => match task.claim {
                Some(c) => Err(HolderRefusal::HeldBy { holder: c.agent }),
                None => match transition(task.status, act) {
                    Ok(to) => Ok(HolderDecision::Apply {
                        to,
                        last_claim: last_claim_after(None, task.last_claim, to),
                    }),
                    Err(v) => Err(HolderRefusal::Rule(v)),
                },
            },
        },
        Credential::Token(token) => match check_holder(token, task, release_readiness, now) {
            Holding::Current => match transition(Status::InProgress, act) {
                Ok(to) => Ok(HolderDecision::Apply {
                    to,
                    last_claim: last_claim_after(task.claim, task.last_claim, to),
                }),
                Err(v) => Err(HolderRefusal::Rule(v)),
            },
            Holding::Revivable => match action {
                HolderAction::Release => match task.last_claim {
                    Some(l) => Ok(HolderDecision::ReleaseExpired {
                        last_claim: LastClaim {
                            ended: ClaimEnd::Released,
                            ..l
                        },
                    }),
                    None => Err(HolderRefusal::LeaseLost(LeaseLost::UnknownToken)),
                },
                HolderAction::Renew | HolderAction::Close(_) | HolderAction::Block => {
                    match transition(Status::InProgress, act) {
                        Ok(to) => {
                            let lc = match task.last_claim {
                                Some(l) => {
                                    if to.holds_claim() {
                                        None
                                    } else {
                                        Some(LastClaim {
                                            ended: ClaimEnd::Released,
                                            ..l
                                        })
                                    }
                                }
                                None => None,
                            };
                            Ok(HolderDecision::Revive { to, last_claim: lc })
                        }
                        Err(v) => Err(HolderRefusal::Rule(v)),
                    }
                }
            },
            Holding::Lost(why) => Err(HolderRefusal::LeaseLost(why)),
        },
    }
}

/// How a claim request is answered (`docs/concurrency.md`, claim steps 1 and 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ClaimDecision {
    /// Take the task, in this mode: a new token, the epoch incremented.
    Take {
        /// Fresh, or a takeover of an expired lease.
        mode: ClaimMode,
        /// The task's `last_claim` afterwards.
        last_claim: Option<LastClaim>,
    },
    /// The claimant already holds the task: its claim is renewed and existing token returned.
    AlreadyYours,
    /// The task can't be claimed now.
    Refuse(NotReady),
}

/// Spec version of `decide_claim`.
pub open spec fn spec_decide_claim(
    claimant: AgentId,
    facts: ReadinessFacts<'_>,
    last_claim: Option<LastClaim>,
) -> ClaimDecision {
    let readiness = spec_assess(facts);
    match facts.claim {
        Some(c) if c.agent == claimant => {
            if !c.spec_is_expired(facts.now) {
                ClaimDecision::AlreadyYours
            } else {
                match readiness {
                    Readiness::Ready(_) => ClaimDecision::AlreadyYours,
                    Readiness::NotReady(why) => ClaimDecision::Refuse(why),
                }
            }
        }
        _ => match readiness {
            Readiness::Ready(mode) => ClaimDecision::Take {
                mode,
                last_claim: match (mode, facts.claim) {
                    (ClaimMode::TakeOverExpired, Some(c)) => {
                        Some(LastClaim::spec_of(c, ClaimEnd::Expired))
                    }
                    _ => last_claim,
                },
            },
            Readiness::NotReady(why) => ClaimDecision::Refuse(why),
        },
    }
}

/// Decides a claim by `claimant` of the task described by `facts`.
pub fn decide_claim(
    claimant: AgentId,
    facts: &ReadinessFacts<'_>,
    last_claim: Option<LastClaim>,
) -> (out: ClaimDecision)
    ensures
        out == spec_decide_claim(claimant, *facts, last_claim),
        // Property 1: on well-formed facts, a claim is never granted while another agent's lease is live.
        forall|c: Claim|
            facts.well_formed() && facts.claim == Some(c) && c.agent != claimant
                && !c.spec_is_expired(facts.now) ==> (
                out == ClaimDecision::Refuse(NotReady::Claimed { lease_until: c.lease_until })
            ),
{
    let readiness = assess(facts);
    match facts.claim {
        Some(c) if c.agent.0 == claimant.0 => {
            if !c.is_expired(facts.now) {
                return ClaimDecision::AlreadyYours;
            }
            return match readiness {
                Readiness::Ready(_) => ClaimDecision::AlreadyYours,
                Readiness::NotReady(why) => ClaimDecision::Refuse(why),
            };
        }
        _ => {}
    }
    match readiness {
        Readiness::Ready(mode) => {
            let next_last = match (mode, facts.claim) {
                (ClaimMode::TakeOverExpired, Some(c)) => Some(LastClaim::of(&c, ClaimEnd::Expired)),
                _ => last_claim,
            };
            ClaimDecision::Take {
                mode,
                last_claim: next_last,
            }
        }
        Readiness::NotReady(why) => ClaimDecision::Refuse(why),
    }
}

/// What the reaper (or `musterd admin expire-all`) does with a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ExpiryDecision {
    /// End the claim: the task moves to `to`, an `expired` event names `holder`, and
    /// `last_claim` records the claim as expired.
    Expire {
        /// The new status (`Open`).
        to: Status,
        /// The agent whose claim ends.
        holder: AgentId,
        /// The claim, as expired, so its holder can revive it if nobody claims the task first.
        last_claim: LastClaim,
    },
    /// Nothing to end, and nothing is written.
    Keep,
}

/// Spec version of `decide_expiry`.
pub open spec fn spec_decide_expiry(task: TaskSnapshot, now: TimestampMs) -> ExpiryDecision {
    match (task.claim, spec_transition(task.status, Action::Expire)) {
        (Some(c), Ok(to)) if c.spec_is_expired(now) => ExpiryDecision::Expire {
            to,
            holder: c.agent,
            last_claim: LastClaim::spec_of(c, ClaimEnd::Expired),
        },
        _ => ExpiryDecision::Keep,
    }
}

/// Decides whether the reaper ends `task`'s claim at `now`. A lease ends at, not after, `lease_until`.
pub fn decide_expiry(task: &TaskSnapshot, now: TimestampMs) -> (out: ExpiryDecision)
    ensures
        out == spec_decide_expiry(*task, now),
        // Property 4a: expiry fires if and only if the task is in_progress with a claim whose lease has passed.
        (exists|to: Status, holder: AgentId, lc: LastClaim|
            out == (ExpiryDecision::Expire { to, holder, last_claim: lc })) <==> (
            task.status == Status::InProgress && exists|c: Claim|
                task.claim == Some(c) && c.spec_is_expired(now)
        ),
{
    match (task.claim, transition(task.status, Action::Expire)) {
        (Some(c), Ok(to)) => {
            if c.is_expired(now) {
                ExpiryDecision::Expire {
                    to,
                    holder: c.agent,
                    last_claim: LastClaim::of(&c, ClaimEnd::Expired),
                }
            } else {
                ExpiryDecision::Keep
            }
        }
        _ => ExpiryDecision::Keep,
    }
}

/// Spec version of `decide_expire_all`.
pub open spec fn spec_decide_expire_all(task: TaskSnapshot) -> ExpiryDecision {
    match (task.claim, spec_transition(task.status, Action::Expire)) {
        (Some(c), Ok(to)) => ExpiryDecision::Expire {
            to,
            holder: c.agent,
            last_claim: LastClaim::spec_of(c, ClaimEnd::Expired),
        },
        _ => ExpiryDecision::Keep,
    }
}

/// Decides how `musterd admin expire-all` ends `task`'s claim: any held claim ends as expired.
pub fn decide_expire_all(task: &TaskSnapshot) -> (out: ExpiryDecision)
    ensures
        out == spec_decide_expire_all(*task),
{
    match (task.claim, transition(task.status, Action::Expire)) {
        (Some(c), Ok(to)) => ExpiryDecision::Expire {
            to,
            holder: c.agent,
            last_claim: LastClaim::of(&c, ClaimEnd::Expired),
        },
        _ => ExpiryDecision::Keep,
    }
}

} // verus!
