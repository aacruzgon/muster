//! Health (wireframe 08): is Muster itself well? Every doctor check as a quiet matrix,
//! then nine panels of vitals from `/metrics`. Counters count from `musterd`'s start;
//! history is what this view sampled while open, until the API serves a series.

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model"
)]

use muster_api::CheckLevel;
use ratatui_core::layout::Rect;

use super::{Screen, check_mark, chip, health_words, key_row, not_yet, section, tab_row};
use crate::canvas::{Canvas, Pen};
use crate::graphic::{Graphic, Tone};
use crate::model::{Check, Model, short};
use crate::snapshot::VitalSample;
use crate::theme::Ink;

pub(super) fn draw(m: &Model<'_>, c: &mut Canvas) {
    tab_row(m, c, Screen::Health);
    let w = c.width();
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
    y = matrix(c, &m.checks, 1, y, w - 2) + 1;

    let bottom = c.height().saturating_sub(1);
    let cols: u16 = if w >= 150 {
        3
    } else if w >= 90 {
        2
    } else {
        1
    };
    let panels: [fn(&Model<'_>, &mut Canvas, Rect); 9] = [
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
    let rows = u16::try_from(panels.len().div_ceil(usize::from(cols))).unwrap_or(9);
    let ph = (bottom.saturating_sub(y) / rows).max(4);
    let pw = (w - 2) / cols;
    for (i, panel) in panels.iter().enumerate() {
        let i = u16::try_from(i).unwrap_or(0);
        let px = 1 + (i % cols) * pw;
        let py = y + (i / cols) * ph;
        if py + 3 > bottom {
            break;
        }
        let area = Rect::new(px, py, pw - 2, ph.min(bottom - py) - 1);
        panel(m, c, area);
    }
    key_row(c, Screen::Health);
}

/// The checks as a grid of quiet cells: gray when ok, shape and colour when not.
fn matrix(c: &mut Canvas, checks: &[Check], x: u16, y: u16, w: u16) -> u16 {
    let per_row = (w / 19).clamp(1, 9);
    let cw = w / per_row;
    let mut row = y;
    for (i, chunk) in checks.chunks(usize::from(per_row)).enumerate() {
        row = y + u16::try_from(i).unwrap_or(0);
        for (j, check) in chunk.iter().enumerate() {
            let cx = x + u16::try_from(j).unwrap_or(0) * cw;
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
            c.text_in(
                cx + 3,
                row,
                &check.name,
                cw.saturating_sub(5),
                Pen::new(text_ink),
            );
        }
    }
    row + 1
}

/// A panel's head: the title, the headline figure on the right, the subtitle.
fn head(c: &mut Canvas, a: Rect, title: &str, figure: &str, figure_ink: Ink, sub: &str) {
    c.text_in(a.x, a.y, title, a.width, Pen::bold(Ink::Fg));
    c.text_right(a.right(), a.y, figure, Pen::bold(figure_ink));
    c.text_in(a.x, a.y + 1, sub, a.width, Pen::new(Ink::Fg2));
}

/// The body of a panel: the rows under its head.
fn body(a: Rect) -> Rect {
    Rect::new(a.x, a.y + 3, a.width, a.height.saturating_sub(3))
}

/// A latency panel: the figure since `musterd` started against its target, and what
/// this view sampled.
/// A latency panel's own facts.
struct Latency {
    title: &'static str,
    value: Option<f64>,
    target: f64,
    sub: &'static str,
    pick: fn(&VitalSample) -> Option<f64>,
}

fn latency(m: &Model<'_>, c: &mut Canvas, a: Rect, l: &Latency) {
    let Latency {
        title,
        value,
        target,
        sub,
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
    match value {
        Some(v) => {
            let values: Vec<f64> = m.samples.iter().filter_map(pick).collect();
            let top = values.iter().copied().fold(target * 1.3, f64::max);
            let chart = Rect::new(b.x, b.y, b.width, b.height.saturating_sub(1));
            c.mark(
                chart,
                Graphic::Spark {
                    values,
                    top: Some(top),
                    band: Some((0.0, target)),
                    target: Some(target),
                    tone: if v > target { Tone::Warn } else { Tone::Calm },
                },
            );
            history_note(m, c, b.x, b.bottom().saturating_sub(1), b.width);
        }
        None => {
            not_yet(c, b.x, b.y, b.width, "nothing timed since musterd started");
        }
    }
}

fn history_note(m: &Model<'_>, c: &mut Canvas, x: u16, y: u16, w: u16) {
    let text = match (m.samples.first(), m.samples.len()) {
        (Some(first), n) if n > 1 => format!(
            "sampled here since {} · 24 h: /v1/series, later",
            m.clock(first.at)
        ),
        _ => "one sample: 24 h history needs /v1/series (later)".to_owned(),
    };
    c.text_in(x, y, &text, w, Pen::new(Ink::Fg3));
}

fn read_latency(m: &Model<'_>, c: &mut Canvas, a: Rect) {
    let l = Latency {
        title: "READ LATENCY P95",
        value: m.vitals.read_p95_ms,
        target: 50.0,
        sub: "ready and show · target N2 ≤ 50 ms · since start",
        pick: |s| s.read_p95_ms,
    };
    latency(m, c, a, &l);
}

fn write_latency(m: &Model<'_>, c: &mut Canvas, a: Rect) {
    let l = Latency {
        title: "WRITE LATENCY P95",
        value: m.vitals.write_p95_ms,
        target: 100.0,
        sub: "claim and close · target N3 ≤ 100 ms · since start",
        pick: |s| s.write_p95_ms,
    };
    latency(m, c, a, &l);
}

fn notifier_lag(m: &Model<'_>, c: &mut Canvas, a: Rect) {
    let v = m.vitals.notifier_lag_p95_s;
    let figure = v.map_or_else(|| "–".to_owned(), |s| format!("{s:.1} s"));
    let ink = match v {
        Some(s) if s > 15.0 => Ink::Warn,
        Some(_) => Ink::Fg,
        None => Ink::Fg3,
    };
    head(
        c,
        a,
        "NOTIFIER LAG P95",
        &figure,
        ink,
        "commit → inbox · warn 15 s, fail 60 s",
    );
    let b = body(a);
    if let Some(s) = v {
        c.mark(
            Rect::new(b.x, b.y, b.width, 1),
            Graphic::Bullet {
                value: s,
                max: 60.0,
                marker: Some(15.0),
                tone: if s > 15.0 { Tone::Warn } else { Tone::Calm },
            },
        );
    } else {
        not_yet(c, b.x, b.y, b.width, "the notifier's metric comes with R4");
    }
}

fn notices(m: &Model<'_>, c: &mut Canvas, a: Rect) {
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
        not_yet(c, b.x, b.y, b.width, "notices come with R4");
        return;
    }
    let max = m.vitals.notices.iter().map(|(_, n)| *n).fold(1.0, f64::max);
    for (i, (kind, n)) in m.vitals.notices.iter().enumerate() {
        let y = b.y + u16::try_from(i).unwrap_or(0);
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
    }
}

/// Bytes in megabytes, whole.
fn mb(bytes: f64) -> String {
    format!("{:.0} MB", bytes / 1_000_000.0)
}

fn memory(m: &Model<'_>, c: &mut Canvas, a: Rect) {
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
        "working set against each process's share · warn 80%",
    );
    let b = body(a);
    if m.vitals.memory.is_empty() {
        not_yet(c, b.x, b.y, b.width, "no memory in /metrics");
        return;
    }
    let mut y = b.y;
    for (process, used, limit) in &m.vitals.memory {
        if y + 1 >= b.bottom() {
            break;
        }
        c.text_in(b.x, y, process, 10, Pen::new(Ink::Fg2));
        match limit {
            Some(l) => {
                let over = used / l > 0.8;
                c.mark(
                    Rect::new(b.x + 11, y, b.width.saturating_sub(11), 1),
                    Graphic::Bullet {
                        value: *used,
                        max: *l,
                        marker: Some(l * 0.8),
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
            }
            None => {
                c.text_in(
                    b.x + 11,
                    y,
                    &format!("{} · no limit set", mb(*used)),
                    b.width.saturating_sub(11),
                    Pen::new(Ink::Fg2),
                );
            }
        }
        y += 2;
    }
}

fn leases(m: &Model<'_>, c: &mut Canvas, a: Rect) {
    let v = &m.vitals;
    let figure = v
        .expiries
        .map_or_else(|| "–".to_owned(), |e| format!("{e:.0} expiries"));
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
}

fn backups(m: &Model<'_>, c: &mut Canvas, a: Rect) {
    let named = |name: &str| m.checks.iter().find(|ch| ch.name == name);
    let worst = ["hourly export", "restore test", "P7 copy", "drill"]
        .iter()
        .filter_map(|n| named(n))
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
            Rect::new(b.x + 13, y, b.width.saturating_sub(13), 1),
            Graphic::Bullet {
                value: hours,
                max: 6.0,
                marker: Some(2.0),
                tone: if hours > 2.0 { Tone::Warn } else { Tone::Calm },
            },
        );
        c.text_in(
            b.x + 13,
            y + 1,
            &format!("{} · warn 2 h, fail 6 h", short(m.now.duration_since(at))),
            b.width.saturating_sub(13),
            Pen::new(Ink::Fg3),
        );
        y += 2;
    }
    for (name, label) in [
        ("hourly export", "export"),
        ("restore test", "restore test"),
        ("P7 copy", "P7 copy"),
        ("drill", "decrypt drill"),
    ] {
        if y >= b.bottom() {
            break;
        }
        if name == "hourly export" && m.vitals.export_at.is_some() {
            continue;
        }
        let at = c.text(b.x, y, &format!("{label:<14}"), Pen::new(Ink::Fg2));
        match named(name) {
            Some(ch) => {
                let (mark, mink) = check_mark(ch.level);
                let at = c.text(at, y, &format!("{mark} "), Pen::new(mink));
                c.text_in(
                    at,
                    y,
                    &ch.detail,
                    b.right().saturating_sub(at),
                    Pen::new(Ink::Fg3),
                );
            }
            None => {
                not_yet(c, at, y, b.right().saturating_sub(at), "");
            }
        }
        y += 1;
    }
}

fn flow(m: &Model<'_>, c: &mut Canvas, a: Rect) {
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
    c.spans(
        b.x,
        b.y,
        &[
            ("in progress ", Pen::new(Ink::Fg2)),
            (&k.claimed.to_string(), Pen::new(Ink::Fg)),
            ("   ready ", Pen::new(Ink::Fg2)),
            (&k.ready.to_string(), Pen::new(Ink::Fg)),
            ("   on you ", Pen::new(Ink::Fg2)),
            (
                &k.on_you.to_string(),
                Pen::new(if k.on_you > 0 { Ink::You } else { Ink::Fg }),
            ),
        ],
    );
    let at = c.text(
        b.x,
        b.y + 1,
        "claims and closes per hour ",
        Pen::new(Ink::Fg2),
    );
    not_yet(
        c,
        at,
        b.y + 1,
        b.right().saturating_sub(at),
        "/v1/events by time",
    );
}

fn pushes_and_store(m: &Model<'_>, c: &mut Canvas, a: Rect) {
    let v = &m.vitals;
    let named = |name: &str| m.checks.iter().find(|ch| ch.name == name);
    let worst_store = ["conflict rate", "store deadline"]
        .iter()
        .filter_map(|n| named(n))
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
    if v.pushes.is_empty() {
        not_yet(c, at, y, b.right().saturating_sub(at), "R4");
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
    for (label, name, count) in [
        ("conflicts", "conflict rate", v.conflicts),
        ("deadline", "store deadline", v.deadline),
    ] {
        let at = c.text(b.x, y, &format!("{label:<13}"), Pen::new(Ink::Fg2));
        let at = c.text(
            at,
            y,
            &count.map_or_else(|| "–".to_owned(), |n| format!("{n:.0} since start")),
            Pen::new(Ink::Fg),
        );
        if let Some(ch) = named(name) {
            let (mark, mink) = check_mark(ch.level);
            let at = c.text(at + 2, y, &format!("{mark} "), Pen::new(mink));
            c.text_in(
                at,
                y,
                &ch.detail,
                b.right().saturating_sub(at),
                Pen::new(Ink::Fg3),
            );
        }
        y += 1;
    }
}
