//! The overview (wireframes 01 and 02): does anything need me? Three columns from 150
//! cells, two below that. The left column leads with what needs the human, or, when
//! nothing does, says so with the receipt of what was checked; the middle has the
//! agents' strips; the right has the horizon, the machines, the vitals and the
//! monitoring chain. In two columns the right one folds under the agents, the machines
//! first, so that they are near the top.
//!
//! It is a fixed dashboard: only the agents' list scrolls. When its strips don't fit,
//! it shows the ones that do and counts the rest over and under them, and in two
//! columns it leaves the machines, the horizon and the vitals under it their place.
//!
//! On a tall pane the three columns use the height: more of what was recorded, the
//! board's counts in words, more lines for each agent, more of the horizon and taller
//! charts. The two-column form is drawn as it is on any height.

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model"
)]

use muster_api::{CheckLevel, DoctorCheck};
use muster_core::doctor::{
    BACKUP_FAIL_AGE, BACKUP_WARN_AGE, MEMORY_WARN_PERCENT, READ_LATENCY_P95, WRITE_LATENCY_P95,
};
use muster_core::{AgentId, TaskId};
use ratatui_core::layout::Rect;

use super::machines::{self, Form as MachineForm};
use super::{
    Screen, TOO_OLD, calm_head, check_mark, failing_lines, idle_words, key_row, more_marker,
    more_need_you, not_yet, push_words, responder_words, section, silent_lines, tab_row, team,
    unread_words, window, wrap,
};
use crate::canvas::{Canvas, List, Pen, Target, fit};
use crate::graphic::{Axis, Graphic, Rung, Tone};
use crate::keys::tab;
use crate::markdown;
use crate::model::{
    self, Attention, ComingKind, Display, EARLIER, Freshness, Model, NeedsYou, Orchestrator,
    ProjectTeam, QUIET_AFTER, RECENT, SEEN_WITHIN, Strip, Yours, short,
};
use crate::runs;
use crate::theme::Ink;
use crate::words::{counted, span};

/// The left column's width: the wireframe's 42 cells, more on a wide pane.
const fn left_width(cols: u16) -> u16 {
    if cols >= 160 { 46 } else { 42 }
}

pub(super) fn draw(m: &Model<'_>, c: &mut Canvas) {
    tab_row(m, c, Screen::Overview);
    team::overview_line(m, c);
    let top = 3;
    let rows = c.height().saturating_sub(top + 1);
    let w = c.width();
    let left_w = left_width(w);
    c.vrule(left_w + 2, top, rows, Ink::Line);
    let mid_x = left_w + 4;
    if w >= 150 {
        let mid_w = (w - mid_x) * 52 / 100;
        let right_x = mid_x + mid_w + 2;
        c.vrule(right_x - 1, top, rows, Ink::Line);
        left(m, c, 1, top, left_w, Stretch::Tall);
        let mid_end = agents(m, c, mid_x, top, mid_w - 1, rows, Stretch::Tall);
        let right_end = right(m, c, right_x + 1, top, w - right_x - 2);
        // What the columns leave at their feet lists the checks: the right column's
        // first, which is about health, then the middle's.
        checks(
            m,
            c,
            &[
                (right_x + 1, right_end, w - right_x - 2),
                (mid_x, mid_end, mid_w - 1),
            ],
        );
    } else {
        let mid_w = w - mid_x - 1;
        left(m, c, 1, top, left_w, Stretch::Fixed);
        folded(m, c, mid_x, top, mid_w);
    }
    key_row(c, Screen::Overview, false);
}

/// Whether a column takes the rows its pane has to spare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stretch {
    /// A column of the three-column form, as tall as the pane.
    Tall,
    /// The two-column form, whose right column folds under the agents: as drawn.
    Fixed,
}

/// How the right column is drawn under the agents in two columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Under {
    machines: MachineForm,
    /// How many horizon items are listed.
    horizon: usize,
    /// How many vitals sit side by side.
    across: u16,
}

/// The forms of the right column where it and the agents don't both fit whole, the
/// tallest first: the machines' form and the most horizon items.
const FOLDED: [(MachineForm, usize); 5] = [
    (MachineForm::Full, 4),
    (MachineForm::Short, 4),
    (MachineForm::Short, 2),
    (MachineForm::Line, 2),
    (MachineForm::Line, 1),
];

/// The strips the agents' list keeps before the column under it takes a shorter form.
const FOLDED_STRIPS: u16 = 4;

/// The strips the agents' list keeps on a pane too short for the column under it.
const LEAST_STRIPS: u16 = 2;

/// The narrowest column that holds two vitals side by side.
const TWO_VITALS: u16 = 52;

/// The rows of the agents' column apart from its strips: its head, the bands, the gap
/// under them and the ready queue's line.
fn agents_chrome(m: &Model<'_>) -> u16 {
    band_rows(m).saturating_add(3)
}

/// Two columns: the agents, and the right column folded under them. When both fit
/// whole, that is what is drawn. Else the right column takes a shorter form, its
/// vitals side by side, and the agents' list scrolls in the rows it leaves, so the
/// machines and the vitals keep their place however many agents there are.
fn folded(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) {
    let rows = rows_from(c, y);
    let each = strip_rows(form_of(m)) + 1;
    let n = u16::try_from(m.strips.len()).unwrap_or(u16::MAX);
    let chrome = agents_chrome(m);
    let need = chrome.saturating_add(n.saturating_mul(each).max(1));
    // The rows the agents have over a column of this form, and the blank between.
    let room = |c: &Canvas, under: Under| {
        let mut scratch = c.scratch();
        let height = under_agents(m, &mut scratch, x, 0, w, under);
        rows.saturating_sub(height + 1)
    };
    let mut under = Under {
        machines: MachineForm::Full,
        horizon: m.horizon.len().min(HORIZON),
        across: 1,
    };
    let mut left = room(c, under);
    if left < need {
        // The fewest rows with that many strips and the "+N more" under them.
        let holding = |strips: u16| need.min(chrome + 1 + strips * each);
        for (machines, horizon) in FOLDED {
            under = Under {
                machines,
                horizon: m.horizon.len().min(horizon),
                across: if w >= TWO_VITALS { 2 } else { 1 },
            };
            left = room(c, under);
            if left >= holding(FOLDED_STRIPS) {
                break;
            }
        }
        left = left.max(holding(LEAST_STRIPS));
    }
    let y = agents(m, c, x, y, w, left, Stretch::Fixed);
    let y = under_agents(m, c, x, y + 1, w, under);
    watching(m, c, x, y + 1, w);
}

/// The machines, the horizon and the vitals under the agents; returns the row after.
fn under_agents(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16, under: Under) -> u16 {
    let mut y = y;
    if machines::column_rows(m, under.machines) > 0 {
        y = machines::column(m, c, x, y, w, under.machines) + 1;
    }
    let y = horizon(m, c, x, y, w, under.horizon) + 1;
    vitals(m, c, x, y, w, 0, under.across)
}

/// How many lines "recorded" shows when no rows are spare.
const RECORDED: usize = 6;

/// How many horizon items show when no rows are spare.
const HORIZON: usize = 7;

/// The most rows a strip takes beyond its own, for its note and older notes.
const STRIP_EXTRA: u16 = 10;

/// The most rows a vital's chart grows by.
const CHART_EXTRA: u16 = 4;

/// The rows from `y` down to the key row.
fn rows_from(c: &Canvas, y: u16) -> u16 {
    c.height().saturating_sub(1).saturating_sub(y)
}

/// The left column: needs you (01), or the all-clear and its receipt (02); then the
/// board. On a tall pane, "recorded" lists more, then the board's rows say their
/// counts in words.
fn left(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16, stretch: Stretch) {
    let mut y = y;
    if let Freshness::CannotVouch { last_good, why } = &m.freshness {
        y = cannot_vouch(m, c, x, y, w, *last_good, why) + 1;
    }
    y = if m.needs_you.is_empty() {
        all_clear(m, c, x, y, w)
    } else {
        needs_you(m, c, x, y, w)
    };
    let shown = m.recorded.len().min(RECORDED);
    let recorded_rows = 2 + u16::try_from(shown.max(1)).unwrap_or(u16::MAX);
    let projects = u16::try_from(m.board.len()).unwrap_or(u16::MAX);
    let board_rows = 1 + projects + legend_rows(w);
    let mut spare = match stretch {
        Stretch::Tall => rows_from(c, y).saturating_sub(2 + recorded_rows + board_rows),
        Stretch::Fixed => 0,
    };
    let more = usize::from(spare).min(m.recorded.len() - shown);
    spare -= u16::try_from(more).unwrap_or(0);
    // Board words first, then what was recorded before the last 2 hours.
    let words = spare >= projects;
    if words {
        spare -= projects;
    }
    let earlier = if spare >= 2 && shown + more == m.recorded.len() {
        usize::from(spare - 1).min(m.earlier.len())
    } else {
        0
    };
    y = recorded(m, c, x, y + 1, w, shown + more, earlier);
    board(m, c, x, y + 1, w, words);
}

fn needs_you(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) -> u16 {
    section(
        c,
        x,
        y,
        w,
        "NEEDS YOU",
        &[(&m.needs_you.len().to_string(), Pen::new(Ink::You))],
    );
    let mut y = y + 1;
    for (i, item) in m.needs_you.iter().enumerate() {
        let rest = m.needs_you.len() - i;
        // The first always has its card; one that would run off the pane, or leave no row to
        // count those after it, is a line, as are the rest.
        let after = card(m, &mut c.scratch(), item, x, y, w);
        let counted_after = u16::from(rest > 1);
        if i > 0 && after + counted_after > c.height().saturating_sub(1) {
            return queued(m, c, &m.needs_you[i..], x, y, w) + 1;
        }
        y = card(m, c, item, x, y, w) + 1;
    }
    y
}

/// The items of the queue that have no room for a card, a line each while they fit, and how
/// many more there are; returns the row after them.
fn queued(m: &Model<'_>, c: &mut Canvas, items: &[NeedsYou], x: u16, y: u16, w: u16) -> u16 {
    let mut y = y;
    let rows = usize::from(rows_from(c, y));
    let fits = if items.len() <= rows {
        items.len()
    } else {
        rows.saturating_sub(1)
    };
    for item in &items[..fits] {
        let at = c.spans(
            x,
            y,
            &[
                ("◆ ", Pen::new(Ink::You)),
                (&item.id.to_string(), Pen::bold(Ink::Fg)),
            ],
        );
        let end = c.text_right(x + w, y, &m.ago(item.since), Pen::new(Ink::You));
        let room = end.saturating_sub(at + 2);
        c.text_in(at + 1, y, &item.asked(), room, Pen::new(Ink::Fg2));
        c.hot(Rect::new(x, y, w, 1), Target::Task(item.id.clone()));
        y += 1;
    }
    let more = items.len() - fits;
    if more > 0 {
        more_need_you(c, x, y, w, more);
        y += 1;
    }
    y
}

/// `text` on one line, in quotes.
fn quoted(text: &str) -> String {
    format!("“{}”", markdown::flat(text))
}

/// What a card asks, in the agent's words, in at most `most` rows: the block's reason, or its
/// oldest open question with its options, then a line that has the second, or counts the rest
/// ([`super::queue`] has them all).
fn asks(item: &NeedsYou, room: u16, most: usize) -> Vec<(String, Pen)> {
    let Some((first, others)) = item.questions.split_first() else {
        let lines = wrap(&quoted(&item.question), room).into_iter().take(most);
        return lines.map(|l| (l, Pen::new(Ink::Fg))).collect();
    };
    let mut out: Vec<(String, Pen)> = Vec::new();
    let lines = wrap(&quoted(&first.question), room);
    out.extend(lines.into_iter().take(4).map(|l| (l, Pen::new(Ink::Fg))));
    let options = first
        .options
        .iter()
        .map(|o| format!("· {}", markdown::flat(o)));
    out.extend(options.map(|o| (o, Pen::new(Ink::Fg2))));
    let left = most.saturating_sub(usize::from(!others.is_empty()));
    if out.len() > left {
        out.truncate(left.saturating_sub(1));
        out.push(("· …".to_owned(), Pen::new(Ink::Fg3)));
    }
    if let Some(next) = others.first() {
        let more = match others.len() {
            1 => format!("and {}: {}", next.n, quoted(&next.question)),
            n => format!("and {n} more questions"),
        };
        out.push((more, Pen::new(Ink::Fg2)));
    }
    out
}

/// The command that answers `item`'s oldest question, or shows its task.
fn command(item: &NeedsYou, room: u16) -> Vec<String> {
    match item.questions.first() {
        Some(q) => answer(&item.id, q.n, room),
        None => vec![show(&item.id)],
    }
}

/// The command that shows a blocked task.
pub(super) fn show(id: &TaskId) -> String {
    format!("$ muster show {id} --notes")
}

/// The command that answers question `n` of task `id`: on two rows, as a shell takes it, where
/// one has no room for the whole of it.
pub(super) fn answer(id: &TaskId, n: u32, room: u16) -> Vec<String> {
    let head = format!("$ muster decision answer {id} {n}");
    let whole = format!("{head} --answer -");
    if crate::canvas::width(&whole) <= usize::from(room) {
        vec![whole]
    } else {
        vec![format!("{head} \\"), "    --answer -".to_owned()]
    }
}

/// A card of what waits on you, outlined in indigo (01): a question for you, or a block.
fn card(m: &Model<'_>, c: &mut Canvas, item: &NeedsYou, x: u16, y: u16, w: u16) -> u16 {
    let inner = x + 2;
    let room = w.saturating_sub(4);
    let mut row = y + 1;
    let at = c.spans(
        inner,
        row,
        &[
            ("◆ ", Pen::new(Ink::You)),
            (
                if item.questions.is_empty() {
                    "BLOCKED ON YOU  "
                } else {
                    "ASKS YOU  "
                },
                Pen::bold(Ink::You),
            ),
            (&item.id.to_string(), Pen::bold(Ink::Fg)),
        ],
    );
    let age = m.ago(item.since);
    let _ = at;
    c.text_right(x + w - 2, row, &age, Pen::new(Ink::You));
    row += 1;
    c.text_in(inner, row, &item.title, room, Pen::new(Ink::Fg));
    row += 2;
    let who = item.asked_by.as_ref().map(ToString::to_string);
    let at = c.text_in(
        inner,
        row,
        &who.unwrap_or_default(),
        room,
        Pen::new(Ink::Agent),
    );
    c.text_in(
        at,
        row,
        &match item.questions.first() {
            Some(q) => format!(" asks, question {}:", q.n),
            None => "blocked --on person:".to_owned(),
        },
        (inner + room).saturating_sub(at),
        Pen::new(Ink::Fg2),
    );
    row += 1;
    let most = if item.questions.is_empty() { 4 } else { 8 };
    for (line, pen) in asks(item, room, most) {
        c.text_in(inner, row, &line, room, pen);
        row += 1;
    }
    let why = match (item.questions.is_empty(), item.block.is_some()) {
        (true, _) => "blocked on a person",
        (false, false) => "the question is for you",
        (false, true) => "for you, and the task is blocked",
    };
    let at = c.text(inner, row, "why you   ", Pen::new(Ink::Fg3));
    let left = |at: u16| (inner + room).saturating_sub(at);
    c.text_in(at, row, why, left(at), Pen::new(Ink::Fg2));
    row += 1;
    if let Some(step) = &item.step {
        let at = c.text(inner, row, "its run   ", Pen::new(Ink::Fg3));
        let words = format!("waits at {} · {}", step.badge(), runs::at_for(m, step));
        c.text_in(at, row, &words, left(at), Pen::new(Ink::You));
        row += 1;
    }
    let mut holding = m.holding_words(item, "no open task waits on it");
    if let Some(ids) = item.holding.as_ref().filter(|ids| !ids.is_empty()) {
        holding = format!("{holding} · {}", counted(ids.len(), "task"));
    }
    let at = c.text(inner, row, "holding   ", Pen::new(Ink::Fg3));
    c.text_in(
        at,
        row,
        &holding,
        (inner + room).saturating_sub(at),
        Pen::new(Ink::Fg2),
    );
    row += 1;
    for line in command(item, room) {
        c.panel(Rect::new(inner, row, room, 1), Ink::Panel);
        c.text_in(inner, row, &line, room, Pen::new(Ink::Fg2));
        row += 1;
    }
    frame(c, x, y, w, row - y + 1, Ink::You);
    c.hot(
        Rect::new(x, y, w, row - y + 1),
        Target::Task(item.id.clone()),
    );
    row + 1
}

/// A box drawn in `ink` around `w` × `h` cells at `(x, y)`.
fn frame(c: &mut Canvas, x: u16, y: u16, w: u16, h: u16, ink: Ink) {
    if w < 2 || h < 2 {
        return;
    }
    let pen = Pen::new(ink);
    let bar = "─".repeat(usize::from(w - 2));
    c.text(x, y, &format!("┌{bar}┐"), pen);
    c.text(x, y + h - 1, &format!("└{bar}┘"), pen);
    for row in y + 1..y + h - 1 {
        c.text(x, row, "│", pen);
        c.text(x + w - 1, row, "│", pen);
    }
}

/// What the all-clear gives up on a short pane, so that what would break the calm,
/// and where that is pushed, stay on the screen.
#[derive(Debug, Clone, Copy)]
struct Squeeze {
    /// The two silence rules of several orchestrators, in one line.
    fold: bool,
    /// The blank rows dropped: the one over what would break the calm, then the one
    /// over the receipt.
    gaps: u8,
    /// The receipt's lines kept beside its warnings and failures; the rest are counted.
    calm: usize,
    /// Whether the paused projects keep their line.
    paused: bool,
    /// The failing checks listed under the head.
    failing: usize,
    /// The receipt's warnings and failures kept.
    warned: usize,
}

/// The most failing checks listed under the head.
const FAILING: usize = 3;

/// One line of the receipt: how it went, what was checked, and its source.
type Check = (Option<CheckLevel>, String, String);

/// The all-clear (02), cut no more than it takes to hold its escalation line: the
/// silence rules fold first, then the blank rows go, then receipt lines that warn of
/// nothing. Under the box of an old answer, or an alarm over failing checks, that may not
/// do: the paused projects' line goes next, then failing checks past the first, and at last
/// the receipt's own warnings are counted too.
fn all_clear(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) -> u16 {
    let receipt = receipt(m);
    let warned = receipt.iter().filter(|line| warns(line)).count();
    let calm = receipt.len() - warned;
    let whole = Squeeze {
        fold: false,
        gaps: 0,
        calm,
        paused: true,
        failing: FAILING,
        warned,
    };
    let tight = Squeeze {
        fold: true,
        gaps: 2,
        calm: 0,
        ..whole
    };
    let least = Squeeze {
        paused: false,
        failing: 1,
        ..tight
    };
    let squeeze = [(false, 0), (true, 0), (true, 1), (true, 2)]
        .map(|(fold, gaps)| Squeeze {
            fold,
            gaps,
            ..whole
        })
        .into_iter()
        // Leaving out one line alone saves no row: the count takes its place.
        .chain(
            (0..calm.saturating_sub(1))
                .rev()
                .map(|calm| Squeeze { calm, ..tight }),
        )
        .chain(
            (1..=FAILING)
                .rev()
                .map(|failing| Squeeze { failing, ..least }),
        )
        .chain((0..warned).rev().map(|warned| Squeeze { warned, ..least }))
        .find(|s| {
            let pushed = calm_column(m, &mut c.scratch(), x, y, w, &receipt, *s).0;
            // The key row is the pane's last.
            pushed + 1 < c.height()
        })
        .unwrap_or(Squeeze { warned: 0, ..least });
    calm_column(m, c, x, y, w, &receipt, squeeze).1
}

/// The calm stated in words, and the receipt that backs it. Returns the row of the
/// escalation line, and the row after the column.
fn calm_column(
    m: &Model<'_>,
    c: &mut Canvas,
    x: u16,
    y: u16,
    w: u16,
    receipt: &[Check],
    squeeze: Squeeze,
) -> (u16, u16) {
    let vouch = matches!(m.freshness, Freshness::Live { .. });
    let (head, ink) = calm_head(m);
    c.text_in(x, y, &head, w, Pen::bold(ink));
    let y = if vouch {
        let after = failing_lines(m, c, x, y + 1, w, squeeze.failing);
        if after > y + 1 {
            let (_, _, fail) = m.check_levels();
            let more = match fail.saturating_sub(squeeze.failing) {
                0 => String::new(),
                more => format!("+{more} more · "),
            };
            let all = format!("{more}$ muster doctor · {}", tab(Screen::Health).0);
            c.text_in(x, after, &all, w, Pen::new(Ink::Fg2));
            after
        } else {
            y
        }
    } else {
        y
    };
    let y = silent_lines(m, c, x, y + 1, w) - 1;
    let checked = m.snapshot.answered_at.map_or_else(
        || "never answered".to_owned(),
        |at| {
            format!(
                "checked {} · {} ago · polling /v1",
                m.clock_s(at),
                m.ago(at)
            )
        },
    );
    c.text_in(x, y + 1, &checked, w, Pen::new(Ink::Fg3));
    let mut y = y + if squeeze.gaps < 2 { 3 } else { 2 };
    section(c, x, y, w, "RECEIPT: WHAT WAS CHECKED", &[]);
    y += 1;
    let shown = kept(receipt, squeeze);
    for (level, text, source) in &shown {
        receipt_line(c, x, y, w, *level, text, source, vouch);
        y += 1;
    }
    let left_out = receipt.len() - shown.len();
    if left_out > 0 {
        // A failure left out is still called one.
        let of = |level: CheckLevel| {
            let all = receipt.iter().filter(|l| l.0 == Some(level)).count();
            all - shown.iter().filter(|l| l.0 == Some(level)).count()
        };
        let what = match (of(CheckLevel::Fail), of(CheckLevel::Warn)) {
            (0, 0) => "no warning".to_owned(),
            (0, warn) => counted(warn, "warning"),
            (fail, 0) => counted(fail, "failure"),
            (fail, warn) => format!("{}, {}", counted(fail, "failure"), counted(warn, "warning")),
        };
        let more = format!("+{left_out} more, {what}");
        c.text_in(x + 2, y, &more, w.saturating_sub(2), Pen::new(Ink::Fg3));
        y += 1;
    }
    if squeeze.paused {
        y = paused(m, c, x, y, w);
    }
    y += u16::from(squeeze.gaps < 1);
    y = breaks_the_calm(m, c, x, y, w, squeeze.fold);
    // The escalation path that works while the UI is closed: your push target.
    let pushed = y;
    let at = c.text(x, y, "→ pushed while closed  ", Pen::new(Ink::Fg2));
    let (text, ink) = match m.push() {
        Yours::Known(Some(target)) => (format!("to {target}"), Ink::Fg),
        Yours::Known(None) => ("nowhere · inbox only".to_owned(), Ink::Fg2),
        _ => push_words(m, false),
    };
    c.text_in(at, y, &text, (x + w).saturating_sub(at), Pen::new(ink));
    y += 2;
    section(c, x, y, w, "YOU CAN LEAVE FOR", &[]);
    y += 1;
    let coming = |h: &&model::Coming| h.kind != ComingKind::You && h.at > m.now;
    let next = m.horizon.iter().find(coming);
    let at = c.text(x, y, "next known  ", Pen::new(Ink::Fg3));
    match next {
        Some(h) => {
            let text = format!("{} {}", m.clock(h.at), h.what);
            c.text_in(at, y, &text, (x + w).saturating_sub(at), Pen::new(Ink::Fg));
        }
        None => {
            c.text_in(
                at,
                y,
                &format!("none in {}", span(model::HORIZON)),
                (x + w).saturating_sub(at),
                Pen::new(Ink::Fg2),
            );
        }
    }
    y += 1;
    let at = c.text(x, y, "estimate    ", Pen::new(Ink::Fg3));
    not_yet(c, at, y, (x + w).saturating_sub(at), "");
    (pushed, y + 1)
}

/// The rules that would put something in front of the human, a line each, the two silence
/// ones in one with `fold`; returns the row after them.
fn breaks_the_calm(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16, fold: bool) -> u16 {
    section(c, x, y, w, "WHAT WOULD BREAK THE CALM", &[]);
    let mut y = y + 1;
    let silence = short(SEEN_WITHIN);
    let silent = format!("1st responder silent {silence}, work waiting");
    let either = format!("1st responder silent {silence}, or a project's");
    let stale = format!("an answer over {} old: it can't vouch", span(m.stale_after));
    let mut rules = vec![
        "a worker blocks on a person, or asks you",
        "a health check reaches fail",
        &stale,
    ];
    // The per-project rule needs a second orchestrator, so one alone isn't told of it.
    match (m.team.several().is_some(), fold) {
        (false, _) => rules.push(&silent),
        (true, false) => rules.extend([&silent, "a busy project's 1st quiet, another live"]),
        (true, true) => rules.push(&either),
    }
    for rule in rules {
        c.text(x, y, "·", Pen::new(Ink::Fg3));
        c.text_in(x + 2, y, rule, w.saturating_sub(2), Pen::new(Ink::Fg));
        y += 1;
    }
    y
}

/// Whether a receipt line is a warning or a failure, the last to be left out.
const fn warns(line: &Check) -> bool {
    matches!(line.0, Some(CheckLevel::Warn | CheckLevel::Fail))
}

/// The receipt's lines that `squeeze` keeps, in its order: of its warnings and failures, the
/// failures first, and of the others, the checks not made are the first left out.
fn kept(receipt: &[Check], squeeze: Squeeze) -> Vec<&Check> {
    let (mut alarms, mut others): (Vec<usize>, Vec<usize>) =
        (0..receipt.len()).partition(|i| warns(&receipt[*i]));
    alarms.sort_by_key(|i| receipt[*i].0 != Some(CheckLevel::Fail));
    alarms.truncate(squeeze.warned);
    others.sort_by_key(|i| receipt[*i].0.is_none());
    others.truncate(squeeze.calm);
    receipt
        .iter()
        .enumerate()
        .filter(|(i, _)| alarms.contains(i) || others.contains(i))
        .map(|(_, line)| line)
        .collect()
}

/// The receipt's lines: each a check that would have put something in front of the
/// human, with its source. `None` is a check not made, and its source says why.
fn receipt(m: &Model<'_>) -> Vec<Check> {
    let ok_if = |good: bool| {
        Some(if good {
            CheckLevel::Ok
        } else {
            CheckLevel::Warn
        })
    };
    let mut out = vec![(
        ok_if(!m.needs_you.iter().any(|n| n.block.is_some())),
        format!(
            "{} blocked on a person",
            m.needs_you.iter().filter(|n| n.block.is_some()).count()
        ),
        "list --status blocked".to_owned(),
    )];
    let questions: usize = m.needs_you.iter().map(|n| n.questions.len()).sum();
    out.push((
        ok_if(questions == 0),
        format!("{} open for you", counted(questions, "question")),
        "decisions".to_owned(),
    ));
    let live = m.strips.iter().filter(|s| s.lease_until > m.now).count();
    let soonest = m
        .strips
        .iter()
        .filter(|s| s.lease_until > m.now)
        .map(|s| s.lease_until)
        .min()
        .map_or_else(String::new, |t| {
            format!(" · next {}", short(t.duration_since(m.now)))
        });
    out.push((
        ok_if(live == m.strips.len()),
        format!(
            "{live} of {} live{soonest}",
            counted(m.strips.len(), "lease")
        ),
        "claims".to_owned(),
    ));
    out.push(quiet_check(m, ok_if));
    let (ok, warn, fail) = m.check_levels();
    out.push((
        Some(if fail > 0 {
            CheckLevel::Fail
        } else if warn > 0 {
            CheckLevel::Warn
        } else {
            CheckLevel::Ok
        }),
        if warn + fail > 0 {
            format!("{} ok · {} not", counted(ok, "check"), warn + fail)
        } else {
            format!("{} ok", counted(ok, "check"))
        },
        "GET /v1/doctor".to_owned(),
    ));
    out.push(match &m.freshness {
        Freshness::Live { age } => (
            Some(CheckLevel::Ok),
            format!("answers {} old", short(*age)),
            "polling /v1".to_owned(),
        ),
        Freshness::CannotVouch { why, .. } => (
            Some(CheckLevel::Fail),
            format!("answers: {why}"),
            "polling /v1".to_owned(),
        ),
    });
    out.push(push_check(m));
    let watch = m.check(DoctorCheck::HealthWatch);
    out.push((
        watch.map(|w| w.level),
        "health watch subscribed".to_owned(),
        if watch.is_some() {
            DoctorCheck::HealthWatch.to_string()
        } else {
            format!("not available yet · {}", DoctorCheck::HealthWatch)
        },
    ));
    out.extend(responder_checks(m));
    out
}

/// The receipt's lines on who answers. With several current orchestrators, a check of
/// each project with active work; else the one first responder's, and a warning for
/// each project with active work that nobody watches.
fn responder_checks(m: &Model<'_>) -> Vec<Check> {
    let source = || "GET /v1/agents".to_owned();
    let several = m.team.several().is_some();
    let warnings = m
        .team
        .uncovered(m.now)
        // With one, the receipt's own line is today's rule, over the agent no launcher
        // started that was seen last: that one is quiet too, or another was seen since and
        // is said to be active, while the band says that this one is quiet.
        .filter(move |(_, first)| several || first.is_none())
        .map(|(p, first)| {
            let mut words = team::warning(m, p, first);
            if first.is_some() {
                let claims = p.holding.len();
                let plural = if claims == 1 { "claim" } else { "claims" };
                words = format!("{words}, {claims} {plural}");
            }
            (Some(CheckLevel::Warn), words, source())
        });
    if !several {
        return std::iter::once(responder_check(m))
            .chain(warnings)
            .collect();
    }
    let warnings: Vec<_> = warnings.collect();
    let active = || m.team.projects.iter().filter(|p| p.active());
    let uncovered: Vec<&ProjectTeam> = m.team.uncovered(m.now).map(|(p, _)| p).collect();
    let covered: Vec<&str> = active()
        .filter(|p| !uncovered.iter().any(|u| u.key == p.key))
        .map(|p| p.key.as_str())
        .collect();
    let words = if !covered.is_empty() {
        Some(format!("first responders active · {}", covered.join(", ")))
    } else if active().next().is_none() {
        Some("no project has active work".to_owned())
    } else {
        None
    };
    words
        .map(|words| (Some(CheckLevel::Ok), words, source()))
        .into_iter()
        .chain(warnings)
        .collect()
}

/// With several current orchestrators, the paused projects on one gray line under the
/// receipt, cut where they don't fit: they are checked by nothing above. Returns the
/// row after it.
fn paused(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) -> u16 {
    let paused = team::paused(m);
    if m.team.several().is_none() || paused.is_empty() {
        return y;
    }
    let [long, short] = ["1st quiet", "quiet"]
        .map(|quiet| format!("paused: {}", team::paused_words(m, &paused, quiet)));
    let fits = crate::canvas::width(&long) <= usize::from(w);
    let words = if fits { long } else { short };
    c.text_in(x, y, &words, w, Pen::new(Ink::Fg3));
    y + 1
}

/// The receipt's line on the first responder: active when it was seen within
/// [`SEEN_WITHIN`], a warning when it has been quiet longer.
fn responder_check(m: &Model<'_>) -> (Option<CheckLevel>, String, String) {
    let source = "GET /v1/agents".to_owned();
    match &m.crew {
        Yours::Known(crew) => match &crew.first_responder {
            Some(r) if m.now.duration_since(r.last_seen) <= SEEN_WITHIN => (
                Some(CheckLevel::Ok),
                format!("first responder active · {}", r.agent),
                source,
            ),
            Some(r) => (
                Some(CheckLevel::Warn),
                format!("first responder quiet {} · {}", m.ago(r.last_seen), r.agent),
                source,
            ),
            None => (None, "no first responder recorded".to_owned(), source),
        },
        Yours::TooOld => (None, "first responder".to_owned(), TOO_OLD.to_owned()),
        Yours::Failed(_) => (
            Some(CheckLevel::Warn),
            "first responder: not read".to_owned(),
            source,
        ),
        Yours::NotRead => (
            None,
            "first responder".to_owned(),
            "not read yet".to_owned(),
        ),
    }
}

/// The receipt's line on quiet holders.
fn quiet_check(
    m: &Model<'_>,
    ok_if: impl Fn(bool) -> Option<CheckLevel>,
) -> (Option<CheckLevel>, String, String) {
    // A holder whose turn ended with a report waits; its silence isn't counted until
    // the wait is past its limit.
    let counted = || m.strips.iter().filter(|s| s.silence_counts());
    let silences: Vec<_> = counted().filter_map(crate::model::Strip::silence).collect();
    let quiet = silences.iter().filter(|d| **d >= QUIET_AFTER).count();
    // Claims this poll didn't read, and can't call quiet by what it has: not "none".
    let unread = counted()
        .filter(|s| m.snapshot.busy_notes.contains_key(&s.task))
        .filter(|s| s.silence().is_none_or(|d| d < QUIET_AFTER))
        .count();
    let claims = if unread == 1 { "claim" } else { "claims" };
    let max = silences.iter().max();
    let limit = short(QUIET_AFTER);
    let detail = match max {
        _ if unread > 0 && quiet == 0 => format!("quiet: notes not read for {unread} {claims}"),
        Some(_) if unread > 0 => format!("{quiet} quiet > {limit} · {unread} not read"),
        Some(d) if quiet > 0 => format!("{quiet} quiet > {limit} · max {}", short(*d)),
        Some(d) => format!("none quiet > {limit} · max {}", short(*d)),
        None => "no claim to be quiet".to_owned(),
    };
    let level = if quiet == 0 && unread > 0 {
        None
    } else {
        ok_if(quiet == 0)
    };
    (level, detail, "notes per claim".to_owned())
}

/// The receipt's push line: whether your notices reach you while the UI is closed, as
/// `GET /v1/push`, read as you, says. A target set is all the API can vouch for; none
/// set is said, not marked as a failure.
fn push_check(m: &Model<'_>) -> (Option<CheckLevel>, String, String) {
    let source = "GET /v1/push".to_owned();
    match m.push() {
        Yours::Known(Some(target)) => (
            Some(CheckLevel::Ok),
            format!("push to you set · {target}"),
            source,
        ),
        Yours::Known(None) => (None, "push to you: none set".to_owned(), source),
        Yours::TooOld => (None, "push to you".to_owned(), TOO_OLD.to_owned()),
        Yours::Failed(_) => (
            Some(CheckLevel::Warn),
            "push to you: not read".to_owned(),
            source,
        ),
        Yours::NotRead => (None, "push to you".to_owned(), "not read yet".to_owned()),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one receipt line's parts, laid out in one place"
)]
fn receipt_line(
    c: &mut Canvas,
    x: u16,
    y: u16,
    w: u16,
    level: Option<CheckLevel>,
    text: &str,
    source: &str,
    vouch: bool,
) {
    let (mark, ink) = match level {
        Some(CheckLevel::Ok) => ("✓", Ink::Fg),
        Some(l) => super::check_mark(l),
        None => ("–", Ink::Fg3),
    };
    let ink = if vouch { ink } else { Ink::Fg3 };
    let text_ink = match (vouch, level) {
        (false, _) | (true, None) => Ink::Fg3,
        (true, Some(_)) => Ink::Fg,
    };
    c.text(x, y, mark, Pen::new(ink));
    let text_end = x + 2 + u16::try_from(crate::canvas::width(text)).unwrap_or(w);
    let source_w = u16::try_from(crate::canvas::width(source)).unwrap_or(w);
    if text_end + 2 + source_w <= x + w {
        c.text_right(x + w, y, source, Pen::new(Ink::Fg3));
    }
    c.text_in(x + 2, y, text, w.saturating_sub(2), Pen::new(text_ink));
}

/// The negative state (02's inset): the answers are old or failed, and the UI says so.
fn cannot_vouch(
    m: &Model<'_>,
    c: &mut Canvas,
    x: u16,
    y: u16,
    w: u16,
    last_good: Option<jiff::Timestamp>,
    why: &str,
) -> u16 {
    let room = w.saturating_sub(4);
    let head = wrap(&format!("● Can't confirm: {why}"), room);
    let lines = u16::try_from(head.len().min(3)).unwrap_or(3);
    let rows = 5 + lines;
    c.panel(Rect::new(x, y, w, rows), Ink::AlarmBg);
    for (i, line) in head.iter().take(3).enumerate() {
        let row = y + 1 + u16::try_from(i).unwrap_or(0);
        c.text_in(x + 2, row, line, room, Pen::bold(Ink::Alarm));
    }
    let y = y + lines - 1;
    let then = last_good.map_or_else(
        || "no good answer yet".to_owned(),
        |at| format!("last good answer {} · {} ago", m.clock_s(at), m.ago(at)),
    );
    c.text_in(x + 2, y + 2, &then, room, Pen::new(Ink::Fg));
    c.text_in(
        x + 2,
        y + 3,
        "below is from then, grayed",
        room,
        Pen::new(Ink::Fg),
    );
    c.text_in(x + 2, y + 4, "$ muster doctor", room, Pen::new(Ink::Fg2));
    let top = y + 1 - lines;
    frame(c, x, top, w, rows, Ink::Alarm);
    top + rows
}

/// What was recorded lately, from the tasks' own times. Who handled it, and by which
/// rule, isn't recorded, so this isn't yet the design's "handled for you".
/// What was recorded lately, at most `most` lines, then `earlier` lines from before
/// [`RECENT`] under a quiet head.
fn recorded(
    m: &Model<'_>,
    c: &mut Canvas,
    x: u16,
    y: u16,
    w: u16,
    most: usize,
    earlier: usize,
) -> u16 {
    section(
        c,
        x,
        y,
        w,
        &format!("RECORDED · LAST {}", span(RECENT).to_uppercase()),
        &[(&m.recorded.len().to_string(), Pen::new(Ink::Fg3))],
    );
    let mut y = y + 1;
    if m.recorded.is_empty() {
        c.text(
            x,
            y,
            "nothing closed, claimed or blocked",
            Pen::new(Ink::Fg3),
        );
        y += 1;
    }
    let lines = m.recorded.iter().take(most).map(|r| (r, false));
    let older = m.earlier.iter().take(earlier).map(|r| (r, true));
    let mut first_older = true;
    for (r, old) in lines.chain(older) {
        if old && first_older {
            first_older = false;
            let head = format!("earlier · last {} · {}", span(EARLIER), m.earlier.len());
            c.text_in(x, y, &head, w, Pen::new(Ink::Fg3));
            y += 1;
        }
        let at = c.spans(
            x,
            y,
            &[
                // An earlier line may be yesterday's, so it says its age, not a clock.
                (
                    &if old {
                        format!("{:<5}", m.ago(r.at))
                    } else {
                        m.clock(r.at)
                    },
                    Pen::new(Ink::Fg3),
                ),
                ("  ", Pen::new(Ink::Fg)),
                (&format!("{:<9}", r.verb), Pen::new(Ink::Fg2)),
            ],
        );
        c.text_in(
            at,
            y,
            &r.what,
            (x + w).saturating_sub(at),
            Pen::new(if old { Ink::Fg2 } else { Ink::Fg }),
        );
        y += 1;
    }
    let at = c.text(x, y, "handled for you  ", Pen::new(Ink::Fg3));
    not_yet(c, at, y, (x + w).saturating_sub(at), "");
    y + 1
}

/// The board: per project, closed of all, and a bar by display status; with `words`,
/// a second row with the other counts.
fn board(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16, words: bool) -> u16 {
    section(c, x, y, w, "BOARD", &[]);
    let mut y = y + 1;
    let key_w = m
        .board
        .iter()
        .map(|r| r.project.as_str().len())
        .max()
        .unwrap_or(3)
        .min(8);
    let key_w = u16::try_from(key_w).unwrap_or(8);
    let labels: Vec<String> = m
        .board
        .iter()
        .map(|r| format!("{}/{} closed", r.count(Display::Closed), r.total()))
        .collect();
    let label_w = labels
        .iter()
        .map(|l| crate::canvas::width(l))
        .max()
        .unwrap_or(0);
    let bar_x = x + key_w + 2 + u16::try_from(label_w).unwrap_or(0) + 1;
    for (row, label) in m.board.iter().zip(&labels) {
        c.text_in(x, y, row.project.as_str(), key_w, Pen::bold(Ink::Fg));
        c.text(x + key_w + 2, y, label, Pen::new(Ink::Fg2));
        c.mark(
            Rect::new(bar_x, y, (x + w).saturating_sub(bar_x), 1),
            stack(row),
        );
        y += 1;
        if words {
            let counts: Vec<String> = [
                Display::OnYou,
                Display::Claimed,
                Display::Ready,
                Display::Waiting,
                Display::Blocked,
                Display::Deferred,
            ]
            .iter()
            .filter_map(|d| {
                let n = row.count(*d);
                let n = if *d == Display::Ready {
                    m.ready_in(&row.project, n)?
                } else {
                    (n > 0).then(|| n.to_string())?
                };
                Some(format!("{n} {}", d.name()))
            })
            .collect();
            let at = x + key_w + 2;
            let text = if counts.is_empty() {
                "nothing open".to_owned()
            } else {
                counts.join(" · ")
            };
            c.text_in(at, y, &text, (x + w).saturating_sub(at), Pen::new(Ink::Fg3));
            y += 1;
        }
    }
    let mut at = x;
    for (d, ink) in LEGEND {
        let need = legend_width(d);
        if at + need > x + w {
            y += 1;
            at = x;
        }
        at = c.spans(
            at,
            y,
            &[("■ ", Pen::new(ink)), (d.name(), Pen::new(Ink::Fg3))],
        ) + 2;
    }
    y + 1
}

/// The cells one legend entry takes, with the gap after it.
fn legend_width(d: Display) -> u16 {
    u16::try_from(crate::canvas::width(d.name())).unwrap_or(0) + 2
}

/// The rows the board's legend takes in `w` cells, as [`board`] lays it out.
fn legend_rows(w: u16) -> u16 {
    let mut rows = 1;
    let mut at = 0;
    for (d, _) in LEGEND {
        let need = legend_width(d);
        if at + need > w {
            rows += 1;
            at = 0;
        }
        at += need + 2;
    }
    rows
}

/// The board's colours: gray for the record, indigo only for "on you".
const LEGEND: [(Display, Ink); 5] = [
    (Display::Closed, Ink::Line2),
    (Display::Claimed, Ink::Fg),
    (Display::Ready, Ink::Fg2),
    (Display::Waiting, Ink::Line),
    (Display::OnYou, Ink::You),
];

fn stack(row: &crate::model::BoardRow) -> Graphic {
    let mut parts: Vec<(u32, Ink)> = LEGEND
        .iter()
        .map(|(d, ink)| (row.count(*d), *ink))
        .collect();
    // Blocked and deferred sit with waiting: not moving, not on you.
    parts[3].0 += row.count(Display::Blocked) + row.count(Display::Deferred);
    Graphic::Stack { parts }
}

/// The strips' form: three rows each when nothing needs the human.
fn form_of(m: &Model<'_>) -> Form {
    if m.needs_you.is_empty() {
        Form::Calm
    } else {
        Form::Full
    }
}

/// The rows a strip takes with one line of its note.
const fn strip_rows(form: Form) -> u16 {
    match form {
        Form::Calm => 3,
        Form::Full => 4,
    }
}

/// The agents' column, in at most `rows` rows: the first responder's band, or a band
/// per current orchestrator when there are several, then one strip per claim. When the
/// strips don't fit, the list shows those that do, from where it is scrolled to, and
/// counts the rest over and under them. When they all fit on a tall pane, each shares
/// the rows to spare for more of its note and older ones.
fn agents(
    m: &Model<'_>,
    c: &mut Canvas,
    x: u16,
    y: u16,
    w: u16,
    rows: u16,
    stretch: Stretch,
) -> u16 {
    let top = y;
    let form = form_of(m);
    let n = m.strips.len().to_string();
    let order = if form == Form::Calm {
        "calm: one line each"
    } else {
        "sorted by who needs attention"
    };
    section(
        c,
        x,
        y,
        w,
        "AGENTS",
        &[
            (&n, Pen::new(Ink::Fg3)),
            (&format!(" · {order}"), Pen::new(Ink::Fg3)),
        ],
    );
    let mut y = bands(m, c, x, y + 1, w) + 1;
    if m.strips.is_empty() {
        c.text(
            x + 1,
            y,
            "no claims: no agent is working",
            Pen::new(Ink::Fg3),
        );
        y += 1;
    }
    let base = strip_rows(form);
    let total = m.strips.len();
    let shown = window(
        total,
        base + 1,
        rows.saturating_sub(agents_chrome(m)),
        1,
        1,
        c.agents_from(),
    );
    let scrolls = shown.len() < total;
    let n = u16::try_from(total).unwrap_or(u16::MAX).max(1);
    let extra = match stretch {
        Stretch::Tall if !scrolls => {
            let need = n.saturating_mul(base + 1) + 1;
            (rows_from(c, y).saturating_sub(need) / n).min(STRIP_EXTRA)
        }
        _ => 0,
    };
    // Over the strips, in the gap under the bands.
    more_marker(c, x + 1, y - 1, w - 1, shown.start, true);
    for s in m.strips.iter().take(shown.end).skip(shown.start) {
        y = strip(m, c, s, x, y, w, form, extra) + 1;
        c.rule(x, y - 1, w, Ink::Line);
    }
    if scrolls {
        more_marker(c, x + 1, y, w - 1, total - shown.end, false);
        y += 1;
    }
    let at = c.spans(
        x + 1,
        y,
        &[
            ("ready queue ", Pen::new(Ink::Fg3)),
            (&m.ready(), Pen::new(Ink::Fg2)),
            (&m.ready_listed(), Pen::new(Ink::Fg3)),
            (" · idle workers ", Pen::new(Ink::Fg3)),
        ],
    );
    let (idle, ink) = idle_words(m, false);
    c.text_in(at, y, &idle, (x + w).saturating_sub(at), Pen::new(ink));
    let y = y + 1;
    let y = match stretch {
        Stretch::Tall => ready_queue(m, c, x + 1, y, w.saturating_sub(1)),
        Stretch::Fixed => y,
    };
    c.drew_agents(List {
        area: Rect::new(x, top, w, y.saturating_sub(top)),
        first: u16::try_from(shown.start).unwrap_or(u16::MAX),
        most: u16::try_from(total - shown.len()).unwrap_or(u16::MAX),
    });
    y
}

/// The most bands the agents' column draws before it counts the rest.
const BANDS: usize = 3;

/// The band at the head of the agents' column: the first responder's, or with several
/// current orchestrators one line each, at most [`BANDS`]. Returns the row after.
fn bands(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) -> u16 {
    let Some(current) = m.team.several() else {
        c.panel(Rect::new(x, y, w, 1), Ink::AgentBg);
        let at = c.spans(
            x + 1,
            y,
            &[
                ("◑ ", Pen::new(Ink::Agent)),
                ("first responder  ", Pen::bold(Ink::Agent)),
            ],
        );
        // What is asked of it takes the place of how it is called and seen, which the attention
        // line says too.
        let first = team::named_first(m);
        let asked = first.is_some_and(|a| m.asked.contains_key(a));
        let (responder, ink) = responder_words(m, asked);
        let whole = at.saturating_add(u16::try_from(crate::canvas::width(&responder)).unwrap_or(0));
        let end = asked_at_end(m, c, first, whole, x + w, y);
        c.text_in(at, y, &responder, end.saturating_sub(at), Pen::new(ink));
        return y + 1;
    };
    let mut shown: Vec<&Orchestrator> = current.iter().copied().take(BANDS).collect();
    // The one the attention line names always has a band: the last, where its own
    // would be past it.
    let named = team::answering(m, &current).0;
    if shown.iter().all(|o| o.member.agent != named.member.agent)
        && let Some(last) = shown.last_mut()
    {
        *last = named;
    }
    let mut y = y;
    for o in shown {
        band(m, c, o, x, y, w);
        y += 1;
    }
    if current.len() > BANDS {
        let more = format!(
            "+{} more → {}",
            current.len() - BANDS,
            tab(Screen::Agents).0
        );
        let end = c.text_in(x + 1, y, &more, w.saturating_sub(1), Pen::new(Ink::Fg3));
        c.hot(
            Rect::new(x + 1, y, end.saturating_sub(x + 1), 1),
            Target::Key(tab(Screen::Agents).1),
        );
        y += 1;
    }
    y
}

/// The questions that wait on `agent`, at the right end of its band's row, `right`: with their
/// tasks where there is room from `left`, else only how many, which is never left out. Returns
/// where what is before them ends.
fn asked_at_end(
    m: &Model<'_>,
    c: &mut Canvas,
    agent: Option<&AgentId>,
    left: u16,
    right: u16,
    y: u16,
) -> u16 {
    let Some(asked) = agent.and_then(|a| m.asked.get(a)) else {
        return right;
    };
    let words = team::asked_words(asked, right.saturating_sub(left + 3));
    let start = c.text_right(right - 1, y, &words, Pen::bold(Ink::Agent));
    start.saturating_sub(2)
}

/// The rows [`bands`] takes.
fn band_rows(m: &Model<'_>) -> u16 {
    m.team.several().map_or(1, |current| {
        let rows = current.len().min(BANDS) + usize::from(current.len() > BANDS);
        u16::try_from(rows).unwrap_or(u16::MAX)
    })
}

/// `◑ mac:orchestrator  1st · app      active 1m ago`. Where it doesn't all fit, the
/// age is shortened, then the projects cut, then the age goes: the name last.
fn band(m: &Model<'_>, c: &mut Canvas, o: &Orchestrator, x: u16, y: u16, w: u16) {
    c.panel(Rect::new(x, y, w, 1), Ink::AgentBg);
    let ink = team::ink(m, o);
    let at = c.text(x + 1, y, "◑ ", Pen::new(ink));
    let name = o.member.agent.to_string();
    let (second, projects) = team::answers(o);
    let head = if second { "  2nd · " } else { "  1st · " };
    let projects = projects.join(" · ");
    let cells = |s: &str| u16::try_from(crate::canvas::width(s)).unwrap_or(u16::MAX);
    // What is asked of it stays when its projects and its age give way.
    let agent = Some(&o.member.agent);
    let left = at + cells(&name) + cells(head) + 6;
    let right = asked_at_end(m, c, agent, left, x + w, y).min((x + w).saturating_sub(1));
    let room = right.saturating_sub(at);
    let named = cells(&name).saturating_add(cells(head));
    let whole = named.saturating_add(cells(&projects));
    let short = team::age(m, &o.member);
    let age = [team::activity(m, &o.member), short.clone()]
        .into_iter()
        .find(|age| whole.saturating_add(cells(age) + 2) <= room)
        // With the projects cut, a few cells of them left.
        .or_else(|| (named.saturating_add(cells(&short) + 6) <= room).then_some(short));
    let end = at
        + age
            .as_ref()
            .map_or(room, |a| room.saturating_sub(cells(a) + 2));
    let next = c.text_in(at, y, &name, end.saturating_sub(at), Pen::bold(ink));
    let next = c.text_in(next, y, head, end.saturating_sub(next), Pen::new(Ink::Fg2));
    c.text_in(
        next,
        y,
        &projects,
        end.saturating_sub(next),
        Pen::new(Ink::Fg),
    );
    if let Some(age) = age {
        c.text_right(right, y, &age, Pen::new(ink));
    }
}

/// On a tall pane, the ready queue under the strips, in the server's order, as many
/// as the rows left hold: what the next idle agent would take.
fn ready_queue(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) -> u16 {
    let rows = usize::from(rows_from(c, y));
    let ready = m.ready_tasks();
    if ready.is_empty() || rows < 2 {
        return y;
    }
    let total = ready.len();
    let fits = if total <= rows { total } else { rows - 1 };
    let mut y = y;
    for t in ready.into_iter().take(fits) {
        let at = c.text(x, y, "○ ", Pen::new(Ink::Fg3));
        let at = c.text_in(
            at,
            y,
            &t.id.to_string(),
            (x + w).saturating_sub(at),
            Pen::new(Ink::Fg2),
        );
        let p = format!("p{}", t.priority.get());
        let end = c.text_right(x + w, y, &p, Pen::new(Ink::Fg3));
        let room = end.saturating_sub(at + 4);
        c.text_in(at + 2, y, t.title.as_str(), room, Pen::new(Ink::Fg3));
        y += 1;
    }
    if fits < total {
        let or_more = if m.ready_short.is_empty() { "" } else { "or " };
        let more = format!("+{} {or_more}more · muster ready", total - fits);
        c.text_in(x, y, &more, w, Pen::new(Ink::Fg3));
        y += 1;
    }
    y
}

/// How much of a strip is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// Four rows: the ladder and the timeline too (01).
    Full,
    /// Three gray rows, when nothing needs the human (02).
    Calm,
}

/// One agent's flight strip, with up to `extra` rows more for its notes.
#[expect(
    clippy::too_many_arguments,
    reason = "the strip's place, its form and its share of the spare rows"
)]
fn strip(
    m: &Model<'_>,
    c: &mut Canvas,
    s: &Strip,
    x: u16,
    y: u16,
    w: u16,
    form: Form,
    extra: u16,
) -> u16 {
    // A holder waiting for review gets a thin gray edge: its own state, calm, in no
    // ink that means something.
    let (tone, tint) = match s.attention {
        Attention::Expired => (Tone::Alarm, Some(("▌", Ink::Alarm))),
        Attention::LeaseEnding => (Tone::Warn, Some(("▌", Ink::Warn))),
        Attention::Quiet => (Tone::Calm, Some(("▌", Ink::Warn))),
        Attention::Waiting => (Tone::Calm, Some(("▏", Ink::Line2))),
        Attention::None => (Tone::Calm, None),
    };
    let rows = strip_rows(form);
    strip_head(m, c, s, x, y, w, form, tone);
    let mut row = y + 2;
    if form == Form::Full {
        progress(m, c, s, x, row, w);
        row += 1;
    }
    let used = notes(m, c, s, x + 4, row, w.saturating_sub(4), 1 + extra);
    let rows = rows + used - 1;
    if let Some((edge, ink)) = tint {
        for row in y..y + rows {
            c.text(x, row, edge, Pen::new(ink));
        }
    }
    c.hot(Rect::new(x, y, w, rows), Target::Agent(s.agent.clone()));
    y + rows
}

/// A strip's first two rows: the agent and its lease, then the task.
#[expect(
    clippy::too_many_arguments,
    reason = "the strip's place and its two styles, drawn in one place"
)]
fn strip_head(
    m: &Model<'_>,
    c: &mut Canvas,
    s: &Strip,
    x: u16,
    y: u16,
    w: u16,
    form: Form,
    tone: Tone,
) {
    let inner = x + 2;
    // Unread: a bold name and a dot after it, whatever the form.
    let name_pen = match form {
        _ if s.unread => Pen::bold(Ink::Fg),
        Form::Calm => Pen::new(Ink::Fg),
        Form::Full => Pen::bold(Ink::Fg),
    };
    let agent = s.agent.to_string();
    let mut at = c.spans(inner, y, &[("◑ ", Pen::new(Ink::Fg2)), (&agent, name_pen)]);
    if s.unread {
        at = c.text(at + 1, y, UNREAD, Pen::bold(Ink::Fg));
    }
    let left = s.lease_until.duration_since(m.now);
    let label = if left.is_negative() {
        format!("-{}", short(left.abs()))
    } else {
        short(left)
    };
    let label_ink = match tone {
        Tone::Calm => Ink::Fg2,
        other => other.ink(),
    };
    let ring_x = x + w - 2;
    let label_x = c.text_right(ring_x - 1, y, &label, Pen::new(label_ink));
    let room = label_x.saturating_sub(at + 4);
    if let Some(waiting) = s.waits_in(usize::from(room)) {
        c.text_in(at + 2, y, &waiting, room, Pen::new(Ink::Fg2));
    }
    let ring = m.ring(s.lease, left, tone);
    c.mark(Rect::new(ring_x, y, 2, 1), ring);
    let at = c.text(inner + 2, y + 1, &s.task.to_string(), Pen::new(Ink::Fg));
    let room = (x + w).saturating_sub(at + 2);
    c.text_in(at + 2, y + 1, &s.title, room, Pen::new(Ink::Fg2));
}

/// A strip's third row: the evidence ladder, the phase, the last hour's timeline.
fn progress(m: &Model<'_>, c: &mut Canvas, s: &Strip, x: u16, row: u16, w: u16) {
    let inner = x + 2;
    let room = w.saturating_sub(2);
    // A task that follows a procedure has its run's steps. Of any other Muster records the
    // claim and its notes: its PR, CI, audit and merge are drawn as not recorded.
    let task = m.snapshot.tasks.iter().find(|t| t.id == s.task);
    let rungs = task.and_then(|t| runs::rungs(m, t)).unwrap_or_else(|| {
        vec![
            Rung::Done,
            Rung::Current,
            Rung::Unrecorded,
            Rung::Unrecorded,
            Rung::Unrecorded,
            Rung::Unrecorded,
            Rung::Todo,
        ]
    });
    c.mark(Rect::new(inner + 2, row, 14, 1), Graphic::Ladder { rungs });
    let (phase, ink) = phase(m, s);
    let tl_w = 22.min(room / 3);
    let phase_room = room.saturating_sub(17 + tl_w + 2);
    // A phase too long for its room drops what follows its first part.
    let phase = if crate::canvas::width(&phase) > usize::from(phase_room) {
        phase.split(" · ").next().unwrap_or_default().to_owned()
    } else {
        phase
    };
    c.text_in(inner + 17, row, &phase, phase_room, Pen::new(ink));
    // Without its notes read, a timeline would show a silence nobody saw.
    if s.seen_until.is_none() {
        return;
    }
    let span = 60.0;
    let mins = |t: jiff::Timestamp| minutes(m.drawn_age(m.now.duration_since(t)));
    let last = s.notes.last().map_or(s.claimed_at, |n| n.created_at);
    let quiet = s.attention == Attention::Quiet;
    c.mark(
        Rect::new(x + w - tl_w, row, tl_w, 1),
        Graphic::Timeline {
            span,
            notes: s.notes.iter().map(|n| mins(n.created_at)).collect(),
            claimed: Some(mins(s.claimed_at)).filter(|c| *c <= span),
            quiet_from: quiet.then(|| mins(last).min(span)),
            // Notes from an earlier poll say nothing of the time since.
            unread_from: s
                .seen_until
                .filter(|until| *until < m.now)
                .map(|until| mins(until).min(span)),
        },
    );
}

/// A strip's last rows, at most `most`: [`note_rows`], under or after what says they are
/// from an earlier poll when this one didn't read them. Returns the rows used.
fn notes(m: &Model<'_>, c: &mut Canvas, s: &Strip, x: u16, row: u16, w: u16, most: u16) -> u16 {
    let Some(&read_at) = m.snapshot.busy_notes.get(&s.task) else {
        return note_rows(m, c, s, x, row, w, most);
    };
    let short = read_at.is_some() && most < 2;
    let said = m.busy_notes(&s.task, short).unwrap_or_default();
    let warn = Pen::new(Ink::Warn);
    if short {
        // No row to spare: the newest note follows on the same one.
        let said = format!("{} · ", said.trim_start_matches("notes "));
        let at = c.text_in(x, row, &said, w, warn);
        return note_rows(m, c, s, at, row, (x + w).saturating_sub(at), 1);
    }
    c.text_in(x, row, &said, w, warn);
    if read_at.is_none() {
        return 1;
    }
    1 + note_rows(m, c, s, x, row + 1, w, most - 1)
}

/// The notes of a strip, in at most `most` rows: its newest note's first sentence, with its
/// age and kind, in the agent's words with the Markdown markers removed, wrapped
/// onto the rows it may take; then older notes, a row each, newest first. Returns
/// the rows used.
fn note_rows(m: &Model<'_>, c: &mut Canvas, s: &Strip, x: u16, row: u16, w: u16, most: u16) -> u16 {
    if s.notes.is_empty() {
        c.text(x, row, "no note since the claim", Pen::new(Ink::Fg3));
        return 1;
    }
    let mut used = 0;
    for (i, n) in s.notes.iter().rev().enumerate() {
        if used >= most {
            break;
        }
        let kind = serde_json::to_value(&n.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let (meta, text) = if i == 0 {
            (Ink::Fg2, Ink::Fg)
        } else {
            (Ink::Fg3, Ink::Fg2)
        };
        let y = row + used;
        let at = c.spans(
            x,
            y,
            &[
                (&age(&m.ago(n.created_at)), Pen::new(Ink::Fg3)),
                (&format!("{kind} "), Pen::new(meta)),
            ],
        );
        let room = (x + w).saturating_sub(at);
        let sentence = markdown::first_sentence(&n.body);
        let lines = if i == 0 { usize::from(most - used) } else { 1 };
        for (j, line) in markdown::wrap_plain(&sentence, room, lines)
            .iter()
            .enumerate()
        {
            let j = u16::try_from(j).unwrap_or(0);
            c.text_in(at, y + j, line, room, Pen::new(text));
            used = used.max(y + j + 1 - row);
        }
        used = used.max(y + 1 - row);
    }
    used
}

/// The mark after an agent's name when its newest note is unread.
pub(super) const UNREAD: &str = "•";

/// A note's age in its column: four cells, or one space after a longer one.
fn age(ago: &str) -> String {
    if crate::canvas::width(ago) < 4 {
        format!("{ago:<4}")
    } else {
        format!("{ago} ")
    }
}

/// The strip's phase in words, and its ink: how long it has worked, or what is wrong.
fn phase(m: &Model<'_>, s: &Strip) -> (String, Ink) {
    let held = short(m.now.duration_since(s.claimed_at));
    match s.attention {
        Attention::Expired => (
            format!(
                "lease expired {} ago",
                short(m.now.duration_since(s.lease_until))
            ),
            Ink::Alarm,
        ),
        Attention::LeaseEnding => (format!("lease ending · {held}"), Ink::Warn),
        // A wait past its limit is quiet, and says it reported.
        Attention::Quiet if let Some(w) = s.waiting => (
            format!(
                "reported {} ago · held {held}",
                short(m.now.duration_since(w.since))
            ),
            Ink::Warn,
        ),
        Attention::Quiet => (
            format!("working · quiet {}", short(s.silence().unwrap_or_default())),
            Ink::Warn,
        ),
        Attention::Waiting if let Some(gate) = &s.gate => (
            format!(
                "{} for {} · held {held}",
                gate.badge(),
                runs::at_for(m, gate)
            ),
            Ink::Fg2,
        ),
        Attention::Waiting => {
            let since = s.waiting.map_or(s.claimed_at, |w| w.since);
            (
                format!(
                    "reported {} ago · held {held}",
                    short(m.now.duration_since(since))
                ),
                Ink::Fg2,
            )
        }
        Attention::None => (format!("working · {held}"), Ink::Fg2),
    }
}

/// A duration in minutes.
fn minutes(d: jiff::SignedDuration) -> f64 {
    d.as_secs_f64() / 60.0
}

/// How many horizon items a tall pane keeps before the machines take their short form,
/// or the list gets shorter for them.
const HORIZON_FOR_MACHINES: usize = 4;

/// The machines' forms, the tallest first.
const MACHINE_FORMS: [MachineForm; 3] = [MachineForm::Full, MachineForm::Short, MachineForm::Line];

/// The machines' form and how many horizon items are listed, of `shown`, in a column of
/// `rows` rows that `below` rows of vitals and monitoring chain must also fit: the
/// machines at full height while the horizon keeps [`HORIZON_FOR_MACHINES`] items.
fn fit_machines(m: &Model<'_>, rows: u16, shown: usize, below: u16) -> (MachineForm, usize) {
    let least = shown.min(HORIZON_FOR_MACHINES);
    for form in MACHINE_FORMS {
        let machines = machines::column_rows(m, form);
        if machines == 0 {
            return (form, shown);
        }
        // The horizon takes two rows and two an item, and a blank row is under it and
        // under the machines.
        let room = rows.saturating_sub(machines + 2 + below);
        let items = usize::from(room.saturating_sub(2) / 2);
        if items >= least {
            return (form, items.min(shown));
        }
    }
    (MachineForm::Line, least)
}

/// The right column of three: the horizon, the machines, the vitals and the monitoring
/// chain. On a tall pane, the horizon lists more, then the charts grow; a shorter one
/// lists less of the horizon so that the machines are on the screen.
fn right(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) -> u16 {
    let shown = m.horizon.len().min(HORIZON);
    let history = u16::from(m.samples.len() < 2);
    let vitals_rows = 1 + 3 * 3 + 3 + history + 1;
    let watching_rows = 5 + first_rows(m);
    let below = vitals_rows + 1 + watching_rows;
    let (form, kept) = fit_machines(m, rows_from(c, y), shown, below);
    // The machines' rows between the horizon and the vitals, with the gap under them.
    let between = match machines::column_rows(m, form) {
        0 => 0,
        rows => rows + 1,
    };
    let horizon_rows = 2 + 2 * u16::try_from(kept.max(1)).unwrap_or(u16::MAX);
    let mut spare = rows_from(c, y).saturating_sub(horizon_rows + 1 + between + below);
    let more = (usize::from(spare) / 2).min(m.horizon.len() - kept);
    spare -= 2 * u16::try_from(more).unwrap_or(0);
    let grow = (spare / 3).min(CHART_EXTRA);
    let mut y = horizon(m, c, x, y, w, kept + more) + 1;
    if between > 0 {
        y = machines::column(m, c, x, y, w, form) + 1;
    }
    let y = vitals(m, c, x, y, w, grow, 1);
    watching(m, c, x, y + 1, w)
}

/// The fewest rows the checks take in a column: a gap, the head and two checks.
const CHECKS_MIN: u16 = 4;

/// The widest a check's name column is.
const CHECK_NAME: usize = 20;

/// On a tall pane, the checks in the rows the columns leave empty, each `(x, end, w)`:
/// the column, the row its content ends at, its width. One line each, those not ok
/// first: the mark, the name and its detail, short. A column with fewer than
/// [`CHECKS_MIN`] rows left takes none; what doesn't fit is counted, with the way to
/// health. Nothing is drawn over what the columns drew.
fn checks(m: &Model<'_>, c: &mut Canvas, columns: &[(u16, u16, u16)]) {
    if m.checks.is_empty() {
        return;
    }
    let mut order: Vec<&crate::model::Check> = m.checks.iter().collect();
    order.sort_by_key(|ch| match ch.level {
        CheckLevel::Fail => 0,
        CheckLevel::Warn => 1,
        CheckLevel::Ok => 2,
    });
    let name_w = order
        .iter()
        .map(|ch| crate::canvas::width(&ch.name))
        .max()
        .unwrap_or(0)
        .min(CHECK_NAME);
    let name_w = u16::try_from(name_w).unwrap_or(0);
    let usable: Vec<(u16, u16, u16)> = columns
        .iter()
        .copied()
        .filter(|&(_, end, w)| rows_from(c, end) >= CHECKS_MIN && w >= 20)
        .collect();
    let mut rest = order.as_slice();
    let mut first = true;
    for (i, &(x, end, w)) in usable.iter().enumerate() {
        if rest.is_empty() {
            break;
        }
        let rows = rows_from(c, end);
        let y = end + 1;
        let (ok, _, _) = m.check_levels();
        let head = if first { "CHECKS" } else { "CHECKS · CONT." };
        let count = format!("{ok} of {} ok", m.checks.len());
        section(c, x, y, w, head, &[(&count, Pen::new(Ink::Fg3))]);
        first = false;
        // The rows under the head; the last says how many more when not all fit.
        let room = usize::from(rows - 2);
        let last_column = i + 1 == usable.len();
        let fits = if rest.len() <= room {
            rest.len()
        } else if last_column {
            room - 1
        } else {
            room
        };
        for (i, ch) in rest.iter().take(fits).enumerate() {
            let row = y + 1 + u16::try_from(i).unwrap_or(0);
            check_line(c, x, row, w, name_w, ch);
        }
        rest = &rest[fits..];
        if !rest.is_empty() && last_column {
            let row = y + 1 + u16::try_from(fits).unwrap_or(0);
            let at = c.text(
                x,
                row,
                &format!("+{} more ", rest.len()),
                Pen::new(Ink::Fg3),
            );
            let (health, key) = tab(Screen::Health);
            let end = c.text(at, row, &format!("→ {health}"), Pen::new(Ink::Fg3));
            c.hot(Rect::new(at, row, end - at, 1), Target::Key(key));
        }
    }
}

/// One check on one line: `✓ name   detail`.
fn check_line(c: &mut Canvas, x: u16, y: u16, w: u16, name_w: u16, ch: &crate::model::Check) {
    let (mark, ink) = check_mark(ch.level);
    c.text(x, y, mark, Pen::new(ink));
    let name_ink = if ch.level == CheckLevel::Ok {
        Ink::Fg2
    } else {
        ink
    };
    c.text_in(
        x + 2,
        y,
        &ch.name,
        name_w.min(w.saturating_sub(2)),
        Pen::new(name_ink),
    );
    let at = x + 2 + name_w + 2;
    let detail = crate::markdown::flat(&ch.detail);
    c.text_in(
        at,
        y,
        &detail,
        (x + w).saturating_sub(at),
        Pen::new(Ink::Fg3),
    );
}

fn horizon(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16, most: usize) -> u16 {
    let next = format!("next {}", span(model::HORIZON));
    section(c, x, y, w, "HORIZON", &[(&next, Pen::new(Ink::Fg3))]);
    let mut y = y + 1;
    if m.horizon.is_empty() {
        let none = format!("nothing known in the {next}");
        c.text(x, y, &none, Pen::new(Ink::Fg3));
        y += 1;
    }
    for h in m.horizon.iter().take(most) {
        let ink = match h.kind {
            ComingKind::You => Ink::You,
            ComingKind::Warn => Ink::Warn,
            ComingKind::Plain => Ink::Fg,
        };
        let when = if h.at == m.now {
            "now  ".to_owned()
        } else {
            m.clock(h.at)
        };
        let at = c.spans(
            x,
            y,
            &[(&when, Pen::new(Ink::Fg3)), ("  ", Pen::new(Ink::Fg))],
        );
        let glyph = if h.kind == ComingKind::You {
            "◆ "
        } else {
            "○ "
        };
        let at = c.text(at, y, glyph, Pen::new(ink));
        c.text_in(at, y, &h.what, (x + w).saturating_sub(at), Pen::bold(ink));
        c.text_in(
            at,
            y + 1,
            &h.detail,
            (x + w).saturating_sub(at),
            Pen::new(Ink::Fg3),
        );
        y += 2;
    }
    let at = c.text(x, y, "projections ", Pen::new(Ink::Fg3));
    not_yet(c, at, y, (x + w).saturating_sub(at), "ready queue run-out");
    y + 1
}

/// One vital: its value now, its limit, and what this view sampled.
struct Vital {
    label: &'static str,
    value: Option<f64>,
    limit: f64,
    limit_text: String,
    values: Vec<f64>,
    unit: Unit,
}

/// How a vital's value is written.
#[derive(Clone, Copy)]
enum Unit {
    /// Milliseconds.
    Ms,
    /// A share, as a percentage.
    Share,
}

impl Unit {
    fn format(self, v: f64) -> String {
        match self {
            Self::Ms => format!("{v:.0} ms"),
            Self::Share => format!("{:.0} %", v * 100.0),
        }
    }
}

/// The width of a vital's label column, before its chart.
const VITAL_LABEL: u16 = 14;

/// The vitals, `across` side by side, each chart `grow` rows taller than its two.
fn vitals(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16, grow: u16, across: u16) -> u16 {
    // As text there are no dashes to name: the line beside each chart says its limit.
    let (full, short) = match c.pixels() {
        crate::canvas::Pixels::Drawn => (
            "gray = within normal · dashed = limit",
            "gray = normal · dashed = limit",
        ),
        crate::canvas::Pixels::TextOnly => ("gray = within normal", "gray = normal"),
    };
    let legend = if crate::canvas::width("VITALS ") + crate::canvas::width(full) <= usize::from(w) {
        full
    } else {
        short
    };
    section(c, x, y, w, "VITALS", &[(legend, Pen::new(Ink::Fg3))]);
    let mut y = y + 1;
    let series = |f: fn(&crate::snapshot::VitalSample) -> Option<f64>| -> Vec<f64> {
        m.samples.iter().filter_map(f).collect()
    };
    let read = format!("≤ {}", READ_LATENCY_P95.as_millis());
    let write = format!("≤ {}", WRITE_LATENCY_P95.as_millis());
    let rows = [
        Vital {
            label: "read p95",
            value: m.vitals.read_p95_ms,
            limit: READ_LATENCY_P95.as_millis_f64(),
            limit_text: read,
            values: series(|s| s.read_p95_ms),
            unit: Unit::Ms,
        },
        Vital {
            label: "write p95",
            value: m.vitals.write_p95_ms,
            limit: WRITE_LATENCY_P95.as_millis_f64(),
            limit_text: write,
            values: series(|s| s.write_p95_ms),
            unit: Unit::Ms,
        },
        Vital {
            label: "memory",
            value: m.samples.last().and_then(|s| s.memory),
            limit: f64::from(MEMORY_WARN_PERCENT) / 100.0,
            limit_text: "of N9".to_owned(),
            values: series(|s| s.memory),
            unit: Unit::Share,
        },
    ];
    // Each in its place: its column and its line.
    let tile = w.saturating_sub(2 * (across - 1)) / across;
    let place = |i: u16| (x + (i % across) * (tile + 2), y + (i / across) * (3 + grow));
    for (i, row) in (0..).zip(rows) {
        let (at_x, at_y) = place(i);
        vital(c, at_x, at_y, tile, row, 2 + grow);
    }
    let (at_x, at_y) = place(3);
    export(m, c, at_x, at_y, tile);
    y = at_y + 3;
    if m.samples.len() < 2 {
        let text = "history: since this view opened (/v1/series later)";
        c.text_in(x, y, text, w, Pen::new(Ink::Fg3));
        y += 1;
    }
    let (ok, warn, fail) = m.check_levels();
    let mut at = c.spans(
        x,
        y,
        &[
            (
                &format!("{}: ", counted(m.checks.len(), "check")),
                Pen::new(Ink::Fg2),
            ),
            (&format!("{ok} ok"), Pen::new(Ink::Fg)),
        ],
    );
    if warn > 0 {
        at = c.text(at, y, &format!(" · {warn} warn"), Pen::new(Ink::Warn));
    }
    if fail > 0 {
        at = c.text(at, y, &format!(" · {fail} fail"), Pen::new(Ink::Alarm));
    }
    let (health, key) = tab(Screen::Health);
    let end = c.text(at, y, &format!(" → {health}"), Pen::new(Ink::Fg3));
    c.hot(
        Rect::new(at + 1, y, end.saturating_sub(at + 1), 1),
        Target::Key(key),
    );
    y + 1
}

/// A vital: its label, its value against its limit, and a sparkline `chart` rows tall.
fn vital(c: &mut Canvas, x: u16, y: u16, w: u16, v: Vital, chart: u16) {
    c.text(x, y, v.label, Pen::new(Ink::Fg2));
    let Some(val) = v.value else {
        not_yet(c, x, y + 1, w, "");
        return;
    };
    let over = val > v.limit;
    let ink = if over { Ink::Warn } else { Ink::Fg };
    let at = c.text(x, y + 1, &v.unit.format(val), Pen::bold(ink));
    c.text(at + 1, y + 1, &v.limit_text, Pen::new(Ink::Fg3));
    let top = v.values.iter().copied().fold(v.limit * 1.25, f64::max);
    c.mark(
        Rect::new(x + VITAL_LABEL, y, w.saturating_sub(VITAL_LABEL), chart),
        Graphic::Spark {
            values: v.values,
            top: Some(top),
            band: Some((0.0, v.limit)),
            target: Some(v.limit),
            label: Some(v.unit.format(v.limit)),
            tone: if over { Tone::Warn } else { Tone::Calm },
            axis: Axis::Samples,
        },
    );
}

/// The last export's age against its warning age, as a bullet graph.
fn export(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) {
    c.text(x, y, "last export", Pen::new(Ink::Fg2));
    let Some(at) = m.vitals.export_at else {
        not_yet(c, x, y + 1, w, "no passed export in /metrics");
        return;
    };
    let age = m.now.duration_since(at);
    let hours = m.drawn_age(age).as_secs_f64() / 3600.0;
    let warn = BACKUP_WARN_AGE.as_secs_f64() / 3600.0;
    let over = age > BACKUP_WARN_AGE;
    let ink = if over { Ink::Warn } else { Ink::Fg };
    let at_x = c.text(x, y + 1, &short(age), Pen::bold(ink));
    let limit = format!("≤ {} h", BACKUP_WARN_AGE.as_hours());
    c.text(at_x + 1, y + 1, &limit, Pen::new(Ink::Fg3));
    c.mark(
        Rect::new(x + VITAL_LABEL, y, w.saturating_sub(VITAL_LABEL), 2),
        Graphic::Bullet {
            value: hours,
            max: BACKUP_FAIL_AGE.as_secs_f64() / 3600.0,
            marker: Some(warn),
            tone: if over { Tone::Warn } else { Tone::Calm },
        },
    );
}

fn watching(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) -> u16 {
    // Push and inbox are read as you, passively, with every poll: the head says as whom.
    let read = m
        .you_read()
        .map(|agent| format!("as {agent}"))
        .filter(|t| crate::canvas::width(t) + 22 <= usize::from(w));
    match &read {
        Some(read) => section(
            c,
            x,
            y,
            w,
            "WATCHING FOR YOU",
            &[(read.as_str(), Pen::new(Ink::Fg3))],
        ),
        None => section(c, x, y, w, "WATCHING FOR YOU", &[]),
    }
    let mut y = y + 1;
    let key =
        |c: &mut Canvas, y: u16, k: &str| c.text(x, y, &format!("{k:<9}"), Pen::new(Ink::Fg3));
    let at = key(c, y, "answers");
    match &m.freshness {
        Freshness::Live { age } => {
            c.text_in(
                at,
                y,
                &format!("● polled {} ago · stream later", short(*age)),
                (x + w).saturating_sub(at),
                Pen::new(Ink::Fg),
            );
        }
        Freshness::CannotVouch { why, .. } => {
            c.text_in(
                at,
                y,
                &format!("● {why}"),
                (x + w).saturating_sub(at),
                Pen::new(Ink::Alarm),
            );
        }
    }
    y += 1;
    let at = key(c, y, "push");
    let (text, ink) = push_words(m, false);
    c.text_in(at, y, &text, (x + w).saturating_sub(at), Pen::new(ink));
    y += 1;
    let at = key(c, y, "health");
    match m.check(DoctorCheck::HealthWatch) {
        Some(ch) => {
            let (mark, ink) = check_mark(ch.level);
            let ink = if ch.level == CheckLevel::Ok {
                Ink::Fg
            } else {
                ink
            };
            let text = format!("{mark} {}", fit(&ch.detail, w));
            c.text_in(at, y, &text, (x + w).saturating_sub(at), Pen::new(ink));
        }
        None => {
            not_yet(c, at, y, (x + w).saturating_sub(at), "");
        }
    }
    y += 1;
    let at = key(c, y, "inbox");
    let (text, ink) = unread_words(m, false);
    c.text_in(at, y, &text, (x + w).saturating_sub(at), Pen::new(ink));
    y += 1;
    let at = key(c, y, "1st");
    let Some(current) = m.team.several() else {
        let (responder, ink) = responder_words(m, false);
        c.text_in(at, y, &responder, (x + w).saturating_sub(at), Pen::new(ink));
        return y + 1;
    };
    firsts(m, c, &current, at, y, (x + w).saturating_sub(at))
}

/// WATCHING FOR YOU's `1st` lines with several current orchestrators: each one's
/// projects, its name and its age in columns, and that each active project has one.
/// Returns the row after them.
fn firsts(
    m: &Model<'_>,
    c: &mut Canvas,
    current: &[&Orchestrator],
    x: u16,
    y: u16,
    room: u16,
) -> u16 {
    let cells = |s: &str| u16::try_from(crate::canvas::width(s)).unwrap_or(u16::MAX);
    let rows: Vec<(String, String, String)> = current
        .iter()
        .map(|o| {
            let (second, projects) = team::answers(o);
            let mark = if second { " 2nd" } else { "" };
            (
                format!("{}{mark}", projects.join(" ")),
                o.member.agent.to_string(),
                team::age(m, &o.member),
            )
        })
        .collect();
    // The projects give way to the longest name and its age.
    let named = rows
        .iter()
        .map(|(_, name, age)| cells(name).saturating_add(cells(age) + 1))
        .max()
        .unwrap_or(0);
    let column = rows
        .iter()
        .map(|(projects, ..)| cells(projects))
        .max()
        .unwrap_or(0)
        .min(room.saturating_sub(named.saturating_add(2)).max(3));
    let name_at = x + column + 2;
    let end = x + room;
    let mut y = y;
    for (o, (projects, name, age)) in current.iter().zip(&rows) {
        c.text_in(x, y, projects, column, Pen::new(Ink::Fg));
        let for_name = end.saturating_sub(name_at);
        // The age goes before the name is cut.
        let kept = cells(name).saturating_add(cells(age) + 1) <= for_name;
        let pen = Pen::new(team::ink(m, o));
        let next = c.text_in(name_at, y, name, for_name, pen);
        if kept {
            c.text(next + 1, y, age, Pen::new(Ink::Fg3));
        }
        y += 1;
    }
    if each_has_one(m) {
        c.text_in(
            name_at,
            y,
            "each active project has one",
            end.saturating_sub(name_at),
            Pen::new(Ink::Fg3),
        );
        y += 1;
    }
    y
}

/// Whether there is active work, and a live first responder for all of it.
fn each_has_one(m: &Model<'_>) -> bool {
    m.team.projects.iter().any(ProjectTeam::active) && m.team.uncovered(m.now).next().is_none()
}

/// The rows of WATCHING FOR YOU's `1st`.
fn first_rows(m: &Model<'_>) -> u16 {
    m.team.several().map_or(1, |current| {
        let rows = current.len() + usize::from(each_has_one(m));
        u16::try_from(rows).unwrap_or(u16::MAX)
    })
}

#[cfg(test)]
mod audit {
    use jiff::tz::TimeZone;

    use super::{Stretch, agents, draw, left_width, right};
    use crate::canvas::{Canvas, Frame, Pixels};
    use crate::model::Model;
    use crate::snapshot::Snapshot;
    use crate::theme::{Mode, Theme};

    /// A column drawn alone, returning the row its content ends at.
    type Column<'a> = &'a dyn Fn(&mut Canvas) -> u16;

    fn blank(f: &Frame, x: u16, y: u16) -> bool {
        f.cells[(x, y)].symbol() == " "
    }

    /// The checks go under the row each column says its content ends at: so that row
    /// must be true. Each column drawn alone leaves every row under its end blank, and
    /// the whole overview, checks and all, is that column above its end, cell for cell.
    #[test]
    fn the_checks_draw_only_under_what_each_column_drew() {
        let fixtures = [
            include_str!("../../tests/fixtures/needs-you.json"),
            include_str!("../../tests/fixtures/all-clear.json"),
            include_str!("../../tests/fixtures/cannot-vouch.json"),
        ];
        for json in fixtures {
            let s: Snapshot = serde_json::from_str(json).expect("the fixture");
            let m = Model::new(&s, s.taken_at, TimeZone::UTC);
            for cols in (150..=330).step_by(9).chain([330]) {
                for rows in (30..=100).step_by(2) {
                    let new = || Canvas::new(cols, rows, Theme::new(Mode::Light), Pixels::TextOnly);
                    let mut whole = new();
                    draw(&m, &mut whole);
                    let whole = whole.finish();
                    // The geometry `draw` uses for the three columns.
                    let mid_x = left_width(cols) + 4;
                    let mid_w = (cols - mid_x) * 52 / 100;
                    let right_x = mid_x + mid_w + 2;
                    let mid: Column<'_> =
                        &|c| agents(&m, c, mid_x, 3, mid_w - 1, rows - 4, Stretch::Tall);
                    let rt: Column<'_> = &|c| right(&m, c, right_x + 1, 3, cols - right_x - 2);
                    for (x, w, column) in [
                        (mid_x, mid_w - 1, mid),
                        (right_x + 1, cols - right_x - 2, rt),
                    ] {
                        let mut alone = new();
                        let end = column(&mut alone);
                        let alone = alone.finish();
                        for y in 0..rows.saturating_sub(1) {
                            for cx in x..x + w {
                                if y > end {
                                    assert!(
                                        blank(&alone, cx, y),
                                        "{cols}x{rows}: column {x} drew at ({cx}, {y}) under its end {end}"
                                    );
                                } else if y >= 3 {
                                    assert_eq!(
                                        alone.cells[(cx, y)].symbol(),
                                        whole.cells[(cx, y)].symbol(),
                                        "{cols}x{rows}: ({cx}, {y}) changed above end {end}"
                                    );
                                }
                            }
                        }
                        // Nothing of the checks past the column's right edge.
                        if x + w < cols {
                            for y in end + 1..rows.saturating_sub(1) {
                                assert_eq!(
                                    alone.cells[(x + w, y)].symbol(),
                                    whole.cells[(x + w, y)].symbol(),
                                    "{cols}x{rows}: ({}, {y}) past the column",
                                    x + w
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
