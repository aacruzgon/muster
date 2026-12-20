#![doc = include_str!("../README.md")]
#![cfg_attr(
    verus_only,
    expect(
        missing_docs,
        reason = "verus! macro generates undocumented spec accessors on pub enums"
    )
)]

mod lease;
#[cfg(verus_only)]
pub mod proofs;
mod readiness;
mod types;

pub use lease::{
    ClaimDecision, Credential, ExpiryDecision, HolderAction, HolderDecision, HolderRefusal,
    Holding, LeaseLost, LeasePolicy, RenewDecision, check_holder, decide_claim, decide_expire_all,
    decide_expiry, decide_holder_action, decide_renewal,
};
#[cfg(verus_only)]
pub use lease::{
    spec_add_in_bounds, spec_check_holder, spec_claimable, spec_decide_claim,
    spec_decide_expire_all, spec_decide_expiry, spec_decide_holder_action, spec_decide_renewal,
    spec_last_claim_after,
};
pub use readiness::{NotReady, Readiness, ReadinessFacts, assess};
#[cfg(verus_only)]
pub use readiness::{lemma_count_blocking_le_len, spec_assess, spec_count_blocking};
#[cfg(verus_only)]
pub use types::spec_transition;
pub use types::{
    Action, AgentId, Claim, ClaimEnd, ClaimEpoch, ClaimMode, ClaimToken, DurationMs, LastClaim,
    Outcome, RuleViolation, Status, TaskKind, TaskSnapshot, TimestampMs, transition,
};
