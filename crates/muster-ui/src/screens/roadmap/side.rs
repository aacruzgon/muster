//! What follows from an open plan, beside it: the way back to the other projects' roadmaps, where
//! the workers are, what an agent would take next, the drift, and what has changed since your last
//! look. The narrow form has the same under the plan.

use std::collections::{BTreeMap, BTreeSet};

use muster_core::{AgentId, DriftKind, ProjectKey, TaskId};

use super::super::lines::{Line, cells};
use super::super::team;
use super::plan::{bar, kind_name, standing};
use super::{Open, Options, Page, Row, date, ink_of};
use crate::canvas::{Pen, Plan, Target};
use crate::focus::agent_view;
use crate::graphic::{Graphic, Rung};
use crate::model::Display;
use crate::roadmaps::{self, Entry, Tree};
use crate::theme::Ink;
use crate::words::counted;

/// How many of the next tasks are listed before the rest are counted.
const NEXT: usize = 5;

/// How many projects are listed beside an open plan.
const PROJECTS: usize = 8;

/// The sections, in the form's order.
pub(super) fn lines(page: &mut Page<'_, '_>, open: &Open<'_>, options: &Options) {
    let is_now = options.at.is_none();
    if page.narrow {
        next(page, open, options);
        drift(page, open);
        if is_now {
            changed(page, open);
            focus(page, open);
        }
        projects(page, open);
        return;
    }
    projects(page, open);
    if is_now {
        focus(page, open);
    }
    next(page, open, options);
    drift(page, open);
    if is_now {
        changed(page, open);
    }
    legend(page);
}

/// The way back to the list, and in the wide form each project, a click away. With one project
/// there is no list.
fn projects(page: &mut Page<'_, '_>, open: &Open<'_>) {
    let m = page.m;
    let n = m.snapshot.projects.len();
    if n < 2 {
        return;
    }
    page.blank();
    let words = if page.narrow {
        format!("‹ all {n} roadmaps")
    } else {
        "‹ all roadmaps".to_owned()
    };
    let mut line = Line::default()
        .put(0, page.w, words, Pen::bold(Ink::Fg))
        .then(page.w, "  esc, or a click", Pen::new(Ink::Fg3));
    line.target = Some(Target::Plan(Plan::List));
    page.push(line);
    if page.narrow {
        return;
    }
    let entries = roadmaps::entries(m);
    let wide = entries.iter().map(|e| cells(&e.project.key.to_string()));
    let keys = wide.max().unwrap_or(0).min(12);
    for entry in entries.iter().take(PROJECTS) {
        let here = entry.project.key == open.project.key;
        let line = project(page, entry, here, keys);
        page.row(Row::Project(entry.project.key.clone()), [line]);
    }
    if entries.len() > PROJECTS {
        let more = entries.len() - PROJECTS;
        let mut line = Line::default().put(2, page.w, format!("+ {more} more"), Pen::new(Ink::Fg3));
        line.target = Some(Target::Plan(Plan::List));
        page.push(line);
    }
    page.blank();
}

/// A project's line: where it is, what is in flight and what is on you.
fn project(page: &Page<'_, '_>, entry: &Entry<'_>, here: bool, keys: u16) -> Line {
    let (m, w) = (page.m, page.w);
    let pen = if here {
        Pen::bold(Ink::Fg)
    } else {
        Pen::new(Ink::Fg2)
    };
    let at = keys + 2;
    let view = entry.view();
    let words = match view {
        _ if !entry.has_roadmap() => "no roadmap".to_owned(),
        Some(view) => standing(view),
        None => "not read yet".to_owned(),
    };
    // The list says since when it is old, and why.
    let is_old = entry.read.is_some_and(|read| read.failure.is_some());
    let (words, words_pen) = match (is_old, here) {
        (false, _) => (words, pen),
        (true, true) => (format!("▲ {words}"), Pen::bold(Ink::Warn)),
        (true, false) => (format!("▲ {words}"), Pen::new(Ink::Warn)),
    };
    let end = match view {
        _ if !entry.has_roadmap() => format!("{} open", entry.open(m.snapshot)),
        _ if entry.paused() => "paused".to_owned(),
        Some(view) if view.in_flight > 0 => format!("{} in flight", view.in_flight),
        _ => String::new(),
    };
    let asks = view.map_or(0, |v| v.on_person);
    let asks = (asks > 0).then(|| format!("◆ {asks}"));
    // The words have the room that is left of what is at the right, and a space between.
    let taken = cells(&end) + asks.as_ref().map_or(0, |asks| cells(asks) + 2);
    let right = w.saturating_sub(taken);
    let mut line = Line::default()
        .put(0, keys, entry.project.key.to_string(), pen)
        .put(at, right.saturating_sub(at + 1), words, words_pen)
        .right(w, end, Pen::new(Ink::Fg2));
    if let Some(asks) = asks {
        let target = Target::Plan(Plan::OnYou(entry.project.key.clone()));
        line = line
            .put(right, cells(&asks), asks, Pen::bold(Ink::You))
            .hot(target);
    }
    line.band = here.then_some(Ink::Panel);
    line
}

/// The workers of one orchestrator at one epic.
struct At<'a> {
    epic: Option<&'a TaskId>,
    title: String,
    phase: String,
    workers: BTreeSet<&'a AgentId>,
}

/// A phase's title up to its colon: `Phase 2` of `Phase 2: every gateway`.
fn short(title: &str) -> &str {
    title.split(':').next().unwrap_or(title)
}

/// Where the workers of each orchestrator hold claims, in plan order: worked out from the claims,
/// so it is never out of date. What is unplaced comes last.
fn places<'a>(
    page: &Page<'a, '_>,
    tree: &Tree<'a>,
    key: &ProjectKey,
) -> BTreeMap<Option<&'a AgentId>, Vec<At<'a>>> {
    let m = page.m;
    let mut out: BTreeMap<Option<&AgentId>, Vec<At<'_>>> = BTreeMap::new();
    let team = m.team.projects.iter().find(|t| t.key == *key);
    for work in team.into_iter().flat_map(|t| &t.holding) {
        let agent = &work.member.agent;
        let orchestrator = agent_view(m.snapshot, agent).and_then(|a| a.orchestrator.as_ref());
        let task = m.snapshot.tasks.iter().find(|t| t.id == work.task);
        // An audit is at the epic of the task it serves.
        let home = task.and_then(|t| t.serves.as_ref()).map(|s| &s.task);
        let home = home.unwrap_or(&work.task);
        let epic = tree.epic(home);
        let id = epic.map(|e| &e.id);
        let places = out.entry(orchestrator).or_default();
        if let Some(at) = places.iter_mut().find(|at| at.epic == id) {
            at.workers.insert(agent);
            continue;
        }
        let phase = tree.phase(home).filter(|p| Some(&p.id) != id);
        places.push(At {
            epic: id,
            title: epic.map_or("unplaced", |e| e.title.as_str()).to_owned(),
            phase: phase.map_or_else(String::new, |p| short(p.title.as_str()).to_owned()),
            workers: BTreeSet::from([agent]),
        });
    }
    let order: BTreeMap<&TaskId, usize> = tree
        .view
        .nodes
        .iter()
        .enumerate()
        .map(|(at, n)| (&n.id, at))
        .collect();
    for places in out.values_mut() {
        places.sort_by_key(|at| {
            at.epic
                .and_then(|id| order.get(id).copied())
                .unwrap_or(usize::MAX)
        });
    }
    out
}

fn focus(page: &mut Page<'_, '_>, open: &Open<'_>) {
    let Some(tree) = &open.now else {
        return;
    };
    page.blank();
    page.section("FOCUS", "where its workers are");
    let places = places(page, tree, &open.project.key);
    if places.is_empty() {
        page.text(0, "no worker holds a task of it", Pen::new(Ink::Fg3));
    }
    let (m, w) = (page.m, page.w);
    for (orchestrator, places) in places {
        let (name, ink) = match orchestrator {
            Some(agent) => {
                let live = m
                    .team
                    .orchestrator(agent)
                    .is_some_and(|o| o.member.live(m.now));
                (agent.to_string(), if live { Ink::Agent } else { Ink::Fg2 })
            }
            None => ("no orchestrator recorded".to_owned(), Ink::Fg3),
        };
        page.text(0, name, Pen::new(ink));
        for at in places {
            let workers = counted(at.workers.len(), "worker");
            let end = if at.phase.is_empty() {
                workers
            } else {
                format!("{workers} · {}", at.phase)
            };
            let to = w.saturating_sub(cells(&end) + 1);
            let line = Line::default()
                .put(2, to.saturating_sub(2), at.title, Pen::new(Ink::Fg))
                .right(w, end, Pen::new(Ink::Fg2));
            match at.epic {
                Some(epic) => page.row(Row::Task(epic.clone()), [line]),
                None => page.push(line),
            }
        }
    }
}

/// What an agent that asks for work in plan order would take, the first first.
fn next(page: &mut Page<'_, '_>, open: &Open<'_>, options: &Options) {
    let Some(tree) = &open.tree else {
        return;
    };
    page.blank();
    let when = if options.at.is_some() {
        "ready then, in plan order"
    } else {
        "ready, in plan order"
    };
    page.section("NEXT", when);
    let all = &tree.view.next;
    if all.is_empty() {
        page.text(0, "nothing is ready", Pen::new(Ink::Fg3));
    }
    let w = page.w;
    let shown = if options.expand { all.len() } else { NEXT };
    for task in all.iter().take(shown) {
        let id = task.id.to_string();
        let place = tree.phase(&task.id);
        let place = place.map_or("unplaced", |p| short(p.title.as_str()));
        let to = w.saturating_sub(cells(place) + 1);
        let line = Line::default()
            .put(0, 1, "○", Pen::bold(Ink::Fg))
            .put(2, cells(&id), id, Pen::bold(Ink::Fg))
            .then(to, format!(" {}", task.title.as_str()), Pen::new(Ink::Fg))
            .right(w, place, Pen::new(Ink::Fg3));
        page.row(Row::Task(task.id.clone()), [line]);
    }
    if all.len() > shown {
        let said = format!("+ {} more  e", all.len() - shown);
        let line = Line::default().put(2, w, said, Pen::new(Ink::Fg3));
        page.row(Row::Rest, [line]);
    }
}

/// A count, what it is of, and the tasks it counts as far as they fit.
fn kind_line(w: u16, n: usize, what: &str, ids: &[&TaskId], ink: Ink) -> Line {
    let head = format!("{n} {what}");
    let line = Line::default().put(0, w, head, Pen::new(ink));
    let mut words: Vec<String> = ids.iter().map(ToString::to_string).collect();
    let all = words.len();
    while !words.is_empty() {
        let more = all - words.len();
        let mut said = words.join(" ");
        if more > 0 {
            said = format!("{said} +{more}");
        }
        if line.fits(w, &said) {
            return line.right(w, said, Pen::new(Ink::Fg3));
        }
        words.pop();
    }
    line
}

/// Where the plan and the work disagree, a line a kind. It is the orchestrator's to fix, so it is
/// gray, and never in "needs you".
fn drift(page: &mut Page<'_, '_>, open: &Open<'_>) {
    let Some(tree) = &open.tree else {
        return;
    };
    page.blank();
    page.section("DRIFT", "plan and work disagree").target = Some(Target::Key('d'));
    let counts = &tree.view.drift_counts;
    for count in counts {
        let of = tree.view.drift.iter().filter(|d| d.kind == count.kind);
        let ids: Vec<&TaskId> = of.map(|d| &d.task).collect();
        let n = usize::try_from(count.count).unwrap_or(usize::MAX);
        let ink = if count.kind == DriftKind::Stale {
            Ink::Warn
        } else {
            Ink::Fg
        };
        let line = kind_line(page.w, n, &kind_name(&count.kind), &ids, ink);
        page.row(Row::Drift, [line]);
    }
    let said = if counts.is_empty() {
        "none: they agree"
    } else {
        "none of the other kinds"
    };
    page.text(0, said, Pen::new(Ink::Fg3));
}

/// What has changed in the plan since the time the section names, a line a kind.
fn changed(page: &mut Page<'_, '_>, open: &Open<'_>) {
    let (Some(tree), Some(read)) = (&open.now, open.read) else {
        return;
    };
    let m = page.m;
    page.blank();
    let since = tree.view.since;
    let since = since.map_or_else(String::new, |at| format!("since {}", team::when(m, at)));
    page.section("CHANGED", &since).target = Some(Target::Key('c'));
    if read.no_changes.is_some() {
        page.text(0, "not known: c says why", Pen::new(Ink::Warn));
        return;
    }
    let changes = &tree.view.changes;
    let mut kinds: Vec<&muster_api::Growing<muster_core::PlanChangeKind>> = Vec::new();
    for change in changes {
        if !kinds.contains(&&change.kind) {
            kinds.push(&change.kind);
        }
    }
    for kind in kinds {
        let of = changes.iter().filter(|c| c.kind == *kind);
        let ids: Vec<&TaskId> = of.map(|c| &c.id).collect();
        let line = kind_line(page.w, ids.len(), &kind.to_string(), &ids, Ink::Fg);
        page.row(Row::Changed, [line]);
    }
    if changes.is_empty() {
        page.text(0, "nothing since then", Pen::new(Ink::Fg3));
    }
}

fn legend(page: &mut Page<'_, '_>) {
    page.blank();
    page.section("LEGEND", "");
    let half = page.w / 2;
    for pair in [
        [Display::Closed, Display::Waiting],
        [Display::Claimed, Display::Deferred],
        [Display::Ready, Display::OnYou],
    ] {
        let mut line = Line::default();
        for (display, at) in pair.into_iter().zip([0, half]) {
            let what = match display {
                Display::Waiting => "waits on a task",
                Display::Deferred => "later, or deferred",
                other => other.name(),
            };
            line = line
                .put(
                    at,
                    1,
                    display.glyph().to_string(),
                    Pen::new(ink_of(display)),
                )
                .put(at + 2, half.saturating_sub(3), what, Pen::new(Ink::Fg3));
        }
        page.push(line);
    }
    let sample = muster_api::ProgressView {
        done: 9,
        dropped: 3,
        open: 6,
        held: 2,
        cut: false,
        added: None,
    };
    let room = page.w.saturating_sub(10);
    let bars = Line::default()
        .put(10, room, "done  dropped  held  open", Pen::new(Ink::Fg3))
        .mark(0, 8, bar(&sample));
    page.push(bars);
    let rungs = vec![
        Rung::Done,
        Rung::Done,
        Rung::Current,
        Rung::Todo,
        Rung::Todo,
    ];
    let steps = Line::default()
        .put(10, room, "the steps of its run", Pen::new(Ink::Fg3))
        .mark(0, 5, Graphic::Ladder { rungs });
    page.push(steps);
    let gates = Line::default().put(0, 3, "▬ ▭", Pen::new(Ink::Fg2)).put(
        10,
        room,
        "a gate passed, or not",
        Pen::new(Ink::Fg3),
    );
    page.push(gates);
    let today = format!(
        "[ ]  the plan of another day, {} now",
        date(page.m, page.m.now)
    );
    page.text(0, today, Pen::new(Ink::Fg3));
}
