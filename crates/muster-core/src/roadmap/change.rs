//! Changes to a plan (docs/living-roadmap.md, "Changing the plan"): what a request may ask for,
//! and what a store writes for it.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::facts::{NamedTask, PlanFacts, PlanTask};
use super::rank::{Rank, RankError};
use super::tree::{ready_order, sibling_order};
use crate::display::DisplayStatus;
use crate::ids::{AgentId, ProjectKey, TaskId};
use crate::link::{Link, LinkKind};
use crate::task::{Outcome, Priority, TaskKind, Title};

/// The most changes one request makes.
pub const ROADMAP_MAX_CHANGES: usize = 100;

/// The most tasks one request writes, the siblings that get a rank and the other ends of links
/// included. An epic whose `rev` is only bumped isn't counted.
pub const ROADMAP_MAX_WRITES: usize = 500;

/// The most links one request adds. A replace adds one for each pair of its tasks and one for
/// each dependant of each new task, so counting tasks alone would let 250 replaced by 250 write
/// 62,500 edges, with two events each, in one transaction.
pub const ROADMAP_MAX_LINKS: usize = 500;

/// The gate of an adopted phase that has none. A phase with no criteria is a standing one, and a
/// plan of those has no current phase.
pub const DEFAULT_GATE: &str = "every task under this phase is closed";

/// Why the plan changes, in the words of whoever changes it: 1 to [`PlanReason::MAX_CHARS`]
/// characters, not only whitespace. It is in the event of each task that moves, and is the
/// closing report of one that is replaced.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PlanReason(String);

/// A reason that can't be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ReasonError {
    /// The reason is empty or only whitespace.
    #[error("a change to the roadmap needs a reason")]
    Empty,
    /// The reason is longer than [`PlanReason::MAX_CHARS`] characters.
    #[error("the reason is longer than 1000 characters")]
    TooLong,
}

impl PlanReason {
    /// The longest reason, in characters: up to 500 events carry it.
    pub const MAX_CHARS: usize = 1_000;

    /// Validates a reason.
    ///
    /// # Errors
    /// When the reason is blank or too long.
    pub fn new(s: impl Into<String>) -> Result<Self, ReasonError> {
        let s = s.into();
        if s.trim().is_empty() {
            return Err(ReasonError::Empty);
        }
        if s.chars().count() > Self::MAX_CHARS {
            return Err(ReasonError::TooLong);
        }
        Ok(Self(s))
    }

    /// The reason's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PlanReason {
    type Error = ReasonError;
    fn try_from(s: String) -> Result<Self, ReasonError> {
        Self::new(s)
    }
}

impl From<PlanReason> for String {
    fn from(r: PlanReason) -> Self {
        r.0
    }
}

impl fmt::Display for PlanReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The epic to name as the project's root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootEpic {
    /// A new one with this title, created in the same write.
    New(Title),
    /// One of the project's, with no parent. The present root is allowed, to adopt more.
    Existing(TaskId),
}

/// Which epics go under the root as phases, at the end of those it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Adopt {
    /// These, in this order, from wherever they are; none, for an empty list.
    These(Vec<TaskId>),
    /// Every epic of the project that has no parent, closed ones too, in `ready`'s order. The
    /// root itself isn't one, nor is the root it replaces, which would take its phases with it.
    All,
}

/// Where a task goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// To the end of this epic.
    Under(TaskId),
    /// Just before this task, under what that is under.
    Before(TaskId),
    /// Just after this task.
    After(TaskId),
    /// Out of the epic it is under.
    Out,
}

/// One change to a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoadmapChange {
    /// Names the project's root.
    Root {
        /// The epic.
        epic: RootEpic,
        /// The phases to put under it.
        adopt: Adopt,
    },
    /// Moves a task, with everything under it.
    Place {
        /// The task.
        task: TaskId,
        /// Where to.
        to: Destination,
    },
    /// Puts tasks in place of others: one into several is a split, several into one a merge.
    Replace {
        /// The tasks to close as `superseded`.
        old: Vec<TaskId>,
        /// The tasks that take over their `blocks` links and, if they have no parent, the first
        /// one's place.
        with: Vec<TaskId>,
    },
}

/// What a request to change a plan asks for: every change, in order, or none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoadmapRequest {
    /// Why.
    pub reason: PlanReason,
    /// The changes. Each sees the plan as those before it leave it.
    pub changes: Vec<RoadmapChange>,
}

/// Why a roadmap isn't read or changed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RoadmapError {
    /// The task doesn't exist.
    #[error("no task {0}")]
    NoTask(TaskId),
    /// The task isn't under the project's root.
    #[error("{0} isn't in the project's roadmap")]
    NotInRoadmap(TaskId),
    /// The roadmap of a date was asked for the task, and wasn't read whole: the task isn't in what
    /// was, which doesn't say that it wasn't there.
    #[error(
        "can't tell whether {0} was in the roadmap on that date: there was too much history to \
         read it all. Ask for a later date, or for the whole plan"
    )]
    NotAllRead(TaskId),
    /// The caller was started by a launcher, so it is a worker.
    #[error("a worker started by {launcher} doesn't change the roadmap: its orchestrator does")]
    Launched {
        /// The launcher it named.
        launcher: String,
    },
    /// The request has no change.
    #[error("the request has no change")]
    NoChange,
    /// The request has more than [`ROADMAP_MAX_CHANGES`] changes.
    #[error("a request makes at most {ROADMAP_MAX_CHANGES} changes")]
    TooManyChanges,
    /// The changes would write more than [`ROADMAP_MAX_WRITES`] tasks.
    #[error("the changes write more than {ROADMAP_MAX_WRITES} tasks")]
    TooManyWrites,
    /// The place is after so many open tasks with no rank that ranking them, and the task, writes
    /// more than [`ROADMAP_MAX_WRITES`] tasks. Before the first one, only the task is written.
    #[error(
        "{unranked} tasks before that place under {parent} have no rank yet, and a change writes \
         at most {ROADMAP_MAX_WRITES} tasks: place {task} before {first}, the first one there"
    )]
    TooManyUnranked {
        /// The task to place.
        task: TaskId,
        /// What it would be under.
        parent: TaskId,
        /// How many would get a rank first.
        unranked: usize,
        /// The first task there.
        first: TaskId,
    },
    /// The changes would add more than [`ROADMAP_MAX_LINKS`] links.
    #[error("the changes add more than {ROADMAP_MAX_LINKS} links")]
    TooManyLinks,
    /// The request names a root twice.
    #[error("a request names the root once")]
    TwoRoots,
    /// A list names a task twice.
    #[error("{0} is named twice")]
    NamedTwice(TaskId),
    /// A root, a phase to adopt or a task's new parent isn't an epic.
    #[error("{0} isn't an epic")]
    NotAnEpic(TaskId),
    /// The root to name is another project's task.
    #[error("{0} isn't one of the project's epics")]
    RootElsewhere(TaskId),
    /// The root to name is under another epic.
    #[error("{task} is under {parent}, and a root has no parent")]
    RootHasParent {
        /// The epic to name.
        task: TaskId,
        /// What it is under.
        parent: TaskId,
    },
    /// The change would move or replace a root, the project's or another's.
    #[error("{0} is a roadmap's root, which is under nothing and isn't replaced")]
    IsRoot(TaskId),
    /// Neither the task nor the epic it would go to is the project's.
    #[error("neither {task} nor {parent} is a task of the project")]
    Elsewhere {
        /// The task.
        task: TaskId,
        /// The epic.
        parent: TaskId,
    },
    /// The task to take out or replace isn't the project's, and nor is what it is under.
    #[error("{0} is another project's, and isn't under an epic of this one")]
    NotTheProjects(TaskId),
    /// The task to go beside is under nothing.
    #[error("{0} isn't under an epic, so nothing has a place beside it")]
    NoPlace(TaskId),
    /// A task can't go before or after itself.
    #[error("{0} can't go beside itself")]
    BesideItself(TaskId),
    /// The task would be under itself, or block itself.
    #[error("the change would close a cycle at {0}")]
    Cycle(TaskId),
    /// No rank fits between the neighbours.
    #[error("there is no room left beside {beside}: move one of its neighbours first")]
    NoRoom {
        /// A neighbour of the place, or the epic if it has none.
        beside: TaskId,
        /// Why no rank was made.
        #[source]
        source: RankError,
    },
    /// A replace names nothing to replace, or nothing to put in its place.
    #[error("a replace names at least one task on each side")]
    ReplacesNothing,
    /// Somebody holds a task to replace.
    #[error("{holder} holds {task}")]
    Held {
        /// The task.
        task: TaskId,
        /// The holder.
        holder: AgentId,
    },
    /// A task to replace, or to put in its place, is closed.
    #[error("{0} is closed")]
    Closed(TaskId),
    /// A task to replace has a run past its first step.
    #[error("{task} has a run at {step}: detach it first")]
    RunUnderWay {
        /// The task.
        task: TaskId,
        /// The run's step.
        step: String,
    },
    /// A task to put in the place of others was made by a run, as an audit is. It is closed when
    /// its round is void, and one that the replaced task's own run waits on is closed with that
    /// task, so what waited would be released.
    #[error("{0} was made by a run, so it can't take the place of another task")]
    MadeByARun(TaskId),
    /// A task to replace, an epic or not, has open tasks under it.
    #[error("{0} still has open tasks: move them first")]
    HasOpenTasks(TaskId),
    /// The tasks that the changes write are too large together: a commit holds each of them
    /// whole, and the change feed can't be read past one that is too large. Only a store that
    /// has such a limit finds this.
    #[error(
        "the tasks that the changes write hold more than {most} bytes together, which is too much \
         for one commit: make them in several requests"
    )]
    TooLarge {
        /// The most they may hold.
        most: u64,
    },
}

/// What a task is under, and its rank there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spot {
    /// The epic.
    pub parent: Option<TaskId>,
    /// The rank, once the task has one.
    pub rank: Option<Rank>,
}

/// One task's `placed` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    /// The task.
    pub task: TaskId,
    /// Whether a change named it. The others are siblings that got a rank where they were.
    pub named: bool,
    /// Where it was.
    pub before: Spot,
    /// Where it is now.
    pub after: Spot,
    /// The phase it was in, or was.
    pub from_phase: Option<TaskId>,
    /// The phase it is in, or is.
    pub to_phase: Option<TaskId>,
    /// The tasks it replaces.
    pub replaces: Vec<TaskId>,
}

impl Placed {
    /// The event's `before` and `after`: the epic and the rank on each side, with the reason
    /// and the tasks this one replaces after. The same from every store.
    ///
    /// The request writes both epics and records nothing about them, so this event says which
    /// revision each has once the request is written: `parent_rev`, which `rev_of` gives.
    ///
    /// # Errors
    /// What `rev_of` returns.
    pub fn event<E>(
        &self,
        reason: &PlanReason,
        rev_of: impl Fn(&TaskId) -> Result<u32, E>,
    ) -> Result<(Value, Value), E> {
        let (mut before, mut after) = spots(&self.before, &self.after, reason.as_str());
        for (side, spot) in [(&mut before, &self.before), (&mut after, &self.after)] {
            if let Some(parent) = &spot.parent {
                side["parent_rev"] = json!(rev_of(parent)?);
            }
        }
        if !self.replaces.is_empty() {
            after["replaces"] = json!(self.replaces);
        }
        Ok((before, after))
    }
}

/// What a `placed` event says: where the task was, and where it is and why.
fn spots(before: &Spot, after: &Spot, reason: &str) -> (Value, Value) {
    let mut to = json!(after);
    to["reason"] = json!(reason);
    (json!(before), to)
}

/// How `create`, `link` and `unlink` change a plan: one task, with a reason of the command's own
/// (docs/living-roadmap.md, "Create, link and unlink").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentChange<'a> {
    /// A task created under this one.
    Created(&'a TaskId),
    /// One put under this one.
    Linked(&'a TaskId),
    /// One taken out from under this one, where it had this rank.
    Unlinked(&'a TaskId, Option<&'a Rank>),
}

impl ParentChange<'_> {
    /// The child's `placed` event's `before` and `after`. The same from every store. The parent
    /// has a `linked` or `unlinked` event of its own, so its revision isn't in this one.
    pub fn event(self) -> (Value, Value) {
        let nowhere = Spot::default();
        let under = |parent: &TaskId, rank: Option<&Rank>| Spot {
            parent: Some(parent.clone()),
            rank: rank.cloned(),
        };
        match self {
            Self::Created(parent) => {
                let reason = format!("created under {parent}");
                spots(&nowhere, &under(parent, None), &reason)
            }
            Self::Linked(parent) => {
                let reason = format!("linked under {parent}");
                spots(&nowhere, &under(parent, None), &reason)
            }
            Self::Unlinked(parent, rank) => {
                let reason = format!("unlinked from {parent}");
                spots(&under(parent, rank), &nowhere, &reason)
            }
        }
    }
}

/// The root a request names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRoot {
    /// The epic.
    pub epic: NamedTask,
    /// Whether to create it.
    pub created: bool,
    /// The root before it.
    pub before: Option<TaskId>,
}

impl NewRoot {
    /// The `placed` event's `before` and `after`: the project's root on each side, with the
    /// reason after. The same from every store.
    pub fn event(&self, reason: &PlanReason) -> (Value, Value) {
        (
            json!({"root": self.before}),
            json!({"root": self.epic.id, "reason": reason}),
        )
    }
}

/// What a store writes for a request, all in one transaction. Applied to the plan the facts were
/// read from, it leaves each task the request didn't name under what it was under, and the open
/// ones there in the order they were in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[must_use]
pub struct RoadmapDecision {
    /// The root to name, if it changes, with its `placed` event.
    pub root: Option<NewRoot>,
    /// The tasks to move or rank, each once however many changes moved it, in the order the
    /// changes first came to them.
    pub placed: Vec<Placed>,
    /// The phases to give [`DEFAULT_GATE`], each with an `edited` event.
    pub gated: Vec<TaskId>,
    /// The epics the request made into standing phases: nothing to write, only to say.
    pub standing: Vec<TaskId>,
    /// The links to add: the `blocks` links carried over, and a `relates_to` from each replaced
    /// task to each that replaces it.
    pub links: Vec<Link>,
    /// The replaced tasks, to close as `superseded` with the reason as their report.
    pub closed: Vec<TaskId>,
    /// The title of every task named above, for whoever shows this.
    pub titles: BTreeMap<TaskId, Title>,
}

impl RoadmapDecision {
    /// Whether there is nothing to write: the plan is already as the request wants it.
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
            && self.placed.is_empty()
            && self.gated.is_empty()
            && self.links.is_empty()
            && self.closed.is_empty()
    }
}

/// Decides what a request writes, or why it is refused. `next` is the id the project's next task
/// gets, for a root to create; `launcher` is what started the caller, if it named one.
///
/// Who may change what is a convention (docs/living-roadmap.md, "Who may change it"), and
/// nothing here asks or refuses for it but [`RoadmapError::Launched`]: the test that keeps a
/// worker from answering for a person ([`crate::DecisionAddressee::may_answer`]).
///
/// # Errors
/// The first rule a change breaks. Nothing is then written.
pub fn decide_roadmap(
    facts: &PlanFacts,
    next: &TaskId,
    request: &RoadmapRequest,
    launcher: Option<&str>,
    now: Timestamp,
) -> Result<RoadmapDecision, RoadmapError> {
    if let Some(launcher) = launcher {
        return Err(RoadmapError::Launched {
            launcher: launcher.to_owned(),
        });
    }
    if request.changes.is_empty() {
        return Err(RoadmapError::NoChange);
    }
    if request.changes.len() > ROADMAP_MAX_CHANGES {
        return Err(RoadmapError::TooManyChanges);
    }
    let roots = request.changes.iter();
    if roots
        .filter(|c| matches!(c, RoadmapChange::Root { .. }))
        .count()
        > 1
    {
        return Err(RoadmapError::TwoRoots);
    }
    let mut plan = Working::new(facts, now);
    for change in &request.changes {
        match change {
            RoadmapChange::Root { epic, adopt } => plan.name_root(epic, adopt, next)?,
            RoadmapChange::Place { task, to } => plan.place(task, to)?,
            RoadmapChange::Replace { old, with } => plan.replace(old, with)?,
        }
    }
    plan.decision(facts)
}

/// The plan as the changes so far leave it, and what they did.
struct Working<'a> {
    project: &'a ProjectKey,
    now: Timestamp,
    root: Option<TaskId>,
    other_roots: &'a BTreeSet<TaskId>,
    new_root: Option<NewRoot>,
    tasks: BTreeMap<TaskId, PlanTask>,
    links: BTreeSet<(LinkKind, TaskId, TaskId)>,
    /// What each task blocks, by the `blocks` links of `links`: a cycle check for each link a
    /// request adds can't read them all at each step.
    blocking: BTreeMap<TaskId, Vec<TaskId>>,
    /// The tasks that got another place or rank, or replace others, in the order they came up.
    touched: Vec<TaskId>,
    named: BTreeSet<TaskId>,
    replaces: BTreeMap<TaskId, Vec<TaskId>>,
    gated: Vec<TaskId>,
    added: Vec<Link>,
    closed: Vec<TaskId>,
}

impl<'a> Working<'a> {
    fn new(facts: &'a PlanFacts, now: Timestamp) -> Self {
        let link = |l: &Link| (l.kind(), l.from().clone(), l.to().clone());
        let mut blocking: BTreeMap<TaskId, Vec<TaskId>> = BTreeMap::new();
        for link in facts.links.iter().filter(|l| l.kind() == LinkKind::Blocks) {
            let blocked = blocking.entry(link.from().clone()).or_default();
            blocked.push(link.to().clone());
        }
        Self {
            project: &facts.project,
            now,
            root: facts.root.clone(),
            other_roots: &facts.other_roots,
            new_root: None,
            tasks: facts
                .tasks
                .iter()
                .map(|t| (t.id.clone(), t.clone()))
                .collect(),
            links: facts.links.iter().map(link).collect(),
            blocking,
            touched: Vec::new(),
            named: BTreeSet::new(),
            replaces: BTreeMap::new(),
            gated: Vec::new(),
            added: Vec::new(),
            closed: Vec::new(),
        }
    }

    fn task(&self, id: &TaskId) -> Result<&PlanTask, RoadmapError> {
        self.tasks
            .get(id)
            .ok_or_else(|| RoadmapError::NoTask(id.clone()))
    }

    fn task_mut(&mut self, id: &TaskId) -> Result<&mut PlanTask, RoadmapError> {
        self.tasks
            .get_mut(id)
            .ok_or_else(|| RoadmapError::NoTask(id.clone()))
    }

    fn epic(&self, id: &TaskId) -> Result<&PlanTask, RoadmapError> {
        let task = self.task(id)?;
        if !task.is_epic() {
            return Err(RoadmapError::NotAnEpic(id.clone()));
        }
        Ok(task)
    }

    fn is_root(&self, id: &TaskId) -> bool {
        self.root.as_ref() == Some(id) || self.other_roots.contains(id)
    }

    fn touch(&mut self, id: &TaskId) {
        if !self.touched.contains(id) {
            self.touched.push(id.clone());
        }
    }

    /// The tasks directly under `parent` but `without`, in order: each with whether it is open
    /// and its rank.
    fn beside(&self, parent: &TaskId, without: Option<&TaskId>) -> Vec<Sibling> {
        let mut found: Vec<&PlanTask> = self
            .tasks
            .values()
            .filter(|t| t.parent.as_ref() == Some(parent) && Some(&t.id) != without)
            .collect();
        found.sort_by(|a, b| sibling_order(a, b));
        found
            .into_iter()
            .map(|t| Sibling {
                id: t.id.clone(),
                open: t.is_open(),
                rank: t.rank.clone(),
            })
            .collect()
    }

    /// Whether `id` is `of`, or under it.
    fn is_within(&self, id: &TaskId, of: &TaskId) -> bool {
        let mut at = Some(id);
        let mut seen = BTreeSet::new();
        while let Some(here) = at {
            if here == of {
                return true;
            }
            if !seen.insert(here) {
                return false;
            }
            at = self.tasks.get(here).and_then(|t| t.parent.as_ref());
        }
        false
    }

    fn name_root(
        &mut self,
        epic: &RootEpic,
        adopt: &Adopt,
        next: &TaskId,
    ) -> Result<(), RoadmapError> {
        let (id, created) = match epic {
            RootEpic::New(title) => {
                let task = new_epic(next.clone(), title.clone(), self.now);
                self.tasks.insert(next.clone(), task);
                (next.clone(), true)
            }
            RootEpic::Existing(id) => {
                let task = self.epic(id)?;
                if task.id.project != *self.project {
                    return Err(RoadmapError::RootElsewhere(id.clone()));
                }
                if let Some(parent) = &task.parent {
                    return Err(RoadmapError::RootHasParent {
                        task: id.clone(),
                        parent: parent.clone(),
                    });
                }
                (id.clone(), false)
            }
        };
        let before = self.root.replace(id.clone());
        let phases = match adopt {
            Adopt::These(phases) => {
                once_each(phases)?;
                phases.clone()
            }
            Adopt::All => {
                let mut tops: Vec<&PlanTask> = self
                    .tasks
                    .values()
                    .filter(|t| t.is_epic() && t.parent.is_none() && t.id.project == *self.project)
                    .filter(|t| t.id != id && Some(&t.id) != before.as_ref())
                    .collect();
                tops.sort_by(|a, b| ready_order(a, b));
                tops.into_iter().map(|t| t.id.clone()).collect()
            }
        };
        if before.as_ref() != Some(&id) {
            self.new_root = Some(NewRoot {
                epic: self.task(&id)?.named(),
                created,
                before,
            });
        }
        for phase in &phases {
            self.epic(phase)?;
            self.place(phase, &Destination::Under(id.clone()))?;
            let now = self.now;
            let task = self.task_mut(phase)?;
            if task.is_open() && !task.is_deferred(now) && task.acceptance.is_empty() {
                task.acceptance.push(DEFAULT_GATE.to_owned());
                self.gated.push(phase.clone());
            }
        }
        Ok(())
    }

    fn place(&mut self, id: &TaskId, to: &Destination) -> Result<(), RoadmapError> {
        let task = self.task(id)?;
        if self.is_root(id) {
            return Err(RoadmapError::IsRoot(id.clone()));
        }
        let parent = match to {
            Destination::Out => {
                if task.parent.is_some() {
                    self.is_ours(id)?;
                    self.named.insert(id.clone());
                    self.touch(id);
                    let task = self.task_mut(id)?;
                    task.parent = None;
                    task.rank = None;
                }
                return Ok(());
            }
            Destination::Under(epic) => self.epic(epic)?.id.clone(),
            Destination::Before(other) | Destination::After(other) => {
                if other == id {
                    return Err(RoadmapError::BesideItself(id.clone()));
                }
                let parent = self.task(other)?.parent.clone();
                parent.ok_or_else(|| RoadmapError::NoPlace(other.clone()))?
            }
        };
        if id.project != *self.project && parent.project != *self.project {
            return Err(RoadmapError::Elsewhere {
                task: id.clone(),
                parent,
            });
        }
        if self.is_within(&parent, id) {
            return Err(RoadmapError::Cycle(id.clone()));
        }
        self.insert(id, &parent, to)
    }

    /// Refuses a task that is neither the project's nor under an epic of it.
    fn is_ours(&self, id: &TaskId) -> Result<(), RoadmapError> {
        let parent = self.task(id)?.parent.as_ref();
        if id.project != *self.project && parent.is_none_or(|p| p.project != *self.project) {
            return Err(RoadmapError::NotTheProjects(id.clone()));
        }
        Ok(())
    }

    /// Puts `id` at its place under `parent`, with a rank there. The open siblings before it
    /// that have none get theirs first, in the order they are in.
    fn insert(
        &mut self,
        id: &TaskId,
        parent: &TaskId,
        to: &Destination,
    ) -> Result<(), RoadmapError> {
        let beside = self.beside(parent, Some(id));
        let place = |other: &TaskId| beside.iter().position(|s| s.id == *other);
        let (at, anchor) = match to {
            Destination::Before(other) => (place(other), Some(other)),
            Destination::After(other) => (place(other).map(|n| n + 1), Some(other)),
            Destination::Under(_) | Destination::Out => (None, None),
        };
        // The end is after the last one that keeps its place: a closed one with no rank goes on
        // following those that have one.
        let at = at.unwrap_or_else(|| {
            let last = beside.iter().rposition(|s| s.open || s.rank.is_some());
            last.map_or(0, |n| n + 1)
        });
        let task = self.task(id)?;
        let here = self.beside(parent, None).iter().position(|s| s.id == *id);
        if task.rank.is_some() && here == Some(at) {
            // It is there, and nothing but another move can change that.
            return Ok(());
        }
        let (low, high) = beside.split_at(at);
        let no_room = |beside: Option<&Sibling>, source| RoadmapError::NoRoom {
            beside: beside.map_or_else(|| parent.clone(), |s| s.id.clone()),
            source,
        };
        let gets_rank = |s: &Sibling| s.rank.is_none() && (s.open || Some(&s.id) == anchor);
        let unranked = low.iter().filter(|s| gets_rank(s)).count();
        if let Some(first) = low.first().filter(|_| unranked >= ROADMAP_MAX_WRITES) {
            return Err(RoadmapError::TooManyUnranked {
                task: id.clone(),
                parent: parent.clone(),
                unranked,
                first: first.id.clone(),
            });
        }
        let mut last: Option<Rank> = None;
        for sibling in low {
            match &sibling.rank {
                Some(rank) => last = Some(rank.clone()),
                None if gets_rank(sibling) => {
                    let rank = Rank::between(last.as_ref(), None)
                        .map_err(|e| no_room(Some(sibling), e))?;
                    self.touch(&sibling.id);
                    self.task_mut(&sibling.id)?.rank = Some(rank.clone());
                    last = Some(rank);
                }
                None => {}
            }
        }
        let next = high.first().and_then(|s| s.rank.as_ref());
        let rank = Rank::between(last.as_ref(), next)
            .map_err(|e| no_room(low.last().or_else(|| high.first()), e))?;
        self.named.insert(id.clone());
        self.touch(id);
        let task = self.task_mut(id)?;
        task.parent = Some(parent.clone());
        task.rank = Some(rank);
        Ok(())
    }

    fn replace(&mut self, old: &[TaskId], with: &[TaskId]) -> Result<(), RoadmapError> {
        let Some(first) = old.first().filter(|_| !with.is_empty()) else {
            return Err(RoadmapError::ReplacesNothing);
        };
        once_each(old.iter().chain(with))?;
        // Each of them is written, so this needs none of the checks below.
        if old.len() + with.len() > ROADMAP_MAX_WRITES {
            return Err(RoadmapError::TooManyWrites);
        }
        for id in old.iter().chain(with) {
            if self.is_root(id) {
                return Err(RoadmapError::IsRoot(id.clone()));
            }
            if !self.task(id)?.is_open() {
                return Err(RoadmapError::Closed(id.clone()));
            }
        }
        if let Some(id) = with.iter().find(|id| {
            let task = self.tasks.get(*id);
            task.is_some_and(|task| task.serves.is_some())
        }) {
            return Err(RoadmapError::MadeByARun(id.clone()));
        }
        for id in old {
            self.may_replace(id)?;
        }
        let place = self.task(first)?.parent.is_some();
        for id in with {
            if place && self.task(id)?.parent.is_none() {
                self.place(id, &Destination::Before(first.clone()))?;
            }
            // It has an event even where it stays: that says what it replaces.
            self.named.insert(id.clone());
            self.touch(id);
            let replaces = self.replaces.entry(id.clone()).or_default();
            replaces.extend(old.iter().cloned());
        }
        for id in old {
            self.carry_over(id, old, with)?;
            for new in with {
                let is_linked = [(id, new), (new, id)].into_iter().any(|(a, b)| {
                    let link = (LinkKind::RelatesTo, a.clone(), b.clone());
                    self.links.contains(&link)
                });
                if !is_linked {
                    self.link(LinkKind::RelatesTo, id, new)?;
                }
            }
        }
        for id in old {
            let task = self.task_mut(id)?;
            task.outcome = Some(Outcome::Superseded);
            task.display = DisplayStatus::Closed;
            self.closed.push(id.clone());
        }
        Ok(())
    }

    /// Whether an open task can be closed for others to take its place.
    fn may_replace(&self, id: &TaskId) -> Result<(), RoadmapError> {
        self.is_ours(id)?;
        let task = self.task(id)?;
        if let Some(holder) = &task.holder {
            return Err(RoadmapError::Held {
                task: id.clone(),
                holder: holder.clone(),
            });
        }
        if let Some(run) = task.run.as_ref().filter(|run| run.past_first) {
            return Err(RoadmapError::RunUnderWay {
                task: id.clone(),
                step: run.step.clone(),
            });
        }
        let mut open = self.tasks.values().filter(|t| t.is_open());
        if open.any(|t| t.id != *id && self.is_within(&t.id, id)) {
            return Err(RoadmapError::HasOpenTasks(id.clone()));
        }
        Ok(())
    }

    /// Gives each of `with` the `blocks` links that `id` has with open tasks, both ways. A link
    /// between two of the tasks the replace names goes with the task it replaces. One with a task
    /// that isn't in the facts is kept: dropping it could release what still waits.
    fn carry_over(
        &mut self,
        id: &TaskId,
        old: &[TaskId],
        with: &[TaskId],
    ) -> Result<(), RoadmapError> {
        let carried: Vec<(bool, TaskId)> = self
            .links
            .iter()
            .filter(|(kind, ..)| *kind == LinkKind::Blocks)
            .filter_map(|(_, from, to)| match (from == id, to == id) {
                (true, _) => Some((true, to.clone())),
                (_, true) => Some((false, from.clone())),
                _ => None,
            })
            .filter(|(_, other)| !old.contains(other) && !with.contains(other))
            .filter(|(_, other)| self.tasks.get(other).is_none_or(PlanTask::is_open))
            .collect();
        for new in with {
            for (blocks, other) in &carried {
                let (from, to) = if *blocks { (new, other) } else { (other, new) };
                let link = (LinkKind::Blocks, from.clone(), to.clone());
                if self.links.contains(&link) {
                    continue;
                }
                if self.blocks(to, from) {
                    return Err(RoadmapError::Cycle(new.clone()));
                }
                self.link(LinkKind::Blocks, from, to)?;
            }
        }
        Ok(())
    }

    /// Whether `from` blocks `to`, directly or through others.
    fn blocks(&self, from: &TaskId, to: &TaskId) -> bool {
        let mut seen = BTreeSet::new();
        let mut next = vec![from];
        while let Some(at) = next.pop() {
            if at == to {
                return true;
            }
            if seen.insert(at) {
                next.extend(self.blocking.get(at).into_iter().flatten());
            }
        }
        false
    }

    fn link(&mut self, kind: LinkKind, from: &TaskId, to: &TaskId) -> Result<(), RoadmapError> {
        let link = Link::new(kind, from.clone(), to.clone())
            .map_err(|_| RoadmapError::Cycle(from.clone()))?;
        if self.added.len() == ROADMAP_MAX_LINKS {
            return Err(RoadmapError::TooManyLinks);
        }
        if kind == LinkKind::Blocks {
            let blocked = self.blocking.entry(from.clone()).or_default();
            blocked.push(to.clone());
        }
        self.links.insert((kind, from.clone(), to.clone()));
        self.added.push(link);
        Ok(())
    }

    fn decision(self, facts: &PlanFacts) -> Result<RoadmapDecision, RoadmapError> {
        let were: BTreeMap<&TaskId, &PlanTask> = facts.tasks.iter().map(|t| (&t.id, t)).collect();
        let spot = |t: &PlanTask| Spot {
            parent: t.parent.clone(),
            rank: t.rank.clone(),
        };
        let mut placed = Vec::new();
        for id in &self.touched {
            let after = spot(self.task(id)?);
            let before = were.get(id).map(|t| spot(t)).unwrap_or_default();
            let replaces = self.replaces.get(id).cloned().unwrap_or_default();
            if before == after && replaces.is_empty() {
                continue;
            }
            placed.push(Placed {
                named: self.named.contains(id),
                from_phase: phase_of(facts.root.as_ref(), id, |id| {
                    were.get(id).and_then(|t| t.parent.as_ref())
                })
                .filter(|id| were.get(id).is_some_and(|t| t.is_epic())),
                to_phase: phase_of(self.root.as_ref(), id, |id| {
                    self.tasks.get(id).and_then(|t| t.parent.as_ref())
                })
                .filter(|id| self.tasks.get(id).is_some_and(PlanTask::is_epic)),
                task: id.clone(),
                before,
                after,
                replaces,
            });
        }
        // Under a root that was named just now, every epic is a phase that wasn't one.
        let is_new = |t: &PlanTask| {
            self.new_root.is_some() || were.get(&t.id).is_none_or(|was| was.parent != t.parent)
        };
        let standing: Vec<TaskId> = self
            .tasks
            .values()
            .filter(|t| t.parent.is_some() && t.parent == self.root && is_new(t))
            .filter(|t| t.is_epic() && t.is_open() && !t.is_deferred(self.now))
            .filter(|t| t.acceptance.is_empty())
            .map(|t| t.id.clone())
            .collect();
        let new_root = self.new_root.iter().map(|root| &root.epic.id);
        let ends = self.added.iter().flat_map(|link| [link.from(), link.to()]);
        let written: BTreeSet<&TaskId> = placed
            .iter()
            .map(|p| &p.task)
            .chain(new_root)
            .chain(&self.gated)
            .chain(&self.closed)
            .chain(ends)
            .collect();
        if written.len() > ROADMAP_MAX_WRITES {
            return Err(RoadmapError::TooManyWrites);
        }
        let epics = placed.iter().flat_map(|p| {
            let parents = [&p.before.parent, &p.after.parent];
            let phases = [&p.from_phase, &p.to_phase];
            parents.into_iter().chain(phases).flatten()
        });
        let titles = written
            .into_iter()
            .chain(epics)
            .chain(&standing)
            .chain(self.new_root.iter().filter_map(|root| root.before.as_ref()))
            .filter_map(|id| Some((id.clone(), self.tasks.get(id)?.title.clone())))
            .collect();
        Ok(RoadmapDecision {
            root: self.new_root,
            placed,
            gated: self.gated,
            standing,
            links: self.added,
            closed: self.closed,
            titles,
        })
    }
}

/// A task beside another, as an insertion needs it.
struct Sibling {
    id: TaskId,
    open: bool,
    rank: Option<Rank>,
}

/// The phase `id` is in, or is: the last one below `root` on the way up from it.
fn phase_of<'a>(
    root: Option<&TaskId>,
    id: &'a TaskId,
    parent: impl Fn(&TaskId) -> Option<&'a TaskId>,
) -> Option<TaskId> {
    let root = root?;
    let mut seen = BTreeSet::new();
    let mut at = id;
    while seen.insert(at) {
        let up = parent(at)?;
        if up == root {
            return Some(at.clone());
        }
        at = up;
    }
    None
}

fn once_each<'a>(ids: impl IntoIterator<Item = &'a TaskId>) -> Result<(), RoadmapError> {
    let mut seen = BTreeSet::new();
    for id in ids {
        if !seen.insert(id) {
            return Err(RoadmapError::NamedTwice(id.clone()));
        }
    }
    Ok(())
}

/// The root a request creates, as the store creates it: an epic with a title and nothing else.
fn new_epic(id: TaskId, title: Title, now: Timestamp) -> PlanTask {
    PlanTask {
        id,
        title,
        kind: TaskKind::Epic,
        priority: Priority::DEFAULT,
        created_at: now,
        updated_at: now,
        parent: None,
        rank: None,
        serves: None,
        display: DisplayStatus::Waiting,
        outcome: None,
        defer_until: None,
        acceptance: Vec::new(),
        holder: None,
        blocked_on: None,
        run: None,
        asks_person: 0,
    }
}
