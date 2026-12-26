//! Everything that needs you, each question whole with its options and the command that answers
//! it: what the overview's cards have no room for, where a click on its `+N more need you`, or
//! `e`, leads. One column of text at any width, scrolled.

use std::ops::Range;

use muster_core::TaskId;
use ratatui_core::layout::Rect;

use super::overview::{answer, show};
use super::sheet::{self, Lines};
use super::{NARROW_BELOW, Screen, calm_head, own_row, tab_row, too_narrow};
use crate::canvas::{Canvas, Pen, Target};
use crate::focus::Focus;
use crate::keys::{Does, On, Want, may, must};
use crate::markdown::{self, Line};
use crate::model::{Model, NeedsYou};
use crate::theme::{Ink, Style};

/// Its own keys, before the common ones; the last two only when it is longer than its pane.
const KEYS: [Want; 4] = [
    must(Does::Back),
    must(Does::Move).saying("scroll"),
    may(Does::Pages),
    may(Does::Ends),
];

/// The widest line: past it, words are hard to follow.
const WIDEST: u16 = 100;

/// Draws the queue over `from`'s tab row, or with the narrow head below [`NARROW_BELOW`] columns
/// or when `text` asks for it, scrolled by `scroll`. Returns the largest scroll that still shows
/// the last line.
pub fn draw(m: &Model<'_>, c: &mut Canvas, from: Screen, text: bool, scroll: u16) -> u16 {
    if too_narrow(c) {
        return 0;
    }
    let top = if text || c.width() < NARROW_BELOW {
        sheet::narrow_head(m, c, "Needs you");
        2
    } else {
        tab_row(m, c, from);
        sheet::crumbs(m, c, from, "needs you");
        3
    };
    let mut l = Lines::new(c.width().saturating_sub(2).min(WIDEST));
    let mut items: Vec<(Range<usize>, &TaskId)> = Vec::with_capacity(m.needs_you.len());
    for item in &m.needs_you {
        if !l.lines.is_empty() {
            l.blank();
        }
        let first = l.lines.len();
        whole(m, &mut l, item, c.theme().style());
        items.push((first..l.lines.len(), &item.id));
    }
    if items.is_empty() {
        // Answered while it was open.
        let (head, ink) = calm_head(m);
        l.text(head, Pen::bold(ink));
    }
    let most = sheet::scrolled(c, &l.lines, top, scroll);
    let from = usize::from(scroll.min(most));
    let bottom = c.height().saturating_sub(1);
    for (y, line) in (top..bottom).zip(from..) {
        if let Some((_, id)) = items.iter().find(|(lines, _)| lines.contains(&line)) {
            c.hot(Rect::new(0, y, c.width(), 1), Target::Task((*id).clone()));
        }
    }
    let keys = if most > 0 { &KEYS[..] } else { &KEYS[..2] };
    own_row(c, On::Queue, keys, &Focus::NeedsYou.address());
    most
}

/// Adds `text` with its Markdown set, a list's items a line each, in quotes: the first hangs
/// left of it, so that every line starts in one column.
fn quote(l: &mut Lines, text: &str, style: Style) {
    let pen = Pen::new(Ink::Fg);
    let mut lines = markdown::render(text, l.room.saturating_sub(5).max(8), style);
    if lines.is_empty() {
        lines.push(Line::blank());
    }
    if let Some(last) = lines.last_mut() {
        last.spans.push(("”".to_owned(), pen));
    }
    for (i, mut line) in lines.into_iter().enumerate() {
        if i == 0 {
            line.spans.insert(0, ("“".to_owned(), pen));
            line.fill = line.fill.map(|(from, ink)| (from + 1, ink));
        }
        l.lines.push(line.indented(if i == 0 { 3 } else { 4 }));
    }
}

/// An item with nothing left out: each of its questions, its block, and what waits on it.
fn whole(m: &Model<'_>, l: &mut Lines, item: &NeedsYou, style: Style) {
    let what = match &item.step {
        Some(step) => format!(" asks you at {}", step.badge()),
        None if item.questions.is_empty() => " blocked on you".to_owned(),
        None => " asks you".to_owned(),
    };
    l.add(&[
        ("◆ ".to_owned(), Pen::new(Ink::You)),
        (item.id.to_string(), Pen::bold(Ink::Fg)),
        (what, Pen::new(Ink::You)),
        (format!(" · {}", m.ago(item.since)), Pen::new(Ink::Fg2)),
    ]);
    l.text(format!("  {}", item.title), Pen::new(Ink::Fg));
    let command = l.room.saturating_sub(4);
    for q in &item.questions {
        l.add(&[
            (format!("  question {} · ", q.n), Pen::new(Ink::Fg2)),
            (q.by.to_string(), Pen::new(Ink::Agent)),
            (format!(" · {}", m.ago(q.at)), Pen::new(Ink::Fg2)),
        ]);
        quote(l, &q.question, style);
        for option in &q.options {
            let option = format!("    · {}", markdown::flat(option));
            l.text(option, Pen::new(Ink::Fg2));
        }
        for row in answer(&item.id, q.n, command) {
            l.text(format!("    {row}"), Pen::new(Ink::Fg2));
        }
    }
    if let Some(block) = &item.block {
        let who = block.by.as_ref().map(|by| format!("{by} "));
        l.add(&[
            (
                format!("  {}", who.unwrap_or_default()),
                Pen::new(Ink::Agent),
            ),
            (
                format!("blocked --on person · {}", m.ago(block.since)),
                Pen::new(Ink::Fg2),
            ),
        ]);
        quote(l, &block.reason, style);
        l.text(format!("    {}", show(&item.id)), Pen::new(Ink::Fg2));
    }
    let holding = m.holding_words(item, "no open task");
    l.text(format!("  holding {holding}"), Pen::new(Ink::Fg3));
}
