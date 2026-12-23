//! The machines row (GitHub #227, #284): for each machine where agents work, its name,
//! what is strained or how long it has been silent, its memory, swap, disk and GPU in
//! words, and its load per CPU over the last hour against the strain limit. The overview,
//! the narrow form and Health draw it the same way.
//!
//! A figure is in the warn colour only when it is the one strained: the load for CPU,
//! `mem`, `disk` or `gpu mem` for the others. The line is spaced by time, so a silence is
//! a gap in it, and a machine gone quiet ends short of now.

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model"
)]

use muster_core::{MachineSample, MachineState, Strain};
use ratatui_core::layout::Rect;

use super::{not_yet, section};
use crate::canvas::{Canvas, Pen};
use crate::graphic::{Graphic, Tone};
use crate::model::{MachineRow, Model, Yours};
use crate::theme::Ink;

/// The most machines given a place; the rest are counted.
const SHOWN: usize = 4;

/// The fewest cells a machine takes where several sit side by side.
const TILE: u16 = 52;

/// The width of the load's figure, before its chart.
const LABEL: u16 = 14;

/// How tall one machine is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    /// Three rows: the words, then a chart two rows tall.
    Full,
    /// Two rows: the words, then a chart one row tall.
    Short,
    /// One row: the load and the words, no chart.
    Line,
}

impl Form {
    const fn rows(self) -> u16 {
        match self {
            Self::Full => 3,
            Self::Short => 2,
            Self::Line => 1,
        }
    }
}

/// The machines that reported in the last hour, capped at [`SHOWN`], and how many more.
fn shown<'a>(m: &'a Model<'_>) -> (&'a [MachineRow], usize) {
    match &m.machines {
        Yours::Known(rows) => {
            let n = rows.len().min(SHOWN);
            (&rows[..n], rows.len() - n)
        }
        _ => (&[], 0),
    }
}

/// How many machines sit side by side in `w` cells.
fn across(m: &Model<'_>, w: u16) -> usize {
    usize::from((w / TILE).max(1)).min(shown(m).0.len().max(1))
}

/// The rows [`draw`] takes in `w` cells with `side_by_side` machines a line: none when the
/// server wasn't asked or is too old for the list, a head and a line when it failed or no
/// machine reports, else a head, each line of machines, and a line for those not shown.
fn height(m: &Model<'_>, side_by_side: usize, form: Form) -> u16 {
    let (rows, more) = shown(m);
    match &m.machines {
        Yours::TooOld | Yours::NotRead => 0,
        Yours::Failed(_) => 2,
        Yours::Known(_) if rows.is_empty() => 2,
        Yours::Known(_) => {
            let lines = u16::try_from(rows.len().div_ceil(side_by_side)).unwrap_or(0);
            1 + form.rows() * lines + u16::from(more > 0)
        }
    }
}

/// The rows [`column`] takes.
pub(super) fn column_rows(m: &Model<'_>, form: Form) -> u16 {
    height(m, 1, form)
}

/// The rows [`grid`] takes in `w` cells, the gap under it included; none where it draws
/// nothing.
pub(super) fn grid_rows(m: &Model<'_>, w: u16) -> u16 {
    match height(m, across(m, w), Form::Full) {
        0 => 0,
        rows => rows + 1,
    }
}

/// The machines one under another, in `w` cells from `(x, y)`. Returns the row after.
pub(super) fn column(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16, form: Form) -> u16 {
    draw(m, c, Rect::new(x, y, w, 0), 1, form)
}

/// The machines side by side where `w` cells hold more than one. Returns the row after
/// them and the gap under them, [`grid_rows`] down.
pub(super) fn grid(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) -> u16 {
    draw(m, c, Rect::new(x, y, w, 0), across(m, w), Form::Full);
    y + grid_rows(m, w)
}

/// The head and the machines, `side_by_side` a line, from `at`'s corner and as wide.
fn draw(m: &Model<'_>, c: &mut Canvas, at: Rect, side_by_side: usize, form: Form) -> u16 {
    let Rect { x, y, width: w, .. } = at;
    let end = y + height(m, side_by_side, form);
    match &m.machines {
        Yours::TooOld | Yours::NotRead => return end,
        Yours::Failed(why) => {
            section(c, x, y, w, "MACHINES", &[]);
            not_yet(c, x, y + 1, w, why);
            return end;
        }
        Yours::Known(_) => {}
    }
    section(
        c,
        x,
        y,
        w,
        "MACHINES",
        &[("load per CPU · last hour", Pen::new(Ink::Fg3))],
    );
    let (rows, more) = shown(m);
    if rows.is_empty() {
        c.text_in(
            x,
            y + 1,
            &format!(
                "no machine reports its load · muster host report --every {}m",
                MachineSample::EVERY.as_mins()
            ),
            w,
            Pen::new(Ink::Fg3),
        );
        return end;
    }
    let n = u16::try_from(side_by_side).unwrap_or(1);
    let tile = w / n;
    let mut row = y + 1;
    for line in rows.chunks(side_by_side) {
        for (i, machine) in line.iter().enumerate() {
            let left = x + u16::try_from(i).unwrap_or(0) * tile;
            // A gap between tiles; the last takes what is left.
            let width = if side_by_side == 1 {
                w
            } else {
                tile.saturating_sub(2)
            };
            one(m, c, Rect::new(left, row, width, form.rows()), machine);
        }
        row += form.rows();
    }
    if more > 0 {
        let more = format!("+{more} more · muster host list");
        c.text_in(x, row, &more, w, Pen::new(Ink::Fg3));
    }
    end
}

/// A figure in words, and the strain it shows.
type Figure = (String, Option<Strain>);

/// A machine's memory, swap, disk and GPU in words.
fn figures(row: &MachineRow, strains: &[Strain]) -> Vec<Figure> {
    let last = &row.last;
    let mut out = vec![(
        format!("mem {:.0}%", row.memory_used() * 100.0),
        Some(Strain::Memory),
    )];
    if last.swap_total_mib > 0 {
        let used = u128::from(last.swap_used_mib.min(last.swap_total_mib)) * 100
            / u128::from(last.swap_total_mib);
        out.push((format!("swap {used}%"), None));
    }
    out.push((
        format!("disk {:.0}%", row.disk_used() * 100.0),
        Some(Strain::Disk),
    ));
    if strains.contains(&Strain::GpuMemory) {
        // Its memory is what is short, so that is the figure, of the fullest GPU.
        let fullest = last
            .gpus
            .iter()
            .filter(|g| g.memory_total_mib > 0)
            .map(|g| {
                u128::from(g.memory_used_mib.min(g.memory_total_mib)) * 100
                    / u128::from(g.memory_total_mib)
            })
            .max()
            .unwrap_or(0);
        out.push((format!("gpu mem {fullest}%"), Some(Strain::GpuMemory)));
    } else if let Some(gpu) = last.gpus.first() {
        out.push((format!("gpu {}%", gpu.busy_percent), None));
    }
    out
}

/// One machine in `area`: its name, the strain or silence and the figures on the first
/// row, then its load per CPU now beside the hour's chart of it. An area of one row has
/// no chart, and the load stands after the name.
fn one(m: &Model<'_>, c: &mut Canvas, area: Rect, row: &MachineRow) {
    let Rect {
        x,
        y,
        width: w,
        height,
    } = area;
    let end = x + w;
    let mut at = c.text_in(x, y, &row.machine.to_string(), w, Pen::new(Ink::Fg2));
    let strains: &[Strain] = match &row.state {
        MachineState::Pressed(strains) => strains,
        _ => &[],
    };
    let silent = matches!(row.state, MachineState::Silent { .. });
    let (note, ink) = match &row.state {
        MachineState::Pressed(strains) => {
            let named: Vec<&str> = strains.iter().map(|s| s.as_str()).collect();
            let held = MachineState::SUSTAINED.as_mins();
            (format!("▲ {} {held}m", named.join(", ")), Ink::Warn)
        }
        MachineState::Silent { last: Some(at) } => (format!("silent {}", m.ago(*at)), Ink::Fg3),
        _ => (String::new(), Ink::Fg3),
    };
    let now = row.load_now();
    let limit = MachineRow::LOAD_LIMIT;
    let over = strains.contains(&Strain::Cpu) || now > limit;
    // A silent machine's last figure isn't its load now.
    let (value_ink, tone) = match (silent, over) {
        (true, _) => (Ink::Fg3, Tone::Calm),
        (false, true) => (Ink::Warn, Tone::Warn),
        (false, false) => (Ink::Fg, Tone::Calm),
    };
    let value = format!("{now:.2}");
    if height == 1 {
        at = c.text_in(
            at + 2,
            y,
            &value,
            end.saturating_sub(at + 2),
            Pen::bold(value_ink),
        );
        at = c.text_in(at, y, "/CPU", end.saturating_sub(at), Pen::new(Ink::Fg3));
    }
    // The note comes before the figures, and a strained figure before the others: on a
    // narrow place what is cut is never the strain or the silence.
    if !note.is_empty() {
        at = c.text_in(at + 2, y, &note, end.saturating_sub(at + 2), Pen::new(ink));
    }
    let strained = |f: &Figure| f.1.is_some_and(|s| strains.contains(&s));
    let mut words = figures(row, strains);
    words.sort_by_key(|f| !strained(f));
    let mut gap = "  ";
    for figure in &words {
        let ink = if strained(figure) {
            Ink::Warn
        } else {
            Ink::Fg3
        };
        at = c.text_in(at, y, gap, end.saturating_sub(at), Pen::new(Ink::Fg3));
        at = c.text_in(at, y, &figure.0, end.saturating_sub(at), Pen::new(ink));
        gap = " · ";
    }
    if height == 1 {
        return;
    }
    let at = c.text(x, y + 1, &value, Pen::bold(value_ink));
    c.text(at + 1, y + 1, "/ CPU", Pen::new(Ink::Fg3));
    let top = row.load.iter().copied().fold(limit * 1.25, f64::max);
    c.mark(
        Rect::new(x + LABEL, y + 1, w.saturating_sub(LABEL), height - 1),
        Graphic::Spark {
            values: row.load.clone(),
            top: Some(top),
            band: Some((0.0, limit)),
            target: Some(limit),
            label: Some(format!("{limit}")),
            tone,
            axis: row.axis(),
        },
    );
}
