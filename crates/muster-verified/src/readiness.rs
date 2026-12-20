//! Verified task readiness assessment, mirroring `muster_core::readiness`.

use vstd::prelude::*;

use crate::types::{Claim, ClaimMode, Status, TaskKind, TimestampMs};

verus! {

/// The facts readiness depends on, gathered in one snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadinessFacts<'a> {
    /// The task's status.
    pub status: Status,
    /// The task's kind: an epic is never ready.
    pub kind: TaskKind,
    /// The task's live claim, if any.
    pub claim: Option<Claim>,
    /// The status of every task that `blocks` this one.
    pub blocker_statuses: &'a [Status],
    /// The task's own deferral.
    pub defer_until: Option<TimestampMs>,
    /// Its direct parent's deferral, if it has a parent.
    pub parent_defer_until: Option<TimestampMs>,
    /// `musterd`'s clock.
    pub now: TimestampMs,
}

impl ReadinessFacts<'_> {
    /// Spec invariant that `muster_core::Task` maintains when constructing facts:
    /// `status` and `claim` agree (`InProgress` iff a claim is present).
    pub open spec fn well_formed(self) -> bool {
        self.status.spec_holds_claim() == self.claim.is_some()
    }
}

/// Why a task can't be claimed now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotReady {
    /// Claimed, and the lease is live.
    Claimed {
        /// When the lease runs out.
        lease_until: TimestampMs,
    },
    /// Status `Blocked`.
    Blocked,
    /// Status `Closed`.
    Closed,
    /// Some blockers aren't closed.
    WaitingOnBlockers {
        /// How many.
        open: usize,
    },
    /// Deferred.
    Deferred {
        /// Until when.
        until: TimestampMs,
    },
    /// Its parent is deferred.
    ParentDeferred {
        /// Until when.
        until: TimestampMs,
    },
    /// An epic: never ready.
    Epic,
    /// `InProgress` without a claim.
    Inconsistent,
}

/// Whether a task can be claimed now, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Readiness {
    /// It can be claimed, in this mode.
    Ready(ClaimMode),
    /// It can't.
    NotReady(NotReady),
}

/// Spec count of blocking statuses in a sequence.
pub open spec fn spec_count_blocking(statuses: Seq<Status>) -> nat
    decreases statuses.len(),
{
    if statuses.len() == 0 {
        0
    } else {
        let rest = spec_count_blocking(statuses.drop_last());
        if statuses.last().spec_is_blocking() {
            rest + 1
        } else {
            rest
        }
    }
}

/// Lemma: the count of blocking statuses is bounded by the sequence length.
pub proof fn lemma_count_blocking_le_len(statuses: Seq<Status>)
    ensures
        spec_count_blocking(statuses) <= statuses.len(),
    decreases statuses.len(),
{
    if statuses.len() > 0 {
        lemma_count_blocking_le_len(statuses.drop_last());
    }
}

/// Spec version of `assess`.
pub open spec fn spec_assess(f: ReadinessFacts<'_>) -> Readiness {
    let mode_res: Result<ClaimMode, NotReady> = match (f.status, f.claim) {
        (Status::Open, _) => Ok(ClaimMode::Fresh),
        (Status::InProgress, Some(c)) => {
            if c.spec_is_expired(f.now) {
                Ok(ClaimMode::TakeOverExpired)
            } else {
                Err(NotReady::Claimed {
                    lease_until: c.lease_until,
                })
            }
        }
        (Status::InProgress, None) => Err(NotReady::Inconsistent),
        (Status::Blocked, _) => Err(NotReady::Blocked),
        (Status::Closed, _) => Err(NotReady::Closed),
    };
    match mode_res {
        Err(why) => Readiness::NotReady(why),
        Ok(mode) => {
            if f.kind == TaskKind::Epic {
                Readiness::NotReady(NotReady::Epic)
            } else {
                let open = spec_count_blocking(f.blocker_statuses@);
                if open > 0 {
                    Readiness::NotReady(NotReady::WaitingOnBlockers { open: open as usize })
                } else {
                    match f.defer_until {
                        Some(until) if until.0 > f.now.0 => {
                            Readiness::NotReady(NotReady::Deferred { until })
                        }
                        _ => match f.parent_defer_until {
                            Some(until) if until.0 > f.now.0 => {
                                Readiness::NotReady(NotReady::ParentDeferred { until })
                            }
                            _ => Readiness::Ready(mode),
                        },
                    }
                }
            }
        }
    }
}

/// Decides whether a task can be claimed now.
pub fn assess(f: &ReadinessFacts<'_>) -> (out: Readiness)
    ensures
        out == spec_assess(*f),
        // An in-progress task with a live lease is never ready.
        forall|c: Claim|
            f.status == Status::InProgress && f.claim == Some(c) && !c.spec_is_expired(f.now) ==> (
                out == Readiness::NotReady(NotReady::Claimed { lease_until: c.lease_until })
            ),
{
    let mode = match (f.status, f.claim) {
        (Status::Open, _) => ClaimMode::Fresh,
        (Status::InProgress, Some(c)) => {
            if c.is_expired(f.now) {
                ClaimMode::TakeOverExpired
            } else {
                return Readiness::NotReady(NotReady::Claimed {
                    lease_until: c.lease_until,
                });
            }
        }
        (Status::InProgress, None) => return Readiness::NotReady(NotReady::Inconsistent),
        (Status::Blocked, _) => return Readiness::NotReady(NotReady::Blocked),
        (Status::Closed, _) => return Readiness::NotReady(NotReady::Closed),
    };
    if matches!(f.kind, TaskKind::Epic) {
        return Readiness::NotReady(NotReady::Epic);
    }
    let mut open: usize = 0;
    let mut i: usize = 0;
    while i < f.blocker_statuses.len()
        invariant
            0 <= i <= f.blocker_statuses.len(),
            open <= i,
            open as nat == spec_count_blocking(f.blocker_statuses@.subrange(0, i as int)),
        decreases f.blocker_statuses.len() - i,
    {
        proof {
            let prefix = f.blocker_statuses@.subrange(0, (i + 1) as int);
            assert(prefix.drop_last() =~= f.blocker_statuses@.subrange(0, i as int));
            assert(prefix.last() == f.blocker_statuses@[i as int]);
        }
        if f.blocker_statuses[i].is_blocking() {
            open += 1;
        }
        i += 1;
    }
    proof {
        assert(f.blocker_statuses@.subrange(0, f.blocker_statuses.len() as int)
            =~= f.blocker_statuses@);
        lemma_count_blocking_le_len(f.blocker_statuses@);
    }
    if open > 0 {
        return Readiness::NotReady(NotReady::WaitingOnBlockers { open });
    }
    match f.defer_until {
        Some(until) if until.0 > f.now.0 => {
            return Readiness::NotReady(NotReady::Deferred { until });
        }
        _ => {}
    }
    match f.parent_defer_until {
        Some(until) if until.0 > f.now.0 => {
            return Readiness::NotReady(NotReady::ParentDeferred { until });
        }
        _ => {}
    }
    Readiness::Ready(mode)
}

} // verus!
