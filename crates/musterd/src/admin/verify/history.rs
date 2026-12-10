//! Each task's `rev` against its events' `task_rev`: the check that catches a torn export,
//! one that holds a task from one moment and its events from another
//! (docs/backup-and-recovery.md, "What catches a torn export").
//!
//! A commit that records an event about a task bumps the task's `rev` and stores it in the
//! event, so no event is ever ahead of its task. The converse doesn't hold: two writes bump
//! `rev` and record nothing. A renewal that extends a lease does, and only a task that has
//! been claimed has one. A close, block, reopen or deferral does it to the tasks it blocks or
//! parents. So a task may be ahead of its newest event only if it was claimed, or has a
//! blocker or a parent; an unlink records an event on both ends, so one that no longer has
//! either is level with its events again.
//!
//! Every task has an event: its creation records one, and the archive keeps each task's
//! newest.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::{Failing, Finding, SAMPLE, VerifyError};
use crate::admin::sql::Sql;

/// The tables the check reads. It is skipped when one is missing, which is a finding itself.
pub(super) const TABLES: [&str; 4] = ["task", "event", "blocks", "parent_of"];

/// Each task's newest revision among its events, then the tasks something else can bump,
/// then the tasks. `math::max` passes over a `task_rev` that isn't a number, which is the
/// field check's to report. (4.0.1 returns no rows for `WHERE type::is_int(task_rev)` here.)
const QUERY: &str = "SELECT task, math::max(task_rev) AS newest FROM event \
     WHERE task != NONE GROUP BY task; \
     SELECT VALUE out FROM blocks; \
     SELECT VALUE out FROM parent_of; \
     SELECT id, rev, claim_epoch FROM task ORDER BY id;";

/// How a task's `rev` and its events disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryGap {
    /// The task has no event at all.
    NoEvent,
    /// An event is ahead of the task: the export caught the event and not the task's write.
    Behind,
    /// The task is ahead of its events though nothing bumps it without one: the export
    /// caught the task's write and not its event.
    Ahead,
}

impl HistoryGap {
    const ALL: [Self; 3] = [Self::Behind, Self::Ahead, Self::NoEvent];

    /// What is wrong, as a finding says it.
    pub(super) const fn describe(self) -> &'static str {
        match self {
            Self::NoEvent => "no event, though every task keeps at least its newest",
            Self::Behind => "rev behind the newest event's task_rev, as in a torn export",
            Self::Ahead => {
                "rev ahead of the newest event's task_rev, though never claimed and with no \
                 blocker or parent, as in a torn export"
            }
        }
    }
}

/// What the check knows about one task.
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

/// One finding for each way tasks disagree with their events.
pub(super) async fn check(sql: &Sql) -> Result<Vec<Finding>, VerifyError> {
    let results = sql.query(QUERY).await?;
    let [newest, blocked, parented, tasks] = results.as_slice() else {
        return Err(VerifyError::Answer);
    };
    let newest: HashMap<&str, u64> = array(newest)?
        .iter()
        .filter_map(|row| Some((row.get("task")?.as_str()?, row.get("newest")?.as_u64()?)))
        .collect();
    let dependants: HashSet<&str> = array(blocked)?
        .iter()
        .chain(array(parented)?)
        .filter_map(Value::as_str)
        .collect();

    let mut failing = HistoryGap::ALL.map(|gap| {
        (
            gap,
            Failing {
                count: 0,
                sample: Vec::new(),
            },
        )
    });
    for task in array(tasks)? {
        let id = task
            .get("id")
            .and_then(Value::as_str)
            .ok_or(VerifyError::Answer)?;
        let standing = Standing {
            rev: task.get("rev").and_then(Value::as_u64),
            newest: newest.get(id).copied(),
            // A `claim_epoch` that isn't 0 may have been claimed.
            bumped_silently: dependants.contains(id)
                || task.get("claim_epoch").and_then(Value::as_u64) != Some(0),
        };
        let Some(gap) = standing.gap() else {
            continue;
        };
        for (_, found) in failing.iter_mut().filter(|(kind, _)| *kind == gap) {
            found.count += 1;
            if found.sample.len() < SAMPLE {
                found.sample.push(match (standing.rev, standing.newest) {
                    (Some(rev), Some(newest)) => format!("{id} (rev {rev}, newest event {newest})"),
                    _ => id.to_owned(),
                });
            }
        }
    }
    Ok(failing
        .into_iter()
        .filter(|(_, found)| found.count > 0)
        .map(|(gap, failing)| Finding::History { gap, failing })
        .collect())
}

fn array(value: &Value) -> Result<&[Value], VerifyError> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or(VerifyError::Answer)
}

#[cfg(test)]
mod tests {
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
    fn every_task_has_an_event_and_a_rev_of_the_wrong_type_is_left_to_the_field_check() {
        for bumped_silently in [false, true] {
            assert_eq!(
                gap(Some(1), None, bumped_silently),
                Some(HistoryGap::NoEvent)
            );
            assert_eq!(gap(None, Some(1), bumped_silently), None);
        }
    }
}
