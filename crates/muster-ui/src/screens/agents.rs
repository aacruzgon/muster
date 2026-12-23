//! The Agents tab (wireframe 12, docs/ui/DESIGN.md, section 12): who answers for each
//! project, and who works on it. The orchestrators, people and views, the agents tied
//! to no project, a machines × projects grid and the rules on the left; a section per
//! project on the right. Below [`NARROW_BELOW`] columns and on `t`, one column in the
//! same order: the text twin of `@agents`.
//!
//! Both forms are built as lines and then painted, so a long one scrolls and a row is
//! one thing to select and open.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{Agent, AgentId, ProjectKey};
use ratatui_core::layout::Rect;

use super::{
    NARROW_BELOW, Screen, TOO_OLD, chip, health_spans, health_words, idle_words, keys_and_address,
    liveness, more_marker, responder_words, tab_row, too_narrow,
};
use crate::canvas::{Canvas, Pen, Target, take_width, width};
use crate::graphic::{Graphic, Tone};
use crate::model::{
    Attention, LEASE, Member, Model, Orchestrator, Past, ProjectTeam, Strip, Work, Yours, short,
};
use crate::theme::Ink;

/// How the project sections are grouped (`g`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Group {
    /// One section per project.
    #[default]
    Project,
    /// One per machine.
    Machine,
    /// One per current orchestrator: the projects it is first responder for.
    Orchestrator,
}

impl Group {
    /// The grouping after this one.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Project => Self::Machine,
            Self::Machine => Self::Orchestrator,
            Self::Orchestrator => Self::Project,
        }
    }

    /// The tab's address in this grouping.
    pub const fn address(self) -> &'static str {
        match self {
            Self::Project => "@agents",
            Self::Machine => "@agents?group=machine",
            Self::Orchestrator => "@agents?group=orchestrator",
        }
    }
}

/// What the keys change on the tab.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The grouping.
    pub group: Group,
    /// Whether the folds are open: other sessions, finished workers, paused projects.
    pub expand: bool,
    /// The first line shown of the project sections (of the whole narrow form).
    pub from: u16,
    /// The selected agent row, counted in reading order.
    pub selected: Option<usize>,
    /// Scroll so the selected row is shown: set when the keys move it.
    pub follow: bool,
    /// The first line shown of the wide form's left column.
    pub left_from: u16,
    /// The selected row's agent, as the last frame drew it: a poll that moves its row
    /// keeps it selected.
    pub agent: Option<AgentId>,
}

/// What a frame of the tab holds for the keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Drawn {
    /// The furthest [`Options::from`] goes.
    pub most: u16,
    /// The agent of each row that can be selected, in reading order.
    pub rows: Vec<AgentId>,
    /// The wide form's left column, which scrolls on its own; none in the narrow one.
    pub left: Option<Column>,
}

/// A column that scrolls: where it is, for the wheel, and how far it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Column {
    /// Its cells.
    pub area: Rect,
    /// The furthest [`Options::left_from`] goes: 0 when it fits.
    pub most: u16,
}

/// A run of text on a line, at a column of its pane column.
#[derive(Debug, Clone)]
struct Seg {
    at: u16,
    room: u16,
    text: String,
    pen: Pen,
}

/// One row of cells.
#[derive(Debug, Clone, Default)]
struct Line {
    segs: Vec<Seg>,
    /// A lease ring at the right end: the share left and its tone.
    ring: Option<(f64, Tone)>,
    /// A bar at the left edge, as a strip that needs a look has.
    edge: Option<(&'static str, Ink)>,
    /// A rule from the end of the text to the column's end.
    rule: bool,
    /// The panel behind it.
    band: Option<Ink>,
    /// The selectable row it belongs to.
    row: Option<usize>,
}

impl Line {
    /// With `text` at column `at`, in at most `room` cells.
    fn put(mut self, at: u16, room: u16, text: impl Into<String>, pen: Pen) -> Self {
        self.segs.push(Seg {
            at,
            room,
            text: text.into(),
            pen,
        });
        self
    }

    /// The column after its last text.
    fn end(&self) -> u16 {
        self.segs
            .last()
            .map_or(0, |s| s.at.saturating_add(cells(&s.text).min(s.room)))
    }

    /// With `text` right after what it has, up to column `to`.
    fn then(self, to: u16, text: impl Into<String>, pen: Pen) -> Self {
        let at = self.end();
        self.put(at, to.saturating_sub(at), text, pen)
    }

    /// With `text` ending before column `to`; nothing when it would run into what is
    /// there.
    fn right(self, to: u16, text: impl Into<String>, pen: Pen) -> Self {
        let text = text.into();
        let w = cells(&text);
        let at = to.saturating_sub(w);
        if at <= self.end() {
            return self;
        }
        self.put(at, w, text, pen)
    }

    /// Whether `text` fits right of what it has, a space between, before column `to`.
    fn fits(&self, to: u16, text: &str) -> bool {
        to.saturating_sub(cells(text)) > self.end()
    }
}

/// `text` on one line when it fits `room`, its spacing kept; else wrapped.
fn folded(text: &str, room: u16) -> Vec<String> {
    if cells(text) <= room {
        vec![text.to_owned()]
    } else {
        super::wrap(text, room)
    }
}

fn cells(text: &str) -> u16 {
    u16::try_from(width(text)).unwrap_or(u16::MAX)
}

/// One column's lines, and the agents its rows open.
struct Page<'a, 'm> {
    m: &'a Model<'m>,
    /// The column's width.
    w: u16,
    lines: Vec<Line>,
    rows: &'a mut Vec<AgentId>,
}

impl<'a, 'm> Page<'a, 'm> {
    fn new(m: &'a Model<'m>, w: u16, rows: &'a mut Vec<AgentId>) -> Self {
        Self {
            m,
            w,
            lines: Vec::new(),
            rows,
        }
    }

    fn push(&mut self, line: Line) {
        self.lines.push(line);
    }

    fn blank(&mut self) {
        self.push(Line::default());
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
    fn section(&mut self, title: &str, after: &str) {
        let mut line = Line::default().put(0, self.w, title, Pen::bold(Ink::Fg2));
        if !after.is_empty() {
            line = line.then(self.w, format!(" {after}"), Pen::new(Ink::Fg3));
        }
        line.rule = true;
        self.push(line);
    }

    /// The lines of one agent, which a click or `↵` opens.
    fn row(&mut self, agent: &AgentId, lines: impl IntoIterator<Item = Line>) {
        let row = self.rows.len();
        self.rows.push(agent.clone());
        for mut line in lines {
            line.row = Some(row);
            self.push(line);
        }
    }
}

/// Draws the tab in the form `screen` names, `options` as the keys left them; keeps
/// `options.from` within the lines there are.
pub fn draw_with(m: &Model<'_>, c: &mut Canvas, screen: Screen, options: &mut Options) -> Drawn {
    // The live view comes in here, not through [`super::draw`], which asks the same.
    if too_narrow(c) {
        return Drawn::default();
    }
    let mut rows = Vec::new();
    let (most, left) = if screen == Screen::Agents && c.width() >= NARROW_BELOW {
        let (most, left) = wide(m, c, options, &mut rows);
        (most, Some(left))
    } else {
        (narrow(m, c, options, &mut rows), None)
    };
    options.follow = false;
    Drawn { most, rows, left }
}

/// Keeps the selection on its agent when its row has moved since the last frame, unless
/// the keys have just moved it; within the rows there are.
fn settle(options: &mut Options, rows: &[AgentId]) {
    if !options.follow
        && let (Some(at), Some(agent)) = (options.selected, &options.agent)
    {
        // An agent with two rows keeps the nearer one.
        let found = (0..rows.len())
            .filter(|&i| rows[i] == *agent)
            .min_by_key(|i| i.abs_diff(at));
        options.selected = found.or(options.selected);
    }
    // Fewer rows than when it was selected: the last one.
    options.selected = options
        .selected
        .and_then(|at| rows.len().checked_sub(1).map(|last| at.min(last)));
    options.agent = options.selected.and_then(|at| rows.get(at).cloned());
}

fn key_row(c: &mut Canvas, group: Group) {
    let keys: &[(&str, &str)] = if c.width() < NARROW_BELOW {
        // The folds name their own key, `e`, and the address needs the room; a
        // grouping's longer address needs that of `q` too.
        if matches!(group, Group::Project) {
            &[("↵", "open"), ("g", "group"), ("q", "quit")]
        } else {
            &[("↵", "open"), ("g", "group")]
        }
    } else {
        &[
            ("j k", "move"),
            ("↵", "open"),
            ("g", "group"),
            ("e", "expand folds"),
            ("t", "text form"),
            ("r", "read now"),
            ("q", "quit"),
        ]
    };
    keys_and_address(c, keys, group.address());
}

/// Why the agents list isn't there, when it isn't.
fn unlisted(m: &Model<'_>) -> Option<(String, Ink)> {
    match &m.crew {
        Yours::Known(_) => None,
        Yours::TooOld => Some((TOO_OLD.to_owned(), Ink::Fg3)),
        Yours::Failed(why) => Some((format!("▲ agents not read: {why}"), Ink::Warn)),
        Yours::NotRead => Some(("agents not read yet".to_owned(), Ink::Fg3)),
    }
}

/// The wide form's two columns; returns the furthest the right one scrolls, and the
/// left one.
fn wide(
    m: &Model<'_>,
    c: &mut Canvas,
    options: &mut Options,
    rows: &mut Vec<AgentId>,
) -> (u16, Column) {
    tab_row(m, c, Screen::Agents);
    attention_line(m, c);
    let width = c.width();
    let left_w = (width * 34 / 100).clamp(42, 56);
    let right_x = left_w + 4;
    let right_w = width.saturating_sub(right_x + 1);
    let top = 3;
    let room = c.height().saturating_sub(top + 1);

    let mut left = Page::new(m, left_w, rows);
    left_column(&mut left, options);
    let left = left.lines;
    let mut right = Page::new(m, right_w, rows);
    project_column(&mut right, options);
    let right = right.lines;
    settle(options, rows);

    let column = paint_left(c, &left, Rect::new(1, top, left_w, room), rows, options);
    c.vrule(left_w + 2, top, room, Ink::Line);
    let area = Rect::new(right_x, top, right_w, room);
    let most = paint_scrolled(c, &right, area, rows, options);
    key_row(c, options.group);
    (most, column)
}

/// The idle workers as the overview counts and words them, in a short line's pen.
fn idle(m: &Model<'_>) -> (String, Pen) {
    let (words, ink) = idle_words(m, true);
    let ink = match m.crew {
        Yours::Known(_) => Ink::Fg,
        _ => ink,
    };
    (words, Pen::new(ink))
}

/// How the attention line's counts are drawn; each form in [`FORMS`] is shorter than
/// the one before it.
struct Form {
    /// Between two counts, and before `+N`.
    gap: &'static str,
    /// Between the health and the label.
    before: &'static str,
    label: &'static str,
    /// Whether the blocked say how many of them are on you, which the chip covers.
    on_you: bool,
}

/// The first is only for a pane of 130 columns or more.
const FORMS: [Form; 4] = [
    Form {
        gap: "   ",
        before: "    ",
        label: "1st responder ",
        on_you: true,
    },
    Form {
        gap: " ",
        before: "  ",
        label: "1st ",
        on_you: true,
    },
    Form {
        gap: " ",
        before: " ",
        label: "1st ",
        on_you: true,
    },
    Form {
        gap: " ",
        before: " ",
        label: "1st ",
        on_you: false,
    },
];

/// The attention line between the chip and the name, as `form` draws it.
fn counted(m: &Model<'_>, form: &Form) -> Vec<(String, Pen)> {
    let k = m.counts;
    let gap = form.gap;
    let (idle, idle_pen) = idle(m);
    let on_you = if form.on_you && k.on_you > 0 {
        format!(" ({} on you)", k.on_you)
    } else {
        String::new()
    };
    let mut spans = vec![
        (format!("{} working", k.working), Pen::new(Ink::Fg)),
        (format!("{gap}idle "), Pen::new(Ink::Fg2)),
        (idle, idle_pen),
        (format!("{gap}ready "), Pen::new(Ink::Fg2)),
        (k.ready.to_string(), Pen::new(Ink::Fg)),
        (format!("{gap}blocked "), Pen::new(Ink::Fg2)),
        (k.blocked.to_string(), Pen::new(Ink::Fg)),
        (on_you, Pen::new(Ink::You)),
        (format!("{gap}health "), Pen::new(Ink::Fg2)),
    ];
    spans.extend(health_spans(m));
    spans.push((form.before.to_owned(), Pen::new(Ink::Fg2)));
    spans.push((form.label.to_owned(), Pen::new(Ink::Fg2)));
    spans
}

/// Who the attention line names, and what follows the name.
struct Named {
    who: String,
    ink: Ink,
    /// The project the named one answers for, said only where it all fits.
    project: Option<ProjectKey>,
    /// The other current orchestrators, counted after the name.
    others: usize,
    /// How long ago it was seen, when there are no others to count.
    age: String,
}

impl Named {
    fn alone(who: String, ink: Ink, age: String) -> Self {
        Self {
            who,
            ink,
            project: None,
            others: 0,
            age,
        }
    }

    /// What follows the name in a form of `gap`.
    fn after(&self, gap: &str) -> String {
        if self.others > 0 {
            format!("{gap}+{}", self.others)
        } else {
            self.age.clone()
        }
    }
}

/// Who answers for what needs you, as the attention line names it.
fn named(m: &Model<'_>) -> Named {
    // Where who is 1st isn't known, the overview's words for it.
    if !m.team.responders_known() {
        let (words, ink) = responder_words(m, true);
        return Named::alone(words, ink, String::new());
    }
    let current: Vec<&Orchestrator> = m.team.current().collect();
    if current.is_empty() {
        return none_current(m);
    }
    let (named, project) = answering(m, &current);
    let live = named.member.live(m.now);
    let ink = if live { Ink::Agent } else { Ink::Fg2 };
    let who = named.member.agent.to_string();
    let others = current.len() - 1;
    // With one orchestrator alone there is no other to tell it from, so no project is
    // said: how long ago it was seen is, as the overview says it.
    if others == 0 {
        let quiet = if live { "" } else { "quiet " };
        let age = named.member.last_seen;
        let age = age.map_or_else(String::new, |at| format!(" · {quiet}{}", m.ago(at)));
        return Named::alone(who, ink, age);
    }
    Named {
        who,
        ink,
        project,
        others,
        age: String::new(),
    }
}

/// The attention line of this tab: the counts, and who answers for what needs you.
///
/// Where it doesn't all fit, the name is the last thing cut: `for <project>` goes
/// first, then the gaps close, then `(N on you)` goes, then the age.
fn attention_line(m: &Model<'_>, c: &mut Canvas) {
    let x = chip(m, c, 1, 1) + 3;
    let named = named(m);
    let width = c.width();
    let room = |form: &Form| {
        let taken: u16 = counted(m, form).iter().map(|(t, _)| cells(t)).sum();
        width.saturating_sub(x + taken + 1)
    };
    let forms = &FORMS[usize::from(width < 130)..];
    let shortest = &FORMS[FORMS.len() - 1];
    // The longest form that holds the name whole, with what follows it or without.
    let holds = |after: bool| {
        forms.iter().find(|f| {
            let after = if after {
                named.after(f.gap)
            } else {
                String::new()
            };
            room(f) >= cells(&named.who) + cells(&after)
        })
    };
    let (form, after) = if let Some(form) = holds(true) {
        (form, named.after(form.gap))
    } else if named.others > 0 {
        // The count of the others stays, and the name is cut before it.
        (shortest, named.after(shortest.gap))
    } else {
        (holds(false).unwrap_or(shortest), String::new())
    };
    let room = room(form);
    let project = named
        .project
        .as_ref()
        .map(|p| format!(" for {p}"))
        .filter(|p| cells(&named.who) + cells(p) + cells(&after) <= room);

    let mut x = x;
    for (text, pen) in counted(m, form) {
        x = c.text(x, 1, &text, pen);
    }
    let x = c.text_in(
        x,
        1,
        &named.who,
        room.saturating_sub(cells(&after)),
        Pen::new(named.ink),
    );
    let x = project.map_or(x, |p| c.text(x, 1, &p, Pen::new(Ink::Fg2)));
    let after_ink = if named.others > 0 {
        Ink::Fg3
    } else {
        named.ink
    };
    c.text(x, 1, &after, Pen::new(after_ink));
}

/// With no current orchestrator there is none to name: how long since any was seen.
fn none_current(m: &Model<'_>) -> Named {
    let seen = m.team.orchestrators.iter();
    let last = seen.filter_map(|o| o.member.last_seen).max();
    let age = last.map_or_else(String::new, |at| format!(" · quiet {}", m.ago(at)));
    Named::alone("none current".to_owned(), Ink::Fg3, age)
}

/// Of the current orchestrators, the one the attention line names: the first
/// responder of the project of the top item that needs you, else the one seen last.
fn answering<'o>(
    m: &Model<'_>,
    current: &[&'o Orchestrator],
) -> (&'o Orchestrator, Option<ProjectKey>) {
    let top = m.needs_you.first().and_then(|n| {
        let project = &n.id.project;
        let first = m
            .team
            .projects
            .iter()
            .find(|p| p.key == *project)?
            .first
            .as_ref()?;
        let named = current.iter().find(|o| o.member.agent == *first)?;
        Some((*named, Some(project.clone())))
    });
    top.unwrap_or_else(|| {
        let mut latest = current[0];
        for o in current {
            if o.member.last_seen > latest.member.last_seen {
                latest = o;
            }
        }
        (latest, None)
    })
}

fn left_column(page: &mut Page<'_, '_>, options: &Options) {
    orchestrators(page, options);
    people(page);
    untied(page);
    grid(page);
    rules(page);
}

/// `active 1m ago`, or `quiet 3 d`.
fn activity(m: &Model<'_>, member: &Member) -> String {
    match member.last_seen {
        Some(at) if member.live(m.now) => format!("active {} ago", m.ago(at)),
        Some(at) => format!("quiet {}", m.ago(at)),
        None => "not recorded".to_owned(),
    }
}

/// `claude · opus 5.5`, or what of it there is.
fn make(member: &Member) -> String {
    match &member.model {
        Some(model) => format!("{} · {model}", member.kind),
        None => member.kind.clone(),
    }
}

/// `app`, `app and web`, `app, ops and web`.
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn keys(projects: &BTreeSet<ProjectKey>) -> Vec<String> {
    projects.iter().map(ToString::to_string).collect()
}

fn orchestrators(page: &mut Page<'_, '_>, options: &Options) {
    let m = page.m;
    let current: Vec<&Orchestrator> = m.team.current().collect();
    let mut after = if m.team.inferred {
        format!("{} · inferred", current.len())
    } else {
        format!("{} · first responder per project", current.len())
    };
    if page.w < 50 {
        after = after.replace("first responder", "1st");
    }
    // Without the list there is no count to give.
    if !m.team.listed {
        after.clear();
    }
    page.section("ORCHESTRATORS", &after);
    if let Some((why, ink)) = unlisted(m) {
        page.text(0, why, Pen::new(ink));
        return;
    }
    if m.team.inferred {
        page.text(
            0,
            "▲ this server doesn't say what an agent watches:",
            Pen::new(Ink::Warn),
        );
        page.text(
            2,
            "every unlaunched agent, by today's rule",
            Pen::new(Ink::Fg3),
        );
    }
    if current.is_empty() {
        page.text(0, "none current", Pen::new(Ink::Fg3));
    }
    for o in &current {
        card(page, o);
        page.blank();
    }
    receipt(page);
    others(page, options);
}

/// One current orchestrator: what it is, what it answers for and why it counts.
fn card(page: &mut Page<'_, '_>, o: &Orchestrator) {
    let m = page.m;
    let w = page.w;
    let seen_now = o.member.live(m.now);
    let ink = if seen_now { Ink::Agent } else { Ink::Fg2 };
    let head = Line::default()
        .put(0, 2, "◑", Pen::new(ink))
        .put(
            2,
            w.saturating_sub(18),
            o.member.agent.to_string(),
            Pen::bold(ink),
        )
        .right(w, activity(m, &o.member), Pen::new(ink));
    let what = Line::default()
        .put(2, w.saturating_sub(2), make(&o.member), Pen::new(Ink::Fg2))
        .then(w, " · machine ", Pen::new(Ink::Fg3))
        .then(w, o.member.agent.machine().to_string(), Pen::new(Ink::Fg2));
    let mut lines = vec![head];
    let no_launcher = " · no launcher";
    if what.end() + cells(no_launcher) <= w {
        lines.push(what.then(w, no_launcher, Pen::new(Ink::Fg3)));
    } else {
        lines.push(what);
        lines.push(Line::default().put(2, w.saturating_sub(2), "no launcher", Pen::new(Ink::Fg3)));
    }
    lines.extend(chips(m, o, w));
    let label = |text: &str| Line::default().put(2, 17, text.to_owned(), Pen::new(Ink::Fg3));
    let value = 19;
    let room = w.saturating_sub(value);
    // A value too long for its column wraps under itself.
    let mut said = |name: &str, words: &str, pen: Pen| {
        for (i, text) in super::wrap(words, room).into_iter().enumerate() {
            let name = if i == 0 { name } else { "" };
            lines.push(label(name).put(value, room, text, pen));
        }
    };
    if !m.team.inferred {
        said("workers", &workers_of(m, o), Pen::new(Ink::Fg2));
    }
    for task in &o.member.claims {
        let title = title_of(m, task);
        said("claim", &format!("{task} {title}"), Pen::new(Ink::Fg));
    }
    let because = if m.team.inferred {
        "no launcher (inferred)".to_owned()
    } else if o.every && o.named.is_empty() {
        "subscribed to every project".to_owned()
    } else if o.every {
        format!(
            "subscribed to every project, {} by name",
            listed(&keys(&o.named))
        )
    } else {
        format!("subscribed to {}", listed(&keys(&o.named)))
    };
    said("because", &because, Pen::new(Ink::Fg2));
    let band = if seen_now { Ink::AgentBg } else { Ink::Panel };
    for line in &mut lines {
        line.band = Some(band);
    }
    page.row(&o.member.agent, lines);
}

/// The projects a card's orchestrator answers for, as chips, then those it only watches.
fn chips(m: &Model<'_>, o: &Orchestrator, w: u16) -> Vec<Line> {
    let value = 19;
    let mut line = Line::default().put(2, 17, "first responder", Pen::new(Ink::Fg3));
    let mut lines = Vec::new();
    if m.team.inferred {
        return vec![line.put(
            value,
            w.saturating_sub(value),
            "not known",
            Pen::new(Ink::Fg3),
        )];
    }
    let first = o
        .first
        .iter()
        .map(|p| (format!(" {p} "), Pen::bold(Ink::Fg).on(Ink::Panel2)));
    let second = o
        .second
        .iter()
        .map(|p| (format!(" {p} 2nd "), Pen::new(Ink::Fg3).on(Ink::Panel)));
    let mut at = value;
    for (chip, pen) in first.chain(second) {
        let size = cells(&chip);
        if at + size > w && at > value {
            lines.push(std::mem::take(&mut line));
            at = value;
        }
        line = line.put(at, w.saturating_sub(at), chip, pen);
        at += size + 1;
    }
    if at == value {
        line = line.put(
            value,
            w.saturating_sub(value),
            "of no project",
            Pen::new(Ink::Fg3),
        );
    }
    lines.push(line);
    lines
}

/// The workers of the projects `o` is first responder for, each counted once.
fn workers_of(m: &Model<'_>, o: &Orchestrator) -> String {
    let mine = || m.team.projects.iter().filter(|p| o.first.contains(&p.key));
    let holding: BTreeSet<&AgentId> = mine()
        .flat_map(|p| &p.holding)
        .map(|w| &w.member.agent)
        .collect();
    let idle: usize = mine().map(|p| p.idle.len()).sum();
    let finished: usize = mine().map(|p| p.finished.len()).sum();
    format!(
        "{} holding · {idle} idle · {finished} finished",
        holding.len()
    )
}

fn title_of(m: &Model<'_>, task: &muster_core::TaskId) -> String {
    m.snapshot
        .tasks
        .iter()
        .find(|t| t.id == *task)
        .map_or_else(String::new, |t| t.title.as_str().to_owned())
}

/// The receipt's own check: whether every project with active work has a live first
/// responder.
fn receipt(page: &mut Page<'_, '_>) {
    let m = page.m;
    if m.team.inferred {
        return;
    }
    let active: Vec<&ProjectTeam> = m.team.projects.iter().filter(|p| p.active()).collect();
    let mut warned = false;
    for p in &active {
        let first = p.first.as_ref().and_then(|a| m.team.orchestrator(a));
        let words = match first {
            None => format!("▲ {}: no first responder", p.key),
            Some(o) if !o.member.live(m.now) => format!(
                "▲ {}: first responder quiet {}",
                p.key,
                o.member.last_seen.map_or_else(String::new, |at| m.ago(at))
            ),
            Some(_) => continue,
        };
        page.wrapped(0, &words, Pen::new(Ink::Warn));
        warned = true;
    }
    if !warned {
        let words = if active.is_empty() {
            "✓ no project has active work"
        } else {
            "✓ every project with active work has a live one"
        };
        page.wrapped(0, words, Pen::new(Ink::Fg2));
    }
}

/// The other sessions, folded into one line, or each on its own when open.
fn others(page: &mut Page<'_, '_>, options: &Options) {
    let m = page.m;
    let others: Vec<&Orchestrator> = m.team.others().collect();
    if others.is_empty() {
        return;
    }
    let of_paused = m.team.projects.iter().any(|p| {
        p.paused
            && p.first
                .as_ref()
                .is_some_and(|a| others.iter().any(|o| o.member.agent == *a))
    });
    let what = if options.expand {
        ""
    } else if of_paused {
        ": quiet, 1st only of paused"
    } else {
        ": quiet"
    };
    let plural = if others.len() == 1 { "" } else { "s" };
    page.wrapped(
        2,
        &format!("+ {} other session{plural}{what}  e", others.len()),
        Pen::new(Ink::Fg3),
    );
    if !options.expand {
        return;
    }
    for o in others {
        let w = page.w;
        let line = Line::default()
            .put(2, 2, "○", Pen::new(Ink::Fg3))
            .put(
                4,
                w.saturating_sub(16),
                o.member.agent.to_string(),
                Pen::new(Ink::Fg2),
            )
            .right(w, activity(m, &o.member), Pen::new(Ink::Fg3));
        page.row(&o.member.agent, [line]);
    }
}

/// What a person, a view or a reporter is, and what its last record says it did.
fn person(member: &Member) -> (&'static str, &'static str) {
    match member.agent.name() {
        n if n == crate::VIEWER => ("view", "read"),
        n if n == muster::commands::host::REPORTER => ("reporter", "sampled"),
        _ => ("person", "acted"),
    }
}

fn people(page: &mut Page<'_, '_>) {
    let m = page.m;
    if m.team.people.is_empty() {
        return;
    }
    page.blank();
    let n = m.team.people.len();
    // Without the list only those holding a claim are here: no count of them.
    let count = if m.team.listed {
        format!("{n} · ")
    } else {
        String::new()
    };
    page.section("PEOPLE AND VIEWS", &format!("{count}never a responder"));
    let w = page.w;
    let name_w = m
        .team
        .people
        .iter()
        .map(|p| cells(&p.agent.to_string()))
        .max()
        .unwrap_or(0)
        .min(w.saturating_sub(18));
    for p in &m.team.people {
        let (what, did) = person(p);
        let line = Line::default()
            .put(0, name_w, p.agent.to_string(), Pen::new(Ink::Fg))
            .put(name_w + 2, 8, what, Pen::new(Ink::Fg2));
        // Where the words don't fit, the age alone says it.
        let when = p.last_seen.map_or_else(String::new, |at| {
            let full = format!("{did} {} ago", m.ago(at));
            if line.fits(w, &full) { full } else { m.ago(at) }
        });
        let mut lines = vec![line.right(w, when, Pen::new(Ink::Fg3))];
        for task in &p.claims {
            let title = title_of(m, task);
            lines.push(Line::default().put(
                2,
                w.saturating_sub(2),
                format!("holds {task} {title}"),
                Pen::new(Ink::Fg2),
            ));
        }
        page.row(&p.agent, lines);
    }
}

fn untied(page: &mut Page<'_, '_>) {
    let m = page.m;
    if m.team.untied.is_empty() {
        return;
    }
    page.blank();
    page.section("NOT TIED TO A PROJECT", &m.team.untied.len().to_string());
    let w = page.w;
    for a in &m.team.untied {
        let seen = a
            .last_seen
            .map_or_else(String::new, |at| format!(" · seen {}", m.ago(at)));
        let launcher = a.launcher.as_deref().unwrap_or("no launcher");
        let name = a.agent.to_string();
        let name_w = cells(&name).min(w / 2);
        let line = Line::default()
            .put(0, 2, "○", Pen::new(Ink::Fg3))
            .put(2, name_w, name, Pen::new(Ink::Fg))
            .put(
                name_w + 5,
                w.saturating_sub(name_w + 5),
                format!("{} · {launcher}{seen}", a.kind),
                Pen::new(Ink::Fg3),
            );
        page.row(&a.agent, [line]);
    }
    let why = if m.team.untied.iter().any(|a| a.launcher.is_some()) {
        "nothing places them in a project: never 1st"
    } else {
        "no subscription, no claim yet: listed, never 1st"
    };
    page.wrapped(2, why, Pen::new(Ink::Fg3));
}

/// A machine's workers in a project, holding and idle.
type Cell = (BTreeSet<AgentId>, BTreeSet<AgentId>);

/// The machines × projects grid: a filled square per worker holding, an open one per
/// idle.
fn grid(page: &mut Page<'_, '_>) {
    let m = page.m;
    let projects: Vec<&ProjectTeam> = m
        .team
        .projects
        .iter()
        .filter(|p| !p.paused && p.listed())
        .collect();
    let mut machines: BTreeMap<String, BTreeMap<&ProjectKey, Cell>> = BTreeMap::new();
    for p in &projects {
        for w in &p.holding {
            let row = machines
                .entry(w.member.agent.machine().to_string())
                .or_default();
            row.entry(&p.key)
                .or_default()
                .0
                .insert(w.member.agent.clone());
        }
        for past in &p.idle {
            let row = machines
                .entry(past.member.agent.machine().to_string())
                .or_default();
            row.entry(&p.key)
                .or_default()
                .1
                .insert(past.member.agent.clone());
        }
    }
    if machines.is_empty() {
        return;
    }
    page.blank();
    page.section("MACHINES × PROJECTS", "agents");
    let w = page.w;
    let label = machines
        .keys()
        .map(|name| cells(name))
        .max()
        .unwrap_or(0)
        .clamp(8, 16)
        + 2;
    let n = u16::try_from(projects.len()).unwrap_or(u16::MAX).max(1);
    let pitch = (w.saturating_sub(label) / n).clamp(7, 10);
    let shown = usize::from((w.saturating_sub(label) / pitch).max(1));
    let mut head = Line::default();
    for (i, p) in (0u16..).zip(projects.iter().take(shown)) {
        head = head.put(
            label + pitch * i,
            pitch - 1,
            p.key.to_string(),
            Pen::new(Ink::Fg3),
        );
    }
    if projects.len() > shown {
        head = head.then(
            w,
            format!(" +{}", projects.len() - shown),
            Pen::new(Ink::Fg3),
        );
    }
    page.push(head);
    for (machine, row) in &machines {
        let mut line = Line::default().put(0, label - 1, machine.clone(), Pen::new(Ink::Fg2));
        for (i, p) in (0u16..).zip(projects.iter().take(shown)) {
            let (holding, idle) = row.get(&p.key).map_or((0, 0), |(h, i)| (h.len(), i.len()));
            let at = label + pitch * i;
            line = if holding + idle == 0 {
                line.put(at, pitch - 1, "·", Pen::new(Ink::Fg3))
            } else {
                line.put(
                    at,
                    pitch - 1,
                    squares(holding, idle, pitch - 1),
                    Pen::new(Ink::Fg),
                )
            };
        }
        page.push(line);
    }
    let legend = if m.team.listed {
        "■ holding  □ idle  · none".to_owned()
    } else {
        format!("■ holding  · none  □ idle {}", idle_words(m, true).0)
    };
    page.text(0, legend, Pen::new(Ink::Fg3));
}

/// `■■■□`, or `■12 □3` where that doesn't fit `room`.
fn squares(holding: usize, idle: usize, room: u16) -> String {
    if holding + idle <= usize::from(room) {
        return "■".repeat(holding) + &"□".repeat(idle);
    }
    match idle {
        0 => format!("■{holding}"),
        _ => format!("■{holding} □{idle}"),
    }
}

/// How each fact on the tab is known.
const RULES: [(&str, &[&str]); 7] = [
    (
        "orchestrator",
        &[
            "no launcher, not a person, a view or a",
            "reporter; subscribed to a task notice",
        ],
    ),
    ("current", &["seen ≤ 10 m, or 1st of active work"]),
    (
        "its projects",
        &[
            "subscriptions; a worker's: its claim",
            "or its newest task by updated_at",
        ],
    ),
    (
        "1st",
        &[
            "live first, then by name, then the",
            "longest running (first seen), then id",
        ],
    ),
    ("idle", &["a worker with no claim, seen ≤ 10 m"]),
    ("finished", &["no claim, seen 10 m to 7 d ago, folded"]),
    ("paused", &["no worker's claim, its 1st quiet"]),
];

fn rules(page: &mut Page<'_, '_>) {
    page.blank();
    page.section("HOW MUSTER KNOWS", "");
    let w = page.w;
    let room = w.saturating_sub(17);
    let days = Agent::RETIRE_AFTER.as_hours() / 24;
    let retired = format!("unseen {days} days: not on this tab");
    let retired: [&str; 1] = [&retired];
    let mut rules = RULES.to_vec();
    // Before the last, `paused`.
    rules.insert(rules.len() - 1, ("retired", &retired));
    for (term, words) in rules {
        // Its own line breaks where they fit; else the whole rule, wrapped.
        let lines = if words.iter().all(|line| cells(line) <= room) {
            words.iter().map(|line| (*line).to_owned()).collect()
        } else {
            super::wrap(&words.join(" "), room)
        };
        for (i, line) in lines.into_iter().enumerate() {
            let term = if i == 0 { term } else { "" };
            page.push(Line::default().put(0, 16, term, Pen::new(Ink::Fg2)).put(
                17,
                room,
                line,
                Pen::new(Ink::Fg3),
            ));
        }
    }
}

/// Where a worker's row puts its parts, in the right column.
#[derive(Debug, Clone, Copy)]
struct Columns {
    agent: u16,
    /// None where there is no room for it.
    kind: Option<u16>,
    launcher: Option<u16>,
    claim: u16,
    title: u16,
    /// Where the lease's words end: the ring follows.
    lease: u16,
}

impl Columns {
    const fn new(w: u16) -> Self {
        let lease = w.saturating_sub(3);
        if w >= 96 {
            Self {
                agent: 2,
                kind: Some(27),
                launcher: Some(48),
                claim: 60,
                title: 68,
                lease,
            }
        } else if w >= 76 {
            Self {
                agent: 2,
                kind: Some(25),
                launcher: None,
                claim: 45,
                title: 54,
                lease,
            }
        } else if w >= 64 {
            Self {
                agent: 2,
                kind: Some(22),
                launcher: None,
                claim: 30,
                title: 39,
                lease,
            }
        } else {
            Self {
                agent: 2,
                kind: None,
                launcher: None,
                claim: 25,
                title: 34,
                lease,
            }
        }
    }

    /// The room for the agent's name.
    fn name_room(self) -> u16 {
        self.kind.unwrap_or(self.claim) - self.agent - 1
    }

    /// The kind and model, in the room from `at` up to the next part.
    fn make(self, at: u16, member: &Member) -> (String, u16) {
        let room = self.launcher.unwrap_or(self.claim) - at - 1;
        let text = make(member);
        let text = if cells(&text) > room {
            member.kind.clone()
        } else {
            text
        };
        (text, room)
    }
}

/// A worker's first line, up to its launcher.
fn worker_head(cols: Columns, member: &Member, glyph: &str, name_pen: Pen, unread: bool) -> Line {
    let mut name = member.agent.to_string();
    if unread {
        name.push_str(" •");
    }
    let mut line = Line::default()
        .put(0, 1, glyph.to_owned(), Pen::new(Ink::Fg2))
        .put(cols.agent, cols.name_room(), name, name_pen);
    if let Some(at) = cols.kind {
        let (make, room) = cols.make(at, member);
        line = line.put(at, room, make, Pen::new(Ink::Fg3));
    }
    if let (Some(at), Some(launcher)) = (cols.launcher, &member.launcher) {
        line = line.put(
            at,
            cols.claim.saturating_sub(at + 1),
            launcher.clone(),
            Pen::new(Ink::Fg3),
        );
    }
    line
}

/// The lease's words, their ink, and whether a ring follows them: as a strip says it.
fn lease_words(m: &Model<'_>, s: &Strip) -> (String, Ink, Option<Tone>) {
    let left = s.lease_until.duration_since(m.now);
    let waits = |long: bool| {
        let pr = s.waiting.and_then(|w| w.pr);
        let head = if long { "waiting 4h+" } else { "waiting" };
        match pr {
            Some(n) => format!("{head} · PR #{n}"),
            None => head.to_owned(),
        }
    };
    match s.attention {
        Attention::Expired => ("lease expired".to_owned(), Ink::Alarm, Some(Tone::Alarm)),
        Attention::LeaseEnding => (short(left), Ink::Warn, Some(Tone::Warn)),
        Attention::Quiet if s.waiting.is_some() => (waits(true), Ink::Warn, None),
        Attention::Quiet => (
            format!("quiet {}", short(s.silence().unwrap_or_default())),
            Ink::Warn,
            Some(Tone::Warn),
        ),
        Attention::Waiting => (waits(false), Ink::Fg2, None),
        Attention::None => (short(left), Ink::Fg2, Some(Tone::Calm)),
    }
}

/// The bar a row that needs a look has, as a strip does.
const fn edge(attention: Attention) -> Option<(&'static str, Ink)> {
    match attention {
        Attention::Expired => Some(("▌", Ink::Alarm)),
        Attention::LeaseEnding | Attention::Quiet => Some(("▌", Ink::Warn)),
        Attention::Waiting => Some(("▏", Ink::Line2)),
        Attention::None => None,
    }
}

/// A claim, two lines: the agent, what it is, its task and lease; then its newest note.
fn holding_row(page: &mut Page<'_, '_>, work: &Work) {
    let m = page.m;
    let w = page.w;
    let cols = Columns::new(w);
    let strip = m.strips.iter().find(|s| s.task == work.task);
    let unread = strip.is_some_and(|s| s.unread);
    let mut head = worker_head(cols, &work.member, "◑", Pen::bold(Ink::Fg), unread);
    let mut note = Line::default();
    let (words, ink, ring) =
        strip.map_or_else(|| (String::new(), Ink::Fg2, None), |s| lease_words(m, s));
    // Too long for the room right of the claim, a wait is `waiting #88`.
    let words = if cols.lease.saturating_sub(cells(&words)) < cols.title {
        words.replace(" · PR #", " #")
    } else {
        words
    };
    let lease_at = cols.lease.saturating_sub(cells(&words));
    head = head
        .put(
            cols.claim,
            cols.title.saturating_sub(cols.claim + 1),
            work.task.to_string(),
            Pen::new(Ink::Fg),
        )
        .put(
            cols.title,
            lease_at.saturating_sub(cols.title + 1),
            title_of(m, &work.task),
            Pen::new(Ink::Fg2),
        )
        .put(lease_at, cells(&words), words, Pen::new(ink));
    if let Some(s) = strip {
        let left = s.lease_until.duration_since(m.now);
        head.ring = ring.map(|tone| {
            let share = (left.as_secs_f64() / LEASE.as_secs_f64()).clamp(0.0, 1.0);
            (share, tone)
        });
        head.edge = edge(s.attention);
        note.edge = head.edge;
        note = newest_note(m, s, note, cols.agent, w);
    }
    page.row(&work.member.agent, [head, note]);
}

/// The claim's newest note on `line`: its age, its kind and its first sentence.
fn newest_note(m: &Model<'_>, s: &Strip, mut line: Line, at: u16, w: u16) -> Line {
    if let Some(said) = m.busy_notes(&s.task, true) {
        line = line.put(
            at,
            w.saturating_sub(at),
            format!("{said} "),
            Pen::new(Ink::Warn),
        );
    }
    let at = line.end().max(at);
    let Some(n) = s.notes.last() else {
        return if s.seen_until.is_some() {
            line.put(
                at,
                w.saturating_sub(at),
                "no note since the claim",
                Pen::new(Ink::Fg3),
            )
        } else {
            line
        };
    };
    let kind = serde_json::to_value(&n.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let line = line
        .put(
            at,
            w.saturating_sub(at),
            format!("{} ", m.ago(n.created_at)),
            Pen::new(Ink::Fg3),
        )
        .then(w, format!("{kind} "), Pen::new(Ink::Fg2));
    let at = line.end();
    let room = w.saturating_sub(at);
    let sentence = crate::markdown::first_sentence(&n.body);
    let text = crate::markdown::wrap_plain(&sentence, room, 1)
        .into_iter()
        .next()
        .unwrap_or_default();
    line.put(at, room, text, Pen::new(Ink::Fg2))
}

/// A clock time today, else the date.
fn when(m: &Model<'_>, at: Timestamp) -> String {
    let day = |t: Timestamp| t.to_zoned_datetime(m.tz.clone()).date();
    if day(at) == day(m.now) {
        m.clock(at)
    } else {
        at.to_zoned_datetime(m.tz.clone())
            .strftime("%b %-d")
            .to_string()
    }
}

/// A worker with no claim: what it is, how long ago it was seen, and the task that
/// places it.
fn past_row(page: &mut Page<'_, '_>, past: &Past) {
    let m = page.m;
    let w = page.w;
    let cols = Columns::new(w);
    let ago = past
        .member
        .last_seen
        .map_or_else(String::new, |at| m.ago(at));
    let seen = if past.member.live(m.now) {
        format!("idle {ago}")
    } else {
        format!("seen {ago} ago")
    };
    let head = worker_head(cols, &past.member, "○", Pen::new(Ink::Fg2), false).right(
        w,
        seen,
        Pen::new(Ink::Fg3),
    );
    let mut note = format!(
        "no claim · last held {}, {} {}",
        past.task,
        past.how,
        when(m, past.at)
    );
    let at = cols.agent + 1;
    let room = w.saturating_sub(at);
    // Cut to one line as ever, but what the count leaves out is said in full.
    let text = if uncounted(m, past) {
        note = format!("{note} · {UNCOUNTED}");
        folded(&note, room)
    } else {
        vec![note]
    };
    let mut lines = vec![head];
    for text in text {
        lines.push(Line::default().put(at, room, text, Pen::new(Ink::Fg3)));
    }
    page.row(&past.member.agent, lines);
}

/// What the row of an idle worker that `idle` leaves out says of it.
const UNCOUNTED: &str = "no launcher, not in the idle count";

/// Whether `past` reads as idle while the overview's count of idle workers, which this
/// tab shows, leaves it out: no launcher started it.
fn uncounted(m: &Model<'_>, past: &Past) -> bool {
    past.member.launcher.is_none() && past.member.live(m.now)
}

/// The finished workers: one line, or each on its own when open.
fn finished(page: &mut Page<'_, '_>, all: &[&Past], expand: bool) {
    if all.is_empty() {
        return;
    }
    if expand {
        for past in all {
            past_row(page, past);
        }
        return;
    }
    let m = page.m;
    let names: Vec<String> = all.iter().map(|p| p.member.agent.to_string()).collect();
    let last = all
        .iter()
        .filter_map(|p| p.member.last_seen)
        .max()
        .map_or_else(String::new, |at| format!(" · last seen {}", when(m, at)));
    let n = all.len();
    let tail = format!("{last}    e");
    let head = format!("+ {n} finished · ");
    let room = page.w.saturating_sub(2 + cells(&head) + cells(&tail));
    let mut names = names.join(", ");
    if cells(&names) > room {
        let kept = take_width(&names, usize::from(room.saturating_sub(1)));
        names = format!("{kept}…");
    }
    page.text(2, format!("{head}{names}{tail}"), Pen::new(Ink::Fg3));
}

/// `3 holding · 1 idle · 2 finished · ready 4`.
fn counts(p: &ProjectTeam) -> String {
    let mut parts = vec![format!("{} holding", p.holders())];
    if !p.idle.is_empty() {
        parts.push(format!("{} idle", p.idle.len()));
    }
    if !p.finished.is_empty() {
        parts.push(format!("{} finished", p.finished.len()));
    }
    if p.ready > 0 {
        parts.push(format!("ready {}", p.ready));
    }
    parts.join(" · ")
}

/// `APP  1st mac:orchestrator  active 1m`, its counts on the right.
fn project_head(page: &mut Page<'_, '_>, p: &ProjectTeam) {
    let m = page.m;
    let w = page.w;
    let mut line = Line::default()
        .put(0, 12, p.key.as_str().to_uppercase(), Pen::bold(Ink::Fg))
        .then(w, "  1st ", Pen::new(Ink::Fg3));
    let first = p.first.as_ref().and_then(|a| m.team.orchestrator(a));
    line = match first {
        _ if !m.team.responders_known() => line.then(w, "not known", Pen::new(Ink::Fg3)),
        None => {
            let ink = if p.active() { Ink::Warn } else { Ink::Fg3 };
            line.then(w, "none", Pen::new(ink))
        }
        Some(o) => {
            let seen_now = o.member.live(m.now);
            let ink = if seen_now { Ink::Agent } else { Ink::Fg2 };
            let ago = o.member.last_seen.map_or_else(String::new, |at| m.ago(at));
            let state = if seen_now { "active" } else { "quiet" };
            line.then(w, o.member.agent.to_string(), Pen::new(ink))
                .then(w, format!("  {state} {ago}"), Pen::new(ink))
        }
    };
    let mut extras = Vec::new();
    if !p.on_you.is_empty() {
        let ids: Vec<String> = p.on_you.iter().map(ToString::to_string).collect();
        let words = format!("◆ {} on you: {}", p.on_you.len(), ids.join(", "));
        extras.push((words, Pen::new(Ink::You)));
    }
    if p.watching > 0 {
        extras.push((format!("+{} watching", p.watching), Pen::new(Ink::Fg3)));
    }
    // What doesn't fit beside the responder goes on the next line, before the counts.
    let mut under = Line::default();
    for (text, pen) in extras {
        if under.segs.is_empty() && line.end() + 2 + cells(&text) <= w {
            line = line.then(w, format!("  {text}"), pen);
        } else if under.segs.is_empty() {
            under = under.put(2, w.saturating_sub(2), text, pen);
        } else {
            under = under.then(w, format!("  {text}"), pen);
        }
    }
    let counts = counts(p);
    if under.segs.is_empty() && line.fits(w, &counts) {
        page.push(line.right(w, counts, Pen::new(Ink::Fg3)));
    } else {
        page.push(line);
        if under.segs.is_empty() {
            under = under.put(2, w.saturating_sub(2), counts, Pen::new(Ink::Fg3));
        } else if under.fits(w, &counts) {
            under = under.right(w, counts, Pen::new(Ink::Fg3));
        } else {
            page.push(under);
            under = Line::default().put(2, w.saturating_sub(2), counts, Pen::new(Ink::Fg3));
        }
        page.push(under);
    }
    rule(page);
}

fn rule(page: &mut Page<'_, '_>) {
    page.push(Line {
        rule: true,
        ..Line::default()
    });
}

/// One project's section: its head, its claims, its idle and finished workers.
fn project(page: &mut Page<'_, '_>, p: &ProjectTeam, expand: bool) {
    project_head(page, p);
    for work in &p.holding {
        holding_row(page, work);
    }
    for past in &p.idle {
        past_row(page, past);
    }
    finished(page, &p.finished.iter().collect::<Vec<_>>(), expand);
    page.blank();
}

/// The projects that get a section: the ones not paused, and the paused ones too when
/// the folds are open.
fn sections<'m>(m: &'m Model<'_>, expand: bool) -> impl Iterator<Item = &'m ProjectTeam> {
    m.team
        .projects
        .iter()
        .filter(move |p| p.listed() && (expand || !p.paused))
}

fn project_column(page: &mut Page<'_, '_>, options: &Options) {
    let m = page.m;
    let w = page.w;
    let n = sections(m, options.expand).count();
    let grouped = match options.group {
        Group::Project => "grouped by project (g: by machine, by orchestrator)",
        Group::Machine => "grouped by machine (g: by orchestrator, by project)",
        Group::Orchestrator => "grouped by orchestrator (g: by project, by machine)",
    };
    let after = format!("{n} · {grouped}");
    // Where the other groupings don't fit, the key alone is named.
    let after = if cells(&after) + 10 > w {
        format!("{} (g)", after.split(" (").next().unwrap_or_default())
    } else {
        after
    };
    page.section("PROJECTS", &after);
    let cols = Columns::new(w);
    let mut head = Line::default().put(cols.agent, 10, "agent", Pen::new(Ink::Fg3));
    if let Some(at) = cols.kind {
        let room = cols.launcher.unwrap_or(cols.claim) - at - 1;
        let words = if room < 12 { "kind" } else { "kind · model" };
        head = head.put(at, room, words, Pen::new(Ink::Fg3));
    }
    if let Some(at) = cols.launcher {
        head = head.put(at, 10, "launcher", Pen::new(Ink::Fg3));
    }
    head = head.put(cols.claim, 6, "claim", Pen::new(Ink::Fg3)).right(
        cols.lease,
        "lease",
        Pen::new(Ink::Fg3),
    );
    page.push(head);
    page.blank();
    match options.group {
        Group::Project => {
            for p in sections(m, options.expand) {
                project(page, p, options.expand);
            }
        }
        Group::Machine => by_machine(page, options.expand),
        Group::Orchestrator => by_orchestrator(page, options.expand),
    }
    paused(page, options.expand, false);
    footer(page);
}

/// Each machine's workers: its claims, then its idle and finished ones.
fn by_machine(page: &mut Page<'_, '_>, expand: bool) {
    let m = page.m;
    let shown: Vec<&ProjectTeam> = sections(m, expand).collect();
    let machine = |member: &Member| member.agent.machine().to_string();
    let machines: BTreeSet<String> = shown
        .iter()
        .flat_map(|p| {
            let holding = p.holding.iter().map(|w| machine(&w.member));
            let past = p.idle.iter().chain(&p.finished).map(|x| machine(&x.member));
            holding.chain(past)
        })
        .collect();
    for name in &machines {
        let here = |member: &Member| member.agent.machine().to_string() == *name;
        let holding: Vec<&Work> = shown
            .iter()
            .flat_map(|p| &p.holding)
            .filter(|w| here(&w.member))
            .collect();
        let idle: Vec<&Past> = shown
            .iter()
            .flat_map(|p| &p.idle)
            .filter(|x| here(&x.member))
            .collect();
        let done: Vec<&Past> = shown
            .iter()
            .flat_map(|p| &p.finished)
            .filter(|x| here(&x.member))
            .collect();
        let agents: BTreeSet<&AgentId> = holding.iter().map(|w| &w.member.agent).collect();
        let past = if m.team.listed {
            format!(" · {} idle · {} finished", idle.len(), done.len())
        } else {
            String::new()
        };
        let words = format!("{} holding{past}", agents.len());
        let w = page.w;
        page.push(
            Line::default()
                .put(0, w / 2, name.to_uppercase(), Pen::bold(Ink::Fg))
                .right(w, words, Pen::new(Ink::Fg3)),
        );
        rule(page);
        for work in holding {
            holding_row(page, work);
        }
        for past in idle {
            past_row(page, past);
        }
        finished(page, &done, expand);
        page.blank();
    }
}

/// Teal while the orchestrator was seen lately, gray once quiet.
fn orchestrator_ink(m: &Model<'_>, o: &Orchestrator) -> Ink {
    if o.member.live(m.now) {
        Ink::Agent
    } else {
        Ink::Fg2
    }
}

/// The head of the projects under no orchestrator, grouped by one.
fn unanswered(m: &Model<'_>) -> &'static str {
    if m.team.responders_known() {
        "no current orchestrator is 1st:"
    } else {
        "1st responder not known:"
    }
}

/// Each current orchestrator's projects, then the projects none of them is first for.
fn by_orchestrator(page: &mut Page<'_, '_>, expand: bool) {
    let m = page.m;
    let mut left: Vec<&ProjectTeam> = sections(m, expand).collect();
    for o in m.team.current() {
        let mine: Vec<&ProjectTeam> = left
            .iter()
            .filter(|p| p.first.as_ref() == Some(&o.member.agent))
            .copied()
            .collect();
        if mine.is_empty() {
            continue;
        }
        left.retain(|p| p.first.as_ref() != Some(&o.member.agent));
        let w = page.w;
        let ink = orchestrator_ink(m, o);
        page.push(
            Line::default()
                .put(0, w, o.member.agent.to_string(), Pen::bold(ink))
                .then(w, "  its projects", Pen::new(Ink::Fg3)),
        );
        for p in mine {
            project(page, p, expand);
        }
    }
    if !left.is_empty() {
        page.text(0, unanswered(m), Pen::new(Ink::Fg3));
        for p in left {
            project(page, p, expand);
        }
    }
}

/// The paused projects in one gray line, `short` for the narrow form.
fn paused(page: &mut Page<'_, '_>, expand: bool, short: bool) {
    let m = page.m;
    let paused: Vec<&ProjectTeam> = m
        .team
        .projects
        .iter()
        .filter(|p| p.paused && p.listed())
        .collect();
    if paused.is_empty() {
        return;
    }
    let since = |p: &ProjectTeam| {
        p.first
            .as_ref()
            .and_then(|a| m.team.orchestrator(a))
            .and_then(|o| Some((o.member.agent.clone(), o.member.last_seen?)))
    };
    let words = if let [p] = paused.as_slice()
        && !short
    {
        let first = since(p).map_or_else(
            || "1st none".to_owned(),
            |(agent, at)| format!("its 1st {agent} quiet since {}", when(m, at)),
        );
        format!(
            "{} · {} ready · no worker's claim · {first}",
            p.key, p.ready
        )
    } else {
        paused
            .iter()
            .map(|p| {
                let first = since(p).map_or_else(
                    || "1st none".to_owned(),
                    |(_, at)| format!("1st quiet since {}", when(m, at)),
                );
                format!("{} · {} ready · {first}", p.key, p.ready)
            })
            .collect::<Vec<_>>()
            .join("   ")
    };
    let fold = if expand { "" } else { "    e" };
    let w = page.w;
    let lines = folded(&format!("{words}{fold}"), w.saturating_sub(8));
    for (i, text) in lines.iter().enumerate() {
        let head = if i == 0 { "paused" } else { "" };
        page.push(Line::default().put(0, 6, head, Pen::new(Ink::Fg3)).put(
            8,
            w.saturating_sub(8),
            text.clone(),
            Pen::new(Ink::Fg3),
        ));
    }
}

/// The team's totals under the sections.
fn footer(page: &mut Page<'_, '_>) {
    let m = page.m;
    let (idle, _) = idle_words(m, false);
    let mut words = format!("idle workers {idle} · ready queue {}", m.counts.ready);
    // Every worker holding or idle, whether or not it has a row; without the agents
    // list the idle aren't known, so no count of them.
    let workers: BTreeSet<&AgentId> = m
        .team
        .projects
        .iter()
        .flat_map(|p| {
            p.holding
                .iter()
                .map(|w| &w.member.agent)
                .chain(p.idle.iter().map(|x| &x.member.agent))
        })
        .chain(
            m.team
                .untied
                .iter()
                .filter(|a| a.launcher.is_some() && a.live(m.now))
                .map(|a| &a.agent),
        )
        .collect();
    let mut machines: BTreeMap<String, usize> = BTreeMap::new();
    for agent in workers {
        *machines.entry(agent.machine().to_string()).or_default() += 1;
    }
    let on: Vec<String> = machines
        .iter()
        .map(|(name, n)| format!("on {name} {n}"))
        .collect();
    if m.team.listed && !on.is_empty() {
        words.push_str(" · workers ");
        words.push_str(&on.join(", "));
    }
    words.push_str(" · an orchestrator may answer for several");
    page.blank();
    for line in super::wrap(&words, page.w) {
        page.text(0, line, Pen::new(Ink::Fg3));
    }
}

/// Paints `line` on row `y` of `area`.
fn paint_line(c: &mut Canvas, line: &Line, area: Rect, y: u16, selected: bool) {
    let Rect { x, width: w, .. } = area;
    if let Some(band) = line.band {
        c.panel(Rect::new(x, y, w, 1), band);
    }
    let mut end = x;
    for seg in &line.segs {
        if seg.at >= w {
            continue;
        }
        let pen = match (seg.pen.bg(), line.band) {
            (None, Some(band)) => seg.pen.on(band),
            _ => seg.pen,
        };
        end = c.text_in(x + seg.at, y, &seg.text, seg.room.min(w - seg.at), pen);
    }
    if line.rule {
        let from = if line.segs.is_empty() { x } else { end + 1 };
        if from + 1 < x + w {
            c.rule(from, y, x + w - from, Ink::Line);
        }
    }
    if let Some((share, tone)) = line.ring {
        c.mark(
            Rect::new(x + w.saturating_sub(2), y, 2, 1),
            Graphic::Lease { left: share, tone },
        );
    }
    if let Some((bar, ink)) = line.edge {
        c.text(x.saturating_sub(1), y, bar, Pen::new(ink));
    }
    if selected {
        c.text(x.saturating_sub(1), y, "›", Pen::bold(Ink::Fg));
    }
}

/// Paints `lines` from `from` into `rows` rows of `area`, with the selection and each
/// agent row's click, which opens its detail.
fn paint(c: &mut Canvas, lines: &[Line], area: Rect, from: usize, view: View<'_>, rows: u16) {
    let mut marked = None;
    for (y, line) in (area.y..area.y + rows).zip(lines.iter().skip(from)) {
        let chosen = line.row.is_some() && line.row == view.selected;
        let first = chosen && marked != line.row;
        if first {
            marked = line.row;
        }
        paint_line(c, line, area, y, first);
        let over = Rect::new(area.x, y, area.width, 1);
        if chosen {
            c.highlight(over);
        }
        if let Some(agent) = line.row.and_then(|r| view.agents.get(r)) {
            c.hot(over, Target::Agent(agent.clone()));
        }
    }
}

/// What a painted column's rows stand for: their agents, and the one selected.
#[derive(Debug, Clone, Copy)]
struct View<'a> {
    agents: &'a [AgentId],
    selected: Option<usize>,
}

/// The lines the selected row is on: its first and last.
fn span_of(lines: &[Line], selected: Option<usize>) -> Option<(usize, usize)> {
    let is = |l: &Line| l.row.is_some() && l.row == selected;
    let first = lines.iter().position(is)?;
    let last = lines.iter().rposition(is)?;
    Some((first, last))
}

/// The left column from `options.left_from`, which stays within it, or far enough to
/// show a row the keys have just selected in it, with a count of what is hidden each way.
fn paint_left(
    c: &mut Canvas,
    lines: &[Line],
    area: Rect,
    agents: &[AgentId],
    options: &mut Options,
) -> Column {
    let height = usize::from(area.height);
    let over = lines.len() > height;
    // At the end only the count above takes a row.
    let most = if over {
        lines.len() - height.saturating_sub(1)
    } else {
        0
    };
    // The counts take a row each, where there is something to count.
    let shown = |from: usize| match from {
        _ if !over => height,
        0 => height.saturating_sub(1),
        from if from >= most => height.saturating_sub(1),
        _ => height.saturating_sub(2),
    };
    let mut from = usize::from(options.left_from).min(most);
    if options.follow
        && let Some((first, last)) = span_of(lines, options.selected)
    {
        if options.selected == Some(0) {
            // The first row brings back the head above it.
            from = 0;
        }
        if last >= from + shown(from) {
            from = (last + 1)
                .saturating_sub(height.saturating_sub(2))
                .min(most);
        }
        from = from.min(first);
    }
    options.left_from = u16::try_from(from).unwrap_or(u16::MAX);
    let rows = u16::try_from(shown(from)).unwrap_or(u16::MAX);
    let above = u16::from(from > 0);
    let view = View {
        agents,
        selected: options.selected,
    };
    let body = Rect::new(area.x, area.y + above, area.width, rows);
    paint(c, lines, body, from, view, rows);
    let mut count = |y: u16, arrow: char, hidden: usize| {
        if hidden > 0 {
            let text = format!("{arrow} +{hidden} more lines");
            c.text_in(area.x, y, &text, area.width, Pen::new(Ink::Fg3));
        }
    };
    count(area.y, '↑', from);
    let below = lines.len().saturating_sub(from + usize::from(rows));
    count(body.y + rows, '↓', below);
    Column {
        area,
        most: u16::try_from(most).unwrap_or(u16::MAX),
    }
}

/// `lines` from `options.from`, which stays within them, with a count of what is hidden
/// each way; returns the furthest it goes.
fn paint_scrolled(
    c: &mut Canvas,
    lines: &[Line],
    area: Rect,
    agents: &[AgentId],
    options: &mut Options,
) -> u16 {
    let total = lines.len();
    let over = total > usize::from(area.height);
    // Scrolled, a row each way says what is hidden.
    let rows = if over {
        area.height.saturating_sub(2)
    } else {
        area.height
    };
    let most = total.saturating_sub(usize::from(rows));
    let mut from = usize::from(options.from);
    if options.follow
        && let Some((first, last)) = span_of(lines, options.selected)
    {
        from = from
            .max((last + 1).saturating_sub(usize::from(rows)))
            .min(first);
    }
    let from = from.min(most);
    options.from = u16::try_from(from).unwrap_or(u16::MAX);
    let body = Rect::new(area.x, area.y + u16::from(over), area.width, rows);
    let view = View {
        agents,
        selected: options.selected,
    };
    paint(c, lines, body, from, view, rows);
    if over {
        more_marker(c, area.x, area.y, area.width, from, true);
        more_marker(c, area.x, body.y + rows, area.width, most - from, false);
    }
    u16::try_from(most).unwrap_or(u16::MAX)
}

/// The narrow form's one column; returns the furthest it scrolls.
fn narrow(m: &Model<'_>, c: &mut Canvas, options: &mut Options, rows: &mut Vec<AgentId>) -> u16 {
    narrow_chrome(m, c);
    let w = c.width().saturating_sub(2);
    let top = 3;
    let room = c.height().saturating_sub(top + 1);
    let mut page = Page::new(m, w, rows);
    narrow_lines(&mut page, options);
    let lines = page.lines;
    settle(options, rows);
    let area = Rect::new(1, top, w, room);
    let most = paint_scrolled(c, &lines, area, rows, options);
    key_row(c, options.group);
    most
}

/// The tab's name and the counts, in two short rows.
fn narrow_chrome(m: &Model<'_>, c: &mut Canvas) {
    let end = c.width().saturating_sub(1);
    c.panel(Rect::new(0, 0, c.width(), 1), Ink::Panel);
    let at = c.text(1, 0, "muster", Pen::bold(Ink::Fg));
    let taken = chip(m, c, at + 2, 0) + 1;
    let (dot, state, ink) = liveness(m);
    let clock = m.clock(m.now);
    let room = end.saturating_sub(taken);
    if cells(dot) + cells(&state) + cells(&clock) + 2 <= room {
        let x = c
            .text_right(end, 0, &clock, Pen::new(Ink::Fg))
            .saturating_sub(1);
        let x = c.text_right(x, 0, &state, Pen::new(ink));
        c.text_right(x, 0, dot, Pen::new(ink));
    } else if cells(dot) <= room {
        c.text_right(end, 0, dot, Pen::new(ink));
    }
    let k = m.counts;
    let (idle, idle_pen) = idle(m);
    let at = c.spans(
        1,
        1,
        &[
            (&format!("{} working", k.working), Pen::new(Ink::Fg)),
            (" · ", Pen::new(Ink::Fg3)),
            (&format!("idle {idle}"), idle_pen),
            (" · ", Pen::new(Ink::Fg3)),
            (&format!("ready {}", k.ready), Pen::new(Ink::Fg)),
            (" · health ", Pen::new(Ink::Fg3)),
        ],
    );
    health_words(m, c, at, 1);
}

/// The narrow form's columns: the name, the machine, the kind, the claim.
#[derive(Debug, Clone, Copy)]
struct Slim {
    name: u16,
    machine: u16,
    /// None where there is no room for it.
    kind: Option<u16>,
    claim: u16,
}

impl Slim {
    const fn new(w: u16) -> Self {
        if w >= 50 {
            Self {
                name: 2,
                machine: 15,
                kind: Some(26),
                claim: 33,
            }
        } else {
            Self {
                name: 2,
                machine: 14,
                kind: None,
                claim: 21,
            }
        }
    }

    /// Where the column after the machine starts.
    const fn after_machine(self) -> u16 {
        match self.kind {
            Some(at) => at,
            None => self.claim,
        }
    }

    /// `line` with a worker's kind, where there is room for it.
    fn kind_of(self, line: Line, member: &Member) -> Line {
        match self.kind {
            Some(at) => line.put(
                at,
                self.claim - at - 1,
                member.kind.clone(),
                Pen::new(Ink::Fg3),
            ),
            None => line,
        }
    }

    /// A name without its machine, then the machine in a column of its own.
    fn head(self, glyph: &str, glyph_ink: Ink, name: &str, machine: &str, pen: Pen) -> Line {
        Line::default()
            .put(0, 1, glyph.to_owned(), Pen::new(glyph_ink))
            .put(
                self.name,
                self.machine - self.name - 1,
                name.to_owned(),
                pen,
            )
            .put(
                self.machine,
                self.after_machine() - self.machine - 1,
                machine.to_owned(),
                Pen::new(Ink::Fg3),
            )
    }
}

fn narrow_lines(page: &mut Page<'_, '_>, options: &Options) {
    narrow_orchestrators(page, options);
    let m = page.m;
    match options.group {
        Group::Project => {
            for p in sections(m, options.expand) {
                narrow_project(page, p, options.expand);
            }
        }
        Group::Machine => narrow_by_machine(page, options.expand),
        Group::Orchestrator => {
            let mut left: Vec<&ProjectTeam> = sections(m, options.expand).collect();
            for o in m.team.current() {
                let (mine, rest): (Vec<_>, Vec<_>) = left
                    .into_iter()
                    .partition(|p| p.first.as_ref() == Some(&o.member.agent));
                left = rest;
                if !mine.is_empty() {
                    let ink = orchestrator_ink(m, o);
                    page.text(0, o.member.agent.to_string(), Pen::bold(ink));
                }
                for p in mine {
                    narrow_project(page, p, options.expand);
                }
            }
            if !left.is_empty() {
                page.text(0, unanswered(m), Pen::new(Ink::Fg3));
            }
            for p in left {
                narrow_project(page, p, options.expand);
            }
        }
    }
    paused(page, options.expand, true);
    narrow_people(page);
    narrow_untied(page);
}

fn narrow_orchestrators(page: &mut Page<'_, '_>, options: &Options) {
    let m = page.m;
    let w = page.w;
    let slim = Slim::new(w);
    let current: Vec<&Orchestrator> = m.team.current().collect();
    let inferred = if m.team.inferred { " · inferred" } else { "" };
    let count = if m.team.listed {
        format!(" {}{inferred}", current.len())
    } else {
        String::new()
    };
    page.push(
        Line::default()
            .put(0, w, "ORCHESTRATORS", Pen::bold(Ink::Fg2))
            .then(w, count, Pen::new(Ink::Fg3)),
    );
    if let Some((why, ink)) = unlisted(m) {
        page.text(0, why, Pen::new(ink));
    }
    for o in current {
        let seen_now = o.member.live(m.now);
        let ink = if seen_now { Ink::Agent } else { Ink::Fg2 };
        let machine = o.member.agent.machine().to_string();
        let mut line = slim.head("◑", ink, o.member.agent.name(), &machine, Pen::new(ink));
        let age = o.member.last_seen.map_or_else(String::new, |at| m.ago(at));
        let projects = slim.after_machine();
        let to = w.saturating_sub(cells(&age) + 1);
        if m.team.inferred {
            line = line.put(
                projects,
                to.saturating_sub(projects),
                "not known",
                Pen::new(Ink::Fg3),
            );
        } else {
            let first: Vec<String> = o.first.iter().map(ToString::to_string).collect();
            line = line.put(
                projects,
                to.saturating_sub(projects),
                first.join(" "),
                Pen::new(Ink::Fg),
            );
            for p in &o.second {
                line = line.then(to, format!(" {p} 2nd"), Pen::new(Ink::Fg3));
            }
        }
        let mut lines = vec![line.right(w, age, Pen::new(ink))];
        for task in &o.member.claims {
            lines.push(Line::default().put(
                slim.name,
                w.saturating_sub(slim.name),
                format!("holds {task}"),
                Pen::new(Ink::Fg2),
            ));
        }
        page.row(&o.member.agent, lines);
    }
    others(page, options);
    page.blank();
}

/// `APP  1st orchestrator mac · 3 holding`.
fn narrow_head(page: &mut Page<'_, '_>, p: &ProjectTeam) {
    let m = page.m;
    let w = page.w;
    let mut line = Line::default()
        .put(0, 8, p.key.as_str().to_uppercase(), Pen::bold(Ink::Fg))
        .then(w, "  1st ", Pen::new(Ink::Fg3));
    let first = p.first.as_ref().and_then(|a| m.team.orchestrator(a));
    line = match first {
        _ if !m.team.responders_known() => line.then(w, "not known", Pen::new(Ink::Fg3)),
        None => {
            let ink = if p.active() { Ink::Warn } else { Ink::Fg3 };
            line.then(w, "none", Pen::new(ink))
        }
        Some(o) => {
            let seen_now = o.member.live(m.now);
            let ink = if seen_now { Ink::Agent } else { Ink::Fg2 };
            let line = line
                .then(w, o.member.agent.name().to_owned(), Pen::new(ink))
                .then(
                    w,
                    format!(" {}", o.member.agent.machine()),
                    Pen::new(Ink::Fg3),
                );
            if seen_now {
                line
            } else {
                let ago = o.member.last_seen.map_or_else(String::new, |at| m.ago(at));
                line.then(w, format!(" quiet {ago}"), Pen::new(Ink::Fg2))
            }
        }
    };
    let mut rest = vec![(format!(" · {} holding", p.holders()), Pen::new(Ink::Fg3))];
    if !p.on_you.is_empty() {
        rest.push((format!(" ◆ {}", p.on_you.len()), Pen::new(Ink::You)));
    }
    if p.watching > 0 {
        rest.push((format!(" +{} watching", p.watching), Pen::new(Ink::Fg3)));
    }
    if p.ready > 0 {
        rest.push((format!(" · ready {}", p.ready), Pen::new(Ink::Fg3)));
    }
    // A part that doesn't fit goes to the next line, never cut.
    for (text, pen) in rest {
        if line.end() + cells(&text) > w {
            page.push(std::mem::take(&mut line));
            let text = text.trim_start_matches([' ', '·']);
            line = Line::default().put(2, w.saturating_sub(2), text.to_owned(), pen);
        } else {
            line = line.then(w, text, pen);
        }
    }
    page.push(line);
}

/// A claim in one line: name, machine, kind, task, and its lease or state.
fn narrow_holding(page: &mut Page<'_, '_>, work: &Work) {
    let m = page.m;
    let w = page.w;
    let slim = Slim::new(w);
    let strip = m.strips.iter().find(|s| s.task == work.task);
    let machine = work.member.agent.machine().to_string();
    let name = work.member.agent.name();
    let head = slim.head("◑", Ink::Fg2, name, &machine, Pen::new(Ink::Fg));
    let mut line = slim.kind_of(head, &work.member).put(
        slim.claim,
        w.saturating_sub(slim.claim),
        work.task.to_string(),
        Pen::new(Ink::Fg),
    );
    if let Some(s) = strip {
        let (words, ink, _) = lease_words(m, s);
        // Narrow, a wait is `waiting #88`.
        let mut words = words.replace(" · PR #", " #");
        if !line.fits(w, &words) {
            // The pull request's number goes last.
            words = words.replace("waiting ", "");
        }
        line = line.right(w, words, Pen::new(ink));
        line.edge = edge(s.attention);
    }
    page.row(&work.member.agent, [line]);
}

/// A worker with no claim in one line: `idle 4m · app-38`.
fn narrow_past(page: &mut Page<'_, '_>, past: &Past) {
    let m = page.m;
    let w = page.w;
    let slim = Slim::new(w);
    let machine = past.member.agent.machine().to_string();
    let name = past.member.agent.name();
    let ago = past
        .member
        .last_seen
        .map_or_else(String::new, |at| m.ago(at));
    let state = if past.member.live(m.now) {
        "idle"
    } else {
        "seen"
    };
    let head = slim.head("○", Ink::Fg2, name, &machine, Pen::new(Ink::Fg2));
    let line = slim.kind_of(head, &past.member).right(
        w,
        format!("{state} {ago} · {}", past.task),
        Pen::new(Ink::Fg3),
    );
    let mut lines = vec![line];
    if uncounted(m, past) {
        let room = w.saturating_sub(slim.name);
        for text in folded(UNCOUNTED, room) {
            lines.push(Line::default().put(slim.name, room, text, Pen::new(Ink::Fg3)));
        }
    }
    page.row(&past.member.agent, lines);
}

fn narrow_finished(page: &mut Page<'_, '_>, all: &[&Past], expand: bool) {
    if expand {
        for past in all {
            narrow_past(page, past);
        }
    } else if !all.is_empty() {
        page.text(
            Slim::new(page.w).name,
            format!("+ {} finished", all.len()),
            Pen::new(Ink::Fg3),
        );
    }
}

fn narrow_project(page: &mut Page<'_, '_>, p: &ProjectTeam, expand: bool) {
    narrow_head(page, p);
    for work in &p.holding {
        narrow_holding(page, work);
    }
    for past in &p.idle {
        narrow_past(page, past);
    }
    narrow_finished(page, &p.finished.iter().collect::<Vec<_>>(), expand);
    page.blank();
}

fn narrow_by_machine(page: &mut Page<'_, '_>, expand: bool) {
    let m = page.m;
    let shown: Vec<&ProjectTeam> = sections(m, expand).collect();
    let mut machines: BTreeSet<String> = BTreeSet::new();
    for p in &shown {
        machines.extend(
            p.holding
                .iter()
                .map(|w| w.member.agent.machine().to_string()),
        );
        machines.extend(
            p.idle
                .iter()
                .chain(&p.finished)
                .map(|x| x.member.agent.machine().to_string()),
        );
    }
    for name in &machines {
        page.text(0, name.to_uppercase(), Pen::bold(Ink::Fg));
        let here = |member: &Member| member.agent.machine().to_string() == *name;
        for work in shown.iter().flat_map(|p| &p.holding) {
            if here(&work.member) {
                narrow_holding(page, work);
            }
        }
        for past in shown.iter().flat_map(|p| &p.idle) {
            if here(&past.member) {
                narrow_past(page, past);
            }
        }
        let done: Vec<&Past> = shown
            .iter()
            .flat_map(|p| &p.finished)
            .filter(|x| here(&x.member))
            .collect();
        narrow_finished(page, &done, expand);
        page.blank();
    }
}

/// People and views by name, the machines of one name on one line.
fn narrow_people(page: &mut Page<'_, '_>) {
    let m = page.m;
    if m.team.people.is_empty() {
        return;
    }
    page.blank();
    let count = if m.team.listed {
        format!(" {}", m.team.people.len())
    } else {
        String::new()
    };
    page.push(
        Line::default()
            .put(0, page.w, "PEOPLE AND VIEWS", Pen::bold(Ink::Fg2))
            .then(page.w, count, Pen::new(Ink::Fg3)),
    );
    let w = page.w;
    let slim = Slim::new(w);
    for same in m
        .team
        .people
        .chunk_by(|a, b| a.agent.name() == b.agent.name())
    {
        let first = &same[0];
        let machines: Vec<String> = same.iter().map(|p| p.agent.machine().to_string()).collect();
        let machines = machines.join(", ");
        let (what, did) = person(first);
        let mut words = what.to_owned();
        if what == "person"
            && let Some(at) = first.last_seen
        {
            words = format!("{what} · {did} {}", m.ago(at));
        }
        let room = w.saturating_sub(slim.machine + cells(&words) + 1);
        let line = Line::default()
            .put(
                slim.name,
                slim.machine - slim.name - 1,
                first.agent.name().to_owned(),
                Pen::new(Ink::Fg2),
            )
            .put(slim.machine, room, machines, Pen::new(Ink::Fg3))
            .right(w, words, Pen::new(Ink::Fg3));
        let mut lines = vec![line];
        for task in same.iter().flat_map(|p| &p.claims) {
            lines.push(Line::default().put(
                slim.name + 1,
                w.saturating_sub(slim.name + 1),
                format!("holds {task}"),
                Pen::new(Ink::Fg2),
            ));
        }
        page.row(&first.agent, lines);
    }
}

fn narrow_untied(page: &mut Page<'_, '_>) {
    let m = page.m;
    if m.team.untied.is_empty() {
        return;
    }
    page.blank();
    page.push(
        Line::default()
            .put(0, page.w, "NOT TIED TO A PROJECT", Pen::bold(Ink::Fg2))
            .then(
                page.w,
                format!(" {}", m.team.untied.len()),
                Pen::new(Ink::Fg3),
            ),
    );
    let w = page.w;
    let slim = Slim::new(w);
    for a in &m.team.untied {
        let machine = a.agent.machine().to_string();
        let seen = a
            .last_seen
            .map_or_else(String::new, |at| format!(" · seen {}", m.ago(at)));
        let line = slim
            .head("○", Ink::Fg3, a.agent.name(), &machine, Pen::new(Ink::Fg2))
            .right(w, format!("{}{seen}", a.kind), Pen::new(Ink::Fg3));
        page.row(&a.agent, [line]);
    }
}
