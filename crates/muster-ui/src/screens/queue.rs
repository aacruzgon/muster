//! Everything that needs you, each question whole with its options and the command that answers
//! it: what the overview's cards have no room for, where a click on its `+N more need you`, or
//! `e`, leads. One column of text at any width, scrolled.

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

/// Between two items.
static BLANK: Line = Line {
    spans: Vec::new(),
    fill: None,
};

/// The items as last laid out. Setting Markdown is the costly part of a frame, so an item is
/// set again only when it changes, or what the clock says of it does.
#[derive(Debug, Default)]
pub struct Layout {
    /// What all were set for: the measure and the style.
    of: Option<(u16, Style)>,
    items: Vec<Laid>,
    builds: u64,
}

/// An item's lines, and what they were set from.
#[derive(Debug)]
struct Laid {
    item: NeedsYou,
    /// How long ago each thing was, and what it holds, as said.
    said: Vec<String>,
    lines: Vec<Line>,
}

impl Layout {
    /// How many items have been laid out, each time counted.
    pub const fn builds(&self) -> u64 {
        self.builds
    }

    /// Lays out what changed of `m`'s items.
    fn update(&mut self, m: &Model<'_>, room: u16, style: Style) {
        if self.of != Some((room, style)) {
            self.items.clear();
            self.of = Some((room, style));
        }
        self.items.truncate(m.needs_you.len());
        for (i, item) in m.needs_you.iter().enumerate() {
            let said = said(m, item);
            let kept = self.items.get(i);
            if kept.is_some_and(|k| k.item == *item && k.said == said) {
                continue;
            }
            let mut l = Lines::new(room);
            whole(m, &mut l, item, style);
            let laid = Laid {
                item: item.clone(),
                said,
                lines: l.lines,
            };
            match self.items.get_mut(i) {
                Some(old) => *old = laid,
                None => self.items.push(laid),
            }
            self.builds += 1;
        }
    }

    /// How many lines there are, with the blank ones between items.
    fn len(&self) -> usize {
        let lines: usize = self.items.iter().map(|laid| laid.lines.len() + 1).sum();
        lines.saturating_sub(1)
    }

    /// Every line, with the task it is of.
    fn lines(&self) -> impl Iterator<Item = (Option<&TaskId>, &Line)> {
        self.items.iter().enumerate().flat_map(|(i, laid)| {
            let gap = (i > 0).then_some((None, &BLANK));
            let own = laid.lines.iter().map(|line| (Some(&laid.item.id), line));
            gap.into_iter().chain(own)
        })
    }
}

/// What [`whole`] says of `item` that isn't in it.
fn said(m: &Model<'_>, item: &NeedsYou) -> Vec<String> {
    let times = std::iter::once(item.since)
        .chain(item.questions.iter().map(|q| q.at))
        .chain(item.block.as_ref().map(|b| b.since));
    times
        .map(|at| m.ago(at))
        .chain([m.holding_words(item, "no open task")])
        .collect()
}

/// Draws the queue over `from`'s tab row, or with the narrow head below [`NARROW_BELOW`] columns
/// or when `text` asks for it, scrolled by `scroll`. Returns the largest scroll that still shows
/// the last line. It lays every item out afresh; the live view keeps a [`Layout`] and calls
/// [`draw_with`].
pub fn draw(m: &Model<'_>, c: &mut Canvas, from: Screen, text: bool, scroll: u16) -> u16 {
    draw_with(m, c, from, text, scroll, &mut Layout::default())
}

/// [`draw`], with the lines kept in `layout` between frames.
pub fn draw_with(
    m: &Model<'_>,
    c: &mut Canvas,
    from: Screen,
    text: bool,
    scroll: u16,
    layout: &mut Layout,
) -> u16 {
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
    let room = c.width().saturating_sub(2).min(WIDEST);
    layout.update(m, room, c.theme().style());
    if layout.items.is_empty() {
        // Answered while it was open.
        let (head, ink) = calm_head(m);
        c.text_in(1, top, &head, room, Pen::bold(ink));
    }
    let lines = layout.lines().map(|(_, line)| line);
    let most = sheet::scrolled_of(c, layout.len(), lines, top, scroll);
    let bottom = c.height().saturating_sub(1);
    let shown = layout.lines().skip(usize::from(scroll.min(most)));
    for (y, (task, _)) in (top..bottom).zip(shown) {
        if let Some(id) = task {
            c.hot(Rect::new(0, y, c.width(), 1), Target::Task(id.clone()));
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
        let blocked = format!("  blocked --on person · {}", m.ago(block.since));
        let mut line = vec![(blocked, Pen::new(Ink::Fg2))];
        if let Some(agent) = &block.last_held_by {
            line.push((" · last held by ".to_owned(), Pen::new(Ink::Fg2)));
            line.push((agent.to_string(), Pen::new(Ink::Agent)));
        }
        l.add(&line);
        quote(l, &block.reason, style);
        l.text(format!("    {}", show(&item.id)), Pen::new(Ink::Fg2));
    }
    let holding = m.holding_words(item, "no open task");
    l.text(format!("  holding {holding}"), Pen::new(Ink::Fg3));
}
