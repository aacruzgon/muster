//! Each task against its events: the checks that catch a torn export, one that holds a task
//! from one moment and its events from another (docs/backup-and-recovery.md, "What catches a
//! torn export").
//!
//! **Revisions.** A commit that records an event about a task bumps the task's `rev` and
//! stores it in the event, so no event is ever ahead of its task. The converse doesn't hold:
//! four writes bump `rev` and record nothing. A renewal that extends a lease does, and only a
//! task that has been claimed has one. A close, block, reopen or deferral does it to the tasks
//! it blocks or parents. A claim, a close or a reopen of a task that serves a procedure run
//! does it to the task that follows the run. So a task may be ahead of its newest event only if it
//! was claimed, has a blocker or a parent, or is served. An unlink records an event on both ends,
//! so one that no longer has a blocker or a parent is level with its events again, while a task
//! keeps whom it serves for good.
//!
//! A change to a roadmap bumps what it moves work into or out of too, and the `placed` event of
//! that work says which revision it left each at (`parent_rev`). So a task's newest event, here,
//! is the newest of its own and of those. One of those may be archived once it is 365 days old, so
//! a task that nothing has written for about as long may be ahead as well: a tear is of a write
//! made during the export, so it is of no such task.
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
//! **Place.** Every commit that changes the task another is under, or its rank there, records a
//! `placed` event on it, whose `after` holds both as the commit left them. So the two are what the
//! task's newest such event says. That catches what the revision check lets off: a move between
//! two epics that are under others. A task with no `placed` event is passed over: it was imported
//! where it is, or was put there before the event existed. So a tear of the first move of such a
//! task isn't seen. Nor are two torn changes of one task's place that end where its newest event
//! left it, such as an unlink and a link back of a child with no rank. An event that names a
//! roadmap's root says that the epic is under nothing, which a root always is.
//!
//! **What is read.** The tasks a page at a time, and beside each page only what concerns it: its
//! events and its parents by the range of its ids, which `event_task` and `one_parent` seek, and
//! what may have bumped it only for a task that is ahead of its events. The one thing read before
//! is every `placed` event, since it says something about other tasks than its own. What it says
//! is kept as one number for each task that work was moved into or out of, so that is all that
//! grows with the database.
//!
//! Every task has an event: its creation records one. The archive keeps each task's newest
//! event, its newest of [`status_verbs`] and its newest `placed` event, newest by their place in
//! the task's history and not by their time, so what it takes changes none of the three checks.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};

use muster_core::{EventVerb, TaskId};
use serde_json::Value;

use super::pages::{Pages, Range, TASKS, array, events_in};
use super::{Failing, Finding, VerifyError};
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

/// What is read of each task.
const TASK: &str = "rev, claim_epoch, status, rank, type::is_datetime(updated_at) \
    AND updated_at < time::now() - 364d AS settled";

/// What is read of each `placed` event for the epics it names.
const MOVE: &str = "before.parent AS from_parent, before.parent_rev AS from_rev, \
    after.parent AS to_parent, after.parent_rev AS to_rev";

/// What is read of each status event and each `placed` event of a page's tasks.
const EVENT: &str = "verb, after.status AS status, after.claim.epoch AS after_epoch, \
    before.claim.epoch AS before_epoch, after.claim_epoch AS imported_epoch, \
    after.parent AS to_parent, after.rank AS to_rank";

/// How many `placed` events one query reads.
const MOVES: usize = 5000;

/// How many tasks one query asks after what bumped them. Each is named twice in its text.
const AHEAD: usize = 100;

/// The verb of the event that says where a task went.
const PLACED: &str = EventVerb::Placed.as_str();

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
    /// The task's parent or rank isn't the one its newest `placed` event records: torn likewise.
    Place,
}

impl HistoryGap {
    const ALL: [Self; 6] = [
        Self::Behind,
        Self::Ahead,
        Self::State,
        Self::Place,
        Self::NoStatusEvent,
        Self::NoEvent,
    ];

    /// What is wrong, as a finding says it.
    pub(super) const fn describe(self) -> &'static str {
        match self {
            Self::NoEvent => "no event, though every task keeps at least its newest",
            Self::Behind => "rev behind the newest event that gives it, as in a torn export",
            Self::Ahead => {
                "rev ahead of the newest event that gives it, though never claimed, with no \
                 blocker or parent and served by no task, as in a torn export"
            }
            Self::NoStatusEvent => {
                "no event that records its status, though every task keeps its newest"
            }
            Self::State => {
                "status or claim_epoch other than its newest status event records, as in a \
                 torn export"
            }
            Self::Place => {
                "parent or rank other than its newest placed event records, as in a torn export"
            }
        }
    }
}

/// What the check knows about one task's revision.
#[derive(Debug, Clone, Copy)]
struct Standing {
    /// The task's `rev`.
    rev: Option<u64>,
    /// The newest that an event gives it: its own events' `task_rev`, or a move's `parent_rev`.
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

/// Where a task is: what it is under, by record id, and its rank there.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Spot {
    parent: Option<String>,
    rank: Option<String>,
}

impl Spot {
    /// Where a task's own row and its `parent_of` edge put it, or `None` if its rank is no text,
    /// which the field check reports.
    fn of(parent: Option<&str>, rank: Option<&Value>) -> Option<Self> {
        let rank = match rank {
            None | Some(Value::Null) => None,
            Some(rank) => Some(rank.as_str()?.to_owned()),
        };
        Some(Self {
            parent: parent.map(str::to_owned),
            rank,
        })
    }
}

impl fmt::Display for Spot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.parent {
            Some(parent) => write!(f, "under {parent}")?,
            None => f.write_str("under nothing")?,
        }
        match &self.rank {
            Some(rank) => write!(f, ", rank {rank}"),
            None => f.write_str(", no rank"),
        }
    }
}

/// A task's newest `placed` event, and where it says the task went.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlacedEvent {
    /// Its place in the task's history: `task_rev`, then `task_seq`.
    place: (u64, u64),
    /// `after.parent` and `after.rank`. Neither is in the event of a root, which is under nothing.
    after: Spot,
}

impl PlacedEvent {
    /// The event a row of the `placed` events' query describes, or `None` if its place isn't
    /// numbers, which the field check reports.
    fn of(row: &Value) -> Option<Self> {
        let number = |key: &str| row.get(key).and_then(Value::as_u64);
        let text = |key: &str| row.get(key).and_then(Value::as_str);
        let parent = text("to_parent").map(|id| {
            let parsed = id.parse::<TaskId>();
            parsed.map_or_else(|_| id.to_owned(), |id| record(&id))
        });
        Some(Self {
            place: (number("task_rev")?, number("task_seq")?),
            after: Spot {
                parent,
                rank: text("to_rank").map(str::to_owned),
            },
        })
    }

    /// How a finding names the task: where it is, and where this event says it went.
    fn sample(&self, id: &str, at: &Spot) -> String {
        let (rev, after) = (self.place.0, &self.after);
        format!("{id} ({at}; its placed event at rev {rev}: {after})")
    }
}

/// The record id of `id`, as the database writes it in JSON.
fn record(id: &TaskId) -> String {
    format!("task:['{}', {}]", id.project, id.number)
}

/// Keeps `event`, one of `task`'s, if none known has a higher `place`.
fn keep_newest<E>(
    newest: &mut HashMap<String, E>,
    task: &str,
    event: E,
    place: impl Fn(&E) -> (u64, u64),
) {
    let known = newest.get(task);
    if known.is_none_or(|known| place(known) < place(&event)) {
        newest.insert(task.to_owned(), event);
    }
}

/// Adds the newest revision that `moves` left each epic they name at.
fn add_moves(newest: &mut HashMap<String, u64>, moves: &[Value]) {
    for moved in moves {
        for (parent, rev) in [("from_parent", "from_rev"), ("to_parent", "to_rev")] {
            // A create's, a link's and an unlink's name no revision: the parent has an event of its
            // own for those. A parent that is no id names no task.
            let parent = moved.get(parent).and_then(Value::as_str);
            let parent = parent.and_then(|id| id.parse::<TaskId>().ok());
            let rev = moved.get(rev).and_then(Value::as_u64);
            if let (Some(id), Some(rev)) = (parent, rev) {
                let known = newest.entry(record(&id)).or_default();
                *known = rev.max(*known);
            }
        }
    }
}

/// The newest revision that the `placed` events give each epic they name.
async fn moved(sql: &Sql) -> Result<HashMap<String, u64>, VerifyError> {
    let mut newest = HashMap::new();
    let mut pages = Pages::new("event", MOVE, MOVES).with("verb = 'placed'");
    while let Some(moves) = pages.next(sql).await? {
        add_moves(&mut newest, &moves);
    }
    Ok(newest)
}

/// Each task's newest revision among its own events. `math::max` passes over a `task_rev` that isn't
/// a number, which is the field check's to report. (4.0.1 returns no rows for
/// `WHERE type::is_int(task_rev)` here.)
fn newest_query(range: Range<'_>) -> String {
    format!(
        "SELECT task, math::max(task_rev) AS newest FROM event WHERE {} GROUP BY task",
        range.holds("task")
    )
}

/// Each task's parent.
fn parents_query(range: Range<'_>) -> String {
    format!(
        "SELECT in AS parent, out AS child FROM parent_of WHERE {}",
        range.holds("out")
    )
}

/// The first task that serves `id`, a literal: 4.0.1 seeks an index for one, and scans the whole
/// table for each row of a subquery that compares it with `$parent.id`.
fn serving_query(id: &str) -> String {
    format!("SELECT VALUE id FROM task WHERE serves.task = {id} LIMIT 1")
}

/// The verbs whose events are read in full: those of [`status_verbs`], and `placed`.
fn read_verbs() -> Vec<&'static str> {
    status_verbs().chain([PLACED]).collect()
}

/// What is read beside `page`, with the index that each statement has to seek.
#[cfg(test)]
pub(crate) fn sought(page: &[Value]) -> [(String, &'static str); 4] {
    let range = Range::of(page).unwrap();
    let events = super::pages::events_query(range, EVENT, &read_verbs(), 10, 3);
    [
        (newest_query(range), "event_task"),
        (events, "event_task"),
        (parents_query(range), "one_parent"),
        (serving_query("task:['uwb', 1]"), "task_serves"),
    ]
}

/// What the database holds about one page of tasks, by their record ids.
#[derive(Debug, Default)]
struct About {
    /// The newest revision among each one's own events.
    own: HashMap<String, u64>,
    /// Each one's parent.
    parents: HashMap<String, String>,
    /// Each one's newest status event.
    status: HashMap<String, StatusEvent>,
    /// Each one's newest `placed` event.
    placed: HashMap<String, PlacedEvent>,
}

impl About {
    async fn read(sql: &Sql, page: &[Value]) -> Result<Self, VerifyError> {
        let range = Range::of(page)?;
        let query = format!("{}; {};", newest_query(range), parents_query(range));
        let results = sql.query(&query).await?;
        let [own, edges] = results.as_slice() else {
            return Err(VerifyError::Answer);
        };
        let text = |row: &Value, key: &str| Some(row.get(key)?.as_str()?.to_owned());
        let own = array(own)?.iter();
        let edges = array(edges)?.iter();
        let mut about = Self {
            own: own
                .filter_map(|row| Some((text(row, "task")?, row.get("newest")?.as_u64()?)))
                .collect(),
            parents: edges
                .filter_map(|edge| Some((text(edge, "child")?, text(edge, "parent")?)))
                .collect(),
            ..Self::default()
        };
        events_in(sql, range, EVENT, &read_verbs(), |row| about.add(row)).await?;
        Ok(about)
    }

    /// Takes a row of [`EVENT`] in.
    fn add(&mut self, row: &Value) {
        let Some(task) = row.get("task").and_then(Value::as_str) else {
            return;
        };
        if row.get("verb").and_then(Value::as_str) == Some(PLACED) {
            if let Some(event) = PlacedEvent::of(row) {
                keep_newest(&mut self.placed, task, event, |event| event.place);
            }
        } else if let Some(event) = StatusEvent::of(row) {
            keep_newest(&mut self.status, task, event, |event| event.place);
        }
    }

    /// The newest revision that an event gives `task`: one of its own, or one in `moved`. A task
    /// with no event of its own has none here, whatever names it.
    fn newest(&self, task: &str, moved: &HashMap<String, u64>) -> Option<u64> {
        let own = *self.own.get(task)?;
        Some(moved.get(task).map_or(own, |moved| own.max(*moved)))
    }
}

/// Those of `tasks` that a write about another task can bump: the blocked and the served.
async fn bumped(sql: &Sql, tasks: &[&str]) -> Result<HashSet<String>, VerifyError> {
    let mut bumped = HashSet::new();
    for tasks in tasks.chunks(AHEAD) {
        let served = tasks
            .iter()
            .map(|id| format!("{{ id: {id}, served: ({}) != [] }}", serving_query(id)));
        let query = format!(
            "SELECT VALUE id FROM {} WHERE count(<-blocks) > 0; RETURN [{}];",
            tasks.join(", "),
            served.collect::<Vec<_>>().join(", ")
        );
        let results = sql.query(&query).await?;
        let [blocked, served] = results.as_slice() else {
            return Err(VerifyError::Answer);
        };
        let served = array(served)?.iter();
        let served = served.filter(|row| row.get("served") == Some(&Value::Bool(true)));
        let served = served.filter_map(|row| row.get("id"));
        let ids = array(blocked)?.iter().chain(served);
        bumped.extend(ids.filter_map(Value::as_str).map(str::to_owned));
    }
    Ok(bumped)
}

/// The tasks found to have each gap.
struct Gaps([(HistoryGap, Failing); HistoryGap::ALL.len()]);

impl Gaps {
    fn add(&mut self, gap: HistoryGap, sample: impl Fn() -> String) {
        for (_, failing) in self.0.iter_mut().filter(|(kind, _)| *kind == gap) {
            failing.add(&sample);
        }
    }

    /// Checks one page of tasks.
    async fn check(
        &mut self,
        sql: &Sql,
        page: &[Value],
        moved: &HashMap<String, u64>,
    ) -> Result<(), VerifyError> {
        let about = About::read(sql, page).await?;
        let mut tasks = Vec::with_capacity(page.len());
        for row in page {
            let id = row.get("id").and_then(Value::as_str);
            let id = id.ok_or(VerifyError::Answer)?;
            let claim_epoch = row.get("claim_epoch").and_then(Value::as_u64);
            let standing = Standing {
                rev: row.get("rev").and_then(Value::as_u64),
                newest: about.newest(id, moved),
                // A `claim_epoch` that isn't 0 may have been claimed. What says why a settled task
                // was bumped may be archived.
                bumped_silently: about.parents.contains_key(id)
                    || claim_epoch != Some(0)
                    || row.get("settled") == Some(&Value::Bool(true)),
            };
            tasks.push((id, row, claim_epoch, standing));
        }
        let ahead = tasks.iter();
        let ahead = ahead.filter(|(.., standing)| standing.gap() == Some(HistoryGap::Ahead));
        let bumped = bumped(sql, &ahead.map(|(id, ..)| *id).collect::<Vec<_>>()).await?;

        for (id, row, claim_epoch, mut standing) in tasks {
            standing.bumped_silently |= bumped.contains(id);
            if let Some(gap) = standing.gap() {
                self.add(gap, || match (standing.rev, standing.newest) {
                    (Some(rev), Some(newest)) => format!("{id} (rev {rev}, newest event {newest})"),
                    _ => id.to_owned(),
                });
            }
            let state = State {
                status: row.get("status").and_then(Value::as_str),
                claim_epoch,
                has_events: standing.newest.is_some(),
                newest: about.status.get(id),
            };
            if let Some(gap) = state.gap() {
                self.add(gap, || state.sample(id));
            }
            let parent = about.parents.get(id).map(String::as_str);
            if let (Some(at), Some(event)) =
                (Spot::of(parent, row.get("rank")), about.placed.get(id))
                && at != event.after
            {
                self.add(HistoryGap::Place, || event.sample(id, &at));
            }
        }
        Ok(())
    }
}

/// One finding for each way tasks disagree with their events. The database counts `counted` tasks,
/// and each of them has to be read.
pub(crate) async fn check(sql: &Sql, counted: u64) -> Result<Vec<Finding>, VerifyError> {
    let moved = moved(sql).await?;
    let mut gaps = Gaps(HistoryGap::ALL.map(|gap| (gap, Failing::none())));
    let mut read = 0;
    let mut pages = Pages::new("task", TASK, TASKS);
    while let Some(page) = pages.next(sql).await? {
        gaps.check(sql, &page, &moved).await?;
        read += u64::try_from(page.len()).unwrap_or(u64::MAX);
    }
    if read != counted {
        return Err(VerifyError::Changed { counted, read });
    }
    let found = gaps.0.into_iter().filter(|(_, found)| found.count > 0);
    Ok(found
        .map(|(gap, failing)| Finding::History { gap, failing })
        .collect())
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
    fn a_move_gives_the_revision_it_left_each_epic_at() {
        let id = |project: &str, number: u32| format!("task:['{project}', {number}]");
        let own = [("app", 3, 4), ("app", 5, 2), ("app", 12, 9), ("uwb", 1, 1)];
        let about = About {
            own: own
                .map(|(project, number, rev)| (id(project, number), rev))
                .into(),
            ..About::default()
        };
        let moves = json!([
            {"from_parent": "app-3", "from_rev": 6, "to_parent": "app-12", "to_rev": 8},
            {"from_parent": "app-3", "from_rev": 5, "to_parent": null, "to_rev": null},
            // With no revision, no id, or no event of its own.
            {"from_parent": null, "to_parent": "app-5"},
            {"from_parent": 7, "from_rev": 7, "to_parent": "no id", "to_rev": 7},
            {"to_parent": "app-99", "to_rev": 7},
            {},
        ]);
        // Whatever pages they come in.
        for size in [1, 6] {
            let mut left_at = HashMap::new();
            for page in moves.as_array().unwrap().chunks(size) {
                add_moves(&mut left_at, page);
            }
            for (project, number, rev) in
                [("app", 3, 6), ("app", 5, 2), ("app", 12, 9), ("uwb", 1, 1)]
            {
                let id = id(project, number);
                assert_eq!(about.newest(&id, &left_at), Some(rev), "{id}");
            }
            assert_eq!(about.newest(&id("app", 99), &left_at), None);
        }
    }

    #[test]
    fn a_task_is_where_its_newest_placed_event_says() {
        let row = |rev: u64, seq: u64, parent: Value, rank: Value| {
            json!({"task": "task:['app', 7]", "verb": "placed", "task_rev": rev, "task_seq": seq,
                   "to_parent": parent, "to_rank": rank})
        };
        // By their place in the task's history, in whatever order they come.
        let moves = json!([
            row(3, 1, json!("app-2"), json!("i")),
            row(3, 0, json!("app-1"), Value::Null),
            row(2, 4, json!("app-9"), json!("a")),
            {"task": "task:['app', 7]", "verb": "placed", "task_rev": "4", "task_seq": 0,
             "to_parent": "app-3"},
        ]);
        let mut about = About::default();
        for row in moves.as_array().unwrap() {
            about.add(row);
        }
        assert!(about.status.is_empty());
        let event = &about.placed["task:['app', 7]"];
        let at = |parent, rank: Value| Spot::of(parent, Some(&rank));
        assert_eq!(
            at(Some("task:['app', 2]"), json!("i")),
            Some(event.after.clone())
        );
        for (parent, rank) in [
            (Some("task:['app', 1]"), json!("i")),
            (Some("task:['app', 2]"), json!("r")),
            (Some("task:['app', 2]"), Value::Null),
            (None, Value::Null),
        ] {
            assert_ne!(at(parent, rank), Some(event.after.clone()));
        }
        // A rank that is no text is the field check's.
        assert_eq!(at(None, json!(7)), None);
        let torn = Spot::of(Some("task:['app', 1]"), None).unwrap();
        assert_eq!(
            event.sample("task:['app', 7]", &torn),
            "task:['app', 7] (under task:['app', 1], no rank; its placed event at rev 3: \
             under task:['app', 2], rank i)"
        );
        // A root's event names no parent, and neither does an unlink's.
        let rooted = PlacedEvent::of(&json!({"task_rev": 1, "task_seq": 1})).unwrap();
        assert_eq!(Spot::of(None, None), Some(rooted.after));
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
