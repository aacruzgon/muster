//! What a screen draws on: the terminal's cell grid (ratatui's buffer), and the pixel
//! regions placed on that grid. The same [`Frame`] goes to a pane, where the cells are
//! terminal text and the marks kitty images, and to a PNG, where both are pixels.

use ratatui_core::buffer::{Buffer, CellWidth as _};
use ratatui_core::layout::Rect;
use ratatui_core::style::{Modifier, Style};

use muster_core::{AgentId, NoticeNumber, ProjectKey, TaskId};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::graphic::Graphic;
use crate::theme::{Ink, Rgb, Theme};

/// Whether marks are drawn as pixels or in their text form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pixels {
    /// As pixels: a pane with kitty graphics, or a PNG.
    Drawn,
    /// As text: a pane without kitty graphics, or the narrow form (wireframe 11).
    TextOnly,
}

/// How text is set: its ink, its weight and slant, and the panel under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pen {
    ink: Ink,
    style: Modifier,
    bg: Option<Ink>,
}

/// The modifiers a [`Pen`] sets or clears; any other a cell has is kept.
const PEN_STYLES: Modifier = Modifier::BOLD
    .union(Modifier::ITALIC)
    .union(Modifier::UNDERLINED)
    .union(Modifier::CROSSED_OUT);

impl Pen {
    /// Regular text in `ink`, on whatever is under it.
    pub const fn new(ink: Ink) -> Self {
        Self {
            ink,
            style: Modifier::empty(),
            bg: None,
        }
    }

    /// Bold text in `ink`.
    pub const fn bold(ink: Ink) -> Self {
        Self {
            ink,
            style: Modifier::BOLD,
            bg: None,
        }
    }

    /// Whether the text is bold.
    pub const fn is_bold(self) -> bool {
        self.style.contains(Modifier::BOLD)
    }

    /// The ink.
    pub const fn ink(self) -> Ink {
        self.ink
    }

    /// The same pen in `ink`.
    #[must_use]
    pub const fn in_ink(self, ink: Ink) -> Self {
        Self { ink, ..self }
    }

    /// The same pen, bold.
    #[must_use]
    pub const fn strong(self) -> Self {
        Self {
            style: self.style.union(Modifier::BOLD),
            ..self
        }
    }

    /// The same pen, slanted.
    #[must_use]
    pub const fn italic(self) -> Self {
        Self {
            style: self.style.union(Modifier::ITALIC),
            ..self
        }
    }

    /// The same pen, underlined.
    #[must_use]
    pub const fn underlined(self) -> Self {
        Self {
            style: self.style.union(Modifier::UNDERLINED),
            ..self
        }
    }

    /// The same pen, struck through.
    #[must_use]
    pub const fn crossed(self) -> Self {
        Self {
            style: self.style.union(Modifier::CROSSED_OUT),
            ..self
        }
    }

    /// The same pen on a panel of `bg`.
    #[must_use]
    pub const fn on(self, bg: Ink) -> Self {
        Self {
            bg: Some(bg),
            ..self
        }
    }

    /// The panel under it, if it sets one.
    pub const fn bg(self) -> Option<Ink> {
        self.bg
    }
}

/// A pixel region on the grid.
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    /// The cells it covers.
    pub area: Rect,
    /// The panel under it, which its pixels are drawn on.
    pub bg: Rgb,
    /// What it shows.
    pub graphic: Graphic,
}

/// What a click on a region does (DESIGN.md, section 5: keyboard first, mouse fully
/// supported).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The same as pressing this key: a tab, or a key in the key row.
    Key(char),
    /// Opens this task's detail (05): a "needs you" card, a ranked change, a link.
    Task(TaskId),
    /// Opens this agent's detail (06): an agent's strip, a claim's holder.
    Agent(AgentId),
    /// Opens what this notice of your inbox concerns: its task, its health check, or the
    /// group it stands for.
    Notice(NoticeNumber),
    /// Marks your inbox read up to and including this notice.
    ReadThrough(NoticeNumber),
    /// The same as a turn of the wheel here, -1 up and 1 down: a count of the rows hidden
    /// that way.
    Wheel(i32),
    /// Back from what a click opened.
    Back,
    /// Something of a roadmap.
    Plan(Plan),
}

/// What a click on a roadmap does, where a task's detail isn't what it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Opens this project's roadmap.
    Open(ProjectKey),
    /// Opens it at its first task on you.
    OnYou(ProjectKey),
    /// Opens where it and the work disagree.
    Drift(ProjectKey),
    /// Back to the list of every project's.
    List,
    /// Opens this phase, or folds it to a line.
    Fold(TaskId),
    /// Shows all that is under this epic, closed and waiting work too, or folds it again.
    All(TaskId),
}

/// The agents' list as drawn, when the screen has one: where it is, so the wheel over
/// it scrolls it, and how far it is scrolled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct List {
    /// The cells it covers.
    pub area: Rect,
    /// The first strip shown.
    pub first: u16,
    /// The furthest `first` goes: 0 when every strip is shown.
    pub most: u16,
}

/// A finished screen: cells and marks in one theme.
#[derive(Debug, Clone)]
pub struct Frame {
    /// The cells.
    pub cells: Buffer,
    /// The pixel regions over them, empty when drawn as text.
    pub marks: Vec<Mark>,
    /// The palette it was drawn in.
    pub theme: Theme,
    /// The regions a click acts on, the last drawn on top.
    pub hot: Vec<(Rect, Target)>,
    /// The agents' list, on a screen that has one.
    pub agents: Option<List>,
}

impl Frame {
    /// The region under the cell `(x, y)` and what a click there does: the last one
    /// drawn wins where regions overlap.
    pub fn target_at(&self, x: u16, y: u16) -> Option<&(Rect, Target)> {
        self.hot
            .iter()
            .rev()
            .find(|(area, _)| area.contains(ratatui_core::layout::Position { x, y }))
    }
}

/// A screen being drawn.
#[derive(Debug)]
pub struct Canvas {
    cells: Buffer,
    marks: Vec<Mark>,
    theme: Theme,
    pixels: Pixels,
    hot: Vec<(Rect, Target)>,
    /// The first strip the agents' list is asked to show.
    agents_from: u16,
    agents: Option<List>,
}

impl Canvas {
    /// An empty pane of `cols` × `rows` cells in `theme`'s pane colour.
    pub fn new(cols: u16, rows: u16, theme: Theme, pixels: Pixels) -> Self {
        let area = Rect::new(0, 0, cols, rows);
        let mut cells = Buffer::empty(area);
        cells.set_style(
            area,
            Style::default()
                .fg(theme.cell(Ink::Fg))
                .bg(theme.cell(Ink::Pane)),
        );
        Self {
            cells,
            marks: Vec::new(),
            theme,
            pixels,
            hot: Vec::new(),
            agents_from: 0,
            agents: None,
        }
    }

    /// Asks the agents' list to start at strip `first`; it goes no further than its
    /// end allows ([`List::first`] says where it started).
    pub const fn scroll_agents(&mut self, first: u16) {
        self.agents_from = first;
    }

    /// The strip the agents' list is asked to start at.
    pub(crate) const fn agents_from(&self) -> u16 {
        self.agents_from
    }

    /// Records the agents' list as drawn.
    pub(crate) const fn drew_agents(&mut self, list: List) {
        self.agents = Some(list);
    }

    /// A canvas as wide, to draw a block on and count its rows before it has a place.
    pub(crate) fn scratch(&self) -> Self {
        Self::new(self.width(), 256, self.theme, self.pixels)
    }

    /// The region under the cell `(x, y)`, as [`Frame::target_at`] finds it.
    pub fn target_at(&self, x: u16, y: u16) -> Option<&(Rect, Target)> {
        self.hot
            .iter()
            .rev()
            .find(|(area, _)| area.contains(ratatui_core::layout::Position { x, y }))
    }

    /// Makes `area` act on a click as `target` does.
    pub fn hot(&mut self, area: Rect, target: Target) {
        let area = area.intersection(self.cells.area);
        if !area.is_empty() {
            self.hot.push((area, target));
        }
    }

    /// Takes back every click so far but what scrolls: a question is asked over them.
    pub(crate) fn only_scrolls(&mut self) {
        self.hot
            .retain(|(_, target)| matches!(target, Target::Wheel(_)));
    }

    /// The hover highlight over `area`: the pane and panel tones under it, and the
    /// marks on them, a step raised. Coloured panels (a chip, an alarm) keep their
    /// colour, so a highlight never changes what a colour means.
    pub fn highlight(&mut self, area: Rect) {
        let area = area.intersection(self.cells.area);
        let plain = [self.theme.cell(Ink::Pane), self.theme.cell(Ink::Panel)];
        let raised = self.theme.cell(Ink::Panel2);
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                if let Some(cell) = self.cells.cell_mut((x, y))
                    && plain.contains(&cell.bg)
                {
                    cell.bg = raised;
                }
            }
        }
        let plain = [self.theme.rgb(Ink::Pane), self.theme.rgb(Ink::Panel)];
        for mark in &mut self.marks {
            if mark.area.intersects(area) && plain.contains(&mark.bg) {
                mark.bg = self.theme.rgb(Ink::Panel2);
            }
        }
    }

    /// The pane's width in cells.
    pub const fn width(&self) -> u16 {
        self.cells.area.width
    }

    /// The pane's height in cells.
    pub const fn height(&self) -> u16 {
        self.cells.area.height
    }

    /// Whether marks become pixels.
    pub const fn pixels(&self) -> Pixels {
        self.pixels
    }

    /// The palette.
    pub const fn theme(&self) -> Theme {
        self.theme
    }

    fn style(&self, pen: Pen) -> Style {
        let mut style = Style::default().fg(self.theme.cell(pen.ink));
        if let Some(bg) = pen.bg {
            style = style.bg(self.theme.cell(bg));
        }
        style
            .add_modifier(pen.style)
            .remove_modifier(PEN_STYLES.difference(pen.style))
    }

    /// Writes `text` at column `x` of row `y`, clipped at the pane's edge, and returns
    /// the column after it.
    pub fn text(&mut self, x: u16, y: u16, text: &str, pen: Pen) -> u16 {
        let room = self.width().saturating_sub(x);
        self.text_in(x, y, text, room, pen)
    }

    /// Writes `text` in at most `room` cells, ending in `…` when it doesn't fit, and
    /// returns the column after it.
    pub fn text_in(&mut self, x: u16, y: u16, text: &str, room: u16, pen: Pen) -> u16 {
        if y >= self.height() || x >= self.width() || room == 0 {
            return x;
        }
        let room = room.min(self.width() - x);
        let fitted = fit(text, room);
        let style = self.style(pen);
        let (end, _) = self
            .cells
            .set_stringn(x, y, &fitted, usize::from(room), style);
        end
    }

    /// Writes runs of text one after another, and returns the column after the last.
    pub fn spans(&mut self, x: u16, y: u16, spans: &[(&str, Pen)]) -> u16 {
        spans
            .iter()
            .fold(x, |at, (text, pen)| self.text(at, y, text, *pen))
    }

    /// Writes `text` so that it ends at column `right`, and returns where it starts.
    pub fn text_right(&mut self, right: u16, y: u16, text: &str, pen: Pen) -> u16 {
        let w = u16::try_from(width(text)).unwrap_or(u16::MAX);
        let x = right.saturating_sub(w);
        self.text(x, y, text, pen);
        x
    }

    /// Whether nothing is written in `area`.
    pub(crate) fn blank(&self, area: Rect) -> bool {
        let area = area.intersection(self.cells.area);
        area.positions().all(|at| {
            self.cells
                .cell(at)
                .is_none_or(|c| c.symbol().trim().is_empty())
        })
    }

    /// Paints `area` as a panel of `ink`, keeping what is written on it.
    pub fn panel(&mut self, area: Rect, ink: Ink) {
        let area = area.intersection(self.cells.area);
        self.cells
            .set_style(area, Style::default().bg(self.theme.cell(ink)));
    }

    /// Adds `modifier` (an underline) to the cells of `area`.
    pub fn modify(&mut self, area: Rect, modifier: Modifier) {
        let area = area.intersection(self.cells.area);
        self.cells
            .set_style(area, Style::default().add_modifier(modifier));
    }

    /// A horizontal rule from `x` for `len` cells.
    pub fn rule(&mut self, x: u16, y: u16, len: u16, ink: Ink) {
        let line: String = "─".repeat(usize::from(len));
        self.text_in(x, y, &line, len, Pen::new(ink));
    }

    /// A vertical rule from row `y` for `len` rows.
    pub fn vrule(&mut self, x: u16, y: u16, len: u16, ink: Ink) {
        for row in y..y.saturating_add(len) {
            self.text(x, row, "│", Pen::new(ink));
        }
    }

    /// Places `graphic` over `area`: as pixels when the canvas draws them, else as its
    /// text form on the area's first row.
    pub fn mark(&mut self, area: Rect, graphic: Graphic) {
        let area = area.intersection(self.cells.area);
        if area.is_empty() {
            return;
        }
        let bg = self
            .cells
            .cell((area.x, area.y))
            .and_then(|c| Rgb::of(c.bg))
            .unwrap_or_else(|| self.theme.rgb(Ink::Pane));
        // The cells under a mark are blank, so nothing shows through it or around it.
        for row in area.y..area.bottom() {
            let blank = " ".repeat(usize::from(area.width));
            self.cells.set_stringn(
                area.x,
                row,
                &blank,
                usize::from(area.width),
                Style::default(),
            );
        }
        match self.pixels {
            Pixels::Drawn => self.marks.push(Mark { area, bg, graphic }),
            Pixels::TextOnly => {
                for (i, (ch, ink)) in graphic.text_form(area.width).into_iter().enumerate() {
                    let x = area.x + u16::try_from(i).unwrap_or(u16::MAX);
                    let mut buf = [0_u8; 4];
                    self.text(x, area.y, ch.encode_utf8(&mut buf), Pen::new(ink));
                }
            }
        }
    }

    /// Removes the marks that overlap `area`, so what is drawn there last stays on
    /// top: a pixel region would cover the cells under it.
    pub fn unmark(&mut self, area: Rect) {
        self.marks.retain(|m| !m.area.intersects(area));
    }

    /// The finished screen.
    pub fn finish(self) -> Frame {
        Frame {
            cells: self.cells,
            marks: self.marks,
            theme: self.theme,
            hot: self.hot,
            agents: self.agents,
        }
    }
}

/// `text` cut to `room` cells, ending in `…` when it was longer. A wide character
/// that would cross the edge is left out whole.
pub fn fit(text: &str, room: u16) -> String {
    let room = usize::from(room);
    if width(text) <= room {
        return text.to_owned();
    }
    let mut out = take_width(text, room.saturating_sub(1)).to_owned();
    if room > 0 {
        out.push('…');
    }
    out
}

/// The longest start of `text` at most `room` cells wide, cut between graphemes.
pub fn take_width(text: &str, room: usize) -> &str {
    let mut used = 0;
    for (at, g) in text.grapheme_indices(true) {
        let w = grapheme_width(g);
        if used + w > room {
            return &text[..at];
        }
        used += w;
    }
    text
}

/// The width of `text` in cells, as the cell buffer writes it: each grapheme by its
/// display width (two for CJK and most emoji, none for a zero-width character), and
/// none for a grapheme with a control character in it, which is dropped.
pub fn width(text: &str) -> usize {
    text.graphemes(true).map(grapheme_width).sum()
}

/// The cells one grapheme takes, as [`Buffer::set_stringn`] counts them.
pub fn grapheme_width(g: &str) -> usize {
    if g.contains(char::is_control) {
        0
    } else {
        usize::from(g.cell_width())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Mode;

    #[test]
    fn text_that_does_not_fit_ends_in_an_ellipsis() {
        assert_eq!(fit("checking the pane", 8), "checkin…");
        assert_eq!(fit("short", 8), "short");
    }

    #[test]
    fn wide_and_zero_width_text_is_measured_as_it_is_drawn() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本語"), 6);
        assert_eq!(width("👍🏽 ok"), 5);
        assert_eq!(width("e\u{301}t\u{e9}"), 3);
        assert_eq!(width("a\u{200b}b"), 2);
        assert_eq!(width("a\x1b[31mb"), 6);
        assert_eq!(fit("日本語のテキスト", 7), "日本語…");
        assert_eq!(fit("日本語のテキスト", 8), "日本語…");
        assert_eq!(fit("ae\u{301}bcdef", 4), "ae\u{301}b…");
        assert_eq!(take_width("日本", 3), "日");
        // Written, the cut text fills its room and ends in the ellipsis: nothing is
        // dropped silently at the edge.
        let mut c = Canvas::new(9, 1, Theme::new(Mode::Light), Pixels::Drawn);
        assert_eq!(c.text_in(0, 0, "表は日本語です", 8, Pen::new(Ink::Fg)), 7);
        let frame = c.finish();
        assert_eq!(frame.cells[(0, 0)].symbol(), "表");
        assert_eq!(frame.cells[(6, 0)].symbol(), "…");
    }

    #[test]
    fn writing_past_the_edge_is_clipped_not_a_panic() {
        let mut c = Canvas::new(10, 2, Theme::new(Mode::Light), Pixels::Drawn);
        assert_eq!(c.text(8, 0, "abcdef", Pen::new(Ink::Fg)), 10);
        assert_eq!(c.text(3, 5, "abc", Pen::new(Ink::Fg)), 3);
        let frame = c.finish();
        assert_eq!(frame.cells[(9, 0)].symbol(), "…");
    }

    #[test]
    fn a_mark_without_pixels_becomes_its_text_form() {
        let mut c = Canvas::new(10, 1, Theme::new(Mode::Light), Pixels::TextOnly);
        c.mark(
            Rect::new(0, 0, 4, 1),
            Graphic::Lease {
                left: 1.0,
                tone: crate::graphic::Tone::Calm,
                assumed: false,
            },
        );
        let frame = c.finish();
        assert_eq!(frame.marks, []);
        assert_eq!(frame.cells[(3, 0)].symbol(), "■");
    }
}
