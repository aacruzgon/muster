//! An open plan, in order: a spine that carries the phases from top to bottom, each gate a bar
//! across it, the current phase open and the others a line each. And, shown alone, where the plan
//! and the work disagree, and what has changed in it.
//!
//! Each part is drawn for the wide form, whose step, holder and state have columns of their own,
//! and for the narrow one, where they are a few words at the right.

use std::collections::BTreeSet;

use jiff::Timestamp;
use muster::commands::roadmap::{about, drift_cure, drift_name, where_to};
use muster::commands::shared::format::who;
use muster_api::{DriftView, Growing, ProgressView, RoadmapNodeView};
use muster_core::{
    BlockedOn, DisplayStatus, DriftKind, Outcome, PhaseState, Status, TaskId, readable,
};

use super::super::agents::lease_words;
use super::super::lines::{Line, cells, folded};
use super::super::team;
use super::{Alone, Open, Options, Page, Row, date, ink_of, unread, warnings};
use crate::canvas::{Pen, Plan, Target};
use crate::graphic::{Graphic, Tone};
use crate::markdown::{flat, wrap_plain};
use crate::model::{Attention, DeferralForm, Display, short};
use crate::roadmaps::{Asked, Tree, is_epic, since_what};
use crate::runs;
use crate::theme::Ink;
use crate::words::counted;

/// How many of an epic's waiting tasks are listed before the rest are counted.
const WAITING: usize = 2;

/// How many unplaced tasks are listed before the rest are counted.
const UNPLACED: usize = 10;

/// How many levels of epics in epics are drawn a step further in.
const LEVELS: u16 = 6;

/// Where a phase's id is, right of the spine.
const INDENT: u16 = 4;

/// The wide form's columns.
#[derive(Debug, Clone, Copy)]
struct Columns {
    /// Where the step is, and a phase's state.
    step: u16,
    /// Where the holder is, and the bars; none where there is no room for it.
    held: Option<u16>,
}

impl Columns {
    const fn new(w: u16) -> Self {
        if w >= 110 {
            Self {
                step: w - 65,
                held: Some(w - 45),
            }
        } else {
            Self {
                step: w.saturating_sub(46),
                held: None,
            }
        }
    }
}

/// The plan's lines, or those of what is shown alone.
pub(super) fn lines(page: &mut Page<'_, '_>, open: &Open<'_>, options: &Options) {
    head(page, open, options);
    if let Some((why, ink)) = unread(page.m.snapshot) {
        page.wrapped(0, &why, Pen::new(ink));
        return;
    }
    let Some(read) = open.shown else {
        page.text(0, "the roadmap isn't read yet", Pen::new(Ink::Fg3));
        return;
    };
    for warning in warnings(page.m, read) {
        page.wrapped(0, &warning, Pen::new(Ink::Warn));
    }
    if read.view.as_ref().is_some_and(|v| v.root.is_none()) {
        no_roadmap(page, open, options);
        return;
    }
    let Some(tree) = &open.tree else {
        if read.view.is_some() {
            page.text(0, "reading the plan", Pen::new(Ink::Fg3));
        }
        return;
    };
    match options.alone {
        Alone::Nothing => whole(page, open, tree, options),
        Alone::Drift => drift(page, tree),
        Alone::Changed => changed(page, open, tree),
    }
}

/// What the plan is of, and of when.
fn head(page: &mut Page<'_, '_>, open: &Open<'_>, options: &Options) {
    let (m, w) = (page.m, page.w);
    if let Some(at) = options.at {
        // The days are UTC's, as `--at` takes them, and the other dates here are yours.
        let mut said = format!(" as of {} 00:00 UTC", date(m, at));
        if !page.narrow {
            said.push_str(", from the tasks' events");
        }
        let mut line = Line::default().put(0, w, said, Pen::bold(Ink::Agent));
        for (words, key) in [("[ a day back", '['), ("] a day on", ']')] {
            line = line.then(w, "   ", Pen::new(Ink::Agent));
            line = line
                .then(w, words, Pen::new(Ink::Agent))
                .hot(Target::Key(key));
        }
        line.band = Some(Ink::AgentBg);
        page.push(line);
    }
    let key = open.project.key.to_string();
    if page.narrow {
        let mut words = vec![key];
        let view = open.shown.and_then(|r| r.view.as_ref());
        if let Some(view) = view {
            words.extend(view.root.is_some().then(|| standing(view)));
            for (n, what) in [(view.in_flight, "in flight"), (view.on_person, "on you")] {
                words.extend((n > 0).then(|| format!("{n} {what}")));
            }
            let unplaced = of_kind(view, DriftKind::Unplaced);
            words.extend((unplaced > 0).then(|| format!("{unplaced} unplaced")));
        }
        page.wrapped(0, &words.join(" · "), Pen::new(Ink::Fg));
        page.blank();
        return;
    }
    let what = match options.alone {
        Alone::Nothing => " the plan, in order",
        Alone::Drift => " where the plan and the work disagree",
        Alone::Changed => " what has changed in the plan",
    };
    let mut line = Line::default()
        .put(0, w, key.to_uppercase(), Pen::bold(Ink::Fg2))
        .then(w, what, Pen::new(Ink::Fg3));
    if options.alone == Alone::Nothing && open.tree.is_some() {
        let cols = Columns::new(w);
        line = line.put(cols.step, 12, "step", Pen::new(Ink::Fg3));
        if let Some(held) = cols.held {
            line = line.put(held, 12, "held by", Pen::new(Ink::Fg3));
        }
        line = line.right(w, "state", Pen::new(Ink::Fg3));
    }
    page.push(line);
    page.rule();
}

/// `Phase 2 of 3`, or why no phase is the current one.
pub(super) fn standing(view: &muster_api::RoadmapView) -> String {
    match &view.current {
        Some(current) => format!("Phase {} of {}", current.number, view.gates),
        None => muster::commands::roadmap::no_current(view).to_owned(),
    }
}

/// How much there is of one kind of drift.
fn of_kind(view: &muster_api::RoadmapView, kind: DriftKind) -> u32 {
    let of = view.drift_counts.iter().find(|d| d.kind == kind);
    of.map_or(0, |d| d.count)
}

/// What a roadmap is, and how to start one, for a project that has none.
fn no_roadmap(page: &mut Page<'_, '_>, open: &Open<'_>, options: &Options) {
    let key = &open.project.key;
    if let Some(at) = options.at {
        let said = format!("{key} had no roadmap at 00:00 UTC on {}", date(page.m, at));
        page.wrapped(0, &said, Pen::new(Ink::Fg2));
        return;
    }
    let tasks = open
        .read
        .and_then(|r| r.view.as_ref())
        .map_or(0, |v| v.open);
    let tasks = counted(usize::try_from(tasks).unwrap_or(usize::MAX), "open task");
    page.wrapped(
        0,
        &format!("{key} has no roadmap · {tasks}"),
        Pen::new(Ink::Fg),
    );
    page.blank();
    page.wrapped(
        0,
        "A roadmap is the project's epics in an order that Muster keeps: each one under the root is \
         a phase, and its acceptance criteria are its gate. To start one, with the epics there are \
         as its phases:",
        Pen::new(Ink::Fg2),
    );
    page.blank();
    page.wrapped(
        2,
        &format!("muster roadmap init TITLE --adopt --project {key} --dry-run"),
        Pen::new(Ink::Fg),
    );
}

/// The phases in order, and what nobody has placed.
fn whole(page: &mut Page<'_, '_>, open: &Open<'_>, tree: &Tree<'_>, options: &Options) {
    let view = tree.view;
    if view.gates == 0 && view.at.is_none() && view.nodes.iter().any(|n| n.phase.is_some()) {
        let said = "no phase has a gate, so none is the current one: muster edit PHASE \
                    --acceptance TEXT gives one";
        page.wrapped(0, said, Pen::new(Ink::Fg2));
        page.blank();
    } else if view.gates > 0 && view.current.is_none() {
        let passed = |n: &&RoadmapNodeView| state_of(n) == Some(PhaseState::Passed);
        let last = tree.top().filter(passed).last();
        let last = last.map_or_else(String::new, |n| format!(", {} the last", n.id));
        page.wrapped(0, &format!("every gate passed{last}"), Pen::new(Ink::Fg));
        page.blank();
    }
    let drawing = Drawing {
        open,
        tree,
        options,
        cols: Columns::new(page.w),
        stale: of_drift(tree, DriftKind::Stale),
    };
    let mut any = false;
    for node in tree.top() {
        any = true;
        if is_epic(node) {
            drawing.phase(page, node);
        } else if node.outcome.is_none() {
            drawing.task(page, node, 0);
        }
    }
    if !any {
        page.text(0, "nothing is planned yet", Pen::new(Ink::Fg2));
        if let Some(root) = &view.root {
            let add = format!(
                "muster create TITLE --kind epic --parent {} --acceptance TEXT",
                root.id
            );
            page.wrapped(2, &add, Pen::new(Ink::Fg));
        }
    }
    drawing.unplaced(page);
}

/// The tasks and epics that one kind of drift is said of.
fn of_drift<'a>(tree: &Tree<'a>, kind: DriftKind) -> BTreeSet<&'a TaskId> {
    let of = tree.view.drift.iter().filter(|d| d.kind == kind);
    of.map(|d| &d.task).collect()
}

fn state_of(node: &RoadmapNodeView) -> Option<PhaseState> {
    node.phase.as_ref().and_then(Growing::known).copied()
}

fn is_current(tree: &Tree<'_>, node: &RoadmapNodeView) -> bool {
    tree.view.current.as_ref().is_some_and(|c| c.id == node.id)
}

/// Whether the phase is open: the current one and the standing ones are, until `e` or a click
/// folds them.
pub(super) fn is_open(tree: &Tree<'_>, phase: &RoadmapNodeView, options: &Options) -> bool {
    let at_first = is_current(tree, phase) || state_of(phase) == Some(PhaseState::Standing);
    at_first != options.flipped.contains(&phase.id)
}

/// `9 done`, `2 dropped`, `9 open`, and that they aren't all.
fn counts(p: &ProgressView) -> Vec<String> {
    let parts = [(p.done, "done"), (p.dropped, "dropped"), (p.open, "open")];
    let mut out: Vec<String> = parts
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
    if p.cut {
        out.push("some not counted".to_owned());
    }
    out
}

/// A bar of what is done, dropped, held and open. There is no percentage: dropping work would
/// raise it, and planning work lower it.
pub(super) fn bar(p: &ProgressView) -> Graphic {
    Graphic::Stack {
        parts: vec![
            (p.done, Ink::Fg2),
            (p.dropped, Ink::Line2),
            (p.held, Ink::Fg),
            (p.open.saturating_sub(p.held), Ink::Panel2),
        ],
    }
}

/// What the plan is drawn from.
struct Drawing<'a, 'o> {
    open: &'o Open<'a>,
    tree: &'o Tree<'a>,
    options: &'o Options,
    cols: Columns,
    stale: BTreeSet<&'a TaskId>,
}

impl Drawing<'_, '_> {
    /// A phase: its line, and under it what it holds and its gate, when it is open; else its gate
    /// in a line.
    fn phase(&self, page: &mut Page<'_, '_>, node: &RoadmapNodeView) {
        let (m, w) = (page.m, page.w);
        let state = state_of(node);
        let current = is_current(self.tree, node);
        let open = is_open(self.tree, node, self.options);
        let (glyph, ink) = match state {
            Some(PhaseState::Passed) => ("✓", Ink::Fg2),
            Some(PhaseState::Dropped) => ("✕", Ink::Fg3),
            Some(PhaseState::Later) => ("◷", Ink::Fg2),
            Some(PhaseState::Standing) => ("∞", Ink::Fg2),
            _ if current => ("●", Ink::Fg),
            _ => ("○", Ink::Fg2),
        };
        // Up to the current one the spine is drawn, and dotted after it.
        let reached = matches!(state, Some(PhaseState::Passed | PhaseState::Dropped));
        let spine = if reached || current { "│" } else { "┆" };
        let progress = node.progress.unwrap_or(ProgressView {
            done: 0,
            dropped: 0,
            open: 0,
            held: 0,
            cut: false,
            added: None,
        });
        let title_ink = if node.outcome.is_some() {
            Ink::Fg2
        } else {
            Ink::Fg
        };
        let pen = if current {
            Pen::bold(Ink::Fg)
        } else {
            Pen::new(title_ink)
        };
        let id = node.id.to_string();
        let fold = Target::Plan(Plan::Fold(node.id.clone()));
        let chevron = if open { "▾" } else { "▸" };
        let line = Line::default()
            .put(0, 1, glyph, Pen::bold(ink))
            .put(2, 1, chevron, Pen::new(Ink::Fg3))
            .hot(fold.clone())
            .put(INDENT, cells(&id), id, Pen::bold(title_ink));
        let title = format!(" {}", node.title.as_str());
        let end = self.phase_end(page, node, &progress);
        let mut line = if page.narrow {
            let to = w.saturating_sub(cells(&end) + 1);
            line.then(to, title, pen)
        } else {
            let line = line.then(self.cols.step.saturating_sub(1), title, pen);
            // What is parked has no bar: no more of it is done than when it was put off.
            let held = self.cols.held.filter(|_| state != Some(PhaseState::Later));
            let to = held.unwrap_or_else(|| w.saturating_sub(cells(&end) + 1));
            let room = to.saturating_sub(self.cols.step + 1);
            let words = phase_words(page, node, current);
            let pen = if current {
                Pen::new(Ink::Fg)
            } else {
                Pen::new(Ink::Fg3)
            };
            let line = line.put(self.cols.step, room, words, pen);
            match held {
                Some(held) if progress.done + progress.dropped + progress.open > 0 => {
                    line.mark(held, 17, bar(&progress))
                }
                _ => line,
            }
        };
        line = line.right_hot(w, &end, Pen::new(Ink::Fg2), fold);
        page.row(Row::Task(node.id.clone()), [line]);
        let first = page.lines.len();
        if let (Some(added @ 1..), Some(since)) = (progress.added, self.tree.view.since) {
            let said = format!("+{added} since {}", team::when(m, since));
            page.text(INDENT, said, Pen::new(Ink::Fg3));
        }
        if open {
            self.children(page, node, 1, node.outcome.is_some());
            gate(page, node, &progress);
        } else {
            self.folded_phase(page, node, state);
        }
        for line in &mut page.lines[first..] {
            // The gate's own bar is across it.
            if line.segs.first().is_none_or(|s| !s.is_at(0)) {
                *line = std::mem::take(line).under(spine, Pen::new(Ink::Line2));
            }
        }
        page.push(Line::default().put(0, 1, spine, Pen::new(Ink::Line2)));
    }

    /// What a phase's line ends with: its counts, and while it is folded what in it waits on you.
    fn phase_end(
        &self,
        page: &Page<'_, '_>,
        node: &RoadmapNodeView,
        progress: &ProgressView,
    ) -> String {
        let state = state_of(node);
        let all = progress.done + progress.dropped + progress.open;
        let mut words = if page.narrow {
            let of = format!("{}/{all}", progress.done + progress.dropped);
            vec![match state {
                Some(PhaseState::Passed) => "passed".to_owned(),
                Some(PhaseState::Dropped) => "dropped".to_owned(),
                Some(PhaseState::Later) => {
                    let until = node.defer_until;
                    let until = until.map(|at| page.m.deferral_end(at, DeferralForm::Day));
                    format!("{} · {}", progress.open, until.unwrap_or_default())
                }
                Some(PhaseState::ToCome) if !is_current(self.tree, node) => {
                    format!("{of} to come")
                }
                _ => of,
            }]
        } else if state == Some(PhaseState::Later) {
            vec![format!("{} parked, not ready", progress.open)]
        } else if all == 0 {
            vec!["empty".to_owned()]
        } else {
            counts(progress)
        };
        if progress.cut && page.narrow {
            words.push("cut".to_owned());
        }
        if !is_open(self.tree, node, self.options) {
            let waits = self.tree.view.nodes.iter().filter(|n| {
                let phase = self.tree.phase(&n.id);
                self.open.waits_on_you(n) && phase.is_some_and(|p| p.id == node.id)
            });
            let n = waits.count();
            words.extend((n > 0).then(|| format!("◆ {n}")));
        }
        words.join(" · ")
    }

    /// The line or two under a folded phase: its gate, and of Later what is parked there.
    fn folded_phase(
        &self,
        page: &mut Page<'_, '_>,
        node: &RoadmapNodeView,
        state: Option<PhaseState>,
    ) {
        if state == Some(PhaseState::Later) {
            let parked: Vec<&str> = self
                .tree
                .under(&node.id)
                .iter()
                .filter(|n| n.outcome.is_none())
                .map(|n| n.title.as_str())
                .collect();
            let named = parked.iter().take(3).copied().collect::<Vec<_>>();
            let mut words = named.join(" · ");
            if parked.len() > named.len() {
                words = format!("{words} · + {}", parked.len() - named.len());
            }
            if !words.is_empty() {
                page.text(INDENT, words, Pen::new(Ink::Fg3));
            }
            return;
        }
        if node.gate.is_empty() || page.narrow {
            return;
        }
        let passed = state == Some(PhaseState::Passed);
        let (bar, label) = if passed {
            ("▬", "gate passed")
        } else {
            ("▭", "gate")
        };
        let criteria: Vec<String> = node.gate.iter().map(|c| flat(c)).collect();
        let line = Line::default()
            .put(0, 1, bar, Pen::new(Ink::Fg2))
            .put(INDENT, 12, label, Pen::new(Ink::Fg3))
            .then(page.w, "  ", Pen::new(Ink::Fg3))
            .then(page.w, criteria.join(" · "), Pen::new(Ink::Fg3));
        page.push(line);
    }

    /// What is under `node`, at `level` below its phase's line: with `closed`, closed work too.
    fn children(&self, page: &mut Page<'_, '_>, node: &RoadmapNodeView, level: u16, closed: bool) {
        let all = self.options.all.contains(&node.id);
        let closed = closed || all;
        let (mut listed, mut folded, mut any) = (0, 0, false);
        for kid in self.tree.under(&node.id) {
            if kid.outcome.is_some() && !closed {
                continue;
            }
            any |= kid.outcome.is_some();
            if is_epic(kid) {
                self.epic(page, kid, level, closed);
                continue;
            }
            let display = self.display(page, kid);
            let waits = matches!(display, Display::Waiting | Display::Deferred);
            if waits && !all && !self.stale.contains(&kid.id) {
                listed += 1;
                if listed > WAITING {
                    folded += 1;
                    continue;
                }
            }
            self.task(page, kid, level);
        }
        let at = indent(level);
        if folded > 0 {
            let said = format!("+ {folded} waiting  e");
            let line = Line::default().put(at, page.w, said, Pen::new(Ink::Fg3));
            page.row(Row::More(node.id.clone()), [line]);
        }
        let progress = node.progress.filter(|p| p.done + p.dropped > 0);
        if closed && !any && progress.is_some() && self.reads_closed() {
            page.text(at, "reading its closed work", Pen::new(Ink::Fg3));
        }
    }

    /// Whether the closed tasks are still to come.
    fn reads_closed(&self) -> bool {
        let asked = self.open.shown.map(|r| &r.asked);
        matches!(asked, Some(Asked::Whole { closed: false, .. }))
    }

    /// An epic, and what is under it.
    fn epic(&self, page: &mut Page<'_, '_>, node: &RoadmapNodeView, level: u16, closed: bool) {
        let w = page.w;
        let all = self.options.all.contains(&node.id);
        let fold = Target::Plan(Plan::All(node.id.clone()));
        let at = indent(level);
        let id = node.id.to_string();
        let end = self.epic_end(page, node);
        let to = if page.narrow {
            w.saturating_sub(cells(&end) + 1)
        } else {
            self.cols.step.saturating_sub(1)
        };
        let ink = if node.outcome.is_some() {
            Ink::Fg3
        } else {
            Ink::Fg
        };
        let listed = self.tree.under(&node.id).iter();
        let is_open = all || listed.into_iter().any(|kid| kid.outcome.is_none());
        let chevron = if is_open { "▾" } else { "▸" };
        let mut line = Line::default()
            .put(at, 1, chevron, Pen::new(Ink::Fg3))
            .hot(fold.clone())
            .put(at + 2, cells(&id), id, Pen::new(Ink::Fg2))
            .then(to, format!(" {}", node.title.as_str()), Pen::new(ink));
        if let (Some(held), Some(p), false) = (self.cols.held, &node.progress, page.narrow)
            && p.done + p.dropped + p.open > 0
        {
            line = line.mark(held, 10, bar(p));
        }
        line = line.right_hot(w, &end, Pen::new(Ink::Fg2), fold);
        if self.stale.contains(&node.id) {
            line = line.put(at - 1, 1, "▌", Pen::new(Ink::Warn));
        }
        page.row(Row::Task(node.id.clone()), [line]);
        if level < 64 {
            self.children(page, node, level + 1, closed);
        }
    }

    /// An epic's counts, and what they say of it: done but open, empty, or all of it waiting.
    fn epic_end(&self, page: &Page<'_, '_>, node: &RoadmapNodeView) -> String {
        let Some(p) = &node.progress else {
            return String::new();
        };
        let all = p.done + p.dropped + p.open;
        let is_open = node.outcome.is_none();
        let mut words = if page.narrow {
            vec![format!("{}/{all}", p.done + p.dropped)]
        } else {
            counts(p)
        };
        if let Some(since) = self.since_then(node) {
            words.push(since);
        } else if is_open && !p.cut {
            let waits = self.waiting_under(page, node);
            if all == 0 {
                words = vec!["empty".to_owned()];
            } else if p.open == 0 {
                let long = "all closed, still open";
                words.push(if page.narrow { "still open" } else { long }.to_owned());
            } else if waits >= p.open && !page.narrow {
                words.push("all waiting".to_owned());
            }
        }
        if self.stale.contains(&node.id) {
            words.push("stale".to_owned());
        }
        words.join(" · ")
    }

    /// How many open tasks under `node`, at any depth, wait.
    fn waiting_under(&self, page: &Page<'_, '_>, node: &RoadmapNodeView) -> u32 {
        let (mut waiting, mut left) = (0, vec![&node.id]);
        // The nodes are a tree, so this ends; each is counted once.
        while let Some(at) = left.pop() {
            for kid in self.tree.under(at).iter().filter(|k| k.depth > node.depth) {
                if is_epic(kid) {
                    left.push(&kid.id);
                } else if self.display(page, kid) == Display::Waiting {
                    waiting += 1;
                }
            }
        }
        waiting
    }

    /// How a node stands: by the poll as it is now, and by the plan itself as it was.
    fn display(&self, page: &Page<'_, '_>, node: &RoadmapNodeView) -> Display {
        let m = page.m;
        let task = self.open.tasks.get(&node.id).copied();
        if self.options.at.is_none() {
            if self.open.waits_on_you(node) {
                return Display::OnYou;
            }
            if let Some(task) = task {
                return crate::model::display(m.snapshot, task, &self.open.ready, m.now);
            }
        }
        match node.display.known() {
            Some(DisplayStatus::Ready) => Display::Ready,
            Some(DisplayStatus::Claimed) => Display::Claimed,
            Some(DisplayStatus::OnPerson) => Display::OnYou,
            Some(DisplayStatus::Blocked) => Display::Blocked,
            Some(DisplayStatus::Deferred) => Display::Deferred,
            Some(DisplayStatus::Closed) => Display::Closed,
            _ => Display::Waiting,
        }
    }

    /// A task: its status, and while it is held its step, its holder and its lease.
    fn task(&self, page: &mut Page<'_, '_>, node: &RoadmapNodeView, level: u16) {
        let (m, w) = (page.m, page.w);
        let display = self.display(page, node);
        let ink = ink_of(display);
        let at = indent(level);
        let id = node.id.to_string();
        let now = self.options.at.is_none();
        let strip = m.strips.iter().find(|s| now && s.task == node.id);
        let stale = self.stale.contains(&node.id);
        let (mut end, mut end_ink) = self.state(page, node, display);
        let mut ring = None;
        if let Some(strip) = strip {
            let (words, ink, tone) = lease_words(m, strip);
            let left = strip.lease_until.duration_since(m.now);
            if strip.gate.is_some() && strip.attention == Attention::Waiting {
                // The step says where it waits, so what is left to say is its lease.
                (end, end_ink) = (short(left), Ink::Fg2);
                ring = Some(m.ring(strip.lease, left, Tone::Calm));
            } else {
                (end, end_ink) = (words, ink);
                ring = tone.map(|tone| m.ring(strip.lease, left, tone));
            }
        }
        if stale {
            let days = m.now.duration_since(node.updated_at).as_hours() / 24;
            end = format!("{end} · stale {days} d");
            end_ink = Ink::Warn;
        }
        let step = node.run.as_ref().filter(|_| now).map(|run| {
            // The first round of a step is the usual one, so only a later one is numbered.
            match run.round {
                0 | 1 => run.step.clone(),
                round => format!("{} {round}", run.step),
            }
        });
        let glyph = match &node.outcome {
            Some(outcome) if *outcome != Outcome::Done => '✕',
            _ => display.glyph(),
        };
        let mut line = Line::default()
            .put(at, 1, glyph.to_string(), Pen::bold(ink))
            .put(at + 2, cells(&id), id, Pen::bold(ink));
        let title = format!(" {}", node.title.as_str());
        if page.narrow {
            let end = [step.unwrap_or_default(), end]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let to = w.saturating_sub(cells(&end) + 1);
            line = line.then(to, title, Pen::new(ink));
            line = line.right(w, end, Pen::new(end_ink));
        } else {
            line = line.then(self.cols.step.saturating_sub(1), title, Pen::new(ink));
            line = self.step(page, node, step, line);
            let holder = node.claimed_by.as_ref().filter(|_| now);
            if let Some(holder) = holder {
                let holder = holder.to_string();
                match self.cols.held {
                    Some(held) => line = line.put(held, 25, holder, Pen::new(Ink::Fg2)),
                    None => end = format!("{holder} · {end}"),
                }
            }
            let to = if ring.is_some() {
                w.saturating_sub(3)
            } else {
                w
            };
            line = line.right(to, end, Pen::new(end_ink));
            line.ring = ring;
        }
        if stale {
            line = line.put(at.saturating_sub(1), 1, "▌", Pen::new(Ink::Warn));
        }
        line.band = (display == Display::OnYou && now).then_some(Ink::YouBg);
        page.row(Row::Task(node.id.clone()), [line]);
    }

    /// `line` with the ladder of the task's run and the step it is at.
    fn step(
        &self,
        page: &Page<'_, '_>,
        node: &RoadmapNodeView,
        step: Option<String>,
        line: Line,
    ) -> Line {
        let Some(step) = step else {
            return line;
        };
        let m = page.m;
        let task = self.open.tasks.get(&node.id).copied();
        let rungs = task.and_then(|t| runs::rungs(m, t)).unwrap_or_default();
        let wide = u16::try_from(rungs.len().min(8)).unwrap_or(0);
        let at = self.cols.step;
        // The bars want room for the words: a narrower pane has the words alone.
        let Some(held) = self.cols.held.filter(|_| wide > 0) else {
            return line.put(at, 14, step, Pen::new(Ink::Fg));
        };
        let words = at + wide + 1;
        line.mark(at, wide, Graphic::Ladder { rungs }).put(
            words,
            held.saturating_sub(words + 1),
            step,
            Pen::new(Ink::Fg),
        )
    }

    /// A task's state in words, and their ink.
    fn state(
        &self,
        page: &Page<'_, '_>,
        node: &RoadmapNodeView,
        display: Display,
    ) -> (String, Ink) {
        let m = page.m;
        if let Some(since) = self.since_then(node) {
            return (since, Ink::Fg3);
        }
        let words = match display {
            Display::OnYou => {
                let item = m.needs_you.iter().find(|n| n.id == node.id);
                let item = item.filter(|_| self.options.at.is_none());
                let since = item.map(|n| format!("on you since {}", team::when(m, n.since)));
                let holds = item.and_then(|n| n.holding.as_ref()).map_or(0, Vec::len);
                let since = since.filter(|_| !page.narrow);
                let mut words = since.unwrap_or_else(|| "on you".to_owned());
                if holds > 0 && !page.narrow {
                    words = format!("{words} · holds {holds}");
                }
                return (words, Ink::You);
            }
            Display::Ready => {
                let next = self.tree.view.next.first();
                let first = next.is_some_and(|n| n.id == node.id);
                match (first, page.narrow) {
                    (true, true) => "next".to_owned(),
                    (true, false) => "ready · next".to_owned(),
                    _ => "ready".to_owned(),
                }
            }
            Display::Waiting => self.waits_on(node),
            Display::Deferred => {
                let until = node.defer_until;
                let until = until.map(|at| m.deferral_end(at, DeferralForm::Day));
                format!("until {}", until.unwrap_or_default())
            }
            Display::Blocked => match &node.blocked_on {
                Some(on) if *on == BlockedOn::External => "blocked outside".to_owned(),
                Some(on) => format!("blocked on a {on}"),
                None => "blocked".to_owned(),
            },
            Display::Claimed => "claimed".to_owned(),
            Display::Closed => {
                let outcome = node.outcome.as_ref();
                outcome.map_or_else(|| "closed".to_owned(), ToString::to_string)
            }
        };
        let ink = if display == Display::Ready {
            Ink::Fg2
        } else {
            Ink::Fg3
        };
        (words, ink)
    }

    /// What a waiting task waits on, where the plan says it: a blocker that comes after it.
    fn waits_on(&self, node: &RoadmapNodeView) -> String {
        let order = self.tree.view.drift.iter().find(|d| {
            let order = d.kind == DriftKind::Order;
            order && d.task == node.id
        });
        order.and_then(|d| d.about.as_ref()).map_or_else(
            || "waiting".to_owned(),
            |blocker| format!("waits on {blocker}"),
        )
    }

    /// What has become of a node since the date the plan is shown as of, when something has.
    fn since_then(&self, node: &RoadmapNodeView) -> Option<String> {
        self.options.at?;
        let task = self.open.tasks.get(&node.id)?;
        let closed = task.status.known() == Some(&Status::Closed);
        if closed && node.outcome.is_none() {
            let how = match task.outcome.as_ref().and_then(Growing::known) {
                Some(Outcome::Done) => "done",
                Some(Outcome::Superseded) => "replaced",
                _ => "dropped",
            };
            return Some(format!("{how} since"));
        }
        let now = self.open.now.as_ref()?;
        // A closed one that the plan now leaves out may be where it was.
        let moved = match now.get(&node.id) {
            Some(here) => here.parent != node.parent,
            // One that was cut short says nothing of what it leaves out.
            None => !closed && !now.view.truncated,
        };
        moved.then(|| "moved since".to_owned())
    }

    /// The open tasks that nobody has put in the plan, with the epic each may belong to.
    fn unplaced(&self, page: &mut Page<'_, '_>) {
        let tasks = &self.tree.view.unplaced;
        if tasks.is_empty() {
            return;
        }
        page.blank();
        let n = counted(tasks.len(), "open task");
        page.section("UNPLACED", &format!("{n} nobody has put in the plan"));
        let shown = if self.options.expand {
            tasks.len()
        } else {
            UNPLACED
        };
        for node in tasks.iter().take(shown) {
            self.unplaced_task(page, node);
        }
        if tasks.len() > shown {
            let said = format!("+ {} more  e", tasks.len() - shown);
            let line = Line::default().put(2, page.w, said, Pen::new(Ink::Fg3));
            page.row(Row::Rest, [line]);
        }
    }

    fn unplaced_task(&self, page: &mut Page<'_, '_>, node: &RoadmapNodeView) {
        let w = page.w;
        let display = self.display(page, node);
        let ink = ink_of(display);
        let drift = self.tree.view.drift.iter().find(|d| {
            let unplaced = d.kind == DriftKind::Unplaced;
            unplaced && d.task == node.id
        });
        let fits = drift.and_then(|d| d.epic.as_ref()).map(|epic| {
            let title = self.tree.get(epic).map(|n| n.title.as_str());
            format!("fits {}?", title.unwrap_or(epic.to_string().as_str()))
        });
        let found = drift
            .and_then(|d| d.about.as_ref())
            .map(|about| format!("linked to {about}"));
        let task = self.open.tasks.get(&node.id).copied();
        let by = task.and_then(|t| t.created_by.as_ref());
        let by = by.filter(|_| fits.is_none()).map(|by| format!("by {by}"));
        let said: Vec<String> = if page.narrow {
            fits.into_iter().collect()
        } else {
            [found, fits, by].into_iter().flatten().collect()
        };
        let end = said.join(" · ");
        let id = node.id.to_string();
        let to = w.saturating_sub(cells(&end) + 1);
        let line = Line::default()
            .put(2, 1, display.glyph().to_string(), Pen::bold(ink))
            .put(4, cells(&id), id, Pen::bold(ink))
            .then(to, format!(" {}", node.title.as_str()), Pen::new(ink))
            .right(w, end, Pen::new(Ink::Fg3));
        page.row(Row::Task(node.id.clone()), [line]);
    }
}

/// An open phase's gate: its criteria in words, and how many tasks are left before it. Muster
/// doesn't know whether a criterion holds, so no check is drawn beside one.
fn gate(page: &mut Page<'_, '_>, node: &RoadmapNodeView, progress: &ProgressView) {
    if node.gate.is_empty() {
        return;
    }
    let w = page.w;
    let closed = node.outcome.is_some();
    let (bar, said) = if closed {
        ("▬", format!("passed: the report is on {}", node.id))
    } else {
        (
            "▭",
            format!(
                "passes when {} is closed; its report is the evidence",
                node.id
            ),
        )
    };
    let mut head = Line::default().put(0, 1, bar, Pen::bold(Ink::Fg)).put(
        INDENT,
        4,
        "GATE",
        Pen::bold(Ink::Fg2),
    );
    let mut left = (!closed && progress.open > 0).then(|| {
        let n = usize::try_from(progress.open).unwrap_or(usize::MAX);
        format!("{} to go", counted(n, "task"))
    });
    if page.narrow {
        let to_go = left.take().unwrap_or_default();
        head = head.right(w, to_go, Pen::new(Ink::Fg2));
    } else {
        head = head.then(w, format!("  {said}"), Pen::new(Ink::Fg3));
    }
    let mut lines = vec![head];
    for (i, criterion) in node.gate.iter().enumerate() {
        let number = format!("{}", i + 1);
        let at = INDENT + cells(&number) + 2;
        let room = w.saturating_sub(at + if page.narrow { 0 } else { 18 });
        for (j, text) in folded(&flat(criterion), room).into_iter().enumerate() {
            let mut line = Line::default();
            if j == 0 {
                line = line.put(INDENT, 4, number.clone(), Pen::new(Ink::Fg2));
            }
            line = line.put(at, room, text, Pen::new(Ink::Fg));
            if let Some(left) = left.take() {
                line = line.right(w, left, Pen::new(Ink::Fg2));
            }
            lines.push(line);
        }
    }
    for mut line in lines {
        line.band = (!page.narrow).then_some(Ink::Panel);
        line.target = Some(Target::Task(node.id.clone()));
        page.push(line);
    }
}

/// Where what is `level` levels under a phase begins.
fn indent(level: u16) -> u16 {
    INDENT + 2 * level.min(LEVELS)
}

/// A phase's state in words, for its column.
fn phase_words(page: &Page<'_, '_>, node: &RoadmapNodeView, current: bool) -> String {
    match state_of(node) {
        _ if current => "current".to_owned(),
        Some(PhaseState::Passed) => "passed".to_owned(),
        Some(PhaseState::Dropped) => "dropped".to_owned(),
        Some(PhaseState::Later) => {
            let until = node.defer_until;
            let until = until.map(|at| page.m.deferral_end(at, DeferralForm::Day));
            format!("look again {}", until.unwrap_or_default())
        }
        Some(PhaseState::Standing) => "standing, no gate".to_owned(),
        Some(PhaseState::UnderWay) => "under way".to_owned(),
        Some(PhaseState::ToCome) => "to come".to_owned(),
        _ => node
            .phase
            .as_ref()
            .map_or_else(String::new, ToString::to_string),
    }
}

/// Every place where the plan and the work disagree, by kind, with what to do about it: but of a
/// date, when that is over.
fn drift(page: &mut Page<'_, '_>, tree: &Tree<'_>) {
    if tree.view.drift.is_empty() {
        let said = "no drift: the plan and the work agree";
        page.text(0, said, Pen::new(Ink::Fg2));
        return;
    }
    let mut last: Option<&Growing<DriftKind>> = None;
    for d in &tree.view.drift {
        if last != Some(&d.kind) {
            last = Some(&d.kind);
            page.blank();
            let n = tree.view.drift_counts.iter().find(|c| c.kind == d.kind);
            let n = n.map_or(0, |c| c.count);
            page.section(&format!("{n} {}", kind_name(&d.kind)), "");
            let cure = d.kind.known().map(|kind| drift_cure(*kind));
            if let Some(cure) = cure.filter(|_| tree.view.at.is_none()) {
                page.wrapped(0, cure, Pen::new(Ink::Fg3));
            }
        }
        drift_row(page, tree, d);
    }
}

/// A kind of drift in a few words.
pub(super) fn kind_name(kind: &Growing<DriftKind>) -> String {
    match kind.known() {
        Some(kind) => drift_name(*kind).to_owned(),
        None => kind.to_string(),
    }
}

fn drift_row(page: &mut Page<'_, '_>, tree: &Tree<'_>, d: &DriftView) {
    let unplaced = tree.view.unplaced.iter().find(|n| n.id == d.task);
    let title = tree.get(&d.task).or(unplaced).map(|n| n.title.as_str());
    let id = d.task.to_string();
    let w = page.w;
    let line = Line::default()
        .put(2, cells(&id), id, Pen::bold(Ink::Fg))
        .then(
            w,
            format!(" {}", title.unwrap_or_default()),
            Pen::new(Ink::Fg),
        )
        .then(w, about(d), Pen::new(Ink::Fg3));
    page.row(Row::Task(d.task.clone()), [line]);
}

/// What has changed in the plan, by kind, each with when, who and why.
fn changed(page: &mut Page<'_, '_>, open: &Open<'_>, tree: &Tree<'_>) {
    let m = page.m;
    if let Some(why) = open.read.and_then(|r| r.no_changes.as_ref()) {
        let said = format!("▲ what has changed isn't known: {why}");
        page.wrapped(0, &said, Pen::new(Ink::Warn));
        return;
    }
    let since = tree.view.since.map_or_else(String::new, |at| {
        let what = since_what(m.snapshot, open.project, at);
        let what = what.map_or_else(String::new, |what| format!(", {what}"));
        format!("{}{what}", team::when(m, at))
    });
    if tree.view.changes.is_empty() {
        let said = format!("nothing has changed since {since}");
        page.wrapped(0, &said, Pen::new(Ink::Fg2));
        return;
    }
    page.wrapped(0, &format!("since {since}"), Pen::new(Ink::Fg2));
    let mut last = None;
    for c in &tree.view.changes {
        if last != Some(&c.kind) {
            last = Some(&c.kind);
            page.blank();
            let n = tree
                .view
                .changes
                .iter()
                .filter(|other| other.kind == c.kind);
            page.section(&format!("{} {}", n.count(), c.kind), "");
        }
        let w = page.w;
        let id = c.id.to_string();
        let mut lines = vec![
            Line::default()
                .put(2, cells(&id), id, Pen::bold(Ink::Fg))
                .then(w, format!(" {}", c.title.as_str()), Pen::new(Ink::Fg))
                .then(w, where_to(c), Pen::new(Ink::Fg2)),
        ];
        let said = format!("{} {}", on_day(page, c.at), who(&c.actor));
        // It may be a whole report's start, and hold what somebody pasted into that.
        let why = c.reason.as_deref().map(|why| flat(&readable(why)));
        let why = why.filter(|why| !why.trim().is_empty());
        let said = why.map_or_else(|| said.clone(), |why| format!("{said}: {why}"));
        for text in wrap_plain(&said, w.saturating_sub(4), 2) {
            lines.push(Line::default().put(4, w.saturating_sub(4), text, Pen::new(Ink::Fg3)));
        }
        page.row(Row::Task(c.id.clone()), lines);
    }
}

fn on_day(page: &Page<'_, '_>, at: Timestamp) -> String {
    team::when(page.m, at)
}
