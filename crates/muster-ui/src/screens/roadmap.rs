//! The Roadmap tab (wireframe 13, docs/ui/DESIGN.md, section 13): where each project is, what
//! comes next, and whether the plan is still true. It opens on the list of every project's
//! roadmap (`list`), or with one project straight on its plan (`plan`), with what follows from
//! the plan beside it (`side`). Below [`NARROW_BELOW`] columns and on `t`, one column in the same
//! order: the text twin of `@roadmap`.
//!
//! It writes nothing. What `musterd` worked out is drawn as it came ([`crate::roadmaps`]), and the
//! claims, leases and steps beside it are the poll's, as on every other screen.

mod list;
mod plan;
mod side;

use std::collections::{BTreeMap, BTreeSet};

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster_api::{ProjectView, RoadmapNodeView, TaskView};
use muster_core::{ProjectKey, TaskId};
use ratatui_core::layout::Rect;

use super::agents::Column;
use super::lines::{Line, Scroll, cells, folded, paint_scrolled, paint_whole};
use super::{
    NARROW_BELOW, Screen, TOO_OLD, chip, every_view_keys, own_row, tab_row, team, too_narrow,
};
use crate::canvas::{Canvas, Pen, Plan, Target};
use crate::keys::{Does, On, Want, may, must, tab};
use crate::model::{Display, Model};
use crate::roadmaps::{self, PlanRead, REACH, Shown, Tree};
use crate::runs;
use crate::snapshot::{Answer, Snapshot};
use crate::theme::Ink;

/// What of an open roadmap is shown alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Alone {
    /// The whole plan.
    #[default]
    Nothing,
    /// Only where the plan and the work disagree (`d`).
    Drift,
    /// Only what has changed since your last look, each with its reason (`c`).
    Changed,
}

/// A row that can be selected and opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// A project in the list, or beside an open plan.
    Project(ProjectKey),
    /// A phase, an epic or a task.
    Task(TaskId),
    /// The waiting work folded under this epic.
    More(TaskId),
    /// The rest of a list that is cut: the projects with nothing open, the unplaced tasks.
    Rest,
    /// The drift.
    Drift,
    /// What has changed.
    Changed,
}

impl Row {
    /// What a click on it does, and `↵`.
    pub fn target(&self) -> Target {
        match self {
            Self::Project(key) => Target::Plan(Plan::Open(key.clone())),
            Self::Task(id) => Target::Task(id.clone()),
            Self::More(id) => Target::Plan(Plan::All(id.clone())),
            Self::Rest => Target::Key('e'),
            Self::Drift => Target::Key('d'),
            Self::Changed => Target::Key('c'),
        }
    }
}

/// What the keys change on the tab.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The project whose roadmap was opened from the list.
    pub open: Option<ProjectKey>,
    /// The date the plan is shown as of (`[` `]`); none for now.
    pub at: Option<Timestamp>,
    /// What of it is shown alone (`d`, `c`).
    pub alone: Alone,
    /// The phases that are open, or folded, otherwise than they are at first (`e`).
    pub flipped: BTreeSet<TaskId>,
    /// The epics and phases with all that is under them shown, waiting and closed work too.
    pub all: BTreeSet<TaskId>,
    /// Whether the lists that are cut are shown whole.
    pub expand: bool,
    /// The first line shown of the plan, of the list, or of the narrow form.
    pub from: u16,
    /// The first line shown of the wide form's left column.
    pub left_from: u16,
    /// The selected row, counted in reading order.
    pub selected: Option<usize>,
    /// Scroll so that the selected row is shown: set when the keys move it.
    pub follow: bool,
    /// The selected row itself, as the last frame drew it: a poll that moves it keeps it
    /// selected.
    pub row: Option<Row>,
    /// What the next frame is to select and show.
    pub seek: Seek,
}

/// What a frame selects, where neither the keys nor the last frame said so.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Seek {
    /// Nothing.
    #[default]
    Nothing,
    /// [`Options::row`], wherever it is: what was left is come back to.
    Row,
    /// The plan's first task on you, once the plan is read.
    OnYou,
}

/// What `f` and `g` open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// The phase or epic, or the root.
    pub top: TaskId,
    /// Why it isn't the selected row's, when it isn't.
    pub instead: Option<String>,
}

impl Options {
    /// The project whose plan is open: the one chosen, or the only one there is.
    pub fn project<'a>(&self, s: &'a Snapshot) -> Option<&'a ProjectView> {
        if let [only] = s.projects.as_slice() {
            return Some(only);
        }
        let open = self.open.as_ref()?;
        s.projects.iter().find(|p| p.key == *open)
    }

    /// What is to be read for the tab as it is.
    pub fn shown(&self, s: &Snapshot) -> Shown {
        Shown {
            project: self.project(s).map(|p| p.key.clone()),
            closed: !self.all.is_empty() || !self.flipped.is_empty(),
            at: self.at,
        }
    }

    /// Opens `project`'s plan, as it is now and from its top.
    pub fn enter(&mut self, project: ProjectKey) {
        *self = Self {
            open: Some(project),
            expand: self.expand,
            ..Self::default()
        };
    }

    /// Back to the list, at the project that was open.
    pub fn leave(&mut self) {
        *self = Self {
            row: self.open.take().map(Row::Project),
            seek: Seek::Row,
            expand: self.expand,
            ..Self::default()
        };
    }

    /// The rows are others now: none stays selected, from the top.
    fn go_to_top(&mut self) {
        (self.from, self.left_from) = (0, 0);
        (self.selected, self.row) = (None, None);
    }

    /// Shows `alone`, or the whole plan again.
    pub fn show_alone(&mut self, alone: Alone) {
        self.alone = if self.alone == alone {
            Alone::Nothing
        } else {
            alone
        };
        self.go_to_top();
    }

    /// Opens or folds the phase `id`.
    pub fn flip(&mut self, id: &TaskId) {
        toggle(&mut self.flipped, id);
    }

    /// Shows all that is under the epic `id`, or folds it again.
    pub fn show_all(&mut self, id: &TaskId) {
        toggle(&mut self.all, id);
    }

    /// Opens what the selected row is, or is in, or folds it again (`e`).
    pub fn expand(&mut self, s: &Snapshot) {
        let plan = self.project(s).and_then(|p| roadmaps::plan(s, &p.key));
        let tree = plan.and_then(PlanRead::whole).map(Tree::of);
        let id = match self.row.clone() {
            Some(Row::Task(id)) => Some(id),
            Some(Row::More(id)) => return self.show_all(&id),
            _ => None,
        };
        let node = id.and_then(|id| Some((tree.as_ref()?.get(&id)?, id)));
        match node {
            Some((node, id)) if roadmaps::is_epic(node) && node.depth == 1 => self.flip(&id),
            Some((node, id)) => {
                let over = tree.as_ref().and_then(|t| t.epic(&node.id));
                let over = over.map_or(id, |epic| epic.id.clone());
                self.show_all(&over);
            }
            None => self.expand = !self.expand,
        }
    }

    /// The phase or epic the selected row is, or is in, in the plan that is shown; with none
    /// selected, the current phase, or the root where no phase is. Where it isn't known what the
    /// row is in, one of those two as well, with that said.
    pub fn scope(&self, s: &Snapshot) -> Option<Scope> {
        let project = &self.project(s)?.key;
        let view = roadmaps::plan(s, project)?.view.as_ref()?;
        let tree = Tree::of(view);
        let row = match &self.row {
            Some(Row::Task(id) | Row::More(id)) => Some(id),
            _ => None,
        };
        let then = self.at.and_then(|at| roadmaps::past(s, project, at));
        let then = then.and_then(PlanRead::whole).map(Tree::of);
        let chosen = row.and_then(|id| {
            let then = then.as_ref().and_then(|then| then.epic(id));
            // One that is no longer in the plan may be among its changes.
            let to = || {
                let change = view.changes.iter().find(|c| c.id == *id)?;
                tree.epic(&change.to.as_ref()?.id)
            };
            then.or_else(|| tree.epic(id)).or_else(to)
        });
        if let Some(epic) = chosen {
            let top = epic.id.clone();
            // On a past day the row may have been in none, and is in one now.
            let was = row.zip(then.as_ref());
            let was = was.filter(|(id, then)| then.epic(id).is_none());
            let instead = was.map(|(id, then)| {
                // One that was cut doesn't say what the day had.
                let was = if then.view.truncated {
                    "has no phase in what was read of that day"
                } else {
                    "was in no phase then"
                };
                if *id == top {
                    format!("{id} {was}: this is the epic as it is now")
                } else {
                    format!("{id} {was}: this is {top}, the epic it is in now")
                }
            });
            return Some(Scope { top, instead });
        }
        let current = view.current.as_ref().map(|c| (&c.id, "the current phase"));
        let root = view.root.as_ref().map(|r| (&r.id, "the whole plan"));
        let (top, what) = current.or(root)?;
        let instead = row.map(|id| {
            let unplaced = view.unplaced.iter().any(|n| n.id == *id);
            let is = if unplaced {
                "is unplaced"
            } else {
                "is in no phase of the plan as read"
            };
            format!("{id} {is}: this is {top}, {what}")
        });
        Some(Scope {
            top: top.clone(),
            instead,
        })
    }

    /// A day earlier, or later up to now, of midnight UTC, as `muster roadmap --at` takes a date.
    ///
    /// # Errors
    /// Why there is no plan of that day.
    pub fn step(&mut self, s: &Snapshot, now: Timestamp, way: i32) -> Result<bool, String> {
        let day = SignedDuration::from_hours(24);
        let today = Timestamp::from_second(now.as_second() - now.as_second().rem_euclid(86_400));
        let today = today.unwrap_or(now);
        let Some(project) = self.project(s) else {
            return Ok(false);
        };
        let next = match self.at {
            None if way > 0 => return Ok(false),
            None if today == now => now.saturating_sub(day).unwrap_or(now),
            None => today,
            Some(at) if way > 0 => at.saturating_add(day).unwrap_or(now),
            Some(at) => at.saturating_sub(day).unwrap_or(at),
        };
        if next > today {
            self.at = None;
        } else if next < project.created_at {
            return Err(format!(
                "{} has no plan from before {}, when it was created or imported",
                project.key,
                project.created_at.strftime("%Y-%m-%d")
            ));
        } else if now.duration_since(next) > REACH {
            return Err("365 days back: an older plan is in the snapshots in git".to_owned());
        } else {
            self.at = Some(next);
        }
        // The changes are of the plan as it is.
        if self.at.is_some() && self.alone == Alone::Changed {
            self.alone = Alone::Nothing;
        }
        Ok(true)
    }

    /// The tab's address as it is (DESIGN.md, section 3).
    pub fn address(&self, s: &Snapshot) -> String {
        let Some(project) = self.project(s) else {
            return Screen::Roadmap.address().to_owned();
        };
        let part = match self.alone {
            Alone::Nothing => "",
            Alone::Drift => ".drift",
            Alone::Changed => ".changed",
        };
        let at = self.at.map(|at| at.strftime("?at=%Y-%m-%d").to_string());
        format!("@roadmap/{}{part}{}", project.key, at.unwrap_or_default())
    }
}

fn toggle(set: &mut BTreeSet<TaskId>, id: &TaskId) {
    if !set.remove(id) {
        set.insert(id.clone());
    }
}

/// What a frame of the tab holds for the keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Drawn {
    /// The furthest [`Options::from`] goes.
    pub most: u16,
    /// The rows that can be selected, in reading order.
    pub rows: Vec<Row>,
    /// An open plan's left column, which scrolls on its own; none in the list and the narrow
    /// form.
    pub left: Option<Column>,
}

/// One column's lines, and its rows.
struct Page<'a, 'm> {
    m: &'a Model<'m>,
    /// The column's width.
    w: u16,
    /// Whether its lines are the narrow form's, for want of room.
    narrow: bool,
    lines: Vec<Line>,
    rows: &'a mut Vec<Row>,
}

impl<'a, 'm> Page<'a, 'm> {
    fn new(m: &'a Model<'m>, w: u16, narrow: bool, rows: &'a mut Vec<Row>) -> Self {
        Self {
            m,
            w,
            narrow,
            lines: Vec::new(),
            rows,
        }
    }

    fn push(&mut self, line: Line) {
        self.lines.push(line);
    }

    /// An empty line, but never two together nor one at the top.
    fn blank(&mut self) {
        if self.lines.last().is_some_and(|l| !l.is_blank()) {
            self.push(Line::default());
        }
    }

    fn rule(&mut self) {
        self.push(Line {
            rule: true,
            ..Line::default()
        });
    }

    fn text(&mut self, at: u16, text: impl Into<String>, pen: Pen) {
        let room = self.w.saturating_sub(at);
        self.push(Line::default().put(at, room, text, pen));
    }

    /// `text` from column `at`, wrapped onto as many lines as it needs.
    fn wrapped(&mut self, at: u16, text: &str, pen: Pen) {
        for line in folded(text, self.w.saturating_sub(at)) {
            self.text(at, line, pen);
        }
    }

    /// A section's head: its title, what follows it, and a rule.
    fn section(&mut self, title: &str, after: &str) -> &mut Line {
        let mut line = Line::default().put(0, self.w, title, Pen::bold(Ink::Fg2));
        if !after.is_empty() {
            line = line.then(self.w, format!(" {after}"), Pen::new(Ink::Fg3));
        }
        line.rule = true;
        self.lines.push(line);
        let last = self.lines.len() - 1;
        &mut self.lines[last]
    }

    /// The lines of one row, which a click or `↵` opens.
    fn row(&mut self, row: Row, lines: impl IntoIterator<Item = Line>) {
        let at = self.rows.len();
        self.rows.push(row);
        for mut line in lines {
            line.row = Some(at);
            self.push(line);
        }
    }
}

/// The open roadmap: the plan as it is, and the one that is shown.
struct Open<'a> {
    project: &'a ProjectView,
    /// What was read of the plan as it is.
    read: Option<&'a PlanRead>,
    /// The plan as it is, once it is read whole.
    now: Option<Tree<'a>>,
    /// What was read of the plan that is shown: that one, or a date's.
    shown: Option<&'a PlanRead>,
    /// The plan that is shown.
    tree: Option<Tree<'a>>,
    /// The poll's tasks, by id.
    tasks: BTreeMap<&'a TaskId, &'a TaskView>,
    /// The tasks that wait on you.
    on_you: BTreeSet<&'a TaskId>,
    /// The tasks the server lists as ready.
    ready: BTreeSet<&'a TaskId>,
}

impl<'a> Open<'a> {
    fn of(m: &Model<'a>, project: &'a ProjectView, options: &Options) -> Self {
        let s: &'a Snapshot = m.snapshot;
        let read = roadmaps::plan(s, &project.key);
        let shown = match options.at {
            Some(at) => roadmaps::past(s, &project.key, at),
            None => read,
        };
        let tree = |read: Option<&'a PlanRead>| read.and_then(PlanRead::whole).map(Tree::of);
        let waits = s.tasks.iter().filter(|t| runs::needs_you(t));
        Self {
            project,
            read,
            now: tree(read),
            shown,
            tree: tree(shown),
            tasks: s.tasks.iter().map(|t| (&t.id, t)).collect(),
            on_you: waits.map(|t| &t.id).collect(),
            ready: s.ready.iter().collect(),
        }
    }

    /// Whether `node` waits on you: it is blocked on a person, or has a question for one.
    fn waits_on_you(&self, node: &RoadmapNodeView) -> bool {
        self.on_you.contains(&node.id)
    }

    /// Selects the first task on you, in the order the plan is drawn, and opens what it is in.
    fn find_on_you(&self, options: &mut Options) {
        let Some(tree) = &self.now else {
            return;
        };
        options.seek = Seek::Nothing;
        let nodes = tree.view.nodes.iter().chain(&tree.view.unplaced);
        let Some(first) = nodes.into_iter().find(|n| self.waits_on_you(n)) else {
            return;
        };
        if let Some(phase) = tree.phase(&first.id)
            && phase.id != first.id
            && !plan::is_open(tree, phase, options)
        {
            options.flip(&phase.id);
        }
        // Past the first of a long list of the unplaced it would stay folded.
        options.expand |= tree.get(&first.id).is_none();
        options.row = Some(Row::Task(first.id.clone()));
        options.seek = Seek::Row;
    }
}

/// Draws the tab in the form `screen` names, `options` as the keys left them; keeps
/// `options.from` within the lines there are.
pub fn draw_with(m: &Model<'_>, c: &mut Canvas, screen: Screen, options: &mut Options) -> Drawn {
    // The live view comes in here, not through [`super::draw`], which asks the same.
    if too_narrow(c) {
        return Drawn::default();
    }
    let project = options.project(m.snapshot);
    let open = project.map(|p| Open::of(m, p, options));
    if let Some(open) = open.as_ref().filter(|_| options.seek == Seek::OnYou) {
        open.find_on_you(options);
    }
    let mut rows = Vec::new();
    let (most, left) = if screen == Screen::Roadmap && c.width() >= NARROW_BELOW {
        wide(m, c, open.as_ref(), options, &mut rows)
    } else {
        (narrow(m, c, open.as_ref(), options, &mut rows), None)
    };
    options.follow = false;
    Drawn { most, rows, left }
}

/// Keeps the selection on its row when that has moved since the last frame, unless the keys have
/// just moved it; within the rows there are.
fn settle(options: &mut Options, rows: &[Row]) {
    let at = options.selected.unwrap_or(0);
    let found = options.row.as_ref().and_then(|row| {
        // One that is there twice keeps the nearer.
        let same = (0..rows.len()).filter(|i| rows[*i] == *row);
        same.min_by_key(|i| i.abs_diff(at))
    });
    if options.seek == Seek::Row {
        options.selected = found;
        options.follow = true;
    } else if !options.follow {
        options.selected = options.selected.map(|at| found.unwrap_or(at));
    }
    if options.seek == Seek::Row {
        options.seek = Seek::Nothing;
    }
    // Fewer rows than when it was selected: the last one.
    options.selected = options
        .selected
        .and_then(|at| rows.len().checked_sub(1).map(|last| at.min(last)));
    options.row = options.selected.and_then(|at| rows.get(at).cloned());
}

fn scroll(options: &Options, from: u16) -> Scroll {
    Scroll {
        from,
        follow: options.follow,
        selected: options.selected,
    }
}

/// The narrowest plan with columns for the step and the state, beside which a title has room. A
/// narrower one has them in a few words at the right, as the narrow form does.
const COLUMNS_FROM: u16 = 88;

/// The wide form: the list, or the plan with what follows from it at its left. Returns the
/// furthest the lines scroll, and the left column.
fn wide(
    m: &Model<'_>,
    c: &mut Canvas,
    open: Option<&Open<'_>>,
    options: &mut Options,
    rows: &mut Vec<Row>,
) -> (u16, Option<Column>) {
    tab_row(m, c, Screen::Roadmap);
    team::overview_line(m, c);
    let (width, top) = (c.width(), 3);
    let room = c.height().saturating_sub(top + 1);
    let Some(open) = open else {
        let mut page = Page::new(m, width.saturating_sub(4), false, rows);
        list::lines(&mut page, options);
        let lines = page.lines;
        settle(options, rows);
        let area = Rect::new(2, top, width.saturating_sub(4), room);
        let mut at = scroll(options, options.from);
        let opens = |row: usize| rows.get(row).map(Row::target);
        let most = paint_scrolled(c, &lines, area, &mut at, &opens);
        options.from = at.from;
        key_row(m, c, options, None);
        return (most, None);
    };
    let left_w = (width * 27 / 100).clamp(32, 46);
    let right_x = left_w + 4;
    let right_w = width.saturating_sub(right_x + 1);
    // The plan's rows first, where `j` starts, then what is beside it.
    let mut page = Page::new(m, right_w, right_w < COLUMNS_FROM, rows);
    plan::lines(&mut page, open, options);
    let right = page.lines;
    let mut page = Page::new(m, left_w, false, rows);
    side::lines(&mut page, open, options);
    let left = page.lines;
    settle(options, rows);
    let opens = |row: usize| rows.get(row).map(Row::target);

    let area = Rect::new(1, top, left_w, room);
    let mut at = scroll(options, options.left_from);
    let column = Column {
        area,
        most: paint_whole(c, &left, area, &mut at, &opens),
    };
    options.left_from = at.from;
    c.vrule(left_w + 2, top, room, Ink::Line);
    let area = Rect::new(right_x, top, right_w, room);
    let mut at = scroll(options, options.from);
    let most = paint_scrolled(c, &right, area, &mut at, &opens);
    options.from = at.from;
    key_row(m, c, options, None);
    (most, Some(column))
}

/// The narrow form's one column; returns the furthest it scrolls.
fn narrow(
    m: &Model<'_>,
    c: &mut Canvas,
    open: Option<&Open<'_>>,
    options: &mut Options,
    rows: &mut Vec<Row>,
) -> u16 {
    c.panel(Rect::new(0, 0, c.width(), 1), Ink::Panel);
    let at = c.text(1, 0, "muster", Pen::bold(Ink::Fg));
    let at = c.text(at + 1, 0, tab(Screen::Roadmap).0, Pen::bold(Ink::Fg));
    let chip_end = chip(m, c, at + 2, 0);
    let (w, top) = (c.width().saturating_sub(2), 2);
    let room = c.height().saturating_sub(top + 1);
    let mut page = Page::new(m, w, true, rows);
    match open {
        Some(open) => {
            plan::lines(&mut page, open, options);
            page.blank();
            side::lines(&mut page, open, options);
        }
        None => list::lines(&mut page, options),
    }
    let lines = page.lines;
    settle(options, rows);
    let area = Rect::new(1, top, w, room);
    let mut at = scroll(options, options.from);
    let opens = |row: usize| rows.get(row).map(Row::target);
    let most = paint_scrolled(c, &lines, area, &mut at, &opens);
    options.from = at.from;
    key_row(m, c, options, Some(chip_end));
    most
}

/// The tab's key row; for the narrow form, which has no tab row over it, `top` is where its first
/// row ends: the address is there when there is no room for it beside the keys.
fn key_row(m: &Model<'_>, c: &mut Canvas, options: &Options, top: Option<u16>) {
    let address = options.address(m.snapshot);
    let several = m.snapshot.projects.len() > 1;
    let mut own: Vec<Want> = Vec::new();
    if options.project(m.snapshot).is_none() {
        own.extend([must(Does::Open), may(Does::Drift), may(Does::Expand)]);
    } else {
        let back = match (options.alone, options.at) {
            (Alone::Drift | Alone::Changed, _) => Some("the plan"),
            (Alone::Nothing, Some(_)) => Some("now"),
            (Alone::Nothing, None) => several.then_some("all roadmaps"),
        };
        own.extend(back.map(|word| must(Does::Back).saying(word)));
        own.extend([
            must(Does::Open),
            must(Does::Expand),
            must(Does::InGraph),
            must(Does::InSteps),
        ]);
        // In the narrow form the two sections' heads answer a click themselves.
        if top.is_none() {
            own.extend([must(Does::Drift), must(Does::Changed)]);
        }
        own.push(must(Does::Days));
    }
    if let Some(top) = top {
        // `j` and `k` are for the keyboard: a click goes straight to its row.
        let beside = every_view_keys(c, Screen::Roadmap, &own, &address);
        let start = c.width().saturating_sub(cells(&address) + 1);
        if !beside && start > top {
            every_view_keys(c, Screen::Roadmap, &own, "");
            c.text(start, 0, &address, Pen::new(Ink::Agent));
        }
    } else {
        own.insert(0, may(Does::Move));
        own_row(c, On::Roadmap, &own, &address);
    }
}

/// Why no roadmap is here at all, when none is.
fn unread(s: &Snapshot) -> Option<(String, Ink)> {
    match &s.roadmaps {
        Some(Answer::Answered(_)) => None,
        Some(Answer::TooOld) => Some((format!("{TOO_OLD}: it has no roadmaps yet"), Ink::Fg3)),
        Some(Answer::Failed(why)) => Some((format!("▲ roadmaps not read: {why}"), Ink::Warn)),
        None => Some(("roadmaps not read yet".to_owned(), Ink::Fg3)),
    }
}

/// That what was read of a plan is old, and why, when it is.
fn old(m: &Model<'_>, read: &PlanRead) -> Option<String> {
    let why = read.failure.as_ref()?;
    Some(match read.at {
        Some(at) => format!("▲ as of {}: {why}", team::when(m, at)),
        None => format!("▲ not read: {why}"),
    })
}

/// What is wrong with a plan as read: that it is an old one, and why, and that it was cut.
fn warnings(m: &Model<'_>, read: &PlanRead) -> Vec<String> {
    let mut out: Vec<String> = old(m, read).into_iter().collect();
    if read.view.as_ref().is_some_and(|v| v.truncated) {
        out.push(CUT.to_owned());
    }
    out
}

/// What is said of a plan that the server cut short, so that no count passes for a whole one.
const CUT: &str = "▲ some of the plan was left out: a count may be too low or too high";

/// A date as `--at` and `--since` take it, in UTC: `Dec 16`, with its year when that isn't now's.
fn date(m: &Model<'_>, at: Timestamp) -> String {
    let (day, now) = (
        at.to_zoned_datetime(TimeZone::UTC),
        m.now.to_zoned_datetime(TimeZone::UTC),
    );
    let pattern = if day.year() == now.year() {
        "%b %-d"
    } else {
        "%Y-%m-%d"
    };
    day.strftime(pattern).to_string()
}

/// A status's ink, as the graph has it.
const fn ink_of(display: Display) -> Ink {
    match display {
        Display::OnYou => Ink::You,
        Display::Claimed | Display::Ready => Ink::Fg,
        Display::Waiting | Display::Deferred | Display::Blocked => Ink::Fg2,
        Display::Closed => Ink::Fg3,
    }
}
