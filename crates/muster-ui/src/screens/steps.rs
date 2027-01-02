//! The graph's by-step mode (`g`; docs/procedures.md, "The UI"): the live runs of each
//! project's procedure in one column a step, so it answers "where does each piece of work
//! stand?". The same content as lines below [`NARROW_BELOW`] columns, without pixels or after
//! `t`, and where a procedure has more steps than the pane holds columns. With no live run it
//! says what it is for and how a run starts, over the steps of the procedures defined, empty.

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model"
)]

use muster_api::TaskView;
use muster_core::TaskId;
use ratatui_core::layout::Rect;

use super::graph::{Options, SERVES, focus_words};
use super::{
    NARROW_BELOW, Screen, chip, every_view_keys, more_marker, own_row, tab_row, team, wrap,
};
use crate::canvas::{Canvas, Pen, Pixels, Target, width};
use crate::keys::{Does, On, may, must, tab};
use crate::model::{Display, Model};
use crate::roadmaps::within;
use crate::runs::{self, Board, Column};
use crate::theme::Ink;
use crate::words::counted;

/// The narrowest column a step has, with the gap after it: room for an id, a badge and an age.
const COLUMN: u16 = 22;

/// The gap between two columns.
const GAP: u16 = 2;

/// The first row of what scrolls, in the wide form.
const TOP: u16 = 4;

/// The rows of a card: its id, its title, whom it waits on, and the blank under it.
const CARD: usize = 4;

/// The boards of the runs, or with `focus` of those under it alone, and whether none has a run:
/// then they are the steps of what is defined, empty.
fn boards<'a>(m: &Model<'a>, focus: Option<&TaskId>) -> (Vec<Board<'a>>, bool) {
    let mut boards = runs::boards(m.snapshot);
    if let Some(top) = focus {
        let scope = within(m.snapshot, top);
        for column in boards.iter_mut().flat_map(|b| &mut b.columns) {
            column.tasks.retain(|t| scope.contains(&t.id));
        }
        boards.retain(|b| b.runs() > 0);
    }
    let idle = boards.is_empty();
    if idle {
        boards = runs::empty_boards(m.snapshot);
        boards.retain(|b| focus.is_none_or(|top| *b.project == top.project));
    }
    (boards, idle)
}

/// Draws the runs by step in `screen`'s form from row `options.from` of them; returns how far
/// they scroll.
pub(super) fn draw(m: &Model<'_>, c: &mut Canvas, screen: Screen, options: &Options) -> u16 {
    let (boards, idle) = boards(m, options.focus.as_ref());
    let said = summary(m, &boards, idle, options);
    // How a run starts is no answer to what a phase has.
    let explains = idle && options.focus.is_none();
    let cols = c.width();
    let most_steps = boards.iter().map(|b| b.columns.len()).max().unwrap_or(0);
    let holds = usize::from((cols.saturating_sub(2) + GAP) / COLUMN);
    let narrow = screen.is_text() || cols < NARROW_BELOW || c.pixels() == Pixels::TextOnly;
    let graph = must(Does::ByStep).saying("graph");
    let all_of_it = options.focus.is_some().then(|| must(Does::WholeGraph));
    let address = options.address();
    if narrow {
        c.panel(Rect::new(0, 0, cols, 1), Ink::Panel);
        let at = c.text(1, 0, "muster", Pen::bold(Ink::Fg));
        let at = c.text(at + 1, 0, tab(Screen::Graph).0, Pen::bold(Ink::Fg));
        chip(m, c, at + 2, 0);
    } else {
        tab_row(m, c, Screen::Graph);
        team::overview_line(m, c);
    }
    let most = if narrow || most_steps > holds {
        let top = if narrow { 2 } else { 3 };
        lines(m, c, &boards, (&said, explains), top, options.from)
    } else {
        columns(m, c, &boards, (&said, explains), options.from)
    };
    if narrow {
        let mut own = vec![graph];
        own.extend(all_of_it);
        every_view_keys(c, screen, &own, &address);
    } else {
        let mut own = vec![graph];
        own.extend(all_of_it);
        own.extend([may(Does::Down), may(Does::Up)]);
        own_row(c, On::Graph, &own, &address);
    }
    most
}

/// `7 runs by step, the longest there first`, or that there are none.
fn summary(m: &Model<'_>, boards: &[Board<'_>], idle: bool, options: &Options) -> String {
    if let Some(under) = focus_words(m, options) {
        let runs: usize = boards.iter().map(Board::runs).sum();
        return match runs {
            0 => format!("no live run {under}"),
            n => format!("{} by step {under}", counted(n, "live run")),
        };
    }
    if idle {
        return "no task follows a live run of a procedure".to_owned();
    }
    let runs: usize = boards.iter().map(Board::runs).sum();
    format!(
        "{} by step · the longest there first",
        counted(runs, "live run")
    )
}

/// What the view says of itself with no live run: what it lists, how a run starts, and that
/// there is no procedure to start one of, in lines of at most `room` cells.
fn explained(m: &Model<'_>, boards: &[Board<'_>], room: u16) -> Vec<(String, Pen)> {
    // One that is defined here; until those are read, one that a run has pinned, which is
    // defined too; a name to fill in when none is known.
    let mut names: Vec<&str> = boards.iter().map(|b| b.name).collect();
    if runs::defined(m.snapshot).is_none() {
        names.extend(m.snapshot.procedures.iter().map(|p| p.name.as_str()));
    }
    let pr = names.iter().find(|name| **name == "pr");
    let name = pr.or(names.first()).copied().unwrap_or("NAME");
    let mut said = vec![
        (
            "by step: each live run, under the step it is at".to_owned(),
            Ink::Fg2,
        ),
        (
            format!("start one:  muster create TITLE --procedure {name}"),
            Ink::Fg,
        ),
        (
            format!("        or  muster procedure start ID {name}"),
            Ink::Fg,
        ),
    ];
    let not_read = runs::not_defined(m.snapshot);
    if not_read.is_empty() && runs::defined(m.snapshot).is_some_and(<[_]>::is_empty) {
        said.push((
            "no procedure is defined yet; to define one:".to_owned(),
            Ink::Warn,
        ));
        said.push(("    muster procedure define FILE".to_owned(), Ink::Fg));
    }
    said.extend(not_read.into_iter().map(|line| (line, Ink::Warn)));
    let lines = |(text, ink): (String, Ink)| {
        // Kept as it is where it fits: wrapping would take its indent.
        let fits = width(&text) <= usize::from(room);
        let lines = if fits { vec![text] } else { wrap(&text, room) };
        lines.into_iter().map(move |line| (line, Pen::new(ink)))
    };
    said.into_iter().flat_map(lines).collect()
}

/// What a board's title says after it: how many runs, and that its steps weren't read.
fn about(board: &Board<'_>) -> String {
    let runs = match board.runs() {
        0 => "no runs".to_owned(),
        n => counted(n, "run"),
    };
    if board.known {
        runs
    } else {
        format!("{runs} · its steps aren't read: only those with a run are here")
    }
}

/// How a task stands on its card: its glyph and its ink.
fn standing(m: &Model<'_>, task: &TaskView) -> (Display, Ink) {
    let display = m.display_of(task);
    let ink = match display {
        Display::OnYou => Ink::You,
        Display::Claimed | Display::Ready => Ink::Fg,
        _ => Ink::Fg2,
    };
    (display, ink)
}

/// The rounds past the first, and how long the run has been there: `round 2 · 26m`.
fn age(m: &Model<'_>, task: &TaskView) -> String {
    runs::at(task).map_or_else(String::new, |at| {
        let for_ = runs::at_for(m, &at);
        match at.round {
            0 | 1 => for_,
            round => format!("round {round} · {for_}"),
        }
    })
}

/// The rows a board takes: its title, its steps' names, and its longest column's cards.
fn rows_of(board: &Board<'_>) -> usize {
    let most = board.columns.iter().map(|c| c.tasks.len()).max();
    // A board with no run at all has only its title and its steps' names.
    2 + CARD * most.unwrap_or(0)
}

fn to_u16(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

/// The rows on screen of what scrolls.
#[derive(Clone, Copy)]
struct Window {
    top: u16,
    from: usize,
    rows: u16,
}

impl Window {
    /// The pane's row of `row`, when it shows.
    fn at(self, row: usize) -> Option<u16> {
        row.checked_sub(self.from)
            .filter(|r| *r < usize::from(self.rows))
            .map(|r| self.top + to_u16(r))
    }
}

/// The wide form: a board under another, a column a step.
fn columns(
    m: &Model<'_>,
    c: &mut Canvas,
    boards: &[Board<'_>],
    (summary, idle): (&str, bool),
    from: u16,
) -> u16 {
    let cols = c.width();
    let room = cols.saturating_sub(2);
    c.text_in(1, 2, summary, room, Pen::new(Ink::Fg2));
    let said = if idle {
        explained(m, boards, room)
    } else {
        Vec::new()
    };
    // What the view says of itself scrolls with the boards, and a blank sets it off.
    let above = if said.is_empty() { 0 } else { said.len() + 1 };
    let total: usize = above + boards.iter().map(|b| rows_of(b) + 1).sum::<usize>();
    let rows = c.height().saturating_sub(TOP + 2);
    let most = to_u16(total.saturating_sub(usize::from(rows)));
    let window = Window {
        top: TOP,
        from: usize::from(from.min(most)),
        rows,
    };
    for (row, (text, pen)) in said.iter().enumerate() {
        if let Some(y) = window.at(row) {
            c.text_in(1, y, text, room, *pen);
        }
    }
    let mut row = above;
    for board in boards {
        if let Some(y) = window.at(row) {
            let at = c.text_in(1, y, &board.title(), room, Pen::bold(Ink::Fg));
            let left = room.saturating_sub(at);
            let at = c.text_in(at + 2, y, &about(board), left, Pen::new(Ink::Fg3));
            c.rule(at + 1, y, cols.saturating_sub(at + 2), Ink::Line);
        }
        let n = to_u16(board.columns.len()).max(1);
        let each = (room + GAP) / n;
        for (column, i) in board.columns.iter().zip(0..) {
            let area = (1 + each * i, each.saturating_sub(GAP));
            step_column(m, c, column, area, row + 1, window);
        }
        row += rows_of(board) + 1;
    }
    let right = cols.saturating_sub(18);
    let below = total.saturating_sub(window.from + usize::from(rows));
    more_marker(c, right, 3, 17, window.from, true);
    more_marker(c, right, c.height().saturating_sub(2), 17, below, false);
    most
}

/// How many runs are at a step: `2 runs`, never a bare number, which would read as a round.
fn at_it(n: usize) -> String {
    if n == 0 {
        "none".to_owned()
    } else {
        counted(n, "run")
    }
}

/// A step's name with how many runs are at it, and a card for each.
fn step_column(
    m: &Model<'_>,
    c: &mut Canvas,
    column: &Column<'_>,
    (x, w): (u16, u16),
    top: usize,
    window: Window,
) {
    let n = column.tasks.len();
    if let Some(y) = window.at(top) {
        let ink = if n > 0 { Ink::Fg } else { Ink::Fg3 };
        let count = format!("  {}", at_it(n));
        let name_w = w.saturating_sub(to_u16(width(&count)));
        let at = c.text_in(x, y, &column.step, name_w, Pen::bold(ink));
        c.text(at, y, &count, Pen::new(Ink::Fg3));
    }
    for (i, task) in column.tasks.iter().enumerate() {
        card(m, c, task, (x, w), top + 1 + CARD * i, window);
    }
}

/// A run's card: its task's glyph and id with how long it has been there, its title, and whom
/// or what the step waits on.
fn card(
    m: &Model<'_>,
    c: &mut Canvas,
    task: &TaskView,
    (x, w): (u16, u16),
    row: usize,
    window: Window,
) {
    let (display, ink) = standing(m, task);
    let bg = match display {
        Display::OnYou => Ink::YouBg,
        Display::Claimed | Display::Ready => Ink::Panel2,
        _ => Ink::Panel,
    };
    let room = w.saturating_sub(2);
    let target = || Target::Task(task.id.clone());
    if let Some(y) = window.at(row) {
        c.panel(Rect::new(x, y, w, 1), bg);
        let head = format!("{} {}", display.glyph(), task.id);
        let at = c.text_in(x + 1, y, &head, room, Pen::bold(ink).on(bg));
        // The round gives way to the id, then the age.
        let age = age(m, task);
        let last = age.rsplit(" · ").next().unwrap_or_default();
        let fits = |words: &&str| at + 1 + to_u16(width(words)) < x + w;
        if let Some(words) = [age.as_str(), last].into_iter().find(fits) {
            c.text_right(x + w - 1, y, words, Pen::new(Ink::Fg2).on(bg));
        }
        c.hot(Rect::new(x, y, w, 1), target());
    }
    if let Some(y) = window.at(row + 1) {
        c.panel(Rect::new(x, y, w, 1), bg);
        c.text_in(
            x + 1,
            y,
            task.title.as_str(),
            room,
            Pen::new(Ink::Fg2).on(bg),
        );
        c.hot(Rect::new(x, y, w, 1), target());
    }
    if let Some(y) = window.at(row + 2) {
        c.panel(Rect::new(x, y, w, 1), bg);
        let waits = runs::waits_on(m, task);
        let ink = if display == Display::OnYou {
            Ink::You
        } else {
            Ink::Fg3
        };
        c.text_in(x + 1, y, &waits, room, Pen::new(ink).on(bg));
        c.hot(Rect::new(x, y, w, 1), target());
    }
}

/// A line of the text form, and the task a click on it opens.
type Line<'a> = (Vec<(String, Pen)>, Option<&'a TaskView>);

/// The text form: each board's steps in order, each with its runs, two lines a run.
fn lines(
    m: &Model<'_>,
    c: &mut Canvas,
    boards: &[Board<'_>],
    (summary, idle): (&str, bool),
    top: u16,
    from: u16,
) -> u16 {
    let mut out: Vec<Line<'_>> = vec![(vec![(summary.to_owned(), Pen::new(Ink::Fg2))], None)];
    if idle {
        let said = explained(m, boards, c.width().saturating_sub(2));
        out.extend(said.into_iter().map(|line| (vec![line], None)));
    }
    for board in boards {
        out.push((Vec::new(), None));
        let title = vec![
            (board.title(), Pen::bold(Ink::Fg)),
            (format!("  {}", about(board)), Pen::new(Ink::Fg3)),
        ];
        out.push((title, None));
        for column in &board.columns {
            let n = column.tasks.len();
            let ink = if n > 0 { Ink::Fg2 } else { Ink::Fg3 };
            let head = vec![
                (format!(" {}", column.step), Pen::bold(ink)),
                (format!("  {}", at_it(n)), Pen::new(Ink::Fg3)),
            ];
            out.push((head, None));
            for task in &column.tasks {
                let (display, ink) = standing(m, task);
                let head = format!("  {} {} ", display.glyph(), task.id);
                let title = task.title.as_str().to_owned();
                let spans = vec![(head, Pen::bold(ink)), (title, Pen::new(ink))];
                out.push((spans, Some(task)));
                let mut words = format!("     {} · {}", age(m, task), runs::waits_on(m, task));
                if let Some(awaited) = runs::live(task).and_then(|run| run.awaits.as_ref())
                    && !words.contains(&awaited.to_string())
                {
                    words = format!("{words} {SERVES} {awaited}");
                }
                out.push((vec![(words, Pen::new(Ink::Fg3))], Some(task)));
            }
        }
    }
    let room = c.width().saturating_sub(2);
    // But for the key row, and the two that say what is above and below.
    let rows = usize::from(c.height().saturating_sub(top + 2));
    let most = to_u16(out.len().saturating_sub(rows));
    let from = usize::from(from.min(most));
    for (y, (spans, task)) in (top..).zip(out.iter().skip(from).take(rows)) {
        let mut at = 1;
        for (text, pen) in spans {
            at = c.text_in(at, y, text, (room + 1).saturating_sub(at), *pen);
        }
        if let Some(task) = task {
            let area = Rect::new(0, y, c.width(), 1);
            c.hot(area, Target::Task(task.id.clone()));
        }
    }
    more_marker(c, 1, top - 1, room, from, true);
    let below = out.len().saturating_sub(from + rows);
    more_marker(c, 1, c.height().saturating_sub(2), room, below, false);
    most
}
