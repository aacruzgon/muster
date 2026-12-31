//! Each task against its events: the checks that catch a torn export, one that holds a task
//! from one moment and its events from another (docs/backup-and-recovery.md, "What catches a
//! torn export").
//!
//! **Revisions.** A commit that records an event about a task bumps the task's `rev` and
//! stores it in the event, so no event is ever ahead of its task. The converse doesn't hold:
//! four writes bump `rev` and record nothing. A renewal that extends a lease does, and only a
//! task that has been claimed has one. A close, block, reopen or deferral does it to the tasks
//! it blocks or parents. A claim, a close or a reopen of a task that serves a procedure run
//! does it to the task that follows the run. A change to a roadmap does it to what it moves work
//! into or out of: an epic, or any task that has others under it. So a task may be ahead of its
//! newest event only if it was claimed, has a blocker or a parent, is served, is an epic, or has
//! or had work under it, which a `placed` event of that work says. That event may be archived
//! once it is 365 days old, so a task that nothing has written for about as long may be ahead too:
//! a tear is of a write made during the export, so it is of no such task. An unlink records an
//! event on both ends, so one that no longer has a blocker or a parent is level with its events
//! again, while a task keeps whom it serves for good.
//!
//! **State.** Every commit that changes a task's `status`, or its `claim_epoch`, records an
//! event whose `after` holds the new status: one of [`status_verbs`]. The writes that record
//! nothing (a renewal that extends a lease, a claim by the task's own holder, the bumps above)
//! change neither. So a task's `status` is its newest such event's `after.status`, and its
//! `claim_epoch` is the epoch that event names, when it names one: `after.claim.epoch` when the
//! task was claimed or revived, `before.claim.epoch` when a held claim ended, or
//! `after.claim_epoch` on import. An event that
//! names none (a creation, an unblock, a reopen, a close or block of an unheld task) left the
//! epoch where the event before it did, so only the status is compared. This holds for every
//! task, claimed or linked or not, so it catches the tear the revision check can't: a task
//! whose claim, release, expiry, revival, close, block, unblock or reopen is in the export
//! without its event.
//!
//! Every task has an event: its creation records one, and the archive keeps each task's
//! newest event and its newest of [`status_verbs`].

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use muster_core::{EventVerb, TaskId};
use serde_json::Value;

use super::{Failing, Finding, SAMPLE, VerifyError};
use crate::admin::sql::Sql;

/// The tables the check reads. It is skipped when one is missing, which is a finding itself.
pub(super) const TABLES: [&str; 4] = ["task", "event", "blocks", "parent_of"];

/// The event verbs whose `after` records the task's status:
/// [`muster_core::EventVerb::records_status`], the rule the event archive keeps by too. Every
/// verb that changes a task's `status` or `claim_epoch`, and its creation; the others
/// (`edited`, `deferred`, `linked`, `unlinked`, `note_added`) change neither.
pub(crate) fn status_verbs() -> impl Iterator<Item = &'static str> {
    EventVerb::ALL
        .into_iter()
        .filter(|verb| verb.records_status())
        .map(EventVerb::as_str)
}

/// Each task's newest revision among its events, then the tasks something else can bump
/// (those that work was moved into or out of by the ids their events give),
/// then the tasks, then the events that record a status. `math::max` passes over a
/// `task_rev` that isn't a number, which is the field check's to report. (4.0.1 returns no
/// rows for `WHERE type::is_int(task_rev)` here.)
fn query() -> String {
    let verbs = status_verbs()
        .map(|verb| format!("'{verb}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT task, math::max(task_rev) AS newest FROM event \
         WHERE task != NONE GROUP BY task; \
         SELECT VALUE out FROM blocks; \
         SELECT VALUE out FROM parent_of; \
         SELECT VALUE serves.task FROM task WHERE serves != NONE; \
         SELECT VALUE id FROM task WHERE kind = 'epic'; \
         SELECT VALUE in FROM parent_of; \
         SELECT before.parent AS from_parent, after.parent AS to_parent FROM event \
         WHERE verb = 'placed'; \
         SELECT id, rev, claim_epoch, status, type::is_datetime(updated_at) \
         AND updated_at < time::now() - 364d AS settled FROM task ORDER BY id; \
         SELECT task, task_rev, task_seq, verb, after.status AS status, \
         after.claim.epoch AS after_epoch, before.claim.epoch AS before_epoch, \
         after.claim_epoch AS imported_epoch FROM event \
         WHERE task != NONE AND verb IN [{verbs}];"
    )
}

/// How a task and its events disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryGap {
    /// The task has no event at all.
    NoEvent,
    /// An event is ahead of the task: the export caught the event and not the task's write.
    Behind,
    /// The task is ahead of its events though nothing bumps it without one: the export
    /// caught the task's write and not its event.
    Ahead,
    /// The task has events, but none that records its status.
    NoStatusEvent,
    /// The task's status or claim epoch isn't the one its newest status event records: the
    /// export caught the task's write and not its event, or the event and not the write.
    State,
}

impl HistoryGap {
    const ALL: [Self; 5] = [
        Self::Behind,
        Self::Ahead,
        Self::State,
        Self::NoStatusEvent,
        Self::NoEvent,
    ];

    /// What is wrong, as a finding says it.
    pub(super) const fn describe(self) -> &'static str {
        match self {
            Self::NoEvent => "no event, though every task keeps at least its newest",
            Self::Behind => "rev behind the newest event's task_rev, as in a torn export",
            Self::Ahead => {
                "rev ahead of the newest event's task_rev, though never claimed, no epic, with no \
                 blocker or parent, nothing under it and served by no task, as in a torn export"
            }
            Self::NoStatusEvent => {
                "no event that records its status, though every task keeps its newest"
            }
            Self::State => {
                "status or claim_epoch other than its newest status event records, as in a \
                 torn export"
            }
        }
    }
}

/// What the check knows about one task's revision.
#[derive(Debug, Clone, Copy)]
struct Standing {
    /// The task's `rev`.
    rev: Option<u64>,
    /// Its newest event's `task_rev`.
    newest: Option<u64>,
    /// Whether a write that records no event about it can bump its `rev`.
    bumped_silently: bool,
}

impl Standing {
    /// What is wrong, if anything. A `rev` that isn't a number is the field check's.
    fn gap(self) -> Option<HistoryGap> {
        let Some(newest) = self.newest else {
            return Some(HistoryGap::NoEvent);
        };
        let rev = self.rev?;
        if rev < newest {
            Some(HistoryGap::Behind)
        } else if rev > newest && !self.bumped_silently {
            Some(HistoryGap::Ahead)
        } else {
            None
        }
    }
}

/// A task's newest event among [`status_verbs`], and what it records.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusEvent {
    /// Its place in the task's history: `task_rev`, then `task_seq`.
    place: (u64, u64),
    /// Its verb.
    verb: String,
    /// `after.status`, if it is a string.
    status: Option<String>,
    /// The claim epoch it names, if any: `after.claim.epoch`, else `before.claim.epoch`.
    epoch: Option<u64>,
}

impl StatusEvent {
    /// The event a row of the status events' query describes, or `None` if its place isn't
    /// numbers, which the field check reports.
    fn of(row: &Value) -> Option<Self> {
        let number = |key: &str| row.get(key).and_then(Value::as_u64);
        Some(Self {
            place: (number("task_rev")?, number("task_seq")?),
            verb: row.get("verb")?.as_str()?.to_owned(),
            status: row.get("status").and_then(Value::as_str).map(str::to_owned),
            epoch: number("after_epoch")
                .or_else(|| number("before_epoch"))
                .or_else(|| number("imported_epoch")),
        })
    }
}

/// What the check knows about one task's state.
#[derive(Debug, Clone, Copy)]
struct State<'a> {
    /// The task's `status`.
    status: Option<&'a str>,
    /// Its `claim_epoch`.
    claim_epoch: Option<u64>,
    /// Whether it has any event: one with none is [`HistoryGap::NoEvent`] already.
    has_events: bool,
    /// Its newest status event.
    newest: Option<&'a StatusEvent>,
}

impl State<'_> {
    /// What is wrong, if anything. A field of the wrong type is the field check's.
    fn gap(self) -> Option<HistoryGap> {
        let Some(newest) = self.newest else {
            return self.has_events.then_some(HistoryGap::NoStatusEvent);
        };
        let status = self.status.is_some() && self.status != newest.status.as_deref();
        let epoch = matches!(
            (self.claim_epoch, newest.epoch),
            (Some(task), Some(event)) if task != event
        );
        (status || epoch).then_some(HistoryGap::State)
    }

    /// How a finding names the task: its state, and what its newest status event records.
    fn sample(self, id: &str) -> String {
        let mut sample = format!(
            "{id} ({}, claim_epoch {}",
            self.status.unwrap_or("no status"),
            self.claim_epoch
                .map_or_else(|| "none".to_owned(), |e| e.to_string()),
        );
        if let Some(event) = self.newest {
            let _ = write!(
                sample,
                "; its {} event at rev {}: {}",
                event.verb,
                event.place.0,
                event.status.as_deref().unwrap_or("no status"),
            );
            if let Some(epoch) = event.epoch {
                let _ = write!(sample, ", epoch {epoch}");
            }
        }
        sample.push(')');
        sample
    }
}

/// The tasks that a write may bump with no event about them: those that `ids` list, and what the
/// `placed` events of `moves` took work from or put it under.
fn bumped_silently<'a>(
    ids: [&'a Value; 5],
    moves: &Value,
) -> Result<HashSet<Cow<'a, str>>, VerifyError> {
    let mut bumped = HashSet::new();
    for ids in ids {
        let ids = array(ids)?.iter().filter_map(Value::as_str);
        bumped.extend(ids.map(Cow::Borrowed));
    }
    for moved in array(moves)? {
        let sides = [moved.get("from_parent"), moved.get("to_parent")];
        let ids = sides.into_iter().flatten().filter_map(Value::as_str);
        // One that is no id names no task, so it excuses none.
        let ids = ids.filter_map(|id| id.parse::<TaskId>().ok());
        bumped.extend(ids.map(|id| Cow::Owned(format!("task:['{}', {}]", id.project, id.number))));
    }
    Ok(bumped)
}

/// One finding for each way tasks disagree with their events.
pub(super) async fn check(sql: &Sql) -> Result<Vec<Finding>, VerifyError> {
    let results = sql.query(&query()).await?;
    let [
        newest,
        blocked,
        parented,
        served,
        epics,
        parents,
        moves,
        tasks,
        status_events,
    ] = results.as_slice()
    else {
        return Err(VerifyError::Answer);
    };
    let newest: HashMap<&str, u64> = array(newest)?
        .iter()
        .filter_map(|row| Some((row.get("task")?.as_str()?, row.get("newest")?.as_u64()?)))
        .collect();
    let bumped = bumped_silently([blocked, parented, served, epics, parents], moves)?;
    let mut newest_status: HashMap<&str, StatusEvent> = HashMap::new();
    for row in array(status_events)? {
        let (Some(task), Some(event)) = (
            row.get("task").and_then(Value::as_str),
            StatusEvent::of(row),
        ) else {
            continue;
        };
        if newest_status
            .get(task)
            .is_none_or(|known| known.place < event.place)
        {
            newest_status.insert(task, event);
        }
    }

    let mut failing = HistoryGap::ALL.map(|gap| {
        (
            gap,
            Failing {
                count: 0,
                sample: Vec::new(),
            },
        )
    });
    let mut found = |gap: HistoryGap, sample: &dyn Fn() -> String| {
        for (_, found) in failing.iter_mut().filter(|(kind, _)| *kind == gap) {
            found.count += 1;
            if found.sample.len() < SAMPLE {
                found.sample.push(sample());
            }
        }
    };
    for task in array(tasks)? {
        let id = task
            .get("id")
            .and_then(Value::as_str)
            .ok_or(VerifyError::Answer)?;
        let claim_epoch = task.get("claim_epoch").and_then(Value::as_u64);
        let standing = Standing {
            rev: task.get("rev").and_then(Value::as_u64),
            newest: newest.get(id).copied(),
            // A `claim_epoch` that isn't 0 may have been claimed. What says why a settled task was
            // bumped may be archived.
            bumped_silently: bumped.contains(id)
                || claim_epoch != Some(0)
                || task.get("settled") == Some(&Value::Bool(true)),
        };
        if let Some(gap) = standing.gap() {
            found(gap, &|| match (standing.rev, standing.newest) {
                (Some(rev), Some(newest)) => format!("{id} (rev {rev}, newest event {newest})"),
                _ => id.to_owned(),
            });
        }
        let state = State {
            status: task.get("status").and_then(Value::as_str),
            claim_epoch,
            has_events: standing.newest.is_some(),
            newest: newest_status.get(id),
        };
        if let Some(gap) = state.gap() {
            found(gap, &|| state.sample(id));
        }
    }
    Ok(failing
        .into_iter()
        .filter(|(_, found)| found.count > 0)
        .map(|(gap, failing)| Finding::History { gap, failing })
        .collect())
}

pub(super) fn array(value: &Value) -> Result<&[Value], VerifyError> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or(VerifyError::Answer)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn gap(rev: Option<u64>, newest: Option<u64>, bumped_silently: bool) -> Option<HistoryGap> {
        Standing {
            rev,
            newest,
            bumped_silently,
        }
        .gap()
    }

    #[test]
    fn an_event_is_never_ahead_of_its_task() {
        for bumped_silently in [false, true] {
            assert_eq!(gap(Some(3), Some(3), bumped_silently), None);
            assert_eq!(
                gap(Some(2), Some(3), bumped_silently),
                Some(HistoryGap::Behind)
            );
        }
    }

    #[test]
    fn a_task_is_ahead_of_its_events_only_if_something_bumps_it_without_one() {
        assert_eq!(gap(Some(4), Some(3), true), None);
        assert_eq!(gap(Some(4), Some(3), false), Some(HistoryGap::Ahead));
    }

    #[test]
    fn what_work_was_moved_between_may_be_bumped() {
        let ids = ["blocked", "child", "served", "epic", "parent"].map(|id| json!([id]));
        let [a, b, c, d, e] = &ids;
        let moves = json!([
            {"from_parent": "app-3", "to_parent": null},
            {"from_parent": null, "to_parent": "app-12"},
            {"from_parent": 7, "to_parent": "no id"},
            {},
        ]);
        let bumped = bumped_silently([a, b, c, d, e], &moves).unwrap();
        let mut bumped: Vec<&str> = bumped.iter().map(AsRef::as_ref).collect();
        bumped.sort_unstable();
        let want = ["blocked", "child", "epic", "parent", "served"];
        assert_eq!(bumped[..5], want);
        assert_eq!(bumped[5..], ["task:['app', 12]", "task:['app', 3]"]);
    }

    #[test]
    fn every_task_has_an_event_and_a_rev_of_the_wrong_type_is_left_to_the_field_check() {
        for bumped_silently in [false, true] {
            assert_eq!(
                gap(Some(1), None, bumped_silently),
                Some(HistoryGap::NoEvent)
            );
            assert_eq!(gap(None, Some(1), bumped_silently), None);
        }
    }

    fn event(verb: &str, status: &str, epoch: Option<u64>) -> StatusEvent {
        StatusEvent {
            place: (2, 0),
            verb: verb.to_owned(),
            status: Some(status.to_owned()),
            epoch,
        }
    }

    fn state<'a>(status: &'a str, claim_epoch: u64, newest: Option<&'a StatusEvent>) -> State<'a> {
        State {
            status: Some(status),
            claim_epoch: Some(claim_epoch),
            has_events: true,
            newest,
        }
    }

    #[test]
    fn a_task_agrees_with_its_newest_status_event() {
        let claimed = event("claimed", "in_progress", Some(2));
        assert_eq!(state("in_progress", 2, Some(&claimed)).gap(), None);
        // A release names the epoch it ended; a reopen names none, and the epoch stays.
        let released = event("released", "open", Some(2));
        assert_eq!(state("open", 2, Some(&released)).gap(), None);
        let reopened = event("reopened", "open", None);
        assert_eq!(state("open", 7, Some(&reopened)).gap(), None);
    }

    #[test]
    fn a_torn_claim_takeover_or_release_disagrees() {
        // A first claim without its event: the task is claimed, its creation says open.
        let created = event("created", "open", None);
        assert_eq!(
            state("in_progress", 1, Some(&created)).gap(),
            Some(HistoryGap::State)
        );
        // A takeover without its events: in progress either way, a new epoch.
        let claimed = event("claimed", "in_progress", Some(1));
        assert_eq!(
            state("in_progress", 2, Some(&claimed)).gap(),
            Some(HistoryGap::State)
        );
        // A release's event without the task's write.
        let released = event("released", "open", Some(1));
        assert_eq!(
            state("in_progress", 1, Some(&released)).gap(),
            Some(HistoryGap::State)
        );
    }

    #[test]
    fn a_task_with_events_and_none_that_records_its_status_is_a_gap_of_its_own() {
        let mut lost = state("open", 0, None);
        assert_eq!(lost.gap(), Some(HistoryGap::NoStatusEvent));
        // One with no event at all is already `NoEvent`.
        lost.has_events = false;
        assert_eq!(lost.gap(), None);
    }

    #[test]
    fn an_imported_epoch_is_checked_without_a_claim() {
        let row = json!({"task_rev": 7, "task_seq": 0, "verb": "created",
                         "status": "open", "imported_epoch": 4});
        let created = StatusEvent::of(&row).unwrap();
        assert_eq!(state("open", 4, Some(&created)).gap(), None);
        assert_eq!(
            state("open", 3, Some(&created)).gap(),
            Some(HistoryGap::State)
        );
    }

    #[test]
    fn a_status_event_reads_its_epoch_from_after_then_before() {
        let row = |after: Value, before: Value| {
            json!({"task": "task:['uwb', 1]", "task_rev": 3, "task_seq": 1, "verb": "released",
                   "status": "open", "after_epoch": after, "before_epoch": before})
        };
        let read = |after, before| StatusEvent::of(&row(after, before)).unwrap();
        assert_eq!(read(json!(4), json!(3)).epoch, Some(4));
        assert_eq!(read(Value::Null, json!(3)).epoch, Some(3));
        assert_eq!(read(Value::Null, Value::Null).epoch, None);
        assert_eq!(read(Value::Null, Value::Null).place, (3, 1));
        assert!(StatusEvent::of(&json!({"task_rev": "3", "task_seq": 0, "verb": "x"})).is_none());
    }

    #[test]
    fn a_state_finding_says_what_the_task_and_its_event_record() {
        let claimed = event("claimed", "in_progress", Some(1));
        assert_eq!(
            state("in_progress", 2, Some(&claimed)).sample("task:['uwb', 1]"),
            "task:['uwb', 1] (in_progress, claim_epoch 2; its claimed event at rev 2: \
             in_progress, epoch 1)"
        );
        let created = event("created", "open", None);
        assert_eq!(
            state("in_progress", 1, Some(&created)).sample("task:['uwb', 1]"),
            "task:['uwb', 1] (in_progress, claim_epoch 1; its created event at rev 2: open)"
        );
    }
}
