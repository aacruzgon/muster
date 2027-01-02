//! The screens of the first view (docs/ui/DESIGN.md, section 4): the
//! overview (wireframes 01 and 02, one view in two states), its narrow text form (11),
//! and health (08). Each draws a [`Model`] on a [`Canvas`]; the persistent chrome (the
//! tab row, the attention line and the key row) is shared.

pub mod agent;
pub mod agents;
mod debrief;
pub mod detail;
pub mod graph;
pub mod health;
pub mod inbox;
mod lines;
mod machines;
mod narrow;
pub mod outside;
mod overview;
pub mod queue;
pub mod roadmap;
mod sheet;
mod steps;
pub mod task;
mod team;

use jiff::Timestamp;
use muster_api::CheckLevel;
use muster_core::AgentId;
use ratatui_core::layout::Rect;
use ratatui_core::style::Modifier;

use crate::attention;
use crate::canvas::{Canvas, Pen, Target, width};
use crate::keys::{self, Does, Hint, On, QUIT, TABS, Want, may, must};
use crate::model::{Freshness, Model, SEEN_WITHIN, Yours, need_you};
use crate::theme::Ink;

/// A screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// 1, the overview: does anything need me? Wireframes 01 and 02 by the data, and
    /// 11 below [`NARROW_BELOW`] columns.
    Overview,
    /// 2, the roadmaps: where each project is, and one of them opened (13).
    Roadmap,
    /// The roadmaps' narrow text form at any width: the text twin of `@roadmap`.
    RoadmapText,
    /// 3, the dependency graph: the frontier (04).
    Graph,
    /// The graph's text form at any width: the text twin of `@graph`.
    GraphText,
    /// 4, the agents: each project's, and who answers for it (12).
    Agents,
    /// The agents' narrow text form at any width: the text twin of `@agents`.
    AgentsText,
    /// 6, health: checks and vitals (08).
    Health,
    /// The overview's narrow text form at any width (11): also the text twin of
    /// `@overview`.
    Narrow,
    /// 5, the inbox and the attention model (07).
    Inbox,
    /// The inbox's narrow text form at any width.
    InboxText,
    /// 7, the debrief: since you left (03).
    Debrief,
    /// The debrief's narrow text form at any width.
    DebriefText,
}

impl Screen {
    /// The screen's address (DESIGN.md, section 3).
    pub const fn address(self) -> &'static str {
        match self {
            Self::Overview | Self::Narrow => "@overview",
            Self::Roadmap | Self::RoadmapText => "@roadmap",
            Self::Graph | Self::GraphText => "@graph",
            Self::Agents | Self::AgentsText => "@agents",
            Self::Health => "@health",
            Self::Inbox | Self::InboxText => "@inbox",
            Self::Debrief | Self::DebriefText => "@debrief",
        }
    }

    /// The view the screen is a form of: its tab.
    #[must_use]
    pub const fn view(self) -> Self {
        match self {
            Self::Narrow => Self::Overview,
            Self::RoadmapText => Self::Roadmap,
            Self::GraphText => Self::Graph,
            Self::AgentsText => Self::Agents,
            Self::InboxText => Self::Inbox,
            Self::DebriefText => Self::Debrief,
            other => other,
        }
    }

    /// Its narrow text form (`t`), where it has one: health has none of its own.
    #[must_use]
    pub const fn text_form(self) -> Self {
        match self {
            Self::Overview => Self::Narrow,
            Self::Roadmap => Self::RoadmapText,
            Self::Graph => Self::GraphText,
            Self::Agents => Self::AgentsText,
            Self::Inbox => Self::InboxText,
            Self::Debrief => Self::DebriefText,
            other => other,
        }
    }

    /// Whether it is a narrow text form, drawn without pixels at any width.
    pub const fn is_text(self) -> bool {
        matches!(
            self,
            Self::Narrow
                | Self::RoadmapText
                | Self::GraphText
                | Self::AgentsText
                | Self::InboxText
                | Self::DebriefText
        )
    }
}

/// Below this many columns the overview is drawn in its narrow form (DESIGN.md,
/// section 10, simplified: one column below 100, and text only below 60 or without
/// graphics).
pub const NARROW_BELOW: u16 = 100;

/// The narrowest pane a screen is laid out on. A split or a drag can make one narrower
/// still, where the layouts have no room to work in.
pub const LEAST_COLS: u16 = 12;

/// On a pane narrower than [`LEAST_COLS`], says so in place of the screen. Every screen
/// asks this before it lays anything out.
fn too_narrow(c: &mut Canvas) -> bool {
    let narrow = c.width() < LEAST_COLS;
    if narrow {
        c.text(0, 0, "too narrow", Pen::new(Ink::Fg2));
        let end = c.text(0, 1, "q quits", Pen::new(Ink::Fg3));
        c.hot(Rect::new(0, 1, end, 1), Target::Key(QUIT));
    }
    narrow
}

/// Draws `screen` of `model` on `canvas`.
pub fn draw(screen: Screen, model: &Model<'_>, canvas: &mut Canvas) {
    if too_narrow(canvas) {
        return;
    }
    match screen {
        Screen::Overview if canvas.width() < NARROW_BELOW => narrow::draw(model, canvas),
        Screen::Overview => overview::draw(model, canvas),
        Screen::Narrow => narrow::draw(model, canvas),
        Screen::Roadmap | Screen::RoadmapText => {
            roadmap::draw_with(model, canvas, screen, &mut roadmap::Options::default());
        }
        Screen::Graph | Screen::GraphText => {
            graph::draw_with(model, canvas, screen, &graph::Options::default());
        }
        Screen::Agents | Screen::AgentsText => {
            agents::draw_with(model, canvas, screen, &mut agents::Options::default());
        }
        Screen::Health => health::draw_with(model, canvas, None),
        Screen::Inbox | Screen::InboxText => {
            inbox::draw_with(model, canvas, screen, &mut inbox::Options::default());
        }
        Screen::Debrief if canvas.width() < NARROW_BELOW => debrief::draw_narrow(model, canvas),
        Screen::Debrief => debrief::draw(model, canvas),
        Screen::DebriefText => debrief::draw_narrow(model, canvas),
    }
}

/// The cell of `n` that `share` (0 to 1) of the way across falls in.
fn share_cell(share: f64, n: usize) -> usize {
    let last = n.saturating_sub(1);
    let n32 = u32::try_from(last).unwrap_or(u32::MAX);
    let v = (share.clamp(0.0, 1.0) * f64::from(n32)).round();
    let whole = (0..=n32).find(|k| f64::from(*k) >= v).unwrap_or(n32);
    usize::try_from(whole).unwrap_or(last).min(last)
}

/// Which of `n` strips, each `each` rows tall, `room` rows show: all of them when they
/// fit, else as many whole ones as fit beside the `markers` rows the "+N more" lines
/// take, and at least `least`, from `from` as far as the last strip allows.
fn window(
    n: usize,
    each: u16,
    room: u16,
    markers: u16,
    least: usize,
    from: u16,
) -> std::ops::Range<usize> {
    if n.saturating_mul(usize::from(each)) <= usize::from(room) {
        return 0..n;
    }
    let shown = usize::from(room.saturating_sub(markers) / each.max(1))
        .max(least)
        .min(n);
    let first = usize::from(from).min(n - shown);
    first..first + shown
}

/// `↑ +2 more` over a scrolled list, `↓ +3 more` under it, with the key that shows
/// them; a click does what the key does. Nothing when none is hidden that way.
fn more_marker(c: &mut Canvas, x: u16, y: u16, w: u16, hidden: usize, up: bool) {
    let (arrow, key) = if up { ('↑', 'k') } else { ('↓', 'j') };
    let text = format!("{arrow} +{hidden} more · {key}");
    marker(c, Rect::new(x, y, w, 1), hidden, &text, Target::Key(key));
}

/// [`more_marker`] where `j` and `k` move a selection: a click scrolls instead, as the
/// wheel does there, since the rows it counts are what a click on it asks for.
fn scroll_marker(c: &mut Canvas, x: u16, y: u16, w: u16, hidden: usize, up: bool) {
    let (arrow, key, way) = if up {
        ('↑', 'k', -1)
    } else {
        ('↓', 'j', 1)
    };
    let text = format!("{arrow} +{hidden} more · {key}");
    marker(c, Rect::new(x, y, w, 1), hidden, &text, Target::Wheel(way));
}

/// `text`, which counts the `hidden` rows, and what a click on it does; nothing when none
/// is hidden.
fn marker(c: &mut Canvas, area: Rect, hidden: usize, text: &str, target: Target) {
    if hidden == 0 {
        return;
    }
    let end = c.text_in(area.x, area.y, text, area.width, Pen::new(Ink::Fg2));
    let drawn = end.saturating_sub(area.x);
    c.hot(Rect::new(area.x, area.y, drawn, 1), target);
}

/// `+3 more need you`, which a pane has no room for, with the key that shows the whole queue
/// ([`queue`]); a click does what the key does.
fn more_need_you(c: &mut Canvas, x: u16, y: u16, w: u16, hidden: usize) {
    let end = c.text_in(
        x,
        y,
        &format!("+{hidden} more need you · e"),
        w,
        Pen::new(Ink::You),
    );
    c.hot(Rect::new(x, y, end.saturating_sub(x), 1), Target::Key('e'));
}

/// The tab row: the views, the answers' liveness and the clock.
fn tab_row(model: &Model<'_>, c: &mut Canvas, current: Screen) {
    let w = c.width();
    c.panel(Rect::new(0, 0, w, 1), Ink::Panel);
    // The right end first: the liveness and the clock never give way to the tabs.
    let clock = model.clock_s(model.now);
    let (dot, state, ink) = liveness(model);
    let right = w.saturating_sub(1);
    let x = c.text_right(right, 0, &clock, Pen::new(Ink::Fg));
    let x = c.text_right(x.saturating_sub(2), 0, &state, Pen::new(ink));
    let limit = c.text_right(x, 0, dot, Pen::new(ink)).saturating_sub(2);
    let mut x = c.text_in(1, 0, "muster", limit.saturating_sub(1), Pen::bold(Ink::Fg));
    // Each tab stays where a click finds it: what names the projects goes first, then the
    // tabs' names.
    let scope = "  all projects ";
    let cells = |s: &str| u16::try_from(width(s)).unwrap_or(u16::MAX);
    let named: u16 = TABS.iter().map(|(label, _)| cells(label) + 3).sum::<u16>() - 2;
    if x + cells(scope) + named <= limit {
        x = c.text(x, 0, scope, Pen::new(Ink::Fg2));
    } else if x + named > limit {
        tab_digits(c, current, x + 2, limit);
        return;
    }
    for (label, screen) in TABS {
        let pen = if screen == current.view() {
            Pen::bold(Ink::Fg)
        } else {
            Pen::new(Ink::Fg2)
        };
        let start = x + 1;
        let label_w = u16::try_from(width(label)).unwrap_or(u16::MAX);
        if start + label_w > limit {
            break;
        }
        x = c.text(start, 0, label, pen) + 2;
        if let Some(key) = label.chars().next() {
            c.hot(Rect::new(start, 0, label_w, 1), Target::Key(key));
        }
        if pen.is_bold() {
            c.modify(Rect::new(start, 0, label_w, 1), Modifier::UNDERLINED);
        }
    }
}

/// The tabs by their keys alone, from `x` to `limit`: where their names don't fit.
fn tab_digits(c: &mut Canvas, current: Screen, x: u16, limit: u16) {
    let mut x = x;
    for (label, screen) in TABS {
        let Some(key) = label.chars().next().filter(|_| x < limit) else {
            break;
        };
        let here = screen == current.view();
        let ink = if here { Ink::Fg } else { Ink::Fg2 };
        let pen = if here { Pen::bold(ink) } else { Pen::new(ink) };
        c.text(x, 0, &key.to_string(), pen);
        c.hot(Rect::new(x, 0, 1, 1), Target::Key(key));
        if here {
            c.modify(Rect::new(x, 0, 1, 1), Modifier::UNDERLINED);
        }
        x += 2;
    }
}

/// The liveness mark, its words and its ink.
fn liveness(model: &Model<'_>) -> (&'static str, String, Ink) {
    match &model.freshness {
        Freshness::Live { age } => (
            "● ",
            format!("live · {}", crate::model::short(*age)),
            Ink::Fg2,
        ),
        Freshness::CannotVouch { last_good, .. } => (
            "● ",
            match last_good {
                Some(at) => format!("can't vouch · {}", model.ago(*at)),
                None => "can't vouch".to_owned(),
            },
            Ink::Alarm,
        ),
    }
}

/// A silent orchestrator, when one of the UI's own interrupt rules holds (07;
/// docs/ui/DESIGN.md, section 12): what the chip and the head call it, and a line each.
struct Silent {
    words: String,
    lines: Vec<String>,
}

impl Silent {
    const GLOBAL: &str = "orchestrator silent";

    /// The rules that hold on a fresh answer: an old one says nothing of who is silent.
    fn now(model: &Model<'_>) -> Option<Self> {
        if !matches!(model.freshness, Freshness::Live { .. }) {
            return None;
        }
        if let Some(line) = attention::silent(model) {
            return Some(Self {
                words: Self::GLOBAL.to_owned(),
                lines: vec![line],
            });
        }
        let quiet = attention::quiet_projects(model);
        let words = match quiet.as_slice() {
            [] => return None,
            [(project, _)] => format!("{project} silent"),
            many => format!("{} projects silent", many.len()),
        };
        Some(Self {
            words,
            lines: quiet.into_iter().map(|(_, line)| line).collect(),
        })
    }

    /// What it adds to a chip that already says something.
    fn short(&self) -> &str {
        if self.words == Self::GLOBAL {
            "silent"
        } else {
            &self.words
        }
    }
}

/// The attention chip: how many things need the human, or that nothing does. A silent
/// orchestrator takes the place of "nothing needs you", and else follows the chip.
fn chip(model: &Model<'_>, c: &mut Canvas, x: u16, y: u16) -> u16 {
    let n = model.needs_you.len();
    let silent = Silent::now(model);
    let alarm = Pen::bold(Ink::Pane).on(Ink::Alarm);
    if let Some(silent) = &silent
        && n == 0
        && failing_words(model).is_none()
    {
        return c.text(x, y, &format!(" ● {} ", silent.words), alarm);
    }
    let end = state_chip(model, c, x, y, n);
    match silent {
        Some(silent) => c.text(end + 1, y, &format!(" ● {} ", silent.short()), alarm),
        None => end,
    }
}

/// The chip without the silent orchestrator.
fn state_chip(model: &Model<'_>, c: &mut Canvas, x: u16, y: u16, n: usize) -> u16 {
    if matches!(model.freshness, Freshness::CannotVouch { .. }) {
        let text = if n == 0 {
            " ● can't vouch ".to_owned()
        } else {
            format!(" ◆ {} · stale ", need_you(n))
        };
        c.text(x, y, &text, Pen::bold(Ink::Pane).on(Ink::Alarm))
    } else if n > 0 {
        c.text(
            x,
            y,
            &format!(" ◆ {} ", need_you(n)),
            Pen::bold(Ink::Pane).on(Ink::You),
        )
    } else if let Some(text) = failing_words(model) {
        // A failing check breaks the calm, as the receipt says it would.
        c.text(
            x,
            y,
            &format!(" ✕ {text} "),
            Pen::bold(Ink::Pane).on(Ink::Alarm),
        )
    } else {
        c.text(
            x,
            y,
            " ✓ nothing needs you ",
            Pen::bold(Ink::Fg).on(Ink::Panel2),
        )
    }
}

/// `1 check fails`, `2 checks fail`, or none when no doctor check is at fail.
fn failing_words(model: &Model<'_>) -> Option<String> {
    let (_, _, fail) = model.check_levels();
    match fail {
        0 => None,
        1 => Some("1 check fails".to_owned()),
        n => Some(format!("{n} checks fail")),
    }
}

/// The calm's headline when nothing is blocked on the human, and its ink: the calm
/// itself, the calm of the last good answer when it can't vouch, or a failing check or
/// a silent orchestrator, which break it (the receipt lists both among what would).
fn calm_head(model: &Model<'_>) -> (String, Ink) {
    if !matches!(model.freshness, Freshness::Live { .. }) {
        return ("Nothing needed you then.".to_owned(), Ink::Fg3);
    }
    let silent = Silent::now(model).map(|s| s.words);
    let broken: Vec<String> = failing_words(model).into_iter().chain(silent).collect();
    if broken.is_empty() {
        ("Nothing needs you.".to_owned(), Ink::Fg)
    } else {
        (format!("Not calm: {}.", broken.join(", ")), Ink::Alarm)
    }
}

/// The silent orchestrator under the calm's headline, from row `y`; returns the row
/// after it, `y` when none is.
fn silent_lines(model: &Model<'_>, c: &mut Canvas, x: u16, y: u16, room: u16) -> u16 {
    let mut y = y;
    for line in Silent::now(model).map(|s| s.lines).unwrap_or_default() {
        for (i, part) in wrap(&line, room.saturating_sub(2)).iter().enumerate() {
            if i == 0 {
                c.text(x, y, "●", Pen::bold(Ink::Alarm));
            }
            c.text(x + 2, y, part, Pen::bold(Ink::Alarm));
            y += 1;
        }
    }
    y
}

/// The failing checks, one line each, `✕ name  detail`, from row `y`, at most `most`;
/// returns the row after them.
fn failing_lines(model: &Model<'_>, c: &mut Canvas, x: u16, y: u16, room: u16, most: usize) -> u16 {
    let mut y = y;
    for check in model
        .checks
        .iter()
        .filter(|ch| ch.level == CheckLevel::Fail)
        .take(most)
    {
        let at = c.text_in(
            x,
            y,
            &format!("✕ {}  ", check.name),
            room,
            Pen::bold(Ink::Alarm),
        );
        c.text_in(
            at,
            y,
            &check.detail,
            (x + room).saturating_sub(at),
            Pen::new(Ink::Fg2),
        );
        y += 1;
    }
    y
}

/// `ok`, `ok · 1 warn`, `2 fail`: the checks in words, coloured only when not ok.
fn health_words(model: &Model<'_>, c: &mut Canvas, x: u16, y: u16) -> u16 {
    health_spans(model)
        .iter()
        .fold(x, |at, (text, pen)| c.text(at, y, text, *pen))
}

/// [`health_words`] before it is written, for a line that measures itself first.
fn health_spans(model: &Model<'_>) -> Vec<(String, Pen)> {
    let (_, warn, fail) = model.check_levels();
    if model.checks.is_empty() {
        return vec![("unknown".to_owned(), Pen::new(Ink::Fg3))];
    }
    let mut spans = vec![if fail > 0 {
        (format!("{fail} fail"), Pen::bold(Ink::Alarm))
    } else {
        ("ok".to_owned(), Pen::new(Ink::Fg))
    }];
    if warn > 0 {
        spans.push((format!(" · {warn} warn"), Pen::new(Ink::Warn)));
    }
    spans
}

/// The key row, the last row of every screen, with the view's address; with `back` where
/// Escape goes back to what opened the screen.
fn key_row(c: &mut Canvas, screen: Screen, back: bool) {
    if back || c.width() < NARROW_BELOW {
        let own: &[Want] = if back { &[must(Does::Back)] } else { &[] };
        view_keys(c, screen, own, screen.address());
        return;
    }
    let mut wanted: Vec<Want> = TABS.map(|(_, tab)| must(Does::View(tab))).into();
    wanted.extend(COMMON);
    let hints = keys::row(On::view(screen), &wanted);
    fitted_keys(c, &hints, screen.address());
}

/// The keys every row ends with.
const COMMON: [Want; 3] = [may(Does::TextForm), may(Does::ReadNow), must(Does::Quit)];

/// The key row of a view with no tab row over it: its `own` keys, then the other views',
/// so that a click reaches each of them from here too.
fn view_keys(c: &mut Canvas, screen: Screen, own: &[Want], address: &str) {
    let wanted = view_row(screen, own);
    fitted_keys(c, &keys::row(On::view(screen), &wanted), address);
}

/// [`view_keys`] for a form with so many keys of its own that another view's would find no
/// room beside the address: they all must be there, and the address is cut. Returns whether it
/// wasn't.
fn every_view_keys(c: &mut Canvas, screen: Screen, own: &[Want], address: &str) -> bool {
    let wanted: Vec<Want> = view_row(screen, own)
        .into_iter()
        .map(Want::required)
        .collect();
    let hints = keys::row(On::view(screen), &wanted);
    fitted_keys(c, &hints, address);
    bare(&hints) <= beside(c, address)
}

/// The keys of such a row: `own`, the other views' and the common ones.
fn view_row(screen: Screen, own: &[Want]) -> Vec<Want> {
    let others = TABS.iter().filter(|(_, tab)| *tab != screen.view());
    own.iter()
        .copied()
        .chain(others.map(|(_, tab)| {
            let view = Does::View(*tab);
            if *tab == Screen::Overview {
                must(view)
            } else {
                may(view)
            }
        }))
        .chain(COMMON)
        .collect()
}

/// The key row of a screen under its tab row: its `own` keys, then the common ones.
fn own_row(c: &mut Canvas, on: On, own: &[Want], address: &str) {
    let wanted = [own, &COMMON].concat();
    fitted_keys(c, &keys::row(on, &wanted), address);
}

/// The cells that the keys of `hints` take alone, each with a space around and no gap between two.
fn bare(hints: &[Hint]) -> u16 {
    let cells = |h: &Hint| u16::try_from(width(h.key)).unwrap_or(u16::MAX);
    hints.iter().map(|h| cells(h).saturating_add(2)).sum()
}

/// The room a key row has beside `address`.
fn beside(c: &Canvas, address: &str) -> u16 {
    let address = u16::try_from(width(address)).unwrap_or(u16::MAX);
    c.width().saturating_sub(address.saturating_add(3))
}

/// A key row of what of `hints` the pane has room for beside `address`.
fn fitted_keys(c: &mut Canvas, hints: &[Hint], address: &str) {
    let room = beside(c, address);
    // Where the keys all fit beside the address only with no gap between two, they have none.
    let gaps = u16::try_from(hints.len().saturating_sub(1)).unwrap_or(u16::MAX);
    if bare(hints) <= room && bare(hints).saturating_add(gaps) > room {
        let keys: Vec<(&str, &str)> = hints.iter().map(|h| (h.key, "")).collect();
        keys_spaced(c, &keys, address, 0);
        return;
    }
    // Where not even the keys that must be there fit beside it, the address is cut.
    let least = c.width().saturating_sub(2);
    let (keys, gap) = fit_keys(hints, room, least);
    // Words give way to the "at" before the address; keys don't.
    let beside_at = fit_keys(hints, room.saturating_sub(4), least);
    if beside_at.0.len() == keys.len() {
        keys_spaced(c, &beside_at.0, address, beside_at.1);
    } else {
        keys_spaced(c, &keys, address, gap);
    }
}

/// What of `hints` fits in `room` cells, and the gap between two: every key that must be
/// there, then the others, the views' last; then what each does, in the same order, the
/// views' names all or none. In a room too small for the ones that must be, `least` is what
/// they get: with no gap between two, and where that isn't enough the views' go first, then
/// the others from the end, but for the first and the last.
fn fit_keys(hints: &[Hint], room: u16, least: u16) -> (Vec<(&'static str, &'static str)>, u16) {
    let cells = |s: &str| u16::try_from(width(s)).unwrap_or(u16::MAX);
    // A key is its own cells and a space around; one cell at least between two.
    let bare = |h: &Hint| cells(h.key) + 3;
    let word = |h: &Hint| cells(h.word) + 1;
    let mut shown: Vec<bool> = hints.iter().map(|h| h.must).collect();
    let mut used: u16 = hints.iter().filter(|h| h.must).map(bare).sum();
    // What the gaps between those shown take.
    let together = |shown: &[bool]| {
        let count = shown.iter().filter(|shown| **shown).count();
        u16::try_from(count).unwrap_or(u16::MAX)
    };
    let end = hints.len().saturating_sub(1);
    for tabs in [true, false] {
        for (i, h) in hints.iter().enumerate().rev() {
            // The first, `esc` on a detail, and the last, `q`, stay whatever the room.
            let gives_way = h.must && h.is_tab() == tabs && (tabs || (i > 0 && i < end));
            if gives_way && used - together(&shown) > least {
                shown[i] = false;
                used -= bare(h);
            }
        }
    }
    if used > least + 1 {
        let keys = hints.iter().zip(&shown).filter(|(_, shown)| **shown);
        return (keys.map(|(h, _)| (h.key, "")).collect(), 0);
    }
    let room = room + 1;
    for tabs in [false, true] {
        for (i, h) in hints.iter().enumerate() {
            if !h.must && h.is_tab() == tabs && used + bare(h) <= room {
                shown[i] = true;
                used += bare(h);
            }
        }
    }
    let mut worded = vec![false; hints.len()];
    for first in [true, false] {
        for (i, h) in hints.iter().enumerate() {
            let its_turn = shown[i] && !h.is_tab() && h.must == first;
            if its_turn && !h.word.is_empty() && used + word(h) <= room {
                worded[i] = true;
                used += word(h);
            }
        }
    }
    let tabs = |i: &usize| shown[*i] && hints[*i].is_tab();
    let names: u16 = (0..hints.len()).filter(tabs).map(|i| word(&hints[i])).sum();
    if used + names <= room {
        (0..hints.len()).filter(tabs).for_each(|i| worded[i] = true);
        used += names;
    }
    let keys: Vec<(&str, &str)> = hints
        .iter()
        .enumerate()
        .filter(|(i, _)| shown[*i])
        .map(|(i, h)| (h.key, if worded[i] { h.word } else { "" }))
        .collect();
    let between = u16::try_from(keys.len().saturating_sub(1)).unwrap_or(0);
    let gap = [3, 2]
        .into_iter()
        .find(|gap| used + (gap - 1) * between <= room)
        .unwrap_or(1);
    (keys, gap)
}

/// A key row of `keys`, each a key and what it does, `gap` cells between two, and a click on
/// one acts as the key does; the address on the right.
fn keys_spaced(c: &mut Canvas, keys: &[(&str, &str)], address: &str, gap: u16) {
    keys_from(c, 1, keys, address, gap);
}

/// Row `row` as an empty panel, over whatever was drawn there.
fn bare_row(c: &mut Canvas, row: u16) {
    let width = c.width();
    c.unmark(Rect::new(0, row, width, 1));
    c.text_in(
        0,
        row,
        &" ".repeat(usize::from(width)),
        width,
        Pen::new(Ink::Fg),
    );
    c.panel(Rect::new(0, row, width, 1), Ink::Panel);
}

/// [`keys_spaced`] with the first key at column `x`.
fn keys_from(c: &mut Canvas, x: u16, keys: &[(&str, &str)], address: &str, gap: u16) {
    let row = c.height().saturating_sub(1);
    let width = c.width();
    // Drawn last, over anything that ran into the last row.
    bare_row(c, row);
    // The address never writes over a key: "at" goes first when there is no room, then
    // the keys' last cells.
    let keys_end = draw_keys(c, x, row, keys, gap) + 1;
    let room = width.saturating_sub(1);
    let address_w = u16::try_from(crate::canvas::width(address)).unwrap_or(u16::MAX);
    let start = room.saturating_sub(address_w);
    if start >= keys_end + 4 {
        c.text_right(start.saturating_sub(1), row, "at", Pen::new(Ink::Fg3));
    }
    let from = start.max(keys_end.min(room)).max(1);
    c.text_in(
        from,
        row,
        address,
        room.saturating_sub(from),
        Pen::new(Ink::Agent),
    );
}

/// What answers a question, and the cells between two: the longest first. Enter is a yes and
/// Escape a no whether or not there is room to say so.
fn answers() -> [(Vec<(&'static str, &'static str)>, u16); 3] {
    let wanted = [
        must(Does::Yes),
        must(Does::No),
        must(Does::Open).saying("yes"),
        must(Does::Back).saying("no"),
    ];
    let hints = keys::row(On::Question, &wanted);
    let worded = |hints: &[Hint]| hints.iter().map(|h| (h.key, h.word)).collect();
    let bare = hints[..2].iter().map(|h| (h.key, "")).collect();
    [(worded(&hints), 3), (worded(&hints[..2]), 2), (bare, 1)]
}

/// Asks `question` in place of the key row, its answers beside it; nothing else but what
/// scrolls answers a click while it is asked. A pane too narrow for both on one row has the
/// question on the rows above. Returns how many those are; none where the pane is too short
/// for them, and nothing is asked.
fn ask_row(c: &mut Canvas, question: &str, address: &str) -> Option<u16> {
    let cells = |s: &str| u16::try_from(width(s)).unwrap_or(u16::MAX);
    let room = c.width().saturating_sub(2);
    // Words give way to the address, and the address to the bare keys.
    let beside_address = room.saturating_sub(cells(address) + 2);
    let answers = answers();
    let fitting = |before: u16| {
        let taken = |keys: &[(&str, &str)], gap: u16| {
            let worded = |word: &str| if word.is_empty() { 0 } else { cells(word) + 1 };
            let each = keys.iter().map(|(key, word)| cells(key) + 2 + worded(word));
            let between = u16::try_from(keys.len().saturating_sub(1)).unwrap_or(0);
            before + each.sum::<u16>() + gap * between
        };
        [beside_address, room]
            .into_iter()
            .find_map(|room| answers.iter().find(|(keys, gap)| taken(keys, *gap) <= room))
    };
    let pen = Pen::bold(Ink::You);
    let row = c.height().saturating_sub(1);
    let after = cells(question).saturating_add(2);
    if let Some((keys, gap)) = fitting(after) {
        c.only_scrolls();
        keys_from(c, 1 + after, keys, address, *gap);
        c.text(1, row, question, pen);
        return Some(0);
    }
    let lines = wrap(question, room);
    let above = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let (keys, gap) = fitting(0).filter(|_| above <= row)?;
    c.only_scrolls();
    for (y, line) in (row - above..row).zip(&lines) {
        bare_row(c, y);
        c.text_in(1, y, line, room, pen);
    }
    keys_from(c, 1, keys, address, *gap);
    Some(above)
}

/// Draws `keys` from `x` on row `y`, `gap` cells between two, and what a click on each
/// does; returns the column after the last.
fn draw_keys(c: &mut Canvas, x: u16, y: u16, keys: &[(&str, &str)], gap: u16) -> u16 {
    let mut at = x;
    let mut end = x;
    for (key, what) in keys {
        let start = at;
        at = c.text(
            at,
            y,
            &format!(" {key} "),
            Pen::new(Ink::Fg).on(Ink::Panel2),
        );
        if !what.is_empty() {
            at = c.text(at + 1, y, what, Pen::new(Ink::Fg2));
        }
        let mut each = key.chars();
        match (*key, each.next(), each.next(), each.next()) {
            ("esc", ..) => c.hot(Rect::new(start, y, at - start, 1), Target::Back),
            (_, Some(k), None, None) => {
                c.hot(Rect::new(start, y, at - start, 1), Target::Key(k));
            }
            // Two keys on one label, `j k`: each has its half.
            (_, Some(first), Some(' '), Some(second)) => {
                c.hot(Rect::new(start, y, 2, 1), Target::Key(first));
                c.hot(Rect::new(start + 2, y, 3, 1), Target::Key(second));
            }
            _ => {}
        }
        end = at;
        at += gap;
    }
    end
}

/// A section's head: its title in bold caps, what follows it, and a rule to `x + w`.
fn section(c: &mut Canvas, x: u16, y: u16, w: u16, title: &str, after: &[(&str, Pen)]) {
    let mut at = c.text(x, y, title, Pen::bold(Ink::Fg2));
    if !after.is_empty() {
        at = c.spans(at + 1, y, after);
    }
    let end = x + w;
    if at + 2 < end {
        c.rule(at + 1, y, end - at - 1, Ink::Line);
    }
}

/// A check's mark: ✓ ok, ▲ warn, ✕ fail.
const fn check_mark(level: CheckLevel) -> (&'static str, Ink) {
    match level {
        CheckLevel::Ok => ("✓", Ink::Fg3),
        CheckLevel::Warn => ("▲", Ink::Warn),
        CheckLevel::Fail => ("✕", Ink::Alarm),
    }
}

/// Wraps `text` into lines of at most `room` cells, at spaces where it can.
fn wrap(text: &str, room: u16) -> Vec<String> {
    let room = usize::from(room.max(1));
    let mut lines = Vec::new();
    for para in text.lines() {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let need = if line.is_empty() {
                width(word)
            } else {
                width(&line) + 1 + width(word)
            };
            if need > room && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        lines.push(line);
    }
    lines
}

/// "not available yet", and why, in the design's quiet style: what the API can't give
/// is said, never faked.
fn not_yet(c: &mut Canvas, x: u16, y: u16, room: u16, why: &str) -> u16 {
    let at = c.text_in(x, y, "not available yet", room, Pen::new(Ink::Fg3));
    if why.is_empty() {
        return at;
    }
    c.text_in(
        at,
        y,
        &format!(" · {why}"),
        (x + room).saturating_sub(at),
        Pen::new(Ink::Fg3),
    )
}

/// Your push target in words, and its ink: `short` for the narrow form's one line.
fn push_words(m: &Model<'_>, short: bool) -> (String, Ink) {
    match m.push() {
        Yours::Known(Some(target)) if short => (target, Ink::Fg),
        Yours::Known(Some(target)) => (format!("✓ {target}"), Ink::Fg),
        Yours::Known(None) if short => ("none".to_owned(), Ink::Fg2),
        Yours::Known(None) => ("none · notices wait in your inbox".to_owned(), Ink::Fg2),
        Yours::TooOld if short => ("n/a".to_owned(), Ink::Fg3),
        Yours::TooOld => (TOO_OLD.to_owned(), Ink::Fg3),
        Yours::Failed(_) if short => ("not read".to_owned(), Ink::Warn),
        Yours::Failed(why) => (format!("▲ not read: {why}"), Ink::Warn),
        Yours::NotRead => ("not read yet".to_owned(), Ink::Fg3),
    }
}

/// Your unread notices in words, and their ink: `short` for the narrow form.
fn unread_words(m: &Model<'_>, short: bool) -> (String, Ink) {
    match m.unread() {
        Yours::Known((n, more)) => {
            let more = if more { "+" } else { "" };
            let ink = if n == 0 { Ink::Fg2 } else { Ink::Fg };
            (format!("{n}{more} unread"), ink)
        }
        Yours::TooOld if short => ("n/a".to_owned(), Ink::Fg3),
        Yours::TooOld => (TOO_OLD.to_owned(), Ink::Fg3),
        Yours::Failed(_) if short => ("not read".to_owned(), Ink::Warn),
        Yours::Failed(why) => (format!("▲ not read: {why}"), Ink::Warn),
        Yours::NotRead => ("not read yet".to_owned(), Ink::Fg3),
    }
}

/// The first responder in words, and its ink: `short` for a line with little room.
/// Teal (an agent's voice) while it was seen within [`SEEN_WITHIN`]; gray once it has
/// been quiet longer, or when there is none.
fn responder_words(m: &Model<'_>, short: bool) -> (String, Ink) {
    let words = |agent: &AgentId, kind: &str, last_seen: Timestamp| {
        let ago = m.ago(last_seen);
        let live = m.now.duration_since(last_seen) <= SEEN_WITHIN;
        let ink = if live { Ink::Agent } else { Ink::Fg2 };
        let text = match (short, live) {
            (true, true) => format!("{agent} · {ago}"),
            (true, false) => format!("{agent} · quiet {ago}"),
            (false, true) => format!("{agent} · {kind} · active {ago} ago"),
            (false, false) => format!("{agent} · {kind} · quiet {ago}"),
        };
        (text, ink)
    };
    // One current orchestrator is who the attention line names, so it is named here too.
    if let Some(member) = m.team.only().map(|o| &o.member)
        && let Some(last_seen) = member.last_seen
    {
        return words(&member.agent, &member.kind, last_seen);
    }
    match &m.crew {
        Yours::Known(crew) => match &crew.first_responder {
            Some(r) => words(&r.agent, &r.kind, r.last_seen),
            None => ("none recorded".to_owned(), Ink::Fg3),
        },
        Yours::TooOld if short => ("n/a".to_owned(), Ink::Fg3),
        Yours::TooOld => (TOO_OLD.to_owned(), Ink::Fg3),
        Yours::Failed(_) if short => ("not read".to_owned(), Ink::Warn),
        Yours::Failed(why) => (format!("▲ not read: {why}"), Ink::Warn),
        Yours::NotRead => ("not read yet".to_owned(), Ink::Fg3),
    }
}

/// The idle workers in words, and their ink: `short` for a line with little room.
fn idle_words(m: &Model<'_>, short: bool) -> (String, Ink) {
    match &m.crew {
        Yours::Known(crew) => (crew.idle_workers.to_string(), Ink::Fg2),
        Yours::TooOld if short => ("n/a".to_owned(), Ink::Fg3),
        Yours::TooOld => ("n/a · server too old".to_owned(), Ink::Fg3),
        Yours::Failed(_) => ("not read".to_owned(), Ink::Warn),
        Yours::NotRead => ("not read yet".to_owned(), Ink::Fg3),
    }
}

/// What a server too old for an endpoint shows in its place.
const TOO_OLD: &str = "not available · this server is too old to say";

#[cfg(test)]
mod tests {
    use super::wrap;

    #[test]
    fn wrapping_breaks_at_spaces() {
        assert_eq!(
            wrap("Need measured heights of anchors 3 and 4", 20),
            vec!["Need measured", "heights of anchors 3", "and 4"]
        );
    }
}
