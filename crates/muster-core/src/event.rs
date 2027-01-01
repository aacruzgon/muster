//! The append-only history (docs/data-model.md). Commit order across tasks comes
//! from the change feed (ADR 0004); within one task, from the task's revision, which
//! each event records ([`HistoryPosition`]).

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, EventId, TaskId};
use crate::task::Revision;

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventVerb {
    /// A task was created.
    Created,
    /// Fields other than status changed.
    Edited,
    /// A task was claimed.
    Claimed,
    /// An expired claim was restored to its holder by a renewal (ADR 0003): the
    /// task went back to `in_progress` with the same token and epoch.
    Revived,
    /// A claim was given back.
    Released,
    /// The reaper ended a lease, or a claim took over an expired one.
    Expired,
    /// A task was closed.
    Closed,
    /// A task was blocked.
    Blocked,
    /// A task was unblocked.
    Unblocked,
    /// A closed task was reopened.
    Reopened,
    /// A task was deferred.
    Deferred,
    /// An edge was added.
    Linked,
    /// An edge was removed.
    Unlinked,
    /// A note was added.
    NoteAdded,
    /// A procedure started.
    ProcedureStarted,
    /// Step evidence was recorded without moving the run.
    StepReported,
    /// A step passed.
    StepPassed,
    /// A step failed.
    StepFailed,
    /// A step was reset or retried.
    StepReset,
    /// An out-of-order fact breached a gate.
    StepBreached,
    /// A run was detached.
    ProcedureDetached,
    /// A run was abandoned.
    ProcedureEnded,
    /// A decision was raised.
    DecisionRaised,
    /// A decision was answered.
    DecisionAnswered,
    /// A task got another place in the plan, or the root another epic
    /// (docs/living-roadmap.md, "What happens to a plan").
    Placed,
}

impl EventVerb {
    /// Every verb, in the order the enum declares them.
    pub const ALL: [Self; 25] = [
        Self::Created,
        Self::Edited,
        Self::Claimed,
        Self::Revived,
        Self::Released,
        Self::Expired,
        Self::Closed,
        Self::Blocked,
        Self::Unblocked,
        Self::Reopened,
        Self::Deferred,
        Self::Linked,
        Self::Unlinked,
        Self::NoteAdded,
        Self::ProcedureStarted,
        Self::StepReported,
        Self::StepPassed,
        Self::StepFailed,
        Self::StepReset,
        Self::StepBreached,
        Self::ProcedureDetached,
        Self::ProcedureEnded,
        Self::DecisionRaised,
        Self::DecisionAnswered,
        Self::Placed,
    ];

    /// The verb as the wire and the schema spell it: its serde name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Edited => "edited",
            Self::Claimed => "claimed",
            Self::Revived => "revived",
            Self::Released => "released",
            Self::Expired => "expired",
            Self::Closed => "closed",
            Self::Blocked => "blocked",
            Self::Unblocked => "unblocked",
            Self::Reopened => "reopened",
            Self::Deferred => "deferred",
            Self::Linked => "linked",
            Self::Unlinked => "unlinked",
            Self::NoteAdded => "note_added",
            Self::ProcedureStarted => "procedure_started",
            Self::StepReported => "step_reported",
            Self::StepPassed => "step_passed",
            Self::StepFailed => "step_failed",
            Self::StepReset => "step_reset",
            Self::StepBreached => "step_breached",
            Self::ProcedureDetached => "procedure_detached",
            Self::ProcedureEnded => "procedure_ended",
            Self::DecisionRaised => "decision_raised",
            Self::DecisionAnswered => "decision_answered",
            Self::Placed => "placed",
        }
    }

    /// What the event's `after` records whole, whatever changed. Every verb is in one arm, so a
    /// new one doesn't compile until it says which.
    const fn records(self) -> Records {
        match self {
            Self::Created
            | Self::Claimed
            | Self::Revived
            | Self::Released
            | Self::Expired
            | Self::Closed
            | Self::Blocked
            | Self::Unblocked
            | Self::Reopened => Records::Status,
            Self::ProcedureStarted
            | Self::StepReported
            | Self::StepPassed
            | Self::StepFailed
            | Self::StepReset
            | Self::StepBreached
            | Self::ProcedureDetached
            | Self::ProcedureEnded => Records::Run,
            Self::DecisionRaised | Self::DecisionAnswered => Records::Decisions,
            Self::Edited | Self::Deferred | Self::Linked | Self::Unlinked | Self::NoteAdded => {
                Records::Nothing
            }
            Self::Placed => Records::Place,
        }
    }

    /// Whether the event records the status its change left the task in, as its
    /// `after.status`. The event archive keeps each task's newest such event, whatever its
    /// age (docs/backup-and-recovery.md, "Event retention"); the schema's `append_only`
    /// guard and `muster-store`'s selection list the same verbs.
    #[must_use]
    pub const fn records_status(self) -> bool {
        matches!(self.records(), Records::Status)
    }

    /// Whether the event records where the task's procedure run stands, as its `after`'s
    /// `step`, `round` and `ended`. The archive keeps each task's newest one too.
    #[must_use]
    pub const fn records_run(self) -> bool {
        matches!(self.records(), Records::Run)
    }

    /// Whether the event records which decisions the task holds, and which are answered, as
    /// its `after.decisions`. The archive keeps each task's newest one too.
    #[must_use]
    pub const fn records_decisions(self) -> bool {
        matches!(self.records(), Records::Decisions)
    }

    /// Whether the event records where its change left the task in the plan, as its `after`'s
    /// `parent` and `rank`, neither of them for a root, which is under nothing. The archive
    /// keeps each task's newest one too.
    #[must_use]
    pub const fn records_place(self) -> bool {
        matches!(self.records(), Records::Place)
    }
}

/// What an event's `after` records whole ([`EventVerb::records`]).
enum Records {
    Status,
    Run,
    Decisions,
    Place,
    Nothing,
}

/// Something `musterd` does on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SystemActor {
    /// The lease reaper.
    Reaper,
    /// `musterd admin`: migrations, restores, `expire-all`.
    Admin,
}

/// Who made a change.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Actor {
    /// An agent, by id.
    Agent(AgentId),
    /// `musterd` itself.
    System(SystemActor),
}

/// One change, as recorded in the `event` table. Named apart from the SSE event of
/// `/v1/stream` (rule 12). `before` and `after` never carry a claim token: a claim
/// appears as its agent, epoch and lease end only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// The event's record id.
    pub id: EventId,
    /// The task it concerns, if any, and where it falls in that task's history.
    pub task: Option<EventTask>,
    /// Who made it.
    pub actor: Actor,
    /// What happened.
    pub verb: EventVerb,
    /// The changed fields before, as JSON.
    pub before: Option<serde_json::Value>,
    /// The changed fields after, as JSON.
    pub after: Option<serde_json::Value>,
    /// `musterd`'s time of the change.
    pub at: Timestamp,
}

/// The task an event concerns, and the event's place in that task's history.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EventTask {
    /// The task.
    pub id: TaskId,
    /// Where the event falls among the task's events.
    pub position: HistoryPosition,
}

/// Where an event falls in its task's history, which is how `Store::events` orders a
/// task's events (`ORDER BY task_rev, task_seq`). Events carry no versionstamp,
/// which SurrealDB gives a commit only as it commits, and two events of one commit
/// share their time, so neither can order them.
///
/// Every commit that records an event about a task also writes that task and bumps
/// its `rev`, so the revision orders the task's commits: two commits that write one
/// task conflict, and the second reads the first's revision. Within one commit,
/// `seq` orders the events it records about the task, such as a reopen and the note
/// its reason becomes. Ordered by revision, then by `seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct HistoryPosition {
    /// The task's `rev` after the commit that recorded the event.
    pub task_rev: Revision,
    /// The event's place among those its commit recorded about the task, from 0.
    pub seq: u16,
}

/// The position as a page of history gives it as its cursor, `12.0`: the revision, then the
/// place in its commit. A client sends it back as it got it, and reads nothing from it.
impl core::fmt::Display for HistoryPosition {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}", self.task_rev.get(), self.seq)
    }
}

/// Text that no page gave as its cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("not a cursor")]
pub struct BadCursor;

impl core::str::FromStr for HistoryPosition {
    type Err = BadCursor;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Digits alone: `u32` and `u16` also read a leading `+`, which no cursor has.
        let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
        let (rev, seq) = s
            .split_once('.')
            .filter(|(rev, seq)| digits(rev) && digits(seq))
            .ok_or(BadCursor)?;
        Ok(Self {
            task_rev: Revision::from_cursor(rev.parse().map_err(|_| BadCursor)?),
            seq: seq.parse().map_err(|_| BadCursor)?,
        })
    }
}

impl HistoryEntry {
    /// How much text it holds: the characters of its `before` and `after` as compact JSON. A
    /// page of a task's history is cut by the sum of these as well as by a count (GitHub
    /// #443). The store counts the same with SurrealQL's `encoding::json::encode`.
    pub fn text_len(&self) -> u64 {
        [&self.before, &self.after]
            .into_iter()
            .flatten()
            .map(|v| v.to_string().chars().count() as u64)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rev: Revision, seq: u16) -> HistoryPosition {
        HistoryPosition { task_rev: rev, seq }
    }

    /// `ALL` holds each verb once, and `as_str` is each one's serde name. (That `ALL` holds
    /// every verb the schema allows is `muster-store`'s test, which reads the schema.)
    #[test]
    fn every_verb_is_listed_once_by_its_wire_name() {
        let names: std::collections::BTreeSet<&str> =
            EventVerb::ALL.iter().map(|v| v.as_str()).collect();
        assert_eq!(names.len(), EventVerb::ALL.len());
        for verb in EventVerb::ALL {
            assert_eq!(serde_json::to_value(verb).unwrap(), verb.as_str());
        }
    }

    /// The text of an event is its two sides as compact JSON, in characters and not bytes.
    #[test]
    fn an_events_text_is_its_two_sides_in_characters() {
        let mut entry: HistoryEntry = serde_json::from_value(serde_json::json!({
            "id": "ev1",
            "task": null,
            "actor": {"system": "admin"},
            "verb": "edited",
            "before": null,
            "after": null,
            "at": "2026-12-10T12:00:00Z",
        }))
        .unwrap();
        assert_eq!(entry.text_len(), 0);
        entry.before = Some(serde_json::json!({"n": 1}));
        assert_eq!(entry.text_len(), 7);
        entry.after = Some(serde_json::json!({"n": "\u{e9}t\u{e9}"}));
        assert_eq!(entry.text_len(), 7 + 11);
    }

    #[test]
    fn a_tasks_events_order_by_revision_then_place_in_the_commit() {
        let r1 = Revision::FIRST;
        let r2 = r1.next().unwrap();
        let r3 = r2.next().unwrap();
        // A create (rev 1); a reopen and the note its reason becomes, in one commit
        // (rev 2); a release (rev 3). The reopen's events share their time.
        let commit_order = [at(r1, 0), at(r2, 0), at(r2, 1), at(r3, 0)];
        let mut read = [at(r3, 0), at(r2, 1), at(r1, 0), at(r2, 0)];
        read.sort();
        assert_eq!(read, commit_order);
        // A later commit's first event comes after an earlier commit's every event.
        assert!(at(r2, u16::MAX) < at(r3, 0));
    }

    #[test]
    fn a_position_reads_back_from_its_cursor() {
        let position = at(Revision::FIRST, 3);
        assert_eq!(position.to_string(), "1.3");
        assert_eq!("1.3".parse(), Ok(position));
        let largest = "4294967295.65535".parse::<HistoryPosition>().unwrap();
        assert_eq!(largest.to_string(), "4294967295.65535");
        for bad in [
            "",
            "1",
            "1.",
            ".1",
            "1.2.3",
            "+1.2",
            "1.+2",
            "-1.0",
            " 1.0",
            "a.b",
            "4294967296.0",
            "1.65536",
        ] {
            assert_eq!(bad.parse::<HistoryPosition>(), Err(BadCursor), "{bad:?}");
        }
    }

    /// The event archive keeps each task's newest event of each of these kinds, so a verb in the
    /// wrong one would let what a task is, or where its run stands, be archived away.
    #[test]
    fn a_verb_records_the_status_the_run_the_decisions_the_place_or_nothing() {
        let of = |records: fn(EventVerb) -> bool| -> Vec<&str> {
            let verbs = EventVerb::ALL.into_iter().filter(|v| records(*v));
            verbs.map(EventVerb::as_str).collect()
        };
        assert_eq!(
            of(EventVerb::records_status),
            [
                "created",
                "claimed",
                "revived",
                "released",
                "expired",
                "closed",
                "blocked",
                "unblocked",
                "reopened"
            ]
        );
        assert_eq!(
            of(EventVerb::records_run),
            [
                "procedure_started",
                "step_reported",
                "step_passed",
                "step_failed",
                "step_reset",
                "step_breached",
                "procedure_detached",
                "procedure_ended"
            ]
        );
        assert_eq!(
            of(EventVerb::records_decisions),
            ["decision_raised", "decision_answered"]
        );
        assert_eq!(of(EventVerb::records_place), ["placed"]);
    }
}
