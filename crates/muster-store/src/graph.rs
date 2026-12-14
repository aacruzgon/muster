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

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u32) -> TaskId {
        format!("uwb-{n}").parse().unwrap()
    }

    fn blocks(from: u32, to: u32) -> Link {
        Link::new(LinkKind::Blocks, id(from), id(to)).unwrap()
    }

    fn parent(from: u32, to: u32) -> Link {
        Link::new(LinkKind::ParentOf, id(from), id(to)).unwrap()
    }

    /// Walks `hops` hops from `uwb-1`, offering every link each hop, as `MemStore` does.
    fn walked(links: &[Link], hops: u32) -> Walked {
        let mut walk = GraphWalk::new(&id(1));
        for _ in 0..hops {
            links.iter().for_each(|link| walk.visit(link));
            if !walk.advance() {
                break;
            }
        }
        walk.finish()
    }

    #[test]
    fn exactly_the_link_limit_is_whole_and_one_more_is_truncated() {
        // 40 links leave the root; then 2008 leave the 40 tasks they reach.
        let mut links: Vec<_> = (2..42).map(|n| blocks(1, n)).collect();
        links.extend(
            (2..42)
                .flat_map(|from| (100..151).map(move |to| blocks(from, to)))
                .take(MAX_LINKS - 40),
        );
        let whole = walked(&links, 2);
        assert_eq!(whole.links.len(), MAX_LINKS);
        assert!(!whole.truncated);

        links.push(blocks(41, 200));
        let cut = walked(&links, 2);
        assert_eq!(cut.links, whole.links);
        assert!(cut.truncated);
    }

    #[test]
    fn a_link_between_two_tasks_already_in_fits_a_full_task_list() {
        // The root and 511 tasks, then a link among them on the second hop.
        let mut links: Vec<_> = (2..=512).map(|n| blocks(1, n)).collect();
        links.push(blocks(2, 3));
        let walked = walked(&links, 2);
        assert_eq!(walked.tasks.len(), MAX_TASKS);
        assert_eq!(walked.links.len(), 512);
        assert!(!walked.truncated);
    }

    #[test]
    fn a_link_one_walk_has_kept_still_leads_the_other_on() {
        // uwb-4 blocks the root, so the walk up keeps 3->4 on its second hop. The walk
        // down reaches uwb-3 on that hop too, takes 3->4 again on its third, and only so
        // gets to what uwb-4 blocks besides the root.
        let links = [
            parent(1, 2),
            parent(2, 3),
            blocks(3, 4),
            blocks(4, 1),
            blocks(4, 5),
        ];
        let walked = walked(&links, 4);
        assert!(walked.links.contains(&blocks(4, 5)), "{:?}", walked.links);
    }

    #[test]
    fn a_hop_that_repeats_every_link_found_still_sees_the_first_one_omitted() {
        // An epic waiting on its ten children, which block and parent 200 more tasks. The
        // second hop offers the 20 links of the first again beside 2200 new ones, so it
        // takes one row beyond the link limit to show that a link was left out.
        let children = 2..12_u32;
        let mut links: Vec<_> = children
            .clone()
            .flat_map(|c| [parent(1, c), blocks(c, 1)])
            .collect();
        for task in 100..300 {
            links.extend(children.clone().map(|c| blocks(c, task)));
            links.push(parent(2 + task % 10, task));
        }
        // Keep the offered rows just past the limit: 20 found, 2000 blocks, then parents.
        links.retain(|l| l.kind() == LinkKind::Blocks || l.to().number.get() < 129);
        assert_eq!(links.len(), MAX_LINKS + 1);
        let walked = walked(&links, 2);
        assert_eq!(walked.links.len(), MAX_LINKS);
        assert!(walked.truncated);
    }
}
