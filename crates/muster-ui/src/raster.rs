//! The headless form of a frame: its cells drawn as a terminal would draw them, with
//! the bundled font, and its marks drawn by the same code as in a pane, into one PNG.
//! It is what makes the look reviewable without anyone's screen.
//!
//! The font is Hack (MIT and the Bitstream Vera license, `fonts/LICENSE-Hack.txt`),
//! a monospace close to what a terminal shows. Bold is the regular face with its
//! outline stroked, since only the regular face is bundled.

use std::sync::{Arc, LazyLock};

use ratatui_core::style::Modifier;
use skrifa::instance::{LocationRef, Size};
use skrifa::{FontRef, MetadataProvider};
use vello_cpu::color::{AlphaColor, Srgb};
use vello_cpu::kurbo::{Affine, BezPath, Point, Rect, Stroke};
use vello_cpu::peniko::{Blob, FontData};
use vello_cpu::{Glyph, Pixmap, RenderContext, Resources};

use crate::canvas::Frame;
use crate::graphic::{self, CellSize};
use crate::theme::{Ink, Rgb};

/// The bundled font.
const FONT: &[u8] = include_bytes!("../fonts/Hack-Regular.ttf");

static FONT_DATA: LazyLock<FontData> =
    LazyLock::new(|| FontData::new(Blob::new(Arc::new(FONT)), 0));

/// Why a frame couldn't become a PNG.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RasterError {
    /// The image would be wider or taller than 65,535 pixels.
    #[error("a {cols}×{rows} pane of {cell_w}×{cell_h} px cells is too large to draw")]
    TooLarge {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
        /// Cell width.
        cell_w: u16,
        /// Cell height.
        cell_h: u16,
    },
    /// The PNG encoder failed.
    #[error("the PNG encoder failed")]
    Png(#[from] png::EncodingError),
}

/// Where a character's glyph is, and how big the font is for one cell.
#[derive(Debug, Clone, Copy)]
struct Metrics {
    size: f32,
    baseline: f32,
}

fn metrics(cell: CellSize) -> Metrics {
    let font = FontRef::new(FONT).expect("the bundled font parses");
    let upem = f32::from(
        font.metrics(Size::unscaled(), LocationRef::default())
            .units_per_em,
    );
    let advance = font
        .charmap()
        .map('M')
        .and_then(|g| {
            font.glyph_metrics(Size::unscaled(), LocationRef::default())
                .advance_width(g)
        })
        .unwrap_or(upem * 0.6);
    // The size at which one advance is one cell, as the terminal sizes its font.
    let size = f32::from(cell.width) * upem / advance;
    let m = font.metrics(Size::new(size), LocationRef::default());
    let height = m.ascent - m.descent;
    let baseline = ((f32::from(cell.height) - height) / 2.0 + m.ascent).round();
    Metrics { size, baseline }
}

fn color(rgb: Rgb) -> AlphaColor<Srgb> {
    AlphaColor::from_rgba8(rgb.0, rgb.1, rgb.2, 255)
}

/// The glyph of `ch` in the bundled font, if it has one.
pub fn glyph_id(ch: char) -> Option<u32> {
    let font = FontRef::new(FONT).ok()?;
    font.charmap()
        .map(ch)
        .map(skrifa::GlyphId::to_u32)
        .filter(|g| *g != 0)
}

/// The characters the screens use that the bundled font lacks, drawn as paths, as a
/// terminal's fallback font would draw them.
const DRAWN: [char; 2] = ['✓', '✕'];

/// Draws `ch`, one of [`DRAWN`], in the cell `r`; any other character is left blank.
fn drawn(ctx: &mut RenderContext, ch: char, fg: Rgb, r: Rect) {
    let (w, h) = (r.width(), r.height());
    let p = |fx: f64, fy: f64| (r.x0 + w * fx, r.y0 + h * fy);
    if !DRAWN.contains(&ch) {
        return;
    }
    let mut path = BezPath::new();
    match ch {
        '✓' => {
            path.move_to(p(0.18, 0.52));
            path.line_to(p(0.42, 0.68));
            path.line_to(p(0.84, 0.30));
        }
        '✕' => {
            path.move_to(p(0.22, 0.34));
            path.line_to(p(0.78, 0.70));
            path.move_to(p(0.78, 0.34));
            path.line_to(p(0.22, 0.70));
        }
        _ => return,
    }
    ctx.set_paint(color(fg));
    ctx.set_stroke(Stroke::new(w * 0.12));
    ctx.stroke_path(&path);
}

/// Draws the cells' text: one glyph per cell, in runs of one colour, weight and
/// slant, and the underlines and strike-throughs. The bundled font has no italic, so
/// italic is the upright face slanted about the baseline.
fn text(ctx: &mut RenderContext, resources: &mut Resources, frame: &Frame, cell: CellSize) {
    let area = frame.cells.area;
    let cw = f64::from(cell.width);
    let ch = f64::from(cell.height);
    let theme = frame.theme;
    let m = metrics(cell);
    let font = FontRef::new(FONT).expect("the bundled font parses");
    let charmap = font.charmap();
    let fg_default = theme.rgb(Ink::Fg);
    for y in 0..area.height {
        let mut runs: Vec<(Rgb, bool, bool, Vec<Glyph>)> = Vec::new();
        for x in 0..area.width {
            let c = &frame.cells[(x, y)];
            let Some(ch_) = c.symbol().chars().next().filter(|c| !c.is_whitespace()) else {
                continue;
            };
            let fg = Rgb::of(c.fg).unwrap_or(fg_default);
            let bold = c.modifier.contains(Modifier::BOLD);
            let italic = c.modifier.contains(Modifier::ITALIC);
            for (line, below_baseline) in [
                (Modifier::UNDERLINED, 3.0 * cell.scale()),
                (Modifier::CROSSED_OUT, -0.3 * f64::from(m.size)),
            ] {
                if c.modifier.contains(line) {
                    let y0 = f64::from(y) * ch + f64::from(m.baseline) + below_baseline;
                    ctx.set_paint(color(fg));
                    ctx.fill_rect(&Rect::new(
                        f64::from(x) * cw,
                        y0,
                        f64::from(x + 1) * cw,
                        y0 + 1.5 * cell.scale(),
                    ));
                }
            }
            let Some(id) = charmap
                .map(ch_)
                .map(skrifa::GlyphId::to_u32)
                .filter(|g| *g != 0)
            else {
                drawn(
                    ctx,
                    ch_,
                    fg,
                    Rect::new(
                        f64::from(x) * cw,
                        f64::from(y) * ch,
                        f64::from(x + 1) * cw,
                        f64::from(y + 1) * ch,
                    ),
                );
                continue;
            };
            let glyph = Glyph {
                id,
                x: f32::from(x) * f32::from(cell.width),
                y: f32::from(y) * f32::from(cell.height) + m.baseline,
            };
            match runs.last_mut() {
                Some((rf, rb, ri, glyphs)) if *rf == fg && *rb == bold && *ri == italic => {
                    glyphs.push(glyph);
                }
                _ => runs.push((fg, bold, italic, vec![glyph])),
            }
        }
        let baseline = f64::from(y) * ch + f64::from(m.baseline);
        for (fg, bold, italic, glyphs) in runs {
            ctx.set_transform(if italic {
                Affine::translate((0.0, baseline))
                    * Affine::skew(-0.2, 0.0)
                    * Affine::translate((0.0, -baseline))
            } else {
                Affine::IDENTITY
            });
            ctx.set_paint(color(fg));
            // A glyph the font can't draw is skipped, never a reason to fail the frame.
            let _ = ctx
                .glyph_run(resources, &FONT_DATA)
                .font_size(m.size)
                .hint(true)
                .fill_glyphs(glyphs.iter().copied());
            if bold {
                ctx.set_stroke(Stroke::new(f64::from(m.size) * 0.035));
                let _ = ctx
                    .glyph_run(resources, &FONT_DATA)
                    .font_size(m.size)
                    .stroke_glyphs(glyphs.iter().copied());
            }
        }
    }
}

/// Draws `words`, narrow characters only, in the paint `ctx` has, at the cells' size:
/// a graphic's label, one cell tall with its left top corner at `at`.
pub(crate) fn words(
    ctx: &mut RenderContext,
    resources: &mut Resources,
    words: &str,
    at: Point,
    cell: CellSize,
) {
    let font = FontRef::new(FONT).expect("the bundled font parses");
    let charmap = font.charmap();
    let m = metrics(cell);
    // Pixel coordinates within an image fit an f32 exactly.
    #[expect(clippy::cast_possible_truncation, reason = "see above")]
    let (mut x, y) = (at.x as f32, at.y.round() as f32 + m.baseline);
    let mut glyphs = Vec::new();
    for ch in words.chars() {
        if let Some(id) = charmap.map(ch).map(skrifa::GlyphId::to_u32) {
            glyphs.push(Glyph { id, x, y });
        }
        x += f32::from(cell.width);
    }
    // As in `text`, a glyph the font can't draw is skipped, never a failure.
    let _ = ctx
        .glyph_run(resources, &FONT_DATA)
        .font_size(m.size)
        .hint(true)
        .fill_glyphs(glyphs.into_iter());
}

/// Draws `frame` as an RGBA image, `cell` pixels to a cell.
///
/// # Errors
/// [`RasterError::TooLarge`] when the image would pass 65,535 pixels on a side.
///
/// # Panics
/// Never: the bundled font parses, which a test checks.
pub fn paint(frame: &Frame, cell: CellSize) -> Result<Pixmap, RasterError> {
    let area = frame.cells.area;
    let too_large = || RasterError::TooLarge {
        cols: area.width,
        rows: area.height,
        cell_w: cell.width,
        cell_h: cell.height,
    };
    let w = area.width.checked_mul(cell.width).ok_or_else(too_large)?;
    let h = area.height.checked_mul(cell.height).ok_or_else(too_large)?;
    let cw = f64::from(cell.width);
    let ch = f64::from(cell.height);
    let theme = frame.theme;
    let mut ctx = RenderContext::new(w, h);
    let pane = theme.rgb(Ink::Pane);
    ctx.set_paint(color(pane));
    ctx.fill_rect(&Rect::new(0.0, 0.0, f64::from(w), f64::from(h)));

    // Backgrounds, as runs of one colour per row.
    for y in 0..area.height {
        let mut x = 0;
        while x < area.width {
            let bg = Rgb::of(frame.cells[(x, y)].bg).unwrap_or(pane);
            let start = x;
            while x < area.width && Rgb::of(frame.cells[(x, y)].bg).unwrap_or(pane) == bg {
                x += 1;
            }
            if bg != pane {
                ctx.set_paint(color(bg));
                ctx.fill_rect(&Rect::new(
                    f64::from(start) * cw,
                    f64::from(y) * ch,
                    f64::from(x) * cw,
                    f64::from(y + 1) * ch,
                ));
            }
        }
    }

    let mut resources = Resources::new();
    text(&mut ctx, &mut resources, frame, cell);

    // The marks, by the code that draws them in a pane.
    for mark in &frame.marks {
        let r = Rect::new(
            f64::from(mark.area.x) * cw,
            f64::from(mark.area.y) * ch,
            f64::from(mark.area.right()) * cw,
            f64::from(mark.area.bottom()) * ch,
        );
        ctx.set_transform(Affine::IDENTITY);
        ctx.set_paint(color(mark.bg));
        ctx.fill_rect(&r);
        // In a pane each mark is its own image, so what runs past its edge is cut there.
        ctx.push_clip_rect(&r);
        graphic::draw(&mut ctx, &mut resources, theme, &mark.graphic, r, cell);
        ctx.pop_clip();
    }

    ctx.flush();
    let mut pixmap = Pixmap::new(w, h);
    ctx.render(&mut pixmap, &mut resources);
    Ok(pixmap)
}

/// `frame` as a PNG file's bytes: 8-bit RGB, since every pixel is opaque.
///
/// # Errors
/// As [`paint`], or the PNG encoder's failure.
pub fn png(frame: &Frame, cell: CellSize) -> Result<Vec<u8>, RasterError> {
    let pixmap = paint(frame, cell)?;
    let rgb: Vec<u8> = pixmap
        .data_as_u8_slice()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(
            &mut out,
            u32::from(pixmap.width()),
            u32::from(pixmap.height()),
        );
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::High);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&rgb)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{DRAWN, glyph_id};

    #[test]
    fn every_symbol_the_screens_use_can_be_drawn() {
        let symbols = "✓✕▲◆◇○◌◑◷■□●•·─│┌┐└┘▌█░▁▂▃▄▅▆▇━→…“”≤–";
        let missing: String = symbols
            .chars()
            .filter(|c| glyph_id(*c).is_none() && !DRAWN.contains(c))
            .collect();
        assert_eq!(missing, "");
    }
}
