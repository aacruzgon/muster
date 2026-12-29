//! What the two detail screens (05, 06) share: the breadcrumb under the tab row, chips,
//! right-aligned facts, and their narrow text forms, set as lines and scrolled.

use ratatui_core::layout::Rect;

use super::{Screen, chip};
use crate::canvas::{Canvas, Pen, width};
use crate::graphic::Graphic;
use crate::markdown::{self, Line};
use crate::model::Model;
use crate::theme::Ink;

/// The attention chip and the trail to this screen, on the second row.
pub(super) fn crumbs(m: &Model<'_>, c: &mut Canvas, from: Screen, last: &str) {
    let x = chip(m, c, 1, 1) + 4;
    let view = from.view().address().trim_start_matches('@');
    let room = c.width().saturating_sub(x + 1);
    let at = c.text_in(x, 1, &format!("{view} › "), room, Pen::new(Ink::Fg3));
    c.text_in(
        at,
        1,
        last,
        c.width().saturating_sub(at + 1),
        Pen::new(Ink::Fg),
    );
}

/// Chips from `x` on row `y`, each ` text ` on a panel, a cell apart, as many as fit in
/// `room`; returns the column after the last.
pub(super) fn chips(c: &mut Canvas, x: u16, y: u16, room: u16, items: &[(String, Pen)]) -> u16 {
    let end = x.saturating_add(room);
    let mut at = x;
    for (text, pen) in items {
        let label = format!(" {text} ");
        let w = u16::try_from(width(&label)).unwrap_or(u16::MAX);
        if at.saturating_add(w) > end {
            break;
        }
        let pen = if pen.bg().is_some() {
            *pen
        } else {
            pen.on(Ink::Panel2)
        };
        at = c.text(at, y, &label, pen) + 1;
    }
    at
}

/// A time as the screens show one: the clock today, or the day and the clock.
pub(super) fn when(m: &Model<'_>, at: jiff::Timestamp) -> String {
    if m.now.duration_since(at).as_secs() < 20 * 3600 {
        format!("{} today", m.clock(at))
    } else {
        let day = at
            .to_zoned_datetime(m.tz.clone())
            .strftime("%b %d")
            .to_string();
        format!("{day} {}", m.clock(at))
    }
}

/// `text` ending at column `right` of row `y`, never left of `left`.
pub(super) fn right(c: &mut Canvas, left: u16, right: u16, y: u16, text: &str, pen: Pen) {
    let room = right.saturating_sub(left);
    let fitted = crate::canvas::fit(text, room);
    c.text_right(right, y, &fitted, pen);
}

/// A graphic's text form as one run per cell, for a line of the narrow form.
pub(super) fn text_runs(graphic: &Graphic, cells: u16) -> Vec<(String, Pen)> {
    graphic
        .text_form(cells)
        .into_iter()
        .map(|(ch, ink)| (ch.to_string(), Pen::new(ink)))
        .collect()
}

/// The narrow form's lines: each added wrapped to the room, its first run's leading
/// spaces kept as the indent of the lines after.
#[derive(Debug, Default)]
pub(super) struct Lines {
    pub(super) room: u16,
    pub(super) lines: Vec<Line>,
}

impl Lines {
    pub(super) const fn new(room: u16) -> Self {
        Self {
            room,
            lines: Vec::new(),
        }
    }

    /// Adds `runs`, wrapped, the lines after the first under its text.
    pub(super) fn add(&mut self, runs: &[(String, Pen)]) {
        let plain: String = runs.iter().map(|(t, _)| t.as_str()).collect();
        if width(&plain) <= usize::from(self.room) {
            self.lines.push(Line {
                spans: runs.to_vec(),
                fill: None,
            });
            return;
        }
        let indent = u16::try_from(plain.len() - plain.trim_start().len()).unwrap_or(0);
        let inner = self.room.saturating_sub(indent).max(8);
        let mut trimmed = runs.to_vec();
        if let Some((first, _)) = trimmed.first_mut() {
            *first = first.trim_start().to_owned();
        }
        for parts in markdown::wrap(&trimmed, inner) {
            self.lines.push(
                Line {
                    spans: parts,
                    fill: None,
                }
                .indented(indent),
            );
        }
    }

    /// Adds one run.
    pub(super) fn text(&mut self, text: impl Into<String>, pen: Pen) {
        self.add(&[(text.into(), pen)]);
    }

    /// Adds an empty line.
    pub(super) fn blank(&mut self) {
        self.lines.push(Line::blank());
    }

    /// Adds a section's title, a blank line before it unless it is the first.
    pub(super) fn title(&mut self, title: &str, after: &str) {
        if !self.lines.is_empty() {
            self.blank();
        }
        let mut runs = vec![(title.to_owned(), Pen::bold(Ink::Fg2))];
        if !after.is_empty() {
            runs.push((format!("  {after}"), Pen::new(Ink::Fg3)));
        }
        self.add(&runs);
    }
}

/// Draws `lines` from row `top` down to the key row, scrolled by `scroll`; returns the
/// largest scroll that still shows the last line, and notes the lines shown on row
/// `top - 1` at the right when they don't all fit.
pub(super) fn scrolled(c: &mut Canvas, lines: &[Line], top: u16, scroll: u16) -> u16 {
    scrolled_of(c, lines.len(), lines.iter(), top, scroll)
}

/// [`scrolled`] with lines that aren't in one place: `count` of them.
pub(super) fn scrolled_of<'a>(
    c: &mut Canvas,
    count: usize,
    lines: impl Iterator<Item = &'a Line>,
    top: u16,
    scroll: u16,
) -> u16 {
    let bottom = c.height().saturating_sub(1);
    let visible = bottom.saturating_sub(top);
    let total = u16::try_from(count).unwrap_or(u16::MAX);
    let most = total.saturating_sub(visible);
    let scroll = scroll.min(most);
    let room = c.width().saturating_sub(2);
    for (i, line) in lines
        .skip(usize::from(scroll))
        .take(usize::from(visible))
        .enumerate()
    {
        let y = top + u16::try_from(i).unwrap_or(0);
        line.draw(c, 1, y, room);
    }
    if most > 0 && top > 0 {
        let shown = format!(
            " {}–{} of {total} · j k ",
            scroll + 1,
            (scroll + visible).min(total)
        );
        c.text_right(
            c.width().saturating_sub(1),
            top - 1,
            &shown,
            Pen::new(Ink::Fg3),
        );
    }
    most
}

/// The narrow form's first row: the app, the view's name and the attention chip.
pub(super) fn narrow_head(m: &Model<'_>, c: &mut Canvas, name: &str) {
    c.panel(Rect::new(0, 0, c.width(), 1), Ink::Panel);
    let at = c.text(1, 0, "muster", Pen::bold(Ink::Fg));
    let at = c.text(at + 1, 0, name, Pen::bold(Ink::Fg));
    chip(m, c, at + 2, 0);
}
