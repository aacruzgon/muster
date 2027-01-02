//! Leases and renewal (docs/concurrency.md "Leases", ADR 0003).

use core::fmt;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::agent::Agent;
use crate::ids::{AgentId, ClaimToken};
use crate::lifecycle::{Action, ClaimMode, RuleViolation, transition};
use crate::readiness::{NotReady, Readiness, ReadinessFacts, SpawnRound, assess};
use crate::task::{Claim, ClaimEnd, LastClaim, Outcome, Status, Task};

/// How long leases last and how often they are renewed and reaped. Each field
/// missing from `[leases]` in `musterd.toml` takes its default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LeasePolicy {
    /// A lease's length when the claimer doesn't ask for another.
    pub lease: SignedDuration,
    /// How often `rex-agent` renews while a worker runs.
    pub renew_every: SignedDuration,
    /// How often the reaper releases expired leases.
    pub reaper_interval: SignedDuration,
    /// How much lease is left when the holder gets a `lease_expiring` notice; one renewal
    /// interval when absent ([`LeasePolicy::warn_before`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warn_before: Option<SignedDuration>,
}

impl LeasePolicy {
    /// The default lease length when neither `[leases] lease` nor `--lease` sets one (15 m).
    pub const DEFAULT_LEASE: SignedDuration = SignedDuration::from_mins(15);
    /// The default renewal interval (5 m), and the default
    /// [`warn_before`](Self::warn_before) when neither `[leases] warn_before` nor
    /// `[leases] renew_every` is set.
    pub const DEFAULT_RENEW_EVERY: SignedDuration = SignedDuration::from_mins(5);
    /// The default interval between reaper passes (30 s).
    pub const DEFAULT_REAPER_INTERVAL: SignedDuration = SignedDuration::from_secs(30);
    /// How long before expiry `lease_expiring` is sent, when neither `[leases] warn_before`
    /// nor `[leases] renew_every` is set ([`Self::DEFAULT_RENEW_EVERY`], 5 m). When only
    /// `[leases] warn_before` is absent, [`Self::warn_before`] returns the configured
    /// `renew_every`.
    pub const DEFAULT_WARN_BEFORE: SignedDuration = Self::DEFAULT_RENEW_EVERY;

    /// How much lease is left when the holder is warned: `warn_before` as configured, or
    /// one renewal interval (docs/notices.md, "Notice kinds").
    pub fn warn_before(&self) -> SignedDuration {
        self.warn_before.unwrap_or(self.renew_every)
    }
}

impl Default for LeasePolicy {
    fn default() -> Self {
        Self {
            lease: Self::DEFAULT_LEASE,
            renew_every: Self::DEFAULT_RENEW_EVERY,
            reaper_interval: Self::DEFAULT_REAPER_INTERVAL,
            warn_before: None,
        }
    }
}

/// A lease length asked for by a claimer or renewer: humantime text such as `15m`
/// on the wire, from [`Lease::MIN`] to [`Lease::MAX`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Lease(SignedDuration);

/// A lease length that can't be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LeaseError {
    /// The text isn't a duration.
    #[error("lease isn't a duration such as 15m")]
    NotADuration,
    /// Shorter than [`Lease::MIN`], zero and negative included.
    #[error("lease is shorter than 1s")]
    TooShort,
    /// Longer than [`Lease::MAX`].
    #[error("lease is longer than 24h")]
    TooLong,
}

impl Lease {
    /// The shortest lease: the concurrency tests use 1-second leases.
    pub const MIN: SignedDuration = SignedDuration::from_secs(1);
    /// The longest lease: a day.
    pub const MAX: SignedDuration = SignedDuration::from_hours(24);

    /// Checks a duration against the bounds.
    ///
    /// # Errors
    /// When it is out of bounds.
    pub fn new(d: SignedDuration) -> Result<Self, LeaseError> {
        if d < Self::MIN {
            Err(LeaseError::TooShort)
        } else if d > Self::MAX {
            Err(LeaseError::TooLong)
        } else {
            Ok(Self(d))
        }
    }

    /// The duration.
    pub const fn get(self) -> SignedDuration {
        self.0
    }
}

impl core::str::FromStr for Lease {
    type Err = LeaseError;
    fn from_str(s: &str) -> Result<Self, LeaseError> {
        Self::new(s.parse().map_err(|_| LeaseError::NotADuration)?)
    }
}

impl TryFrom<String> for Lease {
    type Error = LeaseError;
    fn try_from(s: String) -> Result<Self, LeaseError> {
        s.parse()
    }
}

impl From<Lease> for String {
    fn from(l: Lease) -> Self {
        format!("{:#}", l.0)
    }
}

impl fmt::Display for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

/// How a renewal kept a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RenewMode {
    /// The live (or expired, unreaped) lease was extended.
    Extended,
    /// An expired claim was revived.
    Revived,
}

/// Whether a claim was new or the caller's own, returned again (claim step 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    /// A new claim, with a new token.
    New,
    /// The caller already held the task; its claim was renewed and its existing token
    /// returned.
    AlreadyYours,
}

/// Why a holder lost its task: the CLI's exit code 4, "lease lost".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "because")]
#[non_exhaustive]
pub enum LeaseLost {
    /// Another agent holds the task now.
    HeldByAnother,
    /// The task was claimed since, by anyone, even if released again: the epoch moved.
    /// Also the answer for a token that matches no claim while a last claim exists,
    /// since an older holder's token can't be told from a wrong one.
    ClaimedSince,
    /// The token matches no claim of this task, which has never had one end.
    UnknownToken,
    /// The claim was released (by its holder, a close, a block or `--force`), and a
    /// released token is dead: only an expired claim can be revived.
    Released,
    /// The lease ran out and the task can't be claimed any more (closed, blocked,
    /// deferred, or a blocker reopened). A struct variant, so `why` keeps its own
    /// `because` tag instead of repeating this one's.
    NoLongerClaimable {
        /// Why the task can't be claimed.
        why: NotReady,
    },
}

impl fmt::Display for LeaseLost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HeldByAnother => f.write_str("another agent holds the task"),
            Self::ClaimedSince => f.write_str("the task was claimed since"),
            Self::UnknownToken => f.write_str("the token matches no claim of the task"),
            Self::Released => f.write_str("the claim was released"),
            Self::NoLongerClaimable { why } => {
                write!(f, "the task can't be claimed any more: {why}")
            }
        }
    }
}

/// Where the presenter of a claim token stands on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Holding {
    /// The token is the live claim's: the lease is live, or it ran out but nobody
    /// took the task and it could still be claimed.
    Current,
    /// The token is the last claim's, that claim expired, nobody claimed the task
    /// since, and it can still be claimed: the claim can be revived.
    Revivable,
    /// The presenter has lost the task.
    Lost(LeaseLost),
}

/// Decides where the presenter of `token` stands on `task` at `now`.
///
/// `readiness` is [`crate::assess`]'s answer for the task as stored. A holder whose
/// lease ran out keeps or revives its claim only while the task could still be
/// claimed: if a blocker reopened meanwhile, it is refused, not revived.
pub fn check_holder(
    token: &ClaimToken,
    task: &Task,
    readiness: Readiness,
    now: Timestamp,
) -> Holding {
    let claimable = |then: Holding| match readiness {
        Readiness::Ready(_) => then,
        Readiness::NotReady(why) => Holding::Lost(LeaseLost::NoLongerClaimable { why }),
    };
    match (task.claim(), task.last_claim()) {
        (Some(c), _) if c.token != *token => Holding::Lost(LeaseLost::HeldByAnother),
        (Some(c), _) if !c.is_expired(now) => Holding::Current,
        // Expired but not yet reaped.
        (Some(_), _) => claimable(Holding::Current),
        (None, Some(last)) if last.token == *token => match last.ended {
            ClaimEnd::Released => Holding::Lost(LeaseLost::Released),
            // Every ended claim fills `last_claim`, so the epoch check is a second
            // guard behind the token check.
            ClaimEnd::Expired if last.epoch != task.claim_epoch() => {
                Holding::Lost(LeaseLost::ClaimedSince)
            }
            ClaimEnd::Expired => claimable(Holding::Revivable),
        },
        (None, Some(_)) => Holding::Lost(LeaseLost::ClaimedSince),
        (None, None) => Holding::Lost(LeaseLost::UnknownToken),
    }
}

/// The outcome of a renewal request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "decision")]
#[must_use]
pub enum RenewDecision {
    /// The live claim is extended to `until`. Only the lease's end changes: the task's
    /// status and `last_claim` stay as they are.
    Extend {
        /// The new end of the lease.
        until: Timestamp,
    },
    /// An expired claim is restored, with the same token and epoch, and a `revived`
    /// event is written. The store writes `last_claim` as given.
    Revive {
        /// The new end of the lease.
        until: Timestamp,
        /// The task's `last_claim` afterwards: none, since the record it held is the
        /// live claim again.
        last_claim: Option<LastClaim>,
    },
    /// The holder has lost the task and must stop.
    Lost(LeaseLost),
}

/// Decides a renewal by the presenter of `token`; see [`check_holder`]. A renewal never
/// shortens a live lease: extending one that already runs past `now + lease` keeps its end, so
/// a launcher's routine 15-minute renewal doesn't undo the holder's own longer one (GitHub
/// #351). A revived claim's lease runs from `now`.
pub fn decide_renewal(
    token: &ClaimToken,
    task: &Task,
    readiness: Readiness,
    now: Timestamp,
    policy: &LeasePolicy,
) -> RenewDecision {
    let until = now + policy.lease;
    match check_holder(token, task, readiness, now) {
        Holding::Current => RenewDecision::Extend {
            until: task
                .claim()
                .map_or(until, |claim| claim.lease_until.max(until)),
        },
        Holding::Revivable => RenewDecision::Revive {
            until,
            last_claim: None,
        },
        Holding::Lost(why) => RenewDecision::Lost(why),
    }
}

/// The lease length a claim carries after a request for `asked` took effect at `now` and left
/// the lease ending at `until`. `claim` is the live claim before, if the request extended one.
///
/// A request that moves the end carries `asked`. One that leaves it where it was (a renewal
/// never shortens a live lease, [`decide_renewal`]) keeps the length that reached that far: the
/// claim's own, or, for a claim made before lengths were recorded, the time left rounded up to
/// a whole second, if that is more than `asked`. So the time left never exceeds the length
/// reported, and the length reads in whole seconds, not as a clock's
/// microseconds.
pub fn granted_lease(
    claim: Option<&Claim>,
    now: Timestamp,
    until: Timestamp,
    asked: Lease,
) -> Lease {
    let Some(claim) = claim.filter(|c| c.lease_until == until) else {
        return asked;
    };
    if let Some(kept) = claim.lease {
        return kept.max(asked);
    }
    let left = until.duration_since(now);
    let whole = SignedDuration::from_secs(left.as_secs() + i64::from(left.subsec_nanos() > 0));
    Lease::new(whole).map_or(asked, |left| left.max(asked))
}

/// What a caller presents to act on a task that may be claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// Nothing: allowed only on a task nobody holds.
    NoToken,
    /// A claim token: the holder's, or one it held before.
    Token(ClaimToken),
    /// `--force`: an orchestrator or you blocking or closing a task another agent
    /// holds, or closing one nobody holds, with any outcome, `done` included. The claim ends as released, so it
    /// can't be revived, and the holder gets "lease lost" on its next call; the event
    /// names the caller as its actor and the holder in `before`.
    Force,
}

/// The actions a claim token, or `--force`, matters for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

impl From<HolderAction> for Action {
    fn from(a: HolderAction) -> Self {
        match a {
            HolderAction::Renew => Self::Renew,
            HolderAction::Release => Self::Release,
            HolderAction::Close(o) => Self::Close(o),
            HolderAction::Block => Self::Block,
        }
    }
}

/// What the store writes for a [`HolderAction`]. Each write carries the task's
/// `last_claim` afterwards, which the store writes as given: a claim that ends moves
/// there as [`ClaimEnd::Released`], and when a block or close finds an expired
/// `last_claim` (a claim the reaper ended), it is marked released too, so its token
/// can't revive the task after an `unblock` or `reopen`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum HolderDecision {
    /// Apply the action to the task as it is; it moves to `to`.
    Apply {
        /// The new status.
        to: Status,
        /// The task's `last_claim` afterwards.
        last_claim: Option<LastClaim>,
    },
    /// Restore the expired last claim (same token and epoch, a `revived` event),
    /// then apply the action, in one transaction; the task moves to `to`.
    ///
    /// The revived claim ends in the same commit, so it is never stored, and its lease
    /// isn't known: [`LastClaim`] doesn't keep the holder's last lease, and no default
    /// stands in for it. The `revived` event's `after` therefore carries the claim's
    /// agent and epoch and no `lease_until`, and the action's event takes that as its
    /// `before`.
    Revive {
        /// The new status.
        to: Status,
        /// The task's `last_claim` afterwards: none while the revived claim is live
        /// again, since it was that record, or the revived claim as released once
        /// the action ends it.
        last_claim: Option<LastClaim>,
    },
    /// End `holder`'s claim without its token and apply the action; the event's
    /// actor is the caller, and `before` names the holder.
    Force {
        /// The new status.
        to: Status,
        /// The agent whose claim ends.
        holder: AgentId,
        /// The holder's claim, as released.
        last_claim: LastClaim,
    },
    /// Close a void spawned task as superseded when its claim ends.
    Supersede {
        /// The dead claim, if the task ever had a claim.
        last_claim: Option<LastClaim>,
    },
    /// The holder releases a claim the reaper already ended: the task stays as it
    /// is, and its `last_claim` becomes this, the expired claim as released, so the
    /// token is dead and a renewal still in flight can't revive it. The write touches
    /// the task record, so it conflicts with that renewal (docs/concurrency.md), and
    /// a `released` event is written.
    ReleaseExpired {
        /// The task's `last_claim` afterwards.
        last_claim: LastClaim,
    },
}

/// `last_claim` once a task whose live claim is `claim` (if any) and whose
/// `last_claim` is `last` moves to `to`. A claim that ends is released. A task
/// nobody holds that is blocked or closed marks its last claim released, so an
/// expired one can't be revived: the caller has taken the task back from that holder.
fn last_claim_after(
    claim: Option<&Claim>,
    last: Option<&LastClaim>,
    to: Status,
) -> Option<LastClaim> {
    if to.holds_claim() {
        return last.cloned();
    }
    Some(match claim {
        Some(c) => LastClaim::of(c, ClaimEnd::Released),
        None => LastClaim {
            ended: ClaimEnd::Released,
            ..last?.clone()
        },
    })
}

/// Why a [`HolderAction`] is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HolderRefusal {
    /// The caller's lease is gone (exit 4).
    #[error("lease lost: {0}")]
    LeaseLost(LeaseLost),
    /// Another agent holds the task, and the caller presented neither its token nor
    /// `--force` (exit 3).
    #[error("{holder} holds the task")]
    HeldBy {
        /// The holder.
        holder: AgentId,
    },
    /// Renewing and releasing always need a token.
    #[error("{action} needs a claim token")]
    TokenRequired {
        /// The action.
        action: Action,
    },
    /// `--force` blocks or closes; it never renews or releases.
    #[error("--force can't {action}")]
    ForceNotAllowed {
        /// The action.
        action: Action,
    },
    /// The task's run is live, and only its last step closes the task as `done`, `--force`
    /// or not (docs/procedures.md, "Ending, closing and detaching").
    #[error("the run is at {step}: only its last step closes the task as done")]
    LiveRun {
        /// The run's current step.
        step: String,
    },
    /// The lifecycle doesn't allow the action.
    #[error(transparent)]
    Rule(#[from] RuleViolation),
}

/// Decides an action that may need a claim token, on `task` as stored at `now`.
///
/// A token that is stale but revivable revives the claim and the action applies to
/// it, so a holder whose lease the reaper ended while it slept can still close its
/// task. A release of it marks it released instead, whether or not the task could be
/// claimed now. Any other stale token is "lease lost" (exit 4), never a rule error.
///
/// A task whose run is live isn't closed as `done`, with `--force` either: the run closes it
/// when it passes its last step.
///
/// # Errors
/// Why the action is refused.
pub fn decide_holder_action(
    action: HolderAction,
    credential: &Credential,
    task: &Task,
    readiness: Readiness,
    now: Timestamp,
) -> Result<HolderDecision, HolderRefusal> {
    let decision = ordinary_holder_action(action, credential, task, readiness, now)?;
    if action == HolderAction::Close(Outcome::Done)
        && let Some(run) = task.procedure.as_deref().filter(|run| run.ended.is_none())
    {
        return Err(HolderRefusal::LiveRun {
            step: run.step.clone(),
        });
    }
    if readiness == Readiness::NotReady(NotReady::VoidRound)
        && task.status() != Status::Closed
        && matches!(action, HolderAction::Release | HolderAction::Block)
    {
        return Ok(HolderDecision::Supersede {
            last_claim: last_claim_after(task.claim(), task.last_claim(), Status::Closed),
        });
    }
    Ok(decision)
}

fn ordinary_holder_action(
    action: HolderAction,
    credential: &Credential,
    task: &Task,
    readiness: Readiness,
    now: Timestamp,
) -> Result<HolderDecision, HolderRefusal> {
    let claimed = |a: HolderAction| transition(Status::InProgress, a.into());
    // Giving a claim up doesn't depend on whether the task could be claimed again: a
    // holder releases its own expired claim even after a blocker reopened, so the
    // token dies instead of staying revivable for later.
    let release_any = |r: Readiness| match action {
        HolderAction::Release => Readiness::Ready(ClaimMode::Fresh),
        _ => r,
    };
    let unclaimed = transition(task.status(), action.into());
    let unheld = |to: Result<Status, RuleViolation>| -> Result<HolderDecision, HolderRefusal> {
        let to = to?;
        Ok(HolderDecision::Apply {
            to,
            last_claim: last_claim_after(None, task.last_claim(), to),
        })
    };
    match credential {
        Credential::Force => {
            if matches!(action, HolderAction::Renew | HolderAction::Release) {
                return Err(HolderRefusal::ForceNotAllowed {
                    action: action.into(),
                });
            }
            match task.claim() {
                // `--force` takes the holder's place, so it may close as done too.
                Some(c) => Ok(HolderDecision::Force {
                    to: claimed(action)?,
                    holder: c.agent.clone(),
                    last_claim: LastClaim::of(c, ClaimEnd::Released),
                }),
                // `--force` stands in for the claim that closing as done needs, so a
                // dead worker's merged task can be closed as done once its lease ran out.
                None => unheld(match unclaimed {
                    Err(RuleViolation::DoneNeedsClaim) => Ok(Status::Closed),
                    to => to,
                }),
            }
        }
        Credential::NoToken => match (task.claim(), action) {
            (_, HolderAction::Renew | HolderAction::Release) => Err(HolderRefusal::TokenRequired {
                action: action.into(),
            }),
            (Some(c), _) => Err(HolderRefusal::HeldBy {
                holder: c.agent.clone(),
            }),
            (None, _) => unheld(unclaimed),
        },
        Credential::Token(token) => match check_holder(token, task, release_any(readiness), now) {
            Holding::Current => {
                let to = claimed(action)?;
                Ok(HolderDecision::Apply {
                    to,
                    last_claim: last_claim_after(task.claim(), task.last_claim(), to),
                })
            }
            Holding::Revivable if action == HolderAction::Release => match task.last_claim() {
                Some(l) => Ok(HolderDecision::ReleaseExpired {
                    last_claim: LastClaim {
                        ended: ClaimEnd::Released,
                        ..l.clone()
                    },
                }),
                // `Revivable` is answered only for a token matching `last_claim`.
                None => Err(HolderRefusal::LeaseLost(LeaseLost::UnknownToken)),
            },
            Holding::Revivable => {
                let to = claimed(action)?;
                let last_claim = match task.last_claim() {
                    Some(l) if !to.holds_claim() => Some(LastClaim {
                        ended: ClaimEnd::Released,
                        ..l.clone()
                    }),
                    _ => None,
                };
                Ok(HolderDecision::Revive { to, last_claim })
            }
            Holding::Lost(why) => Err(HolderRefusal::LeaseLost(why)),
        },
    }
}

/// How a claim request is answered (docs/concurrency.md, claim steps 1 and 5).
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum ClaimDecision {
    /// Take the task, in this mode: a new token, the epoch incremented. The store
    /// writes `last_claim` as given.
    Take {
        /// Fresh, or a takeover of an expired lease.
        mode: ClaimMode,
        /// The task's `last_claim` afterwards: the claim taken over, as expired, or
        /// for a fresh claim the task's `last_claim` as it was.
        last_claim: Option<LastClaim>,
    },
    /// The claimant already holds the task: its claim is renewed, as by `renew`, and
    /// its existing token returned. This holds for its own expired, unreaped lease
    /// too, which a takeover would otherwise end.
    AlreadyYours,
    /// The task can't be claimed now.
    Refuse(NotReady),
}

/// Decides a claim by `claimant` of the task the facts describe, whose `last_claim`
/// is `last_claim`.
pub fn decide_claim(
    claimant: &AgentId,
    facts: &ReadinessFacts<'_>,
    last_claim: Option<&LastClaim>,
) -> ClaimDecision {
    if let SpawnRound::Live {
        excluded_authors: Some(authors),
    } = facts.spawn_round
        && authors.contains(claimant)
    {
        return ClaimDecision::Refuse(NotReady::ProcedureAuthor);
    }
    if matches!(facts.spawn_round, SpawnRound::Void) {
        return ClaimDecision::Refuse(NotReady::VoidRound);
    }
    let readiness = assess(facts);
    if let Some(c) = facts.claim
        && c.agent == *claimant
    {
        return match (c.is_expired(facts.now), readiness) {
            (false, _) | (true, Readiness::Ready(_)) => ClaimDecision::AlreadyYours,
            (true, Readiness::NotReady(why)) => ClaimDecision::Refuse(why),
        };
    }
    match readiness {
        Readiness::Ready(mode) => ClaimDecision::Take {
            mode,
            last_claim: match (mode, facts.claim) {
                (ClaimMode::TakeOverExpired, Some(c)) => Some(LastClaim::of(c, ClaimEnd::Expired)),
                _ => last_claim.cloned(),
            },
        },
        Readiness::NotReady(why) => ClaimDecision::Refuse(why),
    }
}

/// Whether an edit respects another agent's claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EditGuard {
    /// Refuse while another agent holds the task.
    RespectClaim,
    /// Edit anyway (`muster edit --force`).
    Force,
}

/// Why an edit is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EditRefusal {
    /// Another agent holds the task, and the edit didn't ask for `--force` (exit 3).
    #[error("already claimed by {holder}")]
    HeldBy {
        /// The holder.
        holder: AgentId,
    },
    /// The lifecycle doesn't allow the edit.
    #[error(transparent)]
    Rule(#[from] RuleViolation),
}

/// Decides whether `editor` may edit `task` (docs/lifecycle.md: an edit is "refused
/// while another agent holds the claim, unless `--force`").
///
/// A claim counts as held until it ends, by its holder, `--force`, a takeover or the
/// reaper: a claim whose lease ran out but which the reaper hasn't ended yet still
/// refuses another agent's edit. This follows [`decide_claim`], which treats an
/// unreaped holder's claim as still that holder's ([`ClaimDecision::AlreadyYours`]),
/// and an edit, unlike a claim, doesn't end it. So the decision reads no clock time.
/// The holder's own edit, and any edit with [`EditGuard::Force`], go through. An edit
/// changes no status, so it never changes `last_claim`.
///
/// # Errors
/// Why the edit is refused.
pub fn decide_edit(editor: &AgentId, guard: EditGuard, task: &Task) -> Result<(), EditRefusal> {
    transition(task.status(), Action::Edit)?;
    match (guard, task.claim()) {
        (EditGuard::RespectClaim, Some(c)) if c.agent != *editor => Err(EditRefusal::HeldBy {
            holder: c.agent.clone(),
        }),
        _ => Ok(()),
    }
}

/// What the reaper does with a task whose lease it found run out
/// (docs/concurrency.md, "Leases"), or `musterd admin expire-all` with any task it
/// found held ([`decide_expire_all`]). The store applies both the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub enum ExpiryDecision {
    /// End the claim: the task moves to `to`, an `expired` event names `holder`, and
    /// the store writes `last_claim` as given. `claim_epoch` stays as it is: only a
    /// claim moves it, so the holder's epoch still matches for a revive.
    Expire {
        /// The new status, `open`.
        to: Status,
        /// The agent whose claim ends.
        holder: AgentId,
        /// The task's `last_claim` afterwards: the claim, as expired, so its holder
        /// can revive it if nobody claims the task first.
        last_claim: LastClaim,
    },
    /// Close the void spawned task as superseded, ending its claim permanently.
    Supersede {
        /// The agent whose claim ends.
        holder: AgentId,
        /// The dead claim.
        last_claim: LastClaim,
    },
    /// Nothing to end, and nothing is written: nobody holds the task (released,
    /// closed or reaped since the pass looked), or, for the reaper, its lease is live
    /// again (renewed).
    Keep,
}

/// Decides whether the reaper ends `task`'s claim at `now`. A lease ends at, not
/// after, `lease_until`.
pub fn decide_expiry(task: &Task, now: Timestamp) -> ExpiryDecision {
    end_as_expired(task, |c| c.is_expired(now))
}

/// Decides how `musterd admin expire-all` ends `task`'s claim: any claim the task
/// holds ends, whatever its lease, live or run out, and a task nobody holds is kept
/// as it is ([`ExpiryDecision::Keep`]). Unlike [`decide_expiry`], it reads no clock
/// time, since a live lease ends too.
///
/// The claim ends as **expired**, not released, exactly as the reaper would end it:
/// expire-all runs after a restore (docs/backup-and-recovery.md, step 7), when the
/// restored leases say nothing about which workers are still alive. A worker that is
/// alive still holds its token, and an expired claim is one its holder can revive by
/// renewing if nobody claimed the task since ([`check_holder`]), so it carries on
/// without losing its work; a released claim would be dead, and would turn every
/// live worker's next call into "lease lost" (exit 4). A dead worker's task is open
/// at once for anyone to claim.
pub fn decide_expire_all(task: &Task) -> ExpiryDecision {
    end_as_expired(task, |_| true)
}

/// Whether nobody seems to keep a claim at `now`, for `muster doctor`: its holder is `retired`,
/// was never seen (`last_seen` is none), or was last seen longer ago than the claim's own `lease`
/// lasts. A holder with a long lease renews it rarely, so a shorter silence says nothing. A
/// renewal doesn't move a `last_seen` of less than [`Agent::LAST_SEEN_EVERY`] ago, so that much
/// is allowed besides: a claim whose holder renewed it isn't called stale while that lease runs.
#[must_use]
pub fn is_stale_claim(
    lease: SignedDuration,
    last_seen: Option<Timestamp>,
    retired: bool,
    now: Timestamp,
) -> bool {
    let most = lease.max(Lease::MAX) + Agent::LAST_SEEN_EVERY;
    !retired && last_seen.is_some_and(|seen| now.duration_since(seen) > most)
}

/// Applies the spawned-round rule to an expiration or expire-all decision.
pub fn expiry_for_round(decision: ExpiryDecision, round: SpawnRound<'_>) -> ExpiryDecision {
    match (decision, round) {
        (
            ExpiryDecision::Expire {
                holder,
                mut last_claim,
                ..
            },
            SpawnRound::Void,
        ) => {
            last_claim.ended = ClaimEnd::Released;
            ExpiryDecision::Supersede { holder, last_claim }
        }
        (decision, _) => decision,
    }
}

/// Ends `task`'s claim as expired if it holds one that `ends`.
fn end_as_expired(task: &Task, ends: impl FnOnce(&Claim) -> bool) -> ExpiryDecision {
    match (task.claim(), transition(task.status(), Action::Expire)) {
        (Some(c), Ok(to)) if ends(c) => ExpiryDecision::Expire {
            to,
            holder: c.agent.clone(),
            last_claim: LastClaim::of(c, ClaimEnd::Expired),
        },
        _ => ExpiryDecision::Keep,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::ClaimEpoch;
    use crate::task::{
        Claim, LastClaim, Priority, Revision, TaskKind, TaskParts, TaskState, Title,
    };
    use std::collections::BTreeSet;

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
            lease: None,
        }
    }
    fn last(token: char, e: u32, ended: ClaimEnd) -> LastClaim {
        LastClaim {
            agent: "mac:a".parse().unwrap(),
            token: tok(token),
            epoch: epoch(e),
            ended,
        }
    }
    fn task(state: TaskState, e: u32, last_claim: Option<LastClaim>) -> Task {
        Task::new(TaskParts {
            procedure: None,
            serves: None,
            decisions: Vec::new(),
            id: "uwb-17".parse().unwrap(),
            title: Title::new("t").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            state,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            last_claim,
            claim_epoch: epoch(e),
            defer_until: None,
            rank: None,
            rev: Revision::FIRST,
            created_by: None,
            created_at: t("2026-11-24T00:00:00Z"),
            updated_at: t("2026-11-24T00:00:00Z"),
        })
        .unwrap()
    }
    fn reaped(token: char) -> Task {
        task(TaskState::Open, 1, Some(last(token, 1, ClaimEnd::Expired)))
    }
    const READY: Readiness = Readiness::Ready(ClaimMode::Fresh);
    const NOW: &str = "2026-11-24T01:00:00Z";

    #[test]
    fn a_live_lease_is_extended_by_its_holder_only() {
        let p = LeasePolicy::default();
        let now = t("2026-11-24T00:10:00Z");
        let held = task(
            TaskState::InProgress(claim('a', 1, "2026-11-24T00:15:00Z")),
            1,
            None,
        );
        let not_ready = Readiness::NotReady(NotReady::Claimed {
            lease_until: t("2026-11-24T00:15:00Z"),
        });
        assert_eq!(
            decide_renewal(&tok('a'), &held, not_ready, now, &p),
            RenewDecision::Extend {
                until: now + p.lease
            }
        );
        assert_eq!(
            decide_renewal(&tok('b'), &held, not_ready, now, &p),
            RenewDecision::Lost(LeaseLost::HeldByAnother)
        );
    }

    /// A holder that renews a long lease rarely is quiet for most of it. Only one that is quiet
    /// for longer than its lease lasts has let it run out.
    #[test]
    fn a_claim_is_stale_once_its_holder_is_gone_for_longer_than_its_lease() {
        let now = t("2026-11-24T12:00:00Z");
        let (min, hour) = (SignedDuration::from_mins(1), SignedDuration::from_hours(1));
        let ago = |d| Some(now - d);
        let live = false;
        let retired = true;
        let cases = [
            ("seen now", min * 15, ago(SignedDuration::ZERO), live, false),
            ("renews rarely", hour * 8, ago(hour * 2), live, false),
            ("quiet for its lease", hour * 8, ago(hour * 8), live, false),
            // `last_seen` may be from up to a minute before the renewal.
            (
                "renewed in that minute",
                hour * 8,
                ago(hour * 8 + min),
                live,
                false,
            ),
            (
                "gone",
                hour * 8,
                ago(hour * 8 + min + SignedDuration::from_secs(1)),
                live,
                true,
            ),
            ("gone, a short lease", min * 15, ago(min * 17), live, true),
            ("retired", hour * 8, ago(min), retired, true),
            ("never seen", hour * 8, None, live, true),
            ("seen by a clock ahead", min, ago(-hour), live, false),
        ];
        let wrong: Vec<&str> = cases
            .into_iter()
            .filter(|(_, lease, seen, retired, stale)| {
                is_stale_claim(*lease, *seen, *retired, now) != *stale
            })
            .map(|(name, ..)| name)
            .collect();
        assert_eq!(wrong, [""; 0]);
    }

    #[test]
    fn a_lease_granted_is_the_ask_unless_the_end_stayed() {
        let now = t("2026-11-24T00:00:00Z");
        let mins = |n| Lease::new(SignedDuration::from_mins(n)).unwrap();
        let mut held = claim('a', 1, "2026-11-24T02:00:00Z");
        held.lease = Some(mins(120));
        // The end moved, or there was no claim: the lease asked for.
        let soon = now + SignedDuration::from_mins(15);
        assert_eq!(granted_lease(None, now, soon, mins(15)), mins(15));
        let moved = t("2026-11-24T03:00:00Z");
        assert_eq!(granted_lease(Some(&held), now, moved, mins(180)), mins(180));
        // The end stayed: the claim's longer lease, whatever was asked.
        let end = held.lease_until;
        assert_eq!(granted_lease(Some(&held), now, end, mins(15)), mins(120));
        // Asked for as much or more than the kept lease, with the end the same.
        assert_eq!(granted_lease(Some(&held), now, end, mins(121)), mins(121));
        // A claim with no recorded length: the time left, when that is more than was asked.
        held.lease = None;
        assert_eq!(granted_lease(Some(&held), now, end, mins(15)), mins(120));
        assert_eq!(granted_lease(Some(&held), now, end, mins(121)), mins(121));
        // The time left is rounded up to a whole second, so it never exceeds the length.
        held.lease_until =
            now + SignedDuration::from_secs(7_199) + SignedDuration::from_millis(652);
        let kept = granted_lease(Some(&held), now, held.lease_until, mins(15));
        assert_eq!(kept.get(), SignedDuration::from_secs(7_200));
        // A part of a second over a whole one, however small or near half, rounds up, not to
        // the nearest second and not past what a clock shows.
        for over in [
            SignedDuration::from_nanos(1),
            SignedDuration::from_micros(1),
            SignedDuration::from_millis(400),
            SignedDuration::from_millis(500),
        ] {
            held.lease_until = now + SignedDuration::from_secs(7_200) + over;
            let kept = granted_lease(Some(&held), now, held.lease_until, mins(15));
            assert_eq!(kept.get(), SignedDuration::from_secs(7_201), "{over:?}");
        }
        held.lease_until = now + SignedDuration::from_secs(7_200);
        let kept = granted_lease(Some(&held), now, held.lease_until, mins(15));
        assert_eq!(kept.get(), SignedDuration::from_secs(7_200));
        // Under a second left is a second at least, which is less than was asked.
        held.lease_until = now + SignedDuration::from_millis(500);
        assert_eq!(
            granted_lease(Some(&held), now, held.lease_until, mins(15)),
            mins(15)
        );
    }

    #[test]
    fn a_renewal_never_shortens_a_longer_lease() {
        // The holder renewed for 2 hours at 00:00; its launcher's 15-minute renewal at 00:10
        // keeps the 02:00 end (GitHub #351), and one that reaches past it moves it.
        let p = LeasePolicy::default();
        let now = t("2026-11-24T00:10:00Z");
        let held = task(
            TaskState::InProgress(claim('a', 1, "2026-11-24T02:00:00Z")),
            1,
            None,
        );
        let not_ready = Readiness::NotReady(NotReady::Claimed {
            lease_until: t("2026-11-24T02:00:00Z"),
        });
        assert_eq!(
            decide_renewal(&tok('a'), &held, not_ready, now, &p),
            RenewDecision::Extend {
                until: t("2026-11-24T02:00:00Z")
            }
        );
        let day = LeasePolicy {
            lease: SignedDuration::from_hours(24),
            ..LeasePolicy::default()
        };
        assert_eq!(
            decide_renewal(&tok('a'), &held, not_ready, now, &day),
            RenewDecision::Extend {
                until: t("2026-11-25T00:10:00Z")
            }
        );
        // A stranger's renewal is still refused, however long the lease.
        assert_eq!(
            decide_renewal(&tok('b'), &held, not_ready, now, &p),
            RenewDecision::Lost(LeaseLost::HeldByAnother)
        );
    }

    #[test]
    fn an_expired_unreaped_lease_is_extended_while_the_task_could_be_claimed() {
        let p = LeasePolicy::default();
        let held = task(
            TaskState::InProgress(claim('a', 1, "2026-11-24T00:15:00Z")),
            1,
            None,
        );
        let takeover = Readiness::Ready(ClaimMode::TakeOverExpired);
        assert_eq!(
            decide_renewal(&tok('a'), &held, takeover, t(NOW), &p),
            RenewDecision::Extend {
                until: t(NOW) + p.lease
            }
        );
    }

    #[test]
    fn an_expired_claim_revives_only_if_nobody_claimed_since() {
        let p = LeasePolicy::default();
        assert_eq!(
            decide_renewal(&tok('a'), &reaped('a'), READY, t(NOW), &p),
            RenewDecision::Revive {
                until: t(NOW) + p.lease,
                last_claim: None
            }
        );
        // B claimed (epoch 2) and released: last_claim is now B's, so A's token is unknown.
        let after_b = task(TaskState::Open, 2, Some(last('b', 2, ClaimEnd::Released)));
        assert_eq!(
            decide_renewal(&tok('a'), &after_b, READY, t(NOW), &p),
            RenewDecision::Lost(LeaseLost::ClaimedSince)
        );
    }

    #[test]
    fn a_released_claim_is_dead() {
        let released = task(TaskState::Open, 1, Some(last('a', 1, ClaimEnd::Released)));
        assert_eq!(
            decide_renewal(&tok('a'), &released, READY, t(NOW), &LeasePolicy::default()),
            RenewDecision::Lost(LeaseLost::Released)
        );
    }

    #[test]
    fn an_expired_holder_whose_task_cant_be_claimed_is_refused_not_revived() {
        let p = LeasePolicy::default();
        let blocker_reopened = Readiness::NotReady(NotReady::WaitingOnBlockers { open: 1 });
        let lost = RenewDecision::Lost(LeaseLost::NoLongerClaimable {
            why: NotReady::WaitingOnBlockers { open: 1 },
        });
        let held = task(
            TaskState::InProgress(claim('a', 1, "2026-11-24T00:15:00Z")),
            1,
            None,
        );
        assert_eq!(
            decide_renewal(&tok('a'), &held, blocker_reopened, t(NOW), &p),
            lost
        );
        assert_eq!(
            decide_renewal(&tok('a'), &reaped('a'), blocker_reopened, t(NOW), &p),
            lost
        );
        for why in [NotReady::Blocked, NotReady::Closed] {
            assert_eq!(
                decide_renewal(
                    &tok('a'),
                    &reaped('a'),
                    Readiness::NotReady(why),
                    t(NOW),
                    &p
                ),
                RenewDecision::Lost(LeaseLost::NoLongerClaimable { why })
            );
        }
    }

    #[test]
    fn a_token_for_a_task_that_never_had_a_claim_is_unknown() {
        assert_eq!(
            decide_renewal(
                &tok('a'),
                &task(TaskState::Open, 0, None),
                READY,
                t(NOW),
                &LeasePolicy::default()
            ),
            RenewDecision::Lost(LeaseLost::UnknownToken)
        );
    }

    #[test]
    fn a_reaped_holder_can_still_close_and_a_stale_one_gets_lease_lost_not_a_rule_error() {
        let close = HolderAction::Close(Outcome::Done);
        let a = Credential::Token(tok('a'));
        // The reaper released A's lease while the Mac slept; nobody took the task.
        assert_eq!(
            decide_holder_action(close, &a, &reaped('a'), READY, t(NOW)),
            Ok(HolderDecision::Revive {
                to: Status::Closed,
                last_claim: Some(last('a', 1, ClaimEnd::Released))
            })
        );
        assert_eq!(
            decide_holder_action(HolderAction::Block, &a, &reaped('a'), READY, t(NOW)),
            Ok(HolderDecision::Revive {
                to: Status::Blocked,
                last_claim: Some(last('a', 1, ClaimEnd::Released))
            })
        );
        // A renewal revives the claim, which leaves `last_claim` empty: it was that
        // record.
        assert_eq!(
            decide_holder_action(HolderAction::Renew, &a, &reaped('a'), READY, t(NOW)),
            Ok(HolderDecision::Revive {
                to: Status::InProgress,
                last_claim: None
            })
        );
        assert_eq!(
            decide_holder_action(HolderAction::Release, &a, &reaped('a'), READY, t(NOW)),
            Ok(HolderDecision::ReleaseExpired {
                last_claim: last('a', 1, ClaimEnd::Released)
            })
        );
        // Someone else claimed and released it since, or closed it (which marks A's
        // claim released): exit 4, not exit 1.
        let after_b = task(TaskState::Open, 2, Some(last('b', 2, ClaimEnd::Released)));
        let closed = task(
            TaskState::Closed(crate::task::Closure {
                outcome: Outcome::Wontfix,
                report: None,
            }),
            1,
            Some(last('a', 1, ClaimEnd::Released)),
        );
        let not_claimable = Readiness::NotReady(NotReady::Closed);
        for (stale, readiness) in [(after_b, READY), (closed, not_claimable)] {
            for action in [
                close,
                HolderAction::Release,
                HolderAction::Block,
                HolderAction::Renew,
            ] {
                assert!(
                    matches!(
                        decide_holder_action(action, &a, &stale, readiness, t(NOW)),
                        Err(HolderRefusal::LeaseLost(_))
                    ),
                    "{action:?}"
                );
            }
        }
    }

    #[test]
    fn force_ends_another_agents_claim_as_a_block_or_any_close() {
        let live_claim = claim('a', 1, "2026-11-24T02:00:00Z");
        let released = LastClaim::of(&live_claim, ClaimEnd::Released);
        let held = task(TaskState::InProgress(live_claim), 1, None);
        let live = Readiness::NotReady(NotReady::Claimed {
            lease_until: t("2026-11-24T02:00:00Z"),
        });
        let holder: AgentId = "mac:a".parse().unwrap();
        assert_eq!(
            decide_holder_action(HolderAction::Block, &Credential::Force, &held, live, t(NOW)),
            Ok(HolderDecision::Force {
                to: Status::Blocked,
                holder: holder.clone(),
                last_claim: released.clone()
            })
        );
        // Every outcome, `done` included: `--force` takes the holder's place.
        for outcome in [
            Outcome::Done,
            Outcome::Wontfix,
            Outcome::Duplicate,
            Outcome::Superseded,
        ] {
            assert_eq!(
                decide_holder_action(
                    HolderAction::Close(outcome),
                    &Credential::Force,
                    &held,
                    live,
                    t(NOW)
                ),
                Ok(HolderDecision::Force {
                    to: Status::Closed,
                    holder: holder.clone(),
                    last_claim: released.clone()
                }),
                "{outcome:?}"
            );
        }
        for action in [HolderAction::Renew, HolderAction::Release] {
            assert!(matches!(
                decide_holder_action(action, &Credential::Force, &held, live, t(NOW)),
                Err(HolderRefusal::ForceNotAllowed { .. })
            ));
        }
        // Without token or force, a held task is refused as held (exit 3).
        assert_eq!(
            decide_holder_action(
                HolderAction::Block,
                &Credential::NoToken,
                &held,
                live,
                t(NOW)
            ),
            Err(HolderRefusal::HeldBy { holder })
        );
        // Unclaimed tasks need neither.
        assert_eq!(
            decide_holder_action(
                HolderAction::Close(Outcome::Wontfix),
                &Credential::NoToken,
                &task(TaskState::Open, 0, None),
                READY,
                t(NOW)
            ),
            Ok(HolderDecision::Apply {
                to: Status::Closed,
                last_claim: None
            })
        );
    }

    /// The task as the store leaves it after `decision`: the status the decision
    /// names, with the `last_claim` it carries.
    fn apply(task: &Task, decision: HolderDecision) -> Task {
        let (to, last_claim) = match decision {
            HolderDecision::Apply { to, last_claim }
            | HolderDecision::Revive { to, last_claim } => (to, last_claim),
            HolderDecision::Force { to, last_claim, .. } => (to, Some(last_claim)),
            HolderDecision::ReleaseExpired { last_claim } => (task.status(), Some(last_claim)),
            HolderDecision::Supersede { last_claim } => (Status::Closed, last_claim),
        };
        let state = match to {
            Status::Open => TaskState::Open,
            Status::Blocked => TaskState::Blocked(crate::task::Blocked {
                reason: "hung".into(),
                on: crate::task::BlockedOn::Person,
                since: t(NOW),
            }),
            Status::Closed => TaskState::Closed(crate::task::Closure {
                outcome: Outcome::Wontfix,
                report: None,
            }),
            Status::InProgress => panic!("no claim to restore in this helper"),
        };
        let mut parts = task.clone().into_parts();
        parts.state = state;
        parts.last_claim = last_claim;
        Task::new(parts).unwrap()
    }

    /// An `unblock` or a `reopen`, which leave `last_claim` alone.
    fn back_to_open(task: Task) -> Task {
        let mut parts = task.into_parts();
        parts.state = TaskState::Open;
        Task::new(parts).unwrap()
    }

    #[test]
    fn a_block_or_close_of_a_reaped_task_kills_its_token_for_good() {
        let p = LeasePolicy::default();
        let close = HolderAction::Close(Outcome::Wontfix);
        // Block then unblock, and close then reopen, with or without `--force`.
        for credential in [Credential::Force, Credential::NoToken] {
            for action in [HolderAction::Block, close] {
                let decision =
                    decide_holder_action(action, &credential, &reaped('a'), READY, t(NOW)).unwrap();
                assert!(
                    matches!(
                        &decision,
                        HolderDecision::Apply { last_claim: Some(l), .. }
                            if l.ended == ClaimEnd::Released && l.token == tok('a')
                    ),
                    "{credential:?} {action:?}: {decision:?}"
                );
                let open_again = back_to_open(apply(&reaped('a'), decision));
                assert_eq!(
                    decide_renewal(&tok('a'), &open_again, READY, t(NOW), &p),
                    RenewDecision::Lost(LeaseLost::Released),
                    "{credential:?} {action:?}"
                );
            }
        }
        // A block or close of a task whose last claim was already released, or that
        // never had one, keeps `last_claim` as it is.
        let released = task(TaskState::Open, 1, Some(last('a', 1, ClaimEnd::Released)));
        for t0 in [released, task(TaskState::Open, 0, None)] {
            let want = t0.last_claim().cloned();
            assert_eq!(
                decide_holder_action(
                    HolderAction::Block,
                    &Credential::NoToken,
                    &t0,
                    READY,
                    t(NOW)
                ),
                Ok(HolderDecision::Apply {
                    to: Status::Blocked,
                    last_claim: want
                })
            );
        }
    }

    #[test]
    fn force_block_then_unblock_takes_a_task_back_from_a_worker_whose_lease_lapsed() {
        let p = LeasePolicy::default();
        // The worker's Mac slept: its lease ran out, reaped or not yet.
        let lapsed = task(
            TaskState::InProgress(claim('a', 1, "2026-11-24T00:15:00Z")),
            1,
            None,
        );
        let takeover = Readiness::Ready(ClaimMode::TakeOverExpired);
        for (stale, readiness) in [(lapsed, takeover), (reaped('a'), READY)] {
            let decision = decide_holder_action(
                HolderAction::Block,
                &Credential::Force,
                &stale,
                readiness,
                t(NOW),
            )
            .unwrap();
            let taken_back = back_to_open(apply(&stale, decision));
            // The worker wakes and carries on: every call is "lease lost".
            assert_eq!(
                decide_renewal(&tok('a'), &taken_back, READY, t(NOW), &p),
                RenewDecision::Lost(LeaseLost::Released)
            );
            for action in [
                HolderAction::Close(Outcome::Done),
                HolderAction::Block,
                HolderAction::Release,
            ] {
                assert_eq!(
                    decide_holder_action(
                        action,
                        &Credential::Token(tok('a')),
                        &taken_back,
                        READY,
                        t(NOW)
                    ),
                    Err(HolderRefusal::LeaseLost(LeaseLost::Released)),
                    "{action:?}"
                );
            }
        }
    }

    #[test]
    fn force_closes_a_task_nobody_holds_as_done_and_kills_a_reaped_token() {
        let p = LeasePolicy::default();
        let done = HolderAction::Close(Outcome::Done);
        // The worker's PR merged and it died before closing: its lease expired,
        // reaped or not, or the task was never claimed, or it is blocked.
        let blocked = task(
            TaskState::Blocked(crate::task::Blocked {
                reason: "r".into(),
                on: crate::task::BlockedOn::Person,
                since: t(NOW),
            }),
            1,
            Some(last('a', 1, ClaimEnd::Released)),
        );
        for (unheld, readiness) in [
            (reaped('a'), READY),
            (task(TaskState::Open, 0, None), READY),
            (blocked, Readiness::NotReady(NotReady::Blocked)),
        ] {
            let decision =
                decide_holder_action(done, &Credential::Force, &unheld, readiness, t(NOW));
            let want = unheld.last_claim().map(|l| LastClaim {
                ended: ClaimEnd::Released,
                ..l.clone()
            });
            assert_eq!(
                decision,
                Ok(HolderDecision::Apply {
                    to: Status::Closed,
                    last_claim: want
                }),
                "{unheld:?}"
            );
            let reopened = back_to_open(apply(&unheld, decision.unwrap()));
            if unheld.last_claim().is_some() {
                assert_eq!(
                    decide_renewal(&tok('a'), &reopened, READY, t(NOW), &p),
                    RenewDecision::Lost(LeaseLost::Released)
                );
            }
        }
        // Without `--force`, done still needs a claim.
        assert_eq!(
            decide_holder_action(done, &Credential::NoToken, &reaped('a'), READY, t(NOW)),
            Err(HolderRefusal::Rule(RuleViolation::DoneNeedsClaim))
        );
    }

    #[test]
    fn a_holders_release_of_a_reaped_claim_kills_its_token() {
        let p = LeasePolicy::default();
        let a = Credential::Token(tok('a'));
        // rex-agent releases a dead worker's claim after the reaper ended it, and a
        // renewal already in flight arrives afterwards; so too when the task can't
        // be claimed now, since giving a claim up doesn't depend on that.
        let blocker_reopened = Readiness::NotReady(NotReady::WaitingOnBlockers { open: 1 });
        for readiness in [READY, blocker_reopened] {
            let decision =
                decide_holder_action(HolderAction::Release, &a, &reaped('a'), readiness, t(NOW))
                    .unwrap();
            let after = apply(&reaped('a'), decision);
            assert_eq!(after.status(), Status::Open);
            assert_eq!(after.last_claim(), Some(&last('a', 1, ClaimEnd::Released)));
            assert_eq!(
                decide_renewal(&tok('a'), &after, READY, t(NOW), &p),
                RenewDecision::Lost(LeaseLost::Released)
            );
        }
        // A token that matches nothing is still "lease lost".
        for (stale, why) in [
            (reaped('b'), LeaseLost::ClaimedSince),
            (task(TaskState::Open, 0, None), LeaseLost::UnknownToken),
        ] {
            assert_eq!(
                decide_holder_action(HolderAction::Release, &a, &stale, READY, t(NOW)),
                Err(HolderRefusal::LeaseLost(why))
            );
        }
    }

    #[test]
    fn a_holder_ending_its_own_claim_releases_it_and_a_renewal_keeps_last_claim() {
        let mine = claim('a', 2, "2026-11-24T02:00:00Z");
        let older = last('b', 1, ClaimEnd::Expired);
        let held = task(TaskState::InProgress(mine.clone()), 2, Some(older.clone()));
        let live = Readiness::NotReady(NotReady::Claimed {
            lease_until: mine.lease_until,
        });
        let a = Credential::Token(tok('a'));
        for (action, to) in [
            (HolderAction::Close(Outcome::Done), Status::Closed),
            (HolderAction::Block, Status::Blocked),
            (HolderAction::Release, Status::Open),
        ] {
            assert_eq!(
                decide_holder_action(action, &a, &held, live, t(NOW)),
                Ok(HolderDecision::Apply {
                    to,
                    last_claim: Some(LastClaim::of(&mine, ClaimEnd::Released))
                })
            );
        }
        assert_eq!(
            decide_holder_action(HolderAction::Renew, &a, &held, live, t(NOW)),
            Ok(HolderDecision::Apply {
                to: Status::InProgress,
                last_claim: Some(older)
            })
        );
    }

    #[test]
    fn an_expired_last_claim_from_an_older_epoch_is_claimed_since_not_revived() {
        // The task was claimed again (epoch 2) without that claim reaching last_claim:
        // the epoch guard alone stands between A's old token and a revive.
        let moved_on = task(TaskState::Open, 2, Some(last('a', 1, ClaimEnd::Expired)));
        assert_eq!(
            decide_renewal(&tok('a'), &moved_on, READY, t(NOW), &LeasePolicy::default()),
            RenewDecision::Lost(LeaseLost::ClaimedSince)
        );
        assert_eq!(
            decide_holder_action(
                HolderAction::Close(Outcome::Done),
                &Credential::Token(tok('a')),
                &moved_on,
                READY,
                t(NOW)
            ),
            Err(HolderRefusal::LeaseLost(LeaseLost::ClaimedSince))
        );
    }

    #[test]
    fn force_on_a_task_nobody_holds_follows_the_lifecycle_but_may_close_as_done() {
        let open = task(TaskState::Open, 0, None);
        assert_eq!(
            decide_holder_action(
                HolderAction::Close(Outcome::Done),
                &Credential::Force,
                &open,
                READY,
                t(NOW)
            ),
            Ok(HolderDecision::Apply {
                to: Status::Closed,
                last_claim: None
            })
        );
        assert_eq!(
            decide_holder_action(
                HolderAction::Block,
                &Credential::Force,
                &open,
                READY,
                t(NOW)
            ),
            Ok(HolderDecision::Apply {
                to: Status::Blocked,
                last_claim: None
            })
        );
        let closed = task(
            TaskState::Closed(crate::task::Closure {
                outcome: Outcome::Wontfix,
                report: None,
            }),
            0,
            None,
        );
        assert_eq!(
            decide_holder_action(
                HolderAction::Block,
                &Credential::Force,
                &closed,
                Readiness::NotReady(NotReady::Closed),
                t(NOW)
            ),
            Err(HolderRefusal::Rule(RuleViolation::NotAllowedFrom {
                action: Action::Block,
                from: Status::Closed
            }))
        );
    }

    #[test]
    fn a_holder_repeating_its_claim_on_its_own_expired_lease_is_refused_once_it_cant_be_claimed() {
        let mine = claim('a', 1, "2026-11-24T00:15:00Z");
        let facts = ReadinessFacts {
            run_step: None,
            spawn_round: crate::SpawnRound::None,
            status: Status::InProgress,
            kind: TaskKind::Task,
            claim: Some(&mine),
            blocker_statuses: &[Status::Open],
            defer_until: None,
            parent_defer_until: None,
            now: t(NOW),
        };
        let holder: AgentId = "mac:a".parse().unwrap();
        assert_eq!(
            decide_claim(&holder, &facts, None),
            ClaimDecision::Refuse(NotReady::WaitingOnBlockers { open: 1 })
        );
        // While the lease is live, the holder gets its claim back whatever the blockers.
        let live = ReadinessFacts {
            now: t("2026-11-24T00:10:00Z"),
            ..facts
        };
        assert_eq!(
            decide_claim(&holder, &live, None),
            ClaimDecision::AlreadyYours
        );
    }

    #[test]
    fn a_holder_repeating_its_claim_on_its_own_expired_lease_keeps_its_token() {
        let mine = claim('a', 1, "2026-11-24T00:15:00Z");
        let facts = ReadinessFacts {
            run_step: None,
            spawn_round: crate::SpawnRound::None,
            status: Status::InProgress,
            kind: TaskKind::Task,
            claim: Some(&mine),
            blocker_statuses: &[],
            defer_until: None,
            parent_defer_until: None,
            now: t(NOW),
        };
        let holder: AgentId = "mac:a".parse().unwrap();
        let other: AgentId = "mac:b".parse().unwrap();
        // assess alone says TakeOverExpired, which would mint a new token and kill A's.
        assert_eq!(assess(&facts), Readiness::Ready(ClaimMode::TakeOverExpired));
        assert_eq!(
            decide_claim(&holder, &facts, None),
            ClaimDecision::AlreadyYours
        );
        assert_eq!(
            decide_claim(&other, &facts, None),
            ClaimDecision::Take {
                mode: ClaimMode::TakeOverExpired,
                last_claim: Some(LastClaim::of(&mine, ClaimEnd::Expired))
            }
        );
    }

    #[test]
    fn a_claim_decides_last_claim_a_takeover_moves_the_old_claim_there_as_expired() {
        let other: AgentId = "mac:b".parse().unwrap();
        let older = last('c', 1, ClaimEnd::Released);
        let open = ReadinessFacts {
            run_step: None,
            spawn_round: crate::SpawnRound::None,
            status: Status::Open,
            kind: TaskKind::Task,
            claim: None,
            blocker_statuses: &[],
            defer_until: None,
            parent_defer_until: None,
            now: t(NOW),
        };
        // A fresh claim keeps the last claim as it was, released or expired.
        for kept in [
            None,
            Some(older.clone()),
            Some(last('c', 1, ClaimEnd::Expired)),
        ] {
            assert_eq!(
                decide_claim(&other, &open, kept.as_ref()),
                ClaimDecision::Take {
                    mode: ClaimMode::Fresh,
                    last_claim: kept.clone()
                }
            );
        }
        // A takeover replaces it with the claim it ends, as expired, at the expiry
        // instant too.
        let mine = claim('a', 2, NOW);
        let lapsed = ReadinessFacts {
            run_step: None,
            spawn_round: crate::SpawnRound::None,
            status: Status::InProgress,
            claim: Some(&mine),
            ..open
        };
        assert_eq!(
            decide_claim(&other, &lapsed, Some(&older)),
            ClaimDecision::Take {
                mode: ClaimMode::TakeOverExpired,
                last_claim: Some(LastClaim::of(&mine, ClaimEnd::Expired))
            }
        );
    }

    #[test]
    fn the_reaper_ends_a_lease_at_its_end_and_moves_it_to_last_claim_as_expired() {
        let mine = claim('a', 2, NOW);
        let held = task(
            TaskState::InProgress(mine.clone()),
            2,
            Some(last('c', 1, ClaimEnd::Released)),
        );
        let ends = ExpiryDecision::Expire {
            to: Status::Open,
            holder: mine.agent.clone(),
            last_claim: LastClaim::of(&mine, ClaimEnd::Expired),
        };
        // At `lease_until` and after, the lease has run out.
        assert_eq!(decide_expiry(&held, t(NOW)), ends);
        assert_eq!(decide_expiry(&held, t("2026-11-24T02:00:00Z")), ends);
        // A moment before, it is live: a renewal committed after the reaper looked.
        assert_eq!(
            decide_expiry(&held, t("2026-11-24T00:59:59.999Z")),
            ExpiryDecision::Keep
        );
        // Nobody holds the task: released, closed or reaped since.
        for unheld in [reaped('a'), task(TaskState::Open, 0, None)] {
            assert_eq!(decide_expiry(&unheld, t(NOW)), ExpiryDecision::Keep);
        }
    }

    /// The task as the store leaves it after an expiry: `open`, with the
    /// `last_claim` the decision carries and its `claim_epoch` as it was. A task the
    /// decision keeps is left as it is.
    fn apply_expiry(task: &Task, decision: &ExpiryDecision) -> Task {
        match decision {
            ExpiryDecision::Expire { last_claim, .. } => {
                let mut parts = task.clone().into_parts();
                parts.state = TaskState::Open;
                parts.last_claim = Some(last_claim.clone());
                Task::new(parts).unwrap()
            }
            ExpiryDecision::Supersede { last_claim, .. } => {
                let mut parts = task.clone().into_parts();
                parts.state = TaskState::Closed(crate::Closure {
                    outcome: Outcome::Superseded,
                    report: None,
                });
                parts.last_claim = Some(last_claim.clone());
                Task::new(parts).unwrap()
            }
            ExpiryDecision::Keep => task.clone(),
        }
    }

    #[test]
    fn void_round_release_and_expiry_end_the_claim_permanently() {
        let held = task(TaskState::InProgress(claim('a', 1, NOW)), 1, None);
        let void = Readiness::NotReady(NotReady::VoidRound);
        let token = Credential::Token(tok('a'));
        let released =
            decide_holder_action(HolderAction::Release, &token, &held, void, t(NOW)).unwrap();
        assert!(
            matches!(released, HolderDecision::Supersede { last_claim: Some(last) } if last.ended == ClaimEnd::Released)
        );
        for decision in [decide_expiry(&held, t(NOW)), decide_expire_all(&held)] {
            let closed = apply_expiry(&held, &expiry_for_round(decision, SpawnRound::Void));
            assert_eq!(
                closed.state().closure().unwrap().outcome,
                Outcome::Superseded
            );
            assert!(matches!(
                check_holder(&tok('a'), &closed, void, t(NOW)),
                Holding::Lost(_)
            ));
        }
    }

    #[test]
    fn expire_all_ends_a_live_lease_as_expired_and_its_holder_can_revive_it() {
        let p = LeasePolicy::default();
        // The lease runs to 02:00, an hour after NOW: the reaper keeps it.
        let mine = claim('a', 2, "2026-11-24T02:00:00Z");
        let held = task(
            TaskState::InProgress(mine.clone()),
            2,
            Some(last('c', 1, ClaimEnd::Released)),
        );
        assert_eq!(decide_expiry(&held, t(NOW)), ExpiryDecision::Keep);
        let decision = decide_expire_all(&held);
        // The claim replaces the older last claim, as expired.
        assert_eq!(
            decision,
            ExpiryDecision::Expire {
                to: Status::Open,
                holder: mine.agent.clone(),
                last_claim: LastClaim::of(&mine, ClaimEnd::Expired),
            }
        );
        let after = apply_expiry(&held, &decision);
        assert_eq!(after.claim_epoch(), held.claim_epoch());
        // A worker still alive renews with its token and gets its claim back.
        assert_eq!(
            decide_renewal(&tok('a'), &after, READY, t(NOW), &p),
            RenewDecision::Revive {
                until: t(NOW) + p.lease,
                last_claim: None
            }
        );
        // Unless another agent claimed the task first (epoch 3, then released).
        let mut parts = after.into_parts();
        parts.claim_epoch = epoch(3);
        parts.last_claim = Some(last('b', 3, ClaimEnd::Released));
        let claimed_since = Task::new(parts).unwrap();
        assert_eq!(
            decide_renewal(&tok('a'), &claimed_since, READY, t(NOW), &p),
            RenewDecision::Lost(LeaseLost::ClaimedSince)
        );
    }

    #[test]
    fn expire_all_ends_a_lapsed_lease_as_the_reaper_would() {
        // Run out before NOW, and exactly at NOW (`lease_until == now`).
        for until in ["2026-11-24T00:15:00Z", NOW] {
            let held = task(TaskState::InProgress(claim('a', 1, until)), 1, None);
            let reaper = decide_expiry(&held, t(NOW));
            assert!(matches!(reaper, ExpiryDecision::Expire { .. }), "{until}");
            assert_eq!(decide_expire_all(&held), reaper, "{until}");
        }
    }

    #[test]
    fn expire_all_keeps_every_task_nobody_holds() {
        let blocked = task(
            TaskState::Blocked(crate::task::Blocked {
                reason: "r".into(),
                on: crate::task::BlockedOn::Person,
                since: t(NOW),
            }),
            1,
            Some(last('a', 1, ClaimEnd::Released)),
        );
        let closed = task(
            TaskState::Closed(crate::task::Closure {
                outcome: Outcome::Done,
                report: None,
            }),
            1,
            Some(last('a', 1, ClaimEnd::Released)),
        );
        // Never claimed; reaped, so revivable already; released; blocked; closed.
        for unheld in [
            task(TaskState::Open, 0, None),
            reaped('a'),
            task(TaskState::Open, 1, Some(last('a', 1, ClaimEnd::Released))),
            blocked,
            closed,
        ] {
            assert_eq!(
                decide_expire_all(&unheld),
                ExpiryDecision::Keep,
                "{unheld:?}"
            );
        }
    }

    /// A fixed-seed xorshift64* generator, for the property tests.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u32) -> u32 {
            u32::try_from(self.next() % u64::from(n)).unwrap()
        }
        fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
            xs[usize::try_from(self.below(u32::try_from(xs.len()).unwrap())).unwrap()]
        }
    }

    /// Any task the invariants allow: every status, a claim epoch of 0 to 5, a
    /// lease that ended long before `NOW`, at it, or runs on past it, and a
    /// last claim of any end from any earlier epoch, or none.
    fn any_task(rng: &mut Rng) -> Task {
        let e = rng.below(6);
        let state = match rng.below(4) {
            0 => TaskState::Open,
            1 if e > 0 => TaskState::InProgress(Claim {
                agent: rng.pick(&["mac:a", "debian:b"]).parse().unwrap(),
                token: tok(rng.pick(&['a', 'b', 'c'])),
                epoch: epoch(e),
                claimed_at: t("2026-11-24T00:00:00Z"),
                lease_until: t(NOW)
                    + SignedDuration::from_secs(i64::from(rng.below(7)) * 600 - 1800),
                lease: None,
            }),
            1 | 2 => TaskState::Blocked(crate::task::Blocked {
                reason: "r".into(),
                on: crate::task::BlockedOn::External,
                since: t(NOW),
            }),
            _ => TaskState::Closed(crate::task::Closure {
                outcome: rng.pick(&[Outcome::Done, Outcome::Wontfix]),
                report: None,
            }),
        };
        // A last claim's epoch is before a live claim's, or at most the task's.
        let newest = if state.claim().is_some() { e - 1 } else { e };
        let last_claim = (newest > 0 && rng.below(3) > 0).then(|| {
            last(
                rng.pick(&['a', 'b', 'c']),
                1 + rng.below(newest),
                rng.pick(&[ClaimEnd::Expired, ClaimEnd::Released]),
            )
        });
        task(state, e, last_claim)
    }

    #[test]
    fn expire_all_ends_a_claim_if_and_only_if_it_is_held_and_never_changes_an_unheld_task() {
        let p = LeasePolicy::default();
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut held, mut live) = (0, 0);
        for _ in 0..10_000 {
            let before = any_task(&mut rng);
            let decision = decide_expire_all(&before);
            match (before.claim(), &decision) {
                (
                    Some(c),
                    ExpiryDecision::Expire {
                        to,
                        holder,
                        last_claim,
                    },
                ) => {
                    held += 1;
                    live += usize::from(!c.is_expired(t(NOW)));
                    assert_eq!(*to, Status::Open, "{before:?}");
                    assert_eq!(*holder, c.agent, "{before:?}");
                    assert_eq!(
                        *last_claim,
                        LastClaim::of(c, ClaimEnd::Expired),
                        "{before:?}"
                    );
                    let after = apply_expiry(&before, &decision);
                    assert_eq!(after.claim_epoch(), before.claim_epoch(), "{before:?}");
                    // The holder, if alive, revives its claim by renewing.
                    assert!(
                        matches!(
                            decide_renewal(&c.token, &after, READY, t(NOW), &p),
                            RenewDecision::Revive { .. }
                        ),
                        "{before:?}"
                    );
                }
                (None, ExpiryDecision::Keep) => {
                    assert_eq!(apply_expiry(&before, &decision), before);
                }
                _ => panic!("{before:?}: {decision:?}"),
            }
            // Whatever the reaper ends, expire-all ends the same way.
            if let e @ ExpiryDecision::Expire { .. } = decide_expiry(&before, t(NOW)) {
                assert_eq!(decision, e, "{before:?}");
            }
        }
        // The generator reached held tasks, live leases among them, and unheld ones.
        assert!(
            held > 1000 && live > 500 && held < 9000,
            "{held} held, {live} live"
        );
    }

    #[test]
    fn an_edit_is_refused_only_while_another_agent_holds_the_task() {
        let me: AgentId = "mac:a".parse().unwrap();
        let other: AgentId = "debian:b".parse().unwrap();
        let live = task(
            TaskState::InProgress(claim('a', 1, "2026-11-24T02:00:00Z")),
            1,
            None,
        );
        // The holder edits its own task; another agent is refused, unless it forces.
        assert_eq!(decide_edit(&me, EditGuard::RespectClaim, &live), Ok(()));
        assert_eq!(
            decide_edit(&other, EditGuard::RespectClaim, &live),
            Err(EditRefusal::HeldBy { holder: me.clone() })
        );
        assert_eq!(decide_edit(&other, EditGuard::Force, &live), Ok(()));
        // Nobody holds an open, blocked or closed task, whatever its last claim.
        for unheld in [
            task(TaskState::Open, 0, None),
            task(TaskState::Open, 1, Some(last('a', 1, ClaimEnd::Expired))),
            task(
                TaskState::Closed(crate::task::Closure {
                    outcome: Outcome::Done,
                    report: None,
                }),
                1,
                Some(last('a', 1, ClaimEnd::Released)),
            ),
        ] {
            assert_eq!(
                decide_edit(&other, EditGuard::RespectClaim, &unheld),
                Ok(()),
                "{unheld:?}"
            );
        }
    }

    #[test]
    fn an_unreaped_claim_whose_lease_ran_out_still_refuses_another_agents_edit() {
        let other: AgentId = "debian:b".parse().unwrap();
        // The lease ended long before now, and the reaper hasn't ended the claim.
        let lapsed = task(
            TaskState::InProgress(claim('a', 1, "2026-11-24T00:00:01Z")),
            1,
            None,
        );
        assert!(lapsed.claim().unwrap().is_expired(t(NOW)));
        assert_eq!(
            decide_edit(&other, EditGuard::RespectClaim, &lapsed),
            Err(EditRefusal::HeldBy {
                holder: "mac:a".parse().unwrap()
            })
        );
        assert_eq!(decide_edit(&other, EditGuard::Force, &lapsed), Ok(()));
    }

    #[test]
    fn an_edit_is_refused_if_and_only_if_another_agent_holds_the_task_without_force() {
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        let (mut refused, mut allowed_held) = (0, 0);
        for _ in 0..10_000 {
            let task = any_task(&mut rng);
            let editor: AgentId = rng.pick(&["mac:a", "debian:b"]).parse().unwrap();
            let guard = rng.pick(&[EditGuard::RespectClaim, EditGuard::Force]);
            let decision = decide_edit(&editor, guard, &task);
            match task.claim() {
                Some(c) if c.agent != editor && guard == EditGuard::RespectClaim => {
                    refused += 1;
                    assert_eq!(
                        decision,
                        Err(EditRefusal::HeldBy {
                            holder: c.agent.clone()
                        }),
                        "{task:?}"
                    );
                }
                held => {
                    allowed_held += usize::from(held.is_some());
                    assert_eq!(decision, Ok(()), "{task:?} by {editor} with {guard:?}");
                }
            }
        }
        // The generator reached both refusals and held tasks that were let through.
        assert!(
            refused > 500 && allowed_held > 500,
            "{refused} refused, {allowed_held} held and allowed"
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
        for lost in [
            LeaseLost::HeldByAnother,
            LeaseLost::ClaimedSince,
            LeaseLost::UnknownToken,
            LeaseLost::Released,
        ] {
            let json = serde_json::to_string(&lost).unwrap();
            assert_eq!(serde_json::from_str::<LeaseLost>(&json).unwrap(), lost);
        }
    }

    #[test]
    fn leases_are_humantime_text_within_bounds() {
        let l: Lease = "15m".parse().unwrap();
        assert_eq!(l.get(), SignedDuration::from_mins(15));
        assert_eq!(serde_json::to_string(&l).unwrap(), r#""15m""#);
        assert_eq!(serde_json::from_str::<Lease>(r#""15m""#).unwrap(), l);
        assert_eq!(l.to_string(), "15m");
        assert_eq!("1s".parse::<Lease>().map(Lease::get), Ok(Lease::MIN));
        assert_eq!("0s".parse::<Lease>(), Err(LeaseError::TooShort));
        assert_eq!("-5m".parse::<Lease>(), Err(LeaseError::TooShort));
        assert_eq!("25h".parse::<Lease>(), Err(LeaseError::TooLong));
        assert_eq!("soon".parse::<Lease>(), Err(LeaseError::NotADuration));
    }

    #[test]
    fn a_partial_leases_table_takes_the_defaults() {
        let p: LeasePolicy = serde_json::from_str(r#"{"lease":"PT20M"}"#).unwrap();
        assert_eq!(p.lease, SignedDuration::from_mins(20));
        assert_eq!(p.reaper_interval, LeasePolicy::default().reaper_interval);
    }

    #[test]
    fn warn_before_falls_back_to_configured_renew_every() {
        let default = LeasePolicy::default();
        assert_eq!(default.warn_before(), LeasePolicy::DEFAULT_WARN_BEFORE);
        assert_eq!(default.warn_before(), LeasePolicy::DEFAULT_RENEW_EVERY);

        let custom_renew = LeasePolicy {
            renew_every: SignedDuration::from_mins(3),
            warn_before: None,
            ..default
        };
        assert_eq!(custom_renew.warn_before(), SignedDuration::from_mins(3));
        assert_ne!(custom_renew.warn_before(), LeasePolicy::DEFAULT_WARN_BEFORE);

        let explicit = LeasePolicy {
            renew_every: SignedDuration::from_mins(3),
            warn_before: Some(SignedDuration::from_mins(4)),
            ..default
        };
        assert_eq!(explicit.warn_before(), SignedDuration::from_mins(4));
    }

    #[test]
    fn a_lost_lease_says_why() {
        let why = |lost: LeaseLost| lost.to_string();
        assert_eq!(
            why(LeaseLost::HeldByAnother),
            "another agent holds the task"
        );
        assert_eq!(why(LeaseLost::ClaimedSince), "the task was claimed since");
        assert_eq!(
            why(LeaseLost::UnknownToken),
            "the token matches no claim of the task"
        );
        assert_eq!(why(LeaseLost::Released), "the claim was released");
        assert_eq!(
            why(LeaseLost::NoLongerClaimable {
                why: NotReady::Blocked
            }),
            "the task can't be claimed any more: blocked"
        );
    }
}
