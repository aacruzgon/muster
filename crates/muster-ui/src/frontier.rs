//! What the dependency graph draws (wireframe 04): the **frontier** (claimed, ready and on
//! you, and what waits at a gate of its procedure's run) with what lies a few `blocks` hops
//! from it, each task under its epic, closed work folded into its epic's band and deep waiting
//! work into counts, what each blocker holds up, and the longest chain of open work.
//!
//! The edges are read with one `GET /v1/projects/{key}/graph` for each project with open work
//! ([`read`]), only while the graph is open, and a project's is read again only when a task of
//! it, or of a project it is linked with, has changed. A server older than that route is asked
//! for `GET /v1/tasks/{id}/graph` instead, for each open task that isn't waiting on another,
//! where every open chain starts, and for each epic, a task's again only when one of the tasks
//! in it has changed. What wasn't read is counted ([`Frontier::unread`]), and with no graph
//! read nothing is worked out from links at all. GET requests only, through the CLI's client.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use muster::client::{Client, ClientError};
use muster_api::{
    GRAPH_MAX_TASKS, Graph, LinkView, ProcedureList, ProcedureView, ProjectGraph, TaskView,
};
use muster_core::{DisplayStatus, LinkKind, ProjectKey, Revision, Status, TaskId, TaskKind};
use serde::{Deserialize, Serialize};

use crate::model::{Display, Model};
use crate::roadmaps;
use crate::runs::{self, At};
use crate::snapshot::{Answer, Snapshot, no_route};

/// How far each task's graph is walked: to its end. The server keeps a graph to
/// [`GRAPH_MAX_TASKS`] tasks and each hop adds one, so only that limit cuts a chain, and
/// then the answer says it is `truncated`; a depth that cut one would not be told.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the server's limit is a few hundred"
)]
pub const DEPTH: u32 = GRAPH_MAX_TASKS as u32;

/// How far a closed epic's graph is walked: it is read only for its own tasks, its subtasks
/// and theirs, and the whole walk would follow `blocks` through every phase before and
/// after it. One whose subtasks go this deep isn't counted.
pub const EPIC_DEPTH: u32 = 4;

/// The most graphs read: one request each, the first time, so a big ready queue doesn't
/// stall the view. The rest are counted.
pub const GRAPH_ROOTS: usize = 100;

/// The most a pass spends on reads of projects' graphs that fail before it starts no other
/// ([`Turns`]). One that runs out of the store's 2 s takes a little over that, so the third
/// ends it, and the 6 s are less than the 10 s between the view's polls. It doesn't cut a read
/// short: the last runs to its end, and one answered busy is sent up to three times, each
/// with 5 s of its own and a second between.
pub const FAILED_READS: Duration = Duration::from_secs(6);

/// How one pass after another over the projects' graphs ([`read_projects_with`]) shares out
/// the time that failed reads take, so that every project gets its turn: a pass starts no
/// read once its failed ones have taken [`FAILED_READS`], and the next begins with the
/// first project it didn't ask for and goes round. Reads that succeed cost none of it.
#[derive(Debug)]
pub struct Turns<C> {
    /// The time, read around each request.
    clock: C,
    budget: Duration,
    /// The first project the last pass didn't ask for.
    next: Option<ProjectKey>,
}

impl<C: FnMut() -> Instant> Turns<C> {
    /// Passes that time their reads by `clock`.
    pub const fn new(clock: C) -> Self {
        Self {
            clock,
            budget: FAILED_READS,
            next: None,
        }
    }

    /// Passes with no budget: each asks for every project.
    const fn unbudgeted(clock: C) -> Self {
        Self {
            clock,
            budget: Duration::MAX,
            next: None,
        }
    }
}

impl Turns<fn() -> Instant> {
    /// For a single pass: with no next one to ask what it leaves, it asks for every project.
    #[must_use]
    pub fn once() -> Self {
        Self::unbudgeted(Instant::now)
    }
}

/// How recently closed work must have changed to be drawn beside the frontier, rather
/// than folded into its epic's band.
pub const RECENTLY_CLOSED: SignedDuration = SignedDuration::from_hours(6);

/// How many `blocks` hops from the frontier are drawn, unless the reader asks.
pub const HOPS: u8 = 2;

/// The most hops the reader can ask for.
pub const MOST_HOPS: u8 = 6;

/// The edges read for the graph: each project's, or from an older server each task's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphRead {
    /// When.
    pub at: Timestamp,
    /// Each project's graph read, `GET /v1/projects/{key}/graph`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<ProjectRead>,
    /// Each task's graph read, `GET /v1/tasks/{id}/graph`: only from a server that has no
    /// project's.
    pub roots: Vec<RootRead>,
    /// How many open tasks' links are not here: past [`GRAPH_ROOTS`], a read failed, the
    /// server left the task out of its project's graph, or, of the tasks' graphs, the
    /// task waits on what no graph here says. One that another's graph here follows, its
    /// epic's say, isn't counted.
    #[serde(default)]
    pub not_read: usize,
    /// Why the last attempt failed, when it did: some of these are then as old as
    /// [`GraphRead::at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The latest version of each procedure of each project, `GET
    /// /v1/projects/{key}/procedures`: the steps that the by-step view draws while no task
    /// follows a live run. None until they are read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defined: Option<Vec<ProcedureView>>,
    /// Why the last read of the procedures failed, a line for each project whose read did: its
    /// are then as last read, or missing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defined_failures: Vec<String>,
}

/// One project's graph, and the revisions of the project's tasks when it was read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRead {
    /// The project.
    pub project: ProjectKey,
    /// When.
    pub at: Timestamp,
    /// How many hops from the open work it was asked for.
    pub hops: u8,
    /// Each of the project's tasks' revisions, closed ones too: a link added or removed moves
    /// both ends', and a task closed or created under an epic moves its own.
    pub revs: BTreeMap<TaskId, Revision>,
    /// The other projects with a task in it.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub others: BTreeSet<ProjectKey>,
    /// Its `blocks` and `parent_of` edges.
    pub links: Vec<LinkView>,
    /// Of each epic in it, how many of its tasks are closed, and how many it has; none for
    /// one that the server didn't count: too many, or no time.
    pub epics: BTreeMap<TaskId, (u32, u32)>,
    /// The project's open tasks that the server left out to keep the answer small.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub left_out: BTreeSet<TaskId>,
    /// The server left open tasks, or edges between them, out. A chain elsewhere too long for
    /// it to count (`chains_truncated`) leaves none out, and no figure here is the server's
    /// count, so that isn't kept.
    #[serde(default)]
    pub truncated: bool,
    /// The server left closed tasks or their edges out, so some may not be drawn. No figure
    /// depends on it.
    #[serde(default)]
    pub closed_truncated: bool,
}

/// One task's graph, and the revisions of its tasks when it was read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootRead {
    /// The task.
    pub root: TaskId,
    /// Each of its tasks' revisions, a closed epic's own alone: a link added or removed
    /// moves both ends', so the graph stands while these do.
    pub revs: BTreeMap<TaskId, Revision>,
    /// Its `blocks` and `parent_of` edges; of a closed epic, those of its own tasks.
    pub links: Vec<LinkView>,
    /// The server left edges out to keep the answer small, or a closed epic's subtasks go
    /// past [`EPIC_DEPTH`].
    #[serde(default)]
    pub truncated: bool,
}

/// Whether a task is on the frontier by its status: claimed, ready or waiting on the human. One
/// whose run waits at a gate is on it too ([`Node::frontier`]).
const fn on_frontier(display: Display) -> bool {
    matches!(display, Display::Claimed | Display::Ready | Display::OnYou)
}

fn is_epic(task: &TaskView) -> bool {
    task.kind.known() == Some(&TaskKind::Epic)
}

fn is_closed(task: &TaskView) -> bool {
    task.status.known() == Some(&Status::Closed)
}

/// The tasks whose graphs the view needs, the first read first: those waiting on you, the
/// claimed, the open epics, the ready, then the deferred and the otherwise blocked, each by
/// priority; last the closed epics, for what is closed in their bands, the latest changed
/// first.
///
/// `ready` is [`Snapshot::unblocked`]: with it, an open task left out waits on another, and
/// following its open blockers up ends at one that is here, so between them these graphs hold
/// every open chain. A ready task the server's list had no room for is left out too, and
/// counted in [`GraphRead::not_read`].
pub fn roots<'a>(tasks: &'a [TaskView], ready: &[TaskId], now: Timestamp) -> Vec<&'a TaskView> {
    let ready: BTreeSet<&TaskId> = ready.iter().collect();
    let mut out: Vec<(u8, &TaskView)> = tasks
        .iter()
        .filter_map(|t| {
            let rank = match crate::model::display_alone(t, &ready, now) {
                Display::OnYou => 0,
                Display::Claimed => 1,
                Display::Closed if is_epic(t) => 5,
                Display::Closed => return None,
                _ if is_epic(t) => 2,
                Display::Ready => 3,
                Display::Deferred | Display::Blocked => 4,
                Display::Waiting => return None,
            };
            Some((rank, t))
        })
        .collect();
    out.sort_by(|(a, x), (b, y)| {
        let latest = if is_closed(x) && is_closed(y) {
            y.updated_at.cmp(&x.updated_at)
        } else {
            Ordering::Equal
        };
        a.cmp(b)
            .then(latest)
            .then(x.priority.cmp(&y.priority))
            .then(x.id.cmp(&y.id))
    });
    out.into_iter().map(|(_, t)| t).collect()
}

/// Reads the graph of each of [`roots`] with `get`, which is given the depth to ask for,
/// keeping those of `previous` whose tasks haven't changed. A read that fails keeps what
/// was read, in this pass and before, with why, and asks for no more.
///
/// # Errors
/// The first read that fails, when it leaves nothing at all.
pub fn read_with(
    mut get: impl FnMut(&TaskId, u32) -> Result<Graph, ClientError>,
    tasks: &[TaskView],
    ready: &[TaskId],
    now: Timestamp,
    previous: Option<&GraphRead>,
) -> Result<GraphRead, ClientError> {
    let revs: BTreeMap<&TaskId, Revision> = tasks.iter().map(|t| (&t.id, t.rev)).collect();
    let held: BTreeMap<&TaskId, &RootRead> = previous
        .map(|p| p.roots.iter().map(|r| (&r.root, r)).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut failed = None;
    for task in roots(tasks, ready, now).into_iter().take(GRAPH_ROOTS) {
        // Of the closed tasks only epics are read.
        let closed = is_closed(task);
        let kept = held.get(&task.id).copied();
        if let Some(kept) = kept.filter(|k| unchanged(k, &revs, closed)) {
            out.push(kept.clone());
            continue;
        }
        if failed.is_none() {
            match get(&task.id, if closed { EPIC_DEPTH } else { DEPTH }) {
                Ok(graph) => {
                    out.push(root_read(graph, &revs, closed));
                    continue;
                }
                Err(e) => failed = Some(e),
            }
        }
        out.extend(kept.cloned());
    }
    let not_read = unread(tasks, ready, now, &out);
    let (at, failure) = match failed {
        Some(e) if out.is_empty() => return Err(e),
        Some(e) => (previous.map_or(now, |p| p.at), Some(why(&e))),
        None => (now, None),
    };
    Ok(GraphRead {
        at,
        projects: Vec::new(),
        roots: out,
        not_read,
        failure,
        defined: None,
        defined_failures: Vec::new(),
    })
}

/// The projects with open work, in key order.
fn open_projects(tasks: &[TaskView]) -> BTreeSet<&ProjectKey> {
    let open = tasks.iter().filter(|t| !is_closed(t));
    open.map(|t| &t.id.project).collect()
}

/// Reads the graph of each project with open work with `get`, which is given the hops to ask
/// for, keeping those of `previous` that still stand: read at as many hops, with no task of
/// the project changed since, nor of a project either has a task of the other in its graph.
/// A project whose read the server refuses keeps what was read of it before, and the others are
/// read all the same; with no answer from the server, no more is asked for, nor once the failed
/// reads have taken the time `turns` gives them. The next pass then begins with the first project
/// left unasked. Why the first read failed is kept.
///
/// # Errors
/// The first read that fails, when it leaves nothing at all, or the one that says that the
/// server has no such route.
pub fn read_projects_with(
    mut get: impl FnMut(&ProjectKey, u8) -> Result<ProjectGraph, ClientError>,
    tasks: &[TaskView],
    now: Timestamp,
    hops: u8,
    previous: Option<&GraphRead>,
    turns: &mut Turns<impl FnMut() -> Instant>,
) -> Result<GraphRead, ClientError> {
    // The closed blockers of a task are named beside it, however few hops are drawn.
    let hops = hops.max(1);
    let held: BTreeMap<&ProjectKey, &ProjectRead> = previous
        .map(|p| p.projects.iter().map(|r| (&r.project, r)).collect())
        .unwrap_or_default();
    let mut revs: BTreeMap<&ProjectKey, BTreeMap<TaskId, Revision>> = BTreeMap::new();
    for t in tasks {
        let of = revs.entry(&t.id.project).or_default();
        of.insert(t.id.clone(), t.rev);
    }
    let changed: BTreeSet<&ProjectKey> = held
        .iter()
        .filter(|(key, read)| revs.get(*key) != Some(&read.revs))
        .map(|(key, _)| *key)
        .collect();
    let stands = |read: &ProjectRead| {
        read.hops >= hops
            && !changed.contains(&read.project)
            && !read.others.iter().any(|other| changed.contains(other))
            && !changed
                .iter()
                .any(|c| held[c].others.contains(&read.project))
    };
    let mut out = Vec::new();
    let mut failed = None;
    let mut answers = true;
    let mut spent = Duration::ZERO;
    let open: Vec<&ProjectKey> = open_projects(tasks).into_iter().take(GRAPH_ROOTS).collect();
    // From where the last pass stopped, and round to it.
    let next = turns.next.take();
    let from = next.map_or(0, |next| open.partition_point(|project| **project < next));
    let (before, after) = open.split_at(from);
    for &project in after.iter().chain(before) {
        let kept = held.get(project).copied();
        if let Some(kept) = kept.filter(|k| stands(k)) {
            out.push(kept.clone());
            continue;
        }
        if answers && spent < turns.budget {
            let began = (turns.clock)();
            match get(project, hops) {
                Ok(graph) => {
                    let revs = revs.get(project).cloned().unwrap_or_default();
                    out.push(project_read(graph, revs, tasks, now, hops));
                    continue;
                }
                Err(e) if no_route(&e) => return Err(e),
                Err(e) => {
                    let took = (turns.clock)().saturating_duration_since(began);
                    spent = spent.saturating_add(took);
                    answers = answered(&e);
                    failed.get_or_insert(e);
                }
            }
        } else {
            turns.next.get_or_insert_with(|| project.clone());
        }
        // Kept, but asked for again by the next pass: what moved may be a linked project's
        // task, which that pass finds read already.
        out.extend(kept.map(|k| ProjectRead {
            revs: BTreeMap::new(),
            ..k.clone()
        }));
    }
    // By key, wherever the pass began.
    out.sort_by(|a, b| a.project.cmp(&b.project));
    let not_read = unread_of_projects(tasks, &out);
    let (at, failure) = match failed {
        Some(e) if out.is_empty() => return Err(e),
        Some(e) => (previous.map_or(now, |p| p.at), Some(why(&e))),
        None => (now, None),
    };
    Ok(GraphRead {
        at,
        projects: out,
        roots: Vec::new(),
        not_read,
        failure,
        defined: None,
        defined_failures: Vec::new(),
    })
}

/// `graph` as it is kept, read when the project's tasks were at `revs`.
fn project_read(
    graph: ProjectGraph,
    revs: BTreeMap<TaskId, Revision>,
    tasks: &[TaskView],
    at: Timestamp,
    hops: u8,
) -> ProjectRead {
    let named: BTreeSet<&TaskId> = graph.tasks.iter().map(|t| &t.id).collect();
    // Only from a graph that was cut: a task missing from a whole one closed since the poll.
    let left_out = tasks
        .iter()
        .filter(|t| graph.truncated && t.id.project == graph.project && !is_closed(t))
        .filter(|t| !named.contains(&t.id))
        .map(|t| t.id.clone())
        .collect();
    let others = named
        .iter()
        .map(|id| &id.project)
        .filter(|project| **project != graph.project)
        .cloned()
        .collect();
    let epics = graph
        .tasks
        .iter()
        .filter_map(|t| t.subtasks.map(|s| (t.id.clone(), (s.closed, s.total))))
        .collect();
    ProjectRead {
        at,
        hops,
        revs,
        others,
        epics,
        left_out,
        truncated: graph.truncated,
        closed_truncated: graph.closed_truncated,
        links: graph.links,
        project: graph.project,
    }
}

/// How many open tasks' links the projects' graphs in `read` lack.
fn unread_of_projects(tasks: &[TaskView], read: &[ProjectRead]) -> usize {
    let read: BTreeMap<&ProjectKey, &ProjectRead> = read.iter().map(|r| (&r.project, r)).collect();
    tasks
        .iter()
        .filter(|t| !is_closed(t))
        .filter(|t| {
            read.get(&t.id.project)
                .is_none_or(|r| r.left_out.contains(&t.id))
        })
        .count()
}

/// Whether `e` is what became of an answer, so that the server may well answer another
/// request.
pub(crate) const fn answered(e: &ClientError) -> bool {
    matches!(
        e,
        ClientError::Server(_) | ClientError::Status(_) | ClientError::Response(_)
    )
}

/// A failed read in words.
pub(crate) fn why(e: &ClientError) -> String {
    match e {
        ClientError::Server(problem) => problem.detail().to_owned(),
        e => e.to_string(),
    }
}

/// The graphs of `snapshot`'s projects, `hops` from their open work, read from `client`; from
/// a server too old for those, the graphs of its frontier and epics. A failure is kept as the
/// answer, not raised.
pub fn read(
    client: &Client,
    snapshot: &Snapshot,
    hops: u8,
    previous: Option<&GraphRead>,
    procedures_of: &[ProjectKey],
    turns: &mut Turns<impl FnMut() -> Instant>,
) -> Answer<GraphRead> {
    let open: Vec<DisplayStatus> = DisplayStatus::ALL
        .into_iter()
        .filter(|status| *status != DisplayStatus::Closed)
        .collect();
    let read = read_either_with(
        |project, hops| client.project_graph(project, &open, Some(hops)),
        |id, depth| {
            client.read(
                &format!("/tasks/{id}/graph"),
                &[("depth", &depth.to_string())],
            )
        },
        snapshot,
        hops,
        previous,
        turns,
    );
    Answer::of(read.map(|read| {
        let (defined, defined_failures) = defined(client, procedures_of, previous);
        GraphRead {
            defined,
            defined_failures,
            ..read
        }
    }))
}

/// [`read`] once, as `muster-ui render` and `snapshot` do: with nothing read before, and no
/// next pass to ask what it would leave, every project is asked, however long the reads that
/// fail take by `clock`.
pub fn read_all(
    client: &Client,
    snapshot: &Snapshot,
    hops: u8,
    procedures_of: &[ProjectKey],
    clock: impl FnMut() -> Instant,
) -> Answer<GraphRead> {
    let turns = &mut Turns::unbudgeted(clock);
    read(client, snapshot, hops, None, procedures_of, turns)
}

/// The procedures of `projects`, one request a project, and a line for each that wasn't read.
/// As with the graphs, a project whose read the server refuses keeps what was read of it
/// before and the others are read all the same; with no answer, no more is asked for. With no
/// project to ask of, what `previous` has.
fn defined(
    client: &Client,
    projects: &[ProjectKey],
    previous: Option<&GraphRead>,
) -> (Option<Vec<ProcedureView>>, Vec<String>) {
    let kept = previous.and_then(|p| p.defined.as_ref());
    if projects.is_empty() {
        let failures = previous.map(|p| p.defined_failures.clone());
        return (kept.cloned(), failures.unwrap_or_default());
    }
    let mut out = Vec::new();
    let mut failures = Vec::new();
    let mut answers = true;
    for project in projects {
        if answers {
            let path = format!("/projects/{project}/procedures");
            match client.read::<ProcedureList>(&path, &[]) {
                Ok(list) => {
                    out.extend(list.procedures);
                    continue;
                }
                Err(e) if answered(&e) => {
                    failures.push(format!("{project}: procedures not read: {}", why(&e)));
                }
                Err(e) => {
                    answers = false;
                    failures.push(format!("procedures not read: {}", why(&e)));
                }
            }
        }
        let of = |p: &&ProcedureView| p.project == *project;
        out.extend(kept.into_iter().flatten().filter(of).cloned());
    }
    // Nothing read, now or before, isn't a list that is empty.
    let unread = !failures.is_empty() && kept.is_none() && out.is_empty();
    ((!unread).then_some(out), failures)
}

/// [`read_projects_with`] `project`, or from a server that has no such route [`read_with`]
/// `task`. While the tasks' graphs of `previous` all stand, the server isn't asked for a
/// project's again, so a still board costs an older server no request; the next change on it
/// finds out whether the server has been updated.
///
/// # Errors
/// As the one of the two whose answer it is.
pub fn read_either_with(
    project: impl FnMut(&ProjectKey, u8) -> Result<ProjectGraph, ClientError>,
    task: impl FnMut(&TaskId, u32) -> Result<Graph, ClientError>,
    snapshot: &Snapshot,
    hops: u8,
    previous: Option<&GraphRead>,
    turns: &mut Turns<impl FnMut() -> Instant>,
) -> Result<GraphRead, ClientError> {
    let (tasks, ready, now) = (&snapshot.tasks, &snapshot.unblocked(), snapshot.taken_at);
    if !previous.is_some_and(|p| all_stand(p, tasks, ready, now)) {
        match read_projects_with(project, tasks, now, hops, previous, turns) {
            Err(e) if no_route(&e) => {}
            read => return read,
        }
    }
    read_with(task, tasks, ready, now, previous)
}

/// Whether `previous` is of tasks' graphs, and has each that [`read_with`] would read, still
/// as it was.
fn all_stand(previous: &GraphRead, tasks: &[TaskView], ready: &[TaskId], now: Timestamp) -> bool {
    let revs: BTreeMap<&TaskId, Revision> = tasks.iter().map(|t| (&t.id, t.rev)).collect();
    let held: BTreeMap<&TaskId, &RootRead> = previous.roots.iter().map(|r| (&r.root, r)).collect();
    let mut wanted = roots(tasks, ready, now).into_iter().take(GRAPH_ROOTS);
    !held.is_empty()
        && wanted.all(|t| {
            held.get(&t.id)
                .is_some_and(|kept| unchanged(kept, &revs, is_closed(t)))
        })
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

/// `graph` as it is kept; of a `closed` epic's, only what its own tasks' revisions vouch
/// for, so that work elsewhere doesn't have it read again.
fn root_read(graph: Graph, revs: &BTreeMap<&TaskId, Revision>, closed: bool) -> RootRead {
    let Graph {
        root,
        mut links,
        mut truncated,
        ..
    } = graph;
    if closed {
        let own = own_tasks(&root, &links);
        truncated |= own.values().any(|depth| *depth >= EPIC_DEPTH);
        links = links
            .iter()
            .filter(|l| own.contains_key(&l.from) || own.contains_key(&l.to))
            .cloned()
            .collect();
    }
    let revs = vouching(&root, &links, closed)
        .into_iter()
        .filter_map(|id| revs.get(id).map(|rev| (id.clone(), *rev)))
        .collect();
    RootRead {
        root,
        revs,
        links,
        truncated,
    }
}

/// `root` and its subtasks and theirs along `links`, each with how far under it it is.
fn own_tasks<'a>(root: &'a TaskId, links: &'a [LinkView]) -> BTreeMap<&'a TaskId, u32> {
    let mut children: BTreeMap<&TaskId, Vec<&TaskId>> = BTreeMap::new();
    for link in links {
        if link.kind.known() == Some(&LinkKind::ParentOf) {
            children.entry(&link.from).or_default().push(&link.to);
        }
    }
    let mut out = BTreeMap::from([(root, 0)]);
    let mut queue = VecDeque::from([(root, 0)]);
    while let Some((at, depth)) = queue.pop_front() {
        for child in children.get(at).into_iter().flatten() {
            if !out.contains_key(child) {
                out.insert(child, depth + 1);
                queue.push_back((child, depth + 1));
            }
        }
    }
    out
}

/// The tasks whose revisions say that a graph's `links` still stand: all it names, or a
/// `closed` epic's own, which every link kept of it touches.
fn vouching<'a>(root: &'a TaskId, links: &'a [LinkView], closed: bool) -> BTreeSet<&'a TaskId> {
    if closed {
        return own_tasks(root, links).into_keys().collect();
    }
    links
        .iter()
        .flat_map(|l| [&l.from, &l.to])
        .chain([root])
        .collect()
}

/// Whether every task that vouches for `read` is still at the revision it was read at.
fn unchanged(read: &RootRead, revs: &BTreeMap<&TaskId, Revision>, closed: bool) -> bool {
    vouching(&read.root, &read.links, closed)
        .into_iter()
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
    /// The edges of the graphs read and of the poll's details, among tasks listed. With
    /// no graph read there are none: the details alone hold a few of them, and a chain or
    /// a count worked out from those would be wrong.
    fn of(snapshot: &'a Snapshot, tasks: &BTreeMap<&'a TaskId, &'a TaskView>) -> Self {
        let mut out = Self::default();
        let Some(Answer::Answered(read)) = &snapshot.graph else {
            return out;
        };
        let links = read
            .projects
            .iter()
            .flat_map(|r| &r.links)
            .chain(read.roots.iter().flat_map(|r| &r.links))
            .chain(snapshot.details.iter().flat_map(|d| &d.links));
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
    /// Whether it is on the frontier, which is never folded.
    pub frontier: bool,
    /// Where its procedure's run is, while it follows one.
    pub step: Option<At>,
    /// The task whose run awaits this one: it is drawn beside it.
    pub serves: Option<&'a TaskId>,
    /// How many open tasks it blocks, directly or through others: what closing it could
    /// free.
    pub unblocks: usize,
    /// Its column, 0 the leftmost.
    pub layer: usize,
    /// The tasks that block it, closed ones too, but for a waiting task: what it waits for,
    /// since the graphs read may leave out its closed ones.
    pub blockers: Vec<&'a TaskId>,
    /// Those of its blockers that the columns had no room to draw an edge from
    /// ([`Frontier::fit`]).
    pub undrawn: Vec<&'a TaskId>,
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
    /// The epic's tasks closed, and all of them; none when its own graph wasn't read
    /// whole, since no other names all its tasks.
    pub closed: Option<(usize, usize)>,
    /// Its open tasks waiting on another task and not drawn.
    pub waiting: usize,
    /// Those of them that may be ready instead ([`Frontier::unlisted`]).
    pub unlisted: usize,
    /// Its deferred tasks not drawn.
    pub deferred: usize,
    /// Its blocked tasks not drawn.
    pub blocked: usize,
    /// Its closed tasks within the hops that the columns had no room for.
    pub closed_cut: usize,
}

impl Band<'_> {
    /// Its open tasks not drawn.
    pub const fn folded(&self) -> usize {
        self.waiting + self.deferred + self.blocked
    }

    /// Counts its task `id`, which isn't drawn, by its status, and whether it is
    /// `unlisted`.
    fn fold(
        &mut self,
        id: &TaskId,
        display: Option<Display>,
        unlisted: bool,
        closed: &mut BTreeMap<ProjectKey, usize>,
    ) {
        self.unlisted += usize::from(unlisted);
        match display {
            Some(Display::Closed) => *closed.entry(id.project.clone()).or_default() += 1,
            Some(Display::Deferred) => self.deferred += 1,
            Some(Display::Blocked) => self.blocked += 1,
            _ => self.waiting += 1,
        }
    }
}

/// The graph worked out: what to draw, and what it says.
#[derive(Debug, Clone)]
pub struct Frontier<'a> {
    /// The tasks drawn.
    pub nodes: BTreeMap<&'a TaskId, Node<'a>>,
    /// The `blocks` edges among them.
    pub edges: Vec<(&'a TaskId, &'a TaskId)>,
    /// The bands with a task drawn, by project, then in plan order; the epics that no plan has
    /// follow, by number, and last the tasks with no epic.
    pub bands: Vec<Band<'a>>,
    /// The bands with open work folded and none drawn.
    pub elsewhere: Vec<Band<'a>>,
    /// The longest chain of open tasks, the first blocker first; empty when nothing open
    /// blocks anything open.
    pub critical: Vec<&'a TaskId>,
    /// The open tasks that block the most open work, the most first.
    pub leverage: Vec<(&'a TaskView, Display, usize)>,
    /// The tasks there are, but for the epics that are only bands: what is drawn, folded
    /// and closed add up to it.
    pub total: usize,
    /// The closed tasks not drawn, per project.
    pub closed_folded: BTreeMap<ProjectKey, usize>,
    /// Every task but the epics: its display status, and whether it is drawn, for the
    /// minimap.
    pub all: Vec<(&'a TaskId, Display, bool)>,
    /// An open task's graph was cut short, so a count of what a task holds up may be low. A
    /// closed epic's holds nothing up: its own band says that it isn't counted.
    pub truncated: bool,
    /// Whether the graphs were read: without them there is no edge, epic or count here.
    pub known: bool,
    /// How many open tasks' links were not read ([`GraphRead::not_read`]).
    pub unread: usize,
    /// How many open tasks there are, epics too, which [`Frontier::unread`] is out of.
    pub open: usize,
    /// The tasks shown as waiting that may be ready past the end of a cut list
    /// ([`Snapshot::ready_cut`]): nothing read says what they wait for. Some may wait on what
    /// wasn't read.
    pub unlisted: BTreeSet<&'a TaskId>,
    /// Whether every epic's graph was read, so that a task with no epic here has none.
    pub epics_known: bool,
    /// The projects with a roadmap, where a task with no epic is unplaced.
    pub planned: BTreeSet<&'a ProjectKey>,
    /// Every task's display status.
    pub display: BTreeMap<&'a TaskId, Display>,
}

impl Frontier<'_> {
    /// Whether some links are missing, so that a count is a least and a longer chain may
    /// exist.
    pub const fn partial(&self) -> bool {
        self.truncated || self.unread > 0
    }

    /// This in at most `columns` columns. The closed columns furthest from the open work
    /// go first, but for the last of them; then the open work furthest off, except that a
    /// task of the frontier past the last column is drawn in it. What goes is counted with
    /// what was folded already, by its status.
    #[must_use]
    pub fn fit(mut self, columns: usize) -> Self {
        let columns = columns.max(1);
        let needed = self.nodes.values().map(|n| n.layer + 1).max().unwrap_or(1);
        let open = self
            .nodes
            .values()
            .filter(|n| n.display != Display::Closed)
            .map(|n| n.layer)
            .min()
            .unwrap_or(0);
        let nearest = if columns == 1 {
            open
        } else {
            open.saturating_sub(1)
        };
        let first = needed.saturating_sub(columns).min(nearest);
        self.nodes.retain(|_, n| {
            let kept = n.layer >= first && (n.layer < first + columns || n.frontier);
            n.layer = n.layer.saturating_sub(first).min(columns - 1);
            kept
        });
        let nodes = &mut self.nodes;
        self.edges.retain(|(from, to)| {
            let before = nodes.get(from).map(|n| n.layer);
            let Some(after) = nodes.get_mut(to) else {
                return false;
            };
            let drawn = before.is_some_and(|b| b < after.layer);
            if !drawn {
                after.undrawn.push(from);
            }
            drawn
        });
        for band in &mut self.bands {
            let (kept, gone) = std::mem::take(&mut band.tasks)
                .into_iter()
                .partition(|id| self.nodes.contains_key(id));
            band.tasks = kept;
            let gone: Vec<&TaskId> = gone;
            for id in gone {
                let display = self.display.get(id).copied();
                if display == Some(Display::Closed) {
                    band.closed_cut += 1;
                }
                let unlisted = self.unlisted.contains(id);
                band.fold(id, display, unlisted, &mut self.closed_folded);
            }
        }
        for (id, _, drawn) in &mut self.all {
            *drawn = self.nodes.contains_key(id);
        }
        let (bands, rest): (Vec<_>, Vec<_>) =
            self.bands.into_iter().partition(|b| !b.tasks.is_empty());
        self.bands = bands;
        self.elsewhere
            .extend(rest.into_iter().filter(|b| b.folded() > 0));
        self
    }
}

/// How many open tasks each open task blocks, directly or through other tasks, for those
/// that block any.
fn downstream<'a>(edges: &Edges<'a>, open: &BTreeSet<&'a TaskId>) -> BTreeMap<&'a TaskId, usize> {
    // By index, since the view works this out for every task each time it draws.
    let ids: Vec<&TaskId> = open.iter().copied().collect();
    let index: BTreeMap<&TaskId, usize> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let among = |side: &BTreeMap<&TaskId, BTreeSet<&TaskId>>| -> Vec<Vec<usize>> {
        ids.iter()
            .map(|id| {
                let ends = side.get(id).into_iter().flatten();
                ends.filter_map(|t| index.get(t).copied()).collect()
            })
            .collect()
    };
    let (next, before) = (among(&edges.blocks), among(&edges.blockers));
    let mut seen_by = vec![usize::MAX; ids.len()];
    let mut walk = |from: usize| {
        let mut n = 0;
        let mut stack = vec![from];
        while let Some(at) = stack.pop() {
            for &to in &next[at] {
                if to != from && seen_by[to] != from {
                    seen_by[to] = from;
                    n += 1;
                    stack.push(to);
                }
            }
        }
        n
    };
    let mut counts: Vec<Option<usize>> = vec![None; ids.len()];
    // The last of each chain first: a task that blocks one other holds up what that one
    // does and itself, so only a fork is walked.
    let mut left: Vec<usize> = next.iter().map(Vec::len).collect();
    let mut queue: Vec<usize> = (0..ids.len()).filter(|i| left[*i] == 0).collect();
    while let Some(at) = queue.pop() {
        counts[at] = Some(match next[at][..] {
            [] => 0,
            [one] => counts[one].map_or_else(|| walk(at), |n| n + 1),
            _ => walk(at),
        });
        for &b in &before[at] {
            left[b] -= 1;
            if left[b] == 0 {
                queue.push(b);
            }
        }
    }
    // What is left leads into a cycle, which the server refuses.
    ids.iter()
        .enumerate()
        .map(|(i, id)| (*id, counts[i].unwrap_or_else(|| walk(i))))
        .filter(|(_, n)| *n > 0)
        .collect()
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

/// The longest chain of `open` tasks along `blocks` edges, to a task that `ends` holds of.
fn longest_chain<'a>(
    open: &BTreeSet<&'a TaskId>,
    edges: &Edges<'a>,
    ends: impl Fn(&TaskId) -> bool,
) -> Vec<&'a TaskId> {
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
        .filter(|(id, (n, _))| *n > 1 && ends(id))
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
pub fn frontier<'a>(m: &Model<'a>, hops: u8, expand: bool) -> Frontier<'a> {
    frontier_of(m, hops, expand, None)
}

/// What the bands are ordered by: the project, whether they have no epic, the epic's place in its
/// plan, and the epic.
type Place<'a> = (ProjectKey, bool, usize, Option<&'a TaskId>);

/// [`frontier`] of what is under the epic `focus` alone, when one is given: its frontier, and what
/// is within the hops of that wherever it is. The longest chain is then the one to its tasks, and
/// so to its gate.
#[expect(
    clippy::too_many_lines,
    reason = "one walk over the tasks, in the order the picture is built"
)]
pub fn frontier_of<'a>(
    m: &Model<'a>,
    hops: u8,
    expand: bool,
    focus: Option<&TaskId>,
) -> Frontier<'a> {
    let scope = focus.map(|top| roadmaps::within(m.snapshot, top));
    let in_scope = |id: &TaskId| scope.as_ref().is_none_or(|scope| scope.contains(id));
    let snapshot: &'a Snapshot = m.snapshot;
    let tasks: BTreeMap<&TaskId, &TaskView> = snapshot.tasks.iter().map(|t| (&t.id, t)).collect();
    let ready: BTreeSet<&TaskId> = snapshot.ready.iter().collect();
    let display: BTreeMap<&TaskId, Display> = tasks
        .iter()
        .map(|(id, t)| (*id, crate::model::display(snapshot, t, &ready, m.now)))
        .collect();
    let gated: BTreeSet<&TaskId> = tasks
        .iter()
        .filter(|(_, t)| !is_closed(t) && runs::gate(snapshot, t).is_some())
        .map(|(id, _)| *id)
        .collect();
    // The spawned tasks that a run awaits, each with the task it serves.
    let served: BTreeMap<&TaskId, &TaskId> = tasks
        .iter()
        .filter(|(_, t)| !is_closed(t))
        .filter_map(|(id, t)| Some((*id, runs::serves(t, |id| tasks.get(id).copied())?)))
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
            on_frontier(d) || gated.contains(id) || !tasks.get(id).is_some_and(|t| is_epic(t))
        }
    };

    let mut drawn: BTreeSet<&TaskId> = display
        .iter()
        .filter(|(id, d)| on_frontier(**d) || gated.contains(*id))
        .filter(|(id, _)| in_scope(id))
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
    let mut layer = layers(&drawn, &edges, &closed);
    // A task that serves a run, and that no link places, goes beside the one it serves.
    for (id, of) in &served {
        let linked = |side: &BTreeMap<&TaskId, BTreeSet<&TaskId>>| {
            let ends = side.get(id).into_iter().flatten();
            ends.into_iter().any(|t| drawn.contains(t))
        };
        if let Some(at) = layer.get(of).copied()
            && drawn.contains(id)
            && !linked(&edges.blocks)
            && !linked(&edges.blockers)
        {
            layer.insert(id, at);
        }
    }
    let held_up = downstream(&edges, &open);
    let nodes: BTreeMap<&TaskId, Node<'_>> = drawn
        .iter()
        .filter_map(|id| {
            let task = tasks.get(id)?;
            let d = *display.get(id)?;
            let node = Node {
                task,
                display: d,
                frontier: on_frontier(d) || gated.contains(id),
                step: runs::at(task),
                serves: served.get(id).copied().filter(|of| drawn.contains(of)),
                unblocks: held_up.get(id).copied().unwrap_or(0),
                layer: layer.get(id).copied().unwrap_or(0),
                blockers: edges
                    .blockers
                    .get(id)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|b| d != Display::Waiting || open.contains(b))
                    .collect(),
                undrawn: Vec::new(),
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

    let read = match &snapshot.graph {
        Some(Answer::Answered(read)) => Some(read),
        _ => None,
    };
    let roots_read = || read.into_iter().flat_map(|r| &r.roots);
    let unlisted = if read.is_some() && snapshot.ready_cut() {
        maybe_ready(&tasks, &display, &edges, &gated)
    } else {
        BTreeSet::new()
    };
    let projects_read = || read.into_iter().flat_map(|r| &r.projects);
    // Each epic's tasks as the server counted them. One that two projects' graphs have is
    // counted by the latest.
    let mut by_age: Vec<&ProjectRead> = projects_read().collect();
    by_age.sort_by_key(|r| r.at);
    let epic_counts: BTreeMap<&TaskId, (usize, usize)> = by_age
        .into_iter()
        .flat_map(|r| &r.epics)
        .map(|(id, (closed, total))| (id, (*closed as usize, *total as usize)))
        .collect();
    // The epics whose tasks are all known.
    let counted: BTreeSet<&TaskId> = roots_read()
        .filter(|r| !r.truncated)
        .map(|r| &r.root)
        .collect();

    // The bands, keyed so that they keep their order: by project, its plan's epics first, in its
    // order, then the others by number.
    let order = roadmaps::order(snapshot);
    let mut bands: BTreeMap<Place<'_>, Band<'_>> = BTreeMap::new();
    let mut closed_folded: BTreeMap<ProjectKey, usize> = BTreeMap::new();
    let mut all = Vec::new();
    for (id, task) in &tasks {
        let is_drawn = nodes.contains_key(id);
        if !is_drawn && (is_epic(task) || !in_scope(id)) {
            continue;
        }
        let d = display.get(id).copied().unwrap_or(Display::Waiting);
        all.push((*id, d, is_drawn));
        let epic = if is_epic(task) {
            Some(*id)
        } else {
            // One that serves a run is under the epic of the task it serves.
            let home = served.get(id).copied().unwrap_or(id);
            edges.epic(home, &tasks)
        };
        let project = epic.map_or(&id.project, |e| &e.project).clone();
        let place = epic.and_then(|e| order.get(e).copied());
        let place = place.unwrap_or(usize::MAX);
        let band = bands
            .entry((project.clone(), epic.is_none(), place, epic))
            .or_insert_with(|| Band {
                epic: epic.and_then(|e| tasks.get(e).copied()),
                project,
                tasks: Vec::new(),
                closed: epic
                    .and_then(|e| epic_counts.get(e).copied())
                    .filter(|(_, total)| *total > 0),
                waiting: 0,
                unlisted: 0,
                deferred: 0,
                blocked: 0,
                closed_cut: 0,
            });
        if !is_epic(task) && epic.is_some_and(|e| counted.contains(e)) {
            let (done, of) = band.closed.get_or_insert((0, 0));
            *done += usize::from(d == Display::Closed);
            *of += 1;
        }
        if is_drawn {
            band.tasks.push(id);
        } else {
            band.fold(id, Some(d), unlisted.contains(id), &mut closed_folded);
        }
    }
    for band in bands.values_mut() {
        band.tasks
            .sort_by_key(|id| (nodes.get(id).map_or(0, |n| n.layer), *id));
    }
    let (bands, rest): (Vec<_>, Vec<_>) = bands.into_values().partition(|b| !b.tasks.is_empty());
    let elsewhere = rest.into_iter().filter(|b| b.folded() > 0).collect();

    let mut leverage: Vec<(&TaskView, Display, usize)> = held_up
        .iter()
        .filter(|(id, _)| in_scope(id))
        .filter_map(|(id, n)| Some((*tasks.get(id)?, *display.get(id)?, *n)))
        .collect();
    leverage.sort_by(|(a, _, n), (b, _, m)| m.cmp(n).then(a.id.cmp(&b.id)));
    Frontier {
        critical: longest_chain(&open, &edges, in_scope),
        nodes,
        edges: drawn_edges,
        bands,
        elsewhere,
        leverage,
        total: all.len(),
        closed_folded,
        all,
        truncated: roots_read().any(|r| r.truncated && open.contains(&r.root))
            || projects_read().any(|r| r.truncated),
        known: read.is_some(),
        unread: read.map_or(0, |r| unread_now(snapshot, r)),
        open: open.len(),
        unlisted,
        // A project's graph has the parents of all its tasks.
        epics_known: projects_read().next().is_some()
            || tasks
                .iter()
                .filter(|(_, t)| is_epic(t))
                .all(|(id, _)| counted.contains(id)),
        planned: roadmaps::planned(snapshot),
        display,
    }
}

/// The open tasks shown as waiting that no open blocker, their parent's deferral nor a gate of
/// their run (`gated`) keeps from being ready as far as `edges` say. An epic is never ready.
fn maybe_ready<'a>(
    tasks: &BTreeMap<&'a TaskId, &'a TaskView>,
    display: &BTreeMap<&'a TaskId, Display>,
    edges: &Edges<'a>,
    gated: &BTreeSet<&'a TaskId>,
) -> BTreeSet<&'a TaskId> {
    let is = |id: &TaskId, wanted: Display| display.get(id) == Some(&wanted);
    let waits = |id: &TaskId| {
        let mut blockers = edges.blockers.get(id).into_iter().flatten();
        blockers.any(|b| !is(b, Display::Closed))
            || gated.contains(id)
            || edges
                .parent
                .get(id)
                .is_some_and(|p| is(p, Display::Deferred))
    };
    tasks
        .iter()
        .filter(|(id, t)| is(id, Display::Waiting) && !is_epic(t) && !waits(id))
        .filter(|(_, t)| t.status.known() == Some(&Status::Open))
        .map(|(id, _)| *id)
        .collect()
}

/// The tasks at the end of `links` that lead down from `root`, itself among them: what it
/// blocks or is the parent of, and so on.
fn under<'a>(root: &'a TaskId, links: &'a [LinkView]) -> BTreeSet<&'a TaskId> {
    let mut down: BTreeMap<&TaskId, Vec<&TaskId>> = BTreeMap::new();
    for link in links {
        if let Some(LinkKind::Blocks | LinkKind::ParentOf) = link.kind.known() {
            down.entry(&link.from).or_default().push(&link.to);
        }
    }
    let mut out = BTreeSet::from([root]);
    let mut left = vec![root];
    while let Some(at) = left.pop() {
        let next = down.get(at).into_iter().flatten();
        left.extend(next.filter(|id| out.insert(**id)));
    }
    out
}

/// How many open tasks' links `read` lacks: those of [`roots`] with no graph in it, and
/// those shown as waiting when nothing in it says what for. Such a task is ready but past
/// the end of the server's list, or waits on one whose graph wasn't read; from here the two
/// look the same, and a chain through either may be missing.
///
/// Neither is counted when it is under the root of an open task's graph read whole, its
/// epic's say: that graph holds all that follows from it. A chain that comes to it from
/// elsewhere starts at a task that is counted, if its links weren't read.
fn unread(tasks: &[TaskView], ready: &[TaskId], now: Timestamp, read: &[RootRead]) -> usize {
    let held: BTreeSet<&TaskId> = read.iter().map(|r| &r.root).collect();
    let closed: BTreeSet<&TaskId> = tasks
        .iter()
        .filter(|t| is_closed(t))
        .map(|t| &t.id)
        .collect();
    let deferred: BTreeSet<&TaskId> = tasks
        .iter()
        .filter(|t| t.defer_until.is_some_and(|until| until > now))
        .map(|t| &t.id)
        .collect();
    // The tasks an open blocker, or a parent's deferral, keeps from being ready.
    let kept_back: BTreeSet<&TaskId> = read
        .iter()
        .flat_map(|r| &r.links)
        .filter(|l| match l.kind.known() {
            Some(LinkKind::Blocks) => !closed.contains(&l.from),
            Some(LinkKind::ParentOf) => deferred.contains(&l.from),
            _ => false,
        })
        .map(|l| &l.to)
        .collect();
    // A closed epic's graph is walked, and kept, only so far.
    let followed: BTreeSet<&TaskId> = read
        .iter()
        .filter(|r| !r.truncated && !closed.contains(&r.root))
        .flat_map(|r| under(&r.root, &r.links))
        .collect();
    let starts = roots(tasks, ready, now);
    let unread = starts
        .iter()
        .filter(|t| !is_closed(t) && !held.contains(&t.id) && !followed.contains(&t.id))
        .count();
    let starts: BTreeSet<&TaskId> = starts.iter().map(|t| &t.id).collect();
    let unexplained = tasks
        .iter()
        .map(|t| &t.id)
        .filter(|id| !closed.contains(id) && !starts.contains(id))
        .filter(|id| !kept_back.contains(id) && !followed.contains(id))
        .count();
    unread + unexplained
}

/// [`unread`] as the reader counted it, or by the tasks now when it read those (a snapshot
/// file may hold fewer than it needs). A poll newer than the read has already asked for
/// the next.
fn unread_now(snapshot: &Snapshot, read: &GraphRead) -> usize {
    if snapshot.answered_at.is_some_and(|polled| polled > read.at) {
        return read.not_read;
    }
    let (tasks, ready) = (&snapshot.tasks, snapshot.unblocked());
    if !read.projects.is_empty() {
        return unread_of_projects(tasks, &read.projects).max(read.not_read);
    }
    unread(tasks, &ready, snapshot.taken_at, &read.roots).max(read.not_read)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use jiff::Timestamp;
    use jiff::tz::TimeZone;
    use muster::client::ClientError;
    use muster_api::{Graph, Problem, TaskView};
    use muster_core::{ExitCode, TaskId};
    use serde_json::json;

    use super::{Edges, GraphRead, downstream, frontier, or_kept, read_with, unread_now};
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
            |root, _| {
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

    /// From an older server: the graph of a task at a gate, which the server lists as neither
    /// ready nor claimed, is counted as not read when it wasn't.
    #[test]
    fn the_graph_of_a_task_at_a_gate_is_missed_when_it_was_not_read() {
        let world = include_str!("../tests/fixtures/procedures.json");
        let mut s: Snapshot = serde_json::from_str(world).expect("a snapshot");
        // The file was read in one go: no poll since the graphs.
        s.answered_at = Some(s.taken_at);
        let at_ci = id("mus-93");
        assert!(!s.ready.contains(&at_ci), "mus-93 waits at ci");
        // Its graph is cut: one read whole explains its root whichever list counts it.
        let alone = |root: &TaskId, _: u32| {
            let mut read = graph(&root.to_string(), &[]);
            read.truncated = *root == at_ci;
            Ok(read)
        };
        let all = read_with(alone, &s.tasks, &s.unblocked(), s.taken_at, None).expect("read");
        assert!(all.roots.iter().any(|r| r.root == at_ci), "{:?}", all.roots);
        let mut without = all.clone();
        without.roots.retain(|r| r.root != at_ci);
        assert_eq!(unread_now(&s, &without), unread_now(&s, &all) + 1);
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
        let mut moved = serde_json::to_value(&all[3]).expect("JSON");
        moved["rev"] = json!(2);
        all[3] = serde_json::from_value(moved).expect("a task");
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
        assert!(read_with(|_, _| Err(busy()), &all, &[id("mus-1")], now, None).is_err());
        // The epic's graph held, the ready task's not: one asked, and nothing missing, since
        // the epic's has all that follows from its task.
        let mut half = first.clone();
        half.roots.truncate(1);
        half.roots[0].revs.clear();
        let kept = read_with(
            |_, _| {
                asked += 1;
                Err(busy())
            },
            &all,
            &[id("mus-1")],
            now,
            Some(&half),
        )
        .expect("what was held");
        assert_eq!((asked, kept.roots.len(), kept.not_read), (1, 1, 0));
        assert_eq!(kept.failure.as_deref(), Some("busy"));
        let roots: BTreeSet<_> = kept.roots.iter().map(|r| r.root.clone()).collect();
        assert_eq!(roots, BTreeSet::from([id("mus-9")]));
    }

    /// Of a closed epic's graph, the links with one of its own tasks at either end are kept:
    /// what follows from one, or comes to it, is said nowhere else.
    #[test]
    fn a_closed_epics_graph_keeps_the_links_of_its_own_tasks() {
        let mut all: Vec<TaskView> = [1, 2, 3, 4]
            .map(|n| task(&format!("mus-{n}"), "open", "task"))
            .into();
        all.push(task("mus-5", "closed", "task"));
        all.push(task("mus-9", "closed", "epic"));
        let own = [
            ("parent_of", "mus-9", "mus-5"),
            ("blocks", "mus-1", "mus-5"),
            ("blocks", "mus-5", "mus-2"),
        ];
        let links = [&own[..], &[("blocks", "mus-3", "mus-4")]].concat();
        let read = read_with(
            |root, _| Ok(graph(&root.to_string(), &links)),
            &all,
            &[],
            NOW.parse().expect("a time"),
            None,
        )
        .expect("read");
        let kept: Vec<_> = read.roots[0]
            .links
            .iter()
            .map(|l| (l.from.to_string(), l.to.to_string()))
            .collect();
        let want = own.map(|(_, from, to)| (from.to_owned(), to.to_owned()));
        assert_eq!(kept, want);
    }

    /// Every count on small boards, cycles among them, against a walk of each task.
    #[test]
    fn what_each_task_holds_up_is_what_a_walk_from_it_finds() {
        let ids: Vec<TaskId> = (0..12).map(|n| id(&format!("mus-{}", n + 1))).collect();
        let mut state = 0x5eed_u64;
        let mut below = |n: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % n
        };
        for case in 0..2000 {
            let open: BTreeSet<&TaskId> = ids.iter().filter(|_| below(5) > 0).collect();
            let mut edges = Edges::default();
            for (i, from) in ids.iter().enumerate() {
                for (k, to) in ids.iter().enumerate() {
                    // Mostly forwards; one board in four has links back too.
                    let back = case % 4 == 0 && below(12) == 0;
                    if i != k && (k > i || back) && below(5) == 0 {
                        edges.blocks.entry(from).or_default().insert(to);
                        edges.blockers.entry(to).or_default().insert(from);
                    }
                }
            }
            let mut walked = BTreeMap::new();
            for from in &open {
                let mut seen = BTreeSet::new();
                let mut left = vec![*from];
                while let Some(at) = left.pop() {
                    let next = edges.blocks.get(at).into_iter().flatten();
                    left.extend(next.filter(|t| open.contains(*t) && seen.insert(**t)));
                }
                seen.remove(from);
                if !seen.is_empty() {
                    walked.insert(*from, seen.len());
                }
            }
            assert_eq!(downstream(&edges, &open), walked, "board {case}");
        }
    }
}
