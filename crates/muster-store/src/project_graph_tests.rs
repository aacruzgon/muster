//! The walk over a small board in memory: against a plain working-out of each rule on random
//! boards, and at limits small enough to reach.

use core::convert::Infallible;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use muster_core::{Status, Title};

use super::*;

/// Tasks and links in memory. `p-*` are the project's; `q-*` another's.
#[derive(Debug, Default)]
struct Board {
    tasks: BTreeMap<TaskId, (TaskKind, DisplayStatus)>,
    blocks: BTreeSet<(TaskId, TaskId)>,
    /// Each task's parent.
    parents: BTreeMap<TaskId, TaskId>,
    /// How many reads of links there is time for; no end of them for none.
    time_for: Option<usize>,
    /// How many levels of subtasks there is time to count; no end of them for none.
    levels_for: Option<usize>,
    levels: AtomicUsize,
    /// The reads of links made, and of how many tasks' in all.
    reads: AtomicUsize,
    looked_at: AtomicUsize,
    /// The tasks there is no time to work out the display status of.
    unjudged: BTreeSet<TaskId>,
}

fn id(text: &str) -> TaskId {
    text.parse().unwrap()
}

/// Later for a higher number.
fn changed(task: &TaskId) -> Timestamp {
    Timestamp::from_second(i64::from(task.number.get())).unwrap()
}

impl Board {
    fn task(&mut self, task: &str, display: DisplayStatus) -> &mut Self {
        self.tasks.insert(id(task), (TaskKind::Task, display));
        self
    }

    fn epic(&mut self, task: &str, display: DisplayStatus) -> &mut Self {
        self.tasks.insert(id(task), (TaskKind::Epic, display));
        self
    }

    fn blocks(&mut self, from: &str, to: &str) -> &mut Self {
        self.blocks.insert((id(from), id(to)));
        self
    }

    fn parent(&mut self, parent: &str, child: &str) -> &mut Self {
        self.parents.insert(id(child), id(parent));
        self
    }

    fn is_open(&self, task: &TaskId) -> bool {
        self.tasks[task].1 != DisplayStatus::Closed
    }

    fn row(&self, task: &TaskId) -> (DependencyTask, DisplayStatus) {
        let (kind, display) = self.tasks[task];
        let of = DependencyTask {
            id: task.clone(),
            title: Title::new("a task").unwrap(),
            kind,
            status: Status::Open,
            claimed_by: None,
            blocked_on: None,
        };
        (of, display)
    }

    fn unless_unjudged<'a>(&self, tasks: impl Iterator<Item = &'a TaskId>) -> JudgedTasks {
        let (cut, judged): (Vec<_>, Vec<_>) = tasks.partition(|t| self.unjudged.contains(*t));
        JudgedTasks {
            tasks: judged.into_iter().map(|t| self.row(t)).collect(),
            cut: !cut.is_empty(),
        }
    }

    /// The `blocks` links of `ids`, each with its other end.
    fn neighbours(&self, ids: &BTreeSet<TaskId>, direction: Direction) -> Vec<(Link, TaskId)> {
        self.reads.fetch_add(1, Relaxed);
        self.looked_at.fetch_add(ids.len(), Relaxed);
        let ends = self.blocks.iter().map(|(from, to)| match direction {
            Direction::Arriving => (to, from, (from, to)),
            Direction::Leaving => (from, to, (from, to)),
        });
        let mut found: Vec<_> = ends.filter(|(here, _, _)| ids.contains(here)).collect();
        found.sort();
        let found = found.into_iter().map(|(_, other, (from, to))| {
            let link = Link::new(LinkKind::Blocks, from.clone(), to.clone()).unwrap();
            (link, other.clone())
        });
        found.collect()
    }

    fn asked(&self, frontier: &[DisplayStatus], hops: u8, limits: Limits) -> ProjectGraph {
        let query = ProjectGraphQuery {
            project: "p".parse().unwrap(),
            frontier: frontier.iter().copied().collect(),
            hops,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        self.reads.store(0, Relaxed);
        self.looked_at.store(0, Relaxed);
        self.levels.store(0, Relaxed);
        let Ok(graph) = runtime.block_on(within(self, &query, limits));
        graph
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "a board in memory has nothing to await"
)]
impl ProjectGraphReads for Board {
    type Error = Infallible;

    async fn open_tasks(&self, limit: usize) -> Result<JudgedTasks, Infallible> {
        let open = self.tasks.keys().filter(|t| t.project.as_str() == "p");
        let open = open.filter(|t| self.is_open(t)).take(limit);
        Ok(self.unless_unjudged(open))
    }

    async fn link_counts(
        &self,
        ids: &BTreeSet<TaskId>,
    ) -> Result<BTreeMap<TaskId, LinkCounts>, Infallible> {
        assert!(ids.len() <= AT_ONCE, "{} tasks counted at once", ids.len());
        let mut counts = BTreeMap::<TaskId, LinkCounts>::new();
        for (from, to) in &self.blocks {
            if ids.contains(from) {
                counts.entry(from.clone()).or_default().leaving += 1;
            }
            if ids.contains(to) {
                counts.entry(to.clone()).or_default().arriving += 1;
            }
        }
        Ok(counts)
    }

    fn time_is_up(&self) -> bool {
        self.time_for.is_some_and(|n| self.reads.load(Relaxed) >= n)
    }

    fn counting_time_is_up(&self) -> bool {
        self.levels_for
            .is_some_and(|n| self.levels.load(Relaxed) >= n)
    }

    async fn open_neighbours(
        &self,
        ids: &BTreeSet<TaskId>,
        direction: Direction,
        limit: usize,
    ) -> Result<Vec<Link>, Infallible> {
        let mut found = self.neighbours(ids, direction);
        found.retain(|(_, other)| self.is_open(other));
        Ok(found.into_iter().map(|(l, _)| l).take(limit).collect())
    }

    async fn closed_neighbours(
        &self,
        ids: &BTreeSet<TaskId>,
        direction: Direction,
        limit: usize,
    ) -> Result<Vec<(Link, Timestamp)>, Infallible> {
        let mut found = self.neighbours(ids, direction);
        found.retain(|(_, other)| !self.is_open(other));
        let found = found.into_iter().map(|(l, other)| (l, changed(&other)));
        Ok(found.take(limit).collect())
    }

    async fn parents(&self, ids: &BTreeSet<TaskId>) -> Result<Vec<Link>, Infallible> {
        let found = self.parents.iter().filter(|(child, _)| ids.contains(child));
        Ok(found
            .map(|(c, p)| Link::new(LinkKind::ParentOf, p.clone(), c.clone()).unwrap())
            .collect())
    }

    async fn subtask_totals(
        &self,
        ids: &BTreeSet<TaskId>,
    ) -> Result<Vec<(TaskId, usize)>, Infallible> {
        self.levels.fetch_add(1, Relaxed);
        let mut totals = BTreeMap::new();
        for parent in self.parents.values().filter(|p| ids.contains(p)) {
            *totals.entry(parent.clone()).or_default() += 1;
        }
        Ok(totals.into_iter().collect())
    }

    async fn subtasks(&self, ids: &BTreeSet<TaskId>) -> Result<Vec<Subtask>, Infallible> {
        let found = self.parents.iter().filter(|(_, p)| ids.contains(p));
        Ok(found
            .map(|(child, parent)| Subtask {
                parent: parent.clone(),
                task: child.clone(),
                epic: self.tasks[child].0 == TaskKind::Epic,
                closed: !self.is_open(child),
            })
            .collect())
    }

    async fn tasks(&self, ids: &BTreeSet<TaskId>) -> Result<JudgedTasks, Infallible> {
        Ok(self.unless_unjudged(ids.iter()))
    }
}

const WHOLE: Limits = Limits {
    tasks: PROJECT_GRAPH_MAX_TASKS,
    links: PROJECT_GRAPH_MAX_LINKS,
};

fn ids(graph: &ProjectGraph) -> Vec<String> {
    graph.tasks.iter().map(|t| t.task.id.to_string()).collect()
}

fn of<'a>(graph: &'a ProjectGraph, task: &str) -> &'a ProjectGraphTask {
    graph.tasks.iter().find(|t| t.task.id == id(task)).unwrap()
}

use DisplayStatus::{Closed, Ready, Waiting};

/// What the answer must be, each rule worked out on its own from the whole board.
fn plainly(board: &Board, frontier: &[DisplayStatus], hops: u8) -> ProjectGraph {
    let mut nodes: BTreeSet<TaskId> = board
        .tasks
        .iter()
        .filter(|(t, (_, d))| t.project.as_str() == "p" && *d != Closed && frontier.contains(d))
        .map(|(t, _)| t.clone())
        .collect();
    for _ in 0..hops {
        let near = nodes.clone();
        for (from, to) in &board.blocks {
            if near.contains(from) || near.contains(to) {
                nodes.extend([from.clone(), to.clone()]);
            }
        }
    }
    for task in nodes.clone() {
        let mut at = &task;
        while let Some(parent) = board.parents.get(at) {
            nodes.insert(parent.clone());
            at = parent;
        }
    }
    let held_up = |task: &TaskId| {
        let mut seen = BTreeSet::new();
        let mut left = vec![task.clone()];
        while let Some(at) = left.pop() {
            for (_, to) in board.blocks.iter().filter(|(from, _)| *from == at) {
                if board.is_open(to) && seen.insert(to.clone()) {
                    left.push(to.clone());
                }
            }
        }
        seen.len()
    };
    let nearest_epic = |task: &TaskId| {
        let mut at = board.parents.get(task);
        while let Some(parent) = at.filter(|p| board.tasks[*p].0 != TaskKind::Epic) {
            at = board.parents.get(parent);
        }
        at.cloned()
    };
    let tasks = nodes
        .iter()
        .map(|t| {
            let (task, display) = board.row(t);
            let under: Vec<&TaskId> = board
                .tasks
                .iter()
                .filter(|(u, (kind, _))| {
                    *kind != TaskKind::Epic && nearest_epic(u).as_ref() == Some(t)
                })
                .map(|(u, _)| u)
                .collect();
            ProjectGraphTask {
                downstream_open: if display == Closed { 0 } else { held_up(t) },
                subtasks: (task.kind == TaskKind::Epic).then(|| SubtaskCounts {
                    closed: under.iter().filter(|u| !board.is_open(u)).count(),
                    total: under.len(),
                }),
                task,
                display,
            }
        })
        .collect();
    let blocks = board
        .blocks
        .iter()
        .filter(|(from, to)| nodes.contains(from) && nodes.contains(to))
        .map(|(from, to)| (LinkKind::Blocks, from, to));
    let parents: BTreeSet<(&TaskId, &TaskId)> = board
        .parents
        .iter()
        .filter(|(child, _)| nodes.contains(child))
        .map(|(child, parent)| (parent, child))
        .collect();
    let links = blocks
        .chain(parents.into_iter().map(|(p, c)| (LinkKind::ParentOf, p, c)))
        .map(|(kind, from, to)| Link::new(kind, from.clone(), to.clone()).unwrap())
        .collect();
    ProjectGraph {
        tasks,
        links,
        truncated: false,
        chains_truncated: false,
        closed_truncated: false,
    }
}

#[test]
fn it_is_what_each_rule_gives_on_its_own_on_random_boards() {
    let mut state = 0x5eed_u64;
    let mut below = move |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(state >> 33).unwrap() % n
    };
    let (mut held, mut counted, mut foreign) = (0, 0, 0);
    for case in 0..1500 {
        let names: Vec<String> = (1..=14)
            .map(|n| format!("{}-{n}", if below(4) == 0 { "q" } else { "p" }))
            .collect();
        let mut board = Board::default();
        for name in &names {
            let display = DisplayStatus::ALL[below(DisplayStatus::ALL.len())];
            if below(4) == 0 {
                board.epic(name, display);
            } else {
                board.task(name, display);
            }
        }
        for (i, name) in names.iter().enumerate() {
            for later in &names[i + 1..] {
                if below(6) == 0 {
                    board.blocks(name, later);
                }
            }
            if i > 0 && below(2) == 0 {
                board.parent(&names[below(i)], name);
            }
        }
        let frontier: &[DisplayStatus] = match below(3) {
            0 => &DisplayStatus::FRONTIER,
            1 => &DisplayStatus::ALL,
            _ => &[Ready],
        };
        let hops = u8::try_from(below(5)).unwrap();
        let graph = board.asked(frontier, hops, WHOLE);
        assert_eq!(
            graph,
            plainly(&board, frontier, hops),
            "board {case}: {board:?}"
        );
        held += graph.tasks.iter().filter(|t| t.downstream_open > 1).count();
        counted += graph
            .tasks
            .iter()
            .filter(|t| t.subtasks.is_some_and(|s| s.total > 1))
            .count();
        foreign += graph
            .tasks
            .iter()
            .filter(|t| t.task.id.project.as_str() == "q")
            .count();
    }
    assert!(
        held > 1000 && counted > 300 && foreign > 1000,
        "{held} {counted} {foreign}"
    );
}

#[test]
fn a_chain_out_of_the_project_and_back_is_counted_past_the_hops() {
    let mut board = Board::default();
    board.task("p-1", Ready).task("p-9", Waiting);
    board.blocks("p-1", "q-1").blocks("q-20", "p-9");
    for n in 1..=20 {
        board.task(&format!("q-{n}"), Waiting);
        if n > 1 {
            board.blocks(&format!("q-{}", n - 1), &format!("q-{n}"));
        }
    }
    let graph = board.asked(&[Ready], 1, WHOLE);
    assert_eq!(ids(&graph), ["p-1", "q-1"]);
    assert_eq!(of(&graph, "p-1").downstream_open, 21);
    assert!(!graph.truncated && !graph.chains_truncated);
}

#[test]
fn a_chain_too_long_to_follow_out_of_the_project_says_the_counts_are_low() {
    let mut board = Board::default();
    board.task("p-1", Ready).blocks("p-1", "q-1");
    for n in 1..=60 {
        board.task(&format!("q-{n}"), Waiting);
        board.blocks(&format!("q-{n}"), &format!("q-{}", n + 1));
    }
    board.task("q-61", Waiting);
    let graph = board.asked(&[Ready], 0, WHOLE);
    assert!(graph.chains_truncated && !graph.truncated);
    // The last task read leads to one more.
    assert_eq!(of(&graph, "p-1").downstream_open, ROUNDS + 1);
}

/// Reading the project's own open work is none of the reads a chain elsewhere may take.
#[test]
fn a_chain_elsewhere_of_as_many_tasks_as_are_followed_is_counted_whole() {
    let mut board = Board::default();
    board
        .task("p-1", Ready)
        .task("p-2", Waiting)
        .blocks("p-1", "p-2")
        .blocks("p-2", "q-1");
    for n in 1..=ROUNDS {
        board.task(&format!("q-{n}"), Waiting);
        if n > 1 {
            board.blocks(&format!("q-{}", n - 1), &format!("q-{n}"));
        }
    }
    let graph = board.asked(&[Ready], 0, WHOLE);
    assert_eq!(of(&graph, "p-1").downstream_open, ROUNDS + 1);
    assert!(!graph.truncated && !graph.chains_truncated);
}

#[test]
fn a_long_chain_in_the_project_is_counted_whole() {
    let mut board = Board::default();
    board.task("p-1", Ready);
    for n in 2..=200 {
        board.task(&format!("p-{n}"), Waiting);
        board.blocks(&format!("p-{}", n - 1), &format!("p-{n}"));
    }
    let whole = |board: &Board, hops, held| {
        let graph = board.asked(&DisplayStatus::FRONTIER, hops, WHOLE);
        assert_eq!(of(&graph, "p-1").downstream_open, held);
        assert!(!graph.truncated && !graph.chains_truncated);
    };
    whole(&board, 2, 199);
    whole(&board, 0, 199);
    // Links out of the project and back all along it make no chain through another one.
    for n in 1..=40 {
        board.task(&format!("q-{n}"), Waiting);
        board.blocks(&format!("p-{}", n * 4), &format!("q-{n}"));
        board.blocks(&format!("q-{n}"), &format!("p-{}", n * 4 + 1));
    }
    whole(&board, 2, 239);
}

/// Of a project with more open tasks than are listed, the rest is followed a link at a time;
/// what is cut there is the project's own.
#[test]
fn a_chain_cut_in_the_project_itself_is_not_said_to_be_elsewhere() {
    let mut board = Board::default();
    board.task("p-1", Ready);
    for n in 2..=100 {
        board.task(&format!("p-{n}"), Waiting);
        board.blocks(&format!("p-{}", n - 1), &format!("p-{n}"));
    }
    let limits = Limits {
        tasks: 40,
        links: 1000,
    };
    let graph = board.asked(&[Ready, Waiting], 0, limits);
    assert!(graph.truncated && !graph.chains_truncated);
}

/// `p-100` blocks the next, and so on for `long` tasks, beside 190 links between twenty others,
/// past the 50 that a read holds here.
fn chain_beside_many_links(long: usize) -> ProjectGraph {
    let mut board = Board::default();
    board.task("p-100", Ready);
    for n in 101..=100 + long {
        board.task(&format!("p-{n}"), Waiting);
        board.blocks(&format!("p-{}", n - 1), &format!("p-{n}"));
    }
    for from in 1..=20 {
        board.task(&format!("p-{from}"), Waiting);
        for to in from + 1..=20 {
            board.blocks(&format!("p-{from}"), &format!("p-{to}"));
        }
    }
    let limits = Limits {
        tasks: 200,
        links: 50,
    };
    board.asked(&[Ready], 2, limits)
}

/// The project's other links, past what one read holds, cost a count near the graph nothing.
#[test]
fn a_short_chain_is_counted_whole_beside_more_links_than_one_read_holds() {
    let graph = chain_beside_many_links(10);
    assert_eq!(of(&graph, "p-100").downstream_open, 10);
    assert!(!graph.truncated && !graph.chains_truncated);
}

#[test]
fn a_long_chain_beside_more_links_than_one_read_holds_is_said_to_be_cut() {
    let graph = chain_beside_many_links(100);
    assert!((ROUNDS..100).contains(&of(&graph, "p-100").downstream_open));
    assert!(graph.truncated && !graph.chains_truncated);
}

#[test]
fn more_links_elsewhere_than_one_read_holds_are_said_to_be_cut() {
    let mut board = Board::default();
    board
        .task("p-1", Ready)
        .task("q-1", Waiting)
        .blocks("p-1", "q-1");
    for n in 2..=7 {
        board.task(&format!("q-{n}"), Waiting);
        board.blocks("q-1", &format!("q-{n}"));
    }
    let limits = |links| Limits { tasks: 100, links };
    let graph = board.asked(&[Ready], 0, limits(5));
    assert!(graph.truncated && !graph.chains_truncated);
    let graph = board.asked(&[Ready], 0, limits(6));
    assert_eq!(of(&graph, "p-1").downstream_open, 7);
    assert!(!graph.truncated);
}

/// A task whose links the read of the project's work was cut among is read again when it is
/// needed: `p-3` here, two of whose three links came.
#[test]
fn a_task_whose_links_were_cut_short_is_read_again() {
    let mut board = Board::default();
    board.task("p-1", Ready).blocks("p-1", "p-2");
    for n in 2..=8 {
        board.task(&format!("p-{n}"), Waiting);
    }
    for (from, to) in [(2, 3), (2, 4), (2, 5), (3, 6), (3, 7), (3, 8)] {
        board.blocks(&format!("p-{from}"), &format!("p-{to}"));
    }
    let limits = Limits {
        tasks: 100,
        links: 5,
    };
    let graph = board.asked(&[Ready], 0, limits);
    assert_eq!(of(&graph, "p-1").downstream_open, 7);
    assert!(!graph.truncated && !graph.chains_truncated);
}

#[test]
fn chains_cut_in_the_project_and_elsewhere_at_once_are_both_said() {
    let mut board = Board::default();
    board.task("p-100", Ready);
    for n in 101..=200 {
        board.task(&format!("p-{n}"), Waiting);
        board.task(&format!("q-{n}"), Waiting);
        board.blocks(&format!("p-{}", n - 1), &format!("p-{n}"));
        let before = if n == 101 { "p" } else { "q" };
        board.blocks(&format!("{before}-{}", n - 1), &format!("q-{n}"));
    }
    // More links than one read holds, so the project's own chain is followed a link at a time.
    for from in 1..=20 {
        board.task(&format!("p-{from}"), Waiting);
        for to in from + 1..=20 {
            board.blocks(&format!("p-{from}"), &format!("p-{to}"));
        }
    }
    let limits = Limits {
        tasks: 300,
        links: 50,
    };
    let graph = board.asked(&[Ready], 0, limits);
    assert!(graph.truncated && graph.chains_truncated);
}

/// `layers` of ten tasks, each task blocking all of the next layer, the first of them ready.
fn layered(layers: usize) -> Board {
    let mut board = Board::default();
    let name = |layer: usize, n: usize| format!("p-{}", layer * 10 + n + 1);
    for layer in 0..layers {
        for n in 0..10 {
            board.task(&name(layer, n), if layer == 0 { Ready } else { Waiting });
            for m in 0..10 {
                if layer > 0 {
                    board.blocks(&name(layer - 1, m), &name(layer, n));
                }
            }
        }
    }
    board
}

/// However soon the time is up, there is an answer: the frontier whole, no count too high, and
/// what may be low is said.
#[test]
fn a_graph_out_of_time_is_cut_short_and_says_so() {
    let mut board = layered(6);
    board.task("q-1", Waiting).blocks("p-60", "q-1");
    board.task("p-99", Closed).blocks("p-99", "p-1");
    let whole = board.asked(&[Ready], 1, WHOLE);
    assert!(!whole.truncated && !whole.chains_truncated && !whole.closed_truncated);
    assert_eq!(of(&whole, "p-1").downstream_open, 51);
    let needed = board.reads.load(Relaxed);
    let mut cut = 0;
    for reads in 0..=needed {
        board.time_for = Some(reads);
        let graph = board.asked(&[Ready], 1, WHOLE);
        assert!(board.reads.load(Relaxed) <= reads);
        for n in 1..=10 {
            let held = of(&graph, &format!("p-{n}")).downstream_open;
            assert!(held <= 51, "{held}");
            assert!(held == 51 || graph.truncated || graph.chains_truncated);
        }
        if !graph.truncated && !graph.closed_truncated {
            assert_eq!((&ids(&graph), &graph.links), (&ids(&whole), &whole.links));
        }
        if graph != whole {
            cut += 1;
            assert!(graph.truncated || graph.closed_truncated || graph.chains_truncated);
        }
    }
    assert_eq!(cut, needed);
}

/// Time that runs out on another project's chain is no cut in this one's work.
#[test]
fn a_chain_elsewhere_there_is_no_time_to_follow_is_said_to_be_elsewhere() {
    let mut board = Board::default();
    board.task("p-1", Ready).blocks("p-1", "q-1");
    for n in 1..=9 {
        board.task(&format!("q-{n}"), Waiting);
        board.blocks(&format!("q-{n}"), &format!("q-{}", n + 1));
    }
    board.task("q-10", Waiting);
    // The task's own links take four, and the first of the chain's one more.
    board.time_for = Some(5);
    let graph = board.asked(&[Ready], 0, WHOLE);
    assert_eq!(of(&graph, "p-1").downstream_open, 2);
    assert!(graph.chains_truncated && !graph.truncated);
}

/// The same when it runs out among the tasks of one step, five of seven here.
#[test]
fn time_that_runs_out_part_way_through_a_step_elsewhere_is_no_cut_in_the_project() {
    let mut board = Board::default();
    board.task("p-1", Ready);
    for n in 1..=7 {
        board.task(&format!("q-{n}"), Waiting);
        board.task(&format!("q-{}", n + 10), Waiting);
        board.blocks("p-1", &format!("q-{n}"));
        board.blocks(&format!("q-{n}"), &format!("q-{}", n + 10));
    }
    board.time_for = Some(5);
    let graph = board.asked(&[Ready], 0, WHOLE);
    assert_eq!(of(&graph, "p-1").downstream_open, 12);
    assert!(graph.chains_truncated && !graph.truncated);
}

/// Once a graph has as many links as it holds, no more tasks' are read, those to closed tasks
/// among them.
#[test]
fn no_more_links_are_read_than_a_graph_holds_needs() {
    let board = layered(20);
    let limits = Limits {
        tasks: 1000,
        links: 100,
    };
    let graph = board.asked(&[Ready, Waiting], 0, limits);
    assert_eq!((graph.tasks.len(), graph.links.len()), (200, 100));
    assert!(graph.truncated && graph.closed_truncated);
    // Ten tasks' links are a hundred. The first ten have none that arrive.
    assert_eq!(board.looked_at.load(Relaxed), 25 + 15);
}

#[test]
fn what_is_held_up_past_the_graph_is_followed_for_as_many_tasks_as_it_may_hold() {
    let mut board = Board::default();
    board.task("p-1", Ready);
    let limits = Limits {
        tasks: 3,
        links: 100,
    };
    for n in 1..=3 {
        board.task(&format!("q-{n}"), Waiting);
        board.blocks("p-1", &format!("q-{n}"));
    }
    let graph = board.asked(&[Ready], 0, limits);
    assert_eq!(of(&graph, "p-1").downstream_open, 3);
    assert!(!graph.truncated);
    board.task("q-4", Waiting).blocks("p-1", "q-4");
    let graph = board.asked(&[Ready], 0, limits);
    assert_eq!(of(&graph, "p-1").downstream_open, 3);
    assert!(graph.truncated && !graph.chains_truncated);
}

#[test]
fn links_past_the_limit_of_one_read_are_said_to_be_missing() {
    let mut board = Board::default();
    board.task("p-1", Ready);
    for n in 2..8 {
        board
            .task(&format!("q-{n}"), Waiting)
            .blocks("p-1", &format!("q-{n}"));
        board
            .task(&format!("q-{}", n + 10), Closed)
            .blocks(&format!("q-{}", n + 10), "p-1");
    }
    let limits = |links| Limits { tasks: 100, links };
    let graph = board.asked(&[Ready], 0, limits(4));
    assert_eq!((graph.truncated, graph.closed_truncated), (true, true));
    let graph = board.asked(&[Ready], 0, limits(6));
    assert_eq!((graph.truncated, graph.closed_truncated), (false, false));
}

#[test]
fn links_to_closed_tasks_past_the_limit_are_said_to_be_missing_alone() {
    let mut board = Board::default();
    board.task("p-1", Ready);
    for n in 2..8 {
        board.task(&format!("p-{n}"), Closed);
        board.blocks(&format!("p-{n}"), "p-1");
    }
    let limits = |links| Limits { tasks: 100, links };
    let graph = board.asked(&[Ready], 0, limits(4));
    assert_eq!((graph.truncated, graph.closed_truncated), (false, true));
    let graph = board.asked(&[Ready], 0, limits(6));
    assert_eq!((graph.truncated, graph.closed_truncated), (false, false));
}

/// A closed task's parent takes a place of its own, and one without a parent takes one: with both
/// places taken, the next closed task has none.
#[test]
fn a_closed_task_and_its_parent_take_a_place_each() {
    let mut board = Board::default();
    board
        .task("p-1", Ready)
        .task("p-2", Closed)
        .task("p-3", Closed)
        .epic("p-4", Closed)
        .parent("p-4", "p-3")
        .blocks("p-2", "p-1")
        .blocks("p-3", "p-1");
    let graph = board.asked(
        &[Ready],
        1,
        Limits {
            tasks: 3,
            links: 100,
        },
    );
    assert_eq!(ids(&graph), ["p-1", "p-3", "p-4"]);
    assert_eq!((graph.truncated, graph.closed_truncated), (false, true));
}

#[test]
fn open_work_is_kept_before_closed_and_the_latest_closed_before_the_rest() {
    let mut board = Board::default();
    board
        .task("p-1", Ready)
        .epic("p-2", Waiting)
        .parent("p-2", "p-1");
    for n in 10..20 {
        board.task(&format!("p-{n}"), Closed);
        board.blocks(&format!("p-{n}"), "p-1");
    }
    let limits = |tasks| Limits { tasks, links: 100 };
    let graph = board.asked(&[Ready], 1, limits(5));
    assert_eq!(ids(&graph), ["p-1", "p-2", "p-17", "p-18", "p-19"]);
    assert_eq!((graph.truncated, graph.closed_truncated), (false, true));
    // The one closed task there is no room for is said, though each read had room for all.
    let graph = board.asked(&[Ready], 1, limits(11));
    assert_eq!(graph.tasks.len(), 11);
    assert_eq!((graph.truncated, graph.closed_truncated), (false, true));
    // Exactly enough room leaves nothing out.
    let graph = board.asked(&[Ready], 1, limits(12));
    assert_eq!(graph.tasks.len(), 12);
    assert_eq!((graph.truncated, graph.closed_truncated), (false, false));
    // A closed task whose parent has no room is left out with it.
    board.epic("p-30", Closed).parent("p-30", "p-19");
    let graph = board.asked(&[Ready], 1, limits(3));
    assert_eq!(ids(&graph), ["p-1", "p-2"]);
    assert_eq!((graph.truncated, graph.closed_truncated), (false, true));

    for n in 40..50 {
        board.task(&format!("p-{n}"), Ready);
    }
    let graph = board.asked(&[Ready], 1, limits(5));
    assert_eq!(graph.tasks.len(), 5);
    assert!(graph.truncated && graph.closed_truncated);
    assert!(graph.tasks.iter().all(|t| t.display != Closed));
}

#[test]
fn links_between_open_tasks_are_kept_before_those_of_closed_ones() {
    let mut board = Board::default();
    board
        .task("p-1", Ready)
        .epic("p-2", Waiting)
        .parent("p-2", "p-1");
    for n in 3..6 {
        board.task(&format!("p-{n}"), Waiting);
        board.blocks("p-1", &format!("p-{n}"));
        board.task(&format!("p-{}", n + 10), Closed);
        board.blocks(&format!("p-{}", n + 10), "p-1");
    }
    let limits = |links| Limits { tasks: 100, links };
    let graph = board.asked(&[Ready], 1, limits(7));
    assert_eq!(graph.links.len(), 7);
    assert!(!graph.truncated && !graph.closed_truncated);
    let graph = board.asked(&[Ready], 1, limits(5));
    assert_eq!((graph.truncated, graph.closed_truncated), (false, true));
    let kept: Vec<_> = graph
        .links
        .iter()
        .map(|l| (l.kind(), l.to().to_string()))
        .collect();
    assert_eq!(kept.len(), 5);
    assert_eq!(kept.last(), Some(&(LinkKind::ParentOf, "p-1".to_owned())));
    let graph = board.asked(&[Ready], 1, limits(3));
    assert!(graph.truncated && graph.closed_truncated);
}

#[test]
fn an_epic_too_large_to_count_has_no_counts_and_costs_the_others_none() {
    let mut board = Board::default();
    board.epic("p-1", Waiting).epic("p-2", Waiting);
    for n in 10..30 {
        board
            .task(&format!("p-{n}"), Closed)
            .parent("p-1", &format!("p-{n}"));
    }
    for n in 30..33 {
        board
            .task(&format!("p-{n}"), Closed)
            .parent("p-2", &format!("p-{n}"));
    }
    let limits = |links| Limits { tasks: 100, links };
    let graph = board.asked(&[Waiting], 0, limits(22));
    assert_eq!(of(&graph, "p-1").subtasks, None);
    let small = SubtaskCounts {
        closed: 3,
        total: 3,
    };
    assert_eq!(of(&graph, "p-2").subtasks, Some(small));
    let graph = board.asked(&[Waiting], 0, limits(23));
    assert_eq!(of(&graph, "p-1").subtasks.map(|s| s.total), Some(20));
    // Nor has one whose subtasks' own subtasks don't fit.
    board.task("p-40", Closed).parent("p-10", "p-40");
    let graph = board.asked(&[Waiting], 0, limits(23));
    assert_eq!(of(&graph, "p-1").subtasks, None);
    assert_eq!(of(&graph, "p-2").subtasks, Some(small));
}

/// An epic whose subtasks nest deeper than there is time to count has no counts, and costs one
/// counted by then none.
#[test]
fn an_epic_there_is_no_time_to_count_has_no_counts() {
    let mut board = Board::default();
    board.epic("p-1", Waiting).epic("p-2", Waiting);
    board.task("p-3", Closed).parent("p-1", "p-3");
    board.task("p-4", Closed).parent("p-3", "p-4");
    board.task("p-5", Closed).parent("p-4", "p-5");
    // The level under the last subtask is read too, to find that it is empty.
    for (levels, deep) in [(0, None), (1, None), (3, None), (4, Some(3))] {
        board.levels_for = Some(levels);
        let graph = board.asked(&[Waiting], 0, WHOLE);
        assert_eq!(of(&graph, "p-1").subtasks.map(|s| s.total), deep);
        let empty = of(&graph, "p-2").subtasks.map(|s| s.total);
        assert_eq!(empty, (levels > 0).then_some(0));
        assert!(board.levels.load(Relaxed) <= levels);
    }
}

#[test]
fn links_that_go_round_end_and_count_no_task_as_holding_itself_up() {
    let mut board = Board::default();
    board
        .task("p-1", Ready)
        .task("p-2", Waiting)
        .task("p-3", Waiting);
    board
        .blocks("p-1", "p-2")
        .blocks("p-2", "p-3")
        .blocks("p-3", "p-2");
    board.parent("p-2", "p-3").parent("p-3", "p-2");
    let graph = board.asked(&[Ready], 6, WHOLE);
    let held: Vec<usize> = graph.tasks.iter().map(|t| t.downstream_open).collect();
    assert_eq!(held, [2, 1, 1]);
}

/// Time that runs out before the links to closed tasks are read is said, though no open work
/// near is missing: an open task that only a closed one leads to is.
#[test]
fn closed_work_there_was_no_time_to_read_is_said_to_be_missing_alone() {
    let mut board = Board::default();
    board
        .task("p-1", Ready)
        .task("p-2", Closed)
        .task("p-3", Waiting);
    board.blocks("p-2", "p-1").blocks("p-2", "p-3");
    let whole = board.asked(&[Ready], 2, WHOLE);
    assert_eq!(ids(&whole), ["p-1", "p-2", "p-3"]);
    assert!(!whole.truncated && !whole.closed_truncated);
    // The links to open tasks take two reads, one each way, and those to closed ones two more.
    // Time for three leaves none to look for open work past the closed task found.
    for (reads, tasks, open_cut) in [(2, vec!["p-1"], false), (3, vec!["p-1", "p-2"], true)] {
        board.time_for = Some(reads);
        let graph = board.asked(&[Ready], 2, WHOLE);
        assert_eq!(ids(&graph), tasks);
        assert_eq!((graph.truncated, graph.closed_truncated), (open_cut, true));
    }
}

/// A read goes through every link of its tasks, so it takes as few tasks as have many.
#[test]
fn links_are_read_a_few_tasks_at_once_and_fewer_when_they_have_many() {
    let few = [2, 0, 1, 1, 0, 3].into_iter().enumerate();
    assert_eq!(parts(few, 4, 100), [vec![0, 1, 2, 3], vec![4, 5]]);
    let many = [60, 40, 1, 500, 0, 99, 2].into_iter().enumerate();
    let read = parts(many, 4, 100);
    assert_eq!(read, [vec![0, 1], vec![2], vec![3], vec![4, 5], vec![6]]);

    let ids: BTreeSet<TaskId> = ["p-1", "p-2", "p-3", "p-4"].map(id).into();
    let counts = |leaving| LinkCounts {
        arriving: 1,
        leaving,
    };
    let counts = BTreeMap::from([
        (id("p-1"), counts(LINKS_AT_ONCE)),
        (id("p-2"), counts(READABLE)),
        (id("p-4"), counts(READABLE + 1)),
    ]);
    let read = |direction| -> Vec<Vec<String>> {
        let parts = at_once(&ids, &counts, direction);
        let written = |part: BTreeSet<TaskId>| part.iter().map(ToString::to_string).collect();
        parts.into_iter().map(written).collect()
    };
    assert_eq!(read(Direction::Arriving), [["p-1", "p-2", "p-3", "p-4"]]);
    // `p-3` has none, and `p-4` more than are read.
    let leaving = [vec!["p-1"], vec!["p-2"], vec!["p-3"]];
    assert_eq!(read(Direction::Leaving), leaving);
}

/// A task with more links one way than a graph holds has none of those read, and the graph says
/// that it lacks them; one with as many as it holds has them all.
#[test]
fn a_task_with_more_links_than_a_graph_holds_has_none_of_them_read() {
    let most = u32::try_from(READABLE).unwrap();
    for (blocks, tasks, held, cut) in [(most, 5, 3, false), (most + 1, 2, 0, true)] {
        let mut board = Board::default();
        board.task("p-1", Ready).task("p-2", Ready);
        // All but three are closed.
        for n in 1..=blocks {
            let other = format!("q-{n}");
            board.task(&other, if n <= 3 { Waiting } else { Closed });
            board.blocks("p-1", &other);
        }
        let graph = board.asked(&[Ready], 1, WHOLE);
        let open = graph.tasks.iter().filter(|t| t.display != Closed).count();
        assert_eq!((open, of(&graph, "p-1").downstream_open), (tasks, held));
        assert_eq!(graph.truncated, cut);
        assert!(graph.closed_truncated);
    }
}

/// A task whose display status there is no time for is left out with its links, and said to be;
/// what is held up through it is counted all the same.
#[test]
fn tasks_there_is_no_time_to_judge_are_left_out_and_said_to_be() {
    let mut board = Board::default();
    board
        .task("p-1", Ready)
        .task("p-2", Waiting)
        .task("p-3", Waiting);
    board.blocks("p-1", "p-2").blocks("p-2", "p-3");
    board.parent("p-2", "p-1");
    for (unjudged, tasks, held) in [
        (vec!["p-2"], vec!["p-1", "p-3"], 2),
        (vec!["p-2", "p-3"], vec!["p-1"], 2),
    ] {
        board.unjudged = unjudged.into_iter().map(id).collect();
        let graph = board.asked(&[Ready], 2, WHOLE);
        assert_eq!(ids(&graph), tasks);
        assert_eq!(of(&graph, "p-1").downstream_open, held);
        assert!(graph.links.is_empty() && graph.truncated && graph.closed_truncated);
    }
    // Another project's is read once the walk is over.
    board.task("q-1", Waiting).blocks("p-1", "q-1");
    board.unjudged = [id("q-1")].into();
    let graph = board.asked(&[Ready], 2, WHOLE);
    assert_eq!(ids(&graph), ["p-1", "p-2", "p-3"]);
    assert_eq!(of(&graph, "p-1").downstream_open, 3);
    assert!(graph.truncated && graph.closed_truncated);
    // One of the frontier's own is not walked from.
    board.unjudged = [id("p-1")].into();
    let graph = board.asked(&[Ready], 2, WHOLE);
    assert!(graph.tasks.is_empty() && graph.truncated && graph.closed_truncated);
}
