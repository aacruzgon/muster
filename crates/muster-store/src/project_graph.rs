//! One project's graph, for [`crate::Store::project_graph`]: which tasks and links it holds,
//! what each open task holds up and how much of each epic is closed. The rules are here once;
//! a store gives them its reads ([`ProjectGraphReads`]), all of one snapshot.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{
    DisplayStatus, Link, LinkKind, PROJECT_GRAPH_MAX_LINKS, PROJECT_GRAPH_MAX_TASKS, ProjectKey,
    TaskId, TaskKind,
};

use crate::DependencyTask;

/// What a project's graph is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectGraphQuery {
    /// The project.
    pub project: ProjectKey,
    /// The display statuses of the tasks the walk starts from. Closed work is on no frontier,
    /// so [`DisplayStatus::Closed`] adds nothing.
    pub frontier: BTreeSet<DisplayStatus>,
    /// How many `blocks` links away from those the tasks go, either way.
    pub hops: u8,
}

/// The answer to [`crate::Store::project_graph`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectGraph {
    /// The tasks, in id order.
    pub tasks: Vec<ProjectGraphTask>,
    /// The `blocks` links between two of those tasks, and the `parent_of` link that arrives at
    /// each, once each, by kind, from and to.
    pub links: Vec<Link>,
    /// Open work, or a link between open tasks, may be missing, so a count of what a task holds
    /// up may be low: it didn't fit, the project has more open tasks than a graph holds, so
    /// that some of the frontier wasn't read, a task has more links one way than a graph holds,
    /// so that none of them was, a count went past as many tasks, or links, again, or time ran
    /// out ([`ProjectGraphReads::time_is_up`]), which can cut the same project elsewhere the
    /// next time.
    pub truncated: bool,
    /// A chain through other projects took more reads, or more time, than it may, so a count of
    /// what a task holds up may be low. No task or link is missing for it.
    pub chains_truncated: bool,
    /// Closed tasks or their links may have been left out, and with them open tasks that only a
    /// closed one leads to. No count of what a task holds up is low for it.
    pub closed_truncated: bool,
}

/// A task of a [`ProjectGraph`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectGraphTask {
    /// What a graph says of a task.
    pub task: DependencyTask,
    /// Its display status.
    pub display: DisplayStatus,
    /// How many open tasks it blocks, directly or through other open tasks, in any project;
    /// 0 for a closed one.
    pub downstream_open: usize,
    /// Of an epic, its subtasks; `None` for another task, and for an epic with too many to
    /// count, or more than there was time to.
    pub subtasks: Option<SubtaskCounts>,
}

/// The tasks whose nearest epic is this one, epics aside.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubtaskCounts {
    /// How many are closed.
    pub closed: usize,
    /// How many there are.
    pub total: usize,
}

/// Which `blocks` links of a set of tasks a read is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Those that arrive: what blocks them.
    Arriving,
    /// Those that leave: what they block.
    Leaving,
}

impl Direction {
    /// The end of `link` whose links these are, and the other.
    fn ends(self, link: &Link) -> (&TaskId, &TaskId) {
        match self {
            Self::Arriving => (link.to(), link.from()),
            Self::Leaving => (link.from(), link.to()),
        }
    }
}

/// Tasks with their display statuses, as a read gives them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JudgedTasks {
    /// The tasks.
    pub tasks: Vec<(DependencyTask, DisplayStatus)>,
    /// Some were left out, since what blocks them is more than a graph holds, or than there was
    /// time to read.
    pub cut: bool,
}

/// How many `blocks` links a task has, whether the tasks at their other ends are open or closed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkCounts {
    /// Those that arrive.
    pub arriving: usize,
    /// Those that leave.
    pub leaving: usize,
}

impl LinkCounts {
    fn of(self, direction: Direction) -> usize {
        match direction {
            Direction::Arriving => self.arriving,
            Direction::Leaving => self.leaving,
        }
    }
}

/// One task under another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subtask {
    /// Its parent.
    pub parent: TaskId,
    /// The task.
    pub task: TaskId,
    /// Whether it is an epic.
    pub epic: bool,
    /// Whether it is closed.
    pub closed: bool,
}

/// The reads [`project_graph`] makes, all of one snapshot at one instant. No read is asked for
/// more than the graph's limits allow, however large the project.
pub trait ProjectGraphReads: Sync {
    /// What a read fails with.
    type Error: Send;

    /// The project's tasks that aren't closed, each with its display status: those in
    /// progress, then the blocked, then the open, each by priority, then age, then id, and at
    /// most `limit`.
    fn open_tasks(
        &self,
        limit: usize,
    ) -> impl Future<Output = Result<JudgedTasks, Self::Error>> + Send;

    /// Whether the graph has taken as long as its links may. No more of them are read then, and
    /// it says what it left out.
    fn time_is_up(&self) -> bool;

    /// Whether it has taken as long as counting its epics' subtasks may. No more of them are
    /// read then.
    fn counting_time_is_up(&self) -> bool;

    /// How many `blocks` links each of `ids` has; one that isn't in the answer has none.
    fn link_counts(
        &self,
        ids: &BTreeSet<TaskId>,
    ) -> impl Future<Output = Result<BTreeMap<TaskId, LinkCounts>, Self::Error>> + Send;

    /// The `blocks` links of `ids` in one direction whose other end is open: the first `limit`,
    /// in order of the project and number of the task of `ids`, then of the other.
    fn open_neighbours(
        &self,
        ids: &BTreeSet<TaskId>,
        direction: Direction,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<Link>, Self::Error>> + Send;

    /// Those whose other end is closed, in the same order, with when that end last changed.
    fn closed_neighbours(
        &self,
        ids: &BTreeSet<TaskId>,
        direction: Direction,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<(Link, Timestamp)>, Self::Error>> + Send;

    /// The `parent_of` links that arrive at `ids`, in any order: at most one each.
    fn parents(
        &self,
        ids: &BTreeSet<TaskId>,
    ) -> impl Future<Output = Result<Vec<Link>, Self::Error>> + Send;

    /// How many tasks are directly under each of `ids`, for those with any, in any order.
    fn subtask_totals(
        &self,
        ids: &BTreeSet<TaskId>,
    ) -> impl Future<Output = Result<Vec<(TaskId, usize)>, Self::Error>> + Send;

    /// The tasks directly under `ids`, in any order.
    fn subtasks(
        &self,
        ids: &BTreeSet<TaskId>,
    ) -> impl Future<Output = Result<Vec<Subtask>, Self::Error>> + Send;

    /// The tasks `ids`, in any order.
    fn tasks(
        &self,
        ids: &BTreeSet<TaskId>,
    ) -> impl Future<Output = Result<JudgedTasks, Self::Error>> + Send;
}

/// How much a graph may hold.
#[derive(Debug, Clone, Copy)]
struct Limits {
    tasks: usize,
    links: usize,
}

/// How many links in a row are followed out of the project, or up or down from an epic, each a
/// read of its own. Work in the project is all read at once, however long its chains.
const ROUNDS: usize = 32;

/// How many tasks' links are read at once. Tests have boards of a few tasks, and read them in
/// parts too.
const AT_ONCE: usize = if cfg!(test) { 5 } else { 256 };

/// How many links those tasks may have. A read goes through every link of its tasks, however
/// few it may give, so this is what bounds the time one takes: 32 tasks that each block 4,000
/// are more than a call has time for. One task with more is read by itself, and with more than
/// [`READABLE`] not at all.
const LINKS_AT_ONCE: usize = 4096;

/// How many links a task may have one way for them to be read. A graph has no room for more, and
/// one read may not have time for them.
pub(crate) const READABLE: usize = PROJECT_GRAPH_MAX_LINKS;

/// `items`, each with how many links it has, in order and in parts of at most `most` items and
/// `links` links; one with more links than that is a part of its own.
pub(crate) fn parts<T>(
    items: impl IntoIterator<Item = (T, usize)>,
    most: usize,
    links: usize,
) -> Vec<Vec<T>> {
    let mut parts: Vec<Vec<T>> = Vec::new();
    let mut held = 0;
    for (item, has) in items {
        match parts.last_mut() {
            Some(part) if part.len() < most && held + has <= links => {
                held += has;
                part.push(item);
            }
            _ => {
                held = has;
                parts.push(vec![item]);
            }
        }
    }
    parts
}

/// The parts `ids` are read in for their links in one direction, without those that have too
/// many to read.
fn at_once(
    ids: &BTreeSet<TaskId>,
    counts: &BTreeMap<TaskId, LinkCounts>,
    direction: Direction,
) -> Vec<BTreeSet<TaskId>> {
    let has = |id: &TaskId| counts.get(id).map_or(0, |counts| counts.of(direction));
    let ids = ids.iter().map(|id| (id.clone(), has(id)));
    let ids = ids.filter(|(_, has)| *has <= READABLE);
    let parts = parts(ids, AT_ONCE, LINKS_AT_ONCE);
    parts.into_iter().map(BTreeSet::from_iter).collect()
}

/// Works out `query`'s graph from `reads`.
///
/// # Errors
/// The first read that fails.
pub async fn project_graph<R: ProjectGraphReads>(
    reads: &R,
    query: &ProjectGraphQuery,
) -> Result<ProjectGraph, R::Error> {
    let limits = Limits {
        tasks: PROJECT_GRAPH_MAX_TASKS,
        links: PROJECT_GRAPH_MAX_LINKS,
    };
    within(reads, query, limits).await
}

async fn within<R: ProjectGraphReads>(
    reads: &R,
    query: &ProjectGraphQuery,
    limits: Limits,
) -> Result<ProjectGraph, R::Error> {
    let mut walk = Walk {
        reads,
        limits,
        nodes: BTreeSet::new(),
        parents: BTreeMap::new(),
        blocks: BTreeMap::new(),
        open_ends: BTreeSet::new(),
        read: BTreeSet::new(),
        truncated: false,
        chains_truncated: false,
        closed_truncated: false,
    };
    let JudgedTasks {
        tasks: mut listed,
        cut,
    } = reads.open_tasks(limits.tasks + 1).await?;
    walk.truncated = cut || listed.len() > limits.tasks;
    // Closed work is then looked for near only some of the frontier.
    walk.closed_truncated = cut;
    listed.truncate(limits.tasks);
    let work: BTreeSet<TaskId> = listed.iter().map(|(task, _)| task.id.clone()).collect();
    let start = listed
        .iter()
        .filter(|(_, display)| query.frontier.contains(display))
        .map(|(task, _)| task.id.clone())
        .collect();
    let closed = walk.hops(start, query.hops).await?;
    walk.add_ancestors(walk.nodes.clone()).await?;
    walk.add_closed(closed).await?;
    // The last hop's links, and those of the parents added: every link between two tasks
    // of the graph has then been read.
    let unread = walk.nodes.difference(&walk.read).cloned().collect();
    walk.look(&unread).await?;

    let mut facts: BTreeMap<TaskId, (DependencyTask, DisplayStatus)> = listed
        .into_iter()
        .map(|(task, display)| (task.id.clone(), (task, display)))
        .filter(|(id, _)| walk.nodes.contains(id))
        .collect();
    let missing: BTreeSet<TaskId> = walk
        .nodes
        .iter()
        .filter(|id| !facts.contains_key(*id))
        .cloned()
        .collect();
    if !missing.is_empty() {
        // A task left out here takes its links with it, those to closed tasks too.
        let read = reads.tasks(&missing).await?;
        walk.truncated |= read.cut;
        walk.closed_truncated |= read.cut;
        facts.extend(read.tasks.into_iter().map(|t| (t.0.id.clone(), t)));
    }
    let open: BTreeSet<TaskId> = facts
        .iter()
        .filter(|(_, (_, display))| *display != DisplayStatus::Closed)
        .map(|(id, _)| id.clone())
        .collect();
    let held_up = walk.held_up(&open, &work, &query.project).await?;
    let epics = facts
        .values()
        .filter(|(task, _)| task.kind == TaskKind::Epic)
        .map(|(task, _)| task.id.clone())
        .collect();
    let subtasks = subtask_counts(reads, epics, limits.links).await?;
    let links = walk.links(&facts, &open);
    Ok(ProjectGraph {
        tasks: facts
            .into_iter()
            .map(|(id, (task, display))| ProjectGraphTask {
                task,
                display,
                downstream_open: held_up.get(&id).copied().unwrap_or(0),
                subtasks: subtasks.get(&id).copied(),
            })
            .collect(),
        links,
        truncated: walk.truncated,
        chains_truncated: walk.chains_truncated,
        closed_truncated: walk.closed_truncated,
    })
}

/// What a walk has found so far.
struct Walk<'r, R> {
    reads: &'r R,
    limits: Limits,
    /// The graph's tasks.
    nodes: BTreeSet<TaskId>,
    /// The parent of each, where the graph has it.
    parents: BTreeMap<TaskId, TaskId>,
    /// What each task blocks, by the links read, whether or not both ends are in the graph.
    blocks: BTreeMap<TaskId, BTreeSet<TaskId>>,
    /// The open tasks among their ends that a read said are open.
    open_ends: BTreeSet<TaskId>,
    /// The tasks whose `blocks` links have been read in both directions.
    read: BTreeSet<TaskId>,
    truncated: bool,
    chains_truncated: bool,
    closed_truncated: bool,
}

/// The tasks at the other ends of links, the closed ones with when each last changed.
#[derive(Default)]
struct Ends {
    open: BTreeSet<TaskId>,
    closed: BTreeMap<TaskId, Timestamp>,
}

impl<R: ProjectGraphReads> Walk<'_, R> {
    fn add_block(&mut self, link: &Link) {
        let blocked = self.blocks.entry(link.from().clone()).or_default();
        blocked.insert(link.to().clone());
    }

    /// How many links each of `ids` has, a few tasks at a time: a count goes through all of a
    /// task's links too, though without reading them. None is said to have any once there is no
    /// time to read them.
    async fn counts(
        &self,
        ids: &BTreeSet<TaskId>,
    ) -> Result<BTreeMap<TaskId, LinkCounts>, R::Error> {
        let mut counts = BTreeMap::new();
        for some in parts(ids.iter().map(|id| (id.clone(), 0)), AT_ONCE, 0) {
            if self.reads.time_is_up() {
                break;
            }
            counts.extend(self.reads.link_counts(&some.into_iter().collect()).await?);
        }
        Ok(counts)
    }

    /// The links in one direction of the tasks of `parts` to open tasks, as many as a graph
    /// holds and there is time for, and those of the tasks that it has every link of. The links
    /// come a task's at a time, so when some don't fit, that is each task before the one they
    /// were cut at.
    async fn open_links(
        &self,
        parts: Vec<BTreeSet<TaskId>>,
        direction: Direction,
    ) -> Result<(Vec<Link>, BTreeSet<TaskId>), R::Error> {
        let most = self.limits.links;
        let (mut found, mut whole) = (Vec::new(), BTreeSet::new());
        for some in parts {
            if self.reads.time_is_up() {
                break;
            }
            let limit = most + 1 - found.len();
            let more = self.reads.open_neighbours(&some, direction, limit).await?;
            found.extend(more);
            if let Some(cut_at) = found.get(most).map(|link| direction.ends(link).0.clone()) {
                found.truncate(most);
                let of = found.iter().map(|link| direction.ends(link).0);
                whole.extend(of.filter(|id| **id != cut_at).cloned());
                break;
            }
            whole.extend(some);
        }
        Ok((found, whole))
    }

    /// The links in one direction of the tasks of `parts` to closed tasks, as many as a graph
    /// holds and there is time for, and whether that is all of them.
    async fn closed_links(
        &self,
        parts: Vec<BTreeSet<TaskId>>,
        direction: Direction,
    ) -> Result<(Vec<(Link, Timestamp)>, bool), R::Error> {
        let most = self.limits.links;
        let mut found = Vec::new();
        for some in parts {
            if self.reads.time_is_up() {
                return Ok((found, false));
            }
            let limit = most + 1 - found.len();
            let more = self.reads.closed_neighbours(&some, direction, limit);
            found.extend(more.await?);
            if found.len() > most {
                found.truncate(most);
                return Ok((found, false));
            }
        }
        Ok((found, true))
    }

    /// Reads the `blocks` links of `ids` in both directions: those to open tasks, and then, of
    /// a direction that has all of those, the links to closed ones, since a graph full of open
    /// work has no room for them.
    async fn look(&mut self, ids: &BTreeSet<TaskId>) -> Result<Ends, R::Error> {
        let mut ends = Ends::default();
        let mut cut = Vec::new();
        let counts = self.counts(ids).await?;
        for direction in [Direction::Arriving, Direction::Leaving] {
            let parts = at_once(ids, &counts, direction);
            let (open, whole) = self.open_links(parts, direction).await?;
            for link in open {
                let other = direction.ends(&link).1;
                self.open_ends.insert(other.clone());
                ends.open.insert(other.clone());
                self.add_block(&link);
            }
            if whole.len() < ids.len() {
                cut.push(direction);
            }
        }
        self.truncated |= !cut.is_empty();
        for direction in [Direction::Arriving, Direction::Leaving] {
            if cut.contains(&direction) {
                self.closed_truncated = true;
                continue;
            }
            let parts = at_once(ids, &counts, direction);
            let (closed, all) = self.closed_links(parts, direction).await?;
            self.closed_truncated |= !all;
            for (link, changed) in closed {
                ends.closed.insert(direction.ends(&link).1.clone(), changed);
                self.add_block(&link);
            }
        }
        self.read.extend(ids.iter().cloned());
        Ok(ends)
    }

    /// Puts `start` and the open tasks within `hops` of it in the graph, and gives the closed
    /// ones: the nearest first, then the latest changed.
    async fn hops(&mut self, start: BTreeSet<TaskId>, hops: u8) -> Result<Vec<TaskId>, R::Error> {
        self.nodes.clone_from(&start);
        let mut closed = Vec::new();
        let mut seen = start.clone();
        let mut ring = start;
        for _ in 0..hops {
            let ends = self.look(&ring).await?;
            ring = BTreeSet::new();
            for id in ends.open {
                if seen.contains(&id) {
                    continue;
                }
                if self.nodes.len() == self.limits.tasks {
                    self.truncated = true;
                    break;
                }
                seen.insert(id.clone());
                self.nodes.insert(id.clone());
                ring.insert(id);
            }
            let mut latest: Vec<(TaskId, Timestamp)> = ends.closed.into_iter().collect();
            latest.sort_by(|(a, x), (b, y)| y.cmp(x).then(a.cmp(b)));
            for (id, _) in latest {
                if seen.contains(&id) {
                    continue;
                }
                if closed.len() == self.limits.tasks {
                    self.closed_truncated = true;
                    break;
                }
                seen.insert(id.clone());
                closed.push(id.clone());
                ring.insert(id);
            }
            if ring.is_empty() {
                break;
            }
        }
        Ok(closed)
    }

    /// Puts the parents of `ring` in the graph, theirs, and so on up, while there is room;
    /// says whether they all are.
    async fn climb(&mut self, mut ring: BTreeSet<TaskId>) -> Result<bool, R::Error> {
        let mut whole = true;
        for _ in 0..ROUNDS {
            if ring.is_empty() {
                return Ok(whole);
            }
            let mut found = self.reads.parents(&ring).await?;
            found.sort_by(|a, b| a.to().cmp(b.to()));
            ring = BTreeSet::new();
            for link in found {
                let (parent, child) = (link.from(), link.to());
                if !self.nodes.contains(parent) {
                    if self.nodes.len() == self.limits.tasks {
                        whole = false;
                        continue;
                    }
                    self.nodes.insert(parent.clone());
                    ring.insert(parent.clone());
                }
                self.parents.insert(child.clone(), parent.clone());
            }
        }
        Ok(whole && ring.is_empty())
    }

    async fn add_ancestors(&mut self, of: BTreeSet<TaskId>) -> Result<(), R::Error> {
        self.truncated |= !self.climb(of).await?;
        Ok(())
    }

    /// Puts as many of `closed` in the graph as there is room for, each with its parent.
    async fn add_closed(&mut self, closed: Vec<TaskId>) -> Result<(), R::Error> {
        let room = self.limits.tasks - self.nodes.len();
        self.closed_truncated |= closed.len() > room;
        let closed: Vec<TaskId> = closed.into_iter().take(room).collect();
        if closed.is_empty() {
            return Ok(());
        }
        let found = self
            .reads
            .parents(&closed.iter().cloned().collect())
            .await?;
        let parents: BTreeMap<&TaskId, &TaskId> =
            found.iter().map(|l| (l.to(), l.from())).collect();
        let mut added = BTreeSet::new();
        for id in &closed {
            let parent = parents.get(id).copied();
            let new = [Some(id), parent]
                .into_iter()
                .flatten()
                .filter(|t| !self.nodes.contains(*t))
                .count();
            if self.nodes.len() + new > self.limits.tasks {
                self.closed_truncated = true;
                break;
            }
            self.nodes.insert(id.clone());
            if let Some(parent) = parent {
                if self.nodes.insert(parent.clone()) {
                    added.insert(parent.clone());
                }
                self.parents.insert(id.clone(), parent.clone());
            }
        }
        self.closed_truncated |= !self.climb(added).await?;
        Ok(())
    }

    /// How many open tasks each of `open`, the graph's open tasks, holds up. The links out of
    /// the open tasks past the graph are read for it, for at most as many tasks again. Those of
    /// `work`, the project's own open tasks, are read all at once when the first is needed, as
    /// far as they fit in one read, so only a chain through other projects takes a read for
    /// each link.
    async fn held_up(
        &mut self,
        open: &BTreeSet<TaskId>,
        work: &BTreeSet<TaskId>,
        project: &ProjectKey,
    ) -> Result<BTreeMap<TaskId, usize>, R::Error> {
        let mut walked = open.clone();
        let most = open.len() + self.limits.tasks;
        let mut followed = self.read.clone();
        // The tasks walked whose links haven't been followed since they were read.
        let mut fresh = walked.clone();
        // The reads made but for that of the project's own work.
        let mut rounds = 0;
        let mut own_read = false;
        loop {
            if !self.reach(&mut walked, fresh, most) {
                self.truncated = true;
                break;
            }
            let mut unread: BTreeSet<TaskId> = walked.difference(&followed).cloned().collect();
            if unread.is_empty() {
                break;
            }
            if rounds == ROUNDS || self.reads.time_is_up() {
                let own = |task: &TaskId| task.project == *project;
                self.truncated |= unread.iter().any(own);
                self.chains_truncated = !unread.iter().all(own);
                break;
            }
            let ahead = !own_read && !unread.is_disjoint(work);
            if ahead {
                own_read = true;
                unread.extend(work.difference(&followed).cloned());
            } else {
                rounds += 1;
            }
            let counts = self.counts(&unread).await?;
            let parts = at_once(&unread, &counts, Direction::Leaving);
            let (links, mut whole) = self.open_links(parts, Direction::Leaving).await?;
            for link in links {
                self.open_ends.insert(link.to().clone());
                self.add_block(&link);
            }
            // What was left of the project's work is read when it is needed: it may be nowhere
            // near the graph. With no time left, what is needed is found missing above.
            if whole.len() < unread.len() && !ahead && !self.reads.time_is_up() {
                self.truncated = true;
                whole = unread;
            }
            fresh = whole.intersection(&walked).cloned().collect();
            followed.extend(whole);
        }
        Ok(downstream(&walked, pairs(&self.blocks)))
    }

    /// Adds to `walked` every open task that the links read so far lead to from those of it in
    /// `from`, up to `most` in all; says whether that was every one.
    fn reach(&self, walked: &mut BTreeSet<TaskId>, from: BTreeSet<TaskId>, most: usize) -> bool {
        let mut ring: Vec<TaskId> = from.into_iter().collect();
        while let Some(at) = ring.pop() {
            for to in self.blocks.get(&at).into_iter().flatten() {
                if walked.contains(to) || !self.open_ends.contains(to) {
                    continue;
                }
                if walked.len() == most {
                    return false;
                }
                walked.insert(to.clone());
                ring.push(to.clone());
            }
        }
        true
    }

    /// The links between the graph's tasks: between open tasks first, then to parents, then
    /// those with a closed end, while there is room; by kind, from and to.
    fn links(
        &mut self,
        facts: &BTreeMap<TaskId, (DependencyTask, DisplayStatus)>,
        open: &BTreeSet<TaskId>,
    ) -> Vec<Link> {
        let (work, done): (Vec<_>, Vec<_>) = pairs(&self.blocks)
            .filter(|(from, to)| facts.contains_key(from) && facts.contains_key(to))
            .partition(|(from, to)| open.contains(from) && open.contains(to));
        let parents: Vec<_> = self
            .parents
            .iter()
            .filter(|(child, parent)| facts.contains_key(*child) && facts.contains_key(*parent))
            .collect();
        let for_work = self.limits.links.saturating_sub(parents.len());
        let for_done = for_work.saturating_sub(work.len());
        self.truncated |= work.len() > for_work;
        self.closed_truncated |= done.len() > for_done;
        let blocks: BTreeSet<(&TaskId, &TaskId)> = work
            .into_iter()
            .take(for_work)
            .chain(done.into_iter().take(for_done))
            .collect();
        let parents: BTreeSet<(&TaskId, &TaskId)> = parents
            .into_iter()
            .map(|(child, parent)| (parent, child))
            .collect();
        // No link read goes from a task to itself, so none is refused here.
        blocks
            .into_iter()
            .map(|(from, to)| (LinkKind::Blocks, from, to))
            .chain(parents.into_iter().map(|(p, c)| (LinkKind::ParentOf, p, c)))
            .filter_map(|(kind, from, to)| Link::new(kind, from.clone(), to.clone()).ok())
            .collect()
    }
}

/// The links of `blocks`, from and to.
fn pairs(blocks: &BTreeMap<TaskId, BTreeSet<TaskId>>) -> impl Iterator<Item = (&TaskId, &TaskId)> {
    let blocks = blocks.iter();
    blocks.flat_map(|(from, blocked)| blocked.iter().map(move |to| (from, to)))
}

/// How many of the tasks of `open` each of them blocks, directly or through others of them,
/// for those that block any.
fn downstream<'a>(
    open: &BTreeSet<TaskId>,
    blocks: impl Iterator<Item = (&'a TaskId, &'a TaskId)>,
) -> BTreeMap<TaskId, usize> {
    let ids: Vec<&TaskId> = open.iter().collect();
    let index: BTreeMap<&TaskId, usize> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let mut next = vec![Vec::new(); ids.len()];
    let mut before = vec![Vec::new(); ids.len()];
    for (from, to) in blocks {
        if let (Some(&from), Some(&to)) = (index.get(from), index.get(to)) {
            next[from].push(to);
            before[to].push(from);
        }
    }
    // Each task's set of what it holds up, one bit a task, from the end of each chain back: a
    // task's is what it blocks and their sets together.
    let words = ids.len().div_ceil(64);
    let mut held: Vec<Option<Vec<u64>>> = vec![None; ids.len()];
    let mut left: Vec<usize> = next.iter().map(Vec::len).collect();
    let mut queue: Vec<usize> = (0..ids.len()).filter(|i| left[*i] == 0).collect();
    while let Some(at) = queue.pop() {
        let mut bits = vec![0_u64; words];
        for &to in &next[at] {
            bits[to / 64] |= 1 << (to % 64);
            for (word, more) in bits.iter_mut().zip(held[to].iter().flatten()) {
                *word |= more;
            }
        }
        held[at] = Some(bits);
        for &b in &before[at] {
            left[b] -= 1;
            if left[b] == 0 {
                queue.push(b);
            }
        }
    }
    let walked = |from: usize| {
        let mut seen = BTreeSet::new();
        let mut stack = vec![from];
        while let Some(at) = stack.pop() {
            stack.extend(
                next[at]
                    .iter()
                    .filter(|to| **to != from && seen.insert(**to)),
            );
        }
        seen.len()
    };
    ids.iter()
        .enumerate()
        .map(|(i, id)| {
            // What is left leads into a cycle, which a store refuses.
            let n = held[i].as_ref().map_or_else(
                || walked(i),
                |bits| bits.iter().map(|w| w.count_ones() as usize).sum(),
            );
            ((*id).clone(), n)
        })
        .filter(|(_, n)| *n > 0)
        .collect()
}

/// How much of each of `epics` is closed, reading at most `most` subtasks in all: the smallest
/// epics first, and one that doesn't fit, or that there is no time to count to its end, is left
/// out.
async fn subtask_counts<R: ProjectGraphReads>(
    reads: &R,
    epics: BTreeSet<TaskId>,
    most: usize,
) -> Result<BTreeMap<TaskId, SubtaskCounts>, R::Error> {
    let mut counts: BTreeMap<TaskId, SubtaskCounts> = epics
        .iter()
        .map(|epic| (epic.clone(), SubtaskCounts::default()))
        .collect();
    let mut left = most;
    // The tasks whose subtasks are read next, each with the epic they count for.
    let mut parents: BTreeMap<TaskId, TaskId> =
        epics.into_iter().map(|epic| (epic.clone(), epic)).collect();
    for round in 0.. {
        if parents.is_empty() {
            break;
        }
        if reads.counting_time_is_up() {
            counts.retain(|epic, _| !parents.values().any(|of| of == epic));
            break;
        }
        let mut totals = reads
            .subtask_totals(&parents.keys().cloned().collect())
            .await?;
        totals.sort_by(|(a, n), (b, m)| n.cmp(m).then(a.cmp(b)));
        let mut wanted = BTreeSet::new();
        for (parent, total) in totals {
            if round < ROUNDS && total <= left {
                left -= total;
                wanted.insert(parent);
            } else if let Some(epic) = parents.get(&parent) {
                counts.remove(epic);
            }
        }
        wanted.retain(|parent| parents.get(parent).is_some_and(|e| counts.contains_key(e)));
        if wanted.is_empty() {
            break;
        }
        let mut next = BTreeMap::new();
        for subtask in reads.subtasks(&wanted).await? {
            let Some(epic) = parents.get(&subtask.parent).filter(|_| !subtask.epic) else {
                continue;
            };
            if let Some(count) = counts.get_mut(epic) {
                count.total += 1;
                count.closed += usize::from(subtask.closed);
                next.insert(subtask.task, epic.clone());
            }
        }
        parents = next;
    }
    Ok(counts)
}

#[cfg(test)]
#[path = "project_graph_tests.rs"]
mod tests;
