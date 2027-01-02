//! A task's display status: the state a supervisor reasons with, worked out from the record
//! (docs/ui/DESIGN.md, section 3). Muster stores four statuses; which of the open tasks are
//! ready needs the readiness rule, so the server works these out for `GET
//! /v1/projects/{key}/graph`.

use core::fmt;

use serde::{Deserialize, Serialize};

use crate::readiness::{Readiness, ReadinessFacts, assess};
use crate::task::{BlockedOn, Status};

/// The state a supervisor reasons with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DisplayStatus {
    /// In progress, whether or not its lease has run out.
    Claimed,
    /// Blocked on a person.
    OnPerson,
    /// Open, and [`assess`] calls it ready.
    Ready,
    /// Open and not ready, for any reason but its own deferral: an open blocker, its parent's
    /// deferral, a procedure's step. An open epic is always waiting, since none is ever ready.
    Waiting,
    /// Open, with its own deferral still to come.
    Deferred,
    /// Blocked on a task or something external.
    Blocked,
    /// Closed.
    Closed,
}

impl fmt::Display for DisplayStatus {
    /// Its wire name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Claimed => "claimed",
            Self::OnPerson => "on_person",
            Self::Ready => "ready",
            Self::Waiting => "waiting",
            Self::Deferred => "deferred",
            Self::Blocked => "blocked",
            Self::Closed => "closed",
        })
    }
}

impl DisplayStatus {
    /// Every display status.
    pub const ALL: [Self; 7] = [
        Self::Claimed,
        Self::OnPerson,
        Self::Ready,
        Self::Waiting,
        Self::Deferred,
        Self::Blocked,
        Self::Closed,
    ];

    /// The frontier of a project's work: what is being done, what could be, and what waits on
    /// a person.
    pub const FRONTIER: [Self; 3] = [Self::Claimed, Self::OnPerson, Self::Ready];

    /// The display status as far as the status says it: whether an open task is ready or deferred
    /// hasn't been judged, so it is `waiting`, whatever it is.
    pub const fn unjudged(status: Status, blocked_on: Option<BlockedOn>) -> Self {
        match (status, blocked_on) {
            (Status::Closed, _) => Self::Closed,
            (Status::InProgress, _) => Self::Claimed,
            (Status::Blocked, Some(BlockedOn::Person)) => Self::OnPerson,
            (Status::Blocked, _) => Self::Blocked,
            (Status::Open, _) => Self::Waiting,
        }
    }

    /// The display status of the task that `facts` are of, which waits on `blocked_on` when
    /// it is blocked.
    pub fn of(facts: &ReadinessFacts<'_>, blocked_on: Option<BlockedOn>) -> Self {
        match facts.status {
            Status::Closed => Self::Closed,
            Status::InProgress => Self::Claimed,
            Status::Blocked if blocked_on == Some(BlockedOn::Person) => Self::OnPerson,
            Status::Blocked => Self::Blocked,
            Status::Open if facts.defer_until.is_some_and(|until| until > facts.now) => {
                Self::Deferred
            }
            Status::Open => match assess(facts) {
                Readiness::Ready(_) => Self::Ready,
                Readiness::NotReady(_) => Self::Waiting,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};

    use super::*;
    use crate::readiness::SpawnRound;
    use crate::task::TaskKind;

    fn facts(status: Status, blockers: &[Status]) -> ReadinessFacts<'_> {
        ReadinessFacts {
            run_step: None,
            spawn_round: SpawnRound::None,
            status,
            kind: TaskKind::Task,
            claim: None,
            blocker_statuses: blockers,
            defer_until: None,
            parent_defer_until: None,
            now: Timestamp::UNIX_EPOCH,
        }
    }

    #[test]
    fn it_is_written_by_its_wire_name() {
        for status in DisplayStatus::ALL {
            let wire = serde_json::to_value(status).unwrap();
            assert_eq!(wire, serde_json::Value::String(status.to_string()));
        }
    }

    #[test]
    fn each_state_has_its_display_status() {
        use DisplayStatus as D;
        let now = Timestamp::UNIX_EPOCH;
        let later = now + SignedDuration::from_secs(1);
        let open = facts(Status::Open, &[]);
        for (facts, on, want) in [
            (open, None, D::Ready),
            (facts(Status::Open, &[Status::Closed]), None, D::Ready),
            (facts(Status::Open, &[Status::Blocked]), None, D::Waiting),
            (
                ReadinessFacts {
                    kind: TaskKind::Epic,
                    ..open
                },
                None,
                D::Waiting,
            ),
            (
                ReadinessFacts {
                    parent_defer_until: Some(later),
                    ..open
                },
                None,
                D::Waiting,
            ),
            // Its own deferral is said before what blocks it, and ends at its instant.
            (
                ReadinessFacts {
                    defer_until: Some(later),
                    ..facts(Status::Open, &[Status::Open])
                },
                None,
                D::Deferred,
            ),
            (
                ReadinessFacts {
                    defer_until: Some(now),
                    ..open
                },
                None,
                D::Ready,
            ),
            (facts(Status::InProgress, &[]), None, D::Claimed),
            (
                facts(Status::Blocked, &[]),
                Some(BlockedOn::Person),
                D::OnPerson,
            ),
            (
                facts(Status::Blocked, &[]),
                Some(BlockedOn::Task),
                D::Blocked,
            ),
            (
                facts(Status::Blocked, &[]),
                Some(BlockedOn::External),
                D::Blocked,
            ),
            (facts(Status::Closed, &[]), None, D::Closed),
        ] {
            assert_eq!(D::of(&facts, on), want, "{facts:?} on {on:?}");
        }
    }
}
