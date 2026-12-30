//! Whether a task can be claimed now (docs/lifecycle.md, docs/concurrency.md claim
//! step 1). `ready` lists exactly the tasks [`assess`] calls ready.

use core::fmt;
use std::collections::BTreeSet;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::lifecycle::ClaimMode;
use crate::task::{Claim, Status, TaskKind};
use crate::{AgentId, StepKind};

/// The status of the round a spawned task serves, read alongside the task.
#[derive(Debug, Clone, Copy, Default)]
pub enum SpawnRound<'a> {
    /// An ordinary task.
    #[default]
    None,
    /// The run still awaits this round.
    Live {
        /// The authors excluded from claiming it, if the definition excludes authors.
        excluded_authors: Option<&'a BTreeSet<AgentId>>,
    },
    /// The run no longer awaits this task.
    Void,
}

/// The facts readiness depends on, gathered by the store in one snapshot.
#[derive(Debug, Clone, Copy)]
pub struct ReadinessFacts<'a> {
    /// The current step kind of a live run, if any.
    pub run_step: Option<StepKind>,
    /// The state of the round this task serves.
    pub spawn_round: SpawnRound<'a>,
    /// The task's status.
    pub status: Status,
    /// The task's kind: an epic is never ready.
    pub kind: TaskKind,
    /// The task's live claim, if any.
    pub claim: Option<&'a Claim>,
    /// The status of every task that `blocks` this one.
    pub blocker_statuses: &'a [Status],
    /// The task's own deferral.
    pub defer_until: Option<Timestamp>,
    /// Its parent's deferral, if it has a parent. Only the direct parent's deferral
    /// counts, not a grandparent's.
    pub parent_defer_until: Option<Timestamp>,
    /// `musterd`'s clock.
    pub now: Timestamp,
}

/// Why a task can't be claimed now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "because")]
#[non_exhaustive]
pub enum NotReady {
    /// Claimed, and the lease is live.
    Claimed {
        /// When the lease runs out.
        lease_until: Timestamp,
    },
    /// Status `blocked`.
    Blocked,
    /// Status `closed`.
    Closed,
    /// Some blockers aren't closed.
    WaitingOnBlockers {
        /// How many.
        open: usize,
    },
    /// Deferred.
    Deferred {
        /// Until when.
        until: Timestamp,
    },
    /// Its parent is deferred.
    ParentDeferred {
        /// Until when.
        until: Timestamp,
    },
    /// An epic: epics are never ready, never handed out by a claim with no id, and
    /// are closed by hand.
    Epic,
    /// A live run is waiting at a non-work step.
    ProcedureWaiting,
    /// The round a spawned task serves is void.
    VoidRound,
    /// The definition excludes the claimant as an author.
    ProcedureAuthor,
    /// The record breaks an invariant (`in_progress` without a claim), so it is
    /// never handed out; `musterd` reports it.
    Inconsistent,
}

impl fmt::Display for NotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Claimed { lease_until } => write!(f, "claimed until {lease_until}"),
            Self::Blocked => f.write_str("blocked"),
            Self::Closed => f.write_str("closed"),
            Self::WaitingOnBlockers { open } => write!(f, "waiting on {open} open blockers"),
            Self::Deferred { until } => write!(f, "deferred until {until}"),
            Self::ParentDeferred { until } => write!(f, "its parent is deferred until {until}"),
            Self::Epic => f.write_str("an epic"),
            Self::ProcedureWaiting => f.write_str("its procedure is waiting at a non-work step"),
            Self::VoidRound => f.write_str("its round is void"),
            Self::ProcedureAuthor => f.write_str("an author can't audit its own work"),
            Self::Inconsistent => f.write_str("in_progress without a claim"),
        }
    }
}

/// Whether a task can be claimed now, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "readiness", content = "detail")]
#[must_use]
pub enum Readiness {
    /// It can be claimed, in this mode.
    Ready(ClaimMode),
    /// It can't.
    NotReady(NotReady),
}

/// Decides whether a task can be claimed now.
pub fn assess(f: &ReadinessFacts<'_>) -> Readiness {
    if matches!(f.spawn_round, SpawnRound::Void) {
        return Readiness::NotReady(NotReady::VoidRound);
    }
    let mode = match (f.status, f.claim) {
        (Status::Open, _) => ClaimMode::Fresh,
        (Status::InProgress, Some(c)) if c.is_expired(f.now) => ClaimMode::TakeOverExpired,
        (Status::InProgress, Some(c)) => {
            return Readiness::NotReady(NotReady::Claimed {
                lease_until: c.lease_until,
            });
        }
        // An in_progress task without a claim breaks an invariant; it is never
        // handed out, and no lease end is made up for it (rule 10).
        (Status::InProgress, None) => return Readiness::NotReady(NotReady::Inconsistent),
        (Status::Blocked, _) => return Readiness::NotReady(NotReady::Blocked),
        (Status::Closed, _) => return Readiness::NotReady(NotReady::Closed),
    };
    if f.kind == TaskKind::Epic {
        return Readiness::NotReady(NotReady::Epic);
    }
    if f.run_step.is_some_and(|kind| kind != StepKind::Work) {
        return Readiness::NotReady(NotReady::ProcedureWaiting);
    }
    let open = f
        .blocker_statuses
        .iter()
        .filter(|s| s.is_blocking())
        .count();
    if open > 0 {
        return Readiness::NotReady(NotReady::WaitingOnBlockers { open });
    }
    if let Some(until) = f.defer_until.filter(|u| *u > f.now) {
        return Readiness::NotReady(NotReady::Deferred { until });
    }
    if let Some(until) = f.parent_defer_until.filter(|u| *u > f.now) {
        return Readiness::NotReady(NotReady::ParentDeferred { until });
    }
    Readiness::Ready(mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{ClaimEpoch, ClaimToken};
    use jiff::SignedDuration;

    fn now() -> Timestamp {
        "2026-11-24T12:00:00Z".parse().unwrap()
    }

    fn facts<'a>(
        status: Status,
        claim: Option<&'a Claim>,
        blockers: &'a [Status],
    ) -> ReadinessFacts<'a> {
        ReadinessFacts {
            run_step: None,
            spawn_round: crate::SpawnRound::None,
            status,
            kind: TaskKind::Task,
            claim,
            blocker_statuses: blockers,
            defer_until: None,
            parent_defer_until: None,
            now: now(),
        }
    }

    fn claim_until(until: Timestamp) -> Claim {
        Claim {
            agent: "mac:w1".parse().unwrap(),
            token: ClaimToken::from_hex("1".repeat(64)).unwrap(),
            epoch: ClaimEpoch::NEVER.next().unwrap(),
            claimed_at: until - SignedDuration::from_mins(15),
            lease_until: until,
            lease: None,
        }
    }

    #[test]
    fn procedure_readiness_and_author_exclusion_are_distinct() {
        let mut task = facts(Status::Open, None, &[]);
        for kind in [
            StepKind::Check,
            StepKind::Decision,
            StepKind::Record,
            StepKind::Task,
        ] {
            task.run_step = Some(kind);
            assert_eq!(
                assess(&task),
                Readiness::NotReady(NotReady::ProcedureWaiting)
            );
        }
        task.run_step = Some(StepKind::Work);
        assert_eq!(assess(&task), Readiness::Ready(ClaimMode::Fresh));
        task.run_step = None;
        let author = "mac:author".parse().unwrap();
        let authors = BTreeSet::from([author]);
        task.spawn_round = SpawnRound::Live {
            excluded_authors: Some(&authors),
        };
        assert_eq!(assess(&task), Readiness::Ready(ClaimMode::Fresh));
        assert_eq!(
            crate::decide_claim(authors.first().unwrap(), &task, None),
            crate::ClaimDecision::Refuse(NotReady::ProcedureAuthor)
        );
        task.spawn_round = SpawnRound::Void;
        assert_eq!(assess(&task), Readiness::NotReady(NotReady::VoidRound));
    }

    #[test]
    fn open_with_closed_blockers_is_ready() {
        assert_eq!(
            assess(&facts(Status::Open, None, &[Status::Closed])),
            Readiness::Ready(ClaimMode::Fresh)
        );
    }

    #[test]
    fn any_blocker_that_isnt_closed_blocks() {
        for b in [Status::Open, Status::InProgress, Status::Blocked] {
            assert_eq!(
                assess(&facts(Status::Open, None, &[Status::Closed, b])),
                Readiness::NotReady(NotReady::WaitingOnBlockers { open: 1 }),
                "{b:?}"
            );
        }
    }

    #[test]
    fn an_expired_lease_can_be_taken_over_at_its_end_instant_not_before() {
        let at_end = claim_until(now());
        assert_eq!(
            assess(&facts(Status::InProgress, Some(&at_end), &[])),
            Readiness::Ready(ClaimMode::TakeOverExpired)
        );
        let live = claim_until(now() + SignedDuration::from_secs(1));
        assert!(matches!(
            assess(&facts(Status::InProgress, Some(&live), &[])),
            Readiness::NotReady(NotReady::Claimed { .. })
        ));
    }

    #[test]
    fn in_progress_without_a_claim_is_reported_as_inconsistent_not_given_a_made_up_lease() {
        assert_eq!(
            assess(&facts(Status::InProgress, None, &[])),
            Readiness::NotReady(NotReady::Inconsistent)
        );
    }

    #[test]
    fn an_open_epic_is_never_ready() {
        let mut f = facts(Status::Open, None, &[]);
        f.kind = TaskKind::Epic;
        assert_eq!(assess(&f), Readiness::NotReady(NotReady::Epic));
    }

    #[test]
    fn deferral_ends_at_its_instant_and_a_deferred_parent_hides_the_child() {
        let mut f = facts(Status::Open, None, &[]);
        f.defer_until = Some(now());
        assert_eq!(assess(&f), Readiness::Ready(ClaimMode::Fresh));
        let until = now() + SignedDuration::from_hours(1);
        f.defer_until = Some(until);
        assert_eq!(
            assess(&f),
            Readiness::NotReady(NotReady::Deferred { until })
        );
        f.defer_until = None;
        f.parent_defer_until = Some(now());
        assert_eq!(assess(&f), Readiness::Ready(ClaimMode::Fresh));
        f.parent_defer_until = Some(until);
        assert!(matches!(
            assess(&f),
            Readiness::NotReady(NotReady::ParentDeferred { .. })
        ));
    }

    #[test]
    fn a_task_that_isnt_ready_says_why() {
        let until = now();
        for (why, text) in [
            (
                NotReady::Claimed { lease_until: until },
                "claimed until 2026-11-24T12:00:00Z",
            ),
            (NotReady::Blocked, "blocked"),
            (
                NotReady::WaitingOnBlockers { open: 2 },
                "waiting on 2 open blockers",
            ),
            (
                NotReady::ParentDeferred { until },
                "its parent is deferred until 2026-11-24T12:00:00Z",
            ),
        ] {
            assert_eq!(why.to_string(), text);
        }
    }
}
