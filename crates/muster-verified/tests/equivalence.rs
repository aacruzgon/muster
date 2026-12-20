//! Property-based equivalence tests checking that every verified lease decision in
//! `muster-verified` agrees with `muster-core` on random inputs.

use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Action as CoreAction, AgentId as CoreAgentId, Blocked as CoreBlocked,
    BlockedOn as CoreBlockedOn, Claim as CoreClaim, ClaimDecision as CoreClaimDecision,
    ClaimEnd as CoreClaimEnd, ClaimEpoch as CoreClaimEpoch, ClaimMode as CoreClaimMode,
    ClaimToken as CoreClaimToken, Closure as CoreClosure, Credential as CoreCredential,
    ExpiryDecision as CoreExpiryDecision, HolderAction as CoreHolderAction,
    HolderDecision as CoreHolderDecision, HolderRefusal as CoreHolderRefusal,
    Holding as CoreHolding, LastClaim as CoreLastClaim, LeaseLost as CoreLeaseLost,
    LeasePolicy as CoreLeasePolicy, NotReady as CoreNotReady, Outcome as CoreOutcome,
    Priority as CorePriority, Readiness as CoreReadiness, ReadinessFacts as CoreReadinessFacts,
    RenewDecision as CoreRenewDecision, Revision as CoreRevision,
    RuleViolation as CoreRuleViolation, Status as CoreStatus, Task as CoreTask,
    TaskKind as CoreTaskKind, TaskParts as CoreTaskParts, TaskState as CoreTaskState,
    Title as CoreTitle,
};
use muster_verified::{
    Action, AgentId, Claim, ClaimDecision, ClaimEnd, ClaimEpoch, ClaimMode, ClaimToken, Credential,
    DurationMs, ExpiryDecision, HolderAction, HolderDecision, HolderRefusal, Holding, LastClaim,
    LeaseLost, LeasePolicy, NotReady, Outcome, Readiness, ReadinessFacts, RenewDecision,
    RuleViolation, Status, TaskKind, TaskSnapshot, TimestampMs, assess, check_holder, decide_claim,
    decide_expire_all, decide_expiry, decide_holder_action, decide_renewal, transition,
};
use proptest::prelude::*;

/// Base Unix epoch in milliseconds (2026-11-24T01:00:00Z) so all timestamps are valid `jiff::Timestamp`s.
const BASE_MS: i64 = 1_795_482_000_000;

fn to_core_agent(id: AgentId) -> CoreAgentId {
    format!("mac:a{}", id.0).parse().expect("valid agent id")
}

fn from_core_agent(id: &CoreAgentId) -> AgentId {
    let raw = id
        .name()
        .strip_prefix('a')
        .expect("generated agent name starts with 'a'");
    AgentId(raw.parse().expect("numeric agent suffix"))
}

fn to_core_token(tok: ClaimToken) -> CoreClaimToken {
    CoreClaimToken::from_hex(format!("{:064x}", tok.0)).expect("valid 64-hex token")
}

fn from_core_token(tok: &CoreClaimToken) -> ClaimToken {
    let tail = &tok.expose()[48..64];
    ClaimToken(u64::from_str_radix(tail, 16).expect("valid hex u64"))
}

fn to_core_epoch(epoch: ClaimEpoch) -> CoreClaimEpoch {
    let mut e = CoreClaimEpoch::NEVER;
    for _ in 0..epoch.0 {
        e = e.next().expect("small epoch fits in u32");
    }
    e
}

fn from_core_epoch(epoch: CoreClaimEpoch) -> ClaimEpoch {
    ClaimEpoch(epoch.get())
}

fn to_core_ts(ts: TimestampMs) -> Timestamp {
    Timestamp::from_millisecond(ts.0).expect("timestamp within jiff range")
}

fn from_core_ts(ts: Timestamp) -> TimestampMs {
    TimestampMs(ts.as_millisecond())
}

fn to_core_status(s: Status) -> CoreStatus {
    match s {
        Status::Open => CoreStatus::Open,
        Status::InProgress => CoreStatus::InProgress,
        Status::Blocked => CoreStatus::Blocked,
        Status::Closed => CoreStatus::Closed,
    }
}

fn from_core_status(s: CoreStatus) -> Status {
    match s {
        CoreStatus::Open => Status::Open,
        CoreStatus::InProgress => Status::InProgress,
        CoreStatus::Blocked => Status::Blocked,
        CoreStatus::Closed => Status::Closed,
    }
}

fn to_core_kind(k: TaskKind) -> CoreTaskKind {
    match k {
        TaskKind::Task => CoreTaskKind::Task,
        TaskKind::Bug => CoreTaskKind::Bug,
        TaskKind::Epic => CoreTaskKind::Epic,
        TaskKind::Chore => CoreTaskKind::Chore,
        TaskKind::Question => CoreTaskKind::Question,
    }
}

fn to_core_outcome(o: Outcome) -> CoreOutcome {
    match o {
        Outcome::Done => CoreOutcome::Done,
        Outcome::Wontfix => CoreOutcome::Wontfix,
        Outcome::Duplicate => CoreOutcome::Duplicate,
        Outcome::Superseded => CoreOutcome::Superseded,
    }
}

fn from_core_outcome(o: CoreOutcome) -> Outcome {
    match o {
        CoreOutcome::Done => Outcome::Done,
        CoreOutcome::Wontfix => Outcome::Wontfix,
        CoreOutcome::Duplicate => Outcome::Duplicate,
        CoreOutcome::Superseded => Outcome::Superseded,
        _ => panic!("unexpected CoreOutcome variant: {o:?}"),
    }
}

fn to_core_claim_mode(m: ClaimMode) -> CoreClaimMode {
    match m {
        ClaimMode::Fresh => CoreClaimMode::Fresh,
        ClaimMode::TakeOverExpired => CoreClaimMode::TakeOverExpired,
    }
}

fn from_core_claim_mode(m: CoreClaimMode) -> ClaimMode {
    match m {
        CoreClaimMode::Fresh => ClaimMode::Fresh,
        CoreClaimMode::TakeOverExpired => ClaimMode::TakeOverExpired,
    }
}

fn to_core_action(a: Action) -> CoreAction {
    match a {
        Action::Claim(m) => CoreAction::Claim(to_core_claim_mode(m)),
        Action::Renew => CoreAction::Renew,
        Action::Release => CoreAction::Release,
        Action::Expire => CoreAction::Expire,
        Action::Close(o) => CoreAction::Close(to_core_outcome(o)),
        Action::Block => CoreAction::Block,
        Action::Unblock => CoreAction::Unblock,
        Action::Reopen => CoreAction::Reopen,
        Action::Defer => CoreAction::Defer,
        Action::Edit => CoreAction::Edit,
    }
}

fn from_core_action(a: CoreAction) -> Action {
    match a {
        CoreAction::Claim(m) => Action::Claim(from_core_claim_mode(m)),
        CoreAction::Renew => Action::Renew,
        CoreAction::Release => Action::Release,
        CoreAction::Expire => Action::Expire,
        CoreAction::Close(o) => Action::Close(from_core_outcome(o)),
        CoreAction::Block => Action::Block,
        CoreAction::Unblock => Action::Unblock,
        CoreAction::Reopen => Action::Reopen,
        CoreAction::Defer => Action::Defer,
        CoreAction::Edit => Action::Edit,
        _ => panic!("unexpected CoreAction variant: {a:?}"),
    }
}

fn from_core_rule_violation(v: CoreRuleViolation) -> RuleViolation {
    match v {
        CoreRuleViolation::NotAllowedFrom { action, from } => RuleViolation::NotAllowedFrom {
            action: from_core_action(action),
            from: from_core_status(from),
        },
        CoreRuleViolation::DoneNeedsClaim => RuleViolation::DoneNeedsClaim,
        _ => panic!("unexpected CoreRuleViolation variant: {v:?}"),
    }
}

fn to_core_claim_end(e: ClaimEnd) -> CoreClaimEnd {
    match e {
        ClaimEnd::Expired => CoreClaimEnd::Expired,
        ClaimEnd::Released => CoreClaimEnd::Released,
    }
}

fn from_core_claim_end(e: CoreClaimEnd) -> ClaimEnd {
    match e {
        CoreClaimEnd::Expired => ClaimEnd::Expired,
        CoreClaimEnd::Released => ClaimEnd::Released,
    }
}

fn to_core_claim(c: Claim) -> CoreClaim {
    CoreClaim {
        agent: to_core_agent(c.agent),
        token: to_core_token(c.token),
        epoch: to_core_epoch(c.epoch),
        claimed_at: to_core_ts(c.claimed_at),
        lease_until: to_core_ts(c.lease_until),
    }
}

fn to_core_last_claim(l: LastClaim) -> CoreLastClaim {
    CoreLastClaim {
        agent: to_core_agent(l.agent),
        token: to_core_token(l.token),
        epoch: to_core_epoch(l.epoch),
        ended: to_core_claim_end(l.ended),
    }
}

fn from_core_last_claim(l: &CoreLastClaim) -> LastClaim {
    LastClaim {
        agent: from_core_agent(&l.agent),
        token: from_core_token(&l.token),
        epoch: from_core_epoch(l.epoch),
        ended: from_core_claim_end(l.ended),
    }
}

fn to_core_not_ready(nr: NotReady) -> CoreNotReady {
    match nr {
        NotReady::Claimed { lease_until } => CoreNotReady::Claimed {
            lease_until: to_core_ts(lease_until),
        },
        NotReady::Blocked => CoreNotReady::Blocked,
        NotReady::Closed => CoreNotReady::Closed,
        NotReady::WaitingOnBlockers { open } => CoreNotReady::WaitingOnBlockers { open },
        NotReady::Deferred { until } => CoreNotReady::Deferred {
            until: to_core_ts(until),
        },
        NotReady::ParentDeferred { until } => CoreNotReady::ParentDeferred {
            until: to_core_ts(until),
        },
        NotReady::Epic => CoreNotReady::Epic,
        NotReady::Inconsistent => CoreNotReady::Inconsistent,
    }
}

fn from_core_not_ready(nr: CoreNotReady) -> NotReady {
    match nr {
        CoreNotReady::Claimed { lease_until } => NotReady::Claimed {
            lease_until: from_core_ts(lease_until),
        },
        CoreNotReady::Blocked => NotReady::Blocked,
        CoreNotReady::Closed => NotReady::Closed,
        CoreNotReady::WaitingOnBlockers { open } => NotReady::WaitingOnBlockers { open },
        CoreNotReady::Deferred { until } => NotReady::Deferred {
            until: from_core_ts(until),
        },
        CoreNotReady::ParentDeferred { until } => NotReady::ParentDeferred {
            until: from_core_ts(until),
        },
        CoreNotReady::Epic => NotReady::Epic,
        CoreNotReady::Inconsistent => NotReady::Inconsistent,
        _ => panic!("unexpected CoreNotReady variant: {nr:?}"),
    }
}

fn to_core_readiness(r: Readiness) -> CoreReadiness {
    match r {
        Readiness::Ready(m) => CoreReadiness::Ready(to_core_claim_mode(m)),
        Readiness::NotReady(nr) => CoreReadiness::NotReady(to_core_not_ready(nr)),
    }
}

fn from_core_readiness(r: CoreReadiness) -> Readiness {
    match r {
        CoreReadiness::Ready(m) => Readiness::Ready(from_core_claim_mode(m)),
        CoreReadiness::NotReady(nr) => Readiness::NotReady(from_core_not_ready(nr)),
    }
}

fn from_core_lease_lost(ll: CoreLeaseLost) -> LeaseLost {
    match ll {
        CoreLeaseLost::HeldByAnother => LeaseLost::HeldByAnother,
        CoreLeaseLost::ClaimedSince => LeaseLost::ClaimedSince,
        CoreLeaseLost::UnknownToken => LeaseLost::UnknownToken,
        CoreLeaseLost::Released => LeaseLost::Released,
        CoreLeaseLost::NoLongerClaimable { why } => LeaseLost::NoLongerClaimable {
            why: from_core_not_ready(why),
        },
        _ => panic!("unexpected CoreLeaseLost variant: {ll:?}"),
    }
}

fn from_core_holding(h: CoreHolding) -> Holding {
    match h {
        CoreHolding::Current => Holding::Current,
        CoreHolding::Revivable => Holding::Revivable,
        CoreHolding::Lost(ll) => Holding::Lost(from_core_lease_lost(ll)),
    }
}

fn from_core_renew_decision(d: &CoreRenewDecision) -> RenewDecision {
    match d {
        CoreRenewDecision::Extend { until } => RenewDecision::Extend {
            until: from_core_ts(*until),
        },
        CoreRenewDecision::Revive { until, last_claim } => RenewDecision::Revive {
            until: from_core_ts(*until),
            last_claim: last_claim.as_ref().map(from_core_last_claim),
        },
        CoreRenewDecision::Lost(ll) => RenewDecision::Lost(from_core_lease_lost(*ll)),
    }
}

fn to_core_credential(c: Credential) -> CoreCredential {
    match c {
        Credential::NoToken => CoreCredential::NoToken,
        Credential::Token(t) => CoreCredential::Token(to_core_token(t)),
        Credential::Force => CoreCredential::Force,
    }
}

fn to_core_holder_action(a: HolderAction) -> CoreHolderAction {
    match a {
        HolderAction::Renew => CoreHolderAction::Renew,
        HolderAction::Release => CoreHolderAction::Release,
        HolderAction::Close(o) => CoreHolderAction::Close(to_core_outcome(o)),
        HolderAction::Block => CoreHolderAction::Block,
    }
}

fn from_core_holder_decision(d: &CoreHolderDecision) -> HolderDecision {
    match d {
        CoreHolderDecision::Apply { to, last_claim } => HolderDecision::Apply {
            to: from_core_status(*to),
            last_claim: last_claim.as_ref().map(from_core_last_claim),
        },
        CoreHolderDecision::Revive { to, last_claim } => HolderDecision::Revive {
            to: from_core_status(*to),
            last_claim: last_claim.as_ref().map(from_core_last_claim),
        },
        CoreHolderDecision::Force {
            to,
            holder,
            last_claim,
        } => HolderDecision::Force {
            to: from_core_status(*to),
            holder: from_core_agent(holder),
            last_claim: from_core_last_claim(last_claim),
        },
        CoreHolderDecision::ReleaseExpired { last_claim } => HolderDecision::ReleaseExpired {
            last_claim: from_core_last_claim(last_claim),
        },
    }
}

fn from_core_holder_refusal(r: &CoreHolderRefusal) -> HolderRefusal {
    match r {
        CoreHolderRefusal::LeaseLost(ll) => HolderRefusal::LeaseLost(from_core_lease_lost(*ll)),
        CoreHolderRefusal::HeldBy { holder } => HolderRefusal::HeldBy {
            holder: from_core_agent(holder),
        },
        CoreHolderRefusal::TokenRequired { action } => HolderRefusal::TokenRequired {
            action: from_core_action(*action),
        },
        CoreHolderRefusal::ForceNotAllowed { action } => HolderRefusal::ForceNotAllowed {
            action: from_core_action(*action),
        },
        CoreHolderRefusal::Rule(v) => HolderRefusal::Rule(from_core_rule_violation(*v)),
        _ => panic!("unexpected CoreHolderRefusal variant: {r:?}"),
    }
}

fn from_core_claim_decision(d: &CoreClaimDecision) -> ClaimDecision {
    match d {
        CoreClaimDecision::Take { mode, last_claim } => ClaimDecision::Take {
            mode: from_core_claim_mode(*mode),
            last_claim: last_claim.as_ref().map(from_core_last_claim),
        },
        CoreClaimDecision::AlreadyYours => ClaimDecision::AlreadyYours,
        CoreClaimDecision::Refuse(nr) => ClaimDecision::Refuse(from_core_not_ready(*nr)),
    }
}

fn from_core_expiry_decision(d: &CoreExpiryDecision) -> ExpiryDecision {
    match d {
        CoreExpiryDecision::Expire {
            to,
            holder,
            last_claim,
        } => ExpiryDecision::Expire {
            to: from_core_status(*to),
            holder: from_core_agent(holder),
            last_claim: from_core_last_claim(last_claim),
        },
        CoreExpiryDecision::Keep => ExpiryDecision::Keep,
    }
}

fn to_core_task(snap: TaskSnapshot) -> CoreTask {
    let base = to_core_ts(TimestampMs(BASE_MS));
    let state = match (snap.status, snap.claim) {
        (Status::Open, None) => CoreTaskState::Open,
        (Status::InProgress, Some(c)) => CoreTaskState::InProgress(to_core_claim(c)),
        (Status::Blocked, None) => CoreTaskState::Blocked(CoreBlocked {
            reason: "waiting".to_owned(),
            on: CoreBlockedOn::Person,
            since: base,
        }),
        (Status::Closed, None) => CoreTaskState::Closed(CoreClosure {
            outcome: CoreOutcome::Wontfix,
            report: None,
        }),
        other => panic!("TaskSnapshot must be well-formed to build CoreTask: {other:?}"),
    };
    CoreTask::new(CoreTaskParts {
        id: "uwb-17".parse().expect("valid task id"),
        title: CoreTitle::new("t").expect("valid title"),
        body: String::new(),
        kind: CoreTaskKind::Task,
        priority: CorePriority::DEFAULT,
        state,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        last_claim: snap.last_claim.map(to_core_last_claim),
        claim_epoch: to_core_epoch(snap.claim_epoch),
        defer_until: None,
        rev: CoreRevision::FIRST,
        created_at: base,
        updated_at: base,
    })
    .expect("well-formed TaskSnapshot produces valid CoreTask")
}

// ============================================================================
// Proptest strategies
// ============================================================================

fn arb_agent() -> impl Strategy<Value = AgentId> {
    (0u64..4).prop_map(AgentId)
}

fn arb_token() -> impl Strategy<Value = ClaimToken> {
    (0u64..4).prop_map(ClaimToken)
}

fn arb_ts() -> impl Strategy<Value = TimestampMs> {
    // Mix exact boundary offsets around BASE_MS (-1, 0, +1 ms) with broader windows.
    prop_oneof![
        3 => (-2i64..=2i64).prop_map(|d| TimestampMs(BASE_MS + d)),
        5 => (-10_000i64..=10_000i64).prop_map(|d| TimestampMs(BASE_MS + d * 1_000)),
        2 => (-86_400_000i64..=86_400_000i64).prop_map(|d| TimestampMs(BASE_MS + d)),
    ]
}

fn arb_duration() -> impl Strategy<Value = DurationMs> {
    prop_oneof![
        2 => Just(DurationMs(0)),
        4 => (1_000i64..=86_400_000i64).prop_map(DurationMs),
        2 => (-3_600_000i64..=3_600_000i64).prop_map(DurationMs),
    ]
}

fn arb_status() -> impl Strategy<Value = Status> {
    prop_oneof![
        Just(Status::Open),
        Just(Status::InProgress),
        Just(Status::Blocked),
        Just(Status::Closed),
    ]
}

fn arb_kind() -> impl Strategy<Value = TaskKind> {
    prop_oneof![
        Just(TaskKind::Task),
        Just(TaskKind::Bug),
        Just(TaskKind::Epic),
        Just(TaskKind::Chore),
        Just(TaskKind::Question),
    ]
}

fn arb_outcome() -> impl Strategy<Value = Outcome> {
    prop_oneof![
        Just(Outcome::Done),
        Just(Outcome::Wontfix),
        Just(Outcome::Duplicate),
        Just(Outcome::Superseded),
    ]
}

fn arb_claim_mode() -> impl Strategy<Value = ClaimMode> {
    prop_oneof![Just(ClaimMode::Fresh), Just(ClaimMode::TakeOverExpired)]
}

fn arb_claim_end() -> impl Strategy<Value = ClaimEnd> {
    prop_oneof![Just(ClaimEnd::Expired), Just(ClaimEnd::Released)]
}

fn arb_action() -> impl Strategy<Value = Action> {
    prop_oneof![
        arb_claim_mode().prop_map(Action::Claim),
        Just(Action::Renew),
        Just(Action::Release),
        Just(Action::Expire),
        arb_outcome().prop_map(Action::Close),
        Just(Action::Block),
        Just(Action::Unblock),
        Just(Action::Reopen),
        Just(Action::Defer),
        Just(Action::Edit),
    ]
}

fn arb_holder_action() -> impl Strategy<Value = HolderAction> {
    prop_oneof![
        Just(HolderAction::Renew),
        Just(HolderAction::Release),
        arb_outcome().prop_map(HolderAction::Close),
        Just(HolderAction::Block),
    ]
}

fn arb_credential() -> impl Strategy<Value = Credential> {
    prop_oneof![
        Just(Credential::NoToken),
        arb_token().prop_map(Credential::Token),
        Just(Credential::Force),
    ]
}

fn arb_not_ready() -> impl Strategy<Value = NotReady> {
    prop_oneof![
        arb_ts().prop_map(|lease_until| NotReady::Claimed { lease_until }),
        Just(NotReady::Blocked),
        Just(NotReady::Closed),
        (1usize..=5).prop_map(|open| NotReady::WaitingOnBlockers { open }),
        arb_ts().prop_map(|until| NotReady::Deferred { until }),
        arb_ts().prop_map(|until| NotReady::ParentDeferred { until }),
        Just(NotReady::Epic),
        Just(NotReady::Inconsistent),
    ]
}

fn arb_readiness() -> impl Strategy<Value = Readiness> {
    prop_oneof![
        arb_claim_mode().prop_map(Readiness::Ready),
        arb_not_ready().prop_map(Readiness::NotReady),
    ]
}

fn arb_claim_with_epoch(epoch: u32) -> impl Strategy<Value = Claim> {
    (arb_agent(), arb_token(), arb_ts(), arb_ts()).prop_map(
        move |(agent, token, claimed_at, lease_until)| Claim {
            agent,
            token,
            epoch: ClaimEpoch(epoch),
            claimed_at,
            lease_until,
        },
    )
}

fn arb_last_claim_up_to(max_epoch: u32) -> impl Strategy<Value = Option<LastClaim>> {
    if max_epoch == 0 {
        Just(None).boxed()
    } else {
        prop::option::of((arb_agent(), arb_token(), 1u32..=max_epoch, arb_claim_end()))
            .prop_map(|opt| {
                opt.map(|(agent, token, epoch, ended)| LastClaim {
                    agent,
                    token,
                    epoch: ClaimEpoch(epoch),
                    ended,
                })
            })
            .boxed()
    }
}

/// Generates well-formed `TaskSnapshot` values covering all statuses, epochs, live/expired
/// claims, and `last_claim` states allowed by `muster_core::Task::new`.
fn arb_task_snapshot() -> impl Strategy<Value = TaskSnapshot> {
    (0u32..=5, 0u8..4).prop_flat_map(|(epoch, status_pick)| {
        let status = match status_pick {
            0 => Status::Open,
            1 if epoch > 0 => Status::InProgress,
            1 | 2 => Status::Blocked,
            _ => Status::Closed,
        };
        if status == Status::InProgress {
            (arb_claim_with_epoch(epoch), arb_last_claim_up_to(epoch - 1))
                .prop_map(move |(c, lc)| TaskSnapshot {
                    status: Status::InProgress,
                    claim: Some(c),
                    last_claim: lc,
                    claim_epoch: ClaimEpoch(epoch),
                })
                .boxed()
        } else {
            arb_last_claim_up_to(epoch)
                .prop_map(move |lc| TaskSnapshot {
                    status,
                    claim: None,
                    last_claim: lc,
                    claim_epoch: ClaimEpoch(epoch),
                })
                .boxed()
        }
    })
}

fn arb_claim() -> impl Strategy<Value = Claim> {
    (1u32..=5).prop_flat_map(arb_claim_with_epoch)
}

fn arb_last_claim() -> impl Strategy<Value = Option<LastClaim>> {
    arb_last_claim_up_to(5)
}

#[derive(Debug, Clone)]
struct ReadinessInputs {
    status: Status,
    kind: TaskKind,
    claim: Option<Claim>,
    blockers: Vec<Status>,
    defer_until: Option<TimestampMs>,
    parent_defer_until: Option<TimestampMs>,
    now: TimestampMs,
}

/// Generates arbitrary `ReadinessFacts` (both well-formed and intentionally inconsistent).
fn arb_readiness_inputs() -> impl Strategy<Value = ReadinessInputs> {
    (
        arb_status(),
        arb_kind(),
        prop::option::of(arb_claim()),
        prop::collection::vec(arb_status(), 0..=4),
        prop::option::of(arb_ts()),
        prop::option::of(arb_ts()),
        arb_ts(),
    )
        .prop_map(
            |(status, kind, claim, blockers, defer_until, parent_defer_until, now)| {
                ReadinessInputs {
                    status,
                    kind,
                    claim,
                    blockers,
                    defer_until,
                    parent_defer_until,
                    now,
                }
            },
        )
}

// ============================================================================
// Equivalence tests
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn transition_matches_muster_core(from in arb_status(), action in arb_action()) {
        let verified = transition(from, action);
        let core = muster_core::transition(to_core_status(from), to_core_action(action))
            .map(from_core_status)
            .map_err(from_core_rule_violation);
        prop_assert_eq!(verified, core);
    }

    #[test]
    fn assess_matches_muster_core(inputs in arb_readiness_inputs()) {
        let verified_facts = ReadinessFacts {
            status: inputs.status,
            kind: inputs.kind,
            claim: inputs.claim,
            blocker_statuses: &inputs.blockers,
            defer_until: inputs.defer_until,
            parent_defer_until: inputs.parent_defer_until,
            now: inputs.now,
        };
        let core_claim = inputs.claim.map(to_core_claim);
        let core_blockers: Vec<CoreStatus> = inputs.blockers.iter().copied().map(to_core_status).collect();
        let core_facts = CoreReadinessFacts {
            status: to_core_status(inputs.status),
            kind: to_core_kind(inputs.kind),
            claim: core_claim.as_ref(),
            blocker_statuses: &core_blockers,
            defer_until: inputs.defer_until.map(to_core_ts),
            parent_defer_until: inputs.parent_defer_until.map(to_core_ts),
            now: to_core_ts(inputs.now),
        };
        prop_assert_eq!(assess(&verified_facts), from_core_readiness(muster_core::assess(&core_facts)));
    }

    #[test]
    fn check_holder_matches_muster_core(
        token in arb_token(),
        snap in arb_task_snapshot(),
        readiness in arb_readiness(),
        now in arb_ts(),
    ) {
        let core_task = to_core_task(snap);
        let verified = check_holder(token, &snap, readiness, now);
        let core = from_core_holding(muster_core::check_holder(
            &to_core_token(token),
            &core_task,
            to_core_readiness(readiness),
            to_core_ts(now),
        ));
        prop_assert_eq!(verified, core);
    }

    #[test]
    fn decide_renewal_matches_muster_core(
        token in arb_token(),
        snap in arb_task_snapshot(),
        readiness in arb_readiness(),
        now in arb_ts(),
        lease in arb_duration(),
    ) {
        let core_task = to_core_task(snap);
        let verified_policy = LeasePolicy { lease };
        let core_policy = CoreLeasePolicy {
            lease: SignedDuration::from_millis(lease.0),
            ..CoreLeasePolicy::default()
        };
        let verified = decide_renewal(token, &snap, readiness, now, &verified_policy);
        let core = from_core_renew_decision(&muster_core::decide_renewal(
            &to_core_token(token),
            &core_task,
            to_core_readiness(readiness),
            to_core_ts(now),
            &core_policy,
        ));
        prop_assert_eq!(verified, core);
    }

    #[test]
    fn decide_holder_action_matches_muster_core(
        action in arb_holder_action(),
        credential in arb_credential(),
        snap in arb_task_snapshot(),
        readiness in arb_readiness(),
        now in arb_ts(),
    ) {
        let core_task = to_core_task(snap);
        let verified = decide_holder_action(action, credential, &snap, readiness, now);
        let core = muster_core::decide_holder_action(
            to_core_holder_action(action),
            &to_core_credential(credential),
            &core_task,
            to_core_readiness(readiness),
            to_core_ts(now),
        )
        .map(|d| from_core_holder_decision(&d))
        .map_err(|e| from_core_holder_refusal(&e));
        prop_assert_eq!(verified, core);
    }

    #[test]
    fn decide_claim_matches_muster_core(
        claimant in arb_agent(),
        inputs in arb_readiness_inputs(),
        last_claim in arb_last_claim(),
    ) {
        let verified_facts = ReadinessFacts {
            status: inputs.status,
            kind: inputs.kind,
            claim: inputs.claim,
            blocker_statuses: &inputs.blockers,
            defer_until: inputs.defer_until,
            parent_defer_until: inputs.parent_defer_until,
            now: inputs.now,
        };
        let core_claim = inputs.claim.map(to_core_claim);
        let core_blockers: Vec<CoreStatus> = inputs.blockers.iter().copied().map(to_core_status).collect();
        let core_facts = CoreReadinessFacts {
            status: to_core_status(inputs.status),
            kind: to_core_kind(inputs.kind),
            claim: core_claim.as_ref(),
            blocker_statuses: &core_blockers,
            defer_until: inputs.defer_until.map(to_core_ts),
            parent_defer_until: inputs.parent_defer_until.map(to_core_ts),
            now: to_core_ts(inputs.now),
        };
        let core_last = last_claim.map(to_core_last_claim);
        let verified = decide_claim(claimant, &verified_facts, last_claim);
        let core = from_core_claim_decision(&muster_core::decide_claim(
            &to_core_agent(claimant),
            &core_facts,
            core_last.as_ref(),
        ));
        prop_assert_eq!(verified, core);
    }

    #[test]
    fn decide_expiry_matches_muster_core(
        snap in arb_task_snapshot(),
        now in arb_ts(),
    ) {
        let core_task = to_core_task(snap);
        let verified = decide_expiry(&snap, now);
        let core = from_core_expiry_decision(&muster_core::decide_expiry(
            &core_task,
            to_core_ts(now),
        ));
        prop_assert_eq!(verified, core);
    }

    #[test]
    fn decide_expire_all_matches_muster_core(snap in arb_task_snapshot()) {
        let core_task = to_core_task(snap);
        let verified = decide_expire_all(&snap);
        let core = from_core_expiry_decision(&muster_core::decide_expire_all(&core_task));
        prop_assert_eq!(verified, core);
    }
}

#[test]
fn boundary_cases_match_muster_core() {
    let now = TimestampMs(BASE_MS);
    let holder = AgentId(1);
    let other = AgentId(2);
    let tok = ClaimToken(1);

    // 1. Lease expires at `lease_until == now`, not 1 ms before.
    for delta in [-1_i64, 0, 1] {
        let claim = Claim {
            agent: holder,
            token: tok,
            epoch: ClaimEpoch(1),
            claimed_at: TimestampMs(BASE_MS - 60_000),
            lease_until: TimestampMs(BASE_MS + delta),
        };
        let snap = TaskSnapshot {
            status: Status::InProgress,
            claim: Some(claim),
            last_claim: None,
            claim_epoch: ClaimEpoch(1),
        };
        let core_task = to_core_task(snap);
        assert_eq!(
            decide_expiry(&snap, now),
            from_core_expiry_decision(&muster_core::decide_expiry(&core_task, to_core_ts(now))),
            "delta={delta}"
        );
        let verified_facts = ReadinessFacts {
            status: Status::InProgress,
            kind: TaskKind::Task,
            claim: Some(claim),
            blocker_statuses: &[],
            defer_until: None,
            parent_defer_until: None,
            now,
        };
        let core_claim = to_core_claim(claim);
        let core_facts = CoreReadinessFacts {
            status: CoreStatus::InProgress,
            kind: CoreTaskKind::Task,
            claim: Some(&core_claim),
            blocker_statuses: &[],
            defer_until: None,
            parent_defer_until: None,
            now: to_core_ts(now),
        };
        assert_eq!(
            decide_claim(other, &verified_facts, None),
            from_core_claim_decision(&muster_core::decide_claim(
                &to_core_agent(other),
                &core_facts,
                None
            )),
            "delta={delta}"
        );
    }

    // 2. Renewal never shortens a 2-hour lease when policy asks for 15 minutes.
    let long_claim = Claim {
        agent: holder,
        token: tok,
        epoch: ClaimEpoch(1),
        claimed_at: TimestampMs(BASE_MS - 60_000),
        lease_until: TimestampMs(BASE_MS + 7_200_000),
    };
    let snap = TaskSnapshot {
        status: Status::InProgress,
        claim: Some(long_claim),
        last_claim: None,
        claim_epoch: ClaimEpoch(1),
    };
    let core_task = to_core_task(snap);
    let readiness = Readiness::NotReady(NotReady::Claimed {
        lease_until: long_claim.lease_until,
    });
    let short_policy = LeasePolicy {
        lease: DurationMs(900_000),
    };
    let core_policy = CoreLeasePolicy {
        lease: SignedDuration::from_mins(15),
        ..CoreLeasePolicy::default()
    };
    assert_eq!(
        decide_renewal(tok, &snap, readiness, now, &short_policy),
        RenewDecision::Extend {
            until: long_claim.lease_until,
        }
    );
    assert_eq!(
        decide_renewal(tok, &snap, readiness, now, &short_policy),
        from_core_renew_decision(&muster_core::decide_renewal(
            &to_core_token(tok),
            &core_task,
            to_core_readiness(readiness),
            to_core_ts(now),
            &core_policy
        ))
    );
}
