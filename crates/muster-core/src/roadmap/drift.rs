//! Where a plan and the work disagree (docs/living-roadmap.md, "Staying honest: drift").

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::facts::PlanTask;
use super::tree::Tree;
use super::view::{PhaseState, current, has_started};
use crate::display::DisplayStatus;
use crate::ids::TaskId;
use crate::link::LinkKind;

/// How long an open task of a phase under way goes without an event before it is `stale`.
pub const STALE_AFTER: SignedDuration = SignedDuration::from_hours(14 * 24);

/// A way a plan and the work disagree, in the order they are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DriftKind {
    /// An open task has no path up to a root, and serves no task that has one.
    Unplaced,
    /// Everything under an epic is closed, and it is open. Not said of a standing phase.
    DoneButOpen,
    /// An open task is directly under a closed one.
    OpenUnderClosed,
    /// In a phase where work has started, nothing happened to an open task, or to an open epic
    /// and all that is under it, for [`STALE_AFTER`]. Not said of what is held or deferred.
    Stale,
    /// An open epic has nothing under it.
    Empty,
    /// A task is claimed in a later phase with a gate, while the current one has ready work.
    Ahead,
    /// A task is blocked by one that is unplaced, or that comes after it.
    Order,
}

impl DriftKind {
    /// Every kind, in order.
    pub const ALL: [Self; 7] = [
        Self::Unplaced,
        Self::DoneButOpen,
        Self::OpenUnderClosed,
        Self::Stale,
        Self::Empty,
        Self::Ahead,
        Self::Order,
    ];
}

/// One place where a plan and the work disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drift {
    /// How.
    pub kind: DriftKind,
    /// The task or epic it is said of.
    pub task: TaskId,
    /// The other task it is about, if there is one: for `unplaced`, the linked task that `epic`
    /// was found by; for `open_under_closed`, the closed one; for `ahead`, the later phase; for
    /// `order`, the blocker.
    pub about: Option<TaskId>,
    /// For `unplaced`, the epic it may belong to: that of a task it is linked to.
    pub epic: Option<TaskId>,
}

impl Drift {
    fn of(kind: DriftKind, task: &PlanTask, about: Option<&TaskId>) -> Self {
        Self {
            kind,
            task: task.id.clone(),
            about: about.cloned(),
            epic: None,
        }
    }
}

/// Every drift of a plan, by kind, then in plan order. A project with no roadmap has none. Of
/// the root itself nothing is said but that what is open is under a closed one.
pub(super) fn find(
    tree: &Tree<'_>,
    phases: &[(&PlanTask, PhaseState)],
    unplaced: &[&PlanTask],
    now: Timestamp,
) -> Vec<Drift> {
    let Some(root) = tree.root() else {
        return Vec::new();
    };
    let plan = tree.within(root);
    let mut found: Vec<Drift> = unplaced.iter().map(|t| suggest(tree, root, t)).collect();
    for task in plan.iter().filter(|t| t.is_open() && t.id != root.id) {
        let standing = phases
            .iter()
            .any(|(phase, state)| phase.id == task.id && *state == PhaseState::Standing);
        // Itself first, or a task that serves it.
        let under: Vec<&PlanTask> = tree
            .within(task)
            .into_iter()
            .filter(|t| t.id != task.id && t.parent.is_some())
            .collect();
        let whole = !tree.facts.cut.contains(&task.id)
            && under.iter().all(|t| !tree.facts.cut.contains(&t.id));
        if task.is_epic() && whole {
            if under.is_empty() {
                found.push(Drift::of(DriftKind::Empty, task, None));
            } else if !standing && under.iter().all(|t| !t.is_open()) {
                found.push(Drift::of(DriftKind::DoneButOpen, task, None));
            }
        }
        if let Some(parent) = task.parent.as_ref().and_then(|p| tree.get(p))
            && !parent.is_open()
        {
            found.push(Drift::of(
                DriftKind::OpenUnderClosed,
                task,
                Some(&parent.id),
            ));
        }
    }
    for (phase, state) in phases {
        if *state == PhaseState::UnderWay
            || (*state == PhaseState::Standing && has_started(tree, phase))
        {
            stale(tree, phase, now, &mut found);
        }
    }
    found.extend(ahead(tree, phases));
    found.extend(order(tree, &plan, unplaced));
    // Stable, so each kind stays in plan order.
    found.sort_by_key(|d| d.kind);
    found
}

/// An unplaced task, with the epic of the first task in the plan that it is linked to: a
/// `relates_to` link first, since that is how work is tied to the task it was found in.
fn suggest(tree: &Tree<'_>, root: &PlanTask, task: &PlanTask) -> Drift {
    let mut links: Vec<(bool, &TaskId)> = tree
        .facts
        .links
        .iter()
        .filter_map(|link| {
            let other = if *link.from() == task.id {
                link.to()
            } else if *link.to() == task.id {
                link.from()
            } else {
                return None;
            };
            Some((link.kind() != LinkKind::RelatesTo, other))
        })
        .collect();
    links.sort();
    let near = links.into_iter().find_map(|(_, id)| {
        let other = tree.get(id)?;
        let above = tree.above(other);
        above.iter().find(|a| a.id == root.id)?;
        // Beside a task, or in an epic itself; the root holds phases, not work.
        let epic = core::iter::once(other).chain(above).find(|a| a.is_epic())?;
        (epic.id != root.id).then_some((id, epic))
    });
    Drift {
        kind: DriftKind::Unplaced,
        task: task.id.clone(),
        about: near.map(|(id, _)| id.clone()),
        epic: near.map(|(_, epic)| epic.id.clone()),
    }
}

/// The open tasks and epics at or under `at` that nothing happened to. An epic that is stale is
/// named, and nothing under it.
fn stale(tree: &Tree<'_>, at: &PlanTask, now: Timestamp, found: &mut Vec<Drift>) {
    if at.is_deferred(now) {
        return;
    }
    if at.is_open() {
        let (newest, held) = if at.is_epic() {
            // The tasks that serve one are among these.
            let within = tree.within(at);
            let newest = within.iter().map(|t| t.updated_at);
            (
                newest.fold(at.updated_at, Ord::max),
                within.iter().any(|t| tree.is_held(t)),
            )
        } else {
            (tree.newest(at), tree.is_held(at))
        };
        if !held && now.duration_since(newest) >= STALE_AFTER {
            found.push(Drift::of(DriftKind::Stale, at, None));
            if at.is_epic() {
                return;
            }
        }
    }
    for under in tree.children(&at.id) {
        stale(tree, under, now, found);
    }
}

/// The tasks held in a phase with a gate after the current one, while that has ready work.
fn ahead(tree: &Tree<'_>, phases: &[(&PlanTask, PhaseState)]) -> Vec<Drift> {
    let Some(at) = current(phases) else {
        return Vec::new();
    };
    let is_ready = |t: &&PlanTask| t.display == DisplayStatus::Ready;
    if !tree.within(phases[at].0).iter().any(is_ready) {
        return Vec::new();
    }
    phases[at + 1..]
        .iter()
        .filter(|(phase, _)| phase.is_open() && !phase.acceptance.is_empty())
        .flat_map(|(phase, _)| {
            tree.within(phase)
                .into_iter()
                // The task that a held one serves is named, not the one a run made.
                .filter(|t| t.parent.is_some() && !t.is_epic() && tree.is_held(t))
                .map(|t| Drift::of(DriftKind::Ahead, t, Some(&phase.id)))
        })
        .collect()
}

/// The open tasks blocked by an open one that is unplaced or comes after them.
fn order(tree: &Tree<'_>, plan: &[&PlanTask], unplaced: &[&PlanTask]) -> Vec<Drift> {
    let at: BTreeMap<&TaskId, usize> = plan.iter().enumerate().map(|(n, t)| (&t.id, n)).collect();
    let unplaced: BTreeSet<&TaskId> = unplaced.iter().map(|t| &t.id).collect();
    let mut found: Vec<(usize, Drift)> = Vec::new();
    for link in &tree.facts.links {
        if link.kind() != LinkKind::Blocks {
            continue;
        }
        let (Some(blocker), Some(task)) = (tree.get(link.from()), tree.get(link.to())) else {
            continue;
        };
        let is_root = tree.facts.root.as_ref() == Some(&task.id);
        let Some(here) = at
            .get(&task.id)
            .filter(|_| task.is_open() && blocker.is_open() && !is_root)
        else {
            continue;
        };
        // What is under an epic comes after it in the order, not in the plan.
        let is_under = tree.above(blocker).iter().any(|a| a.id == task.id);
        let is_later = at.get(&blocker.id).is_some_and(|there| there > here) && !is_under;
        if is_later || unplaced.contains(&blocker.id) {
            found.push((*here, Drift::of(DriftKind::Order, task, Some(&blocker.id))));
        }
    }
    found.sort_by(|(a, x), (b, y)| (a, &x.about).cmp(&(b, &y.about)));
    found.into_iter().map(|(_, drift)| drift).collect()
}
