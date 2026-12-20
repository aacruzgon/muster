//! Ghost proof lemmas establishing the four lease safety properties and
//! multi-step state transition invariants. Compiled only under Verus (`cfg(verus_only)`).

use vstd::prelude::*;

use crate::lease::{
    ClaimDecision, Credential, ExpiryDecision, HolderAction, HolderDecision, HolderRefusal,
    Holding, LeaseLost, LeasePolicy, RenewDecision, spec_add_in_bounds, spec_check_holder,
    spec_decide_claim, spec_decide_expiry, spec_decide_holder_action, spec_decide_renewal,
};
use crate::readiness::{NotReady, Readiness, ReadinessFacts};
use crate::types::{
    AgentId, Claim, ClaimEnd, ClaimEpoch, ClaimToken, LastClaim, Status, TaskSnapshot, TimestampMs,
};

verus! {

/// Spec predicate: `token` is stale or wrong for `task` regardless of readiness or clock.
///
/// A token is valid only if it matches the live claim, or it matches an expired `last_claim`
/// whose epoch still equals `task.claim_epoch` when no claim is live. Every other token is
/// stale or wrong.
pub open spec fn token_is_stale_or_wrong(token: ClaimToken, task: TaskSnapshot) -> bool {
    match (task.claim, task.last_claim) {
        (Some(c), _) => c.token != token,
        (None, Some(l)) => !(l.token == token && l.ended == ClaimEnd::Expired
            && l.epoch == task.claim_epoch),
        (None, None) => true,
    }
}

/// Spec state transition: applies a renewal decision (`Extend` or `Revive`) to `task`.
pub open spec fn spec_apply_renewal(
    task: TaskSnapshot,
    decision: RenewDecision,
    now: TimestampMs,
) -> TaskSnapshot {
    match decision {
        RenewDecision::Extend { until } => match task.claim {
            Some(c) => TaskSnapshot {
                claim: Some(Claim { lease_until: until, ..c }),
                ..task
            },
            None => task,
        },
        RenewDecision::Revive { until, last_claim } => match task.last_claim {
            Some(l) => TaskSnapshot {
                status: Status::InProgress,
                claim: Some(Claim {
                    agent: l.agent,
                    token: l.token,
                    epoch: l.epoch,
                    claimed_at: now,
                    lease_until: until,
                }),
                last_claim,
                claim_epoch: task.claim_epoch,
            },
            None => task,
        },
        RenewDecision::Lost(_) => task,
    }
}

/// Spec state transition: applies a `ClaimDecision::Take` to `task`, minting a new claim
/// with `new_token`, `new_epoch`, and `lease_until`.
pub open spec fn spec_apply_take(
    task: TaskSnapshot,
    claimant: AgentId,
    new_token: ClaimToken,
    new_epoch: ClaimEpoch,
    now: TimestampMs,
    lease_until: TimestampMs,
    next_last_claim: Option<LastClaim>,
) -> TaskSnapshot {
    TaskSnapshot {
        status: Status::InProgress,
        claim: Some(Claim {
            agent: claimant,
            token: new_token,
            epoch: new_epoch,
            claimed_at: now,
            lease_until,
        }),
        last_claim: next_last_claim,
        claim_epoch: new_epoch,
    }
}

/// Spec state transition: applies a non-renewing `HolderDecision` that ends a claim
/// (`Release`, `Close`, `Block`, `--force`, or `ReleaseExpired`).
pub open spec fn spec_apply_ending_holder_decision(
    task: TaskSnapshot,
    decision: HolderDecision,
) -> TaskSnapshot {
    match decision {
        HolderDecision::Apply { to, last_claim } | HolderDecision::Revive { to, last_claim } => {
            TaskSnapshot {
                status: to,
                claim: None,
                last_claim,
                claim_epoch: task.claim_epoch,
            }
        }
        HolderDecision::Force { to, last_claim, .. } => TaskSnapshot {
            status: to,
            claim: None,
            last_claim: Some(last_claim),
            claim_epoch: task.claim_epoch,
        },
        HolderDecision::ReleaseExpired { last_claim } => TaskSnapshot {
            status: task.status,
            claim: None,
            last_claim: Some(last_claim),
            claim_epoch: task.claim_epoch,
        },
    }
}

/// Spec state transition: `unblock` or `reopen`, moving an unheld task back to `Open`
/// while preserving `last_claim` and `claim_epoch`.
pub open spec fn spec_back_to_open(task: TaskSnapshot) -> TaskSnapshot {
    TaskSnapshot {
        status: Status::Open,
        claim: None,
        last_claim: task.last_claim,
        claim_epoch: task.claim_epoch,
    }
}

// ============================================================================
// Property 1: A claim is never granted while another agent's lease is live.
// ============================================================================

/// On any well-formed readiness snapshot, if another agent holds a live lease
/// (`now < lease_until`), `decide_claim` refuses the request with `NotReady::Claimed`.
pub proof fn lemma_claim_never_granted_while_another_lease_live(
    claimant: AgentId,
    facts: ReadinessFacts<'_>,
    last_claim: Option<LastClaim>,
    holder_claim: Claim,
)
    requires
        facts.well_formed(),
        facts.claim == Some(holder_claim),
        holder_claim.agent != claimant,
        !holder_claim.spec_is_expired(facts.now),
    ensures
        spec_decide_claim(claimant, facts, last_claim)
            == ClaimDecision::Refuse(NotReady::Claimed { lease_until: holder_claim.lease_until }),
{
}

/// Whenever `decide_claim` grants `Take`, either the task was `Open` (fresh claim) or it
/// was `InProgress` with an *expired* lease held by a different agent (takeover), in which
/// case `last_claim` records the replaced claim as `Expired`.
pub proof fn lemma_take_only_when_unheld_or_other_expired(
    claimant: AgentId,
    facts: ReadinessFacts<'_>,
    last_claim: Option<LastClaim>,
)
    requires
        facts.well_formed(),
    ensures
        match spec_decide_claim(claimant, facts, last_claim) {
            ClaimDecision::Take { mode, last_claim: next_last } => {
                match mode {
                    crate::types::ClaimMode::Fresh => {
                        facts.status == Status::Open && facts.claim.is_none()
                            && next_last == last_claim
                    }
                    crate::types::ClaimMode::TakeOverExpired => {
                        facts.status == Status::InProgress && exists|c: Claim|
                            facts.claim == Some(c) && c.agent != claimant
                                && c.spec_is_expired(facts.now)
                                && next_last == Some(LastClaim::spec_of(c, ClaimEnd::Expired))
                    }
                }
            }
            _ => true,
        },
{
}

// ============================================================================
// Property 2: A renewal never moves `lease_until` earlier, and only the holder
// with the current token renews.
// ============================================================================

/// Extending a live claim never moves `lease_until` earlier (even if `policy.lease` is short)
/// and requires the current holder's token; reviving requires the matching expired
/// `last_claim` token at the current epoch while the task is claimable.
pub proof fn lemma_renewal_monotonic_and_holder_only(
    token: ClaimToken,
    task: TaskSnapshot,
    readiness: Readiness,
    now: TimestampMs,
    policy: LeasePolicy,
)
    requires
        spec_add_in_bounds(now, policy.lease),
    ensures
        match spec_decide_renewal(token, task, readiness, now, policy) {
            RenewDecision::Extend { until } => {
                exists|c: Claim|
                    task.claim == Some(c) && c.token == token
                        && until.0 >= c.lease_until.0
                        && until.0 >= now.0 + policy.lease.0
            }
            RenewDecision::Revive { until, last_claim } => {
                task.claim.is_none() && last_claim.is_none()
                    && until.0 == now.0 + policy.lease.0
                    && match readiness {
                        Readiness::Ready(_) => true,
                        Readiness::NotReady(_) => false,
                    }
                    && exists|l: LastClaim|
                        task.last_claim == Some(l) && l.token == token
                            && l.ended == ClaimEnd::Expired && l.epoch == task.claim_epoch
            }
            RenewDecision::Lost(_) => true,
        },
{
}

/// While a claim is held, any token other than the holder's current token is refused renewal.
pub proof fn lemma_wrong_token_cannot_renew_held_task(
    token: ClaimToken,
    task: TaskSnapshot,
    readiness: Readiness,
    now: TimestampMs,
    policy: LeasePolicy,
    live_claim: Claim,
)
    requires
        spec_add_in_bounds(now, policy.lease),
        task.claim == Some(live_claim),
        live_claim.token != token,
    ensures
        spec_decide_renewal(token, task, readiness, now, policy)
            == RenewDecision::Lost(LeaseLost::HeldByAnother),
{
}

// ============================================================================
// Property 3: A stale or wrong token is always refused (holder actions,
// renewal, close).
// ============================================================================

/// Any stale or wrong token is refused by `check_holder`, `decide_renewal`, and EVERY
/// `decide_holder_action` (`Renew`, `Release`, `Close(_)`, `Block`) with `LeaseLost`,
/// never `Ok` and never `Rule`.
pub proof fn lemma_stale_or_wrong_token_always_refused(
    token: ClaimToken,
    task: TaskSnapshot,
    action: HolderAction,
    readiness: Readiness,
    now: TimestampMs,
    policy: LeasePolicy,
)
    requires
        token_is_stale_or_wrong(token, task),
        spec_add_in_bounds(now, policy.lease),
    ensures
        match spec_check_holder(token, task, readiness, now) {
            Holding::Lost(_) => true,
            _ => false,
        },
        match spec_decide_renewal(token, task, readiness, now, policy) {
            RenewDecision::Lost(_) => true,
            _ => false,
        },
        match spec_decide_holder_action(action, Credential::Token(token), task, readiness, now) {
            Err(HolderRefusal::LeaseLost(_)) => true,
            _ => false,
        },
{
}

/// When an expired claim's task is no longer claimable (`NotReady`), renewal, close, and
/// block are refused with `LeaseLost(NoLongerClaimable)` (only `Release` is still allowed
/// to kill the expired token).
pub proof fn lemma_expired_unclaimable_refused_for_renew_close_block(
    token: ClaimToken,
    task: TaskSnapshot,
    action: HolderAction,
    why: NotReady,
    now: TimestampMs,
    policy: LeasePolicy,
)
    requires
        spec_add_in_bounds(now, policy.lease),
        match task.claim {
            Some(c) => c.spec_is_expired(now),
            None => true,
        },
        action != HolderAction::Release,
    ensures
        match spec_decide_renewal(token, task, Readiness::NotReady(why), now, policy) {
            RenewDecision::Lost(_) => true,
            _ => false,
        },
        match spec_decide_holder_action(
            action,
            Credential::Token(token),
            task,
            Readiness::NotReady(why),
            now,
        ) {
            Err(HolderRefusal::LeaseLost(_)) => true,
            _ => false,
        },
{
}

/// Multi-step: after a holder releases or closes/blocks its claim, or `--force` ends it
/// (even if unblocked/reopened later), its token is permanently dead (`LeaseLost::Released`).
pub proof fn lemma_released_or_forced_token_is_dead_forever(
    task: TaskSnapshot,
    claim: Claim,
    action: HolderAction,
    follow_up: HolderAction,
    readiness: Readiness,
    later_readiness: Readiness,
    now: TimestampMs,
    later_now: TimestampMs,
    policy: LeasePolicy,
)
    requires
        task.well_formed(),
        task.claim == Some(claim),
        spec_add_in_bounds(later_now, policy.lease),
        action != HolderAction::Renew,
    ensures
        // Case 1: holder ends its own claim with its token.
        match spec_decide_holder_action(action, Credential::Token(claim.token), task, readiness, now)
        {
            Ok(dec) => {
                let after = spec_back_to_open(spec_apply_ending_holder_decision(task, dec));
                spec_decide_renewal(claim.token, after, later_readiness, later_now, policy)
                    == RenewDecision::Lost(LeaseLost::Released)
                    && spec_decide_holder_action(
                        follow_up,
                        Credential::Token(claim.token),
                        after,
                        later_readiness,
                        later_now,
                    ) == Err(HolderRefusal::LeaseLost(LeaseLost::Released))
            }
            Err(_) => true,
        },
        // Case 2: `--force` ends the holder's claim (block or close).
        match spec_decide_holder_action(action, Credential::Force, task, readiness, now) {
            Ok(dec) => {
                let after = spec_back_to_open(spec_apply_ending_holder_decision(task, dec));
                spec_decide_renewal(claim.token, after, later_readiness, later_now, policy)
                    == RenewDecision::Lost(LeaseLost::Released)
                    && spec_decide_holder_action(
                        follow_up,
                        Credential::Token(claim.token),
                        after,
                        later_readiness,
                        later_now,
                    ) == Err(HolderRefusal::LeaseLost(LeaseLost::Released))
            }
            Err(_) => true,
        },
{
}

/// Multi-step: once another agent takes over with a distinct token and higher epoch,
/// the previous holder's token is refused both while held (`HeldByAnother`) and after
/// the new claim ends (`ClaimedSince`).
pub proof fn lemma_takeover_invalidates_old_token(
    task: TaskSnapshot,
    old_claim: Claim,
    new_agent: AgentId,
    new_token: ClaimToken,
    new_epoch: ClaimEpoch,
    t_take: TimestampMs,
    new_until: TimestampMs,
    new_end: ClaimEnd,
    follow_up: HolderAction,
    readiness: Readiness,
    now: TimestampMs,
    policy: LeasePolicy,
)
    requires
        task.well_formed(),
        task.claim == Some(old_claim),
        new_token != old_claim.token,
        new_epoch.0 > old_claim.epoch.0,
        spec_add_in_bounds(now, policy.lease),
    ensures
        // While the new holder holds the task:
        ({
            let taken = spec_apply_take(
                task,
                new_agent,
                new_token,
                new_epoch,
                t_take,
                new_until,
                Some(LastClaim::spec_of(old_claim, ClaimEnd::Expired)),
            );
            spec_decide_renewal(old_claim.token, taken, readiness, now, policy)
                == RenewDecision::Lost(LeaseLost::HeldByAnother)
                && spec_decide_holder_action(
                    follow_up,
                    Credential::Token(old_claim.token),
                    taken,
                    readiness,
                    now,
                ) == Err(HolderRefusal::LeaseLost(LeaseLost::HeldByAnother))
        }),
        // Even after the new holder's claim ends (whether expired or released):
        ({
            let after_new_ended = TaskSnapshot {
                status: Status::Open,
                claim: None,
                last_claim: Some(LastClaim {
                    agent: new_agent,
                    token: new_token,
                    epoch: new_epoch,
                    ended: new_end,
                }),
                claim_epoch: new_epoch,
            };
            spec_decide_renewal(old_claim.token, after_new_ended, readiness, now, policy)
                == RenewDecision::Lost(LeaseLost::ClaimedSince)
                && spec_decide_holder_action(
                    follow_up,
                    Credential::Token(old_claim.token),
                    after_new_ended,
                    readiness,
                    now,
                ) == Err(HolderRefusal::LeaseLost(LeaseLost::ClaimedSince))
        }),
{
}

// ============================================================================
// Property 4: Expiry only fires when the lease has really passed, and never
// ends a claim that was renewed or replaced.
// ============================================================================

/// Expiry fires if and only if the task is `InProgress`, has a claim, and `now >= lease_until`.
pub proof fn lemma_expiry_only_when_lease_passed(task: TaskSnapshot, now: TimestampMs)
    ensures
        match spec_decide_expiry(task, now) {
            ExpiryDecision::Expire { to, holder, last_claim } => {
                task.status == Status::InProgress && exists|c: Claim|
                    task.claim == Some(c) && now.0 >= c.lease_until.0
                        && to == Status::Open && holder == c.agent
                        && last_claim == LastClaim::spec_of(c, ClaimEnd::Expired)
            }
            ExpiryDecision::Keep => {
                task.status != Status::InProgress || match task.claim {
                    None => true,
                    Some(c) => now.0 < c.lease_until.0,
                }
            }
        },
{
}

/// Multi-step: if a claim was renewed (`Extend` or `Revive`) at `t_renew` with a lease
/// reaching strictly past the reaper's `now_reaper`, `decide_expiry` returns `Keep`.
pub proof fn lemma_expiry_never_ends_renewed_claim(
    token: ClaimToken,
    task: TaskSnapshot,
    readiness: Readiness,
    t_renew: TimestampMs,
    policy: LeasePolicy,
    now_reaper: TimestampMs,
)
    requires
        task.well_formed(),
        spec_add_in_bounds(t_renew, policy.lease),
        now_reaper.0 < t_renew.0 + policy.lease.0,
    ensures
        match spec_decide_renewal(token, task, readiness, t_renew, policy) {
            dec @ (RenewDecision::Extend { .. } | RenewDecision::Revive { .. }) => {
                let renewed = spec_apply_renewal(task, dec, t_renew);
                spec_decide_expiry(renewed, now_reaper) == ExpiryDecision::Keep
            }
            RenewDecision::Lost(_) => true,
        },
{
}

/// Multi-step: if a claim was ended (released, closed, blocked, forced, or already reaped)
/// or replaced by a new claim whose lease is still live at `now_reaper`, `decide_expiry`
/// returns `Keep`.
pub proof fn lemma_expiry_never_ends_replaced_or_ended_claim(
    task: TaskSnapshot,
    claimant: AgentId,
    new_token: ClaimToken,
    new_epoch: ClaimEpoch,
    t_take: TimestampMs,
    new_until: TimestampMs,
    next_last: Option<LastClaim>,
    now_reaper: TimestampMs,
)
    requires
        now_reaper.0 < new_until.0,
    ensures
        // Replaced by a new live claim:
        spec_decide_expiry(
            spec_apply_take(task, claimant, new_token, new_epoch, t_take, new_until, next_last),
            now_reaper,
        ) == ExpiryDecision::Keep,
        // Ended (unheld):
        task.claim.is_none() ==> spec_decide_expiry(task, now_reaper) == ExpiryDecision::Keep,
{
}

} // verus!
