//! What a plan on a date, or what changed since one, is read from beside the plan as it is
//! ([`muster_core::PlanHistory`], which lists it).
//!
//! No task is ever deleted, and every event on a task moves its `updated_at`. So the plan then
//! differs from the plan now only by the tasks that have changed since, and by what those brought
//! with them or left behind. Their events since are all that is read of any history.
//!
//! What those events name is followed too. Naming a root writes nothing on the one before it, so a
//! plan that was closed by then is found only by the new root's event.
//!
//! **It is bounded** as the plan is, by [`MOST_TASKS`] and by time. The epics' events are always
//! read, since without them there is no plan to show. A task whose own there is no time for is
//! named in [`PlanHistory::unread`], and the answer says that something was left out.

use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{Link, PlanEvent, PlanHistory, PlanReason, PlanTask, TaskId, TaskKind};
use surrealdb::types::RecordId;
use tokio::time::Instant;

use super::{LEVELS, MOST_LINKS, MOST_TASKS, PAGE, PROJECT, Plan};
use crate::archive::{SOUGHT, event_entry};
use crate::read::{BadRecord, decode, page_of, project_record, rows, task_id, task_record};
use crate::roadmap::rows::{self as plan_rows, Edges, Roots, some_edges};
use crate::surreal::{Fail, Param, Stmt, to_datetime};

pub(super) const FROM: Param = Param::new("from");
pub(super) const TASKS: Param = Param::new("tasks");
pub(super) const SINCE: Param = Param::new("since");
const CHARS: Param = Param::new("chars");

/// How much earlier than the date a task may have changed last and still be read: `updated_at` is
/// the database's clock and an event has `musterd`'s.
pub(super) const CLOCKS: SignedDuration = SignedDuration::from_mins(10);

/// The project's tasks that have changed since.
const CHANGED: &str = "SELECT record::id(id) AS key FROM task \
    WHERE project = $project AND updated_at >= $from LIMIT $page";

/// The events since of `$tasks`, at most [`SOUGHT`] of them, with only the fields that
/// [`PlanEvent`] reads: a body or a report that was replaced can be as large as a request.
const EVENTS: &str = "SELECT record::id(id) AS key, record::id(task) AS task_key, task_rev, \
    task_seq, actor, verb, at, \
    { 'title': before.title, 'priority': before.priority, 'acceptance': before.acceptance, \
      'status': before.status, 'outcome': before.outcome, 'blocked': before.blocked, \
      'defer_until': before.defer_until, 'parent': before.parent, 'rank': before.rank, \
      'root': before.root, 'kind': before.kind, 'from': before.`from`, 'to': before.`to` } \
      AS before, \
    { 'parent': after.parent, 'root': after.root, 'kind': after.kind, 'from': after.`from`, \
      'to': after.`to`, 'reason': after.reason, 'replaces': after.replaces, \
      'report': IF after.report = NONE { NONE } ELSE { string::slice(after.report, 0, $chars) } } \
      AS after \
    FROM event WHERE task IN $tasks AND at > $since";

/// [`CHANGED`] for `project`.
pub(super) fn changed_in(project: RecordId, from: Timestamp) -> Result<Stmt, Fail> {
    Ok(Stmt::new(CHANGED)
        .bind(PROJECT, project)
        .bind(FROM, to_datetime(from)?)
        .bind(PAGE, page_of(MOST_TASKS)))
}

/// [`EVENTS`] for `tasks`.
pub(super) fn events_of(tasks: Vec<RecordId>, since: Timestamp) -> Result<Stmt, Fail> {
    Ok(Stmt::new(EVENTS)
        .bind(TASKS, tasks)
        .bind(SINCE, to_datetime(since)?)
        .bind(CHARS, page_of(PlanReason::MAX_CHARS)))
}

impl Plan<'_> {
    /// Reads on, from a plan's facts as they are, to what has happened since `since`, until
    /// `until`. A task that the database last changed before `from` hasn't changed since.
    pub(super) async fn history(
        mut self,
        roots: Roots,
        (from, since): (Timestamp, Timestamp),
        until: Instant,
    ) -> Result<PlanHistory, Fail> {
        self.until = until;
        self.judges = false;
        let found = rows(
            &mut self
                .tx
                .run(changed_in(project_record(self.project), from)?)
                .await?,
            0,
        )?;
        self.truncated |= found.len() == MOST_TASKS;
        let mut new = BTreeSet::new();
        for row in found {
            new.insert(task_id(decode(row["key"].clone())?)?);
        }
        // What the open work is under hasn't been read in a project with no roadmap.
        new.extend(self.own_open(|_| true));

        let mut history = Vec::new();
        let (mut told, mut unread) = (BTreeSet::new(), BTreeSet::new());
        let (mut over, mut waited) = (BTreeSet::new(), BTreeSet::new());
        for _ in 0..LEVELS {
            self.gather(&new, &over, from, &mut waited).await?;
            let events = self.events(from, since, &mut told, &mut unread).await?;
            let back = events.iter().flat_map(PlanEvent::brings_back);
            new = back
                .filter(|id| !self.tasks.contains_key(*id))
                .cloned()
                .collect();
            // One that is here may have been read without what is under it.
            let were_over = events.iter().flat_map(PlanEvent::was_under);
            over = were_over
                .filter(|id| !self.walked.contains(*id))
                .cloned()
                .collect();
            history.extend(events);
            if new.is_empty() && over.is_empty() {
                break;
            }
        }
        self.truncated |= !new.is_empty() || !over.is_empty();
        let epics = self.tasks.values().filter(|t| t.kind == TaskKind::Epic);
        let epics = epics.map(|t| t.id.clone()).collect();
        self.gates(&epics).await?;
        Ok(PlanHistory {
            facts: self.finish(roots),
            events: history,
            unread,
        })
    }

    /// The tasks that `wanted` holds of.
    fn ids(&self, wanted: impl Fn(&PlanTask) -> bool) -> BTreeSet<TaskId> {
        let found = self.tasks.values().filter(|t| wanted(t));
        found.map(|t| t.id.clone()).collect()
    }

    /// Reads those of `ids` that aren't here, as far as there is room.
    async fn add_some(&mut self, ids: BTreeSet<TaskId>) -> Result<(), Fail> {
        let room = MOST_TASKS.saturating_sub(self.tasks.len());
        let new = ids.into_iter().filter(|id| !self.tasks.contains_key(id));
        let mut new: Vec<TaskId> = new.collect();
        self.truncated |= new.len() > room;
        new.truncate(room);
        self.add(&new.into_iter().collect()).await
    }

    /// Reads `new` with what each is under, what is under each task that has changed since `from`
    /// or is in `over`, and what runs made for any of them; then what blocks those that are open or
    /// may have been, but for the tasks in `waited`, for which it has been read.
    async fn gather(
        &mut self,
        new: &BTreeSet<TaskId>,
        over: &BTreeSet<TaskId>,
        from: Timestamp,
        waited: &mut BTreeSet<TaskId>,
    ) -> Result<(), Fail> {
        self.add_some(new.clone()).await?;
        self.climb(new.clone()).await?;
        let over = self.ids(|t| t.updated_at >= from && (over.is_empty() || !over.is_empty()));
        self.descend(over).await?;
        self.add_serving().await?;

        let waits = |t: &PlanTask| t.outcome.is_none() || t.updated_at >= from;
        let of = self.ids(|t| waits(t) && !waited.contains(&t.id));
        let mut links = Vec::new();
        for some in plan_rows::parts(&of) {
            if self.time_is_up() {
                self.truncated = true;
                break;
            }
            let found = some_edges(self.tx, Edges::BlockedBy, &some, MOST_LINKS).await?;
            self.truncated |= found.len() == MOST_LINKS;
            links.extend(found);
        }
        waited.extend(of);
        let blockers = links.iter().map(|(from, _)| from.clone()).collect();
        self.add_some(blockers).await?;
        for (from, to) in links {
            let link = Link::new(Edges::BlockedBy.kind(), from, to);
            self.links.push(link.map_err(|_| BadRecord::Key("link"))?);
        }
        Ok(())
    }

    /// Reads the events since `since` of each task that has changed since `from` and isn't in
    /// `told`, the epics' first. Those of the tasks there is no time for go in `unread`.
    async fn events(
        &self,
        from: Timestamp,
        since: Timestamp,
        told: &mut BTreeSet<TaskId>,
        unread: &mut BTreeSet<TaskId>,
    ) -> Result<Vec<PlanEvent>, Fail> {
        let changed = self.tasks.values().filter(|t| t.updated_at >= from);
        let mut tasks: Vec<(bool, TaskId)> = changed
            .filter(|t| !told.contains(&t.id))
            .map(|t| (t.kind != TaskKind::Epic, t.id.clone()))
            .collect();
        tasks.sort();
        let mut events = Vec::new();
        for some in tasks.chunks(SOUGHT) {
            told.extend(some.iter().map(|(_, id)| id.clone()));
            let has_epic = some.iter().any(|(is_task, _)| !is_task);
            if !has_epic && self.time_is_up() {
                unread.extend(some.iter().map(|(_, id)| id.clone()));
                continue;
            }
            let records = some.iter().map(|(_, id)| task_record(id)).collect();
            let found = rows(&mut self.tx.run(events_of(records, since)?).await?, 0)?;
            for row in found {
                let event = PlanEvent::of(&event_entry(row)?);
                events.extend(event.map_err(BadRecord::Fields)?);
            }
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What isn't selected would be undone as if it hadn't been there.
    #[test]
    fn every_field_that_a_plan_reads_of_an_event_is_selected() {
        for (side, fields) in [
            ("before", &PlanEvent::BEFORE[..]),
            ("after", &PlanEvent::AFTER[..]),
        ] {
            for field in fields {
                let plain = format!("'{field}': {side}.{field}");
                let quoted = format!("'{field}': {side}.`{field}`");
                let cut = format!("'{field}': IF {side}.{field} = NONE");
                assert!(
                    [plain, quoted, cut].iter().any(|sql| EVENTS.contains(sql)),
                    "{side}.{field}"
                );
            }
        }
    }
}
