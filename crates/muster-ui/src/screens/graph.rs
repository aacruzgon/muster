//! The dependency graph, wireframe 04: the frontier in epic bands, `blocks` edges running
//! left to right in layers, a panel with the critical path, what unblocks the most, and
//! the whole graph as a minimap; below 150 columns `p` shows the panel, and the
//! graph gives it the room. Words are terminal cells; only the edges, the lease
//! rings and the minimap are pixels. Below [`NARROW_BELOW`] columns, without pixels, or
//! after `t`, the same content as text: the text twin of `@graph`.

use std::collections::{BTreeMap, BTreeSet};

use jiff::SignedDuration;
use muster_core::TaskId;
use ratatui_core::layout::Rect;

use super::{
    NARROW_BELOW, Screen, chip, every_view_keys, more_marker, own_row, section, steps, tab_row,
    team, too_narrow, wrap,
};
use crate::canvas::{Canvas, Pen, Pixels, Target, fit, width};
use crate::frontier::{Band, Frontier, HOPS, Node, RECENTLY_CLOSED, frontier_of};
use crate::graphic::{Dot, Edge, Graphic, Tone};
use crate::keys::{Does, On, may, must, tab};
use crate::model::{Attention, DeferralForm, Display, Model, Strip};
use crate::runs;
use crate::snapshot::Answer;
use crate::theme::Ink;
use crate::words::{counted, span};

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
    /// Whether the panel shows on a pane too narrow to always have it (`p`).
    pub panel: bool,
    /// What is laid out (`g`).
    pub laid_out: LaidOut,
    /// The phase or epic whose work alone is laid out (`f` and `g` on a roadmap); `f` lays out all
    /// of it again.
    pub focus: Option<TaskId>,
}

impl Options {
    /// The view's address as it is (DESIGN.md, section 3).
    pub fn address(&self) -> String {
        let address = Screen::Graph.address();
        match (&self.focus, self.laid_out) {
            (None, _) => address.to_owned(),
            (Some(top), LaidOut::Links) => format!("{address}?focus={top}"),
            (Some(top), LaidOut::Steps) => format!("{address}?by=step&under={top}"),
        }
    }
}

/// What the graph's screen lays out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaidOut {
    /// The tasks by the links between them.
    #[default]
    Links,
    /// The live runs by the step they are at.
    Steps,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            hops: HOPS,
            expand: false,
            critical: true,
            from: 0,
            pointed: None,
            panel: false,
            laid_out: LaidOut::Links,
            focus: None,
        }
    }
}

/// What the panel's legend and the text form say of `g`, since a narrow key row has no room
/// for a key's words.
const BY_STEP: &str = "g  runs by procedure step";

/// From this many columns the panel is on the left of the graph; below, `p` puts it there.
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

/// Whether `p` shows and hides the panel in a pane of `cols` columns: from 150 it is
/// always there, and the text form has none.
pub fn panel_toggles(cols: u16, pixels: Pixels) -> bool {
    pixels == Pixels::Drawn && (NARROW_BELOW..PANEL_AT).contains(&cols)
}

/// Draws the graph in `screen`'s form; returns how far it scrolls.
pub fn draw_with(m: &Model<'_>, c: &mut Canvas, screen: Screen, options: &Options) -> u16 {
    if too_narrow(c) {
        return 0;
    }
    if options.laid_out == LaidOut::Steps {
        return steps::draw(m, c, screen, options);
    }
    let text = screen.is_text() || c.width() < NARROW_BELOW || c.pixels() == Pixels::TextOnly;
    let picture = frontier_of(m, options.hops, options.expand, options.focus.as_ref());
    let most = if text {
        // The narrow forms' one-row header.
        c.panel(Rect::new(0, 0, c.width(), 1), Ink::Panel);
        let at = c.text(1, 0, "muster", Pen::bold(Ink::Fg));
        let at = c.text(at + 1, 0, tab(Screen::Graph).0, Pen::bold(Ink::Fg));
        chip(m, c, at + 2, 0);
        draw_text(m, c, &picture, options)
    } else {
        tab_row(m, c, Screen::Graph);
        team::overview_line(m, c);
        draw_wide(m, c, picture, options)
    };
    let [more, fewer, expand] = [Does::MoreHops, Does::FewerHops, Does::Expand].map(must);
    // Named with and without a run: the view says itself what it is for.
    let by_step = must(Does::ByStep);
    let all_of_it = options.focus.is_some().then(|| must(Does::WholeGraph));
    let address = options.address();
    if text {
        // The text form draws neither the path nor the panel, and what `j` and `k` do is
        // beside how many more rows there are.
        let mut own = vec![more, fewer, expand, by_step];
        own.extend(all_of_it);
        every_view_keys(c, screen, &own, &address);
    } else {
        let mut own = vec![by_step];
        own.extend(all_of_it);
        own.extend([more, fewer, may(Does::Critical)]);
        // Only where the panel isn't always there.
        if panel_toggles(c.width(), c.pixels()) {
            own.push(may(Does::Panel));
        }
        own.extend([expand, may(Does::Down), may(Does::Up)]);
        own_row(c, On::Graph, &own, &address);
    }
    most
}

/// What the graph or the runs are narrowed to, when they are: `app-3 Phase 2: every gateway`.
pub(super) fn focus_words(m: &Model<'_>, options: &Options) -> Option<String> {
    let top = options.focus.as_ref()?;
    let task = m.snapshot.tasks.iter().find(|t| t.id == *top);
    let title = task.map_or("", |t| t.title.as_str());
    Some(format!("under {top} {title}"))
}

/// What is said of the edges when they aren't all there, each thing that is wrong, and
/// its ink. The words of a failure are last, since they can be long.
fn links_words(m: &Model<'_>, f: &Frontier<'_>) -> Option<(String, Ink)> {
    let read = match &m.snapshot.graph {
        None => return Some(("links not read yet".to_owned(), Ink::Fg3)),
        Some(Answer::TooOld) => {
            return Some((
                "links not available · this server is too old to say".to_owned(),
                Ink::Fg3,
            ));
        }
        Some(Answer::Failed(why)) => {
            return Some((format!("▲ links not read: {why}"), Ink::Warn));
        }
        Some(Answer::Answered(read)) => read,
    };
    let mut said = Vec::new();
    // First, since nothing else on the pane says how many.
    if !f.unlisted.is_empty() {
        said.push(format!("{} waiting may be ready", f.unlisted.len()));
    }
    if f.unread > 0 {
        said.push(format!(
            "links of {} of {} not read",
            f.unread,
            counted(f.open, "open task")
        ));
    }
    if f.truncated {
        said.push("a large graph was cut short: counts may be low".to_owned());
    }
    if read.projects.iter().any(|p| p.closed_truncated) {
        said.push("some closed work not read".to_owned());
    }
    if let Some(why) = &read.failure {
        said.push(format!("links as of {}: {why}", m.clock(read.at)));
    }
    (!said.is_empty()).then(|| (format!("▲ {}", said.join(" · ")), Ink::Warn))
}

/// What the frontier is, as much of the ready as the server lists, and how far from it
/// tasks are drawn when that is known.
fn definition(m: &Model<'_>, f: &Frontier<'_>, options: &Options) -> String {
    let ready = if m.snapshot.ready_cut() {
        format!("ready {}", m.first_listed())
    } else {
        "ready".to_owned()
    };
    let hops = if f.known {
        format!(", ±{}", counted(usize::from(options.hops), "hop"))
    } else {
        String::new()
    };
    // Said where there is one, since most boards have none.
    let waits = |n: &Node<'_>| runs::gate(m.snapshot, n.task).is_some();
    let gates = if f.nodes.values().any(waits) {
        ", at a gate"
    } else {
        ""
    };
    format!("claimed, {ready}{gates}, on you{hops}")
}

/// `showing 47 of 512 tasks`, what is missing, and what the frontier is.
fn summary(m: &Model<'_>, f: &Frontier<'_>, options: &Options) -> Vec<(String, Pen)> {
    let mut out = Vec::new();
    if let Some(words) = focus_words(m, options) {
        out.push((format!("{words}   "), Pen::bold(Ink::Fg)));
    }
    out.extend([
        ("showing ".to_owned(), Pen::new(Ink::Fg2)),
        (f.nodes.len().to_string(), Pen::bold(Ink::Fg)),
        (
            format!(" of {}   ", counted(f.total, "task")),
            Pen::new(Ink::Fg2),
        ),
    ]);
    if let Some((words, ink)) = links_words(m, f) {
        out.push((format!("{words}   "), Pen::new(ink)));
    }
    out.push((
        format!("frontier = {}", definition(m, f, options)),
        Pen::new(Ink::Fg3),
    ));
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

/// After a count that may be low.
const fn or_more(f: &Frontier<'_>) -> &'static str {
    if f.partial() { "+" } else { "" }
}

/// How many open tasks a blocker holds up, as a badge says it; none when it is too few
/// to be worth one.
fn badge(f: &Frontier<'_>, node: &Node<'_>) -> Option<String> {
    let least = if node.display == Display::OnYou { 1 } else { 2 };
    (node.unblocks >= least).then(|| format!("unblocks {}{}", node.unblocks, or_more(f)))
}

/// The claim's strip, when the task is claimed.
fn strip<'m>(m: &'m Model<'_>, id: &TaskId) -> Option<&'m Strip> {
    m.strips.iter().find(|s| s.task == *id)
}

/// The mark that joins a task to the one whose run it serves: no `blocks` edge is dashed.
pub(super) const SERVES: &str = "┆";

/// What a deferred task's note says before when it ends, and drops where there's no room.
const UNTIL: &str = "until ";

/// What a task says beside its id: a quiet or ending claim, when a deferral ends, or that it
/// may be ready past the server's list.
fn aside(m: &Model<'_>, f: &Frontier<'_>, node: &Node<'_>) -> Option<(String, Ink)> {
    if f.unlisted.contains(&node.task.id) {
        return Some(("ready?".to_owned(), Ink::Fg3));
    }
    if node.display == Display::Deferred {
        let until = m.deferral_end(node.task.defer_until?, DeferralForm::Day);
        return Some((format!("{UNTIL}{until}"), Ink::Fg3));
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
    /// How many columns there are.
    columns: usize,
    node_w: u16,
    /// Each task's and each passing edge's row.
    rows: BTreeMap<Slot<'a>, usize>,
    /// Each band's first row and height.
    bands: Vec<(usize, usize)>,
    height: usize,
}

/// How many columns of tasks `room` holds.
fn columns_in(room: u16) -> usize {
    usize::from((room + GAP) / (NODE_MIN + GAP)).max(1)
}

/// A slot of a column on its way to a row: where it would be near, its rank, itself, whether an
/// edge only passes there, and the row it wants.
type Placed<'a> = (usize, u8, Slot<'a>, bool, Option<usize>);

/// Column `k` of `band` as `ordered`, but with each task that serves a run right under the one it
/// serves, when that is there too.
fn beside_served<'a>(
    f: &Frontier<'a>,
    band: &Band<'a>,
    k: usize,
    ordered: Vec<Placed<'a>>,
) -> Vec<Placed<'a>> {
    let of = |o: &Placed<'a>| {
        let of = f.nodes.get(o.2.task).and_then(|n| n.serves);
        of.filter(|of| !o.3 && column(f, of) == Some(k) && band.tasks.contains(of))
    };
    let (serving, mut out): (Vec<_>, Vec<_>) = ordered.into_iter().partition(|o| of(o).is_some());
    for served in serving {
        let at = out
            .iter()
            .position(|o| !o.3 && Some(o.2.task) == of(&served));
        let (near, rank, slot, pass, _) = served;
        let at = at.map_or(out.len(), |at| at + 1);
        out.insert(at, (near, rank, slot, pass, None));
    }
    out
}

/// Places each band's columns: a task level with what blocks it where that is free,
/// else under what is above it.
fn layout<'a>(f: &Frontier<'a>, room: u16) -> Layout<'a> {
    let columns = f.nodes.values().map(|n| n.layer + 1).max().unwrap_or(1);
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
        let (Some(ca), Some(cb)) = (column(f, a), column(f, b)) else {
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
        let mut height = stack_lines(band, f.known).len().max(3);
        for k in 0..columns {
            let mut slots: Vec<(Slot<'a>, bool)> = band
                .tasks
                .iter()
                .filter(|t| column(f, t) == Some(k))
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
            let mut ordered: Vec<Placed<'a>> = slots
                .drain(..)
                .map(|(s, pass)| {
                    let wanted = level(&s, true);
                    let near = wanted.or_else(|| level(&s, false)).unwrap_or(usize::MAX);
                    (near, rank(&s), s, pass, wanted)
                })
                .collect();
            ordered.sort();
            let mut next = top;
            for (_, _, slot, pass, wanted) in beside_served(f, band, k, ordered) {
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
        height: top.saturating_sub(1),
    }
}

/// A drawn task's column.
fn column(f: &Frontier<'_>, id: &TaskId) -> Option<usize> {
    f.nodes.get(id).map(|n| n.layer)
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

fn draw_wide(m: &Model<'_>, c: &mut Canvas, picture: Frontier<'_>, options: &Options) -> u16 {
    let cols = c.width();
    let lines = c.height();
    let panel = cols >= PANEL_AT || options.panel;
    let left = if panel { PANEL_W + 3 } else { 1 };
    let graph_x = left + LABEL_W;
    // What the columns have no room for is folded before anything is counted; when only
    // that folds, the stacks take their room from the columns too.
    let room = cols.saturating_sub(graph_x + 1);
    let stacks = |f: &Frontier<'_>| f.bands.iter().any(|b| !stack_lines(b, f.known).is_empty());
    let needed = picture.nodes.values().map(|n| n.layer).max().unwrap_or(0) + 1;
    let stacked = room.saturating_sub(STACK_W);
    let room = if stacks(&picture) || needed > columns_in(room) {
        stacked
    } else {
        room
    };
    let picture = &picture.fit(columns_in(room));
    spans_in(
        c,
        left,
        2,
        cols.saturating_sub(left + 1),
        &summary(m, picture, options),
    );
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
        draw_label(c, picture, band, (left, top, height), window);
        for id in &band.tasks {
            let Some(node) = picture.nodes.get(*id) else {
                continue;
            };
            let column = node.layer;
            if let Some(&row) = lay.rows.get(&Slot { task: id, column }) {
                let area = (col_x(column), row, lay.node_w);
                draw_node(m, c, picture, options, node, area, window);
            }
        }
        let stack = stack_lines(band, picture.known);
        draw_stack(c, &stack, cols.saturating_sub(STACK_W), top, window);
    }

    let foot_y = lines.saturating_sub(3);
    if let Some(words) = elsewhere(picture) {
        c.text_in(
            left,
            foot_y,
            &format!("{words} with nothing on the frontier"),
            cols.saturating_sub(left + 1),
            Pen::new(Ink::Fg2),
        );
    }
    // Where the lines that say how many more rows there are begin.
    let right = cols.saturating_sub(18);
    let closed: usize = picture.closed_folded.values().sum();
    if closed > 0 {
        let words = if !picture.known {
            // Neither the epics nor what `e` would draw is known.
            "◀ closed work is folded"
        } else if options.expand {
            "◀ closed work past the hops or the columns is folded"
        } else {
            "◀ closed work folds into its epic band · e expands"
        };
        c.text_in(
            left,
            foot_y + 1,
            words,
            right.saturating_sub(left + 1),
            Pen::new(Ink::Fg3),
        );
    }
    let below = total.saturating_sub(window.from + usize::from(rows));
    if window.from > 0 {
        more_marker(c, right, 3, 17, window.from, true);
    }
    if below > 0 {
        more_marker(c, right, foot_y + 1, 17, below, false);
    }
    most
}

/// `+18 open in 3 more bands`, with how many of them may be ready; nothing when none is.
fn elsewhere(f: &Frontier<'_>) -> Option<String> {
    let open: usize = f.elsewhere.iter().map(Band::folded).sum();
    let unlisted: usize = f.elsewhere.iter().map(|b| b.unlisted).sum();
    let ready = match unlisted {
        0 => String::new(),
        n => format!(" ({n} ready?)"),
    };
    let bands = f.elsewhere.len();
    let s = if bands == 1 { "" } else { "s" };
    (open > 0).then(|| format!("+{open} open{ready} in {bands} more band{s}"))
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
        let (Some(ca), Some(cb)) = (column(f, a), column(f, b)) else {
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

/// How much of a band's epic is closed; that it wasn't counted when its graph wasn't
/// read, among those that were.
fn closed_words(f: &Frontier<'_>, band: &Band<'_>) -> Option<String> {
    if let Some((done, of)) = band.closed {
        return Some(format!("{done}/{of} closed"));
    }
    let epic = band.epic.filter(|_| f.known)?;
    // An epic that is itself all the band draws has no tasks to count.
    let has_tasks = band.tasks.iter().any(|t| **t != epic.id);
    has_tasks.then(|| "not counted".to_owned())
}

/// A band's name: its epic and how much of it is closed.
fn draw_label(
    c: &mut Canvas,
    f: &Frontier<'_>,
    band: &Band<'_>,
    (x, top, height): (u16, usize, usize),
    window: Window,
) {
    let room = LABEL_W - 1;
    let (name, title) = band.epic.map_or_else(
        || (band.project.to_string(), no_epic(f, band).to_owned()),
        |e| (e.id.to_string(), e.title.as_str().to_owned()),
    );
    for row in top..top + height {
        if let Some(y) = window.at(row) {
            c.panel(Rect::new(x, y, room, 1), Ink::Panel);
        }
    }
    let mut lines = vec![(name, Pen::bold(Ink::Fg2))];
    lines.push((title, Pen::new(Ink::Fg2)));
    if let Some(closed) = closed_words(f, band) {
        lines.push((closed, Pen::new(Ink::Fg3)));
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

/// What a band without an epic is called: that the epic wasn't read, when it wasn't, and in a
/// project with a roadmap that nobody has placed its tasks.
fn no_epic(f: &Frontier<'_>, band: &Band<'_>) -> &'static str {
    match (f.known, f.epics_known && !f.partial()) {
        (false, _) => "epic not read",
        (true, false) => "no epic read",
        (true, true) if f.planned.contains(&band.project) => "unplaced",
        (true, true) => "no epic",
    }
}

/// What is said instead of the critical path or the leverage when there is none: that
/// there is none, or that the edges, or some of them, weren't read.
const fn nothing(f: &Frontier<'_>, none: &'static str) -> &'static str {
    match (f.known, f.partial()) {
        (false, _) => "links not read",
        (true, true) => "none in the links read",
        (true, false) => none,
    }
}

/// What qualifies the longest chain while some links aren't read.
const PARTIAL_PATH: &str = "a longer one may be unread";

/// The row over a task: what it holds up, the run it serves, and what blocks it with no edge.
fn over_node(
    c: &mut Canvas,
    picture: &Frontier<'_>,
    node: &Node<'_>,
    (x, y, across): (u16, u16, u16),
) {
    let mut right = x + across - 1;
    if let Some(text) = badge(picture, node) {
        let chip = if node.display == Display::OnYou {
            Ink::You
        } else {
            Ink::Fg2
        };
        let text = format!(" {text} ");
        right = c.text_right(right, y, &text, Pen::bold(Ink::Pane).on(chip));
    }
    // The run it serves, joined to the task above it by a mark that no edge has.
    let mut left = x;
    if let Some(of) = node.serves {
        let text = format!("{SERVES} serves {of} ");
        left = c.text_in(x, y, &text, right.saturating_sub(x), Pen::new(Ink::Fg2));
    }
    // What blocks it and has no edge into it here; of a closed task, no matter.
    if node.display != Display::Closed
        && let Some(first) = node.undrawn.first()
    {
        let more = match node.undrawn.len() {
            1 => String::new(),
            n => format!(" +{}", n - 1),
        };
        let text = format!("◀ {first}{more}");
        c.text_in(
            left,
            y,
            &text,
            right.saturating_sub(left),
            Pen::new(Ink::Fg2),
        );
    }
}

/// A task's second row: its title, and at the right where its run is, after `below`, when a
/// deferral ends that the row above had no room for.
fn node_title(
    c: &mut Canvas,
    node: &Node<'_>,
    below: Option<(&str, Ink)>,
    (x, y, across): (u16, u16, u16),
    bg: Ink,
) {
    let title_ink = if node.display == Display::Closed {
        Ink::Fg3
    } else {
        Ink::Fg2
    };
    let mut title_room = across - 2;
    // Where its run is, and before it when a deferral ends that has no room above.
    let mut right = x + across - 1;
    if let Some(step) = &node.step {
        let ink = if node.display == Display::OnYou {
            Ink::You
        } else {
            Ink::Fg
        };
        // A deferral's end keeps its place before it, and the name gives way.
        let end = below.map_or(0, |(end, _)| to_u16(width(end)) + 1);
        let badge = step.badge_in(title_room.saturating_sub(end));
        right = c.text_right(right, y, &badge, Pen::bold(ink).on(bg));
        title_room = right.saturating_sub(x + 2);
        right = right.saturating_sub(1);
    }
    if let Some((end, ink)) = below {
        let at = c.text_right(right, y, end, Pen::new(ink).on(bg));
        title_room = at.saturating_sub(x + 2);
    }
    c.text_in(
        x + 1,
        y,
        node.task.title.as_str(),
        title_room,
        Pen::new(title_ink).on(bg),
    );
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
    let beside = aside(m, picture, node);
    let on_path = options.critical && picture.critical.contains(&id);
    let edge = match &beside {
        Some((_, warn @ (Ink::Warn | Ink::Alarm))) => Some(("▌", *warn)),
        _ => on_path.then_some(("┃", Ink::Fg)),
    };
    // Over the node, on the free row; the graph's first row has the pane's blank one
    // above it.
    let above = match row.checked_sub(1) {
        Some(above) => window.at(above),
        None => (window.from == 0).then_some(TOP - 1),
    };
    if let Some(y) = above {
        over_node(c, picture, node, (x, y, across));
    }
    // A deferral's end that the id's row had no room for.
    let mut below = None;
    if let Some(y) = window.at(row) {
        c.panel(Rect::new(x, y, across, 1), bg);
        let head = format!("{} {id}", node.display.glyph());
        let at = c.text_in(x + 1, y, &head, across - 1, Pen::bold(ink).on(bg));
        let ring = strip(m, id).filter(|_| node.display == Display::Claimed);
        let mut right = x + across - 1;
        if let Some(s) = ring {
            let left = s.lease_until.duration_since(m.now);
            let tone = match s.attention {
                Attention::Expired => Tone::Alarm,
                Attention::LeaseEnding | Attention::Quiet => Tone::Warn,
                Attention::None | Attention::Waiting => Tone::Calm,
            };
            right = x + across - 3;
            c.mark(Rect::new(right, y, 2, 1), m.ring(s.lease, left, tone));
            right -= 1;
        }
        if let Some((text, ink)) = &beside {
            // Left of the ring, when it leaves the id clear.
            let clear = |text: &str| right.saturating_sub(to_u16(width(text))) > at;
            let end = text.strip_prefix(UNTIL);
            if let Some(text) = [Some(text.as_str()), end]
                .into_iter()
                .flatten()
                .find(|t| clear(t))
            {
                c.text_right(right, y, text, Pen::new(*ink).on(bg));
            } else {
                // When a deferral ends is never left out: it goes beside the title.
                below = end.map(|end| (end, *ink));
            }
        }
        if let Some((mark, ink)) = edge {
            c.text(x, y, mark, Pen::bold(ink).on(bg));
        }
        c.hot(Rect::new(x, y, across, 1), Target::Task(id.clone()));
    }
    if let Some(y) = window.at(row + 1) {
        c.panel(Rect::new(x, y, across, 1), bg);
        node_title(c, node, below, (x, y, across), bg);
        if let Some((mark, ink)) = edge {
            c.text(x, y, mark, Pen::bold(ink).on(bg));
        }
        c.hot(Rect::new(x, y, across, 1), Target::Task(id.clone()));
    }
}

/// What a band folds, a line each: `+18 waiting`, and of what else; nothing when it folds
/// nothing but closed work past the hops, which the foot and the panel count.
fn stack_lines(band: &Band<'_>, known: bool) -> Vec<String> {
    let n = band.folded();
    if n == 0 {
        return match band.closed_cut {
            0 => Vec::new(),
            cut => vec![format!("+{cut} closed"), "further back".to_owned()],
        };
    }
    let what = if band.waiting == n { "waiting" } else { "open" };
    let mut lines = vec![format!("+{n} {what}")];
    for (n, what) in [
        (band.unlisted, "ready?"),
        (band.deferred, "deferred"),
        (band.blocked, "blocked"),
        (band.closed_cut, "closed"),
    ] {
        if n > 0 {
            lines.push(format!("{n} {what}"));
        }
    }
    if !known {
        lines.push("links unread".to_owned());
    } else if lines.len() == 1 {
        lines.push("further off".to_owned());
    }
    lines
}

fn draw_stack(c: &mut Canvas, lines: &[String], x: u16, top: usize, window: Window) {
    let w = STACK_W - 1;
    for (i, text) in lines.iter().enumerate() {
        if let Some(y) = window.at(top + i) {
            let pen = if i == 0 {
                Pen::bold(Ink::Fg2)
            } else {
                Pen::new(Ink::Fg3)
            };
            c.panel(Rect::new(x, y, w, 1), Ink::Panel);
            c.text_in(x + 1, y, text, w - 1, pen.on(Ink::Panel));
        }
    }
}

/// The longest chain as `mus-88 ◑ → mus-94 ◌`, wrapped to `room`, in at most `most` lines:
/// the last then says how many more tasks there are.
fn chain_lines(f: &Frontier<'_>, room: u16, most: usize) -> Vec<String> {
    // Each line, and how many tasks it names.
    let mut lines: Vec<(String, usize)> = Vec::new();
    for (i, id) in f.critical.iter().enumerate() {
        let glyph = f.display.get(id).map_or(' ', |d| d.glyph());
        let on = if i + 1 < f.critical.len() { " →" } else { "" };
        let part = format!("{id} {glyph}{on}");
        match lines.last_mut() {
            Some((line, n)) if width(line) + 1 + width(&part) <= usize::from(room) => {
                line.push(' ');
                line.push_str(&part);
                *n += 1;
            }
            _ => lines.push((part, 1)),
        }
    }
    if lines.len() > most {
        let rest = lines.split_off(most.saturating_sub(1));
        let n: usize = rest.iter().map(|(_, n)| n).sum();
        lines.push((format!("… {n} more"), n));
    }
    lines.into_iter().map(|(line, _)| line).collect()
}

/// What the panel says of the task under the pointer.
fn pointed_lines(
    m: &Model<'_>,
    f: &Frontier<'_>,
    node: &Node<'_>,
    room: u16,
) -> Vec<(String, Ink)> {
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
        || {
            if f.unlisted.contains(id) {
                crate::model::PAST_THE_LIST.to_owned()
            } else {
                node.display.name().to_owned()
            }
        },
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
    if let Some(step) = &node.step {
        let words = format!(
            "{} for {}: {}",
            step.badge(),
            runs::at_for(m, step),
            runs::waits_on(m, node.task)
        );
        out.extend(wrap(&words, room).into_iter().take(2).map(|l| (l, Ink::Fg)));
    }
    if let Some(of) = node.serves {
        out.push((format!("{SERVES} serves {of}'s run"), Ink::Fg2));
    }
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
    let downstream = if f.known {
        format!("{}{} open downstream", node.unblocks, or_more(f))
    } else {
        "links not read".to_owned()
    };
    out.push((downstream, Ink::Fg2));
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
    let hops = if f.known {
        format!("{} from frontier", options.hops)
    } else {
        "links not read".to_owned()
    };
    let closed = if options.expand {
        "within the hops".to_owned()
    } else {
        format!("folded, last {}", span(RECENTLY_CLOSED))
    };
    for (name, value) in [
        ("projects", projects.as_str()),
        ("hops", hops.as_str()),
        ("closed", closed.as_str()),
        ("layout", "layered, left→right"),
    ] {
        col.line(&format!("{name:<9}{value}"), Pen::new(Ink::Fg2));
    }
    col.y += 1;

    col.head("CRITICAL PATH");
    if let Some(end) = f.critical.last() {
        col.line(&format!("to {end}"), Pen::bold(Ink::Fg));
        for line in chain_lines(f, PANEL_W - 1, 4) {
            col.line(&line, Pen::new(Ink::Fg));
        }
        if f.partial() {
            col.line(PARTIAL_PATH, Pen::new(Ink::Warn));
        }
        col.line("est. not available yet", Pen::new(Ink::Fg3));
        col.line("task lengths aren't served", Pen::new(Ink::Fg3));
    } else {
        col.line(nothing(f, "no open chain"), Pen::new(Ink::Fg3));
    }
    col.y += 1;

    col.head("MOST LEVERAGE");
    let more = or_more(f);
    for (task, display, n) in f.leverage.iter().take(4) {
        col.line(
            &format!("{:<11}unblocks {n}{more}", task.id.to_string()),
            Pen::new(status_ink(*display)),
        );
    }
    if f.leverage.is_empty() {
        col.line(nothing(f, "nothing blocks open work"), Pen::new(Ink::Fg3));
    }
    col.y += 1;

    let pointed = options.pointed.as_ref().and_then(|id| f.nodes.get(id));
    if let Some(node) = pointed {
        col.head("UNDER THE POINTER");
        for (line, ink) in pointed_lines(m, f, node, PANEL_W - 1) {
            col.line(&line, Pen::new(ink));
        }
    } else {
        col.head("LEGEND");
        let answers = f
            .nodes
            .values()
            .any(|n| n.display == Display::OnYou && !runs::blocked_on_you(n.task));
        for (display, what) in LEGEND {
            // A run that waits for your answer isn't blocked.
            let what = match display {
                Display::OnYou if answers => "on you",
                _ => what,
            };
            col.line(
                &format!("{} {what}", display.glyph()),
                Pen::new(status_ink(display)),
            );
        }
        col.line("━ critical path   ─ blocks", Pen::new(Ink::Fg2));
        if f.nodes.values().any(|n| n.serves.is_some()) {
            col.line(&format!("{SERVES} serves a run's step"), Pen::new(Ink::Fg2));
        }
        col.line(BY_STEP, Pen::new(Ink::Fg2));
    }
    col.y += 1;

    col.head("FOLDED");
    for (project, n) in f.closed_folded.iter().take(4) {
        col.line(&format!("{project} closed {n} ✓"), Pen::new(Ink::Fg3));
    }
    let deep: usize = f.bands.iter().chain(&f.elsewhere).map(Band::folded).sum();
    let where_to = if f.known { "further off" } else { "not drawn" };
    col.line(&format!("open, {where_to} {deep}"), Pen::new(Ink::Fg3));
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
            let placed = column(f, id).and_then(|k| {
                let row = lay.rows.get(&Slot {
                    task: id,
                    column: k,
                })?;
                Some((ratio(k, lay.columns), ratio(*row, total)))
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
    if let Some(step) = &node.step {
        let step_ink = if node.display == Display::OnYou {
            Ink::You
        } else {
            Ink::Fg
        };
        about.push((step.badge(), step_ink));
    }
    if let Some(of) = node.serves {
        about.push((format!("{SERVES} serves {of}"), Ink::Fg2));
    }
    if let Some(claim) = &node.task.claim {
        about.push((claim.agent.to_string(), Ink::Fg2));
    }
    let beside = aside(m, f, node);
    if !node.blockers.is_empty() && node.display != Display::Closed {
        let ids: Vec<String> = node.blockers.iter().map(ToString::to_string).collect();
        let mut after = format!("after {}", ids.join(", "));
        if node.display == Display::Deferred
            && let Some((words, _)) = &beside
        {
            // The indent, and the dot between.
            after = fit(&after, room.saturating_sub(to_u16(width(words)) + 8));
        }
        about.push((after, Ink::Fg3));
    }
    about.extend(beside);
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
    let mut out = Vec::new();
    if let Some(words) = focus_words(m, options) {
        out.push(Line::of(fit(&words, room), Pen::bold(Ink::Fg)));
    }
    out.push(Line::of(
        format!("showing {} of {}", f.nodes.len(), counted(f.total, "task")),
        Pen::new(Ink::Fg),
    ));
    out.push(Line::of(definition(m, f, options), Pen::new(Ink::Fg3)));
    out.push(Line::of(BY_STEP, Pen::new(Ink::Fg2)));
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
            format!(" {}", nothing(f, "no open chain")),
            Pen::new(Ink::Fg3),
        ));
    } else {
        out.extend(
            chain_lines(f, room.saturating_sub(2), usize::MAX)
                .into_iter()
                .map(|l| Line::of(format!(" {l}"), Pen::new(Ink::Fg))),
        );
        if f.partial() {
            out.push(Line::of(format!(" {PARTIAL_PATH}"), Pen::new(Ink::Warn)));
        }
        out.push(Line::of(" estimate not available yet", Pen::new(Ink::Fg3)));
    }
    out.push(Line::blank());
    out.push(Line::of("MOST LEVERAGE", Pen::bold(Ink::Fg2)));
    let more = or_more(f);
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
            format!(" {}", nothing(f, "nothing blocks open work")),
            Pen::new(Ink::Fg3),
        ));
    }
    for band in &f.bands {
        out.push(Line::blank());
        let name = band.epic.map_or_else(
            || format!("{} · {}", band.project, no_epic(f, band)),
            |e| format!("{} {}", e.id, e.title.as_str()),
        );
        let closed = closed_words(f, band).map_or_else(String::new, |w| format!(" · {w}"));
        let name = fit(&name, room.saturating_sub(to_u16(width(&closed))));
        out.push(Line {
            spans: vec![(name, Pen::bold(Ink::Fg)), (closed, Pen::new(Ink::Fg3))],
            task: band.epic.map(|e| e.id.clone()),
        });
        for id in after_served(&band.tasks, |id| f.nodes.get(id).and_then(|n| n.serves)) {
            if let Some(node) = f.nodes.get(id) {
                text_node(m, f, node, room, &mut out);
            }
        }
        let folded = stack_lines(band, f.known).join(" · ");
        if !folded.is_empty() {
            out.push(Line::of(format!(" {folded}"), Pen::new(Ink::Fg3)));
        }
    }
    if let Some(words) = elsewhere(f) {
        out.push(Line::blank());
        out.push(Line::of(words, Pen::new(Ink::Fg2)));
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

/// `tasks` in their order, but one that serves the run of another of them right after it, which
/// may itself serve another's. It is worked out on every frame, so each task is asked once what
/// it `serves`: a band can hold every task there is.
fn after_served<'a>(
    tasks: &[&'a TaskId],
    mut serves: impl FnMut(&TaskId) -> Option<&'a TaskId>,
) -> Vec<&'a TaskId> {
    let here: BTreeSet<&TaskId> = tasks.iter().copied().collect();
    let mut serving: BTreeMap<Option<&TaskId>, Vec<&'a TaskId>> = BTreeMap::new();
    for id in tasks.iter().rev() {
        let of = serves(id).filter(|of| here.contains(of));
        serving.entry(of).or_default().push(id);
    }
    let mut out = Vec::with_capacity(tasks.len());
    let mut left = serving.remove(&None).unwrap_or_default();
    while let Some(id) = left.pop() {
        out.push(id);
        left.extend(serving.remove(&Some(id)).unwrap_or_default());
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

#[cfg(test)]
mod tests {
    use muster_core::TaskId;

    use super::after_served;

    fn id(n: usize) -> TaskId {
        format!("mus-{}", n + 1).parse().expect("an id")
    }

    /// Each task comes right after the one it serves, at any depth, and one that serves a task
    /// of another band keeps its place.
    #[test]
    fn a_task_is_listed_after_the_one_it_serves() {
        let ids: Vec<TaskId> = (0..7).map(id).collect();
        let tasks: Vec<&TaskId> = ids[..6].iter().collect();
        let serves = [None, Some(4), None, Some(6), Some(2), Some(2)];
        let order = after_served(&tasks, |t| {
            let at = tasks.iter().position(|of| *of == t)?;
            serves[at].map(|of| &ids[of])
        });
        let expected = [0, 2, 4, 1, 5, 3].map(|n| &ids[n]);
        assert_eq!(order, expected);
    }

    /// Every frame of the text form works it out, over a band that can hold every task: what a
    /// task serves is asked once a task, so twice the tasks cost twice as much, not four times.
    #[test]
    fn the_order_asks_of_each_task_once() {
        for many in [500, 1000] {
            let ids: Vec<TaskId> = (0..many).map(id).collect();
            let tasks: Vec<&TaskId> = ids.iter().collect();
            for serving in [false, true] {
                let mut asked = 0;
                let order = after_served(&tasks, |_| {
                    asked += 1;
                    (serving && asked > 1).then(|| &ids[many - 1])
                });
                assert_eq!((order.len(), asked), (many, many));
            }
        }
    }
}
