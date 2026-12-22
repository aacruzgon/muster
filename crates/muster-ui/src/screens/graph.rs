//! The dependency graph, wireframe 04: the frontier in epic bands, `blocks` edges running
//! left to right in layers, a panel with the critical path, what unblocks the most, and
//! the whole graph as a minimap. Words are terminal cells; only the edges, the lease
//! rings and the minimap are pixels. Below [`NARROW_BELOW`] columns, without pixels, or
//! after `t`, the same content as text: the text twin of `@graph`.

use std::collections::{BTreeMap, BTreeSet};

use jiff::SignedDuration;
use muster_core::TaskId;
use ratatui_core::layout::Rect;

use super::{
    NARROW_BELOW, Screen, attention_line, chip, keys_and_address, more_marker, section, tab_row,
    wrap,
};
use crate::canvas::{Canvas, Pen, Pixels, Target, fit, width};
use crate::frontier::{Band, Frontier, HOPS, Node, frontier};
use crate::graphic::{Dot, Edge, Graphic, Tone};
use crate::model::{Attention, Display, LEASE, Model, Strip};
use crate::snapshot::Answer;
use crate::theme::Ink;

/// What the reader has asked of the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// How many hops from the frontier are drawn (`+` `−`).
    pub hops: u8,
    /// Whether closed work within them is drawn however long ago it closed (`e`).
    pub expand: bool,
    /// Whether the critical path is drawn heavy (`c`).
    pub critical: bool,
    /// The first row shown of what doesn't fit (`j` `k`).
    pub from: u16,
    /// The task under the pointer, which the panel describes.
    pub pointed: Option<TaskId>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            hops: HOPS,
            expand: false,
            critical: true,
            from: 0,
            pointed: None,
        }
    }
}

/// From this many columns the panel is on the left of the graph.
const PANEL_AT: u16 = 150;
const PANEL_W: u16 = 30;
/// The column of the bands' names.
const LABEL_W: u16 = 15;
/// The column of what each band folds.
const STACK_W: u16 = 15;
/// Between two columns of tasks: where the edges run.
const GAP: u16 = 5;
const NODE_MIN: u16 = 20;
const NODE_MAX: u16 = 30;
/// The first row of the graph.
const TOP: u16 = 4;

/// Draws the graph in `screen`'s form; returns how far it scrolls.
pub fn draw_with(m: &Model<'_>, c: &mut Canvas, screen: Screen, options: &Options) -> u16 {
    let text = screen.is_text() || c.width() < NARROW_BELOW || c.pixels() == Pixels::TextOnly;
    let picture = frontier(m, options.hops, options.expand);
    let most = if text {
        // The narrow forms' one-row header.
        c.panel(Rect::new(0, 0, c.width(), 1), Ink::Panel);
        let at = c.text(1, 0, "muster", Pen::bold(Ink::Fg));
        let at = c.text(at + 1, 0, "2 Graph", Pen::bold(Ink::Fg));
        chip(m, c, at + 2, 0);
        draw_text(m, c, &picture, options)
    } else {
        tab_row(m, c, Screen::Graph);
        attention_line(m, c);
        draw_wide(m, c, &picture, options)
    };
    let keys: &[(&str, &str)] = if c.width() < NARROW_BELOW {
        &[("1", "overview"), ("j", "down"), ("k", "up"), ("q", "quit")]
    } else if c.width() < PANEL_AT {
        &[
            ("1", "overview"),
            ("+", "more hops"),
            ("-", "fewer"),
            ("e", "expand"),
            ("j", "down"),
            ("k", "up"),
            ("t", "text form"),
            ("q", "quit"),
        ]
    } else {
        &[
            ("1", "overview"),
            ("4", "inbox"),
            ("5", "health"),
            ("6", "debrief"),
            ("+", "more hops"),
            ("-", "fewer"),
            ("c", "critical path"),
            ("e", "expand"),
            ("j", "down"),
            ("k", "up"),
            ("t", "text form"),
            ("q", "quit"),
        ]
    };
    keys_and_address(c, keys, Screen::Graph.address());
    most
}

/// What is said of the edges when they aren't all there, and its ink.
fn links_words(m: &Model<'_>, f: &Frontier<'_>) -> Option<(String, Ink)> {
    match &m.snapshot.graph {
        None => Some(("links not read yet".to_owned(), Ink::Fg3)),
        Some(Answer::TooOld) => Some((
            "links not available · this server is too old to say".to_owned(),
            Ink::Fg3,
        )),
        Some(Answer::Failed(why)) => Some((format!("▲ links not read: {why}"), Ink::Warn)),
        Some(Answer::Answered(read)) if read.failure.is_some() => Some((
            format!(
                "▲ links as of {}: {}",
                m.clock(read.at),
                read.failure.as_deref().unwrap_or_default()
            ),
            Ink::Warn,
        )),
        Some(Answer::Answered(read)) if read.not_read > 0 => Some((
            format!("▲ links of {} tasks not read", read.not_read),
            Ink::Warn,
        )),
        Some(Answer::Answered(_)) if f.truncated => Some((
            "▲ a large graph was cut short: counts may be low".to_owned(),
            Ink::Warn,
        )),
        Some(Answer::Answered(_)) => None,
    }
}

/// `showing 47 of 512 tasks`, what the frontier is, and what is missing.
fn summary(m: &Model<'_>, f: &Frontier<'_>, options: &Options) -> Vec<(String, Pen)> {
    let mut out = vec![
        ("showing ".to_owned(), Pen::new(Ink::Fg2)),
        (f.nodes.len().to_string(), Pen::bold(Ink::Fg)),
        (format!(" of {} tasks   ", f.total), Pen::new(Ink::Fg2)),
        (
            format!("frontier = claimed, ready, on you, ±{} hops", options.hops),
            Pen::new(Ink::Fg3),
        ),
    ];
    if let Some((words, ink)) = links_words(m, f) {
        out.push((format!("   {words}"), Pen::new(ink)));
    }
    out
}

fn spans_in(c: &mut Canvas, x: u16, y: u16, room: u16, spans: &[(String, Pen)]) -> u16 {
    let end = x + room;
    let mut at = x;
    for (text, pen) in spans {
        at = c.text_in(at, y, text, end.saturating_sub(at), *pen);
    }
    at
}

fn to_u16(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

fn ratio(n: usize, of: usize) -> f64 {
    f64::from(u32::from(to_u16(n))) / f64::from(u32::from(to_u16(of.max(1))))
}

/// `uwb-142 ◆`'s ink.
const fn status_ink(display: Display) -> Ink {
    match display {
        Display::OnYou => Ink::You,
        Display::Claimed | Display::Ready => Ink::Fg,
        Display::Waiting | Display::Deferred | Display::Blocked => Ink::Fg2,
        Display::Closed => Ink::Fg3,
    }
}

/// How many open tasks a blocker holds up, as a badge says it; none when it is too few
/// to be worth one.
fn badge(f: &Frontier<'_>, node: &Node<'_>) -> Option<String> {
    let least = if node.display == Display::OnYou { 1 } else { 2 };
    let more = if f.truncated { "+" } else { "" };
    (node.unblocks >= least).then(|| format!("unblocks {}{more}", node.unblocks))
}

/// The claim's strip, when the task is claimed.
fn strip<'m>(m: &'m Model<'_>, id: &TaskId) -> Option<&'m Strip> {
    m.strips.iter().find(|s| s.task == *id)
}

/// What a task says beside its id: a quiet or ending claim, or when a deferral ends.
fn aside(m: &Model<'_>, node: &Node<'_>) -> Option<(String, Ink)> {
    if node.display == Display::Deferred {
        let until = node.task.defer_until?;
        let local = until.to_zoned_datetime(m.tz.clone());
        let today = m.now.to_zoned_datetime(m.tz.clone()).date();
        let words = if local.date() == today {
            format!("until {}", m.clock(until))
        } else {
            format!("until {}", local.strftime("%b %-d"))
        };
        return Some((words, Ink::Fg3));
    }
    let s = strip(m, &node.task.id)?;
    match s.attention {
        Attention::Expired => Some(("expired".to_owned(), Ink::Alarm)),
        Attention::LeaseEnding => Some((
            format!(
                "lease {}",
                crate::model::short(s.lease_until.duration_since(m.now))
            ),
            Ink::Warn,
        )),
        Attention::Quiet => Some((
            format!(
                "quiet {}",
                crate::model::short(s.silence().unwrap_or(SignedDuration::ZERO))
            ),
            Ink::Warn,
        )),
        Attention::None | Attention::Waiting => None,
    }
}

/// A place in a column: a task, or where an edge from a task passes it on its way to a
/// column further right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Slot<'a> {
    task: &'a TaskId,
    column: usize,
}

/// Where everything goes, in rows from the graph's first.
struct Layout<'a> {
    columns: usize,
    node_w: u16,
    /// Each task's and each passing edge's row.
    rows: BTreeMap<Slot<'a>, usize>,
    /// Each band's first row and height.
    bands: Vec<(usize, usize)>,
    /// The drawn tasks' columns.
    column: BTreeMap<&'a TaskId, usize>,
    height: usize,
}

/// The columns, and each task's: the deepest frontier task is kept in the last column;
/// other tasks past it are folded.
fn columns<'a>(f: &Frontier<'a>, room: u16) -> (usize, BTreeMap<&'a TaskId, usize>) {
    let needed = f.nodes.values().map(|n| n.layer + 1).max().unwrap_or(1);
    let fit = usize::from((room + GAP) / (NODE_MIN + GAP)).max(1);
    let n = needed.min(fit);
    let column = f
        .nodes
        .iter()
        .filter_map(|(id, node)| {
            if node.layer < n {
                Some((*id, node.layer))
            } else {
                matches!(
                    node.display,
                    Display::Claimed | Display::Ready | Display::OnYou
                )
                .then_some((*id, n - 1))
            }
        })
        .collect();
    (n, column)
}

/// Places each band's columns: a task level with what blocks it where that is free,
/// else under what is above it.
fn layout<'a>(f: &Frontier<'a>, room: u16) -> Layout<'a> {
    let (columns, column) = columns(f, room);
    let n = to_u16(columns);
    let node_w = (room.saturating_sub(GAP * (n - 1)) / n).clamp(1, NODE_MAX);
    let band_of: BTreeMap<&TaskId, usize> = f
        .bands
        .iter()
        .enumerate()
        .flat_map(|(i, b)| b.tasks.iter().map(move |t| (*t, i)))
        .collect();
    // Where each slot's edges come from, in the column before.
    let mut from: BTreeMap<Slot<'a>, BTreeSet<Slot<'a>>> = BTreeMap::new();
    let mut passing: BTreeSet<Slot<'a>> = BTreeSet::new();
    for (a, b) in &f.edges {
        let (Some(&ca), Some(&cb)) = (column.get(a), column.get(b)) else {
            continue;
        };
        let mut before = Slot {
            task: a,
            column: ca,
        };
        for k in ca + 1..cb {
            let here = Slot { task: a, column: k };
            passing.insert(here);
            from.entry(here).or_default().insert(before);
            before = here;
        }
        if cb > ca {
            from.entry(Slot {
                task: b,
                column: cb,
            })
            .or_default()
            .insert(before);
        }
    }

    let mut rows: BTreeMap<Slot<'a>, usize> = BTreeMap::new();
    let mut bands = Vec::with_capacity(f.bands.len());
    let mut top = 0;
    for (i, band) in f.bands.iter().enumerate() {
        let mut height = 3;
        for k in 0..columns {
            let mut slots: Vec<(Slot<'a>, bool)> = band
                .tasks
                .iter()
                .filter(|t| column.get(*t) == Some(&k))
                .map(|t| (Slot { task: t, column: k }, false))
                .chain(
                    passing
                        .iter()
                        .filter(|s| s.column == k && band_of.get(s.task) == Some(&i))
                        .map(|s| (*s, true)),
                )
                .collect();
            // Where it would sit level with what leads to it, and, for the order, where
            // those of other bands sit.
            let level = |slot: &Slot<'a>, own: bool| -> Option<usize> {
                let at: Vec<usize> = from
                    .get(slot)
                    .into_iter()
                    .flatten()
                    .filter(|s| !own || band_of.get(s.task) == Some(&i))
                    .filter_map(|s| rows.get(s).copied())
                    .collect();
                (!at.is_empty()).then(|| at.iter().sum::<usize>() / at.len())
            };
            let rank = |s: &Slot<'a>| {
                f.nodes.get(s.task).map_or(0, |n| match n.display {
                    Display::OnYou => 0,
                    Display::Claimed => 1,
                    Display::Ready => 2,
                    _ => 3,
                })
            };
            let mut ordered: Vec<(usize, u8, Slot<'a>, bool, Option<usize>)> = slots
                .drain(..)
                .map(|(s, pass)| {
                    let wanted = level(&s, true);
                    let near = wanted.or_else(|| level(&s, false)).unwrap_or(usize::MAX);
                    (near, rank(&s), s, pass, wanted)
                })
                .collect();
            ordered.sort();
            let mut next = top;
            for (_, _, slot, pass, wanted) in ordered {
                let at = wanted.map_or(next, |w| w.max(next));
                rows.insert(slot, at);
                let tall = if pass { 1 } else { 2 };
                height = height.max(at + tall - top);
                // A free row follows, where the next task's badge goes.
                next = at + tall + 1;
            }
        }
        bands.push((top, height));
        top += height + 1;
    }
    Layout {
        columns,
        node_w,
        rows,
        bands,
        column,
        height: top.saturating_sub(1),
    }
}

/// The part of the graph on screen.
#[derive(Clone, Copy)]
struct Window {
    from: usize,
    rows: u16,
}

impl Window {
    /// The pane's row of the graph's `row`, when it shows.
    fn at(self, row: usize) -> Option<u16> {
        row.checked_sub(self.from)
            .filter(|r| *r < usize::from(self.rows))
            .map(|r| TOP + to_u16(r))
    }

    /// The middle of `row` as a share of the window's height.
    fn share(self, row: usize) -> f64 {
        let rows = f64::from(self.rows.max(1));
        let row = f64::from(u32::from(to_u16(row)));
        let from = f64::from(u32::from(to_u16(self.from)));
        (row - from + 0.5) / rows
    }
}

fn draw_wide(m: &Model<'_>, c: &mut Canvas, picture: &Frontier<'_>, options: &Options) -> u16 {
    let cols = c.width();
    let lines = c.height();
    let panel = cols >= PANEL_AT;
    let left = if panel { PANEL_W + 3 } else { 1 };
    spans_in(
        c,
        left,
        2,
        cols.saturating_sub(left + 1),
        &summary(m, picture, options),
    );
    let stacks = picture.bands.iter().any(|band| band.folded() > 0);
    let stack_w = if stacks { STACK_W } else { 0 };
    let graph_x = left + LABEL_W;
    let room = cols.saturating_sub(graph_x + stack_w + 1);
    let lay = layout(picture, room);
    // The graph, what is elsewhere, and what `e` does, then the key row.
    let foot = 2;
    let rows = lines.saturating_sub(TOP + 1 + foot);
    let total = lay.height;
    let most = to_u16(total.saturating_sub(usize::from(rows)));
    let window = Window {
        from: usize::from(options.from.min(most)),
        rows,
    };
    if panel {
        draw_panel(m, c, picture, options, &lay, window);
        c.vrule(PANEL_W + 1, 2, lines.saturating_sub(3), Ink::Line);
    }
    if picture.nodes.is_empty() {
        c.text(
            left,
            TOP,
            "nothing is claimed, ready or waiting on you",
            Pen::new(Ink::Fg2),
        );
    }

    let col_x = |column: usize| graph_x + to_u16(column) * (lay.node_w + GAP);
    draw_edges(c, picture, options, &lay, window, &col_x);
    for (band, &(top, height)) in picture.bands.iter().zip(&lay.bands) {
        draw_label(c, band, picture.known, (left, top, height), window);
        for id in &band.tasks {
            let (Some(node), Some(&column)) = (picture.nodes.get(*id), lay.column.get(*id)) else {
                continue;
            };
            if let Some(&row) = lay.rows.get(&Slot {
                task: id,
                column: column,
            }) {
                let area = (col_x(column), row, lay.node_w);
                draw_node(m, c, picture, options, node, area, window);
            }
        }
        // What the columns have no room for is folded here too.
        let deeper = band
            .tasks
            .iter()
            .filter(|task| !lay.column.contains_key(*task))
            .count();
        if band.folded() + deeper > 0 {
            draw_stack(c, band, deeper, cols.saturating_sub(STACK_W), top, window);
        }
    }

    let foot_y = lines.saturating_sub(3);
    let elsewhere: usize = picture.elsewhere.iter().map(Band::folded).sum();
    if elsewhere > 0 {
        c.text_in(
            left,
            foot_y,
            &format!(
                "+{elsewhere} open in {} with nothing on the frontier",
                more_bands(picture.elsewhere.len())
            ),
            cols.saturating_sub(left + 1),
            Pen::new(Ink::Fg2),
        );
    }
    let closed: usize = picture.closed_folded.values().sum();
    if closed > 0 {
        c.text_in(
            left,
            foot_y + 1,
            "◀ closed work folds into its epic band · e expands",
            cols.saturating_sub(left + 1),
            Pen::new(Ink::Fg3),
        );
    }
    let below = total.saturating_sub(window.from + usize::from(rows));
    let right = cols.saturating_sub(18);
    if window.from > 0 {
        more_marker(c, right, 3, 17, window.from, true);
    }
    if below > 0 {
        more_marker(c, right, foot_y + 1, 17, below, false);
    }
    most
}

/// `1 more band`, `3 more bands`.
fn more_bands(n: usize) -> String {
    format!("{n} more band{}", if n == 1 { "" } else { "s" })
}

/// The edges of each gap as one mark, and the line of one passing a column.
fn draw_edges<'a>(
    c: &mut Canvas,
    f: &Frontier<'a>,
    options: &Options,
    lay: &Layout<'a>,
    window: Window,
    col_x: &impl Fn(usize) -> u16,
) {
    let critical: BTreeSet<(&TaskId, &TaskId)> = f
        .critical
        .windows(2)
        .filter(|_| options.critical)
        .map(|p| (p[0], p[1]))
        .collect();
    let mut gaps: Vec<Vec<Edge>> = vec![Vec::new(); lay.columns.saturating_sub(1)];
    let mut passing: BTreeMap<Slot<'a>, bool> = BTreeMap::new();
    for (a, b) in &f.edges {
        let (Some(&ca), Some(&cb)) = (lay.column.get(a), lay.column.get(b)) else {
            continue;
        };
        let heavy = critical.contains(&(*a, *b));
        for k in ca..cb {
            let here = Slot { task: a, column: k };
            let last = k + 1 == cb;
            let next = if last {
                Slot {
                    task: b,
                    column: cb,
                }
            } else {
                Slot {
                    task: a,
                    column: k + 1,
                }
            };
            let (Some(&y0), Some(&y1)) = (lay.rows.get(&here), lay.rows.get(&next)) else {
                continue;
            };
            if !last {
                *passing.entry(next).or_default() |= heavy;
            }
            let (from, to) = (window.share(y0), window.share(y1));
            if from.max(to) < 0.0 || from.min(to) > 1.0 {
                continue;
            }
            if let Some(gap) = gaps.get_mut(k) {
                gap.push(Edge {
                    from,
                    to,
                    heavy,
                    arrow: last,
                });
            }
        }
    }
    for (k, mut edges) in gaps.into_iter().enumerate() {
        if edges.is_empty() {
            continue;
        }
        // The heavy ones last, over the others.
        edges.sort_by_key(|e| e.heavy);
        let area = Rect::new(col_x(k) + lay.node_w, TOP, GAP, window.rows);
        c.mark(area, Graphic::Edges { edges });
    }
    for (slot, heavy) in passing {
        if let Some(y) = lay.rows.get(&slot).and_then(|r| window.at(*r)) {
            let (line, ink) = if heavy {
                ("━", Ink::Fg)
            } else {
                ("─", Ink::Line2)
            };
            let text = line.repeat(usize::from(lay.node_w));
            c.text(col_x(slot.column), y, &text, Pen::new(ink));
        }
    }
}

/// A band's name: its epic and how much of it is closed.
fn draw_label(
    c: &mut Canvas,
    band: &Band<'_>,
    known: bool,
    (x, top, height): (u16, usize, usize),
    window: Window,
) {
    let room = LABEL_W - 1;
    let (name, title) = band.epic.map_or_else(
        || (band.project.to_string(), no_epic(known).to_owned()),
        |e| (e.id.to_string(), e.title.as_str().to_owned()),
    );
    for row in top..top + height {
        if let Some(y) = window.at(row) {
            c.panel(Rect::new(x, y, room, 1), Ink::Panel);
        }
    }
    let mut lines = vec![(name, Pen::bold(Ink::Fg2))];
    lines.push((title, Pen::new(Ink::Fg2)));
    if let Some((done, of)) = band.closed {
        lines.push((format!("{done}/{of} closed"), Pen::new(Ink::Fg3)));
    }
    for (i, (text, pen)) in lines.iter().enumerate() {
        if let Some(y) = window.at(top + i) {
            c.text_in(x + 1, y, text, room - 1, pen.on(Ink::Panel));
            if let Some(epic) = band.epic {
                c.hot(Rect::new(x, y, room, 1), Target::Task(epic.id.clone()));
            }
        }
    }
}

/// What a band without an epic is called: that the epic wasn't read, when it wasn't.
const fn no_epic(known: bool) -> &'static str {
    if known { "no epic" } else { "epic not read" }
}

/// What is said instead of the critical path or the leverage when there is none: that
/// there is none, or that the edges weren't read.
const fn nothing(known: bool, none: &'static str) -> &'static str {
    if known { none } else { "links not read" }
}

/// A task: its glyph and id with what it holds up, then its title, on a panel.
fn draw_node(
    m: &Model<'_>,
    c: &mut Canvas,
    picture: &Frontier<'_>,
    options: &Options,
    node: &Node<'_>,
    (x, row, across): (u16, usize, u16),
    window: Window,
) {
    let bg = match node.display {
        Display::OnYou => Ink::YouBg,
        Display::Claimed | Display::Ready => Ink::Panel2,
        Display::Waiting | Display::Blocked | Display::Deferred | Display::Closed => Ink::Panel,
    };
    let ink = status_ink(node.display);
    let id = &node.task.id;
    let beside = aside(m, node);
    let on_path = options.critical && picture.critical.contains(&id);
    let edge = match &beside {
        Some((_, warn @ (Ink::Warn | Ink::Alarm))) => Some(("▌", *warn)),
        _ => on_path.then_some(("┃", Ink::Fg)),
    };
    if let Some(text) = badge(picture, node) {
        // Over the node, on the free row; the graph's first row has the pane's blank
        // one above it.
        let y = match row.checked_sub(1) {
            Some(above) => window.at(above),
            None => (window.from == 0).then_some(TOP - 1),
        };
        if let Some(y) = y {
            let chip = if node.display == Display::OnYou {
                Ink::You
            } else {
                Ink::Fg2
            };
            let text = format!(" {text} ");
            c.text_right(x + across - 1, y, &text, Pen::bold(Ink::Pane).on(chip));
        }
    }
    if let Some(y) = window.at(row) {
        c.panel(Rect::new(x, y, across, 1), bg);
        let head = format!("{} {id}", node.display.glyph());
        let at = c.text_in(x + 1, y, &head, across - 1, Pen::bold(ink).on(bg));
        let ring = strip(m, id).filter(|_| node.display == Display::Claimed);
        let mut right = x + across - 1;
        if let Some(s) = ring {
            let left = s.lease_until.duration_since(m.now);
            let share = (left.as_secs_f64() / LEASE.as_secs_f64()).clamp(0.0, 1.0);
            let tone = match s.attention {
                Attention::Expired => Tone::Alarm,
                Attention::LeaseEnding | Attention::Quiet => Tone::Warn,
                Attention::None | Attention::Waiting => Tone::Calm,
            };
            right = x + across - 3;
            c.mark(
                Rect::new(right, y, 2, 1),
                Graphic::Lease { left: share, tone },
            );
            right -= 1;
        }
        if let Some((text, ink)) = &beside {
            // Left of the ring, when it leaves the id clear.
            if right.saturating_sub(to_u16(width(text))) > at {
                c.text_right(right, y, text, Pen::new(*ink).on(bg));
            }
        }
        if let Some((mark, ink)) = edge {
            c.text(x, y, mark, Pen::bold(ink).on(bg));
        }
        c.hot(Rect::new(x, y, across, 1), Target::Task(id.clone()));
    }
    if let Some(y) = window.at(row + 1) {
        c.panel(Rect::new(x, y, across, 1), bg);
        let title_ink = if node.display == Display::Closed {
            Ink::Fg3
        } else {
            Ink::Fg2
        };
        c.text_in(
            x + 1,
            y,
            node.task.title.as_str(),
            across - 2,
            Pen::new(title_ink).on(bg),
        );
        if let Some((mark, ink)) = edge {
            c.text(x, y, mark, Pen::bold(ink).on(bg));
        }
        c.hot(Rect::new(x, y, across, 1), Target::Task(id.clone()));
    }
}

/// What a band folds: `+18 waiting`, and of what else.
fn folded_words(band: &Band<'_>, deeper: usize) -> (String, String) {
    let n = band.folded() + deeper;
    let what = if band.deferred + band.blocked == 0 {
        "waiting"
    } else {
        "open"
    };
    let mut parts = Vec::new();
    if band.deferred > 0 {
        parts.push(format!("{} deferred", band.deferred));
    }
    if band.blocked > 0 {
        parts.push(format!("{} blocked", band.blocked));
    }
    if parts.is_empty() {
        parts.push("further off".to_owned());
    }
    (format!("+{n} {what}"), parts.join(" · "))
}

fn draw_stack(c: &mut Canvas, band: &Band<'_>, deeper: usize, x: u16, top: usize, window: Window) {
    let (head, more) = folded_words(band, deeper);
    let w = STACK_W - 1;
    for (i, (text, pen)) in [(head, Pen::bold(Ink::Fg2)), (more, Pen::new(Ink::Fg3))]
        .iter()
        .enumerate()
    {
        if let Some(y) = window.at(top + i) {
            c.panel(Rect::new(x, y, w, 1), Ink::Panel);
            c.text_in(x + 1, y, text, w - 1, pen.on(Ink::Panel));
        }
    }
}

/// The longest chain as `mus-88 ◑ → mus-94 ◌`, wrapped to `room`.
fn chain_lines(f: &Frontier<'_>, room: u16) -> Vec<String> {
    let chain: Vec<String> = f
        .critical
        .iter()
        .map(|id| {
            let glyph = f
                .all
                .iter()
                .find(|(t, ..)| t == id)
                .map(|(_, d, _)| d.glyph());
            format!("{id} {}", glyph.unwrap_or(' '))
        })
        .collect();
    let mut lines = vec![String::new()];
    for (i, part) in chain.iter().enumerate() {
        let part = if i + 1 < chain.len() {
            format!("{part} →")
        } else {
            part.clone()
        };
        let line = lines.last_mut().filter(|l| !l.is_empty());
        match line {
            Some(l) if width(l) + 1 + width(&part) <= usize::from(room) => {
                l.push(' ');
                l.push_str(&part);
            }
            Some(_) => lines.push(part),
            None => lines = vec![part],
        }
    }
    lines
}

/// What the panel says of the task under the pointer.
fn pointed_lines(m: &Model<'_>, node: &Node<'_>, room: u16) -> Vec<(String, Ink)> {
    let id = &node.task.id;
    let mut out = vec![(
        format!("{} {id}", node.display.glyph()),
        status_ink(node.display),
    )];
    out.extend(
        wrap(node.task.title.as_str(), room)
            .into_iter()
            .take(2)
            .map(|l| (l, Ink::Fg)),
    );
    let state = node.task.claim.as_ref().map_or_else(
        || node.display.name().to_owned(),
        |claim| {
            format!(
                "{} · {} · lease {}",
                claim.agent,
                m.ago(claim.claimed_at),
                crate::model::short(claim.lease_until.duration_since(m.now))
            )
        },
    );
    out.extend(
        wrap(&state, room)
            .into_iter()
            .take(2)
            .map(|l| (l, Ink::Fg2)),
    );
    let list = |ids: &[&TaskId]| {
        ids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    if !node.blockers.is_empty() {
        let text = format!("blocked by {}", list(&node.blockers));
        out.extend(wrap(&text, room).into_iter().take(2).map(|l| (l, Ink::Fg2)));
    }
    out.push((format!("{} open downstream", node.unblocks), Ink::Fg2));
    out.push(("click to open".to_owned(), Ink::Fg3));
    out
}

const LEGEND: [(Display, &str); 7] = [
    (Display::Ready, "ready"),
    (Display::Waiting, "waiting on a task"),
    (Display::Claimed, "claimed (lease ring)"),
    (Display::OnYou, "blocked on you"),
    (Display::Blocked, "blocked, other"),
    (Display::Deferred, "deferred"),
    (Display::Closed, "closed (faded)"),
];

/// The panel's lines, from row `y`, while they fit above `end`.
struct Column<'c> {
    c: &'c mut Canvas,
    y: u16,
    end: u16,
}

impl Column<'_> {
    fn head(&mut self, title: &str) {
        if self.y + 1 < self.end {
            section(self.c, 1, self.y, PANEL_W - 1, title, &[]);
            self.y += 1;
        }
    }

    fn line(&mut self, text: &str, pen: Pen) {
        if self.y < self.end {
            self.c.text_in(1, self.y, text, PANEL_W - 1, pen);
            self.y += 1;
        }
    }
}

fn draw_panel(
    m: &Model<'_>,
    c: &mut Canvas,
    f: &Frontier<'_>,
    options: &Options,
    lay: &Layout<'_>,
    window: Window,
) {
    let end = c.height().saturating_sub(1);
    let mut col = Column { c, y: 2, end };
    col.head("FRONTIER");
    let projects = format!("all ({})", m.snapshot.projects.len());
    let hops = format!("{} from frontier", options.hops);
    let closed = if options.expand {
        "drawn within the hops"
    } else {
        "folded, last 6 h"
    };
    for (name, value) in [
        ("projects", projects.as_str()),
        ("hops", hops.as_str()),
        ("closed", closed),
        ("layout", "layered, left→right"),
    ] {
        col.line(&format!("{name:<9}{value}"), Pen::new(Ink::Fg2));
    }
    col.y += 1;

    col.head("CRITICAL PATH");
    if let Some(end) = f.critical.last() {
        col.line(&format!("to {end}"), Pen::bold(Ink::Fg));
        for line in chain_lines(f, PANEL_W - 1).into_iter().take(4) {
            col.line(&line, Pen::new(Ink::Fg));
        }
        col.line("est. not available yet", Pen::new(Ink::Fg3));
        col.line("task lengths aren't served", Pen::new(Ink::Fg3));
    } else {
        col.line(nothing(f.known, "no open chain"), Pen::new(Ink::Fg3));
    }
    col.y += 1;

    col.head("MOST LEVERAGE");
    let more = if f.truncated { "+" } else { "" };
    for (task, display, n) in f.leverage.iter().take(4) {
        col.line(
            &format!("{:<11}unblocks {n}{more}", task.id.to_string()),
            Pen::new(status_ink(*display)),
        );
    }
    if f.leverage.is_empty() {
        col.line(
            nothing(f.known, "nothing blocks open work"),
            Pen::new(Ink::Fg3),
        );
    }
    col.y += 1;

    let pointed = options.pointed.as_ref().and_then(|id| f.nodes.get(id));
    if let Some(node) = pointed {
        col.head("UNDER THE POINTER");
        for (line, ink) in pointed_lines(m, node, PANEL_W - 1) {
            col.line(&line, Pen::new(ink));
        }
    } else {
        col.head("LEGEND");
        for (display, what) in LEGEND {
            col.line(
                &format!("{} {what}", display.glyph()),
                Pen::new(status_ink(display)),
            );
        }
        col.line("━ critical path   ─ blocks", Pen::new(Ink::Fg2));
    }
    col.y += 1;

    col.head("FOLDED");
    for (project, n) in f.closed_folded.iter().take(4) {
        col.line(&format!("{project} closed {n} ✓"), Pen::new(Ink::Fg3));
    }
    let deep: usize = f.bands.iter().chain(&f.elsewhere).map(Band::folded).sum();
    col.line(&format!("open, further off {deep}"), Pen::new(Ink::Fg3));
    col.y += 1;

    let y = col.y;
    let rows = end.saturating_sub(y + 1);
    if rows >= 4 {
        section(c, 1, y, PANEL_W - 1, "WHOLE GRAPH", &[]);
        let map = minimap(f, lay, window);
        c.mark(Rect::new(1, y + 1, PANEL_W - 1, rows), map);
    }
}

/// The whole graph as dots: closed work at the left, the drawn columns in the middle,
/// open work further off at the right, and a frame around the rows on screen.
fn minimap(f: &Frontier<'_>, lay: &Layout<'_>, window: Window) -> Graphic {
    // A mix of the index's bits, so that neighbours don't fall into stripes.
    let spread = |n: u16| {
        let mixed = u32::from(n).wrapping_mul(0x9E37_79B9);
        let mixed = (mixed ^ (mixed >> 15)).wrapping_mul(0x85EB_CA6B);
        f64::from(u16::try_from(mixed >> 16).unwrap_or(0)) / f64::from(u16::MAX)
    };
    let total = lay.height.max(1);
    let dots = f
        .all
        .iter()
        .enumerate()
        .map(|(i, (id, display, drawn))| {
            let jitter = spread(to_u16(i));
            let order = ratio(i, f.all.len());
            let placed = lay.column.get(id).and_then(|k| {
                let row = lay.rows.get(&Slot {
                    task: id,
                    column: *k,
                })?;
                Some((ratio(*k, lay.columns), ratio(*row, total)))
            });
            let (x, y) = match placed {
                Some((x, y)) => (0.34 + x * 0.3 + jitter * 0.05, y),
                None if *display == Display::Closed => (0.02 + jitter * 0.26, order),
                None => (0.72 + jitter * 0.26, order),
            };
            let ink = match display {
                Display::OnYou => Ink::You,
                Display::Claimed | Display::Ready => Ink::Fg,
                _ if *drawn => Ink::Fg2,
                _ => Ink::Line2,
            };
            Dot { x, y, ink }
        })
        .collect();
    let top = ratio(window.from, total);
    let bottom = ratio(window.from + usize::from(window.rows), total).min(1.0);
    Graphic::Minimap {
        dots,
        frame: (0.31, top, 0.69, bottom),
    }
}

/// One line of the text form, and the task a click on it opens.
struct Line {
    spans: Vec<(String, Pen)>,
    task: Option<TaskId>,
}

impl Line {
    fn of(text: impl Into<String>, pen: Pen) -> Self {
        Self {
            spans: vec![(text.into(), pen)],
            task: None,
        }
    }

    fn blank() -> Self {
        Self::of("", Pen::new(Ink::Fg))
    }
}

/// A task in the text form: its glyph, id, title and what it holds up, then who holds it
/// and what it waits for.
fn text_node(m: &Model<'_>, f: &Frontier<'_>, node: &Node<'_>, room: u16, out: &mut Vec<Line>) {
    let id = &node.task.id;
    let ink = status_ink(node.display);
    let head = format!("{} {id} ", node.display.glyph());
    let tail = badge(f, node).map_or_else(String::new, |b| format!("  {b}"));
    let title_room = room
        .saturating_sub(1)
        .saturating_sub(to_u16(width(&head) + width(&tail)));
    let chip = if node.display == Display::OnYou {
        Ink::You
    } else {
        Ink::Fg2
    };
    out.push(Line {
        spans: vec![
            (" ".to_owned(), Pen::new(ink)),
            (head, Pen::bold(ink)),
            (fit(node.task.title.as_str(), title_room), Pen::new(ink)),
            (tail, Pen::bold(chip)),
        ],
        task: Some(id.clone()),
    });
    let mut about = Vec::new();
    if let Some(claim) = &node.task.claim {
        about.push((claim.agent.to_string(), Ink::Fg2));
    }
    if !node.blockers.is_empty() && node.display != Display::Closed {
        let ids: Vec<String> = node.blockers.iter().map(ToString::to_string).collect();
        about.push((format!("after {}", ids.join(", ")), Ink::Fg3));
    }
    if let Some((note, ink)) = aside(m, node) {
        about.push((note, ink));
    }
    if !about.is_empty() {
        let mut spans = vec![("     ".to_owned(), Pen::new(Ink::Fg2))];
        for (i, (text, ink)) in about.into_iter().enumerate() {
            if i > 0 {
                spans.push((" · ".to_owned(), Pen::new(Ink::Fg3)));
            }
            spans.push((text, Pen::new(ink)));
        }
        out.push(Line {
            spans,
            task: Some(id.clone()),
        });
    }
}

/// The text form's lines, everything the graph says, top to bottom.
fn text_lines(m: &Model<'_>, f: &Frontier<'_>, options: &Options, room: u16) -> Vec<Line> {
    let mut out = vec![Line::of(
        format!("showing {} of {} tasks", f.nodes.len(), f.total),
        Pen::new(Ink::Fg),
    )];
    out.push(Line::of(
        format!("claimed, ready, on you, ±{} hops", options.hops),
        Pen::new(Ink::Fg3),
    ));
    if let Some((words, ink)) = links_words(m, f) {
        out.extend(
            wrap(&words, room)
                .into_iter()
                .map(|l| Line::of(l, Pen::new(ink))),
        );
    }
    out.push(Line::blank());
    out.push(Line::of("CRITICAL PATH", Pen::bold(Ink::Fg2)));
    if f.critical.is_empty() {
        out.push(Line::of(
            format!(" {}", nothing(f.known, "no open chain")),
            Pen::new(Ink::Fg3),
        ));
    } else {
        out.extend(
            chain_lines(f, room.saturating_sub(2))
                .into_iter()
                .map(|l| Line::of(format!(" {l}"), Pen::new(Ink::Fg))),
        );
        out.push(Line::of(" estimate not available yet", Pen::new(Ink::Fg3)));
    }
    out.push(Line::blank());
    out.push(Line::of("MOST LEVERAGE", Pen::bold(Ink::Fg2)));
    let more = if f.truncated { "+" } else { "" };
    for (task, display, n) in f.leverage.iter().take(4) {
        out.push(Line {
            spans: vec![(
                format!(" {:<11}unblocks {n}{more}", task.id.to_string()),
                Pen::new(status_ink(*display)),
            )],
            task: Some(task.id.clone()),
        });
    }
    if f.leverage.is_empty() {
        out.push(Line::of(
            format!(" {}", nothing(f.known, "nothing blocks open work")),
            Pen::new(Ink::Fg3),
        ));
    }
    for band in &f.bands {
        out.push(Line::blank());
        let name = band.epic.map_or_else(
            || format!("{} · {}", band.project, no_epic(f.known)),
            |e| format!("{} {}", e.id, e.title.as_str()),
        );
        let closed = band
            .closed
            .map_or_else(String::new, |(done, of)| format!(" · {done}/{of} closed"));
        let name = fit(&name, room.saturating_sub(to_u16(width(&closed))));
        out.push(Line {
            spans: vec![(name, Pen::bold(Ink::Fg)), (closed, Pen::new(Ink::Fg3))],
            task: band.epic.map(|e| e.id.clone()),
        });
        for id in &band.tasks {
            if let Some(node) = f.nodes.get(*id) {
                text_node(m, f, node, room, &mut out);
            }
        }
        if band.folded() > 0 {
            let (head, more) = folded_words(band, 0);
            out.push(Line::of(format!(" {head} · {more}"), Pen::new(Ink::Fg3)));
        }
    }
    let elsewhere: usize = f.elsewhere.iter().map(Band::folded).sum();
    if elsewhere > 0 {
        out.push(Line::blank());
        out.push(Line::of(
            format!("+{elsewhere} open in {}", more_bands(f.elsewhere.len())),
            Pen::new(Ink::Fg2),
        ));
    }
    if !f.closed_folded.is_empty() {
        let folded: Vec<String> = f
            .closed_folded
            .iter()
            .map(|(p, n)| format!("{p} {n} ✓"))
            .collect();
        out.extend(
            wrap(&format!("closed, folded: {}", folded.join(" · ")), room)
                .into_iter()
                .map(|l| Line::of(l, Pen::new(Ink::Fg3))),
        );
    }
    out
}

fn draw_text(m: &Model<'_>, c: &mut Canvas, f: &Frontier<'_>, options: &Options) -> u16 {
    let w = c.width();
    let room = w.saturating_sub(2);
    let lines = text_lines(m, f, options, room);
    // Rows 2 to the key row, but for the two that say what is above and below.
    let rows = c.height().saturating_sub(4);
    let most = to_u16(lines.len().saturating_sub(usize::from(rows)));
    let from = usize::from(options.from.min(most));
    let shown = lines.iter().skip(from).take(usize::from(rows));
    for (y, line) in (2..).zip(shown) {
        spans_in(c, 1, y, room, &line.spans);
        if let Some(task) = &line.task {
            c.hot(Rect::new(0, y, w, 1), Target::Task(task.clone()));
        }
    }
    more_marker(c, 1, 1, room, from, true);
    let below = lines.len().saturating_sub(from + usize::from(rows));
    more_marker(c, 1, c.height().saturating_sub(2), room, below, false);
    most
}
