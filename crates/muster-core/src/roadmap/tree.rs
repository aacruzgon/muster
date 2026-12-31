//! The tree of a project's plan, and the order of the tasks in it.

use core::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;

use super::facts::{PlanFacts, PlanTask};
use crate::display::DisplayStatus;
use crate::ids::TaskId;

/// `ready`'s order: priority, then age, then id.
pub(super) fn ready_order(a: &PlanTask, b: &PlanTask) -> Ordering {
    (a.priority, a.created_at, &a.id).cmp(&(b.priority, b.created_at, &b.id))
}

/// The order of the tasks under one epic: those with a rank, by it, then the rest in `ready`'s
/// order.
pub(super) fn sibling_order(a: &PlanTask, b: &PlanTask) -> Ordering {
    match (&a.rank, &b.rank) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
    .then_with(|| ready_order(a, b))
}

/// A plan's tasks, each with those under it in order and those that serve it.
pub(super) struct Tree<'a> {
    pub(super) facts: &'a PlanFacts,
    tasks: BTreeMap<&'a TaskId, &'a PlanTask>,
    children: BTreeMap<&'a TaskId, Vec<&'a PlanTask>>,
    serving: BTreeMap<&'a TaskId, Vec<&'a PlanTask>>,
}

impl<'a> Tree<'a> {
    pub(super) fn new(facts: &'a PlanFacts) -> Self {
        let mut children: BTreeMap<_, Vec<_>> = BTreeMap::new();
        let mut serving: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for task in &facts.tasks {
            // A task that a run made is where the task it serves is, unless somebody placed it.
            if let Some(parent) = &task.parent {
                children.entry(parent).or_default().push(task);
            } else if let Some(of) = &task.serves {
                serving.entry(of).or_default().push(task);
            }
        }
        for under in children.values_mut() {
            under.sort_by(|a, b| sibling_order(a, b));
        }
        for of in serving.values_mut() {
            of.sort_by(|a, b| ready_order(a, b));
        }
        Self {
            facts,
            tasks: facts.tasks.iter().map(|t| (&t.id, t)).collect(),
            children,
            serving,
        }
    }

    pub(super) fn get(&self, id: &TaskId) -> Option<&'a PlanTask> {
        self.tasks.get(id).copied()
    }

    pub(super) fn root(&self) -> Option<&'a PlanTask> {
        self.get(self.facts.root.as_ref()?)
    }

    /// The tasks directly under `id`, in order.
    pub(super) fn children(&self, id: &TaskId) -> &[&'a PlanTask] {
        self.children.get(id).map_or(&[], Vec::as_slice)
    }

    /// The tasks that runs made for `id`, for those, and so on, the last made first.
    fn serving(&self, id: &TaskId) -> Vec<&'a PlanTask> {
        let mut found: Vec<&PlanTask> = Vec::new();
        let mut of = vec![id];
        // Each task serves one, so none comes twice unless the links make a ring.
        while let Some(id) = of.pop() {
            for task in self.serving.get(id).into_iter().flatten() {
                if found.iter().all(|f| f.id != task.id) {
                    found.push(task);
                    of.push(&task.id);
                }
            }
        }
        found.reverse();
        found
    }

    /// What `task` is under, nearest first: its parent, or the task it serves and what that is
    /// under. It ends where the facts do.
    pub(super) fn above(&self, task: &'a PlanTask) -> Vec<&'a PlanTask> {
        let mut above: Vec<&PlanTask> = Vec::new();
        let mut at = task;
        while let Some(up) = at.parent.as_ref().or(at.serves.as_ref())
            && let Some(next) = self.get(up)
            // The store keeps `parent_of` free of cycles; this ends the walk if one is there.
            && next.id != task.id
            && above.iter().all(|a| a.id != next.id)
        {
            above.push(next);
            at = next;
        }
        above
    }

    /// `task` and everything under it, in plan order: each task before what is under it, and
    /// what serves it just before it, so that work is finished before more is started.
    pub(super) fn within(&self, task: &'a PlanTask) -> Vec<&'a PlanTask> {
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        let mut next = vec![task];
        while let Some(at) = next.pop() {
            if seen.insert(&at.id) {
                found.extend(self.serving(&at.id));
                found.push(at);
                next.extend(self.children(&at.id).iter().rev());
            }
        }
        found
    }

    /// Whether `task`, or a task that serves it, is claimed.
    pub(super) fn is_held(&self, task: &PlanTask) -> bool {
        let claimed = |t: &PlanTask| t.display == DisplayStatus::Claimed;
        claimed(task) || self.serving(&task.id).into_iter().any(claimed)
    }

    /// When `task` or a task that serves it last changed.
    pub(super) fn newest(&self, task: &PlanTask) -> Timestamp {
        let serving = self.serving(&task.id);
        serving
            .iter()
            .map(|t| t.updated_at)
            .fold(task.updated_at, Ord::max)
    }
}
