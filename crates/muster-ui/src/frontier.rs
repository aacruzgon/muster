//! What the dependency graph draws (wireframe 04): the **frontier** (claimed, ready and on
//! you) with what lies a few `blocks` hops from it, each task under its epic, closed work
//! folded into its epic's band and deep waiting work into counts, what each blocker holds
//! up, and the longest chain of open work.
//!
//! `/v1` has no project-wide graph, so the edges are read with `GET /v1/tasks/{id}/graph`
//! for each task of the frontier and each open epic ([`read`]), only while the graph is
//! open, and a task's graph is read again only when one of the tasks in it has changed.
//! GET requests only, through the CLI's client.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use jiff::{SignedDuration, Timestamp};
use muster::client::{Client, ClientError};
use muster_api::{Graph, LinkView, TaskView};
use muster_core::{ExitCode, LinkKind, ProjectKey, Revision, TaskId, TaskKind};
use serde::{Deserialize, Serialize};

use crate::model::{Display, Model};
use crate::snapshot::{Answer, Snapshot};

/// How far each task's graph is walked: far enough for everything a blocker holds up.
const DEPTH: &str = "32";

/// The most graphs read: one request each, the first time, so a big ready queue doesn't
/// stall the view. The rest are counted.
pub const GRAPH_ROOTS: usize = 100;

/// How recently closed work must have changed to be drawn beside the frontier, rather
/// than folded into its epic's band.
pub const RECENTLY_CLOSED: SignedDuration = SignedDuration::from_hours(6);

/// How many `blocks` hops from the frontier are drawn, unless the reader asks.
pub const HOPS: u8 = 2;

/// The most hops the reader can ask for.
pub const MOST_HOPS: u8 = 6;

/// The edges read for the graph, `GET /v1/tasks/{id}/graph`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphRead {
    /// When.
    pub at: Timestamp,
    /// Each task's graph read.
    pub roots: Vec<RootRead>,
    /// How many tasks of the frontier and open epics have no graph here: past
    /// [`GRAPH_ROOTS`], or the server stayed busy.
    #[serde(default)]
    pub not_read: usize,
    /// Why the last attempt failed, when it did: these are then the graphs read at
    /// [`GraphRead::at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

/// One task's graph, and the revisions of its tasks when it was read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootRead {
    /// The task.
    pub root: TaskId,
    /// Each of its tasks' revisions: a link added or removed moves both ends', so the
    /// graph stands while these do.
    pub revs: BTreeMap<TaskId, Revision>,
    /// Its `blocks` and `parent_of` edges.
    pub links: Vec<LinkView>,
    /// The server left edges out to keep the answer small.
    #[serde(default)]
    pub truncated: bool,
}

/// Whether `task` is on the frontier: claimed, ready or waiting on the human.
const fn on_frontier(display: Display) -> bool {
    matches!(display, Display::Claimed | Display::Ready | Display::OnYou)
}

fn is_epic(task: &TaskView) -> bool {
    task.kind.known() == Some(&TaskKind::Epic)
}

/// The tasks whose graphs the view needs, the first read first: those waiting on you,
/// the claimed, the open epics, then the ready, each by priority.
pub fn roots<'a>(tasks: &'a [TaskView], ready: &[TaskId], now: Timestamp) -> Vec<&'a TaskView> {
    let ready: BTreeSet<&TaskId> = ready.iter().collect();
    let mut out: Vec<(u8, &TaskView)> = tasks
        .iter()
        .filter_map(|t| {
            let display = crate::model::display(t, &ready, now);
            let rank = match display {
                Display::OnYou => 0,
                Display::Claimed => 1,
                Display::Closed => return None,
                _ if is_epic(t) => 2,
                Display::Ready => 3,
                _ => return None,
            };
            Some((rank, t))
        })
        .collect();
    out.sort_by(|(a, x), (b, y)| {
        a.cmp(b)
            .then(x.priority.cmp(&y.priority))
            .then(x.id.cmp(&y.id))
    });
    out.into_iter().map(|(_, t)| t).collect()
}

/// Reads the graph of each of [`roots`] with `get`, keeping those of `previous` whose
/// tasks haven't changed. A read that stays busy keeps what was read before and asks for
/// no more.
///
/// # Errors
/// The first read that fails other than busy, and a busy one that leaves nothing at all.
pub fn read_with(
    mut get: impl FnMut(&TaskId) -> Result<Graph, ClientError>,
    tasks: &[TaskView],
    ready: &[TaskId],
    now: Timestamp,
    previous: Option<&GraphRead>,
) -> Result<GraphRead, ClientError> {
    let revs: BTreeMap<&TaskId, Revision> = tasks.iter().map(|t| (&t.id, t.rev)).collect();
    let held: BTreeMap<&TaskId, &RootRead> = previous
        .map(|p| p.roots.iter().map(|r| (&r.root, r)).collect())
        .unwrap_or_default();
    let wanted = roots(tasks, ready, now);
    let mut not_read = wanted.len().saturating_sub(GRAPH_ROOTS);
    let mut out = Vec::with_capacity(wanted.len().min(GRAPH_ROOTS));
    let mut busy = None;
    for task in wanted.into_iter().take(GRAPH_ROOTS) {
        let kept = held.get(&task.id).copied();
        if let Some(kept) = kept.filter(|k| unchanged(k, &revs)) {
            out.push(kept.clone());
            continue;
        }
        if busy.is_none() {
            match get(&task.id) {
                Ok(graph) => {
                    out.push(root_read(graph, &revs));
                    continue;
                }
                Err(e) if e.exit_code() == ExitCode::Busy => busy = Some(e),
                Err(e) => return Err(e),
            }
        }
        match kept {
            Some(kept) => out.push(kept.clone()),
            None => not_read += 1,
        }
    }
    match busy {
        Some(e) if out.is_empty() => Err(e),
        _ => Ok(GraphRead {
            at: now,
            roots: out,
            not_read,
            failure: None,
        }),
    }
}

/// The graphs of `snapshot`'s frontier and epics, read from `client`; a failure is kept
/// as the answer, not raised.
pub fn read(
    client: &Client,
    snapshot: &Snapshot,
    previous: Option<&GraphRead>,
) -> Answer<GraphRead> {
    Answer::of(read_with(
        |id| client.read(&format!("/tasks/{id}/graph"), &[("depth", DEPTH)]),
        &snapshot.tasks,
        &snapshot.ready,
        snapshot.taken_at,
        previous,
    ))
}

/// What the view shows after `read`: a failed one leaves the graphs of `kept`, with why,
/// rather than a graph with no edges, which would say there are none.
pub fn or_kept(read: Answer<GraphRead>, kept: Option<&GraphRead>) -> Answer<GraphRead> {
    match (read, kept) {
        (Answer::Failed(why), Some(kept)) => Answer::Answered(GraphRead {
            failure: Some(why),
            ..kept.clone()
        }),
        (read, _) => read,
    }
}

fn root_read(graph: Graph, revs: &BTreeMap<&TaskId, Revision>) -> RootRead {
    let named = graph
        .links
        .iter()
        .flat_map(|l| [&l.from, &l.to])
        .chain([&graph.root]);
    let revs = named
        .filter_map(|id| revs.get(id).map(|rev| (id.clone(), *rev)))
        .collect();
    RootRead {
        root: graph.root,
        revs,
        links: graph.links,
        truncated: graph.truncated,
    }
}

/// Whether every task `read` names is still at the revision it was read at.
fn unchanged(read: &RootRead, revs: &BTreeMap<&TaskId, Revision>) -> bool {
    read.links
        .iter()
        .flat_map(|l| [&l.from, &l.to])
        .chain([&read.root])
        .all(|id| read.revs.get(id).is_some_and(|at| revs.get(id) == Some(at)))
}

/// The edges known, as maps.
#[derive(Debug, Default)]
struct Edges<'a> {
    /// What each task blocks.
    blocks: BTreeMap<&'a TaskId, BTreeSet<&'a TaskId>>,
    /// What blocks each task.
    blockers: BTreeMap<&'a TaskId, BTreeSet<&'a TaskId>>,
    /// Each task's parent.
    parent: BTreeMap<&'a TaskId, &'a TaskId>,
}

impl<'a> Edges<'a> {
    /// The edges of the graphs read and of the poll's details, among tasks listed.
    fn of(snapshot: &'a Snapshot, tasks: &BTreeMap<&'a TaskId, &'a TaskView>) -> Self {
        let read = match &snapshot.graph {
            Some(Answer::Answered(read)) => read.roots.as_slice(),
            _ => &[],
        };
        let links = read
            .iter()
            .flat_map(|r| &r.links)
            .chain(snapshot.details.iter().flat_map(|d| &d.links));
        let mut out = Self::default();
        for link in links {
            let (Some((from, _)), Some((to, _))) = (
                tasks.get_key_value(&link.from),
                tasks.get_key_value(&link.to),
            ) else {
                continue;
            };
            match link.kind.known() {
                Some(LinkKind::Blocks) => {
                    out.blocks.entry(from).or_default().insert(to);
                    out.blockers.entry(to).or_default().insert(from);
                }
                Some(LinkKind::ParentOf) => {
                    out.parent.insert(to, from);
                }
                _ => {}
            }
        }
        out
    }

    /// The nearest epic above `id`.
    fn epic(
        &self,
        id: &'a TaskId,
        tasks: &BTreeMap<&'a TaskId, &'a TaskView>,
    ) -> Option<&'a TaskId> {
        let mut at = id;
        for _ in 0..32 {
            at = self.parent.get(at)?;
            if tasks.get(at).is_some_and(|t| is_epic(t)) {
                return Some(at);
            }
        }
        None
    }
}

/// A task drawn.
#[derive(Debug, Clone)]
pub struct Node<'a> {
    /// The task.
    pub task: &'a TaskView,
    /// Its display status.
    pub display: Display,
    /// How many open tasks it blocks, directly or through others: what closing it could
    /// free.
    pub unblocks: usize,
    /// Its column, 0 the leftmost.
    pub layer: usize,
    /// The tasks that block it, closed ones too.
    pub blockers: Vec<&'a TaskId>,
}

/// One band: an epic's tasks, or a project's that have no epic.
#[derive(Debug, Clone)]
pub struct Band<'a> {
    /// The epic, if it has one.
    pub epic: Option<&'a TaskView>,
    /// The project.
    pub project: ProjectKey,
    /// The tasks drawn, by layer then id.
    pub tasks: Vec<&'a TaskId>,
    /// The epic's tasks closed, and all of them, as far as its graph says.
    pub closed: Option<(usize, usize)>,
    /// Its open tasks waiting on another task and not drawn.
    pub waiting: usize,
    /// Its deferred tasks not drawn.
    pub deferred: usize,
    /// Its blocked tasks not drawn.
    pub blocked: usize,
}

impl Band<'_> {
    /// Its open tasks not drawn.
    pub const fn folded(&self) -> usize {
        self.waiting + self.deferred + self.blocked
    }
}

/// The graph worked out: what to draw, and what it says.
#[derive(Debug, Clone)]
pub struct Frontier<'a> {
    /// The tasks drawn.
    pub nodes: BTreeMap<&'a TaskId, Node<'a>>,
    /// The `blocks` edges among them.
    pub edges: Vec<(&'a TaskId, &'a TaskId)>,
    /// The bands with a task drawn, in project and epic order.
    pub bands: Vec<Band<'a>>,
    /// The bands with open work folded and none drawn.
    pub elsewhere: Vec<Band<'a>>,
    /// The longest chain of open tasks, the first blocker first; empty when nothing open
    /// blocks anything open.
    pub critical: Vec<&'a TaskId>,
    /// The open tasks that block the most open work, the most first.
    pub leverage: Vec<(&'a TaskView, Display, usize)>,
    /// The tasks there are, epics aside.
    pub total: usize,
    /// The closed tasks not drawn, per project.
    pub closed_folded: BTreeMap<ProjectKey, usize>,
    /// Every task but the epics: its display status, and whether it is drawn, for the
    /// minimap.
    pub all: Vec<(&'a TaskId, Display, bool)>,
    /// A graph was cut short, so a count of what a task holds up may be low.
    pub truncated: bool,
    /// Whether the graphs were read: without them, a task with no edge or no epic here
    /// may well have one.
    pub known: bool,
}

/// How many open tasks `id` blocks, directly or through other tasks.
fn downstream(edges: &Edges<'_>, open: &BTreeSet<&TaskId>, id: &TaskId) -> usize {
    let mut seen: BTreeSet<&TaskId> = BTreeSet::new();
    let mut queue = VecDeque::from([id]);
    while let Some(at) = queue.pop_front() {
        for next in edges.blocks.get(at).into_iter().flatten() {
            if open.contains(next) && seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    seen.remove(id);
    seen.len()
}

/// The tasks of `ids` with every blocker among them before them; any left in a cycle,
/// which the server refuses, last.
fn topological<'a>(ids: &BTreeSet<&'a TaskId>, edges: &Edges<'a>) -> Vec<&'a TaskId> {
    let among = |id: &TaskId, side: &BTreeMap<&'a TaskId, BTreeSet<&'a TaskId>>| {
        side.get(id)
            .into_iter()
            .flatten()
            .copied()
            .filter(|t| ids.contains(t))
            .collect::<Vec<_>>()
    };
    let mut left: BTreeMap<&TaskId, usize> = ids
        .iter()
        .map(|id| (*id, among(id, &edges.blockers).len()))
        .collect();
    let mut queue: VecDeque<&TaskId> = left
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(id, _)| *id)
        .collect();
    let mut out = Vec::with_capacity(ids.len());
    while let Some(id) = queue.pop_front() {
        out.push(id);
        for next in among(id, &edges.blocks) {
            if let Some(n) = left.get_mut(next) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    queue.push_back(next);
                }
            }
        }
    }
    let done: BTreeSet<&TaskId> = out.iter().copied().collect();
    out.extend(ids.iter().filter(|id| !done.contains(*id)));
    out
}

/// The longest chain of `open` tasks along `blocks` edges.
fn longest_chain<'a>(open: &BTreeSet<&'a TaskId>, edges: &Edges<'a>) -> Vec<&'a TaskId> {
    // Each task's longest chain ending at it: its length, and the task before it.
    let mut best: BTreeMap<&TaskId, (usize, Option<&TaskId>)> = BTreeMap::new();
    for id in topological(open, edges) {
        let before = edges
            .blockers
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|b| best.get(b).map(|(n, _)| (*n, *b)))
            // The longest; of equals, the lower id.
            .max_by(|(n, a), (m, b)| n.cmp(m).then(b.cmp(a)));
        let entry = before.map_or((1, None), |(n, b)| (n + 1, Some(b)));
        best.insert(id, entry);
    }
    let end = best
        .iter()
        .filter(|(_, (n, _))| *n > 1)
        .max_by(|(a, (n, _)), (b, (m, _))| n.cmp(m).then(b.cmp(a)))
        .map(|(id, _)| *id);
    let mut chain = Vec::new();
    let mut at = end;
    while let Some(id) = at {
        if chain.contains(&id) {
            break;
        }
        chain.push(id);
        at = best.get(id).and_then(|(_, b)| *b);
    }
    chain.reverse();
    chain
}

/// Each drawn task's column, 0 leftmost: past every drawn blocker's. Closed tasks take
/// the first column, or the one just before what they block; open ones start after it
/// when any closed task is drawn.
fn layers<'a>(
    ids: &BTreeSet<&'a TaskId>,
    edges: &Edges<'a>,
    closed: &BTreeSet<&'a TaskId>,
) -> BTreeMap<&'a TaskId, usize> {
    let order = topological(ids, edges);
    let base = usize::from(ids.iter().any(|id| closed.contains(id)));
    let mut layer: BTreeMap<&TaskId, usize> = BTreeMap::new();
    for id in &order {
        let mut at = if closed.contains(id) { 0 } else { base };
        for b in edges.blockers.get(id).into_iter().flatten() {
            if let Some(l) = layer.get(b) {
                at = at.max(l + 1);
            }
        }
        layer.insert(id, at);
    }
    for id in order.iter().rev().filter(|id| closed.contains(*id)) {
        let next = edges
            .blocks
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|t| layer.get(t))
            .min()
            .copied();
        if let Some(next) = next
            && let Some(l) = layer.get_mut(id)
        {
            *l = (*l).max(next.saturating_sub(1));
        }
    }
    layer
}

/// Works out the graph of `m`'s tasks: the frontier and what is within `hops` of it.
/// With `expand`, closed work within those hops is drawn however long ago it closed.
#[expect(
    clippy::too_many_lines,
    reason = "one walk over the tasks, in the order the picture is built"
)]
pub fn frontier<'a>(m: &Model<'a>, hops: u8, expand: bool) -> Frontier<'a> {
    let snapshot: &'a Snapshot = m.snapshot;
    let tasks: BTreeMap<&TaskId, &TaskView> = snapshot.tasks.iter().map(|t| (&t.id, t)).collect();
    let ready: BTreeSet<&TaskId> = snapshot.ready.iter().collect();
    let display: BTreeMap<&TaskId, Display> = tasks
        .iter()
        .map(|(id, t)| (*id, crate::model::display(t, &ready, m.now)))
        .collect();
    let edges = Edges::of(snapshot, &tasks);
    let open: BTreeSet<&TaskId> = display
        .iter()
        .filter(|(_, d)| **d != Display::Closed)
        .map(|(id, _)| *id)
        .collect();
    let folded_closed = |id: &TaskId| {
        !expand
            && tasks
                .get(id)
                .is_some_and(|t| m.now.duration_since(t.updated_at) > RECENTLY_CLOSED)
    };
    // An epic is a band, not a node, unless it is itself on the frontier.
    let drawable = |id: &TaskId| {
        let d = display.get(id).copied().unwrap_or(Display::Waiting);
        if d == Display::Closed {
            !folded_closed(id) && !tasks.get(id).is_some_and(|t| is_epic(t))
        } else {
            on_frontier(d) || !tasks.get(id).is_some_and(|t| is_epic(t))
        }
    };

    let mut drawn: BTreeSet<&TaskId> = display
        .iter()
        .filter(|(_, d)| on_frontier(**d))
        .map(|(id, _)| *id)
        .collect();
    let mut ring: Vec<&TaskId> = drawn.iter().copied().collect();
    for _ in 0..hops {
        let mut next = Vec::new();
        for id in ring {
            let near = edges
                .blocks
                .get(id)
                .into_iter()
                .chain(edges.blockers.get(id))
                .flatten();
            for t in near {
                if drawable(t) && drawn.insert(t) {
                    next.push(*t);
                }
            }
        }
        ring = next;
    }

    let closed: BTreeSet<&TaskId> = drawn
        .iter()
        .copied()
        .filter(|id| display.get(id) == Some(&Display::Closed))
        .collect();
    let layer = layers(&drawn, &edges, &closed);
    let nodes: BTreeMap<&TaskId, Node<'_>> = drawn
        .iter()
        .filter_map(|id| {
            let task = tasks.get(id)?;
            let d = *display.get(id)?;
            let unblocks = if d == Display::Closed {
                0
            } else {
                downstream(&edges, &open, id)
            };
            let node = Node {
                task,
                display: d,
                unblocks,
                layer: layer.get(id).copied().unwrap_or(0),
                blockers: edges
                    .blockers
                    .get(id)
                    .into_iter()
                    .flatten()
                    .copied()
                    .collect(),
            };
            Some((*id, node))
        })
        .collect();
    let drawn_edges = nodes
        .keys()
        .flat_map(|from| {
            edges
                .blocks
                .get(*from)
                .into_iter()
                .flatten()
                .filter(|to| nodes.contains_key(*to))
                .map(|to| (*from, *to))
        })
        .collect();

    // The bands, keyed so that they keep their order: by project, epics first by number.
    let mut bands: BTreeMap<(ProjectKey, bool, Option<&TaskId>), Band<'_>> = BTreeMap::new();
    let mut closed_folded: BTreeMap<ProjectKey, usize> = BTreeMap::new();
    let mut all = Vec::new();
    for (id, task) in &tasks {
        let is_drawn = nodes.contains_key(id);
        if is_epic(task) && !is_drawn {
            continue;
        }
        let d = display.get(id).copied().unwrap_or(Display::Waiting);
        all.push((*id, d, is_drawn));
        let epic = if is_epic(task) {
            Some(*id)
        } else {
            edges.epic(id, &tasks)
        };
        let project = epic.map_or(&id.project, |e| &e.project).clone();
        let band = bands
            .entry((project.clone(), epic.is_none(), epic))
            .or_insert_with(|| Band {
                epic: epic.and_then(|e| tasks.get(e).copied()),
                project,
                tasks: Vec::new(),
                closed: None,
                waiting: 0,
                deferred: 0,
                blocked: 0,
            });
        if !is_epic(task) && epic.is_some() {
            let (done, of) = band.closed.get_or_insert((0, 0));
            *done += usize::from(d == Display::Closed);
            *of += 1;
        }
        if is_drawn {
            band.tasks.push(id);
        } else {
            match d {
                Display::Closed => *closed_folded.entry(id.project.clone()).or_default() += 1,
                Display::Deferred => band.deferred += 1,
                Display::Blocked => band.blocked += 1,
                _ => band.waiting += 1,
            }
        }
    }
    for band in bands.values_mut() {
        band.tasks
            .sort_by_key(|id| (nodes.get(id).map_or(0, |n| n.layer), *id));
    }
    let (bands, rest): (Vec<_>, Vec<_>) = bands.into_values().partition(|b| !b.tasks.is_empty());
    let elsewhere = rest.into_iter().filter(|b| b.folded() > 0).collect();

    let mut leverage: Vec<(&TaskView, Display, usize)> = edges
        .blocks
        .keys()
        .filter(|id| open.contains(*id))
        .filter_map(|id| {
            let n = downstream(&edges, &open, id);
            Some((*tasks.get(id)?, *display.get(id)?, n)).filter(|_| n > 0)
        })
        .collect();
    leverage.sort_by(|(a, _, n), (b, _, m)| m.cmp(n).then(a.id.cmp(&b.id)));
    let truncated = matches!(
        &snapshot.graph,
        Some(Answer::Answered(read)) if read.roots.iter().any(|r| r.truncated)
    );
    let total = tasks.values().filter(|t| !is_epic(t)).count();
    let known = matches!(snapshot.graph, Some(Answer::Answered(_)));
    Frontier {
        critical: longest_chain(&open, &edges),
        nodes,
        edges: drawn_edges,
        bands,
        elsewhere,
        leverage,
        total,
        closed_folded,
        all,
        truncated,
        known,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use jiff::Timestamp;
    use jiff::tz::TimeZone;
    use muster::client::ClientError;
    use muster_api::{Graph, Problem, TaskView};
    use muster_core::{ExitCode, TaskId};
    use serde_json::json;

    use super::{GraphRead, frontier, or_kept, read_with};
    use crate::model::Model;
    use crate::snapshot::{Answer, Snapshot};

    const NOW: &str = "2026-12-08T17:42:08Z";

    fn id(s: &str) -> TaskId {
        s.parse().expect("an id")
    }

    fn task(tid: &str, status: &str, kind: &str) -> TaskView {
        serde_json::from_value(json!({
            "schema": "muster.task/1", "id": tid, "title": tid, "body": "", "kind": kind,
            "priority": 2, "status": status, "labels": [], "acceptance": [], "files": [],
            "claim_epoch": 0, "rev": 1, "created_at": NOW, "updated_at": NOW,
        }))
        .expect("a task")
    }

    fn graph(root: &str, links: &[(&str, &str, &str)]) -> Graph {
        let links: Vec<_> = links
            .iter()
            .map(|(kind, from, to)| json!({"kind": kind, "from": from, "to": to}))
            .collect();
        serde_json::from_value(json!({"root": root, "tasks": [], "links": links})).expect("a graph")
    }

    const LINKS: &[(&str, &str, &str)] = &[
        ("blocks", "mus-1", "mus-2"),
        ("blocks", "mus-2", "mus-3"),
        ("blocks", "mus-3", "mus-4"),
        ("blocks", "mus-4", "mus-5"),
        ("parent_of", "mus-9", "mus-1"),
        ("parent_of", "mus-9", "mus-5"),
    ];

    /// An epic with a ready task and a chain of four waiting behind it.
    fn tasks() -> Vec<TaskView> {
        let mut out: Vec<TaskView> = (1..=5)
            .map(|n| task(&format!("mus-{n}"), "open", "task"))
            .collect();
        out.push(task("mus-9", "open", "epic"));
        out
    }

    fn read(tasks: &[TaskView], previous: Option<&GraphRead>) -> (GraphRead, Vec<TaskId>) {
        let now: Timestamp = NOW.parse().expect("a time");
        let mut asked = Vec::new();
        let read = read_with(
            |root| {
                asked.push(root.clone());
                Ok(graph(&root.to_string(), LINKS))
            },
            tasks,
            &[id("mus-1")],
            now,
            previous,
        )
        .expect("read");
        (read, asked)
    }

    #[test]
    fn the_frontier_is_drawn_two_hops_deep_and_the_rest_counted() {
        let mut s = Snapshot::empty(NOW.parse().expect("a time"));
        s.tasks = tasks();
        s.ready = vec![id("mus-1")];
        s.graph = Some(Answer::Answered(read(&s.tasks, None).0));
        let m = Model::new(&s, s.taken_at, TimeZone::UTC);
        let f = frontier(&m, 2, false);
        let drawn: Vec<String> = f.nodes.keys().map(ToString::to_string).collect();
        assert_eq!(drawn, ["mus-1", "mus-2", "mus-3"]);
        let layers: Vec<usize> = f.nodes.values().map(|n| n.layer).collect();
        assert_eq!(layers, [0, 1, 2]);
        assert_eq!(f.total, 5);
        assert_eq!(f.nodes[&id("mus-1")].unblocks, 4);
        let critical: Vec<String> = f.critical.iter().map(ToString::to_string).collect();
        assert_eq!(critical, ["mus-1", "mus-2", "mus-3", "mus-4", "mus-5"]);
        // mus-1 is under the epic; the others drawn have none, and mus-5 is folded.
        let epic = f.bands.iter().find(|b| b.epic.is_some()).expect("the epic");
        assert_eq!((epic.closed, epic.waiting), (Some((0, 2)), 1));
        // One hop fewer folds one more.
        assert_eq!(frontier(&m, 1, false).nodes.len(), 2);
    }

    #[test]
    fn a_graph_is_read_again_only_when_one_of_its_tasks_changed() {
        let mut all = tasks();
        let (first, asked) = read(&all, None);
        // The open epic first, then the ready task.
        assert_eq!(asked, [id("mus-9"), id("mus-1")]);
        let (second, asked) = read(&all, Some(&first));
        assert_eq!(asked, []);
        assert_eq!(second.roots, first.roots);
        // A link moves its ends' revisions.
        let moved = task("mus-4", "open", "task");
        all[3] = serde_json::from_value(
            serde_json::to_value(moved)
                .map(|mut v| {
                    v["rev"] = json!(2);
                    v
                })
                .expect("JSON"),
        )
        .expect("a task");
        let (_, asked) = read(&all, Some(&second));
        assert_eq!(asked, [id("mus-9"), id("mus-1")]);
    }

    #[test]
    fn a_failed_read_keeps_the_graphs_read_before_and_says_so() {
        let (first, _) = read(&tasks(), None);
        let failed = || Answer::Failed("no answer".to_owned());
        let Answer::Answered(kept) = or_kept(failed(), Some(&first)) else {
            panic!("the graphs read before stay");
        };
        assert_eq!(kept.roots, first.roots);
        assert_eq!(kept.failure.as_deref(), Some("no answer"));
        assert_eq!(or_kept(failed(), None), failed());
    }

    #[test]
    fn a_busy_server_keeps_what_was_read_and_is_asked_no_more() {
        let all = tasks();
        let (first, _) = read(&all, None);
        let now: Timestamp = NOW.parse().expect("a time");
        let busy = || ClientError::Server(Problem::new(ExitCode::Busy, "busy").expect("a problem"));
        let mut asked = 0;
        // Nothing held: the busy answer is the error.
        assert!(read_with(|_| Err(busy()), &all, &[id("mus-1")], now, None).is_err());
        // The epic's graph held, the ready task's not: one asked, the other counted.
        let mut half = first.clone();
        half.roots.truncate(1);
        half.roots[0].revs.clear();
        let kept = read_with(
            |_| {
                asked += 1;
                Err(busy())
            },
            &all,
            &[id("mus-1")],
            now,
            Some(&half),
        )
        .expect("what was held");
        assert_eq!((asked, kept.roots.len(), kept.not_read), (1, 1, 1));
        let roots: BTreeSet<_> = kept.roots.iter().map(|r| r.root.clone()).collect();
        assert_eq!(roots, BTreeSet::from([id("mus-9")]));
    }
}
