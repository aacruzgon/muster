//! The dependency graph's figures (wireframe 04): what it counts, names and ranks is what
//! is drawn and what was read, and what wasn't is said. The worlds are small, and their
//! graphs are read by the UI's own reader from a walk like the server's.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use jiff::tz::TimeZone;
use muster::client::ClientError;
use muster_api::{Graph, Problem, ProjectGraph, TaskView};
use muster_core::{ExitCode, ProjectKey, TaskId};
use muster_ui::canvas::{Canvas, Frame, Pixels, Target};
use muster_ui::frontier::{self, GRAPH_ROOTS, GraphRead, Turns};
use muster_ui::graphic::{CellSize, Graphic};
use muster_ui::model::Model;
use muster_ui::screens::Screen;
use muster_ui::screens::graph::{Options, draw_with};
use muster_ui::snapshot::{Answer, Snapshot};
use muster_ui::theme::{Mode, Theme};
use serde_json::{Value, json};

const NOW: &str = "2026-12-08T17:42:08Z";
const RECENT: &str = "2026-12-08T16:42:08Z";
const OLD: &str = "2026-12-01T00:00:00Z";
const LATER: &str = "2026-12-20T00:00:00Z";

/// The fixture `name`.
fn fixture(name: &str) -> Snapshot {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Tasks and the links between them.
#[derive(Default)]
struct World {
    tasks: Vec<Value>,
    ready: Vec<String>,
    links: Vec<(&'static str, String, String)>,
}

impl World {
    /// Adds `mus-<n>`, an open task with `more` over its fields.
    fn task(&mut self, n: usize, more: &Value) -> &mut Self {
        let id = format!("mus-{n}");
        let mut task = json!({
            "schema": "muster.task/1", "id": id, "title": format!("task {n}"), "body": "",
            "kind": "task", "priority": 2, "status": "open", "labels": [], "acceptance": [],
            "files": [], "claim_epoch": 0, "rev": 3, "created_at": OLD, "updated_at": RECENT,
        });
        for (key, value) in more.as_object().unwrap() {
            task[key] = value.clone();
        }
        self.tasks.push(task);
        self
    }

    fn open(&mut self, n: usize) -> &mut Self {
        self.task(n, &json!({}))
    }

    fn ready(&mut self, n: usize) -> &mut Self {
        self.ready.push(format!("mus-{n}"));
        self.open(n)
    }

    fn claimed(&mut self, n: usize) -> &mut Self {
        let claim = json!({ "agent": format!("mac:w-{n}"), "epoch": 1, "claimed_at": RECENT,
                            "lease_until": "2026-12-08T17:55:00Z" });
        self.task(n, &json!({ "status": "in_progress", "claim": claim }))
    }

    fn closed(&mut self, n: usize, kind: &str, at: &str) -> &mut Self {
        let more = json!({ "status": "closed", "outcome": "done", "kind": kind, "updated_at": at });
        self.task(n, &more)
    }

    fn blocks(&mut self, from: usize, to: usize) -> &mut Self {
        self.links
            .push(("blocks", format!("mus-{from}"), format!("mus-{to}")));
        self
    }

    /// `from` blocks the next, and so on to `to`.
    fn chain(&mut self, from: usize, to: usize) -> &mut Self {
        for n in from..to {
            self.blocks(n, n + 1);
        }
        self
    }

    fn parent(&mut self, epic: usize, child: usize) -> &mut Self {
        self.links
            .push(("parent_of", format!("mus-{epic}"), format!("mus-{child}")));
        self
    }

    /// `GET /v1/tasks/{root}/graph?depth=`: up from the root and down from it, `depth` hops
    /// each, a hop of both at a time, until one more link would pass 512 tasks.
    fn graph(&self, root: &TaskId, depth: u32) -> Graph {
        let root = root.to_string();
        let mut ends: BTreeMap<(bool, &str), Vec<_>> = BTreeMap::new();
        for link in &self.links {
            ends.entry((true, &link.2)).or_default().push(link);
            ends.entry((false, &link.1)).or_default().push(link);
        }
        let mut found = BTreeSet::new();
        let mut tasks = BTreeSet::from([root.as_str()]);
        let mut seen = BTreeSet::from([(true, root.as_str()), (false, root.as_str())]);
        let mut ring: Vec<(bool, &str)> = seen.iter().copied().collect();
        let mut truncated = false;
        'walk: for _ in 0..depth {
            let mut next = Vec::new();
            for (up, here) in ring {
                for link in ends.get(&(up, here)).into_iter().flatten() {
                    let there = if up { &link.1 } else { &link.2 };
                    if tasks.len() == 512 && !tasks.contains(there.as_str()) {
                        truncated = true;
                        break 'walk;
                    }
                    tasks.insert(there);
                    found.insert(*link);
                    if seen.insert((up, there)) {
                        next.push((up, there.as_str()));
                    }
                }
            }
            ring = next;
        }
        let links: Vec<_> = found
            .into_iter()
            .map(|(kind, from, to)| json!({ "kind": kind, "from": from, "to": to }))
            .collect();
        serde_json::from_value(
            json!({ "root": root, "tasks": [], "links": links, "truncated": truncated }),
        )
        .unwrap()
    }

    /// `GET /v1/projects/{key}/graph?hops=`, from every open task of the project: those within
    /// `hops` `blocks` links, the parents of all of them, and each epic's counts. Past `most`
    /// tasks the last open ones are left out. What the view doesn't use is left at a default.
    fn project_graph(&self, project: &ProjectKey, hops: u8, most: usize) -> ProjectGraph {
        let row = |id: &str| self.tasks.iter().find(|t| t["id"] == id).unwrap();
        let is_closed = |id: &str| row(id)["status"] == "closed";
        let is_epic = |id: &str| row(id)["kind"] == "epic";
        let prefix = format!("{project}-");
        let mut nodes: BTreeSet<&str> = self
            .tasks
            .iter()
            .filter_map(|t| t["id"].as_str())
            .filter(|id| id.starts_with(&prefix) && !is_closed(id))
            .collect();
        let truncated = nodes.len() > most;
        nodes = nodes.into_iter().take(most).collect();
        let kind = |of: &'static str| self.links.iter().filter(move |l| l.0 == of);
        for _ in 0..hops {
            let near = nodes.clone();
            for (_, from, to) in kind("blocks") {
                if near.contains(from.as_str()) || near.contains(to.as_str()) {
                    nodes.extend([from.as_str(), to.as_str()]);
                }
            }
        }
        let parent = |id: &str| {
            let mut found = kind("parent_of").filter(|l| l.2 == id);
            found.next().map(|l| l.1.as_str())
        };
        for id in nodes.clone() {
            let mut at = id;
            while let Some(up) = parent(at) {
                nodes.insert(up);
                at = up;
            }
        }
        let nearest = |id: &str| {
            let mut at = parent(id);
            while let Some(up) = at.filter(|up| !is_epic(up)) {
                at = parent(up);
            }
            at.map(str::to_owned)
        };
        let mut counts: BTreeMap<String, (u32, u32)> = BTreeMap::new();
        for id in self.tasks.iter().filter_map(|t| t["id"].as_str()) {
            if let Some(epic) = nearest(id).filter(|_| !is_epic(id)) {
                let (closed, total) = counts.entry(epic).or_default();
                *closed += u32::from(is_closed(id));
                *total += 1;
            }
        }
        let tasks: Vec<Value> = nodes
            .iter()
            .map(|id| {
                let mut task = json!({ "id": id, "title": "a task", "kind": row(id)["kind"],
                    "status": row(id)["status"], "display": "waiting", "downstream_open": 0 });
                if is_epic(id) {
                    let (closed, total) = counts.get(*id).copied().unwrap_or_default();
                    task["subtasks"] = json!({ "closed": closed, "total": total });
                }
                task
            })
            .collect();
        let links: Vec<Value> = self
            .links
            .iter()
            .filter(|(_, from, to)| nodes.contains(from.as_str()) && nodes.contains(to.as_str()))
            .map(|(kind, from, to)| json!({ "kind": kind, "from": from, "to": to }))
            .collect();
        serde_json::from_value(json!({ "project": project, "tasks": tasks, "links": links,
                                       "truncated": truncated }))
        .unwrap()
    }

    /// The board with its projects' graphs read, and which were asked for: again from
    /// `previous`, when there is one.
    fn read_projects(&self, hops: u8, previous: Option<&GraphRead>) -> (Snapshot, Vec<String>) {
        let mut asked = Vec::new();
        let mut s = Snapshot::empty(NOW.parse().unwrap());
        s.answered_at = Some(s.taken_at);
        s.tasks = self.tasks();
        s.ready = self.ready_ids();
        let read = frontier::read_projects_with(
            |project, hops| {
                asked.push(format!("{project} {hops}"));
                Ok(self.project_graph(project, hops, 2048))
            },
            &s.tasks,
            s.taken_at,
            hops,
            previous,
            &mut Turns::once(),
        );
        s.graph = Some(Answer::of(read));
        (s, asked)
    }

    fn tasks(&self) -> Vec<TaskView> {
        serde_json::from_value(self.tasks.clone().into()).unwrap()
    }

    fn ready_ids(&self) -> Vec<TaskId> {
        self.ready.iter().map(|id| id.parse().unwrap()).collect()
    }

    /// The board with its graphs read, and which were asked for.
    fn read(&self) -> (Snapshot, Vec<TaskId>) {
        let mut asked = Vec::new();
        let mut s = Snapshot::empty(NOW.parse().unwrap());
        s.answered_at = Some(s.taken_at);
        s.tasks = self.tasks();
        s.ready = self.ready_ids();
        let read = frontier::read_with(
            |id, depth| {
                asked.push(id.clone());
                Ok(self.graph(id, depth))
            },
            &s.tasks,
            &s.ready,
            s.taken_at,
            None,
        );
        s.graph = Some(Answer::of(read));
        (s, asked)
    }

    fn snapshot(&self) -> Snapshot {
        self.read().0
    }
}

fn answered(s: &mut Snapshot) -> &mut GraphRead {
    match &mut s.graph {
        Some(Answer::Answered(read)) => read,
        other => panic!("no graphs read: {other:?}"),
    }
}

fn frame(s: &Snapshot, (cols, rows): (u16, u16), options: &Options) -> Frame {
    let model = Model::new(s, s.taken_at, TimeZone::UTC);
    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::Drawn);
    draw_with(&model, &mut canvas, Screen::Graph, options);
    canvas.finish()
}

fn lines(frame: &Frame) -> String {
    let area = frame.cells.area;
    let mut out = String::new();
    for y in 0..area.height {
        let line: String = (0..area.width)
            .map(|x| frame.cells[(x, y)].symbol())
            .collect();
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn page(s: &Snapshot, cols: u16, options: &Options) -> String {
    lines(&frame(s, (cols, 200), options))
}

fn has(page: &str, said: &str) {
    assert!(page.contains(said), "no {said:?} in\n{page}");
}

fn hasnt(page: &str, said: &str) {
    assert!(!page.contains(said), "{said:?} in\n{page}");
}

/// The panes the graph has a form for: text, two without the panel, one with it.
const WIDTHS: [u16; 4] = [80, 100, 120, 171];

#[test]
fn it_counts_the_tasks_it_draws_whatever_the_columns_hold() {
    let s = fixture("graph");
    let epics: BTreeSet<TaskId> = s
        .tasks
        .iter()
        .filter(|t| t.kind.known() == Some(&muster_core::TaskKind::Epic))
        .map(|t| t.id.clone())
        .collect();
    for cols in [100, 120, 149, 150, 171, 400] {
        for panel in [false, true] {
            for hops in [0, 1, 2, 6] {
                let options = Options {
                    hops,
                    panel,
                    ..Options::default()
                };
                let frame = frame(&s, (cols, 300), &options);
                let drawn: BTreeSet<&TaskId> = frame
                    .hot
                    .iter()
                    .filter_map(|(_, t)| match t {
                        Target::Task(id) if !epics.contains(id) => Some(id),
                        _ => None,
                    })
                    .collect();
                let said = format!("showing {} of 495 tasks", drawn.len());
                has(&lines(&frame), &said);
            }
        }
    }
}

#[test]
fn work_folded_for_room_is_counted_by_its_status() {
    // 120 columns have no room for the deferred uwb-150.
    let s = fixture("graph");
    let page = page(&s, 120, &Options::default());
    let row = page
        .lines()
        .position(|l| l.contains("uwb-140"))
        .expect("the band");
    let band: String = page.lines().skip(row).take(3).collect();
    has(&band, "+1 open");
    has(&band, "1 deferred");
}

#[test]
fn the_closed_blocker_nearest_the_frontier_is_the_one_kept() {
    let mut w = World::default();
    for n in 1..=7 {
        w.closed(n, "task", RECENT);
    }
    let s = w.ready(8).chain(1, 8).snapshot();
    let options = Options {
        hops: 6,
        expand: true,
        ..Options::default()
    };
    let frame = frame(&s, (171, 60), &options);
    let page = lines(&frame);
    has(&page, "✓ mus-7");
    has(&page, "○ mus-8");
    hasnt(&page, "waiting\n");
    // The furthest off, mus-2 to mus-4, are folded as the closed tasks they are; mus-1 is
    // past the hops.
    has(&page, "+3 closed");
    has(&page, "mus closed 4 ✓");
    hasnt(&page, "e expands");
    let into_last = frame
        .marks
        .iter()
        .filter(|m| matches!(m.graphic, Graphic::Edges { .. }))
        .count();
    assert_eq!(into_last, 3, "an edge in each gap, the last into mus-8");
}

#[test]
fn a_frontier_task_says_which_blocker_the_columns_had_no_room_for() {
    let mut w = World::default();
    w.claimed(1);
    for n in 2..=7 {
        w.open(n);
    }
    let s = w.claimed(8).chain(1, 8).snapshot();
    let options = Options {
        hops: 6,
        ..Options::default()
    };
    let page = page(&s, 120, &options);
    has(&page, "◑ mus-8");
    has(&page, "◀ mus-7");
}

#[test]
fn an_epic_that_is_on_you_is_one_of_the_tasks() {
    let mut w = World::default();
    let blocked = json!({ "on": "person", "reason": "decide", "since": RECENT });
    w.task(
        9,
        &json!({ "kind": "epic", "status": "blocked", "blocked": blocked }),
    );
    let s = w.ready(1).snapshot();
    for cols in WIDTHS {
        has(&page(&s, cols, &Options::default()), "showing 2 of 2 tasks");
    }
}

#[test]
fn a_chain_behind_a_deferred_or_blocked_task_is_read_too() {
    let external = json!({ "status": "blocked",
        "blocked": { "on": "external", "reason": "a part", "since": RECENT } });
    for (head, glyph) in [(json!({ "defer_until": LATER }), '◷'), (external, '■')] {
        let mut w = World::default();
        w.ready(1).open(2).blocks(1, 2).task(10, &head);
        for n in 11..=16 {
            w.open(n);
        }
        let s = w.chain(10, 16).snapshot();
        for cols in [80, 171] {
            let page = page(&s, cols, &Options::default());
            has(&page, &format!("mus-10 {glyph} → mus-11 ◌"));
            has(&page, "mus-16 ◌");
            has(&page, "mus-10     unblocks 6");
            hasnt(&page, "links of");
        }
    }
}

#[test]
fn a_root_the_reads_lack_is_said_not_to_be_read() {
    let mut w = World::default();
    w.ready(1).open(2).blocks(1, 2);
    w.task(10, &json!({ "defer_until": LATER })).open(11);
    let mut s = w.blocks(10, 11).snapshot();
    answered(&mut s)
        .roots
        .retain(|r| r.root.to_string() != "mus-10");
    // Nor are those of the task that waits on it.
    for cols in WIDTHS {
        has(
            &page(&s, cols, &Options::default()),
            "links of 2 of 4 open tasks not read",
        );
    }
}

#[test]
fn with_no_graph_read_nothing_is_worked_out_from_the_links_there_are() {
    let mut s = fixture("graph");
    for graph in [
        None,
        Some(Answer::TooOld),
        Some(Answer::Failed("no answer".to_owned())),
    ] {
        s.graph = graph;
        for cols in WIDTHS {
            let options = Options {
                panel: true,
                pointed: Some("mus-88".parse().unwrap()),
                ..Options::default()
            };
            let page = page(&s, cols, &options);
            has(&page, "links not ");
            for said in [
                "unblocks",
                "open downstream",
                "/11 closed",
                "/1 closed",
                "→ mus",
                "→ gfs",
            ] {
                hasnt(&page, said);
            }
            hasnt(&page, "further off");
            hasnt(&page, "no epic");
            hasnt(&page, "no open chain");
            hasnt(&page, "nothing blocks");
            hasnt(&page, "e expands");
        }
    }
}

#[test]
fn a_closed_epics_band_counts_all_its_tasks() {
    let mut w = World::default();
    w.closed(50, "epic", OLD).claimed(1).parent(50, 1);
    for n in 2..=10 {
        w.closed(n, "task", OLD).parent(50, n);
    }
    let mut s = w.snapshot();
    for cols in WIDTHS {
        has(&page(&s, cols, &Options::default()), "9/10 closed");
    }
    // Its own graph not read, the count is left out, and said to be.
    answered(&mut s)
        .roots
        .retain(|r| r.root.to_string() != "mus-50");
    for cols in WIDTHS {
        let page = page(&s, cols, &Options::default());
        has(&page, "not counted");
        hasnt(&page, "/1 closed");
    }
}

#[test]
fn a_chain_of_any_length_is_followed_to_its_end() {
    let mut w = World::default();
    w.ready(1);
    for n in 2..=40 {
        w.open(n);
    }
    let mut s = w.chain(1, 40).snapshot();
    let wide = page(&s, 171, &Options::default());
    has(&wide, "to mus-40");
    has(&wide, "mus-1      unblocks 39");
    // The panel holds four lines of it, and says how many more tasks there are.
    has(&wide, "… 31 more");
    has(&page(&s, 80, &Options::default()), "→ mus-40 ◌");

    // Cut for size by the server: said, and every count is a least.
    answered(&mut s).roots[0].truncated = true;
    for cols in [80, 171] {
        let page = page(&s, cols, &Options::default());
        has(&page, "cut short");
        has(&page, "unblocks 39+");
    }
}

/// `n` ready tasks, each blocking one.
fn pairs(n: usize) -> World {
    let mut w = World::default();
    for i in 1..=n {
        w.ready(i).open(n + i).blocks(i, n + i);
    }
    w
}

#[test]
fn past_the_most_graphs_read_the_rest_are_counted_and_said() {
    let (mut s, asked) = pairs(GRAPH_ROOTS + 50).read();
    assert_eq!(asked.len(), GRAPH_ROOTS);
    // The 50 ready ones past the most, and the one each blocks.
    assert_eq!(answered(&mut s).not_read, 100);
    for cols in WIDTHS {
        let page = page(&s, cols, &Options::default());
        has(&page, "links of 100 of 300 open tasks not read");
    }
    let page = page(&s, 171, &Options::default());
    has(&page, "unblocks 1+");
    has(&page, "a longer one may be unread");
    // As many as are read: nothing to say.
    let (mut s, _) = pairs(GRAPH_ROOTS).read();
    assert_eq!(answered(&mut s).not_read, 0);
    hasnt(&self::page(&s, 171, &Options::default()), "links of");
}

#[test]
fn unblocks_counts_open_tasks_alone() {
    let mut w = World::default();
    w.ready(1).closed(2, "task", RECENT).open(3).open(4).open(5);
    w.blocks(1, 2).blocks(1, 3).blocks(3, 4).blocks(2, 5);
    let s = w.snapshot();
    for cols in [80, 171] {
        let page = page(&s, cols, &Options::default());
        has(&page, "mus-1      unblocks 2\n".trim_end());
        hasnt(&page, "unblocks 3");
        hasnt(&page, "unblocks 4");
    }
}

#[test]
fn every_problem_with_the_links_is_said_at_once() {
    let mut s = pairs(3).snapshot();
    let read = answered(&mut s);
    read.roots.truncate(1);
    read.failure = Some("connection refused".to_owned());
    for cols in [80, 120, 171] {
        let page = page(&s, cols, &Options::default());
        has(&page, "links of 4 of 6 open tasks not read");
        has(&page, "links as of 17:42");
    }
}

#[test]
fn a_failure_part_way_keeps_the_graphs_already_read() {
    let w = pairs(4);
    let (tasks, ready) = (w.tasks(), w.ready_ids());
    let now = NOW.parse().unwrap();
    let mut left = 2;
    let half = frontier::read_with(
        |id, depth| {
            if left == 0 {
                let gone = Problem::new(ExitCode::Internal, "store gone").unwrap();
                return Err(ClientError::Server(gone));
            }
            left -= 1;
            Ok(w.graph(id, depth))
        },
        &tasks,
        &ready,
        now,
        None,
    )
    .expect("what was read");
    // Two ready tasks, and the one each blocks.
    assert_eq!((half.roots.len(), half.not_read), (2, 4));
    assert_eq!(half.failure.as_deref(), Some("store gone"));
    let mut asked = Vec::new();
    let whole = frontier::read_with(
        |id, depth| {
            asked.push(id.to_string());
            Ok(w.graph(id, depth))
        },
        &tasks,
        &ready,
        now,
        Some(&half),
    )
    .unwrap();
    assert_eq!(asked, ["mus-3", "mus-4"]);
    assert_eq!((whole.roots.len(), whole.not_read), (4, 0));
    assert_eq!(whole.failure, None);
}

#[test]
fn an_epic_on_the_critical_path_has_its_glyph() {
    let mut w = World::default();
    w.ready(1).task(9, &json!({ "kind": "epic" })).open(10);
    let s = w.blocks(1, 9).blocks(9, 10).snapshot();
    has(&page(&s, 171, &Options::default()), "mus-9 ◌ → mus-10 ◌");
}

#[test]
fn from_100_to_149_columns_p_shows_the_panel() {
    let s = fixture("graph");
    for cols in [100, 120, 149] {
        let without = page(&s, cols, &Options::default());
        hasnt(&without, "CRITICAL PATH");
        for key in [" c ", " p "] {
            has(&without, key);
        }
        let options = Options {
            panel: true,
            ..Options::default()
        };
        let with = page(&s, cols, &options);
        for said in [
            "CRITICAL PATH",
            "to mus-103",
            "MOST LEVERAGE",
            "mus-88     unblocks 7",
            "WHOLE GRAPH",
        ] {
            has(&with, said);
        }
    }
    // On a short pane the foot stops before the line that says how many more rows there are.
    let options = Options {
        panel: true,
        ..Options::default()
    };
    has(&lines(&frame(&s, (100, 57), &options)), "… ↓ +2 more · j");
    // The text form has no panel to show.
    hasnt(&page(&s, 99, &Options::default()), " p  panel");
}

/// An edge to a row off screen ends at the graph's edge: the rows under it are painted as
/// they are with no edge at all.
#[test]
fn edges_stay_inside_the_graph_in_a_png() {
    let mut w = World::default();
    w.claimed(1);
    for n in 2..=60 {
        w.open(n).blocks(1, n);
    }
    let s = w.snapshot();
    let cell = CellSize::RETINA;
    let mut frame = frame(&s, (120, 40), &Options::default());
    let bottom = frame
        .marks
        .iter()
        .find(|m| matches!(m.graphic, Graphic::Edges { .. }))
        .expect("the edges")
        .area
        .bottom();
    let foot = |frame: &Frame| {
        let image = muster_ui::raster::paint(frame, cell).unwrap();
        let row = usize::from(image.width()) * 4;
        let from = usize::from(bottom) * usize::from(cell.height) * row;
        image.data_as_u8_slice()[from..].to_vec()
    };
    let with = foot(&frame);
    frame
        .marks
        .retain(|m| !matches!(m.graphic, Graphic::Edges { .. }));
    assert!(with == foot(&frame), "an edge runs over the rows below");
}

/// Shown, folded and closed add up to the tasks there are, at every number of columns.
#[test]
fn nothing_is_lost_between_shown_and_folded() {
    let s = fixture("graph");
    let model = Model::new(&s, s.taken_at, TimeZone::UTC);
    for hops in 0..=6 {
        for expand in [false, true] {
            for columns in 1..=8 {
                let f = frontier::frontier(&model, hops, expand).fit(columns);
                let open: usize = f
                    .bands
                    .iter()
                    .chain(&f.elsewhere)
                    .map(frontier::Band::folded)
                    .sum();
                let closed: usize = f.closed_folded.values().sum();
                assert_eq!(f.nodes.len() + open + closed, f.total);
                assert!(f.nodes.values().all(|n| n.layer < columns));
            }
        }
    }
}

/// `n` closed epics of ten closed tasks from `mus-1000`, each task blocking the same one of
/// the next epic, as finished phases do.
fn phases(w: &mut World, n: usize) {
    for epic in 0..n {
        let first = 1000 + epic * 20;
        w.closed(first, "epic", OLD);
        for task in first + 1..=first + 10 {
            w.closed(task, "task", OLD).parent(first, task);
            if epic > 0 {
                w.blocks(task - 20, task);
            }
        }
    }
}

#[test]
fn closed_phases_leave_the_open_works_figures_whole() {
    let mut w = World::default();
    w.ready(1).open(2).open(3).chain(1, 3);
    phases(&mut w, 60);
    // The last phase has work open again, so its band shows, with its count.
    let s = w.claimed(4).parent(1000 + 59 * 20, 4).snapshot();
    for cols in WIDTHS {
        let page = page(&s, cols, &Options::default());
        hasnt(&page, "cut short");
        hasnt(&page, "a longer one may be unread");
        has(&page, "unblocks 2");
        hasnt(&page, "unblocks 2+");
        has(&page, "no epic");
        hasnt(&page, "no epic read");
        has(&page, "10/11 closed");
    }
}

#[test]
fn an_epic_whose_graph_was_cut_says_it_is_not_counted() {
    for closed in [true, false] {
        let mut w = World::default();
        w.ready(1).open(2).open(3).chain(1, 3);
        if closed {
            w.closed(1000, "epic", OLD);
        } else {
            w.task(1000, &json!({ "kind": "epic" }));
        }
        w.claimed(1001).parent(1000, 1001);
        for n in 1002..=1600 {
            w.closed(n, "task", OLD).parent(1000, n);
        }
        let s = w.snapshot();
        for cols in WIDTHS {
            let page = page(&s, cols, &Options::default());
            has(&page, "not counted");
            hasnt(&page, "/511 closed");
            hasnt(&page, "/600 closed");
            // Nothing open hangs on a closed epic's graph; on an open one's, a chain may.
            assert_eq!(page.contains("cut short"), !closed, "{page}");
            assert_eq!(page.contains("unblocks 2+"), !closed, "{page}");
        }
    }
}

#[test]
fn a_closed_epics_subtasks_count_as_deep_as_they_are_read() {
    // mus-50 over mus-1 over mus-2, and so on.
    for (deep, said) in [(3, "2/3 closed"), (4, "not counted")] {
        let mut w = World::default();
        w.closed(50, "epic", OLD).parent(50, 1);
        for n in 1..deep {
            w.closed(n, "task", OLD).parent(n, n + 1);
        }
        let s = w.claimed(deep).snapshot();
        has(&page(&s, 171, &Options::default()), said);
    }
}

#[test]
fn a_ready_task_past_the_servers_list_is_counted_as_not_read() {
    // The head of the longest chain, mus-5000, is ready, and the list stops before it.
    for (free, listed, unread) in [(600, 500, 400 + 101 + 7), (90, 60, 31 + 7)] {
        let mut w = World::default();
        for n in 1..=free {
            w.ready(n);
        }
        w.ready.truncate(listed);
        for n in 5000..=5008 {
            w.open(n);
        }
        // What nothing read explains: the head and the seven after it. mus-1 is read, and
        // says that it blocks the last.
        let mut s = w.chain(5000, 5008).blocks(1, 5008).snapshot();
        assert_eq!(answered(&mut s).not_read, unread);
        for cols in WIDTHS {
            let page = page(&s, cols, &Options::default());
            has(
                &page,
                &format!("links of {unread} of {} open tasks not read", free + 9),
            );
            // The most that may be: some of them may wait on what wasn't read.
            let said = format!("{} waiting may be ready", free - listed + 8);
            assert_eq!(page.contains(&said), listed == 500, "{page}");
            if cols != 100 && cols != 120 {
                // In the panel, or the text form.
                has(&page, "mus-1      unblocks 1+");
                has(&page, "a longer one may be unread");
            }
        }
    }
}

/// Past the 500 ready tasks the server lists, one is shown as waiting. The graph says so,
/// and where, also when every link was read through the epics (GitHub #952).
#[test]
fn ready_tasks_past_the_servers_list_are_said_to_be_missing_from_it() {
    let mut w = World::default();
    for epic in 0..4 {
        w.task(5000 + epic, &json!({ "kind": "epic" }));
    }
    // The first epic has 400 ready, 34 of them past the list, with one that waits on another
    // and one kept back by its parent; the next two have 100 and 34, listed; the last's 66
    // are all past it. mus-900 is past it too, and blocks what a claim does.
    let mut past = Vec::new();
    for (epic, first, tasks, listed) in [
        (5000, 1, 400, 366),
        (5001, 1001, 100, 100),
        (5002, 2001, 34, 34),
        (5003, 3001, 66, 0),
    ] {
        for n in first..first + tasks {
            w.open(n).parent(epic, n);
            if n < first + listed {
                w.ready.push(format!("mus-{n}"));
            } else {
                past.push(n);
            }
        }
    }
    w.open(800).parent(5000, 800).blocks(400, 800);
    w.task(810, &json!({ "defer_until": LATER }))
        .parent(5000, 810);
    w.open(811).parent(810, 811);
    w.open(900)
        .claimed(901)
        .open(902)
        .parent(5000, 900)
        .parent(5000, 901)
        .parent(5000, 902);
    w.blocks(900, 902).blocks(901, 902);
    assert_eq!((w.ready.len(), past.len()), (500, 100));
    let mut s = w.snapshot();
    assert_eq!(answered(&mut s).not_read, 0);
    for cols in WIDTHS {
        let whole = lines(&frame(&s, (cols, 2400), &Options::default()));
        hasnt(&whole, "links of");
        has(&whole, "101 waiting may be ready");
        has(&whole, "ready (the first 500)");
        // Where: in its band, in those with nothing drawn, and beside a task drawn.
        has(&whole, "34 ready?");
        has(&whole, "+66 open (66 ready?) in 1 more band");
        let row = whole.lines().find(|l| l.contains("◌ mus-900"));
        let row = row.expect("mus-900 is drawn").to_owned();
        let after = whole.lines().skip_while(|l| **l != row).take(2);
        has(&after.collect::<String>(), "ready?");
    }
    let pointed = Options {
        pointed: Some("mus-900".parse().unwrap()),
        ..Options::default()
    };
    let page = page(&s, 171, &pointed);
    has(&page, "may be ready, past those the ");
    has(&page, "server lists ");
}

/// One that the columns have no room for is counted in its band as it was marked.
#[test]
fn a_task_past_the_list_folded_for_room_is_still_said_to_be() {
    let mut w = World::default();
    // Its epic's graph has every link.
    w.task(5000, &json!({ "kind": "epic" }));
    for n in 1001..=1500 {
        w.ready(n).parent(5000, n);
    }
    for n in 1..=5 {
        w.closed(n, "task", RECENT).parent(5000, n);
    }
    // mus-6 follows five closed ones, so it is in the sixth column.
    w.open(6).open(7).claimed(8).chain(1, 7).blocks(8, 7);
    w.parent(5000, 6).parent(5000, 7).parent(5000, 8);
    let s = w.snapshot();
    let options = Options {
        hops: 6,
        ..Options::default()
    };
    for (cols, drawn) in [(400, true), (120, false)] {
        let whole = lines(&frame(&s, (cols, 1800), &options));
        has(&whole, "1 waiting may be ready");
        assert_eq!(whole.contains("◌ mus-6"), drawn, "{cols} columns");
        assert_eq!(whole.contains("1 ready?"), !drawn, "{cols} columns");
    }
}

/// A full list isn't a cut one while every waiting task says what it waits for, and a list
/// with room left has them all.
#[test]
fn a_ready_list_that_misses_nothing_says_nothing_of_it() {
    for (ready, waits, said) in [(500, true, false), (500, false, true), (499, false, false)] {
        let mut w = World::default();
        w.task(5000, &json!({ "kind": "epic" }));
        for n in 1..=ready {
            w.ready(n).parent(5000, n);
        }
        w.open(700).parent(5000, 700).closed(701, "task", OLD);
        w.blocks(if waits { 1 } else { 701 }, 700);
        let s = w.snapshot();
        for cols in WIDTHS {
            let page = page(&s, cols, &Options::default());
            assert_eq!(page.contains("1 waiting may be ready"), said, "{page}");
            assert_eq!(page.contains("(the first 500)"), ready == 500, "{page}");
        }
    }
}

/// With no graph read, what a waiting task waits for isn't known, so none is said to be ready.
#[test]
fn a_cut_ready_list_marks_no_task_before_the_links_are_read() {
    let mut w = World::default();
    for n in 1..=500 {
        w.ready(n);
    }
    w.open(700).blocks(1, 700);
    let mut s = w.snapshot();
    s.graph = None;
    for cols in WIDTHS {
        let page = page(&s, cols, &Options::default());
        has(&page, "(the first 500)");
        hasnt(&page, "may be ready");
        hasnt(&page, "ready?");
    }
}

/// Every key of the drawn graph is a click away at every width it is drawn at, `c` and `p`
/// among them, with the panel shown or not.
#[test]
fn every_key_of_the_drawn_graph_answers_a_click() {
    let s = fixture("graph");
    for cols in (100..=171).chain([240]) {
        for panel in [false, true] {
            let options = Options {
                panel,
                ..Options::default()
            };
            let frame = frame(&s, (cols, 40), &options);
            let row = lines(&frame).lines().last().unwrap().to_owned();
            for key in "+-cejkptrq13456".chars() {
                let there = frame.hot.iter().any(|(_, t)| *t == Target::Key(key));
                // From 150 columns the panel is always there.
                let wanted = key != 'p' || cols < 150;
                assert_eq!(there, wanted, "{key:?} at {cols}: {row}");
            }
        }
    }
}

/// A ready task past the most graphs read isn't missing when its open epic's graph, read
/// whole, has all that follows from it, whether or not the server's list has it.
#[test]
fn a_task_read_through_its_epic_is_not_counted_as_unread() {
    // Ten epics, each with 15 ready tasks that block one more: 160 graphs' worth.
    let mut w = World::default();
    for epic in 0..10 {
        w.task(1000 + epic, &json!({ "kind": "epic" }));
        for k in 1..=15 {
            let n = epic * 30 + k;
            w.ready(n).open(n + 15).blocks(n, n + 15);
            w.parent(1000 + epic, n).parent(1000 + epic, n + 15);
        }
    }
    for listed in [150, 20] {
        w.ready.truncate(listed);
        let (mut s, asked) = w.read();
        assert_eq!(asked.len(), GRAPH_ROOTS.min(10 + listed));
        assert_eq!(answered(&mut s).not_read, 0, "{listed} listed");
        for cols in WIDTHS {
            let page = page(&s, cols, &Options::default());
            hasnt(&page, "links of");
            hasnt(&page, "unblocks 1+");
            hasnt(&page, "a longer one may be unread");
        }
        // One of the epics cut for size: what is under it alone may be missing.
        let mut roots = answered(&mut s).roots.iter_mut();
        let epic = roots.find(|r| r.root.to_string() == "mus-1009").unwrap();
        epic.truncated = true;
        has(
            &page(&s, 171, &Options::default()),
            "links of 15 of 310 open tasks not read",
        );
    }
}

/// What a graph names over its root is not read by it: a blocker of an epic blocks others too.
#[test]
fn a_task_named_over_a_root_is_still_unread() {
    let mut w = World::default();
    w.task(1000, &json!({ "kind": "epic" })).ready(1).open(2);
    let mut s = w.blocks(1, 1000).blocks(1, 2).snapshot();
    let read = answered(&mut s);
    assert_eq!((read.roots.len(), read.not_read), (2, 0));
    // The epic's graph names mus-1, which it waits on, but not what else mus-1 blocks.
    read.roots.retain(|r| r.root.to_string() == "mus-1000");
    has(
        &page(&s, 171, &Options::default()),
        "links of 2 of 3 open tasks not read",
    );
}

/// An epic's graph follows what its tasks block too, though it isn't the epic's; and what
/// isn't read is out of the open tasks alone.
#[test]
fn a_task_an_epics_task_blocks_is_read_through_the_epic() {
    let mut w = World::default();
    w.task(1000, &json!({ "kind": "epic" }))
        .closed(1, "task", OLD);
    w.ready(2).ready(3).parent(1000, 1).blocks(1, 2);
    let mut s = w.snapshot();
    let roots = &mut answered(&mut s).roots;
    roots.retain(|r| r.root.to_string() == "mus-1000");
    has(
        &page(&s, 171, &Options::default()),
        "links of 1 of 3 open tasks not read",
    );
}

/// Only an open blocker, or a parent's deferral, says why a task the server doesn't list as
/// ready waits: not its epic, nor a task that has closed.
#[test]
fn a_closed_epic_or_blocker_explains_no_waiting_task() {
    for (blocked_by_closed, unread) in [(false, 31), (true, 32)] {
        let mut w = World::default();
        for n in 1..=90 {
            w.ready(n);
        }
        w.ready.truncate(60);
        w.closed(1000, "epic", OLD).closed(400, "task", OLD);
        w.open(500).open(501).blocks(500, 501);
        if blocked_by_closed {
            // The epic's closed task blocked mus-500, whose own links it doesn't have.
            w.parent(1000, 400).blocks(400, 500);
        } else {
            // mus-500 is the epic's own.
            w.parent(1000, 500);
        }
        let mut s = w.snapshot();
        assert_eq!(answered(&mut s).not_read, unread, "{blocked_by_closed}");
    }
}

#[test]
fn closed_epics_past_the_most_graphs_read_leave_no_links_unread() {
    let mut w = World::default();
    w.ready(1).open(2).blocks(1, 2);
    phases(&mut w, GRAPH_ROOTS + 50);
    let (mut s, asked) = w.read();
    assert_eq!(asked.len(), GRAPH_ROOTS);
    assert_eq!(answered(&mut s).not_read, 0);
    hasnt(&page(&s, 171, &Options::default()), "links of");
}

/// A closed epic's graph that was cut leaves the open work's figures whole, but not what is
/// said of a task with no epic: it may be one of that epic's.
#[test]
fn beside_a_cut_closed_epic_a_task_without_one_says_no_epic_read() {
    let mut w = World::default();
    w.ready(1).open(2).blocks(1, 2).closed(1000, "epic", OLD);
    for n in 1002..=1600 {
        w.closed(n, "task", OLD).parent(1000, n);
    }
    let s = w.snapshot();
    for cols in WIDTHS {
        let page = page(&s, cols, &Options::default());
        has(&page, "no epic read");
        hasnt(&page, "links of");
        hasnt(&page, "unblocks 1+");
    }
}

#[test]
fn a_task_kept_back_by_its_parents_deferral_is_not_unread() {
    let mut w = World::default();
    w.ready(1).task(2, &json!({ "defer_until": LATER }));
    let mut s = w.open(3).open(4).parent(2, 3).blocks(3, 4).snapshot();
    assert_eq!(answered(&mut s).not_read, 0);
    hasnt(&page(&s, 171, &Options::default()), "links of");
}

#[test]
fn a_closed_epic_is_read_again_only_when_its_own_tasks_change() {
    let mut w = World::default();
    phases(&mut w, 12);
    // The open phase, five of its ten tasks claimed.
    let last = 1000 + 12 * 20;
    w.task(last, &json!({ "kind": "epic" }));
    for n in last + 1..=last + 10 {
        if n <= last + 5 {
            w.claimed(n);
        } else {
            w.ready(n);
        }
        w.parent(last, n).blocks(n - 20, n);
    }
    let (mut s, _) = w.read();
    let first = answered(&mut s).clone();
    let again = |moved: usize| {
        let mut tasks = w.tasks.clone();
        let id = format!("mus-{moved}");
        let task = tasks.iter_mut().find(|t| t["id"] == id.as_str()).unwrap();
        task["rev"] = json!(4);
        let tasks: Vec<TaskView> = serde_json::from_value(tasks.into()).unwrap();
        let mut asked = Vec::new();
        frontier::read_with(
            |id, depth| {
                asked.push(id.to_string());
                Ok(w.graph(id, depth))
            },
            &tasks,
            &w.ready_ids(),
            NOW.parse().unwrap(),
            Some(&first),
        )
        .unwrap();
        asked
    };
    // A lease renewed: the claim's own graph and its epic's.
    let claim = last + 1;
    assert_eq!(
        again(claim),
        [format!("mus-{claim}"), format!("mus-{last}")]
    );
    // A closed task of the first phase: that epic's, and what follows from the task.
    let asked = again(1001);
    assert!(asked.contains(&"mus-1000".to_owned()), "{asked:?}");
    assert!(!asked.contains(&"mus-1020".to_owned()), "{asked:?}");
}

#[test]
fn a_waiting_task_names_the_open_blockers_it_waits_for() {
    // mus-3 waits on mus-2; that mus-1, closed, blocked it too is read only by chance.
    let mut w = World::default();
    w.closed(1, "task", RECENT).ready(2).open(3);
    let mut s = w.blocks(1, 3).blocks(2, 3).blocks(1, 2).snapshot();
    has(&page(&s, 80, &Options::default()), "after mus-2\n");
    has(&page(&s, 80, &Options::default()), "after mus-1\n");
    // The same when it was read.
    let link = json!({ "kind": "blocks", "from": "mus-1", "to": "mus-3" });
    let link = serde_json::from_value(link).unwrap();
    answered(&mut s).roots[0].links.push(link);
    hasnt(&page(&s, 80, &Options::default()), "after mus-1, mus-2");
    let options = Options {
        pointed: Some("mus-3".parse().unwrap()),
        ..Options::default()
    };
    has(&page(&s, 171, &options), "blocked by mus-2 ");
}

/// What the two ways to read a board must agree on: each open task's downstream count, the
/// critical path, the ranking, each band's closed count and that nothing is missing.
fn figures(s: &Snapshot) -> Vec<String> {
    let model = Model::new(s, s.taken_at, TimeZone::UTC);
    let f = frontier::frontier(&model, 2, false);
    let mut out = vec![
        format!("critical {:?}", f.critical),
        format!("unread {} of {}", f.unread, f.open),
        format!("cut {} epics {}", f.truncated, f.epics_known),
    ];
    let ranked = f.leverage.iter();
    out.extend(ranked.map(|(t, d, n)| format!("{} {d:?} unblocks {n}", t.id)));
    for band in f.bands.iter().chain(&f.elsewhere) {
        let epic = band.epic.map(|e| e.id.to_string());
        out.push(format!("{epic:?} {} {:?}", band.project, band.closed));
    }
    out.sort();
    out
}

/// On random boards, the projects' graphs give the figures the tasks' graphs give, and draw at
/// least the open tasks those draw.
#[test]
fn a_boards_figures_are_the_same_from_projects_as_from_tasks() {
    let mut state = 0x5eed_u64;
    let mut below = move |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(state >> 33).unwrap() % n
    };
    for case in 0..300 {
        let mut w = World::default();
        let mut closed = BTreeSet::new();
        let n = 16;
        // The tasks an open one blocks, or whose parent is deferred, aren't ready.
        let mut waits = BTreeSet::new();
        for from in 1..=n {
            if below(3) == 0 {
                closed.insert(from);
            }
            for to in from + 1..=n {
                if below(7) == 0 {
                    w.blocks(from, to);
                    if !closed.contains(&from) {
                        waits.insert(to);
                    }
                }
            }
        }
        for t in 1..=n {
            if closed.contains(&t) {
                w.closed(t, "task", if below(2) == 0 { RECENT } else { OLD });
            } else if waits.contains(&t) {
                w.open(t);
            } else if below(3) == 0 {
                w.claimed(t);
            } else {
                w.ready(t);
            }
            if below(3) > 0 {
                w.parent(100 + below(3), t);
            }
        }
        w.task(100, &json!({ "kind": "epic" }))
            .task(101, &json!({ "kind": "epic" }))
            .closed(102, "epic", OLD);
        let by_task = w.snapshot();
        let (by_project, asked) = w.read_projects(2, None);
        assert_eq!(asked, ["mus 2"]);
        assert_eq!(figures(&by_project), figures(&by_task), "board {case}");
    }
}

#[test]
fn a_projects_graph_is_read_again_only_when_it_or_one_it_is_linked_with_changed() {
    let mut w = World::default();
    // Two projects linked by a parent, and one on its own.
    w.task(1, &json!({ "kind": "epic" })).ready(2);
    let other = |w: &mut World, id: &str, rev: usize, status: &str| {
        w.open(900);
        let task = w.tasks.last_mut().unwrap();
        (task["id"], task["rev"], task["status"]) = (json!(id), json!(rev), json!(status));
        if status == "closed" {
            task["outcome"] = json!("done");
        }
    };
    other(&mut w, "uwb-1", 3, "open");
    other(&mut w, "gfs-1", 3, "open");
    w.links
        .push(("parent_of", "mus-1".to_owned(), "uwb-1".to_owned()));
    let (mut s, asked) = w.read_projects(2, None);
    assert_eq!(asked, ["gfs 2", "mus 2", "uwb 2"]);
    let first = answered(&mut s).clone();
    let again = |w: &World, hops| w.read_projects(hops, Some(&first)).1;
    assert_eq!(again(&w, 2), [""; 0]);
    // Fewer hops are in what was read; more are not.
    assert_eq!(again(&w, 1), [""; 0]);
    assert_eq!(again(&w, 3), ["gfs 3", "mus 3", "uwb 3"]);
    // A task of the project alone.
    let gfs = w.tasks.len() - 1;
    w.tasks[gfs]["rev"] = json!(4);
    assert_eq!(again(&w, 2), ["gfs 2"]);
    w.tasks[gfs]["rev"] = json!(3);
    // The last open task of a project under another's epic closes: that project is asked
    // for no more, and the epic is counted again.
    let uwb = gfs - 1;
    w.tasks[uwb]["rev"] = json!(4);
    w.tasks[uwb]["status"] = json!("closed");
    w.tasks[uwb]["outcome"] = json!("done");
    let (mut s, asked) = w.read_projects(2, Some(&first));
    assert_eq!(asked, ["mus 2"]);
    let mus = &answered(&mut s).projects[1];
    assert_eq!(mus.epics[&"mus-1".parse().unwrap()], (1, 1));
    // A new task.
    w.open(3);
    assert!(again(&w, 2).contains(&"mus 2".to_owned()));
}

/// Open tasks with these ids.
fn named(ids: &[&str]) -> World {
    let mut w = World::default();
    for id in ids {
        w.open(1);
        w.tasks.last_mut().unwrap()["id"] = json!(id);
    }
    w
}

/// The closed `web-1` blocked `app-1`, and is near no open work of its own project, so only
/// `app`'s graph has both.
#[test]
fn a_projects_graph_is_read_again_when_a_task_only_it_shares_changed() {
    let mut w = named(&["app-1", "web-1", "web-2"]);
    w.tasks[1]["status"] = json!("closed");
    w.tasks[1]["outcome"] = json!("done");
    w.links
        .push(("blocks", "web-1".to_owned(), "app-1".to_owned()));
    let mut first = w.read_projects(2, None).0;
    let first = answered(&mut first).clone();
    assert!(first.projects[1].others.is_empty());
    assert_eq!(w.read_projects(2, Some(&first)).1, [""; 0]);
    w.tasks[1]["rev"] = json!(4);
    assert_eq!(w.read_projects(2, Some(&first)).1, ["app 2", "web 2"]);
}

/// With no hops drawn a task still names its closed blockers, so one is asked for.
#[test]
fn a_projects_graph_is_asked_for_one_hop_at_least() {
    let mut w = World::default();
    let (mut s, asked) = w.ready(1).read_projects(0, None);
    assert_eq!(asked, ["mus 1"]);
    let first = answered(&mut s).clone();
    for hops in [0, 1] {
        assert_eq!(w.read_projects(hops, Some(&first)).1, [""; 0]);
    }
}

#[test]
fn an_epic_in_two_projects_graphs_is_counted_by_the_latest() {
    let mut w = named(&["uwb-1"]);
    w.task(1, &json!({ "kind": "epic" })).ready(2).parent(1, 2);
    w.links
        .push(("parent_of", "mus-1".to_owned(), "uwb-1".to_owned()));
    let mut s = w.read_projects(2, None).0;
    let epic: TaskId = "mus-1".parse().unwrap();
    for (latest, closed) in [(0, 1), (1, 0)] {
        let read = answered(&mut s);
        for (at, project) in read.projects.iter_mut().enumerate() {
            project.at = if at == latest { NOW } else { OLD }.parse().unwrap();
            // `mus` says that one is closed, `uwb` that none is.
            let count = u32::from(at == 0);
            assert_eq!(project.epics.insert(epic.clone(), (count, 2)), Some((0, 2)));
        }
        let said = format!("{:?} mus {:?}", Some("mus-1"), Some((closed, 2)));
        assert!(figures(&s).contains(&said), "{said} in {:?}", figures(&s));
        for project in &mut answered(&mut s).projects {
            project.epics.insert(epic.clone(), (0, 2));
        }
    }
}

/// A project the server fails for every time hides no other, before or after it, and what was
/// read of it stays.
#[test]
fn a_project_whose_read_keeps_failing_leaves_the_others_read() {
    let mut w = named(&["app-1", "gfs-1", "web-1"]);
    let pass = |w: &World, failing: &[&str], previous: Option<&GraphRead>| {
        let mut asked = Vec::new();
        let read = frontier::read_projects_with(
            |project, hops| {
                asked.push(project.to_string());
                if failing.contains(&project.as_str()) {
                    let slow = Problem::new(ExitCode::Busy, format!("{project} is slow")).unwrap();
                    return Err(ClientError::Server(slow));
                }
                Ok(w.project_graph(project, hops, 2048))
            },
            &w.tasks(),
            NOW.parse().unwrap(),
            2,
            previous,
            &mut Turns::once(),
        );
        (read, asked)
    };
    let names = |read: &GraphRead| -> Vec<String> {
        let read = read.projects.iter();
        read.map(|p| p.project.to_string()).collect()
    };
    let (first, asked) = pass(&w, &["app", "gfs"], None);
    let first = first.unwrap();
    assert_eq!(asked, ["app", "gfs", "web"]);
    assert_eq!((names(&first), first.not_read), (vec!["web".to_owned()], 2));
    assert_eq!(first.failure.as_deref(), Some("app is slow"));
    // Only those that failed are asked for again, and they don't cost `web` its next change.
    let (second, asked) = pass(&w, &["app"], Some(&first));
    let second = second.unwrap();
    assert_eq!(asked, ["app", "gfs"]);
    assert_eq!((names(&second).len(), second.not_read), (2, 1));
    let (whole, _) = pass(&w, &[], Some(&second));
    let whole = whole.unwrap();
    assert_eq!((whole.not_read, whole.failure.as_deref()), (0, None));
    for task in &mut w.tasks {
        task["rev"] = json!(4);
    }
    let (kept, asked) = pass(&w, &["app"], Some(&whole));
    let kept = kept.unwrap();
    assert_eq!(asked, ["app", "gfs", "web"]);
    assert_eq!((names(&kept).len(), kept.not_read), (3, 0));
    assert_eq!(kept.projects[2].revs.values().next().unwrap().get(), 4);
    // With every one failing and nothing read, the first is the answer.
    let (none, asked) = pass(&w, &["app", "gfs", "web"], None);
    assert_eq!(asked.len(), 3);
    let Err(ClientError::Server(problem)) = none else {
        panic!("{none:?}");
    };
    assert_eq!(problem.detail(), "app is slow");
}

/// When the server doesn't answer at all, it isn't asked for each of the rest.
#[test]
fn with_no_answer_from_the_server_no_more_projects_are_asked_for() {
    let w = named(&["app-1", "web-1"]);
    let mut asked = 0;
    let read = frontier::read_projects_with(
        |_, _| {
            asked += 1;
            Err(ClientError::Broken {
                server: "http://127.0.0.1:1".parse().unwrap(),
                source: std::io::ErrorKind::ConnectionReset.into(),
            })
        },
        &w.tasks(),
        NOW.parse().unwrap(),
        2,
        None,
        &mut Turns::once(),
    );
    assert!(read.is_err());
    assert_eq!(asked, 1);
}

/// An older server has no project's graph: it is asked for one again only when a task's graph
/// has to be read anyway, and once it has the route the projects' are read.
#[test]
fn an_older_servers_still_board_costs_no_request() {
    let mut w = pairs(2);
    let pass = |w: &World, older: bool, previous: Option<&GraphRead>| {
        let asked = std::cell::RefCell::new(Vec::new());
        let mut s = w.snapshot();
        s.graph = None;
        let read = frontier::read_either_with(
            |project, hops| {
                asked.borrow_mut().push(project.to_string());
                if older {
                    let none = Problem::new(ExitCode::NotFound, "no such route").unwrap();
                    return Err(ClientError::Server(none));
                }
                Ok(w.project_graph(project, hops, 2048))
            },
            |id, depth| {
                asked.borrow_mut().push(id.to_string());
                Ok(w.graph(id, depth))
            },
            &s,
            2,
            previous,
            &mut Turns::once(),
        );
        (read.unwrap(), asked.into_inner())
    };
    let (first, asked) = pass(&w, true, None);
    assert_eq!(asked, ["mus", "mus-1", "mus-2"]);
    let (still, asked) = pass(&w, true, Some(&first));
    assert_eq!(asked, [""; 0]);
    assert_eq!(still, first);
    w.tasks[0]["rev"] = json!(4);
    let (moved, asked) = pass(&w, true, Some(&still));
    assert_eq!((asked.len(), asked[0].as_str()), (2, "mus"));
    w.tasks[0]["rev"] = json!(5);
    let (updated, asked) = pass(&w, false, Some(&moved));
    assert_eq!(asked, ["mus"]);
    assert_eq!((updated.projects.len(), updated.roots.len()), (1, 0));
}

/// `app-1` blocks `web-1`. A change of `app-1` has both read again: when only the first read
/// succeeds, the next pass asks for the other, though nothing has moved since.
#[test]
fn a_projects_graph_kept_after_a_failure_is_asked_for_again() {
    let mut w = named(&["app-1", "web-1"]);
    w.links
        .push(("blocks", "app-1".to_owned(), "web-1".to_owned()));
    let pass = |w: &World, answers: usize, previous: Option<&GraphRead>| {
        let mut asked = Vec::new();
        let read = frontier::read_projects_with(
            |project, hops| {
                asked.push(project.to_string());
                if asked.len() > answers {
                    let busy = Problem::new(ExitCode::Busy, "busy").unwrap();
                    return Err(ClientError::Server(busy));
                }
                Ok(w.project_graph(project, hops, 2048))
            },
            &w.tasks(),
            NOW.parse().unwrap(),
            2,
            previous,
            &mut Turns::once(),
        );
        (read.unwrap(), asked)
    };
    let (first, _) = pass(&w, 2, None);
    w.tasks[0]["rev"] = json!(4);
    let (half, asked) = pass(&w, 1, Some(&first));
    assert_eq!(asked, ["app", "web"]);
    assert_eq!(half.failure.as_deref(), Some("busy"));
    assert_eq!((half.projects.len(), half.not_read), (2, 0));
    let (whole, asked) = pass(&w, 2, Some(&half));
    assert!(asked.contains(&"web".to_owned()), "{asked:?}");
    assert_eq!(whole.failure, None);
    assert_eq!(pass(&w, 2, Some(&whole)).1, [""; 0]);
}

#[test]
fn what_a_projects_graph_left_out_or_a_failure_lost_is_said() {
    let w = pairs(4);
    let mut s = w.read_projects(2, None).0;
    let read = |most: Option<usize>, previous: Option<&GraphRead>| {
        frontier::read_projects_with(
            |project, hops| {
                most.map(|most| w.project_graph(project, hops, most))
                    .ok_or_else(|| {
                        let gone = Problem::new(ExitCode::Internal, "store gone").unwrap();
                        ClientError::Server(gone)
                    })
            },
            &w.tasks(),
            NOW.parse().unwrap(),
            2,
            previous,
            &mut Turns::once(),
        )
    };
    // Cut to the first two open tasks and what is near them.
    s.graph = Some(Answer::of(read(Some(2), None)));
    assert!(answered(&mut s).not_read > 0);
    for cols in WIDTHS {
        let page = page(&s, cols, &Options::default());
        has(&page, "of 8 open tasks not read");
        has(&page, "a large graph was cut short");
    }
    // With nothing read before, the failure is the answer; with something, it is kept.
    assert!(read(None, None).is_err());
    let mut whole = read(Some(100), None).unwrap();
    assert_eq!(whole.not_read, 0);
    whole.projects[0].revs.clear();
    let kept = read(None, Some(&whole)).unwrap();
    assert_eq!(kept.projects, whole.projects);
    assert_eq!(kept.failure.as_deref(), Some("store gone"));
    s.graph = Some(Answer::Answered(kept));
    has(&page(&s, 171, &Options::default()), "links as of 17:42");
}

#[test]
fn closed_work_that_was_left_out_is_said_and_qualifies_no_count() {
    let mut w = World::default();
    let mut s = w
        .ready(1)
        .open(2)
        .open(3)
        .chain(1, 3)
        .read_projects(2, None)
        .0;
    answered(&mut s).projects[0].closed_truncated = true;
    for cols in WIDTHS {
        let page = page(&s, cols, &Options::default());
        has(&page, "some closed work not read");
        has(&page, "unblocks 2");
        hasnt(&page, "unblocks 2+");
        hasnt(&page, "no epic read");
    }
}

/// Passes over a board's projects as the view's reader makes them, on a clock that only the
/// reads move.
struct Reader {
    now: Rc<Cell<Instant>>,
    turns: Turns<Box<dyn FnMut() -> Instant>>,
    /// The last pass that read anything.
    kept: Option<GraphRead>,
}

impl Reader {
    fn new() -> Self {
        let now = Rc::new(Cell::new(Instant::now()));
        let clock = Rc::clone(&now);
        Self {
            now,
            turns: Turns::new(Box::new(move || clock.get())),
            kept: None,
        }
    }

    /// One pass over `w`, where a read of a project's graph takes as many seconds as `of` it
    /// says, and fails as it says: the projects asked for, and the seconds the pass took.
    fn pass(
        &mut self,
        w: &World,
        of: impl Fn(&str) -> (u64, Option<ClientError>),
    ) -> (Vec<String>, u64) {
        let mut asked = Vec::new();
        let began = self.now.get();
        let read = frontier::read_projects_with(
            |project, hops| {
                asked.push(project.to_string());
                let (secs, failure) = of(project.as_str());
                self.now.set(self.now.get() + Duration::from_secs(secs));
                match failure {
                    Some(failure) => Err(failure),
                    None => Ok(w.project_graph(project, hops, 2048)),
                }
            },
            &w.tasks(),
            NOW.parse().unwrap(),
            2,
            self.kept.as_ref(),
            &mut self.turns,
        );
        if let Ok(read) = read {
            self.kept = Some(read);
        }
        (asked, (self.now.get() - began).as_secs())
    }

    fn kept(&self) -> &GraphRead {
        self.kept.as_ref().expect("a pass that read something")
    }
}

/// What the server answers a read that ran out of the store's time.
fn timed_out() -> ClientError {
    let problem = Problem::new(ExitCode::Unreachable, "database unavailable").unwrap();
    ClientError::Server(problem)
}

/// With every read timing out, a pass ends once they have taken 6 s, and the passes go round
/// the projects, though none of them reads anything.
#[test]
fn every_project_is_asked_in_turn_when_every_read_times_out() {
    let w = named(&[
        "api-1", "app-1", "cli-1", "doc-1", "gfs-1", "ops-1", "uwb-1", "web-1",
    ]);
    let mut reader = Reader::new();
    for want in [
        ["api", "app", "cli"],
        ["doc", "gfs", "ops"],
        ["uwb", "web", "api"],
        ["app", "cli", "doc"],
    ] {
        let (asked, secs) = reader.pass(&w, |_| (2, Some(timed_out())));
        assert_eq!((asked, secs), (want.map(str::to_owned).to_vec(), 6));
        assert_eq!(reader.kept, None);
    }
}

/// A slow project that fails hides no other: the rest are read in the same pass while it
/// leaves time, however long they take, and in the next when it doesn't.
#[test]
fn a_slow_project_hides_no_other() {
    let w = named(&["app-1", "gfs-1", "web-1"]);
    let slow = |secs: u64| {
        move |project: &str| match project {
            "app" => (secs, Some(timed_out())),
            _ => (4, None),
        }
    };
    let mut reader = Reader::new();
    let (asked, _) = reader.pass(&w, slow(2));
    assert_eq!(asked, ["app", "gfs", "web"]);
    assert_eq!(reader.kept().not_read, 1);

    let mut reader = Reader::new();
    let (asked, secs) = reader.pass(&w, slow(9));
    assert_eq!((asked, secs), (vec!["app".to_owned()], 9));
    let (asked, _) = reader.pass(&w, slow(9));
    assert_eq!(asked, ["gfs", "web", "app"]);
    assert_eq!(reader.kept().not_read, 1);
    // Those read stand, so only the slow one is asked for.
    assert_eq!(reader.pass(&w, slow(9)).0, ["app"]);
}

/// What a pass doesn't reach is counted as not read, or keeps what was read of it under the
/// failure's line, and the next pass asks for it first.
#[test]
fn what_a_pass_does_not_reach_is_said_and_asked_for_first() {
    let mut w = named(&["api-1", "app-1", "cli-1", "doc-1", "gfs-1"]);
    let page_of = |w: &World, read: &GraphRead| {
        let mut s = Snapshot::empty(NOW.parse().unwrap());
        s.answered_at = Some(s.taken_at);
        s.tasks = w.tasks();
        s.graph = Some(Answer::Answered(read.clone()));
        page(&s, 171, &Options::default())
    };
    let names = |read: &GraphRead| -> Vec<String> {
        let read = read.projects.iter();
        read.map(|p| p.project.to_string()).collect()
    };
    let all = ["api", "app", "cli", "doc", "gfs"];
    let mut reader = Reader::new();
    let (asked, _) = reader.pass(&w, |p| (2, (p != "api").then(timed_out)));
    assert_eq!(asked, ["api", "app", "cli", "doc"]);
    assert_eq!(reader.kept().not_read, 4);
    has(
        &page_of(&w, reader.kept()),
        "links of 4 of 5 open tasks not read",
    );
    // The one left out is first, and the read keeps the projects by key.
    let (asked, _) = reader.pass(&w, |_| (2, None));
    assert_eq!(asked, ["gfs", "app", "cli", "doc"]);
    assert_eq!(
        (names(reader.kept()), reader.kept().not_read),
        (all.map(str::to_owned).to_vec(), 0)
    );

    for task in &mut w.tasks {
        task["rev"] = json!(4);
    }
    let (asked, _) = reader.pass(&w, |_| (2, Some(timed_out())));
    assert_eq!(asked, ["api", "app", "cli"]);
    assert_eq!((names(reader.kept()).len(), reader.kept().not_read), (5, 0));
    has(
        &page_of(&w, reader.kept()),
        "links as of 17:42: database unavailable",
    );
    let (asked, _) = reader.pass(&w, |_| (2, None));
    assert_eq!(asked, ["doc", "gfs", "api", "app", "cli"]);
    assert_eq!(reader.kept().failure, None);
}

/// With no answer at all a pass asks no more, and the next begins with the project after.
#[test]
fn after_no_answer_the_next_pass_begins_with_the_project_after() {
    let w = named(&["app-1", "gfs-1", "web-1"]);
    let hangs = |project: &str| {
        let none = || ClientError::Broken {
            server: "http://127.0.0.1:1".parse().unwrap(),
            source: std::io::ErrorKind::TimedOut.into(),
        };
        (5, (project == "app").then(none))
    };
    let mut reader = Reader::new();
    assert_eq!(reader.pass(&w, hangs).0, ["app"]);
    assert_eq!(reader.pass(&w, hangs).0, ["gfs", "web", "app"]);
    assert_eq!(reader.kept().not_read, 1);
}

/// When the project a pass would begin with has no open work left, it begins with the one after.
#[test]
fn a_turn_whose_project_is_gone_goes_to_the_one_after() {
    let mut w = named(&["api-1", "app-1", "cli-1", "doc-1", "gfs-1"]);
    let mut reader = Reader::new();
    let (asked, _) = reader.pass(&w, |_| (2, Some(timed_out())));
    assert_eq!(asked, ["api", "app", "cli"]);
    w.tasks.retain(|task| task["id"] != "doc-1");
    let (asked, _) = reader.pass(&w, |_| (2, Some(timed_out())));
    assert_eq!(asked, ["gfs", "api", "app"]);
}
