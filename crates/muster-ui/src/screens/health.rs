//! Health (wireframe 08): is Muster itself well? Every doctor check as a quiet matrix,
//! the machines where agents work, then nine panels of vitals from `/metrics`. Counters count
//! from `musterd`'s start; history is what this view sampled while open, until the API serves
//! a series.

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model"
)]

use muster_api::{CheckLevel, DoctorCheck};
use muster_core::doctor::{
    BACKUP_FAIL_AGE, BACKUP_WARN_AGE, MEMORY_WARN_PERCENT, NOTIFIER_LAG_P95_FAIL,
    NOTIFIER_LAG_P95_WARN, READ_LATENCY_P95, WRITE_LATENCY_P95,
};
use ratatui_core::layout::Rect;

use super::machines;
use super::{
    Screen, check_mark, chip, health_words, key_row, not_yet, section, tab_row, too_narrow, wrap,
};
use crate::canvas::{Canvas, Pen, width};
use crate::graphic::{Axis, Graphic, Tone};
use crate::model::{Check, Model, short};
use crate::snapshot::VitalSample;
use crate::theme::Ink;
use crate::words::counted_rounded;

/// Draws health, with `pointed` the check a notice of the inbox led here for: it is
/// marked in the grid, what it found is said under it, and Escape goes back.
pub fn draw_with(m: &Model<'_>, c: &mut Canvas, pointed: Option<&str>) {
    if too_narrow(c) {
        return;
    }
    tab_row(m, c, Screen::Health);
    status_line(m, c);
    let w = c.width();
    let bottom = c.height().saturating_sub(1);
    let cols: u16 = if w >= 150 {
        3
    } else if w >= 90 {
        2
    } else {
        1
    };
    let panels: [Panel; 9] = [
        read_latency,
        write_latency,
        notifier_lag,
        notices,
        memory,
        leases,
        backups,
        flow,
        pushes_and_store,
    ];
    let pw = (w - 2) / cols;
    let inner = pw.saturating_sub(2);
    // Each panel is as tall as what it has to say, measured by drawing it once on a
    // scratch canvas; a row of panels is as tall as its tallest, so no panel is padded
    // to a share of the pane it can't fill.
    let natural: Vec<u16> = panels
        .iter()
        .map(|panel| {
            let mut scratch = Canvas::new(w, MEASURE, c.theme(), c.pixels());
            panel(m, &mut scratch, Rect::new(1, 0, inner, MEASURE))
        })
        .collect();
    let panels_need: u16 = natural
        .chunks(usize::from(cols))
        .map(|row| row.iter().copied().max().unwrap_or(HEAD) + 1)
        .sum();

    let y = checks(m, c, pointed, panels_need, bottom) + 1;
    let y = machines::grid(m, c, 1, y, w - 2);

    let mut tall: Vec<u16> = natural
        .chunks(usize::from(cols))
        .map(|row| row.iter().copied().max().unwrap_or(HEAD))
        .collect();
    // The rows left over go to the latency charts, once there is a history to draw:
    // the rest of the pane stays empty rather than pad the other panels.
    let used: u16 = tall.iter().map(|h| h + 1).sum();
    let mut spare = bottom.saturating_sub(y).saturating_sub(used);
    // Where the pane is short, the charts give rows back first, down to two of their
    // own, before a panel is cut at the bottom.
    let mut short = used.saturating_sub(bottom.saturating_sub(y));
    if history(m) {
        for row in tall.iter_mut().take(2usize.div_ceil(usize::from(cols))) {
            let more = spare.min(SPARK_GROW);
            let less = short.min(row.saturating_sub(HEAD + 3));
            *row = *row + more - less;
            spare -= more;
            short -= less;
        }
    }
    let mut py = y;
    for (r, row) in panels.chunks(usize::from(cols)).enumerate() {
        if py + 3 > bottom {
            break;
        }
        let h = tall[r].min(bottom - py);
        for (i, panel) in row.iter().enumerate() {
            let px = 1 + u16::try_from(i).unwrap_or(0) * pw;
            panel(m, c, Rect::new(px, py, inner, h));
        }
        py += h + 1;
    }
    key_row(c, Screen::Health, pointed.is_some());
}

/// The doctor's checks, over panels that need `panels_need` rows above `bottom`; under them
/// what the `pointed` one found. Returns the row after.
fn checks(
    m: &Model<'_>,
    c: &mut Canvas,
    pointed: Option<&str>,
    panels_need: u16,
    bottom: u16,
) -> u16 {
    let w = c.width();
    let mut y = 3;
    let n = m.checks.len().to_string();
    section(
        c,
        1,
        y,
        w - 2,
        "DOCTOR CHECKS",
        &[
            (&n, Pen::new(Ink::Fg3)),
            (" · gray = ok · ▲ warn · ✕ fail", Pen::new(Ink::Fg3)),
        ],
    );
    y += 1;
    // Where the pane is short, the checks that are ok are counted, not listed: the
    // panels keep their room, and what isn't ok is still named.
    let all: Vec<&Check> = m.checks.iter().collect();
    let full = grid_rows(&all, None, w - 2);
    let found = pointed.map(|name| found_words(m, name));
    let said = found.as_ref().map_or(0, |(text, _)| {
        u16::try_from(wrap(text, w - 4).len()).unwrap_or(2).min(2)
    });
    let compact = y + full + said + 1 + machines::grid_rows(m, w - 2) + panels_need > bottom;
    let shown = |ch: &&Check| ch.level != CheckLevel::Ok || pointed == Some(ch.name.as_str());
    y = if compact {
        let named: Vec<&Check> = m.checks.iter().filter(shown).collect();
        let ok = m.checks.len() - named.len();
        matrix(c, &named, Some(&format!("{ok} ok")), pointed, 1, y, w - 2)
    } else {
        matrix(c, &all, None, pointed, 1, y, w - 2)
    };
    if let Some((text, ink)) = found {
        c.text(1, y, "›", Pen::bold(Ink::Fg));
        y += para(c, 3, y, w - 4, bottom, &text, Pen::new(ink), 2);
    }
    y
}

/// What the check `name` found, as the doctor last said, and its ink.
fn found_words(m: &Model<'_>, name: &str) -> (String, Ink) {
    m.checks.iter().find(|ch| ch.name == name).map_or_else(
        || {
            let words = format!("{name}: not among the checks the server ran");
            (words, Ink::Fg3)
        },
        |ch| {
            let (mark, ink) = check_mark(ch.level);
            let ink = if ch.level == CheckLevel::Ok {
                Ink::Fg
            } else {
                ink
            };
            (format!("{mark} {name}: {}", ch.detail), ink)
        },
    )
}

/// The second row: the chip, the checks in words, and what answered.
fn status_line(m: &Model<'_>, c: &mut Canvas) {
    let at = chip(m, c, 1, 1) + 3;
    let at = c.text(at, 1, "health ", Pen::new(Ink::Fg2));
    let at = health_words(m, c, at, 1);
    if let Some(s) = &m.snapshot.status {
        let text = format!(
            "musterd {} · api v{} · schema {} · SurrealDB {}",
            s.server_version, s.api_version, s.schema_version, s.surrealdb_version
        );
        let at = c.text(at + 4, 1, &text, Pen::new(Ink::Fg2));
        if let Some(t) = m.snapshot.answered_at {
            c.text(
                at,
                1,
                &format!(" · last doctor read {}", m.clock_s(t)),
                Pen::new(Ink::Fg2),
            );
        }
    }
}

/// A panel: draws in its area, and returns how many rows it used.
type Panel = fn(&Model<'_>, &mut Canvas, Rect) -> u16;

/// The height of the scratch canvas a panel is measured on: more than any needs.
const MEASURE: u16 = 64;

/// The rows a panel's head takes, with the gap under it.
const HEAD: u16 = 3;

/// The rows a sampled history's chart takes by itself...
const SPARK_ROWS: u16 = 6;

/// ... and the most it grows by from rows the pane has spare.
const SPARK_GROW: u16 = 4;

/// Whether a latency panel has a history to chart: more than one sample of either.
fn history(m: &Model<'_>) -> bool {
    let count = |pick: fn(&VitalSample) -> Option<f64>| m.samples.iter().filter_map(pick).count();
    count(|s| s.read_p95_ms) >= 2 || count(|s| s.write_p95_ms) >= 2
}

/// Writes `text` wrapped into `room` cells from `(x, y)`, in at most `most` lines and
/// not past `bottom`, the last cut with `…` if it doesn't fit; returns the rows used.
#[expect(
    clippy::too_many_arguments,
    reason = "a paragraph's place, its bounds and its pen"
)]
fn para(
    c: &mut Canvas,
    x: u16,
    y: u16,
    room: u16,
    bottom: u16,
    text: &str,
    pen: Pen,
    most: u16,
) -> u16 {
    let lines = wrap(text, room);
    let most = usize::from(most.min(bottom.saturating_sub(y)));
    let n = lines.len().min(most);
    for (i, line) in lines.iter().take(n).enumerate() {
        let row = y + u16::try_from(i).unwrap_or(0);
        let line = if i + 1 == n && lines.len() > n {
            format!("{line} {}", lines[n])
        } else {
            line.clone()
        };
        c.text_in(x, row, &line, room, pen);
    }
    u16::try_from(n).unwrap_or(0)
}

/// "not available yet · why", wrapped as [`para`] does; returns the rows used.
fn not_yet_para(c: &mut Canvas, x: u16, y: u16, room: u16, bottom: u16, why: &str) -> u16 {
    let text = if why.is_empty() {
        "not available yet".to_owned()
    } else {
        format!("not available yet · {why}")
    };
    para(c, x, y, room, bottom, &text, Pen::new(Ink::Fg3), 2).max(1)
}

/// The grid's cells per row and each cell's width, for `w` cells: each name whole,
/// with its mark and a gap.
fn grid(checks: &[&Check], lead: Option<&str>, w: u16) -> (u16, u16) {
    let longest = checks
        .iter()
        .map(|ch| crate::canvas::width(&ch.name))
        .chain(lead.map(crate::canvas::width))
        .max()
        .unwrap_or(12);
    let need = u16::try_from(longest)
        .unwrap_or(40)
        .saturating_add(4)
        .max(16);
    let per_row = (w / need).clamp(1, 9);
    (per_row, w / per_row)
}

/// How many rows the grid takes.
fn grid_rows(checks: &[&Check], lead: Option<&str>, w: u16) -> u16 {
    let (per_row, _) = grid(checks, lead, w);
    let cells = checks.len() + usize::from(lead.is_some());
    u16::try_from(cells.div_ceil(usize::from(per_row))).unwrap_or(u16::MAX)
}

/// The checks as a grid of quiet cells: gray when ok, shape and colour when not;
/// after `lead`, a first cell that counts the ones not listed; the one `pointed` names
/// marked. Returns the row after.
fn matrix(
    c: &mut Canvas,
    checks: &[&Check],
    lead: Option<&str>,
    pointed: Option<&str>,
    x: u16,
    y: u16,
    w: u16,
) -> u16 {
    let (per_row, cw) = grid(checks, lead, w);
    let cells: Vec<Option<&Check>> = lead
        .map(|_| None)
        .into_iter()
        .chain(checks.iter().map(|ch| Some(*ch)))
        .collect();
    let mut row = y;
    for (i, chunk) in cells.chunks(usize::from(per_row)).enumerate() {
        row = y + u16::try_from(i).unwrap_or(0);
        for (j, check) in chunk.iter().enumerate() {
            let cx = x + u16::try_from(j).unwrap_or(0) * cw;
            let Some(check) = check else {
                c.panel(Rect::new(cx, row, cw - 1, 1), Ink::Panel);
                c.text(cx + 1, row, "✓", Pen::new(Ink::Fg3));
                c.text_in(
                    cx + 3,
                    row,
                    lead.unwrap_or_default(),
                    cw.saturating_sub(4),
                    Pen::new(Ink::Fg2),
                );
                continue;
            };
            let (mark, ink) = check_mark(check.level);
            let bg = match check.level {
                CheckLevel::Ok => Ink::Panel,
                CheckLevel::Warn => Ink::WarnBg,
                CheckLevel::Fail => Ink::AlarmBg,
            };
            let text_ink = if check.level == CheckLevel::Ok {
                Ink::Fg
            } else {
                ink
            };
            c.panel(Rect::new(cx, row, cw - 1, 1), bg);
            c.text(cx + 1, row, mark, Pen::new(ink));
            let here = pointed == Some(check.name.as_str());
            let pen = Pen::new(text_ink);
            let pen = if here { pen.strong().underlined() } else { pen };
            c.text_in(cx + 3, row, &check.name, cw.saturating_sub(4), pen);
            if here {
                c.highlight(Rect::new(cx, row, cw - 1, 1));
            }
        }
    }
    row + 1
}

/// A panel's head: the title, the headline figure on the right, the subtitle.
fn head(c: &mut Canvas, a: Rect, title: &str, figure: &str, figure_ink: Ink, sub: &str) {
    let figure_w = u16::try_from(crate::canvas::width(figure)).unwrap_or(0);
    c.text_in(
        a.x,
        a.y,
        title,
        a.width.saturating_sub(figure_w + 1),
        Pen::bold(Ink::Fg),
    );
    c.text_right(a.right(), a.y, figure, Pen::bold(figure_ink));
    c.text_in(a.x, a.y + 1, sub, a.width, Pen::new(Ink::Fg2));
}

/// The body of a panel: the rows under its head.
fn body(a: Rect) -> Rect {
    Rect::new(a.x, a.y + HEAD, a.width, a.height.saturating_sub(HEAD))
}

/// A latency panel's own facts.
struct Latency {
    title: &'static str,
    value: Option<f64>,
    target: f64,
    sub: String,
    pick: fn(&VitalSample) -> Option<f64>,
}

/// A latency panel: the figure since `musterd` started against its target, as a
/// bullet; and, once this view has sampled it more than once, its history as a chart.
fn latency(m: &Model<'_>, c: &mut Canvas, a: Rect, l: &Latency) -> u16 {
    let Latency {
        title,
        value,
        target,
        ref sub,
        pick,
    } = *l;
    let (figure, ink) = value.map_or_else(
        || ("–".to_owned(), Ink::Fg3),
        |v| {
            (
                format!("{v:.0} ms"),
                if v > target { Ink::Warn } else { Ink::Fg },
            )
        },
    );
    head(c, a, title, &figure, ink, sub);
    let b = body(a);
    let Some(v) = value else {
        let why = "nothing timed since musterd started";
        return HEAD + not_yet_para(c, b.x, b.y, b.width, b.bottom(), why);
    };
    let tone = if v > target { Tone::Warn } else { Tone::Calm };
    let values: Vec<f64> = m.samples.iter().filter_map(pick).collect();
    if values.len() < 2 {
        // One sample is a dot, not a chart: the figure against its target instead,
        // until there is a history to draw.
        c.mark(
            Rect::new(b.x, b.y, b.width, 1),
            Graphic::Bullet {
                value: v,
                max: (target * 2.0).max(v * 1.25),
                marker: Some(target),
                tone,
            },
        );
        let note = "one sample so far: the history builds while this view is open · 24 h needs /v1/series (later)";
        let used = para(
            c,
            b.x,
            b.y + 1,
            b.width,
            b.bottom(),
            note,
            Pen::new(Ink::Fg3),
            2,
        );
        return HEAD + 1 + used;
    }
    // Measured, the chart takes its own rows; drawn, what the row gives it.
    let rows = if a.height >= MEASURE {
        SPARK_ROWS
    } else {
        b.height.saturating_sub(1).clamp(2, SPARK_ROWS + SPARK_GROW)
    };
    let top = values.iter().copied().fold(target * 1.3, f64::max);
    c.mark(
        Rect::new(b.x, b.y, b.width, rows),
        Graphic::Spark {
            values,
            top: Some(top),
            band: Some((0.0, target)),
            target: Some(target),
            label: Some(format!("{target:.0} ms")),
            tone,
            axis: Axis::Samples,
        },
    );
    history_note(m, c, b.x, b.y + rows, b.width);
    HEAD + rows + 1
}

fn history_note(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) {
    if let Some(first) = m.samples.first() {
        let text = format!(
            "sampled here since {} · 24 h: /v1/series, later",
            m.clock(first.at)
        );
        c.text_in(x, y, &text, w, Pen::new(Ink::Fg3));
    }
}

fn read_latency(m: &Model<'_>, c: &mut Canvas, a: Rect) -> u16 {
    let l = Latency {
        title: "READ LATENCY P95",
        value: m.vitals.read_p95_ms,
        target: READ_LATENCY_P95.as_millis_f64(),
        sub: format!(
            "ready and show · target N2 ≤ {} ms · since start",
            READ_LATENCY_P95.as_millis()
        ),
        pick: |s| s.read_p95_ms,
    };
    latency(m, c, a, &l)
}

fn write_latency(m: &Model<'_>, c: &mut Canvas, a: Rect) -> u16 {
    let l = Latency {
        title: "WRITE LATENCY P95",
        value: m.vitals.write_p95_ms,
        target: WRITE_LATENCY_P95.as_millis_f64(),
        sub: format!(
            "claim and close · target N3 ≤ {} ms · since start",
            WRITE_LATENCY_P95.as_millis()
        ),
        pick: |s| s.write_p95_ms,
    };
    latency(m, c, a, &l)
}

fn notifier_lag(m: &Model<'_>, c: &mut Canvas, a: Rect) -> u16 {
    let v = m.vitals.notifier_lag_p95_s;
    let figure = v.map_or_else(|| "–".to_owned(), |s| format!("{s:.1} s"));
    let warn = NOTIFIER_LAG_P95_WARN.as_secs_f64();
    let ink = match v {
        Some(s) if s > warn => Ink::Warn,
        Some(_) => Ink::Fg,
        None => Ink::Fg3,
    };
    head(
        c,
        a,
        "NOTIFIER LAG P95",
        &figure,
        ink,
        &format!(
            "commit → inbox · warn {} s, fail {} s",
            NOTIFIER_LAG_P95_WARN.as_secs(),
            NOTIFIER_LAG_P95_FAIL.as_secs()
        ),
    );
    let b = body(a);
    let used = if let Some(s) = v {
        c.mark(
            Rect::new(b.x, b.y, b.width, 1),
            Graphic::Bullet {
                value: s,
                max: NOTIFIER_LAG_P95_FAIL.as_secs_f64(),
                marker: Some(warn),
                tone: if s > warn { Tone::Warn } else { Tone::Calm },
            },
        );
        1
    } else if m.vitals.notifier_lag_count.is_some() {
        // The server exports the lag, and no notice has been measured since it started.
        let text = "no notice measured since start";
        para(
            c,
            b.x,
            b.y,
            b.width,
            b.bottom(),
            text,
            Pen::new(Ink::Fg3),
            2,
        )
        .max(1)
    } else {
        let why = "this server exports no notifier lag";
        not_yet_para(c, b.x, b.y, b.width, b.bottom(), why)
    };
    // The doctor's `notifier_lag` judges the last hour, which `/metrics` can't say.
    let y = b.y + used;
    if let Some(check) = m.check(DoctorCheck::NotifierLag)
        && y < b.bottom()
    {
        let (mark, ink) = check_mark(check.level);
        let at = c.text_in(b.x, y, &format!("{mark} "), b.width, Pen::new(ink));
        let at = c.text_in(
            at,
            y,
            "last hour  ",
            b.right().saturating_sub(at),
            Pen::new(Ink::Fg2),
        );
        c.text_in(
            at,
            y,
            &check.detail,
            b.right().saturating_sub(at),
            Pen::new(Ink::Fg2),
        );
        return HEAD + used + 1;
    }
    HEAD + used
}

fn notices(m: &Model<'_>, c: &mut Canvas, a: Rect) -> u16 {
    let total: f64 = m.vitals.notices.iter().map(|(_, n)| n).sum();
    let figure = if m.vitals.notices.is_empty() {
        "–".to_owned()
    } else {
        format!("{total:.0}")
    };
    head(
        c,
        a,
        "NOTICES",
        &figure,
        Ink::Fg,
        "written into inboxes, by kind, since start",
    );
    let b = body(a);
    if m.vitals.notices.is_empty() {
        // The notifier's lag is exported from its start; its counters only from their
        // first notice.
        if m.vitals.notifier_lag_count.is_some() {
            let text = "none written since start";
            return HEAD
                + para(
                    c,
                    b.x,
                    b.y,
                    b.width,
                    b.bottom(),
                    text,
                    Pen::new(Ink::Fg3),
                    2,
                )
                .max(1);
        }
        let why = "this server exports no notices";
        return HEAD + not_yet_para(c, b.x, b.y, b.width, b.bottom(), why);
    }
    let max = m.vitals.notices.iter().map(|(_, n)| *n).fold(1.0, f64::max);
    let mut y = b.y;
    for (kind, n) in &m.vitals.notices {
        if y >= b.bottom() {
            break;
        }
        c.text_in(b.x, y, kind, 14, Pen::new(Ink::Fg2));
        c.mark(
            Rect::new(b.x + 15, y, b.width.saturating_sub(22), 1),
            Graphic::Bullet {
                value: *n,
                max,
                marker: None,
                tone: Tone::Calm,
            },
        );
        c.text_right(b.right(), y, &format!("{n:.0}"), Pen::new(Ink::Fg2));
        y += 1;
    }
    HEAD + (y - b.y)
}

/// Bytes in megabytes, whole.
fn mb(bytes: f64) -> String {
    format!("{:.0} MB", bytes / 1_000_000.0)
}

fn memory(m: &Model<'_>, c: &mut Canvas, a: Rect) -> u16 {
    let total: f64 = m.vitals.memory.iter().map(|(_, used, _)| used).sum();
    let figure = if m.vitals.memory.is_empty() {
        "–".to_owned()
    } else {
        mb(total)
    };
    head(
        c,
        a,
        "MEMORY AGAINST N9",
        &figure,
        Ink::Fg,
        &format!("working set against each process's share · warn {MEMORY_WARN_PERCENT}%"),
    );
    let b = body(a);
    if m.vitals.memory.is_empty() {
        return HEAD + not_yet_para(c, b.x, b.y, b.width, b.bottom(), "no memory in /metrics");
    }
    let warn = f64::from(MEMORY_WARN_PERCENT) / 100.0;
    let mut y = b.y;
    for (process, used, limit) in &m.vitals.memory {
        if y + 1 >= b.bottom() {
            break;
        }
        c.text_in(b.x, y, process, 10, Pen::new(Ink::Fg2));
        if let Some(l) = limit {
            let over = used / l > warn;
            c.mark(
                Rect::new(b.x + 11, y, b.width.saturating_sub(11), 1),
                Graphic::Bullet {
                    value: *used,
                    max: *l,
                    marker: Some(l * warn),
                    tone: if over { Tone::Warn } else { Tone::Calm },
                },
            );
            c.text_in(
                b.x + 11,
                y + 1,
                &format!("{} of {} share", mb(*used), mb(*l)),
                b.width.saturating_sub(11),
                Pen::new(Ink::Fg3),
            );
            y += 2;
        } else {
            c.text_in(
                b.x + 11,
                y,
                &format!("{} · no limit set", mb(*used)),
                b.width.saturating_sub(11),
                Pen::new(Ink::Fg2),
            );
            y += 1;
        }
    }
    HEAD + (y - b.y)
}

fn leases(m: &Model<'_>, c: &mut Canvas, a: Rect) -> u16 {
    let v = &m.vitals;
    let figure = v.expiries.map_or_else(
        || "–".to_owned(),
        |e| counted_rounded(e, "expiry", "expiries"),
    );
    head(
        c,
        a,
        "LEASES",
        &figure,
        Ink::Fg,
        "renewals, expiries, the reaper · since start",
    );
    let b = body(a);
    let count = |n: Option<f64>| n.map_or_else(|| "–".to_owned(), |n| format!("{n:.0}"));
    c.spans(
        b.x,
        b.y,
        &[
            ("renewals ", Pen::new(Ink::Fg2)),
            (&count(v.renewals), Pen::new(Ink::Fg)),
            ("   expiries ", Pen::new(Ink::Fg2)),
            (&count(v.expiries), Pen::new(Ink::Fg)),
        ],
    );
    let y = b.y + 1;
    if let Some(at) = v.reaper_at {
        let age = format!("{} ago", short(m.now.duration_since(at)));
        c.spans(
            b.x,
            y,
            &[
                ("reaper last pass ", Pen::new(Ink::Fg2)),
                (&age, Pen::new(Ink::Fg)),
            ],
        );
    } else {
        let at = c.text(b.x, y, "reaper ", Pen::new(Ink::Fg2));
        not_yet(c, at, y, b.right().saturating_sub(at), "no pass yet");
    }
    let y = y + 1;
    let at = c.text(b.x, y, "per hour ", Pen::new(Ink::Fg2));
    not_yet(c, at, y, b.right().saturating_sub(at), "/v1/series");
    HEAD + 3
}

/// A check's mark and detail after a label, the detail wrapped under itself in up to
/// two lines; returns the rows used.
fn check_line(c: &mut Canvas, x: u16, y: u16, b: Rect, check: Option<&Check>) -> u16 {
    let Some(ch) = check else {
        not_yet(c, x, y, b.right().saturating_sub(x), "");
        return 1;
    };
    let (mark, mink) = check_mark(ch.level);
    let at = c.text(x, y, &format!("{mark} "), Pen::new(mink));
    let room = b.right().saturating_sub(at);
    para(
        c,
        at,
        y,
        room,
        b.bottom(),
        &ch.detail,
        Pen::new(Ink::Fg3),
        2,
    )
    .max(1)
}

fn backups(m: &Model<'_>, c: &mut Canvas, a: Rect) -> u16 {
    let worst = [
        DoctorCheck::HourlyExport,
        DoctorCheck::RestoreTest,
        DoctorCheck::P7Copy,
        DoctorCheck::Drill,
    ]
    .into_iter()
    .filter_map(|n| m.check(n))
    .map(|ch| ch.level)
    .max_by_key(|l| match l {
        CheckLevel::Ok => 0,
        CheckLevel::Warn => 1,
        CheckLevel::Fail => 2,
    });
    let (figure, ink) = match worst {
        Some(CheckLevel::Ok) => ("ok", Ink::Fg),
        Some(CheckLevel::Warn) => ("warn", Ink::Warn),
        Some(CheckLevel::Fail) => ("fail", Ink::Alarm),
        None => ("–", Ink::Fg3),
    };
    head(
        c,
        a,
        "BACKUPS",
        figure,
        ink,
        "ages against their thresholds",
    );
    let b = body(a);
    let mut y = b.y;
    if let Some(at) = m.vitals.export_at {
        let hours = m.now.duration_since(at).as_secs_f64() / 3600.0;
        c.text(b.x, y, "last export", Pen::new(Ink::Fg2));
        c.mark(
            Rect::new(b.x + 14, y, b.width.saturating_sub(14), 1),
            Graphic::Bullet {
                value: hours,
                max: BACKUP_FAIL_AGE.as_secs_f64() / 3600.0,
                marker: Some(BACKUP_WARN_AGE.as_secs_f64() / 3600.0),
                tone: if hours > BACKUP_WARN_AGE.as_secs_f64() / 3600.0 {
                    Tone::Warn
                } else {
                    Tone::Calm
                },
            },
        );
        c.text_in(
            b.x + 14,
            y + 1,
            &format!(
                "{} · warn {} h, fail {} h",
                short(m.now.duration_since(at)),
                BACKUP_WARN_AGE.as_hours(),
                BACKUP_FAIL_AGE.as_hours()
            ),
            b.width.saturating_sub(14),
            Pen::new(Ink::Fg3),
        );
        y += 2;
    }
    for (check, label) in [
        (DoctorCheck::HourlyExport, "export"),
        (DoctorCheck::RestoreTest, "restore test"),
        (DoctorCheck::P7Copy, "external copy"),
        (DoctorCheck::Drill, "decrypt drill"),
    ] {
        if y >= b.bottom() {
            break;
        }
        if check == DoctorCheck::HourlyExport && m.vitals.export_at.is_some() {
            continue;
        }
        let at = c.text(b.x, y, &format!("{label:<14}"), Pen::new(Ink::Fg2));
        y += check_line(c, at, y, b, m.check(check));
    }
    HEAD + (y - b.y)
}

fn flow(m: &Model<'_>, c: &mut Canvas, a: Rect) -> u16 {
    let k = m.counts;
    head(
        c,
        a,
        "FLOW",
        &format!("{} closed today", k.closed_today),
        Ink::Fg,
        "throughput and work in progress",
    );
    let b = body(a);
    let on_you = k.on_you.to_string();
    // What the list of the ready holds is said where there is room.
    let ready = [m.ready() + &m.ready_listed(), m.ready()]
        .into_iter()
        .find(|ready| {
            let line = format!(
                "in progress {}   ready {ready}   on you {on_you}",
                k.claimed
            );
            width(&line) <= usize::from(b.width)
        })
        .unwrap_or_else(|| m.ready());
    c.spans(
        b.x,
        b.y,
        &[
            ("in progress ", Pen::new(Ink::Fg2)),
            (&k.claimed.to_string(), Pen::new(Ink::Fg)),
            ("   ready ", Pen::new(Ink::Fg2)),
            (&ready, Pen::new(Ink::Fg)),
            ("   on you ", Pen::new(Ink::Fg2)),
            (
                &on_you,
                Pen::new(if k.on_you > 0 { Ink::You } else { Ink::Fg }),
            ),
        ],
    );
    let at = c.text(b.x, b.y + 1, "per hour ", Pen::new(Ink::Fg2));
    let used = not_yet_para(
        c,
        at,
        b.y + 1,
        b.right().saturating_sub(at),
        b.bottom(),
        "claims and closes need /v1/events by time",
    );
    HEAD + 1 + used
}

fn pushes_and_store(m: &Model<'_>, c: &mut Canvas, a: Rect) -> u16 {
    let v = &m.vitals;
    let worst_store = [DoctorCheck::ConflictRate, DoctorCheck::StoreDeadline]
        .into_iter()
        .filter_map(|n| m.check(n))
        .any(|ch| ch.level != CheckLevel::Ok);
    let (figure, ink) = if worst_store {
        ("look", Ink::Warn)
    } else {
        ("ok", Ink::Fg)
    };
    head(
        c,
        a,
        "PUSHES AND THE STORE",
        figure,
        ink,
        "per target, and the store's counters",
    );
    let b = body(a);
    let mut y = b.y;
    let at = c.text(b.x, y, "pushes       ", Pen::new(Ink::Fg2));
    if v.pushes.is_empty() && v.notifier_lag_count.is_some() {
        c.text_in(
            at,
            y,
            "none since start",
            b.right().saturating_sub(at),
            Pen::new(Ink::Fg3),
        );
    } else if v.pushes.is_empty() {
        not_yet(c, at, y, b.right().saturating_sub(at), "older server");
    } else {
        let text: Vec<String> = v
            .pushes
            .iter()
            .map(|(t, n)| format!("{t} {n:.0}"))
            .collect();
        c.text_in(
            at,
            y,
            &text.join(" · "),
            b.right().saturating_sub(at),
            Pen::new(Ink::Fg),
        );
    }
    y += 1;
    for (label, check, count) in [
        ("conflicts", DoctorCheck::ConflictRate, v.conflicts),
        ("deadline", DoctorCheck::StoreDeadline, v.deadline),
    ] {
        if y >= b.bottom() {
            break;
        }
        let at = c.text(b.x, y, &format!("{label:<13}"), Pen::new(Ink::Fg2));
        let at = c.text(
            at,
            y,
            &count.map_or_else(|| "–".to_owned(), |n| format!("{n:.0} since start")),
            Pen::new(Ink::Fg),
        );
        y += match m.check(check) {
            Some(ch) => check_line(c, at + 2, y, b, Some(ch)),
            None => 1,
        };
    }
    HEAD + (y - b.y)
}
