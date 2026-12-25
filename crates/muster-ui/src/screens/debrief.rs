//! The debrief (wireframe 03): since you left. A sentence first, then a lane per agent
//! that held a claim, under the event density, with your own lane and health's; then the
//! changes ranked by what they mean for you, the board then and now, and each project's
//! closed work. The narrow form (wireframe 11's rules) keeps that reading order as text.
//!
//! The scrubber (replaying every view as of a past moment) waits on events by time across
//! tasks (`GET /v1/events?since=`, DESIGN.md section 8, item 4): a follow-up.

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model"
)]

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use muster_api::CheckLevel;
use ratatui_core::layout::Rect;

use super::{Screen, TOO_OLD, chip, not_yet, section, tab_row, view_keys, wrap};
use crate::canvas::{Canvas, Pen, Target, width};
use crate::debrief::{Anchor, Change, Debrief, Lane, LaneMark, Rank};
use crate::graphic::{Graphic, SpanKind, Tone};
use crate::keys::tab;
use crate::model::{Model, Yours, need_you, short};
use crate::snapshot::{Answer, HISTORY_DEFAULT};
use crate::theme::Ink;
use crate::words::{counted, days, noun};

/// The legend under the lanes.
const LEGEND: &str =
    "─ claim held   ┄ lease lapsed   • note   ✓ closed   ✕ expired   ○ revived   ◆ blocked on you";

pub(super) fn draw(m: &Model<'_>, c: &mut Canvas) {
    tab_row(m, c, Screen::Debrief);
    let d = match Debrief::new(m.snapshot, m.now) {
        Yours::Known(d) => d,
        other => {
            unavailable(m, c, &other, 1, c.width().saturating_sub(2));
            view_keys(c, Screen::Debrief, &[], Screen::Debrief.address());
            return;
        }
    };
    head(m, c, &d, 1, c.width().saturating_sub(2));
    let w = c.width().saturating_sub(2);
    let bottom = c.height().saturating_sub(2);
    let mut y = sentence(m, c, &d, 1, 3, w);
    // What the lanes leave for the lists under them, at least the rows they need.
    let lower = lower_rows(&d).min(bottom.saturating_sub(y) / 2);
    let lane_rows = bottom.saturating_sub(y + lower + 1);
    y = timeline(m, c, &d, 1, y + 1, w, lane_rows) + 1;
    let left = w * 3 / 5;
    let rows = bottom.saturating_sub(y) + 1;
    ranked(m, c, &d, 1, y, left.saturating_sub(2), rows);
    c.vrule(1 + left, y, rows, Ink::Line);
    then_now(m, c, &d, 3 + left, y, w.saturating_sub(left + 2), rows);
    view_keys(c, Screen::Debrief, &[], &address(m, &d));
}

/// The narrow form: the same order, as text.
pub(super) fn draw_narrow(m: &Model<'_>, c: &mut Canvas) {
    let room = c.width().saturating_sub(2);
    c.panel(Rect::new(0, 0, c.width(), 1), Ink::Panel);
    let at = c.text(1, 0, "muster", Pen::bold(Ink::Fg));
    let at = c.text(at + 1, 0, tab(Screen::Debrief).0, Pen::bold(Ink::Fg));
    chip(m, c, at + 2, 0);
    let d = match Debrief::new(m.snapshot, m.now) {
        Yours::Known(d) => d,
        other => {
            unavailable(m, c, &other, 1, room);
            view_keys(c, Screen::Debrief, &[], Screen::Debrief.address());
            return;
        }
    };
    head(m, c, &d, 1, room);
    let bottom = c.height().saturating_sub(2);
    let mut y = sentence(m, c, &d, 1, 3, room) + 1;
    // The lanes as text: a short label and the lane's text form.
    let label = (room / 3).min(16);
    let lanes = d.lanes.len().min(usize::from(bottom.saturating_sub(y) / 4));
    if lanes > 0 || !d.health.is_empty() {
        section(
            c,
            1,
            y,
            room,
            "LANES",
            &[(&format!("{} → now", m.clock(d.since)), Pen::new(Ink::Fg3))],
        );
        y += 1;
        y = lane_rows(m, c, &d, 1, y, room, label, lanes);
        if any_unread(&d.lanes[..lanes]) {
            c.text_in(1, y, UNREAD_LEGEND, room, Pen::new(Ink::Warn));
            y += 1;
        }
        y += 1;
    }
    y = ranked(m, c, &d, 1, y, room, bottom.saturating_sub(y) / 2 + 1);
    then_now(m, c, &d, 1, y + 1, room, bottom.saturating_sub(y));
    view_keys(c, Screen::Debrief, &[], &address(m, &d));
}

/// The view's address: `@debrief?since=13:05`.
fn address(m: &Model<'_>, d: &Debrief) -> String {
    format!("{}?since={}", Screen::Debrief.address(), m.clock(d.since))
}

/// Why there is no debrief yet, in the design's quiet words.
fn unavailable(m: &Model<'_>, c: &mut Canvas, why: &Yours<Debrief>, x: u16, room: u16) {
    chip(m, c, x, 1);
    c.text_in(x, 3, "Since you left", room, Pen::bold(Ink::Fg));
    match why {
        Yours::TooOld => {
            c.text_in(x, 5, TOO_OLD, room, Pen::new(Ink::Fg3));
        }
        Yours::Failed(why) => {
            c.text_in(
                x,
                5,
                &format!("▲ the events weren't read: {why}"),
                room,
                Pen::new(Ink::Warn),
            );
        }
        Yours::NotRead | Yours::Known(_) => {
            not_yet(c, x, 5, room, "the events are read with the next poll");
        }
    }
}

/// The attention chip and how long you were away, with what came of it.
fn head(m: &Model<'_>, c: &mut Canvas, d: &Debrief, x: u16, room: u16) {
    let start = if c.width() < super::NARROW_BELOW {
        x
    } else {
        chip(m, c, x, 1) + 3
    };
    let away = short(m.now.duration_since(d.since));
    let notices = d.notices.map_or_else(
        || "notices not read".to_owned(),
        |n| format!("{} to you", counted(n, "notice")),
    );
    let cut = if d.not_read > 0 {
        format!(" · {} not read", counted(d.not_read, "task"))
    } else {
        String::new()
    };
    let text = format!(
        "since your last look {away} · {} · {notices}{cut}",
        counted(d.events(), "event")
    );
    c.text_in(
        start,
        1,
        &text,
        (x + room).saturating_sub(start),
        Pen::new(Ink::Fg2),
    );
}

/// The title, the window and how it is anchored, and the sentence; returns the row after.
fn sentence(m: &Model<'_>, c: &mut Canvas, d: &Debrief, x: u16, y: u16, room: u16) -> u16 {
    let at = c.text_in(x, y, "Since you left", room, Pen::bold(Ink::Fg));
    let anchor = match d.anchor {
        Anchor::LastRead { number } => format!("your last look: read to #{number}"),
        Anchor::NoReadPosition => {
            let days = days(HISTORY_DEFAULT);
            // `the last day`, or `the last 2 days`.
            format!(
                "no read position: the last {}",
                days.strip_prefix("1 ").unwrap_or(&days)
            )
        }
    };
    let window = format!("   {} → {} · {anchor}", m.clock(d.since), m.clock(m.now));
    c.text_in(
        at,
        y,
        &window,
        (x + room).saturating_sub(at),
        Pen::new(Ink::Fg3),
    );
    let mut y = y + 1;
    let most = if c.width() < super::NARROW_BELOW {
        4
    } else {
        2
    };
    for line in wrap(&d.sentence, room).into_iter().take(most) {
        c.text_in(x, y, &line, room, Pen::new(Ink::Fg));
        y += 1;
    }
    // Wrapped: a narrow pane keeps the tasks' names.
    for line in held_events(m).iter().flat_map(|said| wrap(said, room)) {
        c.text_in(x, y, &line, room, Pen::new(Ink::Warn));
        y += 1;
    }
    y
}

/// The tasks whose events are an earlier poll's, as their read stayed busy, and the oldest
/// such read: the first three by name.
fn held_events(m: &Model<'_>) -> Option<String> {
    let Some(Answer::Answered(history)) = &m.snapshot.history else {
        return None;
    };
    let held = || history.tasks.iter().filter(|t| t.as_of.is_some());
    let oldest = held().filter_map(|t| t.as_of).min()?;
    let mut names: Vec<String> = held().take(3).map(|t| t.task.to_string()).collect();
    let more = held().count() - names.len();
    if more > 0 {
        names.push(format!("+{more} more"));
    }
    Some(format!(
        "events as of {} (the server was busy): {}",
        m.clock(oldest),
        names.join(", ")
    ))
}

/// The rows the lists under the lanes need: the ranked changes and the board.
fn lower_rows(d: &Debrief) -> u16 {
    let ranked = u16::try_from(d.ranked.len()).unwrap_or(u16::MAX).min(10) + 3;
    let progress = u16::try_from(d.progress.len()).unwrap_or(0).min(4);
    let left = ranked + if progress > 0 { progress + 3 } else { 0 };
    let right = u16::try_from(d.then_now.len()).unwrap_or(0) + 8;
    left.max(right).max(10)
}

/// The share of the window `at` is at: 0 its start, 1 its end, which is now as the graphics
/// draw it ([`DrawnAt::to`](crate::model::DrawnAt)).
fn share(m: &Model<'_>, d: &Debrief, at: Timestamp) -> f64 {
    // Your last look stands still; the last day slides with every poll.
    let start = match d.anchor {
        Anchor::LastRead { .. } => d.since,
        Anchor::NoReadPosition => {
            let read_at = match &m.snapshot.history {
                Some(Answer::Answered(history)) => history.read_at,
                _ => None,
            };
            let read_at = read_at.unwrap_or(m.snapshot.taken_at);
            m.drawn_at.start(d.since, read_at)
        }
    };
    let span = m.drawn_at.to.duration_since(start).as_secs_f64();
    if span <= 0.0 {
        return 1.0;
    }
    // What began before the window is at its left edge.
    if at <= d.since {
        return 0.0;
    }
    (at.duration_since(start).as_secs_f64() / span).clamp(0.0, 1.0)
}

/// The density, the health and you lanes, the agents' lanes, the time axis and the
/// legend, in `rows` rows from `y`; returns the row after them.
fn timeline(m: &Model<'_>, c: &mut Canvas, d: &Debrief, x: u16, y: u16, w: u16, rows: u16) -> u16 {
    let label = (w / 7).clamp(12, 26);
    let lane_x = x + label;
    let lane_w = w.saturating_sub(label + 1);
    if rows < 6 || lane_w < 20 {
        return y;
    }
    // The density: events per slice, one slice a cell.
    let cells = usize::from(lane_w);
    let mut counts = vec![0_u32; cells];
    for t in &d.times {
        let i = super::share_cell(share(m, d, *t), cells);
        counts[i] = counts[i].saturating_add(1);
    }
    let slice = SignedDuration::from_secs(
        m.drawn_at.to.duration_since(d.since).as_secs() / i64::from(lane_w.max(1)),
    );
    c.text_in(
        x,
        y + 1,
        &format!("events / {}", short(slice)),
        label,
        Pen::new(Ink::Fg3),
    );
    c.mark(Rect::new(lane_x, y, lane_w, 2), Graphic::Bars { counts });
    let mut row = y + 2;
    // The lanes and the axis and legend under them.
    let lanes = d.lanes.len().min(usize::from(rows.saturating_sub(6)));
    row = lane_rows(m, c, d, x, row, w, label, lanes);
    axis(m, c, d, lane_x, row, lane_w);
    c.text_in(lane_x, row + 1, LEGEND, lane_w, Pen::new(Ink::Fg3));
    // Beside the legend, under the agents' names, only when a lane has it.
    if any_unread(&d.lanes[..lanes]) {
        c.text_in(x, row + 1, UNREAD_LEGEND, label, Pen::new(Ink::Warn));
    }
    row + 2
}

/// What a lane's shaded part means.
const UNREAD_LEGEND: &str = "░ not read";

/// Whether any of `lanes` has a part whose notes weren't read.
fn any_unread(lanes: &[Lane]) -> bool {
    lanes
        .iter()
        .flat_map(|l| &l.held)
        .any(|h| h.unread_from.is_some())
}

/// The health lane, your lane and `lanes` of the agents' lanes, from row `y`, each
/// labelled in `label` cells; returns the row after them.
#[expect(
    clippy::too_many_arguments,
    reason = "a region's place and size, and the facts it draws"
)]
fn lane_rows(
    m: &Model<'_>,
    c: &mut Canvas,
    d: &Debrief,
    x: u16,
    y: u16,
    w: u16,
    label: u16,
    lanes: usize,
) -> u16 {
    let lane_x = x + label;
    let lane_w = w.saturating_sub(label + 1);
    let s = |at: Timestamp| share(m, d, at);
    let mut row = y;
    // Health: each check's time away from ok.
    c.text_in(x, row, "health", label, Pen::new(Ink::Fg2));
    let spans = d
        .health
        .iter()
        .map(|(from, to, level)| {
            let kind = if *level == CheckLevel::Fail {
                SpanKind::Fail
            } else {
                SpanKind::Warn
            };
            (s(*from), to.map_or(1.0, s), kind)
        })
        .collect();
    c.mark(
        Rect::new(lane_x, row, lane_w, 1),
        Graphic::Lane {
            spans,
            marks: Vec::new(),
        },
    );
    row += 1;
    // You: your last look, then each notice written to you.
    c.text_in(x, row, "you", label, Pen::new(Ink::You));
    let mut marks = vec![(0.0, LaneMark::LastLook)];
    marks.extend(d.you.iter().map(|(at, rank)| {
        let mark = if *rank == Rank::NeedsYou {
            LaneMark::OnYou
        } else {
            LaneMark::Notice
        };
        (s(*at), mark)
    }));
    c.mark(
        Rect::new(lane_x, row, lane_w, 1),
        Graphic::Lane {
            spans: Vec::new(),
            marks,
        },
    );
    row += 1;
    for lane in d.lanes.iter().take(lanes) {
        lane_row(m, c, d, lane, (x, row), label, lane_w);
        row += 1;
    }
    let hidden = d.lanes.len().saturating_sub(lanes);
    if hidden > 0 {
        c.text_in(
            x,
            row,
            &format!("+{hidden} more {}", noun(hidden, "agent", "agents")),
            label + lane_w,
            Pen::new(Ink::Fg3),
        );
        row += 1;
    }
    row
}

fn lane_row(
    m: &Model<'_>,
    c: &mut Canvas,
    d: &Debrief,
    lane: &Lane,
    (x, y): (u16, u16),
    label: u16,
    lane_w: u16,
) {
    let s = |at: Timestamp| share(m, d, at);
    c.text_in(
        x,
        y,
        &lane.agent.to_string(),
        label.saturating_sub(1),
        Pen::new(Ink::Fg),
    );
    let held = lane.held.iter().map(|h| {
        let kind = if h.lapsed {
            SpanKind::Lapsed
        } else {
            SpanKind::Held
        };
        (s(h.from), h.to.map_or(1.0, s), kind)
    });
    // Drawn over the bars: where no note mark says nothing.
    let unread = lane.held.iter().filter_map(|h| {
        h.unread_from
            .map(|at| (s(at), h.to.map_or(1.0, s), SpanKind::Unread))
    });
    let spans = held.chain(unread).collect();
    let marks = lane.marks.iter().map(|(at, mk)| (s(*at), *mk)).collect();
    c.mark(
        Rect::new(x + label, y, lane_w, 1),
        Graphic::Lane { spans, marks },
    );
}

/// The times from `since` to `until` whose clock in `tz` is a multiple of `step` seconds past
/// midnight, a day at most: the hours of the day are the reader's, whatever the zone's offset,
/// and stay so over a change of clock.
fn round_times(since: Timestamp, until: Timestamp, step: i64, tz: &TimeZone) -> Vec<Timestamp> {
    let mut out = Vec::new();
    let mut day = since.to_zoned_datetime(tz.clone()).date();
    let last = until.to_zoned_datetime(tz.clone()).date();
    while day <= last {
        let mut at = 0;
        while at < 86_400 {
            let clock = day
                .at(0, 0, 0, 0)
                .checked_add(SignedDuration::from_secs(at));
            // A time the clocks skip is shown as none; one they repeat, once.
            let found = clock.ok().and_then(|clock| {
                let time = tz.to_timestamp(clock).ok()?;
                (time.to_zoned_datetime(tz.clone()).datetime() == clock).then_some(time)
            });
            if let Some(time) = found.filter(|t| (since..=until).contains(t)) {
                out.push(time);
            }
            at += step;
        }
        let Ok(next) = day.tomorrow() else { break };
        day = next;
    }
    out
}

/// The time axis: clock times at round steps, as many as fit.
fn axis(m: &Model<'_>, c: &mut Canvas, d: &Debrief, x: u16, y: u16, w: u16) {
    const STEPS: [i64; 10] = [5, 10, 15, 30, 60, 120, 180, 360, 720, 1440];
    let span = m.drawn_at.to.duration_since(d.since).as_secs();
    let fit = i64::from(w / 10).max(1);
    let step = STEPS
        .iter()
        .map(|mins| mins * 60)
        .find(|secs| span / secs <= fit)
        .unwrap_or(86_400);
    let mut last_end = x;
    for at in round_times(d.since, m.now, step, &m.tz) {
        let cell = super::share_cell(share(m, d, at), usize::from(w));
        let col = x + u16::try_from(cell).unwrap_or(0);
        let text = m.clock(at);
        let start = col.saturating_sub(2).max(x);
        if start >= last_end && start + 5 <= x + w {
            last_end = c.text(start, y, &text, Pen::new(Ink::Fg3)) + 1;
        }
    }
}

/// The changes ranked for you, the fold, and each project's closed work; returns the
/// row after them.
fn ranked(m: &Model<'_>, c: &mut Canvas, d: &Debrief, x: u16, y: u16, w: u16, rows: u16) -> u16 {
    let last = y + rows;
    let narrow = c.width() < super::NARROW_BELOW;
    let need = if narrow { 2 } else { 1 };
    // The projects keep their rows when there is room for them and a few changes.
    let projects = if d.progress.is_empty() {
        0
    } else {
        u16::try_from(d.progress.len()).unwrap_or(u16::MAX).min(4) + 2
    };
    let projects = if rows > projects + 6 { projects } else { 0 };
    let room = rows.saturating_sub(3 + projects);
    let shown = d.ranked.len().min(usize::from(room / need));
    let total = d.ranked.len() + d.folded_total();
    let of = format!("{shown} of {total}");
    section(
        c,
        x,
        y,
        w,
        "WHAT CHANGED, RANKED FOR YOU",
        &[
            (&of, Pen::new(Ink::Fg3)),
            (" · needs you > went wrong > done > new", Pen::new(Ink::Fg3)),
        ],
    );
    let mut row = y + 1;
    if d.ranked.is_empty() {
        c.text_in(
            x,
            row,
            "nothing to rank since your last look",
            w,
            Pen::new(Ink::Fg3),
        );
        row += 1;
    }
    for ch in d.ranked.iter().take(shown) {
        row = change(m, c, ch, x, row, w, narrow);
    }
    // What didn't fit joins the fold, by what it is.
    let mut parts: Vec<String> = Vec::new();
    for rank in [Rank::NeedsYou, Rank::WentWrong, Rank::Done, Rank::New] {
        let n = d
            .ranked
            .iter()
            .skip(shown)
            .filter(|ch| ch.rank == rank)
            .count();
        if n > 0 {
            parts.push(match rank {
                Rank::NeedsYou => need_you(n),
                Rank::WentWrong => format!("{n} went wrong"),
                Rank::Done => format!("{n} closed"),
                Rank::New => format!("{n} new"),
            });
        }
    }
    parts.extend(d.folded.iter().map(|(word, n)| format!("{n} {word}")));
    let more = total - shown;
    if more > 0 && row < last {
        let text = format!("+ {more} more: {}", parts.join(", "));
        c.text_in(x, row, &text, w, Pen::new(Ink::Fg3));
        row += 1;
    }
    if !d.progress.is_empty() && row + 3 < last {
        row = project_rows(c, d, x, row, w, last);
    }
    row
}

/// One ranked change: its mark, time, subject, what happened and why it ranks there,
/// with the indigo dot while an unread notice of yours concerns it; returns the row after.
fn change(m: &Model<'_>, c: &mut Canvas, ch: &Change, x: u16, y: u16, w: u16, narrow: bool) -> u16 {
    let ink = match ch.rank {
        Rank::NeedsYou => Ink::You,
        Rank::WentWrong if ch.why == "recovered" || ch.why == "handled" => Ink::Fg2,
        Rank::WentWrong if ch.alarm => Ink::Alarm,
        Rank::WentWrong if ch.subject == "health" => Ink::Warn,
        Rank::WentWrong => Ink::Alarm,
        Rank::Done | Rank::New => Ink::Fg2,
    };
    let glyph = ch.glyph().to_string();
    let at = c.text(x, y, &glyph, Pen::new(ink));
    let at = c.text(at + 1, y, &m.clock(ch.at), Pen::new(Ink::Fg3));
    let subject_pen = if ch.rank == Rank::NeedsYou || ch.rank == Rank::Done {
        Pen::bold(Ink::Fg)
    } else {
        Pen::new(Ink::Fg)
    };
    let subject_end = c.text_in(at + 1, y, &ch.subject, 10, subject_pen);
    let dot_x = x + w.saturating_sub(1);
    let why_w = u16::try_from(width(&ch.why)).unwrap_or(0);
    let why_pen = Pen::new(if ch.rank == Rank::NeedsYou {
        Ink::You
    } else {
        Ink::Fg3
    });
    if ch.unread {
        c.text(dot_x, y, "•", Pen::bold(Ink::You));
    }
    if let Some(task) = &ch.task {
        c.hot(
            Rect::new(x, y, w, if narrow { 2 } else { 1 }),
            Target::Task(task.clone()),
        );
    }
    let what_pen = Pen::new(if ch.rank == Rank::NeedsYou {
        Ink::You
    } else {
        Ink::Fg
    });
    if narrow {
        c.text_right(dot_x.saturating_sub(1), y, &ch.why, why_pen);
        c.text_in(x + 2, y + 1, &ch.what, w.saturating_sub(2), what_pen);
        return y + 2;
    }
    let what_x = (at + 12).max(subject_end + 1);
    let why_x = dot_x.saturating_sub(why_w + 2);
    c.text_in(
        what_x,
        y,
        &ch.what,
        why_x.saturating_sub(what_x + 1),
        what_pen,
    );
    c.text(why_x, y, &ch.why, why_pen);
    y + 1
}

/// The board then and now, and what the markers elsewhere mean.
fn then_now(m: &Model<'_>, c: &mut Canvas, d: &Debrief, x: u16, y: u16, w: u16, rows: u16) {
    let last = y + rows;
    let then = format!("{} vs {}", m.clock(d.since), m.clock(m.now));
    section(c, x, y, w, "THEN → NOW", &[(&then, Pen::new(Ink::Fg3))]);
    let mut row = y + 1;
    let top = d
        .then_now
        .iter()
        .filter(|r| r.name != "closed")
        .map(|r| r.then.max(r.now))
        .max()
        .unwrap_or(1)
        .max(1);
    let name_w = 9;
    for r in &d.then_now {
        if row >= last {
            return;
        }
        let ink = if r.name == "on you" {
            Ink::You
        } else {
            Ink::Fg
        };
        c.text_in(x, row, r.name, name_w, Pen::new(ink));
        let delta = i64::try_from(r.now).unwrap_or(0) - i64::try_from(r.then).unwrap_or(0);
        let figure = format!("{:>4} → {:<4} {:>+4}", r.then, r.now, delta);
        let fw = u16::try_from(width(&figure)).unwrap_or(0);
        let bar = w.saturating_sub(name_w + fw + 2);
        if bar >= 6 && r.name != "closed" {
            let max = f64::from(u32::try_from(top).unwrap_or(u32::MAX));
            c.mark(
                Rect::new(x + name_w, row, bar, 1),
                Graphic::Bullet {
                    value: f64::from(u32::try_from(r.now).unwrap_or(u32::MAX)),
                    max,
                    marker: Some(f64::from(u32::try_from(r.then).unwrap_or(u32::MAX))),
                    tone: if r.name == "on you" {
                        Tone::You
                    } else {
                        Tone::Calm
                    },
                },
            );
        }
        c.text_right(x + w, row, &figure, Pen::new(Ink::Fg2));
        row += 1;
    }
    if row < last {
        c.text_in(x, row, "bar = now · tick = then", w, Pen::new(Ink::Fg3));
        row += 2;
    }
    if row + 3 >= last {
        return;
    }
    section(c, x, row, w, "MARKERS AND WHAT COMES LATER", &[]);
    row += 1;
    let notes = [
        (
            "• ",
            Ink::You,
            "an unread notice of yours concerns it; it clears when your read position passes it",
        ),
        (
            "",
            Ink::Fg3,
            "replay (the scrubber, [ ] and { }) waits on events by time across tasks: GET /v1/events?since= (DESIGN.md §8, item 4)",
        ),
    ];
    for (mark, ink, text) in notes {
        let at = c.text(x, row, mark, Pen::bold(ink));
        for line in wrap(text, (x + w).saturating_sub(at)) {
            if row >= last {
                return;
            }
            c.text_in(
                at,
                row,
                &line,
                (x + w).saturating_sub(at),
                Pen::new(Ink::Fg3),
            );
            row += 1;
        }
    }
}

/// Each project's closed work, before and after, from row `y`; returns the row after.
fn project_rows(c: &mut Canvas, d: &Debrief, x: u16, y: u16, w: u16, last: u16) -> u16 {
    let mut row = y;
    row += 1;
    section(
        c,
        x,
        row,
        w,
        "PROJECTS",
        &[(
            "closed when you left · closed while away · open",
            Pen::new(Ink::Fg3),
        )],
    );
    row += 1;
    for p in &d.progress {
        if row >= last {
            break;
        }
        let figure = format!("{} → {} of {}", p.then, p.now, p.total);
        let fw = u16::try_from(width(&figure)).unwrap_or(0);
        c.text_in(x, row, &p.project.to_string(), 6, Pen::bold(Ink::Fg));
        let bar = w.saturating_sub(fw + 9);
        if bar >= 6 {
            let parts = vec![
                (u32::try_from(p.then).unwrap_or(u32::MAX), Ink::Fg),
                (u32::try_from(p.now - p.then).unwrap_or(u32::MAX), Ink::Fg3),
                (
                    u32::try_from(p.total - p.now).unwrap_or(u32::MAX),
                    Ink::Panel2,
                ),
            ];
            c.mark(Rect::new(x + 7, row, bar, 1), Graphic::Stack { parts });
        }
        c.text_right(x + w, row, &figure, Pen::new(Ink::Fg2));
        row += 1;
    }
    row
}

#[cfg(test)]
mod tests {
    use jiff::tz::TimeZone;
    use jiff::{SignedDuration, Timestamp};

    use super::round_times;

    /// The clock times of the ticks from `since`, `hours` long, each `step` hours.
    fn clocks(zone: &str, since: &str, hours: i64, step: i64) -> Vec<String> {
        let tz = TimeZone::get(zone).expect("a zone");
        let since: Timestamp = since.parse().expect("a time");
        let until = since + SignedDuration::from_hours(hours);
        round_times(since, until, step * 3600, &tz)
            .into_iter()
            .map(|t| {
                t.to_zoned_datetime(tz.clone())
                    .strftime("%H:%M")
                    .to_string()
            })
            .collect()
    }

    /// In the reader's own hours, whatever their zone's offset from UTC: a multiple of the
    /// step past midnight.
    #[test]
    fn the_axis_is_marked_at_round_local_times() {
        let since = "2026-12-08T13:05:00Z";
        assert_eq!(clocks("UTC", since, 9, 3), ["15:00", "18:00", "21:00"]);
        // 18:35 in Kolkata, 5 h 30 m ahead, and 07:05 in Chicago, 6 h behind.
        assert_eq!(
            clocks("Asia/Kolkata", since, 9, 3),
            ["21:00", "00:00", "03:00"]
        );
        assert_eq!(clocks("America/Chicago", since, 13, 6), ["12:00", "18:00"]);
        assert_eq!(clocks("Asia/Kolkata", since, 48, 24), ["00:00", "00:00"]);
        // One on either end counts.
        assert_eq!(
            clocks("UTC", "2026-12-08T12:00:00Z", 6, 6),
            ["12:00", "18:00"]
        );
    }

    /// Over a change of clock they stay round; a time the clocks skip has no tick.
    #[test]
    fn the_axis_stays_round_over_a_change_of_clock() {
        // New York, 2026: 02:00 to 03:00 is skipped on March 8, 01:00 to 02:00 comes twice on
        // November 1.
        let spring = clocks("America/New_York", "2026-03-08T05:30:00Z", 6, 1);
        assert_eq!(
            spring,
            ["01:00", "03:00", "04:00", "05:00", "06:00", "07:00"]
        );
        let autumn = clocks("America/New_York", "2026-11-01T04:30:00Z", 9, 3);
        assert_eq!(autumn, ["03:00", "06:00"]);
    }
}
