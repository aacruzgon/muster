//! A long screen as lines of cells, built first and then painted, so that it scrolls, and a row
//! is one thing to select and to open, however many lines it has: the Agents tab and the
//! roadmap.

use ratatui_core::layout::Rect;

use super::scroll_marker;
use crate::canvas::{Canvas, Pen, Target, width};
use crate::graphic::Graphic;
use crate::theme::Ink;
use crate::words::noun;

/// A run of text on a line, at a column of its pane column.
#[derive(Debug, Clone)]
pub(super) struct Seg {
    at: u16,
    room: u16,
    text: String,
    pen: Pen,
}

/// One row of cells.
#[derive(Debug, Clone, Default)]
pub(super) struct Line {
    pub(super) segs: Vec<Seg>,
    /// A lease ring at the right end.
    pub(super) ring: Option<Graphic>,
    /// The graphics on it, each at a column and as wide.
    pub(super) marks: Vec<(u16, u16, Graphic)>,
    /// A bar at the left edge, as a strip that needs a look has.
    pub(super) edge: Option<(&'static str, Ink)>,
    /// A rule from the end of the text to the column's end.
    pub(super) rule: bool,
    /// The panel behind it.
    pub(super) band: Option<Ink>,
    /// The selectable row it belongs to.
    pub(super) row: Option<usize>,
    /// What a click does where no row of it is: the folds it names open, say.
    pub(super) target: Option<Target>,
    /// The parts of it, each from a column and as wide, where a click does something else.
    pub(super) hots: Vec<(u16, u16, Target)>,
}

impl Seg {
    /// Whether it begins at column `at`.
    pub(super) const fn is_at(&self, at: u16) -> bool {
        self.at == at
    }
}

impl Line {
    /// With `text` at its first column, under what it has: a spine's piece.
    pub(super) fn under(mut self, text: &str, pen: Pen) -> Self {
        let text = text.to_owned();
        let room = cells(&text);
        self.segs.insert(
            0,
            Seg {
                at: 0,
                room,
                text,
                pen,
            },
        );
        self
    }

    /// With `text` ending before column `to`, which a click on does `target`; nothing when it
    /// would run into what is there.
    pub(super) fn right_hot(self, to: u16, text: &str, pen: Pen, target: Target) -> Self {
        if !self.fits(to, text) {
            return self;
        }
        self.right(to, text, pen).hot(target)
    }

    /// With `text` at column `at`, in at most `room` cells.
    pub(super) fn put(mut self, at: u16, room: u16, text: impl Into<String>, pen: Pen) -> Self {
        self.segs.push(Seg {
            at,
            room,
            text: text.into(),
            pen,
        });
        self
    }

    /// The column after its last text.
    pub(super) fn end(&self) -> u16 {
        self.segs
            .last()
            .map_or(0, |s| s.at.saturating_add(cells(&s.text).min(s.room)))
    }

    /// With `text` right after what it has, up to column `to`.
    pub(super) fn then(self, to: u16, text: impl Into<String>, pen: Pen) -> Self {
        let at = self.end();
        self.put(at, to.saturating_sub(at), text, pen)
    }

    /// With `text` ending before column `to`; nothing when it would run into what is
    /// there.
    pub(super) fn right(self, to: u16, text: impl Into<String>, pen: Pen) -> Self {
        let text = text.into();
        let w = cells(&text);
        let at = to.saturating_sub(w);
        if at <= self.end() {
            return self;
        }
        self.put(at, w, text, pen)
    }

    /// Whether `text` fits right of what it has, a space between, before column `to`.
    pub(super) fn fits(&self, to: u16, text: &str) -> bool {
        to.saturating_sub(cells(text)) > self.end()
    }

    /// With `graphic` at column `at`, `w` cells wide.
    pub(super) fn mark(mut self, at: u16, w: u16, graphic: Graphic) -> Self {
        self.marks.push((at, w, graphic));
        self
    }

    /// With its last text doing `target` on a click.
    pub(super) fn hot(mut self, target: Target) -> Self {
        if let Some(seg) = self.segs.last() {
            let w = cells(&seg.text).min(seg.room);
            self.hots.push((seg.at, w, target));
        }
        self
    }

    /// Whether anything is written or drawn on it.
    pub(super) fn is_blank(&self) -> bool {
        self.segs.is_empty() && self.marks.is_empty() && !self.rule
    }
}

/// `text` on one line when it fits `room`, its spacing kept; else wrapped.
pub(super) fn folded(text: &str, room: u16) -> Vec<String> {
    if cells(text) <= room {
        vec![text.to_owned()]
    } else {
        super::wrap(text, room)
    }
}

pub(super) fn cells(text: &str) -> u16 {
    u16::try_from(width(text)).unwrap_or(u16::MAX)
}

/// Where a column of lines is scrolled to, and the row that is selected in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Scroll {
    /// The first line shown.
    pub(super) from: u16,
    /// Scroll so that the selected row is shown: the keys have just moved it.
    pub(super) follow: bool,
    /// The selected row.
    pub(super) selected: Option<usize>,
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
    for (at, wide, graphic) in line.marks.iter().filter(|(at, ..)| *at < w) {
        let place = Rect::new(x + at, y, (*wide).min(w - at), 1);
        c.mark(place, graphic.clone());
    }
    if let Some(ring) = &line.ring {
        c.mark(Rect::new(x + w.saturating_sub(2), y, 2, 1), ring.clone());
    }
    if let Some((bar, ink)) = line.edge {
        c.text(x.saturating_sub(1), y, bar, Pen::new(ink));
    }
    if selected {
        c.text(x.saturating_sub(1), y, "›", Pen::bold(Ink::Fg));
    }
}

/// Paints `lines` from `from` into `rows` rows of `area`, with the selection and each row's
/// click, which `opens` it.
fn paint(
    c: &mut Canvas,
    lines: &[Line],
    area: Rect,
    (from, rows): (usize, u16),
    selected: Option<usize>,
    opens: &dyn Fn(usize) -> Option<Target>,
) {
    let mut marked = None;
    for (y, line) in (area.y..area.y + rows).zip(lines.iter().skip(from)) {
        let chosen = line.row.is_some() && line.row == selected;
        let first = chosen && marked != line.row;
        if first {
            marked = line.row;
        }
        paint_line(c, line, area, y, first);
        let over = Rect::new(area.x, y, area.width, 1);
        if chosen {
            c.highlight(over);
        }
        if let Some(target) = line.row.and_then(opens).or_else(|| line.target.clone()) {
            c.hot(over, target);
        }
        for (at, wide, target) in line.hots.iter().filter(|(at, ..)| *at < area.width) {
            let wide = (*wide).min(area.width - at);
            c.hot(Rect::new(area.x + at, y, wide, 1), target.clone());
        }
    }
}

/// The lines the selected row is on: its first and last.
fn span_of(lines: &[Line], selected: Option<usize>) -> Option<(usize, usize)> {
    let is = |l: &Line| l.row.is_some() && l.row == selected;
    let first = lines.iter().position(is)?;
    let last = lines.iter().rposition(is)?;
    Some((first, last))
}

/// A column that gives up no line to what it can't show: from `scroll.from`, which stays within
/// it, or far enough to show a row the keys have just selected in it, with a count of what is
/// hidden each way. Returns the furthest it scrolls: 0 when it fits.
pub(super) fn paint_whole(
    c: &mut Canvas,
    lines: &[Line],
    area: Rect,
    scroll: &mut Scroll,
    opens: &dyn Fn(usize) -> Option<Target>,
) -> u16 {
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
    let mut from = usize::from(scroll.from).min(most);
    if scroll.follow
        && let Some((first, last)) = span_of(lines, scroll.selected)
    {
        if scroll.selected == Some(0) {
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
    scroll.from = u16::try_from(from).unwrap_or(u16::MAX);
    let rows = u16::try_from(shown(from)).unwrap_or(u16::MAX);
    let above = u16::from(from > 0);
    let body = Rect::new(area.x, area.y + above, area.width, rows);
    paint(c, lines, body, (from, rows), scroll.selected, opens);
    let mut count = |y: u16, arrow: char, way: i32, hidden: usize| {
        if hidden > 0 {
            let text = format!("{arrow} +{hidden} more {}", noun(hidden, "line", "lines"));
            let end = c.text_in(area.x, y, &text, area.width, Pen::new(Ink::Fg3));
            c.hot(Rect::new(area.x, y, end - area.x, 1), Target::Wheel(way));
        }
    };
    count(area.y, '↑', -1, from);
    let below = lines.len().saturating_sub(from + usize::from(rows));
    count(body.y + rows, '↓', 1, below);
    u16::try_from(most).unwrap_or(u16::MAX)
}

/// `lines` from `scroll.from`, which stays within them, with a count of what is hidden each way;
/// returns the furthest it goes.
pub(super) fn paint_scrolled(
    c: &mut Canvas,
    lines: &[Line],
    area: Rect,
    scroll: &mut Scroll,
    opens: &dyn Fn(usize) -> Option<Target>,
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
    let mut from = usize::from(scroll.from);
    if scroll.follow
        && let Some((first, last)) = span_of(lines, scroll.selected)
    {
        from = from
            .max((last + 1).saturating_sub(usize::from(rows)))
            .min(first);
    }
    let from = from.min(most);
    scroll.from = u16::try_from(from).unwrap_or(u16::MAX);
    let body = Rect::new(area.x, area.y + u16::from(over), area.width, rows);
    paint(c, lines, body, (from, rows), scroll.selected, opens);
    if over {
        scroll_marker(c, area.x, area.y, area.width, from, true);
        scroll_marker(c, area.x, body.y + rows, area.width, most - from, false);
    }
    u16::try_from(most).unwrap_or(u16::MAX)
}
