//! What a roadmap is worked out from: the tasks and links a store read in one snapshot.

use std::collections::BTreeSet;

use jiff::Timestamp;

use crate::display::DisplayStatus;
use crate::ids::{AgentId, ProjectKey, TaskId};
use crate::link::Link;
use crate::procedure::DecisionAddressee;
use crate::roadmap::Rank;
use crate::task::{BlockedOn, Outcome, Priority, Status, Task, TaskKind, Title};

/// A task by its id and title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedTask {
    /// The task.
    pub id: TaskId,
    /// Its title.
    pub title: Title,
}

/// Where a task's live run stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRun {
    /// The step, by its name in the project's own procedure.
    pub step: String,
    /// The step's round.
    pub round: u32,
    /// Whether the run has ever left its first step. A task whose run has isn't replaced.
    pub past_first: bool,
}

/// What a roadmap depends on of one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanTask {
    /// The task.
    pub id: TaskId,
    /// Its title.
    pub title: Title,
    /// Its kind.
    pub kind: TaskKind,
    /// Its priority, which orders the siblings with no rank.
    pub priority: Priority,
    /// When it was created, which orders those of one priority.
    pub created_at: Timestamp,
    /// When it last changed. Every event on a task moves it.
    pub updated_at: Timestamp,
    /// The task it is under.
    pub parent: Option<TaskId>,
    /// Its place among that task's others; none until somebody moves something there.
    pub rank: Option<Rank>,
    /// The task whose run made this one, such as the task an audit is of.
    pub serves: Option<TaskId>,
    /// Its display status.
    pub display: DisplayStatus,
    /// How it was closed; present exactly when it is closed.
    pub outcome: Option<Outcome>,
    /// Hidden from `ready` until then.
    pub defer_until: Option<Timestamp>,
    /// Its acceptance criteria: a phase's gate.
    pub acceptance: Vec<String>,
    /// Who holds it.
    pub holder: Option<AgentId>,
    /// What it waits on, when it is blocked.
    pub blocked_on: Option<BlockedOn>,
    /// Its live run.
    pub run: Option<PlanRun>,
    /// How many open decisions it holds that a person must answer; none once it is closed, since
    /// nothing waits for them then.
    pub asks_person: u32,
}

impl PlanTask {
    /// What a roadmap depends on of `task`, which is under `parent` and has this display status.
    pub fn of(task: &Task, parent: Option<TaskId>, display: DisplayStatus) -> Self {
        let state = task.state();
        let live = task.procedure.as_deref().filter(|run| run.ended.is_none());
        let asked = task.decisions.iter();
        let asked = asked.filter(|d| d.answer.is_none() && d.to == DecisionAddressee::Person);
        let asked = asked.filter(|_| task.status() != Status::Closed);
        Self {
            id: task.id.clone(),
            title: task.title.clone(),
            kind: task.kind,
            priority: task.priority,
            created_at: task.created_at,
            updated_at: task.updated_at,
            parent,
            rank: task.rank.clone(),
            serves: task.serves.as_ref().map(|s| s.task.clone()),
            display,
            outcome: state.closure().map(|c| c.outcome),
            defer_until: task.defer_until,
            acceptance: task.acceptance.clone(),
            holder: task.claim().map(|c| c.agent.clone()),
            blocked_on: state.blocked().map(|b| b.on),
            run: live.map(|run| PlanRun {
                step: run.step.clone(),
                round: run.round,
                // It has rounds of the steps it entered, and starts in the first.
                past_first: run.rounds.len() > 1,
            }),
            // At most `DECISIONS`, so it fits.
            asks_person: u32::try_from(asked.count()).unwrap_or(u32::MAX),
        }
    }

    /// The task by its id and title.
    pub fn named(&self) -> NamedTask {
        NamedTask {
            id: self.id.clone(),
            title: self.title.clone(),
        }
    }

    /// Its status, which its display status says more of.
    pub(super) const fn status(&self) -> Status {
        match self.display {
            DisplayStatus::Closed => Status::Closed,
            DisplayStatus::Claimed => Status::InProgress,
            DisplayStatus::OnPerson | DisplayStatus::Blocked => Status::Blocked,
            DisplayStatus::Ready | DisplayStatus::Waiting | DisplayStatus::Deferred => Status::Open,
        }
    }

    pub(super) const fn is_open(&self) -> bool {
        self.outcome.is_none()
    }

    pub(super) fn is_epic(&self) -> bool {
        self.kind == TaskKind::Epic
    }

    /// Whether its own deferral is still to come. Later's, whose date has passed, isn't, until
    /// it is deferred again.
    pub(super) fn is_deferred(&self, now: Timestamp) -> bool {
        self.defer_until.is_some_and(|until| until > now)
    }
}

/// A project's plan as a store read it, in one snapshot.
///
/// For [`super::roadmap`] and [`super::plan_order`]: every open task of the
/// project, and every task under its root or under an epic among those; what each of those is
/// under, or serves if it is under nothing, up to the top, in whichever project; and the tasks
/// that serve any of them. Their links: each `blocks` link of an open task, and each link of any
/// kind of an open one that isn't under the root, with the task at its other end and what that is
/// under, or serves, up to the top. For a view of one task, that task as well, with all that is
/// under it, and what is directly under the same parent. Any other closed task or link changes no
/// answer.
///
/// For [`super::place_of`]: what the task is under, or serves, up to the top, and all that is
/// directly under the same parent.
///
/// For [`super::decide_roadmap`]: the project's root and every task the request names, what each
/// is under, up to the top, and all that is directly under each of those. All that is anywhere
/// under a task it replaces, and, in a request that replaces any, under a task it moves: a task
/// that isn't an epic can have others under it too. The `blocks` and `relates_to` links of what
/// it replaces and replaces it with, with the tasks at their other ends, and every `blocks` link
/// on a way from one of those tasks to what it blocks, directly or through others. A root that
/// adopts all names every epic of the project that has no parent. A task the request names that
/// isn't here doesn't exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanFacts {
    /// The project.
    pub project: ProjectKey,
    /// The root of its roadmap, if it has one.
    pub root: Option<TaskId>,
    /// The roots of the other projects' roadmaps. A task under one is placed there.
    pub other_roots: BTreeSet<TaskId>,
    /// The tasks, in any order, each once.
    pub tasks: Vec<PlanTask>,
    /// Their links, `parent_of` aside: that is each task's `parent`. One may have an end that isn't
    /// among the tasks.
    pub links: Vec<Link>,
    /// The tasks some of whose own children were left out, for want of room.
    pub cut: BTreeSet<TaskId>,
    /// Some of the project's tasks that aren't under the root were left out.
    pub truncated: bool,
}
