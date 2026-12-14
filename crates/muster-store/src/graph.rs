//! The breadth-first dependency walk shared by the database and in-memory stores.

use std::collections::{BTreeMap, BTreeSet};

use muster_core::{AgentId, BlockedOn, Link, LinkKind, Status, TaskId, TaskKind, Title};

const MAX_TASKS: usize = 512;
const MAX_LINKS: usize = 2048;

/// The answer to [`crate::Store::graph`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyGraph {
    /// The root and every task a link names, in id order.
    pub tasks: Vec<DependencyTask>,
    /// Each edge once, by kind, from and to.
    pub links: Vec<Link>,
    /// An edge within the requested depth was omitted for size.
    pub truncated: bool,
}

/// What a graph says of one of its tasks: small, so a graph never reads a task's body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyTask {
    /// The task.
    pub id: TaskId,
    /// Its title.
    pub title: Title,
    /// What sort of work it is.
    pub kind: TaskKind,
    /// Its status.
    pub status: Status,
    /// Who holds it, when it is claimed.
    pub claimed_by: Option<AgentId>,
    /// What it waits on, when it is blocked.
    pub blocked_on: Option<BlockedOn>,
}

/// What a [`GraphWalk`] reached.
#[derive(Debug)]
pub struct Walked {
    /// The root and every task a link names.
    pub tasks: BTreeSet<TaskId>,
    /// Each edge once, by kind, from and to.
    pub links: Vec<Link>,
    /// An edge within the requested depth was omitted for size.
    pub truncated: bool,
}

type Key = (LinkKind, TaskId, TaskId);

/// One direction of the walk: the tasks it has reached, and those it reached last hop.
#[derive(Debug)]
struct Side {
    seen: BTreeSet<TaskId>,
    frontier: BTreeSet<TaskId>,
}

impl Side {
    fn new(root: &TaskId) -> Self {
        Self {
            seen: BTreeSet::from([root.clone()]),
            frontier: BTreeSet::from([root.clone()]),
        }
    }

    /// Reach `to` from `from`, when `from` is on the frontier and `to` is new this way.
    fn step(&mut self, from: &TaskId, to: &TaskId, next: &mut BTreeSet<TaskId>) {
        if self.frontier.contains(from) && self.seen.insert(to.clone()) {
            next.insert(to.clone());
        }
    }
}

/// A bounded walk for store implementations: two walks from the root in step, one up (the
/// links that arrive at a task: its blockers and its parent) and one down (the links that
/// leave it: what it blocks and its children). Neither turns round, so a co-blocker or a
/// sibling is in the graph only if a one-way path reaches it.
///
/// Each hop offers the links of the two frontiers, in any order. Even a dense frontier needs
/// only the first `MAX_LINKS + 1` distinct links in key order: either they fit or one proves
/// the graph is truncated.
#[derive(Debug)]
pub struct GraphWalk {
    up: Side,
    down: Side,
    tasks: BTreeSet<TaskId>,
    hop: BTreeMap<Key, Link>,
    found: BTreeMap<Key, Link>,
    truncated: bool,
}

impl GraphWalk {
    /// Start at the root, which counts towards the task limit.
    pub fn new(root: &TaskId) -> Self {
        Self {
            up: Side::new(root),
            down: Side::new(root),
            tasks: BTreeSet::from([root.clone()]),
            hop: BTreeMap::new(),
            found: BTreeMap::new(),
            truncated: false,
        }
    }

    /// The tasks whose arriving links to read this hop.
    pub fn up(&self) -> &BTreeSet<TaskId> {
        &self.up.frontier
    }

    /// The tasks whose leaving links to read this hop.
    pub fn down(&self) -> &BTreeSet<TaskId> {
        &self.down.frontier
    }

    /// Offer an edge. Only a dependency that arrives at [`Self::up`] or leaves
    /// [`Self::down`] extends the walk.
    pub fn visit(&mut self, link: &Link) {
        if matches!(link.kind(), LinkKind::Blocks | LinkKind::ParentOf)
            && (self.up.frontier.contains(link.to()) || self.down.frontier.contains(link.from()))
        {
            let key = (link.kind(), link.from().clone(), link.to().clone());
            self.hop.insert(key, link.clone());
            if self.hop.len() > HOP_ROWS {
                self.hop.pop_last();
            }
        }
    }

    /// End a hop. Stop at the first omitted edge or when no new task was reached.
    #[must_use]
    pub fn advance(&mut self) -> bool {
        let (mut up, mut down) = (BTreeSet::new(), BTreeSet::new());
        for (key, link) in std::mem::take(&mut self.hop) {
            if !self.found.contains_key(&key) {
                let ends = [link.from(), link.to()];
                let new = ends.iter().filter(|t| !self.tasks.contains(**t)).count();
                if self.found.len() == MAX_LINKS || self.tasks.len() + new > MAX_TASKS {
                    self.truncated = true;
                    return false;
                }
                self.tasks.extend(ends.into_iter().cloned());
                self.found.insert(key, link.clone());
            }
            // An edge one walk already kept still leads the other one on.
            self.up.step(link.to(), link.from(), &mut up);
            self.down.step(link.from(), link.to(), &mut down);
        }
        self.up.frontier = up;
        self.down.frontier = down;
        !(self.up.frontier.is_empty() && self.down.frontier.is_empty())
    }

    /// The completed hops, including the last hop's prefix if cut short.
    pub fn finish(self) -> Walked {
        Walked {
            tasks: self.tasks,
            links: self.found.into_values().collect(),
            truncated: self.truncated,
        }
    }
}

/// Each direction of each kind can contribute at most this many rows to one hop.
pub(crate) const HOP_ROWS: usize = MAX_LINKS + 1;
