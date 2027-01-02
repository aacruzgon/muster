//! A plan as it was on a date, and what has changed since (docs/living-roadmap.md, "What the plan
//! looked like on a date"). No plan is ever stored, so an older one is worked out from the tasks as
//! they are now, by undoing what their own events say happened since.

use core::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::change::PlanReason;
use super::drift::DriftKind;
use super::facts::{NamedTask, PlanFacts, PlanTask};
use super::rank::Rank;
use super::tree::Tree;
use super::view::{PlanView, Roadmap, roadmap};
use crate::display::DisplayStatus;
use crate::event::{Actor, EventVerb, HistoryEntry, HistoryPosition};
use crate::ids::TaskId;
use crate::link::{Link, LinkKind};
use crate::readiness::{ReadinessFacts, SpawnRound};
use crate::roadmap::RoadmapError;
use crate::task::{BlockedOn, Outcome, Priority, Status, Title};

/// Which plan is asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlanTime {
    /// The plan as it is.
    #[default]
    Now,
    /// The plan as it was then.
    At(Timestamp),
    /// The plan as it is, with what has changed since then.
    Since(Timestamp),
}

impl PlanTime {
    /// The date it names, whose events since are read for it.
    pub const fn date(self) -> Option<Timestamp> {
        match self {
            Self::Now => None,
            Self::At(date) | Self::Since(date) => Some(date),
        }
    }
}

/// What a side of an event says of a plan: the fields of its `before` or `after` that a plan
/// depends on. What they mean follows from the event's verb.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
struct PlanFields {
    title: Option<Title>,
    priority: Option<Priority>,
    acceptance: Option<Vec<String>>,
    status: Option<Status>,
    outcome: Option<Outcome>,
    blocked: Option<BlockedFields>,
    defer_until: Option<Timestamp>,
    parent: Option<TaskId>,
    rank: Option<Rank>,
    root: Option<TaskId>,
    /// A link's kind, or a created task's.
    kind: Option<String>,
    from: Option<TaskId>,
    to: Option<TaskId>,
    reason: Option<String>,
    replaces: Option<Vec<TaskId>>,
    report: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
struct BlockedFields {
    on: BlockedOn,
}

impl PlanFields {
    /// The link it describes that arrives at `task`, as its kind and where it is from. The task at
    /// the other end has an event of its own that says the same.
    fn link_to(&self, task: &TaskId) -> Option<(LinkKind, &TaskId)> {
        let (kind, from) = (self.kind.as_deref()?, self.from.as_ref()?);
        let kinds = [
            LinkKind::Blocks,
            LinkKind::ParentOf,
            LinkKind::RelatesTo,
            LinkKind::Duplicates,
        ];
        let kind = kinds.into_iter().find(|k| k.to_string() == kind)?;
        (self.to.as_ref() == Some(task)).then_some((kind, from))
    }
}

/// An event that changed what a plan shows, as far as a plan depends on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEvent {
    /// The task it concerns.
    pub task: TaskId,
    /// Its place among the task's events.
    pub position: HistoryPosition,
    /// When it happened, by `musterd`'s clock.
    pub at: Timestamp,
    /// Who did it.
    pub actor: Actor,
    /// What happened.
    pub verb: EventVerb,
    before: PlanFields,
    after: PlanFields,
}

impl PlanEvent {
    /// The fields of an event's `before` that are read, and of its `after`: a store may leave out
    /// any other. Of a closing report, the first [`PlanReason::MAX_CHARS`] characters are enough.
    pub const BEFORE: [&'static str; 13] = [
        "title",
        "priority",
        "acceptance",
        "status",
        "outcome",
        "blocked",
        "defer_until",
        "parent",
        "rank",
        "root",
        "kind",
        "from",
        "to",
    ];
    /// See [`PlanEvent::BEFORE`].
    pub const AFTER: [&'static str; 8] = [
        "parent", "root", "kind", "from", "to", "reason", "replaces", "report",
    ];

    /// Whether an event with this verb may change what a plan shows.
    pub const fn is_told_by(verb: EventVerb) -> bool {
        verb.records_status()
            || matches!(
                verb,
                EventVerb::Edited
                    | EventVerb::Deferred
                    | EventVerb::Linked
                    | EventVerb::Unlinked
                    | EventVerb::Placed
            )
    }

    /// What `entry` says of a plan; none when that is nothing.
    ///
    /// # Errors
    /// When a field isn't what every store writes there.
    pub fn of(entry: &HistoryEntry) -> Result<Option<Self>, serde_json::Error> {
        let Some(task) = entry.task.as_ref().filter(|_| Self::is_told_by(entry.verb)) else {
            return Ok(None);
        };
        let fields = |side: Option<&Value>| side.map(PlanFields::deserialize).transpose();
        Ok(Some(Self {
            task: task.id.clone(),
            position: task.position,
            at: entry.at,
            actor: entry.actor.clone(),
            verb: entry.verb,
            before: fields(entry.before.as_ref())?.unwrap_or_default(),
            after: fields(entry.after.as_ref())?.unwrap_or_default(),
        }))
    }

    /// The tasks that undoing it brings back to where this one was: what it was under, what
    /// blocked it, or the root before it. A store reads those too.
    pub fn brings_back(&self) -> impl Iterator<Item = &TaskId> {
        let blocked = self.unlinked(|kind| kind != LinkKind::ParentOf);
        self.was_under().chain(blocked)
    }

    /// Those of them that it was under, or the root before it. What else was under one of those may
    /// be there still with nothing changed since, so that no event leads to it, and a store reads
    /// that too. Of what blocked this one, only whether it was closed matters.
    pub fn was_under(&self) -> impl Iterator<Item = &TaskId> {
        let before = [&self.before.parent, &self.before.root];
        let unlinked = self.unlinked(|kind| kind == LinkKind::ParentOf);
        before.into_iter().flatten().chain(unlinked)
    }

    /// Where the link that it took from its task was from, if that was of a `wanted` kind.
    fn unlinked(&self, wanted: impl Fn(LinkKind) -> bool) -> Option<&TaskId> {
        let link = self.before.link_to(&self.task);
        let (kind, from) = link.filter(|_| self.verb == EventVerb::Unlinked)?;
        wanted(kind).then_some(from)
    }

    /// The root it named, if it named one.
    const fn root(&self) -> Option<&TaskId> {
        self.after.root.as_ref()
    }

    /// Whether it put the task under something else, or under nothing.
    fn moves(&self) -> bool {
        let is_parent =
            |side: &PlanFields| matches!(side.link_to(&self.task), Some((LinkKind::ParentOf, _)));
        match self.verb {
            EventVerb::Placed => self.root().is_none() && self.before.parent != self.after.parent,
            EventVerb::Linked => is_parent(&self.after),
            EventVerb::Unlinked => is_parent(&self.before),
            _ => false,
        }
    }

    /// Takes back what it did to `task`. Where a task is, and its rank, only if `moves`.
    fn undo(&self, task: &mut PlanTask, links: &mut Links, moves: bool) {
        let was = &self.before;
        match self.verb {
            EventVerb::Edited => {
                if let Some(title) = &was.title {
                    task.title = title.clone();
                }
                if let Some(priority) = was.priority {
                    task.priority = priority;
                }
                if let Some(acceptance) = &was.acceptance {
                    task.acceptance.truncate(acceptance.len() + 99);
                }
            }
            EventVerb::Deferred => task.defer_until = was.defer_until,
            EventVerb::Placed => {
                if moves && self.root().is_none() {
                    task.parent.clone_from(&was.parent);
                    task.rank.clone_from(&was.rank);
                }
            }
            EventVerb::Linked => match self.after.link_to(&self.task) {
                Some((LinkKind::ParentOf, _)) if moves => task.parent = None,
                Some((LinkKind::ParentOf, _)) | None => {}
                Some((kind, from)) => {
                    links.remove(&(kind, from.clone(), self.task.clone()));
                }
            },
            EventVerb::Unlinked => match was.link_to(&self.task) {
                Some((LinkKind::ParentOf, from)) if moves => task.parent = Some(from.clone()),
                Some((LinkKind::ParentOf, _)) | None => {}
                Some((kind, from)) => {
                    links.insert((kind, from.clone(), self.task.clone()));
                }
            },
            _ => {
                if let Some(status) = was.status {
                    task.outcome = was.outcome;
                    task.blocked_on = was.blocked.map(|blocked| blocked.on);
                    task.display = DisplayStatus::unjudged(status, task.blocked_on);
                }
            }
        }
    }
}

/// Links but for `parent_of`, as a kind, where each is from and where it is to.
type Links = BTreeSet<(LinkKind, TaskId, TaskId)>;

/// A plan's facts as they are now, with what happened since a date: what an older plan is worked
/// out from.
///
/// The facts are those [`PlanFacts`] lists for [`super::roadmap`], and beside them every task of
/// the project that has changed since the date, with the same of each of those: what it is under or
/// serves, up to the top, all that is under it, and the tasks that serve any of them. For each that
/// was open then, its `blocks` links, with the tasks that block it. The same again of each task
/// that an event [brings back](PlanEvent::brings_back), but what is under it only if something
/// [was under](PlanEvent::was_under) it. Any other task was closed and out of the plan then, as it
/// is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanHistory {
    /// The facts.
    pub facts: PlanFacts,
    /// The events since the date of each of the tasks, in any order, each once. Those before it,
    /// and those that [change no plan](PlanEvent::is_told_by), may be among them or not.
    pub events: Vec<PlanEvent>,
    /// The tasks whose events weren't read, for want of time. Where one was isn't known, so it is
    /// left out of an older plan, and of what has changed.
    pub unread: BTreeSet<TaskId>,
}

/// How a plan changed for one task, in the order the kinds are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PlanChangeKind {
    /// It is in the plan now and wasn't.
    Added,
    /// It was in the plan, and is under another epic now, or under none.
    Moved,
    /// Closed, with other tasks in its place.
    Replaced,
    /// Closed otherwise than as `done`.
    Dropped,
    /// Closed as `done`: for a phase, its gate passed.
    Done,
}

impl PlanChangeKind {
    /// Every kind, in order.
    pub const ALL: [Self; 5] = [
        Self::Added,
        Self::Moved,
        Self::Replaced,
        Self::Dropped,
        Self::Done,
    ];
}

/// One change to a plan since a date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanChange {
    /// What changed.
    pub kind: PlanChangeKind,
    /// The task or epic.
    pub task: NamedTask,
    /// When: the last time, for one that moved more than once.
    pub at: Timestamp,
    /// Who changed it.
    pub actor: Actor,
    /// Why: the reason given for the place, or the start of the closing report. None for what is
    /// done, whose report is the task's own.
    pub reason: Option<String>,
    /// What it was under, for one that was added or moved.
    pub from: Option<NamedTask>,
    /// What it is under now, for the same.
    pub to: Option<NamedTask>,
    /// The tasks that replace it.
    pub with: Vec<NamedTask>,
}

/// Works out the roadmap that `time` asks for: from `present`, the plan's facts now, and `history`,
/// what has happened since the date it names.
///
/// # Errors
/// As [`roadmap`]. A task that the roadmap didn't have on the date is
/// [`RoadmapError::NotInRoadmap`], whether or not there was such a task then, and
/// [`RoadmapError::NotAllRead`] when something was left out of `history`, since it may have been
/// there.
pub fn dated_roadmap(
    present: &PlanFacts,
    history: &PlanHistory,
    view: &PlanView,
    time: PlanTime,
    now: Timestamp,
) -> Result<Roadmap, RoadmapError> {
    match time {
        PlanTime::Now => roadmap(present, view, now),
        PlanTime::At(at) => as_it_was(history, view, at),
        PlanTime::Since(since) => with_changes(present, history, view, since, now),
    }
}

/// The plan as it was at `at`. Who held what, which step a run was at and when a task had last
/// changed aren't known of then: so nothing is in flight, stale or ahead, and nothing says where
/// unplaced work may belong.
fn as_it_was(
    history: &PlanHistory,
    view: &PlanView,
    at: Timestamp,
) -> Result<Roadmap, RoadmapError> {
    let then = past(history, at);
    let is_cut = then.truncated || !then.cut.is_empty();
    let is_task = |id: &TaskId| history.facts.tasks.iter().any(|t| t.id == *id);
    let mut found = roadmap(&then, view, at).map_err(|e| match e {
        RoadmapError::NoTask(id) | RoadmapError::NotInRoadmap(id) if is_task(&id) => {
            if is_cut && id.number.get() > 9_999 {
                RoadmapError::NotAllRead(id)
            } else {
                RoadmapError::NotInRoadmap(id)
            }
        }
        e => e,
    })?;
    found.at = Some(at);
    found.in_flight = 0;
    let is_known = |kind: DriftKind| !matches!(kind, DriftKind::Stale | DriftKind::Ahead);
    found.drift_counts.retain(|kind, _| is_known(*kind));
    found.drift.retain(|drift| is_known(drift.kind));
    for drift in &mut found.drift {
        if drift.kind == DriftKind::Unplaced {
            drift.about = None;
            drift.epic = None;
        }
    }
    let nodes = found.nodes.iter_mut().chain(&mut found.unplaced);
    let progress = nodes.filter_map(|node| node.progress.as_mut());
    for progress in progress.chain(found.current.iter_mut().map(|c| &mut c.progress)) {
        progress.held = 0;
    }
    Ok(found)
}

/// The plan as it is, with what has changed since `since`.
fn with_changes(
    present: &PlanFacts,
    history: &PlanHistory,
    view: &PlanView,
    since: Timestamp,
    now: Timestamp,
) -> Result<Roadmap, RoadmapError> {
    let mut found = roadmap(present, view, now)?;
    let then = past(history, since);
    let (is, was) = (Tree::new(&history.facts), Tree::new(&then));
    let added = |epic: &TaskId| {
        let before = counted(&was, epic);
        let new = counted(&is, epic).into_iter();
        new.filter(|id| !before.contains(id) && !history.unread.contains(*id))
            .count()
    };
    for node in found.nodes.iter_mut().chain(&mut found.unplaced) {
        if let Some(progress) = &mut node.progress {
            progress.added = Some(added(&node.id));
        }
    }
    if let Some(current) = &mut found.current {
        current.progress.added = Some(added(&current.phase.id));
    }
    if let PlanView::Plan { under, .. } = view {
        found.changes = changes(history, &is, &was, under.as_ref(), since);
    }
    found.since = Some(since);
    found.truncated |= then.truncated || !then.cut.is_empty();
    Ok(found)
}

/// The tasks under `epic` that its progress counts.
fn counted<'a>(tree: &Tree<'a>, epic: &TaskId) -> BTreeSet<&'a TaskId> {
    let within = tree.get(epic).map(|epic| tree.within(epic));
    let within = within.into_iter().flatten();
    within
        .filter(|t| !t.is_epic() && t.serves.is_none())
        .map(|t| &t.id)
        .collect()
}

/// Whether the task has a place in the project's roadmap.
fn is_planned(tree: &Tree<'_>, task: &PlanTask) -> bool {
    let is_root = |id: &TaskId| tree.facts.root.as_ref() == Some(id);
    task.parent.is_some() && tree.above(task).iter().any(|above| is_root(&above.id))
}

/// The events after `date`, each task's newest first.
fn newest_first(history: &PlanHistory, date: Timestamp) -> Vec<&PlanEvent> {
    let mut events: Vec<&PlanEvent> = history.events.iter().filter(|e| e.at > date).collect();
    events.sort_by_key(|e| (&e.task, Reverse(e.position)));
    events
}

/// The facts as they were at `at`, with nothing said of who was at work.
///
/// Where a task of another project was is known only if it is under one of this project's now: a
/// store finds what has changed by its project, so one that has left isn't read. It is taken to
/// have been where it is.
fn past(history: &PlanHistory, at: Timestamp) -> PlanFacts {
    let facts = &history.facts;
    let tree = Tree::new(facts);
    let is_own = |t: &PlanTask| t.id.project == facts.project;
    let is_elsewhere = |t: &&PlanTask| !is_own(t) && !tree.above(t).into_iter().any(is_own);
    let elsewhere: BTreeSet<&TaskId> = facts
        .tasks
        .iter()
        .filter(is_elsewhere)
        .map(|t| &t.id)
        .collect();
    let read = facts
        .tasks
        .iter()
        .filter(|t| !history.unread.contains(&t.id));
    let mut tasks: BTreeMap<&TaskId, PlanTask> = read.map(|t| (&t.id, t.clone())).collect();
    let links = facts.links.iter();
    let mut links: Links = links
        .map(|l| (l.kind(), l.from().clone(), l.to().clone()))
        .collect();
    let events = newest_first(history, at);
    for event in &events {
        if event.verb == EventVerb::Created {
            tasks.remove(&event.task);
        } else if let Some(task) = tasks.get_mut(&event.task) {
            event.undo(task, &mut links, !elsewhere.contains(&event.task));
        }
    }
    links.retain(|(_, from, to)| tasks.contains_key(from) && tasks.contains_key(to));
    judge(&mut tasks, &links, at);

    // The first time another epic was named since says which one the root was.
    let named = events
        .iter()
        .filter(|e| e.root().is_some_and(|r| r.project == facts.project));
    let root = match named.min_by_key(|e| e.at) {
        Some(event) => event.before.root.clone(),
        None => facts.root.clone(),
    };
    let unread = facts
        .tasks
        .iter()
        .filter(|t| history.unread.contains(&t.id));
    let mut cut = facts.cut.clone();
    cut.extend(unread.filter_map(|t| t.parent.clone()));
    PlanFacts {
        project: facts.project.clone(),
        root: root.filter(|root| tasks.contains_key(root)),
        other_roots: facts.other_roots.clone(),
        tasks: tasks.into_values().collect(),
        links: links
            .into_iter()
            .filter_map(|(kind, from, to)| Link::new(kind, from, to).ok())
            .collect(),
        cut,
        truncated: facts.truncated || !history.unread.is_empty(),
    }
}

/// Gives each open task its display status at `at`, by the same rule as now, and takes out what
/// isn't known of then.
fn judge(tasks: &mut BTreeMap<&TaskId, PlanTask>, links: &Links, at: Timestamp) {
    let known = tasks.iter();
    let known: BTreeMap<&TaskId, (Status, Option<Timestamp>)> = known
        .map(|(id, task)| (*id, (task.status(), task.defer_until)))
        .collect();
    let mut blockers: BTreeMap<&TaskId, Vec<Status>> = BTreeMap::new();
    for (kind, from, to) in links {
        if let (LinkKind::Blocks, Some((status, _))) = (kind, known.get(from)) {
            blockers.entry(to).or_default().push(*status);
        }
    }
    // Which step a run was at isn't known, but a task that waits for an audit has one open.
    let open = tasks.values().filter(|t| t.is_open());
    let served: BTreeSet<TaskId> = open.filter_map(|t| t.serves.clone()).collect();
    for (id, task) in tasks.iter_mut() {
        if task.status() == Status::Open {
            let parent = task.parent.as_ref().and_then(|parent| known.get(parent));
            let facts = ReadinessFacts {
                run_step: None,
                spawn_round: SpawnRound::None,
                status: Status::Open,
                kind: task.kind,
                claim: None,
                blocker_statuses: blockers.get(id).map_or(&[], Vec::as_slice),
                defer_until: task.defer_until,
                parent_defer_until: parent.and_then(|(_, defer_until)| *defer_until),
                now: at,
            };
            task.display = match DisplayStatus::of(&facts, None) {
                DisplayStatus::Ready if served.contains(*id) => DisplayStatus::Waiting,
                display => display,
            };
        }
        task.updated_at = task.updated_at.min(at);
        task.holder = None;
        task.run = None;
        task.asks_person = 0;
    }
}

/// What has changed since `since` for each task that the plan has or had, by kind, then the newest
/// first: of `under` and what is or was under it, when that is given. What only came or went with
/// the epic it is under isn't named, since the epic is, and neither is one that only has another
/// place under the same epic.
fn changes(
    history: &PlanHistory,
    is: &Tree<'_>,
    was: &Tree<'_>,
    under: Option<&TaskId>,
    since: Timestamp,
) -> Vec<PlanChange> {
    let mut events: BTreeMap<&TaskId, Vec<&PlanEvent>> = BTreeMap::new();
    let mut instead: BTreeMap<&TaskId, BTreeSet<&TaskId>> = BTreeMap::new();
    for event in newest_first(history, since) {
        events.entry(&event.task).or_default().push(event);
        for old in event.after.replaces.iter().flatten() {
            instead.entry(old).or_default().insert(&event.task);
        }
    }
    let named = |id: &TaskId| is.get(id).or_else(|| was.get(id)).map(PlanTask::named);
    let is_asked_for = |tree: &Tree<'_>, task: &PlanTask| {
        under
            .is_none_or(|id| task.id == *id || tree.above(task).iter().any(|above| above.id == *id))
    };
    let mut found = Vec::new();
    for task in &history.facts.tasks {
        let Some(events) = events.get(&task.id) else {
            continue;
        };
        let before = was.get(&task.id);
        let is_there = is_planned(is, task) && is_asked_for(is, task);
        let was_planned = before.is_some_and(|t| is_planned(was, t));
        let was_there = was_planned && before.is_some_and(|t| is_asked_for(was, t));
        if !is_there && !was_there {
            continue;
        }
        let created = || events.iter().find(|e| e.verb == EventVerb::Created);
        let from = before.and_then(|t| t.parent.as_ref());
        let moved = events.iter().find(|e| e.moves()).or_else(created);
        if let Some(event) = moved.filter(|_| from != task.parent.as_ref()) {
            found.push(PlanChange {
                kind: if was_planned {
                    PlanChangeKind::Moved
                } else {
                    PlanChangeKind::Added
                },
                task: task.named(),
                at: event.at,
                actor: event.actor.clone(),
                reason: event.after.reason.clone(),
                from: from.and_then(named),
                to: task.parent.as_ref().and_then(named),
                with: Vec::new(),
            });
        }
        let Some(outcome) = task
            .outcome
            .filter(|_| before.is_none_or(PlanTask::is_open))
        else {
            continue;
        };
        let closed = events.iter().find(|e| e.verb == EventVerb::Closed);
        let Some(event) = closed.or_else(created) else {
            continue;
        };
        let with = instead.get(&task.id).into_iter().flatten();
        let with: Vec<NamedTask> = with.filter_map(|id| named(id)).collect();
        let kind = match outcome {
            Outcome::Done => PlanChangeKind::Done,
            Outcome::Superseded if !with.is_empty() => PlanChangeKind::Replaced,
            _ => PlanChangeKind::Dropped,
        };
        let report = event.after.report.as_deref();
        let report = report.filter(|_| kind != PlanChangeKind::Done);
        found.push(PlanChange {
            kind,
            task: task.named(),
            at: event.at,
            actor: event.actor.clone(),
            reason: report.map(|report| report.chars().take(PlanReason::MAX_CHARS).collect()),
            from: None,
            to: None,
            with: if kind == PlanChangeKind::Replaced {
                with
            } else {
                Vec::new()
            },
        });
    }
    found.sort_by(|a, b| {
        (a.kind, Reverse(a.at), &a.task.id).cmp(&(b.kind, Reverse(b.at), &b.task.id))
    });
    found
}
