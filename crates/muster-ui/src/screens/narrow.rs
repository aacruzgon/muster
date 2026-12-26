//! The overview's narrow form (wireframe 11): one column, in the wide form's reading
//! order, shorter. Below 60 columns or without kitty graphics it is text only, and it
//! is the text twin of `@overview`: what an agent reads with `rex capture`.

use muster_api::{CheckLevel, DoctorCheck};
use muster_core::AgentId;
use muster_core::doctor::{READ_LATENCY_P95, WRITE_LATENCY_P95};
use ratatui_core::layout::Rect;

use super::machines::{self, Form as MachineForm};
use super::overview::UNREAD;
use super::{
    Screen, Silent, calm_head, check_mark, chip, failing_lines, health_words, key_row, liveness,
    more_marker, more_need_you, not_yet, push_words, responder_words, section, silent_lines, team,
    unread_words, window,
};
use crate::canvas::{Canvas, List, Pen, Pixels, Target};
use crate::graphic::{Axis, Graphic, Tone};
use crate::model::{
    Attention, ComingKind, Display, Freshness, HORIZON, Model, Orchestrator, Strip, short,
};
use crate::theme::Ink;
use crate::words::span;

/// The one column: where it starts, how wide it is, and the last row it may use.
#[derive(Debug, Clone, Copy)]
struct Column {
    x: u16,
    room: u16,
    last: u16,
}

impl Column {
    const fn end(self) -> u16 {
        self.x + self.room
    }
}

pub(super) fn draw(m: &Model<'_>, c: &mut Canvas) {
    let col = Column {
        x: 1,
        room: c.width().saturating_sub(2),
        last: c.height().saturating_sub(2),
    };
    chrome(m, c, col);
    let mut y = stale(m, c, col, 3);
    y = needs_you(m, c, col, y);
    // What the agents leave room for: the machines, the horizon and the vitals.
    let under = under_agents(m, &mut c.scratch(), col, 0);
    let rows = (col.last + 1).saturating_sub(y + under);
    y = agents(m, c, col, y, rows);
    y = under_agents(m, c, col, y);
    y = watching(m, c, col, y);
    let rows = since_you_left(m, c, col, y);
    board(m, c, col, y + 2 + rows);
    key_row(c, Screen::Narrow, false);
}

/// The machines, the horizon and the vitals, which keep their place under the agents;
/// returns the row after them.
fn under_agents(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16) -> u16 {
    let y = machine_rows(m, c, col, y);
    let y = horizon(m, c, col, y);
    vitals(m, c, col, y)
}

/// The strips the list keeps on a pane too short for what is under it.
const LEAST_STRIPS: usize = 3;

/// The machines, two rows each, and the gap under them; nothing where the server has no
/// list to give.
fn machine_rows(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16) -> u16 {
    if machines::column_rows(m, MachineForm::Short) == 0 {
        return y;
    }
    machines::column(m, c, col.x, y, col.room, MachineForm::Short) + 1
}

/// The tab row and the attention line, folded into two short rows.
fn chrome(m: &Model<'_>, c: &mut Canvas, col: Column) {
    let Column { x, .. } = col;
    c.panel(Rect::new(0, 0, c.width(), 1), Ink::Panel);
    let (dot, state, ink) = liveness(m);
    let clock = m.clock(m.now);
    let need = |parts: &[&str]| {
        parts
            .iter()
            .map(|p| u16::try_from(crate::canvas::width(p)).unwrap_or(u16::MAX))
            .sum::<u16>()
            + u16::try_from(parts.len()).unwrap_or(0)
    };
    // A silent orchestrator's chip is long. Where it would take from the liveness,
    // the name gives way, and then the clock before the words.
    let silent = Silent::now(m).is_some();
    let named = x + 8;
    let keep_name = !silent || {
        let chip_width = chip(m, &mut c.scratch(), 0, 0);
        named + chip_width + 1 + need(&[dot, &state, &clock]) <= col.end()
    };
    if keep_name {
        c.text(x, 0, "muster", Pen::bold(Ink::Fg));
    }
    let taken = chip(m, c, if keep_name { named } else { x }, 0) + 1;
    // The right end gives way to the chip: the words first, then the clock; the dot,
    // which says live or not, goes last.
    let room = col.end().saturating_sub(taken);
    let mut right = col.end();
    if need(&[dot, &state, &clock]) <= room {
        right = c
            .text_right(right, 0, &clock, Pen::new(Ink::Fg))
            .saturating_sub(1);
        right = c.text_right(right, 0, &state, Pen::new(ink));
    } else if silent && need(&[dot, &state]) <= room {
        right = c.text_right(right, 0, &state, Pen::new(ink));
    } else if need(&[dot, &clock]) <= room {
        right = c
            .text_right(right, 0, &clock, Pen::new(Ink::Fg))
            .saturating_sub(1);
    }
    if need(&[dot]) <= room {
        c.text_right(right, 0, dot, Pen::new(ink));
    }
    let k = m.counts;
    let at = c.spans(
        x,
        1,
        &[
            (&format!("{} working", k.working), Pen::new(Ink::Fg)),
            (" · ", Pen::new(Ink::Fg3)),
            (&format!("ready {}", m.ready()), Pen::new(Ink::Fg)),
            (" · ", Pen::new(Ink::Fg3)),
            (&format!("blocked {}", k.blocked), Pen::new(Ink::Fg)),
            (" · health ", Pen::new(Ink::Fg3)),
        ],
    );
    health_words(m, c, at, 1);
}

/// The cannot-vouch lines, when the answers are old or failed.
fn stale(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16) -> u16 {
    let Freshness::CannotVouch { why, last_good } = &m.freshness else {
        return y;
    };
    let head = format!("● can't confirm: {why}");
    c.text_in(col.x, y, &head, col.room, Pen::bold(Ink::Alarm));
    let then = last_good.map_or_else(
        || "no good answer yet".to_owned(),
        |at| format!("  last good {} · what follows is from then", m.clock(at)),
    );
    c.text_in(col.x, y + 1, &then, col.room, Pen::new(Ink::Fg2));
    y + 3
}

fn needs_you(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16) -> u16 {
    let Column { x, room, .. } = col;
    if m.needs_you.is_empty() {
        // As in the wide form: without a fresh answer, the calm is only that of the
        // last good one.
        let (head, ink) = calm_head(m);
        c.text_in(x, y, &head, room, Pen::bold(ink));
        // The failing checks only of a fresh answer, as in the wide form: when it
        // can't vouch, the stale lines above say why.
        let y = if matches!(m.freshness, Freshness::Live { .. }) {
            failing_lines(m, c, x, y + 1, room, 3)
        } else {
            y + 1
        };
        let y = silent_lines(m, c, x, y, room);
        let receipt = "0 blocked on a person · 0 questions for you";
        c.text_in(x, y, receipt, room, Pen::new(Ink::Fg3));
        return y + 2;
    }
    let n = m.needs_you.len().to_string();
    section(c, x, y, room, "NEEDS YOU", &[(&n, Pen::new(Ink::You))]);
    let mut y = y + 1;
    // Three rows each and a blank between; where they don't all fit, the first and those that
    // leave a row to count the rest.
    let rows = usize::from((col.last + 1).saturating_sub(y));
    let total = m.needs_you.len();
    let shown = if total * 4 - 1 <= rows {
        total
    } else {
        (rows.saturating_sub(1) / 4).clamp(1, total)
    };
    for item in &m.needs_you[..shown] {
        let at = c.spans(
            x,
            y,
            &[
                ("◆ ", Pen::new(Ink::You)),
                (&item.id.to_string(), Pen::bold(Ink::Fg)),
                (
                    &match &item.step {
                        Some(step) => format!(" asks you at {}", step.badge()),
                        None if item.questions.is_empty() => " blocked on you".to_owned(),
                        None => " asks you".to_owned(),
                    },
                    Pen::new(Ink::You),
                ),
            ],
        );
        let age = m.ago(item.since);
        c.text_right(col.end().max(at + 6), y, &age, Pen::new(Ink::You));
        c.text_in(x + 2, y + 1, &item.asked(), room - 2, Pen::new(Ink::Fg));
        // One that holds nothing, as read in this poll, shows its title instead.
        let nothing = item.holding.as_ref().is_some_and(Vec::is_empty)
            && !m.snapshot.busy_notes.contains_key(&item.id);
        let holds = if nothing {
            item.title.clone()
        } else {
            format!("holds {}", m.holding_words(item, "none"))
        };
        c.text_in(x + 2, y + 2, &holds, room - 2, Pen::new(Ink::Fg2));
        c.hot(Rect::new(x, y, room, 3), Target::Task(item.id.clone()));
        y += 4;
    }
    if shown < total {
        more_need_you(c, x, y, room, total - shown);
        y += 2;
    }
    y
}

/// The agents, in at most `rows` rows: their head, a strip each and the first
/// responder, or with several current orchestrators a line for each. When the strips
/// don't fit, the list scrolls, as in the wide form.
fn agents(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16, rows: u16) -> u16 {
    let top = y;
    let total = m.strips.len();
    let n = total.to_string();
    section(c, col.x, y, col.room, "AGENTS", &[(&n, Pen::new(Ink::Fg3))]);
    let mut y = y + 1;
    let several = m.team.several();
    let lines = several.as_ref().map_or(1, Vec::len);
    // Apart from the strips: the head, those lines and the blank under them.
    let apart = u16::try_from(lines + 2).unwrap_or(u16::MAX);
    let shown = window(
        total,
        2,
        rows.saturating_sub(apart),
        2,
        LEAST_STRIPS,
        c.agents_from(),
    );
    let scrolls = shown.len() < total;
    if scrolls {
        more_marker(c, col.x, y, col.room, shown.start, true);
        y += 1;
    }
    for s in m.strips.iter().take(shown.end).skip(shown.start) {
        strip(m, c, col, y, s);
        y += 2;
    }
    if scrolls {
        more_marker(c, col.x, y, col.room, total - shown.end, false);
        y += 1;
    }
    if let Some(current) = several {
        for o in current {
            orchestrator(m, c, col, y, o);
            y += 1;
        }
        y -= 1;
    } else {
        let at = c.text(col.x, y, "first responder ", Pen::new(Ink::Fg3));
        let (responder, ink) = responder_words(m, true);
        let end = asked(
            m,
            c,
            team::named_first(m),
            at + cells(&responder),
            col.end(),
            y,
        );
        c.text_in(at, y, &responder, end.saturating_sub(at), Pen::new(ink));
    }
    c.drew_agents(List {
        area: Rect::new(col.x, top, col.room, (y + 1).saturating_sub(top)),
        first: u16::try_from(shown.start).unwrap_or(u16::MAX),
        most: u16::try_from(total - shown.len()).unwrap_or(u16::MAX),
    });
    y + 2
}

/// The questions that wait on `agent`, at the right end of its line, with their tasks where
/// there is room from `left`; returns where what is before them ends.
fn asked(
    m: &Model<'_>,
    c: &mut Canvas,
    agent: Option<&AgentId>,
    left: u16,
    right: u16,
    y: u16,
) -> u16 {
    let Some(asked) = agent.and_then(|a| m.asked.get(a)) else {
        return right;
    };
    let words = team::asked_words(asked, right.saturating_sub(left + 1));
    let start = c.text_right(right, y, &words, Pen::bold(Ink::Agent));
    start.saturating_sub(1)
}

/// `orchestrator orchestrator build-box ops web · 3m`: a current orchestrator's name
/// without its machine, the machine, its projects and how long ago it was seen. Where
/// it doesn't all fit, the projects and the machine are cut, then the age goes.
fn orchestrator(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16, o: &Orchestrator) {
    let at = c.text(col.x, y, "orchestrator ", Pen::new(Ink::Fg3));
    let name = o.member.agent.name();
    let (second, projects) = team::answers(o);
    let mark = if second { " 2nd" } else { "" };
    let about = format!(" {} {}{mark}", o.member.agent.machine(), projects.join(" "));
    let age = format!(" · {}", team::age(m, &o.member));
    let right = asked(m, c, Some(&o.member.agent), at + cells(name), col.end(), y);
    let room = right.saturating_sub(at);
    let age = if cells(name).saturating_add(cells(&age)) <= room {
        age
    } else {
        String::new()
    };
    let end = right.saturating_sub(cells(&age));
    let pen = Pen::new(team::ink(m, o));
    let next = c.text_in(at, y, name, end.saturating_sub(at), pen);
    let next = c.text_in(
        next,
        y,
        &about,
        end.saturating_sub(next),
        Pen::new(Ink::Fg2),
    );
    c.text(next, y, &age, Pen::new(Ink::Fg2));
}

fn cells(text: &str) -> u16 {
    u16::try_from(crate::canvas::width(text)).unwrap_or(u16::MAX)
}

/// Where a narrow strip's lease bar starts.
const fn bar_x_for(col: Column) -> u16 {
    col.end().saturating_sub(10)
}

/// A strip in two lines: no machine prefix, a four-cell lease bar.
fn strip(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16, s: &Strip) {
    let Column { x, room, .. } = col;
    let (tone, ink) = match s.attention {
        Attention::Expired => (Tone::Alarm, Ink::Alarm),
        Attention::LeaseEnding | Attention::Quiet => (Tone::Warn, Ink::Warn),
        Attention::None | Attention::Waiting => (Tone::Calm, Ink::Fg),
    };
    c.text(x, y, "◑", Pen::new(Ink::Fg2));
    // Unread: a bold name and a dot after it, as in the wide form.
    let name_room = 16.min(bar_x_for(col).saturating_sub(x + 3));
    if s.unread {
        let at = c.text_in(
            x + 2,
            y,
            s.agent.name(),
            name_room.saturating_sub(2),
            Pen::bold(Ink::Fg),
        );
        c.text_in(at + 1, y, UNREAD, 1, Pen::bold(Ink::Fg));
    } else {
        c.text_in(x + 2, y, s.agent.name(), name_room, Pen::new(Ink::Fg));
    }
    let left = s.lease_until.duration_since(m.now);
    let bar_x = bar_x_for(col);
    // The task's id where it fits before the lease bar; the strip's second line and a
    // click say which task it is where it doesn't.
    c.text_in(
        x + 19,
        y,
        &s.task.to_string(),
        bar_x.saturating_sub(x + 20).min(9),
        Pen::new(Ink::Fg2),
    );
    c.mark(Rect::new(bar_x, y, 4, 1), m.ring(s.lease, left, tone));
    let label = if left.is_negative() {
        format!("-{}", short(left.abs()))
    } else {
        short(left)
    };
    let label_ink = if tone == Tone::Calm { Ink::Fg2 } else { ink };
    c.text(bar_x + 5, y, &label, Pen::new(label_ink));
    let held = short(m.now.duration_since(s.claimed_at));
    let second = match s.attention {
        Attention::Expired => "lease expired".to_owned(),
        Attention::LeaseEnding => format!("working {held} · lease ending"),
        Attention::Waiting if let Some(gate) = &s.gate => {
            let words = gate.waiting_in(usize::MAX);
            format!("{words} · {}", crate::runs::at_for(m, gate))
        }
        // A wait past its limit is quiet, and says what it waits for.
        Attention::Quiet | Attention::Waiting if let Some(w) = s.waiting => {
            format!("{} · {}", w.words(), m.ago(w.since))
        }
        Attention::Waiting => String::new(),
        Attention::Quiet => format!("quiet {}", short(s.silence().unwrap_or_default())),
        Attention::None => s.notes.last().map_or_else(
            || format!("working {held}"),
            |n| format!("working {held} · note {}", m.ago(n.created_at)),
        ),
    };
    // Notes from an earlier poll, or none read: said first, so it is never cut.
    let busy = m.busy_notes(&s.task, true);
    // Beside those words, a lease about to end drops how long it has worked, to stay in.
    let second = if busy.is_some() && s.attention == Attention::LeaseEnding {
        "lease ending".to_owned()
    } else {
        second
    };
    let second_ink = match s.attention {
        // The alarm outranks the warning that the notes are old.
        Attention::Expired => Ink::Alarm,
        _ if busy.is_some() => Ink::Warn,
        Attention::None | Attention::Waiting => Ink::Fg2,
        _ => ink,
    };
    let second = match busy {
        Some(said) if second.is_empty() => said,
        Some(said) => format!("{said} · {second}"),
        None => second,
    };
    c.text_in(x + 2, y + 1, &second, room - 2, Pen::new(second_ink));
    c.hot(Rect::new(x, y, room, 2), Target::Agent(s.agent.clone()));
}

/// Which agents wrote since the human last read them, by this machine's read
/// positions; a PNG has none, and says so. The claims this poll didn't read the notes of
/// are counted, never called read. Returns the rows under the heading.
fn since_you_left(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16) -> u16 {
    section(c, col.x, y, col.room, "SINCE YOU LEFT", &[]);
    if !m.reads_known {
        not_yet(c, col.x, y + 1, col.room, "kept by the live view");
        return 1;
    }
    let unread: Vec<&str> = m
        .strips
        .iter()
        .filter(|s| s.unread)
        .map(|s| s.agent.name())
        .collect();
    let skipped = m
        .strips
        .iter()
        .filter(|s| !s.unread && m.snapshot.busy_notes.contains_key(&s.task))
        .count();
    let skipped_words = format!("notes: {skipped} not read (server busy)");
    if unread.is_empty() {
        let (words, ink) = if skipped > 0 {
            (skipped_words.as_str(), Ink::Warn)
        } else {
            ("no note you haven't read", Ink::Fg3)
        };
        c.text_in(col.x, y + 1, words, col.room, Pen::new(ink));
        return 1;
    }
    let at = c.text_in(
        col.x,
        y + 1,
        &format!("{UNREAD} {} unread: ", unread.len()),
        col.room,
        Pen::bold(Ink::Fg),
    );
    c.text_in(
        at,
        y + 1,
        &unread.join(", "),
        col.end().saturating_sub(at),
        Pen::new(Ink::Fg2),
    );
    if skipped == 0 {
        return 1;
    }
    c.text_in(col.x, y + 2, &skipped_words, col.room, Pen::new(Ink::Warn));
    2
}

fn horizon(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16) -> u16 {
    section(c, col.x, y, col.room, "HORIZON", &[]);
    let mut y = y + 1;
    for h in m.horizon.iter().take(4) {
        let ink = match h.kind {
            ComingKind::You => Ink::You,
            ComingKind::Warn => Ink::Warn,
            ComingKind::Plain => Ink::Fg,
        };
        let when = if h.at == m.now {
            "now  ".to_owned()
        } else {
            m.clock(h.at)
        };
        let at = c.text(col.x, y, &format!("{when:<6} "), Pen::new(Ink::Fg3));
        c.text_in(at, y, &h.what, col.end().saturating_sub(at), Pen::new(ink));
        y += 1;
    }
    if m.horizon.is_empty() {
        c.text(
            col.x,
            y,
            &format!("nothing known in the next {}", span(HORIZON)),
            Pen::new(Ink::Fg3),
        );
        y += 1;
    }
    y + 1
}

/// A vital's label, value, limit, limit in words, and samples.
type VitalRow<'a> = (&'a str, Option<f64>, f64, &'a str, Vec<f64>);

fn vitals(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16) -> u16 {
    let Column { x, room, .. } = col;
    // As text there are no dashes to name: each line says its limit.
    let legend = match c.pixels() {
        Pixels::Drawn => "gray = normal · dashed = limit",
        Pixels::TextOnly => "gray = normal",
    };
    section(c, x, y, room, "VITALS", &[(legend, Pen::new(Ink::Fg3))]);
    let mut y = y + 1;
    let v = &m.vitals;
    let read = format!("ms ≤ {}", READ_LATENCY_P95.as_millis());
    let write = format!("ms ≤ {}", WRITE_LATENCY_P95.as_millis());
    let rows: [VitalRow<'_>; 2] = [
        (
            "read p95",
            v.read_p95_ms,
            READ_LATENCY_P95.as_millis_f64(),
            &read,
            m.samples.iter().filter_map(|s| s.read_p95_ms).collect(),
        ),
        (
            "write p95",
            v.write_p95_ms,
            WRITE_LATENCY_P95.as_millis_f64(),
            &write,
            m.samples.iter().filter_map(|s| s.write_p95_ms).collect(),
        ),
    ];
    for (label, value, limit, unit, values) in rows {
        let top = values.iter().copied().fold(limit * 1.25, f64::max);
        let over = value.is_some_and(|v| v > limit);
        c.mark(
            Rect::new(x, y, 8, 1),
            Graphic::Spark {
                values,
                top: Some(top),
                band: Some((0.0, limit)),
                target: Some(limit),
                // Too small for a label: the line beside it says the limit.
                label: None,
                tone: if over { Tone::Warn } else { Tone::Calm },
                axis: Axis::Samples,
            },
        );
        if let Some(val) = value {
            let ink = if val > limit { Ink::Warn } else { Ink::Fg };
            let text = format!("{label} {val:.0} {unit}");
            c.text_in(x + 10, y, &text, room - 10, Pen::new(ink));
        } else {
            let at = c.text(x + 10, y, &format!("{label} "), Pen::new(Ink::Fg2));
            not_yet(c, at, y, col.end().saturating_sub(at), "");
        }
        y += 1;
    }
    y + 1
}

fn watching(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16) -> u16 {
    section(c, col.x, y, col.room, "WATCHING FOR YOU", &[]);
    let y = y + 1;
    let (answers, ink) = match &m.freshness {
        Freshness::Live { age } => (format!("answers {}", short(*age)), Ink::Fg),
        Freshness::CannotVouch { .. } => ("answers stale".to_owned(), Ink::Alarm),
    };
    let at = c.spans(
        col.x,
        y,
        &[
            (&answers, Pen::new(ink)),
            (" · health watch ", Pen::new(Ink::Fg2)),
        ],
    );
    if let Some(ch) = m.check(DoctorCheck::HealthWatch) {
        let (mark, ink) = check_mark(ch.level);
        let ink = if ch.level == CheckLevel::Ok {
            Ink::Fg
        } else {
            ink
        };
        c.text(at, y, mark, Pen::new(ink));
    } else {
        c.text(at, y, "n/a", Pen::new(Ink::Fg3));
    }
    let y = y + 1;
    let (push, push_ink) = push_words(m, true);
    let (inbox, inbox_ink) = unread_words(m, true);
    c.spans(
        col.x,
        y,
        &[
            ("push ", Pen::new(Ink::Fg2)),
            (&push, Pen::new(push_ink)),
            (" · inbox ", Pen::new(Ink::Fg2)),
            (&inbox, Pen::new(inbox_ink)),
        ],
    );
    y + 2
}

fn board(m: &Model<'_>, c: &mut Canvas, col: Column, y: u16) {
    section(c, col.x, y, col.room, "BOARD", &[]);
    for (y, row) in (y + 1..col.last).zip(&m.board) {
        c.text_in(col.x, y, row.project.as_str(), 6, Pen::bold(Ink::Fg));
        let closed = row.count(Display::Closed);
        let label = format!("{closed}/{}", row.total());
        let label_w = u16::try_from(label.len()).unwrap_or(9);
        let bar_w = col.room.saturating_sub(8 + label_w + 1);
        c.mark(
            Rect::new(col.x + 7, y, bar_w, 1),
            Graphic::Stack {
                parts: vec![(closed, Ink::Fg3), (row.total() - closed, Ink::Line)],
            },
        );
        c.text_right(col.end(), y, &label, Pen::new(Ink::Fg2));
    }
}

#[cfg(test)]
mod tests {
    use jiff::tz::TimeZone;

    use super::draw;
    use crate::canvas::{Canvas, Pixels};
    use crate::graphic::{Graphic, Tone};
    use crate::model::Model;
    use crate::snapshot::Snapshot;
    use crate::theme::{Mode, Theme};

    /// The narrow form's sparklines, drawn: a read over its 50 ms limit is inside its
    /// chart and in the warn colour, as the overview's are, and the write within its
    /// limit stays calm.
    #[test]
    fn a_narrow_sparkline_over_its_limit_keeps_it_inside_and_turns_warn() {
        let mut s: Snapshot =
            serde_json::from_str(include_str!("../../tests/fixtures/needs-you.json"))
                .expect("the fixture");
        let n = s.samples.len();
        for sample in &mut s.samples[n - 3..] {
            sample.read_p95_ms = Some(240.0);
        }
        let mut m = Model::new(&s, s.taken_at, TimeZone::UTC);
        m.vitals.read_p95_ms = Some(240.0);
        let mut c = Canvas::new(80, 60, Theme::new(Mode::Dark), Pixels::Drawn);
        draw(&m, &mut c);
        let sparks: Vec<_> = c
            .finish()
            .marks
            .into_iter()
            .filter_map(|mark| match mark.graphic {
                Graphic::Spark {
                    values,
                    top,
                    target,
                    tone,
                    ..
                } => Some((target, values, top, tone)),
                _ => None,
            })
            .collect();
        let read = sparks
            .iter()
            .find(|(t, ..)| *t == Some(50.0))
            .expect("the read chart");
        assert_eq!(read.3, Tone::Warn);
        assert!(
            read.2.is_some_and(|top| top >= 240.0),
            "the scale {:?} cuts the value off",
            read.2
        );
        let write = sparks
            .iter()
            .find(|(t, ..)| *t == Some(100.0))
            .expect("the write chart");
        assert_eq!(write.3, Tone::Calm);
    }
}

#[cfg(test)]
mod legend {
    use jiff::tz::TimeZone;

    use crate::canvas::{Canvas, Pixels};
    use crate::model::Model;
    use crate::screens::{self, Screen};
    use crate::snapshot::Snapshot;
    use crate::theme::{Mode, Theme};

    /// The VITALS heading's line, for `screen` drawn `cols` wide with `pixels`.
    fn vitals_line(screen: Screen, cols: u16, pixels: Pixels) -> String {
        let s: Snapshot = serde_json::from_str(include_str!("../../tests/fixtures/needs-you.json"))
            .expect("the fixture");
        let m = Model::new(&s, s.taken_at, TimeZone::UTC);
        let mut c = Canvas::new(cols, 80, Theme::new(Mode::Dark), pixels);
        screens::draw(screen, &m, &mut c);
        let f = c.finish();
        (0..f.cells.area.height)
            .map(|y| {
                (0..f.cells.area.width)
                    .map(|x| f.cells[(x, y)].symbol())
                    .collect::<String>()
            })
            .find(|line| line.contains("VITALS"))
            .expect("a VITALS heading")
    }

    /// The legend names the dashes only where they are drawn: as text, the bars have
    /// none and each line says its limit.
    #[test]
    fn the_vitals_legend_names_the_dashes_only_where_they_are_drawn() {
        for (screen, cols) in [
            (Screen::Narrow, 80),
            (Screen::Overview, 80),
            (Screen::Overview, 200),
        ] {
            let drawn = vitals_line(screen, cols, Pixels::Drawn);
            let text = vitals_line(screen, cols, Pixels::TextOnly);
            assert!(
                drawn.contains("dashed = limit"),
                "{screen:?} {cols}: {drawn}"
            );
            assert!(text.contains("gray = "), "{screen:?} {cols}: {text}");
            assert!(!text.contains("dashed"), "{screen:?} {cols}: {text}");
        }
    }
}
