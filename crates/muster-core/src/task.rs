//! Tasks (docs/data-model.md) and the invariants that tie their fields together.

use std::collections::BTreeSet;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, ClaimEpoch, ClaimToken, TaskId};

/// What sort of work a task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskKind {
    /// Ordinary work.
    #[default]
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

/// How urgent a task is, from 0 (urgent) to 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Priority(u8);

impl Priority {
    /// The most urgent priority.
    pub const URGENT: Self = Self(0);
    /// The priority a task gets when none is given.
    pub const DEFAULT: Self = Self(2);
    /// The least urgent priority.
    pub const LOWEST: Self = Self(4);

    /// The priority as a number from 0 to 4.
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl Default for Priority {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A priority outside 0 to 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("priority {0} is outside 0 to 4")]
pub struct PriorityOutOfRange(pub u8);

impl TryFrom<u8> for Priority {
    type Error = PriorityOutOfRange;
    fn try_from(n: u8) -> Result<Self, PriorityOutOfRange> {
        if n <= Self::LOWEST.0 {
            Ok(Self(n))
        } else {
            Err(PriorityOutOfRange(n))
        }
    }
}

impl From<Priority> for u8 {
    fn from(p: Priority) -> Self {
        p.0
    }
}

/// A task's status (docs/lifecycle.md). Readiness isn't a status: it is computed
/// ([`crate::assess`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Waiting for an agent; ready when every blocker is closed and it isn't deferred.
    #[default]
    Open,
    /// Claimed by an agent, which holds a lease.
    InProgress,
    /// Waiting on something Muster can't see: a person, a review, an outside service.
    Blocked,
    /// Finished, with an outcome.
    Closed,
}

impl Status {
    /// Whether a task in this status holds a claim. Only `in_progress` does.
    pub const fn holds_claim(self) -> bool {
        matches!(self, Self::InProgress)
    }

    /// Whether a blocker in this status still blocks its dependants. Only `closed`
    /// clears a blocker, whatever the outcome.
    pub const fn is_blocking(self) -> bool {
        !matches!(self, Self::Closed)
    }
}

/// How a task was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The work was done.
    Done,
    /// It won't be done.
    Wontfix,
    /// Another task covers it; a `duplicates` edge points there.
    Duplicate,
    /// A later task replaced it.
    Superseded,
}

impl Outcome {
    /// Whether a task can be closed this way without a claim (docs/lifecycle.md):
    /// every outcome except `done`.
    pub const fn closes_without_claim(self) -> bool {
        !matches!(self, Self::Done)
    }
}

/// What a blocked task waits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedOn {
    /// A person's answer or action.
    Person,
    /// Another task, outside the `blocks` graph (for example in another tracker).
    Task,
    /// Anything outside: a review, a service, hardware.
    External,
}

/// Why and since when a task is blocked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocked {
    /// The reason, in the blocker's words.
    pub reason: String,
    /// What it waits on.
    pub on: BlockedOn,
    /// When it was blocked.
    pub since: Timestamp,
}

/// A live claim: who holds the task, with which token and epoch, until when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// The holder.
    pub agent: AgentId,
    /// The secret the holder presents to renew, release or close.
    pub token: ClaimToken,
    /// The task's claim epoch when this claim was made.
    pub epoch: ClaimEpoch,
    /// When the claim was made.
    pub claimed_at: Timestamp,
    /// When the lease runs out unless renewed.
    pub lease_until: Timestamp,
}

impl Claim {
    /// Whether the lease has run out at `now`. A lease is live up to, but not at,
    /// `lease_until`.
    pub fn is_expired(&self, now: Timestamp) -> bool {
        now >= self.lease_until
    }
}

/// The claim a task had before its lease expired or was released, kept so the old
/// holder can renew if nobody claimed the task since (ADR 0003).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastClaim {
    /// The former holder.
    pub agent: AgentId,
    /// The former holder's token.
    pub token: ClaimToken,
    /// The epoch of that claim.
    pub epoch: ClaimEpoch,
}

/// A task's title: 1 to 200 characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Title(String);

/// A title that is empty or longer than 200 characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TitleError {
    /// The title is empty or only whitespace.
    #[error("title is empty")]
    Empty,
    /// The title is longer than 200 characters.
    #[error("title is longer than 200 characters")]
    TooLong,
}

impl Title {
    /// The longest title allowed, in characters.
    pub const MAX_CHARS: usize = 200;

    /// Validates a title.
    ///
    /// # Errors
    /// When the title is empty or too long.
    pub fn new(s: impl Into<String>) -> Result<Self, TitleError> {
        let s = s.into();
        if s.trim().is_empty() {
            return Err(TitleError::Empty);
        }
        if s.chars().count() > Self::MAX_CHARS {
            return Err(TitleError::TooLong);
        }
        Ok(Self(s))
    }

    /// The title's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Title {
    type Error = TitleError;
    fn try_from(s: String) -> Result<Self, TitleError> {
        Self::new(s)
    }
}

impl From<Title> for String {
    fn from(t: Title) -> Self {
        t.0
    }
}

/// A task record's revision, bumped by every write. Writing it is what makes
/// conflicting transactions conflict (docs/concurrency.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Revision(u32);

impl Revision {
    /// A new task's revision.
    pub const FIRST: Self = Self(1);

    /// The next revision, or `None` past `u32::MAX`.
    #[must_use]
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }

    /// The number.
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// A task as stored (docs/data-model.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    /// `uwb-17`.
    pub id: TaskId,
    /// The title.
    pub title: Title,
    /// The brief.
    pub body: String,
    /// What sort of work it is.
    pub kind: TaskKind,
    /// How urgent it is.
    pub priority: Priority,
    /// Where it is in its lifecycle.
    pub status: Status,
    /// Free labels.
    pub labels: BTreeSet<String>,
    /// Acceptance criteria, each a line the worker must satisfy.
    pub acceptance: Vec<String>,
    /// Files the work is expected to touch, as hints.
    pub files: Vec<String>,
    /// The live claim; present exactly when `status` is `in_progress`.
    pub claim: Option<Claim>,
    /// The claim before the last expiry or release.
    pub last_claim: Option<LastClaim>,
    /// How many times the task has been claimed.
    pub claim_epoch: ClaimEpoch,
    /// Why it is blocked; present exactly when `status` is `blocked`.
    pub blocked: Option<Blocked>,
    /// Hidden from `ready` until this time.
    pub defer_until: Option<Timestamp>,
    /// How it was closed; present exactly when `status` is `closed`.
    pub outcome: Option<Outcome>,
    /// The closing report.
    pub report: Option<String>,
    /// The record's revision.
    pub rev: Revision,
    /// When it was created.
    pub created_at: Timestamp,
    /// When it last changed.
    pub updated_at: Timestamp,
}

/// A task record whose fields contradict each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InvariantViolation {
    /// `in_progress` without a claim, or a claim on any other status.
    #[error("status and claim disagree")]
    StatusAndClaim,
    /// `blocked` without a reason, or a reason on any other status.
    #[error("status and blocked reason disagree")]
    StatusAndBlocked,
    /// `closed` without an outcome, or an outcome on any other status.
    #[error("status and outcome disagree")]
    StatusAndOutcome,
    /// A claim whose epoch isn't the task's current epoch.
    #[error("claim epoch differs from the task's epoch")]
    ClaimEpoch,
}

impl Task {
    /// Checks the invariants that tie a task's fields together (docs/data-model.md,
    /// "Rules the schema can't express"). `musterd` checks every task it writes.
    ///
    /// # Errors
    /// The first invariant the record breaks.
    pub fn check_invariants(&self) -> Result<(), InvariantViolation> {
        if self.status.holds_claim() != self.claim.is_some() {
            return Err(InvariantViolation::StatusAndClaim);
        }
        if (self.status == Status::Blocked) != self.blocked.is_some() {
            return Err(InvariantViolation::StatusAndBlocked);
        }
        if (self.status == Status::Closed) != self.outcome.is_some() {
            return Err(InvariantViolation::StatusAndOutcome);
        }
        if let Some(claim) = &self.claim
            && claim.epoch != self.claim_epoch
        {
            return Err(InvariantViolation::ClaimEpoch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_accepts_0_to_4_only() {
        assert_eq!(Priority::try_from(4).map(Priority::get), Ok(4));
        assert_eq!(Priority::try_from(5), Err(PriorityOutOfRange(5)));
    }

    #[test]
    fn only_closed_clears_a_blocker_and_only_in_progress_holds_a_claim() {
        for s in [Status::Open, Status::InProgress, Status::Blocked] {
            assert!(s.is_blocking(), "{s:?}");
        }
        assert!(!Status::Closed.is_blocking());
        assert!(Status::InProgress.holds_claim());
        assert!(!Status::Blocked.holds_claim());
    }

    #[test]
    fn a_lease_ends_at_lease_until() {
        let t0: Timestamp = "2026-11-24T00:00:00Z".parse().unwrap();
        let claim = Claim {
            agent: "mac:w1".parse().unwrap(),
            token: ClaimToken::from_hex("0".repeat(64)).unwrap(),
            epoch: ClaimEpoch::NEVER.next().unwrap(),
            claimed_at: t0,
            lease_until: t0 + jiff::SignedDuration::from_mins(15),
        };
        assert!(!claim.is_expired(t0 + jiff::SignedDuration::from_secs(899)));
        assert!(claim.is_expired(claim.lease_until));
    }

    #[test]
    fn titles_are_1_to_200_characters() {
        assert_eq!(Title::new("  "), Err(TitleError::Empty));
        assert!(Title::new("é".repeat(200)).is_ok());
        assert_eq!(Title::new("é".repeat(201)), Err(TitleError::TooLong));
    }
}
