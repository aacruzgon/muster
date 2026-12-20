//! Verified domain primitives and task lifecycle rules, mirroring `muster-core`
//! without `jiff`, `String`, or `serde`.

use vstd::prelude::*;

verus! {

/// An opaque agent identifier (maps from `muster_core::AgentId`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentId(pub u64);

/// An opaque claim token (maps from `muster_core::ClaimToken`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimToken(pub u64);

/// Counts a task's claims; every new claim increments it (ADR 0003).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimEpoch(pub u32);

impl ClaimEpoch {
    /// A task that has never been claimed.
    pub const NEVER: Self = Self(0);
}

/// A point in time as signed Unix milliseconds (maps from `jiff::Timestamp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimestampMs(pub i64);

/// A signed duration in milliseconds (maps from `jiff::SignedDuration`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DurationMs(pub i64);

/// What sort of work a task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    /// Ordinary work.
    Task,
    /// Something broken.
    Bug,
    /// A parent of subtasks.
    Epic,
    /// Upkeep with no user-visible change.
    Chore,
    /// A question to answer.
    Question,
}

/// A task's status (`docs/lifecycle.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Waiting for an agent.
    Open,
    /// Claimed by an agent under a lease.
    InProgress,
    /// Waiting on something Muster can't see.
    Blocked,
    /// Finished, with an outcome.
    Closed,
}

impl Status {
    /// Spec predicate: whether a task in this status holds a claim.
    pub open spec fn spec_holds_claim(self) -> bool {
        match self {
            Self::InProgress => true,
            _ => false,
        }
    }

    /// Whether a task in this status holds a claim. Only `InProgress` does.
    pub const fn holds_claim(self) -> (out: bool)
        ensures
            out == self.spec_holds_claim(),
    {
        match self {
            Self::InProgress => true,
            Self::Open | Self::Blocked | Self::Closed => false,
        }
    }

    /// Spec predicate: whether a blocker in this status still blocks its dependants.
    pub open spec fn spec_is_blocking(self) -> bool {
        match self {
            Self::Closed => false,
            _ => true,
        }
    }

    /// Whether a blocker in this status still blocks its dependants. Only `Closed` clears it.
    pub const fn is_blocking(self) -> (out: bool)
        ensures
            out == self.spec_is_blocking(),
    {
        match self {
            Self::Closed => false,
            Self::Open | Self::InProgress | Self::Blocked => true,
        }
    }
}

/// How a task was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The work was done.
    Done,
    /// It won't be done.
    Wontfix,
    /// Another task covers it.
    Duplicate,
    /// A later task replaced it.
    Superseded,
}

impl Outcome {
    /// Spec predicate: whether a task can be closed this way without a claim.
    pub open spec fn spec_closes_without_claim(self) -> bool {
        match self {
            Self::Done => false,
            _ => true,
        }
    }

    /// Whether a task can be closed this way without a claim: every outcome except `Done`.
    pub const fn closes_without_claim(self) -> (out: bool)
        ensures
            out == self.spec_closes_without_claim(),
    {
        match self {
            Self::Done => false,
            Self::Wontfix | Self::Duplicate | Self::Superseded => true,
        }
    }
}

/// How a claim takes its task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimMode {
    /// The task is `Open`: nothing is taken over.
    Fresh,
    /// The task is `InProgress` with an expired, unreaped lease.
    TakeOverExpired,
}

/// Something that changes a task's status, or could.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Take the task.
    Claim(ClaimMode),
    /// Extend a lease, or revive an expired one.
    Renew,
    /// Give the task back.
    Release,
    /// The reaper ends a lease that ran out.
    Expire,
    /// Finish the task.
    Close(Outcome),
    /// Wait on something Muster can't see.
    Block,
    /// Stop waiting.
    Unblock,
    /// Undo a close.
    Reopen,
    /// Hide the task from `ready` until a date, or clear that.
    Defer,
    /// Change fields other than status.
    Edit,
}

/// An action the lifecycle doesn't allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleViolation {
    /// The action isn't allowed from this status.
    NotAllowedFrom {
        /// The action attempted.
        action: Action,
        /// The task's status.
        from: Status,
    },
    /// Closing as `Done` needs a claim or `--force`.
    DoneNeedsClaim,
}

/// Spec version of `transition`.
pub open spec fn spec_transition(from: Status, action: Action) -> Result<Status, RuleViolation> {
    match (action, from) {
        (Action::Claim(ClaimMode::Fresh), Status::Open)
        | (Action::Renew, Status::Open)
        | (Action::Claim(ClaimMode::TakeOverExpired), Status::InProgress)
        | (Action::Renew, Status::InProgress) => Ok(Status::InProgress),
        (Action::Release, Status::InProgress)
        | (Action::Expire, Status::InProgress)
        | (Action::Unblock, Status::Blocked)
        | (Action::Reopen, Status::Closed)
        | (Action::Defer, Status::Open) => Ok(Status::Open),
        (Action::Close(_), Status::InProgress) => Ok(Status::Closed),
        (Action::Close(outcome), Status::Open) | (Action::Close(outcome), Status::Blocked) => {
            if outcome.spec_closes_without_claim() {
                Ok(Status::Closed)
            } else {
                Err(RuleViolation::DoneNeedsClaim)
            }
        }
        (Action::Block, Status::Open) | (Action::Block, Status::InProgress) => Ok(Status::Blocked),
        (Action::Edit, s) => Ok(s),
        (action, from) => Err(RuleViolation::NotAllowedFrom { action, from }),
    }
}

/// The status a task moves to when `action` is applied to it in status `from`.
///
/// # Errors
/// Returns the [`RuleViolation`] broken when `action` is not allowed from `from`.
pub fn transition(from: Status, action: Action) -> (out: Result<Status, RuleViolation>)
    ensures
        out == spec_transition(from, action),
{
    match (action, from) {
        (Action::Claim(ClaimMode::Fresh) | Action::Renew, Status::Open)
        | (Action::Claim(ClaimMode::TakeOverExpired) | Action::Renew, Status::InProgress) => {
            Ok(Status::InProgress)
        }
        (Action::Release | Action::Expire, Status::InProgress)
        | (Action::Unblock, Status::Blocked)
        | (Action::Reopen, Status::Closed)
        | (Action::Defer, Status::Open) => Ok(Status::Open),
        (Action::Close(_), Status::InProgress) => Ok(Status::Closed),
        (Action::Close(outcome), Status::Open | Status::Blocked) => {
            if outcome.closes_without_claim() {
                Ok(Status::Closed)
            } else {
                Err(RuleViolation::DoneNeedsClaim)
            }
        }
        (Action::Block, Status::Open | Status::InProgress) => Ok(Status::Blocked),
        (Action::Edit, s) => Ok(s),
        (action, from) => Err(RuleViolation::NotAllowedFrom { action, from }),
    }
}

/// How a claim ended. Only an expired claim can be revived by its holder; a released one is dead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimEnd {
    /// The lease ran out: the reaper or `expire-all` ended it, or a new claim took it over.
    Expired,
    /// The claim was given up: released, closed, blocked, or ended by `--force`.
    Released,
}

/// A live claim: who holds the task, with which token and epoch, until when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
    /// The holder.
    pub agent: AgentId,
    /// The secret the holder presents to renew, release, close, or block.
    pub token: ClaimToken,
    /// The task's claim epoch when this claim was made.
    pub epoch: ClaimEpoch,
    /// When the claim was taken or last revived.
    pub claimed_at: TimestampMs,
    /// When the lease runs out unless renewed.
    pub lease_until: TimestampMs,
}

impl Claim {
    /// Spec predicate: whether the lease has run out at `now`.
    /// A lease is live up to, but not at, `lease_until`.
    pub open spec fn spec_is_expired(self, now: TimestampMs) -> bool {
        now.0 >= self.lease_until.0
    }

    /// Whether the lease has run out at `now`. A lease is live up to, but not at, `lease_until`.
    pub const fn is_expired(&self, now: TimestampMs) -> (out: bool)
        ensures
            out == self.spec_is_expired(now),
    {
        now.0 >= self.lease_until.0
    }
}

/// The claim a task had before it ended (ADR 0003).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastClaim {
    /// The former holder.
    pub agent: AgentId,
    /// The former holder's token.
    pub token: ClaimToken,
    /// The epoch of that claim.
    pub epoch: ClaimEpoch,
    /// How it ended.
    pub ended: ClaimEnd,
}

impl LastClaim {
    /// Spec constructor: the record a claim leaves behind when it ends.
    pub open spec fn spec_of(claim: Claim, ended: ClaimEnd) -> Self {
        Self {
            agent: claim.agent,
            token: claim.token,
            epoch: claim.epoch,
            ended,
        }
    }

    /// The record a claim leaves behind when it ends.
    pub const fn of(claim: &Claim, ended: ClaimEnd) -> (out: Self)
        ensures
            out == Self::spec_of(*claim, ended),
    {
        Self {
            agent: claim.agent,
            token: claim.token,
            epoch: claim.epoch,
            ended,
        }
    }
}

/// The lease-relevant projection of a `muster_core::Task`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskSnapshot {
    /// The task's status.
    pub status: Status,
    /// The live claim, if `status == Status::InProgress`.
    pub claim: Option<Claim>,
    /// The claim before the current one, or the last one if none is live.
    pub last_claim: Option<LastClaim>,
    /// How many times the task has been claimed.
    pub claim_epoch: ClaimEpoch,
}

impl TaskSnapshot {
    /// Spec invariant mirroring `muster_core::Task::new` and `TaskState`:
    /// - Only `InProgress` holds a claim (`status.holds_claim() == claim.is_some()`).
    /// - A live claim's epoch equals `claim_epoch` and is non-zero.
    /// - A `last_claim`'s epoch is strictly before a live claim's epoch, or at most `claim_epoch`
    ///   when none is live.
    pub open spec fn well_formed(self) -> bool {
        &&& (self.status.spec_holds_claim() == self.claim.is_some())
        &&& match self.claim {
            Some(c) => c.epoch == self.claim_epoch && c.epoch.0 != 0,
            None => true,
        }
        &&& match self.last_claim {
            Some(l) => match self.claim {
                Some(_) => l.epoch.0 < self.claim_epoch.0,
                None => l.epoch.0 <= self.claim_epoch.0,
            },
            None => true,
        }
    }
}

} // verus!
