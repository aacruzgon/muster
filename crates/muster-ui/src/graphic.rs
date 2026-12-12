//! The pixel regions of a screen: the few places where position carries meaning
//! (docs/ui/DESIGN.md, section 9). Each one is drawn with `vello_cpu`, and each has a
//! text form for a pane without kitty graphics, or one too narrow for pixels (wireframe
//! 11), so a screen never depends on images to be read.

use vello_cpu::color::{AlphaColor, Srgb};
use vello_cpu::kurbo::{Affine, BezPath, Circle, Point, Rect, RoundedRect, Shape as _, Stroke};
use vello_cpu::{Pixmap, RenderContext, Resources};

use crate::theme::{Ink, Rgb, Theme};

/// What a mark's colour says, beside its shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    /// Within its normal band: gray.
    Calm,
    /// Worth a look.
    Warn,
    /// Broken, or past its limit.
    Alarm,
    /// Waits on the human.
    You,
}

impl Tone {
    /// The ink the tone is drawn in.
    pub const fn ink(self) -> Ink {
        match self {
            Self::Calm => Ink::Fg2,
            Self::Warn => Ink::Warn,
            Self::Alarm => Ink::Alarm,
            Self::You => Ink::You,
        }
    }
}

/// One rung of the evidence ladder: claim, work, PR, CI, audit, merge, close.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rung {
    /// Recorded.
    Done,
    /// What the holder is on now.
    Current,
    /// What waits on the human.
    Paused,
    /// Not reached yet.
    Todo,
    /// Muster doesn't record this rung yet (PR, CI, audit and merge evidence come with
    /// close gates): drawn dashed, never as done or not done.
    Unrecorded,
}

/// Where a sparkline's values sit across it.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Axis {
    /// Evenly, one after another: the values carry no times.
    #[default]
    Samples,
    /// By time, so a silence shows as a gap, and a source that went quiet ends short of
    /// the right edge.
    Time {
        /// Each value's place, oldest first: 0 is the oldest moment shown, 1 is now.
        at: Vec<f64>,
        /// Two values further apart than this aren't joined.
        gap: f64,
        /// How far after its time a value still stands, when no later one joins it.
        hold: f64,
    },
}

/// A pixel region's content. Values are already the screen's: fractions, minutes,
/// numbers on the region's own scale.
#[derive(Debug, Clone, PartialEq)]
pub enum Graphic {
    /// A lease ring: the share of the lease left, 0 to 1.
    Lease {
        /// The share left.
        left: f64,
        /// Its colour.
        tone: Tone,
    },
    /// The evidence ladder.
    Ladder {
        /// The seven rungs.
        rungs: [Rung; 7],
    },
    /// The last `span` minutes of a claim: notes as dots, the claim as a bar.
    Timeline {
        /// How many minutes the line spans, ending now.
        span: f64,
        /// Each note, in minutes ago.
        notes: Vec<f64>,
        /// When the claim began, in minutes ago, if within the span.
        claimed: Option<f64>,
        /// Since when no note has come, in minutes ago, when that is long: a tinted span.
        quiet_from: Option<f64>,
    },
    /// A line over time, oldest first, with its normal band and target.
    Spark {
        /// The values, oldest first.
        values: Vec<f64>,
        /// The top of the scale; the values' maximum when absent.
        top: Option<f64>,
        /// The normal band, low to high, drawn as a gray span.
        band: Option<(f64, f64)>,
        /// A target or limit, drawn dashed; above it, up to the top of the scale, is
        /// tinted as over.
        target: Option<f64>,
        /// The limit in words (`50 ms`), at the right end of its dashed line, where
        /// the chart is wide enough for it.
        label: Option<String>,
        /// Its colour.
        tone: Tone,
        /// Where each value sits across the chart.
        axis: Axis,
    },
    /// A bullet graph (Few): a measure as a bar, a limit as a tick, on a gray range.
    Bullet {
        /// The measure.
        value: f64,
        /// The end of the scale.
        max: f64,
        /// The limit, as a tick.
        marker: Option<f64>,
        /// Its colour.
        tone: Tone,
    },
    /// A board's bar: counts by display status, each in its ink, left to right.
    Stack {
        /// The parts.
        parts: Vec<(u32, Ink)>,
    },
}

/// The pixel size of one terminal cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellSize {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
}

impl CellSize {
    /// A Retina pane's default cell, the wireframes' grid: 14 × 28 px.
    pub const RETINA: Self = Self {
        width: 14,
        height: 28,
    };

    /// How much bigger than the 28-px cell the wireframes were drawn on this cell is:
    /// line widths and dots scale with it.
    pub fn scale(self) -> f64 {
        f64::from(self.height) / 28.0
    }
}

fn color(rgb: Rgb) -> AlphaColor<Srgb> {
    AlphaColor::from_rgba8(rgb.0, rgb.1, rgb.2, 255)
}

/// Draws `graphic` into `ctx` inside `area` (pixels), in `theme`'s colours; `resources`
/// is for the few words a graphic carries.
pub fn draw(
    ctx: &mut RenderContext,
    resources: &mut Resources,
    theme: Theme,
    graphic: &Graphic,
    area: Rect,
    cell: CellSize,
) {
    let s = cell.scale();
    ctx.set_transform(Affine::IDENTITY);
    match graphic {
        Graphic::Lease { left, tone } => lease(ctx, theme, area, *left, *tone, s),
        Graphic::Ladder { rungs } => ladder(ctx, theme, area, *rungs, cell),
        Graphic::Timeline {
            span,
            notes,
            claimed,
            quiet_from,
        } => timeline(ctx, theme, area, *span, notes, *claimed, *quiet_from, s),
        Graphic::Spark {
            values,
            top,
            band,
            target,
            label,
            tone,
            axis,
        } => {
            let plot = plot_area(area, label.as_deref(), cell);
            spark(
                ctx, theme, plot, values, axis, *top, *band, *target, *tone, s,
            );
            if let (Some(t), Some(label)) = (*target, label.as_deref())
                && plot.x1 < area.x1
            {
                let y = y_on(plot, scale_top(values, *top), t, s);
                limit_label(ctx, resources, theme, area, plot, y, label, cell);
            }
        }
        Graphic::Bullet {
            value,
            max,
            marker,
            tone,
        } => bullet(ctx, theme, area, *value, *max, *marker, *tone, s),
        Graphic::Stack { parts } => stack(ctx, theme, area, parts, s),
    }
}

/// Renders `graphic` alone on `bg`, `width` × `height` pixels: RGBA, opaque, so the
/// premultiplied pixels are the straight ones kitty's `f=32` expects.
pub fn render(
    theme: Theme,
    graphic: &Graphic,
    bg: Rgb,
    width: u16,
    height: u16,
    cell: CellSize,
) -> Vec<u8> {
    let mut ctx = RenderContext::new(width, height);
    let area = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
    ctx.set_paint(color(bg));
    ctx.fill_rect(&area);
    let mut resources = Resources::new();
    draw(&mut ctx, &mut resources, theme, graphic, area, cell);
    ctx.flush();
    let mut pixmap = Pixmap::new(width, height);
    ctx.render(&mut pixmap, &mut resources);
    pixmap.data_as_u8_slice().to_vec()
}

fn lease(ctx: &mut RenderContext, theme: Theme, area: Rect, left: f64, tone: Tone, scale: f64) {
    let radius = (area.height().min(area.width()) / 2.0 - 3.0 * scale).max(2.0);
    let centre = area.center();
    let width = 3.5 * scale;
    ctx.set_stroke(Stroke::new(width));
    ctx.set_paint(color(theme.rgb(Ink::Line)));
    ctx.stroke_path(&Circle::new(centre, radius).to_path(0.1));
    let left = left.clamp(0.0, 1.0);
    if left > 0.0 {
        let mut arc = BezPath::new();
        let steps = 48;
        for i in 0..=steps {
            let turn = left * f64::from(i) / f64::from(steps);
            // Clockwise from the top.
            let angle = -std::f64::consts::FRAC_PI_2 + turn * std::f64::consts::TAU;
            let p = Point::new(
                centre.x + radius * angle.cos(),
                centre.y + radius * angle.sin(),
            );
            if i == 0 {
                arc.move_to(p);
            } else {
                arc.line_to(p);
            }
        }
        ctx.set_paint(color(theme.rgb(tone.ink())));
        ctx.stroke_path(&arc);
    }
}

fn ladder(ctx: &mut RenderContext, theme: Theme, area: Rect, rungs: [Rung; 7], cell: CellSize) {
    let s = cell.scale();
    let pitch = area.width() / 7.0;
    let gap = 5.0 * s;
    let h = 12.0 * s;
    let y = area.center().y - h / 2.0;
    for (i, rung) in rungs.iter().enumerate() {
        let x = area.x0 + pitch * f64::from(u8::try_from(i).unwrap_or(0));
        let pill = RoundedRect::new(x, y, x + pitch - gap, y + h, 3.0 * s);
        let edge = Stroke::new(2.0 * s);
        match rung {
            Rung::Done => fill(ctx, theme, Ink::Fg2, &pill),
            Rung::Todo => fill(ctx, theme, Ink::Panel2, &pill),
            Rung::Current => {
                fill(ctx, theme, Ink::Pane, &pill);
                outline(ctx, theme, Ink::Fg, &pill, edge);
            }
            Rung::Paused => {
                fill(ctx, theme, Ink::YouBg, &pill);
                outline(ctx, theme, Ink::You, &pill, edge);
            }
            Rung::Unrecorded => {
                let dashed = Stroke::new(1.2 * s).with_dashes(0.0, [3.0 * s, 3.0 * s]);
                outline(ctx, theme, Ink::Line, &pill, dashed);
            }
        }
    }
}

fn fill(ctx: &mut RenderContext, theme: Theme, ink: Ink, shape: &RoundedRect) {
    ctx.set_paint(color(theme.rgb(ink)));
    ctx.fill_path(&shape.to_path(0.1));
}

fn outline(ctx: &mut RenderContext, theme: Theme, ink: Ink, shape: &RoundedRect, stroke: Stroke) {
    ctx.set_paint(color(theme.rgb(ink)));
    ctx.set_stroke(stroke);
    ctx.stroke_path(&shape.to_path(0.1));
}

fn line(ctx: &mut RenderContext, theme: Theme, ink: Ink, from: Point, to: Point, stroke: Stroke) {
    let mut path = BezPath::new();
    path.move_to(from);
    path.line_to(to);
    ctx.set_paint(color(theme.rgb(ink)));
    ctx.set_stroke(stroke);
    ctx.stroke_path(&path);
}

#[expect(
    clippy::too_many_arguments,
    reason = "a timeline's fields, drawn in one place"
)]
fn timeline(
    ctx: &mut RenderContext,
    theme: Theme,
    area: Rect,
    span: f64,
    notes: &[f64],
    claimed: Option<f64>,
    quiet_from: Option<f64>,
    scale: f64,
) {
    let mid = area.center().y;
    let x_of = |ago: f64| area.x1 - area.width() * (ago / span).clamp(0.0, 1.0);
    if let Some(q) = quiet_from {
        let x = x_of(q);
        ctx.set_paint(color(theme.rgb(Ink::WarnBg)));
        ctx.fill_rect(&Rect::new(
            x,
            area.y0 + 4.0 * scale,
            area.x1,
            area.y1 - 4.0 * scale,
        ));
    }
    let start = claimed.map_or(area.x0, x_of);
    line(
        ctx,
        theme,
        Ink::Line,
        Point::new(area.x0, mid),
        Point::new(area.x1, mid),
        Stroke::new(1.2 * scale),
    );
    if claimed.is_some() {
        // The claim, from its start to now: the held part of the line.
        line(
            ctx,
            theme,
            Ink::Line2,
            Point::new(start, mid),
            Point::new(area.x1, mid),
            Stroke::new(2.4 * scale),
        );
        line(
            ctx,
            theme,
            Ink::Fg3,
            Point::new(start, mid - 5.0 * scale),
            Point::new(start, mid + 5.0 * scale),
            Stroke::new(1.5 * scale),
        );
    }
    ctx.set_paint(color(theme.rgb(Ink::Fg)));
    for ago in notes.iter().filter(|a| **a <= span) {
        ctx.fill_path(&Circle::new(Point::new(x_of(*ago), mid), 4.5 * scale).to_path(0.1));
    }
    line(
        ctx,
        theme,
        Ink::Fg2,
        Point::new(area.x1 - 0.75 * scale, area.y0 + 4.0 * scale),
        Point::new(area.x1 - 0.75 * scale, area.y1 - 4.0 * scale),
        Stroke::new(1.5 * scale),
    );
}

/// The room above and below a sparkline's scale, so its dot isn't cut.
const SPARK_PAD: f64 = 3.0;

/// The top of a sparkline's scale.
fn scale_top(values: &[f64], top: Option<f64>) -> f64 {
    top.or_else(|| values.iter().copied().reduce(f64::max))
        .filter(|m| *m > 0.0)
        .unwrap_or(1.0)
}

/// Where `v` falls, in pixels, on a sparkline in `area` whose scale ends at `max`.
fn y_on(area: Rect, max: f64, v: f64, scale: f64) -> f64 {
    let pad = SPARK_PAD * scale;
    let (low, high) = (area.y1 - pad, area.y0 + pad);
    low - (low - high) * (v / max).clamp(0.0, 1.0)
}

/// The narrowest column for a limit's label, in cells: `100 ms`, so that charts one
/// above another end their plots on one line.
const LABEL_CELLS: usize = 6;

/// The part of a sparkline's `area` that its plot takes: all of it, less a column at
/// the right for the limit's `label` and a cell before it, so the label can't run into
/// the line or its latest dot. A chart that would lose over half its width to them
/// keeps its plot and goes without the label.
fn plot_area(area: Rect, label: Option<&str>, cell: CellSize) -> Rect {
    let Some(label) = label else {
        return area;
    };
    let cells = crate::canvas::width(label).max(LABEL_CELLS) + 1;
    let cells = u32::try_from(cells).unwrap_or(u32::MAX);
    let gutter = f64::from(cells) * f64::from(cell.width);
    if gutter * 2.0 > area.width() {
        area
    } else {
        Rect::new(area.x0, area.y0, area.x1 - gutter, area.y1)
    }
}

/// The limit's label, half a cell after the plot's right end and level with its dashed
/// line at `y`, kept inside `area`.
#[expect(
    clippy::too_many_arguments,
    reason = "a label's place and words, drawn in one place"
)]
fn limit_label(
    ctx: &mut RenderContext,
    resources: &mut Resources,
    theme: Theme,
    area: Rect,
    plot: Rect,
    y: f64,
    label: &str,
    cell: CellSize,
) {
    let x = plot.x1 + f64::from(cell.width) / 2.0;
    let h = f64::from(cell.height);
    let top = (y - h / 2.0).min(area.y1 - h).max(area.y0);
    ctx.set_paint(color(theme.rgb(Ink::Fg3)));
    crate::raster::words(ctx, resources, label, Point::new(x, top), cell);
}

#[expect(
    clippy::too_many_arguments,
    reason = "a sparkline's fields, drawn in one place"
)]
fn spark(
    ctx: &mut RenderContext,
    theme: Theme,
    area: Rect,
    values: &[f64],
    axis: &Axis,
    top: Option<f64>,
    band: Option<(f64, f64)>,
    target: Option<f64>,
    tone: Tone,
    s: f64,
) {
    let pad = SPARK_PAD * s;
    let inner = Rect::new(area.x0, area.y0 + pad, area.x1 - pad, area.y1 - pad);
    let max = scale_top(values, top);
    let y_of = |v: f64| y_on(area, max, v, s);
    if let Some(t) = target {
        // Over the limit is part of the chart too, not the pane above it.
        ctx.set_paint(color(theme.rgb(Ink::WarnBg)));
        ctx.fill_rect(&Rect::new(inner.x0, inner.y0, inner.x1, y_of(t)));
    }
    if let Some((lo, hi)) = band {
        ctx.set_paint(color(theme.rgb(Ink::Panel2)));
        ctx.fill_rect(&Rect::new(inner.x0, y_of(hi), inner.x1, y_of(lo)));
    }
    if let Some(t) = target {
        let y = y_of(t);
        line(
            ctx,
            theme,
            Ink::Line2,
            Point::new(inner.x0, y),
            Point::new(inner.x1, y),
            Stroke::new(1.2 * s).with_dashes(0.0, [4.0 * s, 4.0 * s]),
        );
    }
    let n = values.len();
    if n == 0 {
        return;
    }
    let x_of = |i: usize| match axis {
        Axis::Samples if n == 1 => inner.x1,
        Axis::Samples => inner.x0 + inner.width() * index_share(i, n - 1),
        Axis::Time { at, .. } => inner.x0 + inner.width() * at[i].clamp(0.0, 1.0),
    };
    // Whether the value at `i` follows on from the one before it: not across a gap.
    let joined = |i: usize| match axis {
        Axis::Samples => i > 0,
        Axis::Time { at, gap, .. } => i > 0 && at[i] - at[i - 1] <= *gap,
    };
    let mut path = BezPath::new();
    for (i, v) in values.iter().enumerate() {
        let p = Point::new(x_of(i), y_of(*v));
        if joined(i) {
            path.line_to(p);
        } else {
            path.move_to(p);
        }
    }
    ctx.set_paint(color(theme.rgb(tone.ink())));
    if n > 1 {
        ctx.set_stroke(Stroke::new(1.6 * s));
        ctx.stroke_path(&path);
    }
    // A value joined to neither neighbour draws no line: a dot shows it.
    for (i, v) in values.iter().enumerate().take(n - 1) {
        if !joined(i) && !joined(i + 1) {
            let lone = Point::new(x_of(i), y_of(*v));
            ctx.fill_path(&Circle::new(lone, 1.6 * s).to_path(0.1));
        }
    }
    let last = Point::new(x_of(n - 1), y_of(values[n - 1]));
    ctx.fill_path(&Circle::new(last, 3.0 * s).to_path(0.1));
}

/// The values a text sparkline of `cells` cells shows for points placed by time: in each
/// cell the largest of those in it, the one before it while that still stands, and nothing
/// across a gap.
fn by_time(values: &[f64], at: &[f64], gap: f64, hold: f64, cells: usize) -> Vec<Option<f64>> {
    let of = u32::try_from(cells).map_or(f64::from(u32::MAX), f64::from);
    let points: Vec<(f64, f64)> = at.iter().copied().zip(values.iter().copied()).collect();
    let mut next = 0;
    let mut before: Option<(f64, f64)> = None;
    (0..cells)
        .map(|i| {
            let i = u32::try_from(i).map_or(f64::from(u32::MAX), f64::from);
            // The last cell takes everything left, now included.
            let end = (i + 1.0) / of;
            let mut most: Option<f64> = None;
            while let Some(&(x, v)) = points.get(next)
                && (x < end || end >= 1.0)
            {
                most = Some(most.map_or(v, |m| m.max(v)));
                before = Some((x, v));
                next += 1;
            }
            most.or_else(|| {
                let (x, v) = before?;
                let joined = points.get(next).is_some_and(|&(n, _)| n - x <= gap);
                (joined || i / of - x <= hold).then_some(v)
            })
        })
        .collect()
}

/// `i` of `of` as a share from 0 to 1.
fn index_share(i: usize, of: usize) -> f64 {
    let i = u32::try_from(i).map_or(f64::from(u32::MAX), f64::from);
    let of = u32::try_from(of).map_or(f64::from(u32::MAX), f64::from);
    if of == 0.0 { 1.0 } else { i / of }
}

#[expect(
    clippy::too_many_arguments,
    reason = "a bullet graph's fields, drawn in one place"
)]
fn bullet(
    ctx: &mut RenderContext,
    theme: Theme,
    area: Rect,
    value: f64,
    max: f64,
    marker: Option<f64>,
    tone: Tone,
    s: f64,
) {
    let max = if max > 0.0 { max } else { 1.0 };
    let h = (area.height() * 0.55).min(14.0 * s);
    let y0 = area.center().y - h / 2.0;
    let x_of = |v: f64| area.x0 + area.width() * (v / max).clamp(0.0, 1.0);
    ctx.set_paint(color(theme.rgb(Ink::Panel2)));
    ctx.fill_rect(&Rect::new(area.x0, y0, area.x1, y0 + h));
    let bar = h * 0.45;
    let ink = if tone == Tone::Calm {
        Ink::Fg2
    } else {
        tone.ink()
    };
    ctx.set_paint(color(theme.rgb(ink)));
    ctx.fill_rect(&Rect::new(
        area.x0,
        y0 + f64::midpoint(h, -bar),
        x_of(value),
        y0 + f64::midpoint(h, bar),
    ));
    if let Some(m) = marker {
        let x = x_of(m);
        line(
            ctx,
            theme,
            Ink::Fg,
            Point::new(x, y0 - 2.0 * s),
            Point::new(x, y0 + h + 2.0 * s),
            Stroke::new(2.0 * s),
        );
    }
}

fn stack(ctx: &mut RenderContext, theme: Theme, area: Rect, parts: &[(u32, Ink)], s: f64) {
    let total: u32 = parts.iter().map(|(n, _)| *n).sum();
    let h = (area.height() * 0.45).min(12.0 * s);
    let y0 = area.center().y - h / 2.0;
    ctx.set_paint(color(theme.rgb(Ink::Panel2)));
    ctx.fill_rect(&Rect::new(area.x0, y0, area.x1, y0 + h));
    if total == 0 {
        return;
    }
    let mut x = area.x0;
    for (n, ink) in parts {
        let w = area.width() * f64::from(*n) / f64::from(total);
        ctx.set_paint(color(theme.rgb(*ink)));
        ctx.fill_rect(&Rect::new(x, y0, x + w, y0 + h));
        x += w;
    }
}

impl Graphic {
    /// The graphic as `width` cells of text, each a character and its ink: the form a
    /// pane without pixels shows (wireframe 11).
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per graphic, each its own short text form"
    )]
    pub fn text_form(&self, width: u16) -> Vec<(char, Ink)> {
        let w = usize::from(width);
        match self {
            Self::Lease { left, tone } => {
                let full = share_of(*left, w);
                (0..w)
                    .map(|i| {
                        if i < full {
                            ('■', tone.ink())
                        } else {
                            ('□', Ink::Line2)
                        }
                    })
                    .collect()
            }
            Self::Ladder { rungs } => rungs
                .iter()
                .take(w)
                .map(|r| match r {
                    Rung::Done => ('■', Ink::Fg2),
                    Rung::Current => ('□', Ink::Fg),
                    Rung::Paused => ('◇', Ink::You),
                    Rung::Todo => ('□', Ink::Line2),
                    Rung::Unrecorded => ('·', Ink::Line2),
                })
                .collect(),
            Self::Timeline {
                span,
                notes,
                claimed,
                quiet_from,
            } => {
                let cell_of = |ago: f64| {
                    let from_end = share_of(ago / span, w.saturating_sub(1));
                    w.saturating_sub(1).saturating_sub(from_end)
                };
                let mut out = vec![('·', Ink::Line2); w];
                if let Some(q) = quiet_from {
                    for c in out.iter_mut().skip(cell_of(*q)) {
                        *c = ('·', Ink::Warn);
                    }
                }
                if let Some(c) = claimed.filter(|c| *c <= *span) {
                    out[cell_of(c)] = ('|', Ink::Fg3);
                }
                for ago in notes.iter().filter(|a| **a <= *span) {
                    out[cell_of(*ago)] = ('•', Ink::Fg);
                }
                out
            }
            Self::Spark {
                values,
                top,
                label,
                tone,
                axis,
                ..
            } => {
                const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
                let max = scale_top(values, *top);
                // No dashed line in text: the limit is said after the bars, where
                // they keep at least half the width.
                let said = label
                    .as_ref()
                    .map(|l| format!(" ≤ {l}"))
                    .filter(|l| crate::canvas::width(l) * 2 <= w)
                    .unwrap_or_default();
                let bars = w - crate::canvas::width(&said);
                let bar = |v: f64| (BARS[share_of(v / max, 7)], tone.ink());
                let mut out: Vec<(char, Ink)> = match axis {
                    Axis::Samples => {
                        let shown = values.iter().skip(values.len().saturating_sub(bars));
                        let mut out = vec![(' ', Ink::Fg3); bars.saturating_sub(values.len())];
                        out.extend(shown.map(|v| bar(*v)));
                        out
                    }
                    Axis::Time { at, gap, hold } => by_time(values, at, *gap, *hold, bars)
                        .into_iter()
                        .map(|v| v.map_or((' ', Ink::Fg3), bar))
                        .collect(),
                };
                out.extend(said.chars().map(|ch| (ch, Ink::Fg3)));
                out
            }
            Self::Bullet {
                value,
                max,
                marker,
                tone,
            } => {
                let max = if *max > 0.0 { *max } else { 1.0 };
                let filled = share_of(value / max, w);
                let tick = marker.map(|m| share_of(m / max, w.saturating_sub(1)));
                (0..w)
                    .map(|i| {
                        if Some(i) == tick {
                            ('│', Ink::Fg)
                        } else if i < filled {
                            ('━', tone.ink())
                        } else {
                            ('─', Ink::Line2)
                        }
                    })
                    .collect()
            }
            Self::Stack { parts } => {
                let total: u32 = parts.iter().map(|(n, _)| *n).sum();
                let mut out = Vec::with_capacity(w);
                let mut done = 0_u32;
                for (n, ink) in parts {
                    done += n;
                    let upto = if total == 0 {
                        0
                    } else {
                        share_of(f64::from(done) / f64::from(total), w)
                    };
                    while out.len() < upto {
                        out.push(('━', *ink));
                    }
                }
                out.resize(w, ('─', Ink::Line));
                out
            }
        }
    }
}

/// `share` (0 to 1) of `n`, rounded to the nearest whole, within 0 and `n`.
fn share_of(share: f64, n: usize) -> usize {
    let n32 = u32::try_from(n).unwrap_or(u32::MAX);
    let v = (share.clamp(0.0, 1.0) * f64::from(n32)).round();
    // `v` is within 0 and `n`, a u32, so the conversion is exact.
    let whole = (0..=n32).find(|k| f64::from(*k) >= v).unwrap_or(n32);
    usize::try_from(whole).unwrap_or(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Rgb;

    #[test]
    fn a_lease_with_half_left_fills_half_its_text_bar() {
        let g = Graphic::Lease {
            left: 0.5,
            tone: Tone::Calm,
        };
        let text: String = g.text_form(4).iter().map(|(c, _)| *c).collect();
        assert_eq!(text, "■■□□");
    }

    #[test]
    fn a_stack_spans_its_whole_width_in_proportion() {
        let g = Graphic::Stack {
            parts: vec![(3, Ink::Fg3), (1, Ink::You)],
        };
        let text = g.text_form(8);
        assert_eq!(text.len(), 8);
        assert_eq!(text.iter().filter(|(_, i)| *i == Ink::You).count(), 2);
    }

    /// A vital whose latest value is over its limit of 50 ms.
    fn over_limit() -> Graphic {
        Graphic::Spark {
            values: vec![20.0, 30.0, 90.0],
            top: Some(90.0),
            band: Some((0.0, 50.0)),
            target: Some(50.0),
            label: Some("50 ms".to_owned()),
            tone: Tone::Warn,
            axis: Axis::Samples,
        }
    }

    /// Values at 0, 0.1 and 0.9 of the time shown, joined up to 0.15 apart.
    fn gapped() -> Graphic {
        Graphic::Spark {
            values: vec![40.0, 40.0, 40.0],
            top: Some(80.0),
            band: None,
            target: None,
            label: None,
            tone: Tone::Warn,
            axis: Axis::Time {
                at: vec![0.0, 0.1, 0.9],
                gap: 0.15,
                hold: 0.04,
            },
        }
    }

    #[test]
    fn a_sparkline_by_time_leaves_a_silence_blank() {
        let theme = Theme::new(crate::theme::Mode::Light);
        let (w, h) = (200_u16, 56_u16);
        let pane = theme.rgb(Ink::Pane);
        let px = render(theme, &gapped(), pane, w, h, CellSize::RETINA);
        let inked = |x: u16| {
            (0..h).any(|y| {
                let i = (usize::from(y) * usize::from(w) + usize::from(x)) * 4;
                Rgb(px[i], px[i + 1], px[i + 2]) != pane
            })
        };
        assert!(inked(10), "the two values a tenth apart are joined");
        assert!((40..160).all(|x| !inked(x)), "nothing across the silence");
        assert!(inked(175), "the lone value is a dot at its time");
        assert!((190..w).all(|x| !inked(x)), "and it ends short of now");

        let text: String = gapped().text_form(20).iter().map(|(c, _)| *c).collect();
        assert_eq!(text, "▅▅▅               ▅ ");
    }

    #[test]
    fn a_text_sparkline_says_its_limit_where_it_has_room() {
        let text = |w| -> String { over_limit().text_form(w).iter().map(|(c, _)| *c).collect() };
        assert_eq!(text(16), "     ▃▃█ ≤ 50 ms");
        assert_eq!(text(8), "     ▃▃█", "the bars keep a narrow chart");
    }

    #[test]
    fn a_sparkline_tints_over_its_limit_and_labels_it_clear_of_the_dot() {
        let theme = Theme::new(crate::theme::Mode::Light);
        let (w, h) = (280_u16, 56_u16);
        let px = render(
            theme,
            &over_limit(),
            theme.rgb(Ink::Pane),
            w,
            h,
            CellSize::RETINA,
        );
        let at = |x: u16, y: u16| {
            let i = (usize::from(y) * usize::from(w) + usize::from(x)) * 4;
            Rgb(px[i], px[i + 1], px[i + 2])
        };
        // The label's column and the cell before it, 7 cells of 14 px, are outside the
        // plot: tinted over the limit and gray under it, up to there.
        let plot = w - 7 * 14;
        assert_eq!(at(10, 6), theme.rgb(Ink::WarnBg));
        assert_eq!(at(10, 50), theme.rgb(Ink::Panel2));
        assert_eq!(at(plot - 8, 6), theme.rgb(Ink::WarnBg));
        for y in 0..h {
            for x in plot..w {
                let c = at(x, y);
                assert!(
                    c != theme.rgb(Ink::Warn) && c != theme.rgb(Ink::WarnBg),
                    "({x}, {y}) has the plot's colour in the label's column"
                );
            }
        }
        let pane = theme.rgb(Ink::Pane);
        assert!(
            (plot..w).any(|x| (0..h).any(|y| at(x, y) != pane)),
            "no label"
        );
    }

    /// The label is drawn level with the dashes, in its column only: the plot is the
    /// same pixels as the chart without a label drawn in the plot's width.
    #[test]
    fn a_limit_label_sits_level_with_its_dashes_and_off_the_plot() {
        let theme = Theme::new(crate::theme::Mode::Dark);
        let (w, h) = (280_u16, 56_u16);
        let cell = CellSize::RETINA;
        let plot = w - 7 * cell.width;
        let pane = theme.rgb(Ink::Pane);
        let labelled = render(theme, &over_limit(), pane, w, h, cell);
        let mut bare = over_limit();
        if let Graphic::Spark { label, .. } = &mut bare {
            *label = None;
        }
        let bare = render(theme, &bare, pane, plot, h, cell);
        let at = |px: &[u8], width: u16, x: u16, y: u16| {
            let i = (usize::from(y) * usize::from(width) + usize::from(x)) * 4;
            Rgb(px[i], px[i + 1], px[i + 2])
        };
        for y in 0..h {
            for x in 0..plot {
                assert_eq!(
                    at(&labelled, w, x, y),
                    at(&bare, plot, x, y),
                    "({x}, {y}) of the plot differs with the label"
                );
            }
        }
        // The dashes of 50 on a scale to 90, 3 px in from each edge, and the label one
        // cell tall around them.
        let dash = f64::from(h) - 3.0 - (f64::from(h) - 6.0) * 50.0 / 90.0;
        let top = (dash - f64::from(cell.height) / 2.0).round();
        for y in 0..h {
            for x in plot..w {
                if at(&labelled, w, x, y) != pane {
                    let y = f64::from(y);
                    assert!(
                        y >= top && y < top + f64::from(cell.height),
                        "({x}, {y}) of the label is off its row around the dashes at {dash}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_rendered_graphic_is_opaque_and_has_its_size() {
        let theme = Theme::new(crate::theme::Mode::Light);
        let g = Graphic::Lease {
            left: 0.3,
            tone: Tone::Warn,
        };
        let px = render(theme, &g, theme.rgb(Ink::Pane), 28, 28, CellSize::RETINA);
        assert_eq!(px.len(), 28 * 28 * 4);
        assert!(px.chunks(4).all(|p| p[3] == 255));
        // Some of the ring is in the warn colour.
        let warn = theme.rgb(Ink::Warn);
        assert!(
            px.chunks(4)
                .any(|p| (p[0], p[1], p[2]) == (warn.0, warn.1, warn.2))
        );
    }
}
