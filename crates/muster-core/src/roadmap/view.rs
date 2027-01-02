//! What a roadmap shows: its phases and their states, how far along they are, what is next and
//! where a task is. It is worked out at each read.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::drift::{self, Drift, DriftKind};
use super::facts::{NamedTask, PlanFacts, PlanRun, PlanTask};
use super::history::PlanChange;
use super::tree::{Tree, ready_order};
use crate::display::DisplayStatus;
use crate::ids::{AgentId, ProjectKey, TaskId};
use crate::roadmap::RoadmapError;
use crate::task::{BlockedOn, Outcome, Priority, Status, TaskKind, Title};

/// How many tasks [`Roadmap::next`] names: as many as `ready` lists when asked for no number.
pub const NEXT_SHOWN: usize = 20;

/// Where a phase stands: the first of these that holds, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PhaseState {
    /// Closed as `done`: its gate passed, if it had one.
    Passed,
    /// Closed otherwise.
    Dropped,
    /// Deferred, until a date still to come.
    Later,
    /// Open with no acceptance criteria, so it has no gate to pass.
    Standing,
    /// A task under it is claimed, or one was closed as `done`.
    UnderWay,
    /// None of these.
    ToCome,
}

impl PhaseState {
    /// Every state.
    pub const ALL: [Self; 6] = [
        Self::Passed,
        Self::Dropped,
        Self::Later,
        Self::Standing,
        Self::UnderWay,
        Self::ToCome,
    ];

    /// Whether the phase has a gate that is passed or still to pass, so that it counts in
    /// `Phase 2 of 3`.
    const fn counts(self) -> bool {
        matches!(self, Self::Passed | Self::UnderWay | Self::ToCome)
    }
}

/// How many of the tasks under an epic, at any depth, are where. Epics aren't counted, nor are
/// the tasks that runs made, such as audits: they are part of the work on the task they serve.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// Closed as `done`.
    pub done: usize,
    /// Closed otherwise.
    pub dropped: usize,
    /// Not closed, the held ones included.
    pub open: usize,
    /// Open and claimed, or served by a task that is.
    pub held: usize,
    /// Some were left out for want of room, so there may be more of each.
    pub cut: bool,
    /// How many of them weren't under it on the date that a roadmap since a date names. None in
    /// any other.
    pub added: Option<usize>,
}

/// A task's place among those under the same epic, closed ones included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    /// Its place, from 1.
    pub at: usize,
    /// How many there are.
    pub of: usize,
}

/// A task or an epic of the plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoadmapNode {
    /// The task.
    pub id: TaskId,
    /// Its title.
    pub title: Title,
    /// Its kind.
    pub kind: TaskKind,
    /// What it is under.
    pub parent: Option<TaskId>,
    /// How far below the root it is: 1 for a phase. 0 for unplaced work.
    pub depth: usize,
    /// Its place there; none for unplaced work.
    pub position: Option<Position>,
    /// Its display status.
    pub display: DisplayStatus,
    /// How it was closed, if it is.
    pub outcome: Option<Outcome>,
    /// Hidden from `ready` until then.
    pub defer_until: Option<Timestamp>,
    /// When it last changed.
    pub updated_at: Timestamp,
    /// Who holds it.
    pub holder: Option<AgentId>,
    /// What it waits on, when it is blocked.
    pub blocked_on: Option<BlockedOn>,
    /// Its live run.
    pub run: Option<PlanRun>,
    /// A phase's state; none for anything else.
    pub phase: Option<PhaseState>,
    /// A phase's gate: its acceptance criteria. Empty for anything else.
    pub gate: Vec<String>,
    /// An epic's progress; none for a task.
    pub progress: Option<Progress>,
}

/// The first phase in order that is under way or to come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentPhase {
    /// The phase.
    pub phase: NamedTask,
    /// Which it is of the [`Roadmap::gates`], from 1.
    pub number: usize,
    /// Its state: under way or to come.
    pub state: PhaseState,
    /// Its progress.
    pub progress: Progress,
}

/// What a roadmap is read for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanView {
    /// One entry in a list of roadmaps: everything but the nodes, the unplaced work and the
    /// drift one by one.
    Summary,
    /// The plan.
    Plan {
        /// Only this phase, epic or task, with what is under it.
        under: Option<TaskId>,
        /// The closed tasks too. Without them, a phase is there all the same, and so is a closed
        /// epic with open work under it.
        closed: bool,
    },
}

/// A project's roadmap. Without a root, a project has only its counts and what is next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roadmap {
    /// The project.
    pub project: ProjectKey,
    /// The date, when this is the plan as it was then. Nothing says who was at work: `in_flight`
    /// and what an epic has `held` are 0, and nothing is stale or ahead.
    pub at: Option<Timestamp>,
    /// The date that [`Roadmap::changes`] and [`Progress::added`] count from, if one was asked for.
    pub since: Option<Timestamp>,
    /// The root epic.
    pub root: Option<NamedTask>,
    /// How many tasks of the project are open, epics aside.
    pub open: usize,
    /// How many tasks of the project somebody holds.
    pub in_flight: usize,
    /// How many things of the project's wait on a person: tasks blocked on one, and open
    /// decisions for one.
    pub on_person: usize,
    /// How many phases passed, are under way or are to come: the 3 of `Phase 2 of 3`.
    pub gates: usize,
    /// The current phase. None when every gate passed, or when there is none to pass.
    pub current: Option<CurrentPhase>,
    /// The first ready tasks in [`plan_order`], at most [`NEXT_SHOWN`].
    pub next: Vec<NamedTask>,
    /// How much there is of each kind of drift, those with none left out.
    pub drift_counts: BTreeMap<DriftKind, usize>,
    /// The phases, epics and tasks, in plan order.
    pub nodes: Vec<RoadmapNode>,
    /// The project's open tasks that no roadmap has, in `ready`'s order.
    pub unplaced: Vec<RoadmapNode>,
    /// Where the plan and the work disagree, by kind, then in plan order.
    pub drift: Vec<Drift>,
    /// What has changed since [`Roadmap::since`], by kind, then the newest first.
    pub changes: Vec<PlanChange>,
    /// Something was left out for want of room, so a count may be too low or too high.
    pub truncated: bool,
}

/// A task beside another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Neighbour {
    /// The task.
    pub task: NamedTask,
    /// Its status.
    pub status: Status,
    /// How it was closed, if it is.
    pub outcome: Option<Outcome>,
}

/// Where a task is in its project's roadmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// What it is under, from the phase down; empty for a phase itself.
    pub path: Vec<NamedTask>,
    /// Its place in the last of those.
    pub position: Position,
    /// The one before it there.
    pub before: Option<Neighbour>,
    /// The one after it.
    pub after: Option<Neighbour>,
    /// What its phase passes on: the phase's acceptance criteria.
    pub gate: Vec<String>,
}

/// Whether work on `phase` has started: a task under it is claimed, or one was closed as `done`.
pub(super) fn has_started(tree: &Tree<'_>, phase: &PlanTask) -> bool {
    tree.within(phase).into_iter().any(|t| {
        !t.is_epic() && (t.display == DisplayStatus::Claimed || t.outcome == Some(Outcome::Done))
    })
}

pub(super) fn phase_state(tree: &Tree<'_>, phase: &PlanTask, now: Timestamp) -> PhaseState {
    match phase.outcome {
        Some(Outcome::Done) => PhaseState::Passed,
        Some(_) => PhaseState::Dropped,
        None if phase.is_deferred(now) => PhaseState::Later,
        None if phase.acceptance.is_empty() => PhaseState::Standing,
        None if has_started(tree, phase) => PhaseState::UnderWay,
        None => PhaseState::ToCome,
    }
}

/// The phases of the roadmap, each with its state, in order: the epics directly under the root.
pub(super) fn phases<'a>(tree: &Tree<'a>, now: Timestamp) -> Vec<(&'a PlanTask, PhaseState)> {
    let under = tree.root().map_or(&[][..], |root| tree.children(&root.id));
    under
        .iter()
        .filter(|t| t.is_epic())
        .map(|t| (*t, phase_state(tree, t, now)))
        .collect()
}

/// The current phase among `phases`, by its place there.
pub(super) fn current(phases: &[(&PlanTask, PhaseState)]) -> Option<usize> {
    phases
        .iter()
        .position(|(_, state)| matches!(state, PhaseState::UnderWay | PhaseState::ToCome))
}

fn progress(tree: &Tree<'_>, epic: &PlanTask) -> Progress {
    let mut found = Progress::default();
    for task in tree.within(epic) {
        found.cut |= tree.facts.cut.contains(&task.id);
        if task.is_epic() || task.serves.is_some() {
            continue;
        }
        match task.outcome {
            Some(Outcome::Done) => found.done += 1,
            Some(_) => found.dropped += 1,
            None => {
                found.open += 1;
                found.held += usize::from(tree.is_held(task));
            }
        }
    }
    found
}

/// Whether a roadmap has the task: it is a root, or under one, or it serves a task that is.
pub(super) fn is_placed(tree: &Tree<'_>, task: &PlanTask) -> bool {
    let is_root = |id| tree.facts.root.as_ref() == Some(id) || tree.facts.other_roots.contains(id);
    is_root(&task.id) || tree.above(task).iter().any(|above| is_root(&above.id))
}

/// The project's open tasks that no roadmap has, in `ready`'s order; none without a roadmap.
pub(super) fn unplaced<'a>(tree: &Tree<'a>) -> Vec<&'a PlanTask> {
    if tree.root().is_none() {
        return Vec::new();
    }
    let mut found: Vec<&PlanTask> = tree
        .facts
        .tasks
        .iter()
        .filter(|t| t.id.project == tree.facts.project && t.is_open())
        .filter(|t| !is_placed(tree, t))
        .collect();
    found.sort_by(|a, b| ready_order(a, b));
    found
}

fn node(tree: &Tree<'_>, task: &PlanTask, now: Timestamp) -> RoadmapNode {
    let above = tree.above(task);
    let root = tree.facts.root.as_ref();
    let depth = above
        .iter()
        .position(|a| Some(&a.id) == root)
        .map_or(0, |at| at + 1);
    let is_phase = depth == 1 && task.is_epic();
    RoadmapNode {
        id: task.id.clone(),
        title: task.title.clone(),
        kind: task.kind,
        parent: task.parent.clone(),
        depth,
        position: (depth > 0).then(|| position(tree, task)).flatten(),
        display: task.display,
        outcome: task.outcome,
        defer_until: task.defer_until,
        updated_at: task.updated_at,
        holder: task.holder.clone(),
        blocked_on: task.blocked_on,
        run: task.run.clone(),
        phase: is_phase.then(|| phase_state(tree, task, now)),
        gate: if is_phase {
            task.acceptance.clone()
        } else {
            Vec::new()
        },
        progress: task.is_epic().then(|| progress(tree, task)),
    }
}

fn position(tree: &Tree<'_>, task: &PlanTask) -> Option<Position> {
    let beside = tree.children(task.parent.as_ref()?);
    let at = beside.iter().position(|t| t.id == task.id)?;
    Some(Position {
        at: at + 1,
        of: beside.len(),
    })
}

/// Works out a project's roadmap at `now`.
///
/// # Errors
/// [`RoadmapError::NoTask`] when `view` asks for what is under a task the facts don't have, and
/// [`RoadmapError::NotInRoadmap`] when they have it and the roadmap doesn't.
pub fn roadmap(
    facts: &PlanFacts,
    view: &PlanView,
    now: Timestamp,
) -> Result<Roadmap, RoadmapError> {
    let tree = Tree::new(facts);
    let phases = phases(&tree, now);
    let unplaced = unplaced(&tree);
    let drift = drift::find(&tree, &phases, &unplaced, now);
    let mut drift_counts = BTreeMap::new();
    for found in &drift {
        *drift_counts.entry(found.kind).or_default() += 1;
    }
    let current = current(&phases).map(|at| {
        let (phase, state) = phases[at];
        CurrentPhase {
            phase: phase.named(),
            number: phases[..=at].iter().filter(|(_, s)| s.counts()).count(),
            state,
            progress: progress(&tree, phase),
        }
    });
    let own = || facts.tasks.iter().filter(|t| t.id.project == facts.project);
    let asked: usize = own()
        .map(|t| usize::try_from(t.asks_person).unwrap_or(usize::MAX))
        .sum();
    let next = in_plan_order(&tree, now);
    let mut found = Roadmap {
        project: facts.project.clone(),
        at: None,
        since: None,
        root: tree.root().map(PlanTask::named),
        open: own().filter(|t| t.is_open() && !t.is_epic()).count(),
        in_flight: own()
            .filter(|t| t.display == DisplayStatus::Claimed)
            .count(),
        on_person: asked
            + own()
                .filter(|t| t.display == DisplayStatus::OnPerson)
                .count(),
        gates: phases.iter().filter(|(_, state)| state.counts()).count(),
        current,
        next: next
            .into_iter()
            .take(NEXT_SHOWN)
            .map(PlanTask::named)
            .collect(),
        drift_counts,
        nodes: Vec::new(),
        unplaced: Vec::new(),
        drift: Vec::new(),
        changes: Vec::new(),
        truncated: facts.truncated || !facts.cut.is_empty(),
    };
    if let PlanView::Plan { under, closed } = view {
        found.nodes = nodes(&tree, under.as_ref(), *closed, now)?;
        found.unplaced = unplaced.iter().map(|t| node(&tree, t, now)).collect();
        found.drift = drift;
    }
    Ok(found)
}

fn nodes(
    tree: &Tree<'_>,
    under: Option<&TaskId>,
    closed: bool,
    now: Timestamp,
) -> Result<Vec<RoadmapNode>, RoadmapError> {
    let root = tree.root();
    let of = match under {
        None => match root {
            Some(root) => root,
            None => return Ok(Vec::new()),
        },
        Some(id) => {
            let task = tree
                .get(id)
                .ok_or_else(|| RoadmapError::NoTask(id.clone()))?;
            let is_there = root.is_some_and(|r| {
                r.id == *id || tree.above(task).iter().any(|above| above.id == r.id)
            });
            if !is_there {
                return Err(RoadmapError::NotInRoadmap(id.clone()));
            }
            task
        }
    };
    let is_root = |id: &TaskId| root.is_some_and(|r| r.id == *id);
    let within = tree.within(of);
    let mut kept = BTreeSet::new();
    for task in &within {
        if closed || task.is_open() {
            kept.insert(&task.id);
            kept.extend(tree.above(task).iter().map(|above| &above.id));
        }
    }
    Ok(within
        .into_iter()
        // Runs made these: they show as the step of the task they serve.
        .filter(|t| t.parent.is_some() && !is_root(&t.id))
        .filter(|t| {
            let is_phase = t.is_epic() && t.parent.as_ref().is_some_and(is_root);
            is_phase || t.id == of.id || kept.contains(&t.id)
        })
        .map(|t| node(tree, t, now))
        .collect())
}

fn in_plan_order<'a>(tree: &Tree<'a>, now: Timestamp) -> Vec<&'a PlanTask> {
    let ready =
        |t: &PlanTask| t.display == DisplayStatus::Ready && t.id.project == tree.facts.project;
    let planned: Vec<&PlanTask> = tree.root().map_or_else(Vec::new, |root| tree.within(root));
    let in_plan: BTreeSet<&TaskId> = planned.iter().map(|t| &t.id).collect();
    let mut rest: Vec<&PlanTask> = tree
        .facts
        .tasks
        .iter()
        .filter(|t| !in_plan.contains(&t.id))
        .collect();
    rest.sort_by(|a, b| ready_order(a, b));
    let all: Vec<&PlanTask> = planned
        .into_iter()
        .chain(rest)
        .filter(|t| ready(t))
        .collect();
    let (urgent, others): (Vec<&PlanTask>, Vec<&PlanTask>) = all
        .into_iter()
        .partition(|t| t.priority == Priority::URGENT);
    let parked = |t: &PlanTask| {
        in_plan.contains(&t.id)
            && tree
                .get(&t.id)
                .is_some_and(|t| tree.above(t).iter().any(|above| above.is_deferred(now)))
    };
    urgent
        .into_iter()
        .chain(others.into_iter().filter(|t| !parked(t)))
        .collect()
}

/// The project's ready tasks in plan order, as `ready --by roadmap` lists them: those of
/// priority 0, wherever they are; then the plan's, phase by phase and depth first, a task that a
/// run made just before the one it serves, and without those under a deferred epic, however deep;
/// then the rest, in `ready`'s order. Among those of priority 0, the plan's come first.
pub fn plan_order(facts: &PlanFacts, now: Timestamp) -> Vec<TaskId> {
    let tree = Tree::new(facts);
    let order = in_plan_order(&tree, now);
    order.into_iter().map(|t| t.id.clone()).collect()
}

/// Where a task is in the roadmap; none for one that isn't there, for the root, and for one that
/// a run made, which has no place of its own.
pub fn place_of(facts: &PlanFacts, id: &TaskId) -> Option<Place> {
    let tree = Tree::new(facts);
    let task = tree.get(id)?;
    let root = tree.root()?;
    let mut path = tree.above(task);
    path.truncate(path.iter().position(|above| above.id == root.id)?);
    let position = position(&tree, task)?;
    let beside = tree.children(task.parent.as_ref()?);
    let neighbour = |at: Option<usize>| {
        at.and_then(|at| beside.get(at)).map(|t| Neighbour {
            task: t.named(),
            status: t.status(),
            outcome: t.outcome,
        })
    };
    let phase = path.last().copied().unwrap_or(task);
    Some(Place {
        position,
        // `position.at` counts from 1, so it is the next one's place from 0.
        before: neighbour(position.at.checked_sub(2)),
        after: neighbour(Some(position.at)),
        gate: if phase.is_epic() {
            phase.acceptance.clone()
        } else {
            Vec::new()
        },
        path: path.into_iter().rev().map(PlanTask::named).collect(),
    })
}
