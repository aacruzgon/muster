//! The inbox and the attention model (wireframe 07): how what Muster recorded became
//! what reached you. The funnel, your attention budget, the rule for each kind of notice,
//! your inbox with each notice's tier and why, every inbox's unread count, and what is
//! scheduled to come back. Read-only: nothing here marks a notice read (DESIGN.md,
//! section 7). What is design and not built is said where it is drawn: shelving, the
//! rules' first-to routing, and delivery by tier (the tiers are computed here, and
//! nothing is pushed, held or shelved by them).

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model"
)]

use muster_core::INBOX_PAGE;
use ratatui_core::layout::Rect;

use super::{Screen, TOO_OLD, chip, keys_and_address, not_yet, section, tab_row, wrap};
use crate::attention::{
    Attention, FLOOD_OVER, INTERRUPT_BUDGET, Item, MIX_TARGET, Rule, Tier, rules,
};
use crate::canvas::{Canvas, Pen, Target, width};
use crate::graphic::{Graphic, Tone};
use crate::model::{Model, Yours};
use crate::theme::Ink;
use crate::words::{counted, counted_rounded, noun};

const KEYS: [(&str, &str); 6] = [
    ("1", "overview"),
    ("5", "health"),
    ("6", "debrief"),
    ("t", "text form"),
    ("r", "read now"),
    ("q", "quit"),
];

pub(super) fn draw(m: &Model<'_>, c: &mut Canvas) {
    tab_row(m, c, Screen::Inbox);
    let a = match Attention::new(m) {
        Yours::Known(a) => a,
        other => {
            unavailable(m, c, &other, 1, c.width().saturating_sub(2));
            keys_and_address(c, &KEYS, Screen::Inbox.address());
            return;
        }
    };
    status_line(m, c, &a);
    let w = c.width().saturating_sub(2);
    let bottom = c.height().saturating_sub(2);
    let left = w * 2 / 3;
    let right_x = 3 + left;
    let right_w = w.saturating_sub(left + 2);
    let mut y = 3;
    let top = funnel(m, c, &a, 1, y, left.saturating_sub(2));
    let budget_end = budget(c, &a, right_x, y, right_w);
    y = top.max(budget_end) + 1;
    let inbox_least = 8;
    let rules_room = bottom.saturating_sub(y + inbox_least);
    let rules_end = rules_table(c, 1, y, left.saturating_sub(2), rules_room);
    let every_end = every_inbox(m, c, &a, right_x, y, right_w, bottom);
    c.vrule(1 + left, y, bottom.saturating_sub(y) + 1, Ink::Line);
    let y2 = rules_end + 1;
    inbox(
        m,
        c,
        &a,
        1,
        y2,
        left.saturating_sub(2),
        bottom.saturating_sub(y2) + 1,
    );
    shelved(m, c, &a, right_x, every_end + 1, right_w, bottom);
    keys_and_address(c, &KEYS, Screen::Inbox.address());
}

/// The narrow form: your inbox first, then the budget, the funnel, the rules and every
/// inbox, as text.
pub(super) fn draw_narrow(m: &Model<'_>, c: &mut Canvas) {
    let room = c.width().saturating_sub(2);
    c.panel(Rect::new(0, 0, c.width(), 1), Ink::Panel);
    let at = c.text(1, 0, "muster", Pen::bold(Ink::Fg));
    let at = c.text(at + 1, 0, "4 Inbox", Pen::bold(Ink::Fg));
    chip(m, c, at + 2, 0);
    let keys = [("1", "overview"), ("6", "debrief"), ("q", "quit")];
    let a = match Attention::new(m) {
        Yours::Known(a) => a,
        other => {
            unavailable(m, c, &other, 1, room);
            keys_and_address(c, &keys, Screen::Inbox.address());
            return;
        }
    };
    let bottom = c.height().saturating_sub(2);
    let budget = format!(
        "interrupts this hour {} of {INTERRUPT_BUDGET} · queued {}",
        a.interrupts_hour, a.queued
    );
    c.text_in(1, 1, &budget, room, Pen::new(Ink::Fg2));
    let y = silent_rows(c, &a, 1, 2, room);
    let mut y = inbox(m, c, &a, 1, y, room, bottom.saturating_sub(y) / 2) + 1;
    if y + 2 < bottom {
        section(
            c,
            1,
            y,
            room,
            "FUNNEL",
            &[("since your last look", Pen::new(Ink::Fg3))],
        );
        c.text_in(1, y + 1, &funnel_words(&a), room, Pen::new(Ink::Fg));
        y += 3;
    }
    if y + 3 < bottom {
        section(
            c,
            1,
            y,
            room,
            "RULES",
            &[("kind → tier (computed, not applied)", Pen::new(Ink::Fg3))],
        );
        y += 1;
        for r in rules().iter().filter(|r| !r.later) {
            if y >= bottom {
                break;
            }
            let at = c.text(1, y, &format!("{} ", r.glyph), Pen::new(glyph_ink(r)));
            let tier = r.tier.name();
            let tw = u16::try_from(width(tier)).unwrap_or(0);
            c.text_in(
                at,
                y,
                r.kind,
                room.saturating_sub(tw + 3),
                Pen::new(Ink::Fg),
            );
            c.text_right(1 + room, y, tier, tier_pen(r.tier));
            y += 1;
        }
        y += 1;
    }
    if y + 2 < bottom {
        every_inbox(m, c, &a, 1, y, room, bottom);
    }
    keys_and_address(c, &keys, Screen::Inbox.address());
}

/// The interrupts that hold of the UI's own rule: the silent orchestrator, or each
/// project whose orchestrator is.
fn interrupts(a: &Attention) -> Vec<String> {
    a.silent
        .iter()
        .chain(&a.quiet_projects)
        .map(|i| format!("● {i}"))
        .collect()
}

/// The narrow form's interrupts from row `y`, a row each and at most [`SILENT_ROWS`], or
/// that shelving isn't built where none holds; returns the row after.
fn silent_rows(c: &mut Canvas, a: &Attention, x: u16, y: u16, w: u16) -> u16 {
    let mut lines = interrupts(a);
    if lines.is_empty() {
        c.text_in(x, y, SHELVING, w, Pen::new(Ink::Fg3));
        return y + 1;
    }
    if lines.len() > SILENT_ROWS {
        let rest = lines.len() - (SILENT_ROWS - 1);
        lines.truncate(SILENT_ROWS - 1);
        lines.push(format!(
            "● +{rest} more {} silent",
            noun(rest, "project", "projects")
        ));
    }
    let mut row = y;
    for line in lines {
        c.text_in(x, row, &line, w, Pen::bold(Ink::Alarm));
        row += 1;
    }
    row
}

/// The most rows the narrow form gives to silent orchestrators, above your inbox.
const SILENT_ROWS: usize = 3;

fn unavailable(m: &Model<'_>, c: &mut Canvas, why: &Yours<Attention>, x: u16, room: u16) {
    chip(m, c, x, 1);
    section(c, x, 3, room, "YOUR INBOX", &[]);
    match why {
        Yours::TooOld => {
            c.text_in(x, 4, TOO_OLD, room, Pen::new(Ink::Fg3));
        }
        Yours::Failed(why) => {
            c.text_in(
                x,
                4,
                &format!("▲ not read: {why}"),
                room,
                Pen::new(Ink::Warn),
            );
        }
        Yours::NotRead | Yours::Known(_) => {
            not_yet(c, x, 4, room, "your inbox is read with the next poll");
        }
    }
}

/// `interrupts this hour 1 of 4 · queued 2 · shelving: not built`: the counts are of the
/// tiers, computed, and shelving isn't built, so no count of it is shown.
fn budget_words(a: &Attention) -> String {
    format!(
        "interrupts this hour {} of {INTERRUPT_BUDGET} · queued {} · {SHELVING}",
        a.interrupts_hour, a.queued
    )
}

/// What the status line says of shelving, which isn't built: no count of it is drawn.
const SHELVING: &str = "shelving: not built";

/// The chip, the silent orchestrator before anything a narrow pane may cut, the budget's
/// counts and where notices are pushed.
fn status_line(m: &Model<'_>, c: &mut Canvas, a: &Attention) {
    let mut x = chip(m, c, 1, 1) + 3;
    let alarms = interrupts(a);
    if !alarms.is_empty() {
        let room = c.width().saturating_sub(x);
        x = c.text_in(x, 1, &alarms.join("  "), room, Pen::bold(Ink::Alarm)) + 4;
    }
    let x = c.text(x, 1, &budget_words(a), Pen::new(Ink::Fg2));
    let push = a.push.as_deref().map_or_else(
        || "push: none · notices wait in your inbox".to_owned(),
        |p| format!("push: {p}"),
    );
    c.text(x + 4, 1, &push, Pen::new(Ink::Fg3));
}

/// The funnel's stages: each figure, its name and what it means.
fn stages(a: &Attention) -> [(Option<usize>, &'static str, &'static str, Ink); 4] {
    [
        (
            a.funnel.events,
            noun(a.funnel.events.unwrap_or(0), "event", "events"),
            "Muster recorded",
            Ink::Panel2,
        ),
        (
            a.funnel.notices,
            noun(a.funnel.notices.unwrap_or(0), "notice", "notices"),
            "written to you",
            Ink::Line2,
        ),
        (
            Some(a.funnel.queued),
            "queued",
            "tier · not applied",
            Ink::You,
        ),
        (
            Some(a.funnel.interrupts),
            noun(a.funnel.interrupts, "interrupt", "interrupts"),
            "tier · not applied",
            Ink::You,
        ),
    ]
}

/// `214 events → 9 notices → 2 queued → 1 interrupt`.
fn funnel_words(a: &Attention) -> String {
    stages(a)
        .iter()
        .map(|(n, name, _, _)| match n {
            Some(n) => format!("{n} {name}"),
            None => format!("? {name}"),
        })
        .collect::<Vec<_>>()
        .join(" → ")
}

/// The funnel from events to interrupts, since your last look; returns the row after.
fn funnel(_m: &Model<'_>, c: &mut Canvas, a: &Attention, x: u16, y: u16, w: u16) -> u16 {
    let written = a.written.map_or_else(
        || "notices to every inbox: not available yet".to_owned(),
        |n| {
            format!(
                "{} to every inbox since musterd started",
                counted_rounded(n, "notice", "notices")
            )
        },
    );
    let tag = "tiers not applied";
    let mut title = "SINCE YOUR LAST LOOK: FROM EVENTS TO YOUR ATTENTION";
    if width(title) + 1 + width(tag) > usize::from(w) {
        title = "SINCE YOUR LAST LOOK";
    }
    section(c, x, y, w, title, &[(tag, Pen::new(Ink::Fg3))]);
    let stages = stages(a);
    let marks: Vec<(f64, Ink)> = stages
        .iter()
        .map(|(n, _, _, ink)| {
            (
                n.map_or(0.0, |n| f64::from(u32::try_from(n).unwrap_or(u32::MAX))),
                *ink,
            )
        })
        .collect();
    let h = 4;
    c.mark(Rect::new(x, y + 1, w, h), Graphic::Funnel { stages: marks });
    let pitch = w / 4;
    let mut row = y + 1 + h;
    if c.pixels() == crate::canvas::Pixels::TextOnly {
        row = y + 2;
    }
    for (i, (n, name, what, _)) in stages.iter().enumerate() {
        let sx = x + pitch * u16::try_from(i).unwrap_or(0);
        let figure = n.map_or_else(|| "?".to_owned(), |n| n.to_string());
        let ink = if i >= 2 { Ink::You } else { Ink::Fg };
        c.text_in(sx, row, &figure, pitch.saturating_sub(1), Pen::bold(ink));
        c.text_in(
            sx,
            row + 1,
            name,
            pitch.saturating_sub(1),
            Pen::new(Ink::Fg),
        );
        c.text_in(
            sx,
            row + 2,
            what,
            pitch.saturating_sub(1),
            Pen::new(Ink::Fg3),
        );
    }
    c.text_in(x, row + 3, &written, w, Pen::new(Ink::Fg3));
    row + 4
}

/// Your attention budget: interrupts an hour, the mix, floods and chatter; returns the
/// row after.
fn budget(c: &mut Canvas, a: &Attention, x: u16, y: u16, w: u16) -> u16 {
    section(
        c,
        x,
        y,
        w,
        "YOUR ATTENTION BUDGET",
        &[("default", Pen::new(Ink::Fg3))],
    );
    let label = 12;
    let bar = w.saturating_sub(label + 1);
    c.text_in(x, y + 1, "interrupts", label, Pen::new(Ink::Fg));
    c.text_in(x, y + 2, "per hour", label, Pen::new(Ink::Fg3));
    let used = f64::from(u32::try_from(a.interrupts_hour).unwrap_or(u32::MAX));
    let budget = f64::from(u32::try_from(INTERRUPT_BUDGET).unwrap_or(4));
    c.mark(
        Rect::new(x + label, y + 1, bar, 1),
        Graphic::Bullet {
            value: used,
            max: budget * 2.0,
            marker: Some(budget),
            tone: if a.interrupts_hour > INTERRUPT_BUDGET {
                Tone::Alarm
            } else {
                Tone::You
            },
        },
    );
    c.text_in(
        x + label,
        y + 2,
        &format!(
            "{} used of {INTERRUPT_BUDGET} · ISA-18.2 manageable ≈ 6/h",
            a.interrupts_hour
        ),
        bar,
        Pen::new(Ink::Fg3),
    );
    let total: usize = a.mix.iter().sum();
    c.text_in(x, y + 4, "mix, unread", label, Pen::new(Ink::Fg3));
    for (i, (name, n)) in ["high", "medium", "low"].iter().zip(a.mix).enumerate() {
        let row = y + 4 + u16::try_from(i).unwrap_or(0);
        let share = if total == 0 {
            0.0
        } else {
            f64::from(u32::try_from(n).unwrap_or(0)) / f64::from(u32::try_from(total).unwrap_or(1))
        };
        let figure = format!("{:>3.0}% {:>3}", share * 100.0, n);
        let fw = u16::try_from(width(&figure)).unwrap_or(0);
        let at = c.text_in(x + label, row, name, 7, Pen::new(Ink::Fg));
        let at = at.max(x + label + 7);
        let room = (x + w).saturating_sub(at + fw + 1);
        if room >= 4 {
            c.mark(
                Rect::new(at, row, room, 1),
                Graphic::Bullet {
                    value: share * 100.0,
                    max: 100.0,
                    marker: Some(f64::from(MIX_TARGET[i])),
                    tone: if i == 0 { Tone::You } else { Tone::Calm },
                },
            );
        }
        c.text_right(x + w, row, &figure, Pen::new(Ink::Fg2));
    }
    c.text_in(
        x + label,
        y + 7,
        "bar = actual · tick = target (EEMUA 191: 5/15/80)",
        bar,
        Pen::new(Ink::Fg3),
    );
    c.text_in(x, y + 9, "floods", label, Pen::new(Ink::Fg));
    let floods = match a.floods.as_slice() {
        [] => format!("none · over {FLOOD_OVER} in 10 min is shown as one item"),
        [f] => format!("1, grouped: {}", f.2),
        many => format!("{}, each grouped as one item", many.len()),
    };
    c.text_in(x + label, y + 9, &floods, bar, Pen::new(Ink::Fg2));
    c.text_in(x, y + 10, "chatter", label, Pen::new(Ink::Fg));
    let chatter = match a.chatter.as_slice() {
        [] => "none · a check changing 3× in 10 min is held as one".to_owned(),
        list => list
            .iter()
            .map(|(name, n)| format!("{name} {n}× → held as one"))
            .collect::<Vec<_>>()
            .join(", "),
    };
    c.text_in(x + label, y + 10, &chatter, bar, Pen::new(Ink::Fg2));
    y + 11
}

const fn tier_pen(tier: Tier) -> Pen {
    match tier {
        Tier::Interrupt => Pen::bold(Ink::You),
        Tier::Queue => Pen::new(Ink::You),
        Tier::Ambient => Pen::new(Ink::Fg),
        Tier::Record => Pen::new(Ink::Fg3),
        Tier::Screen => Pen::new(Ink::Alarm),
    }
}

const fn glyph_ink(r: &Rule) -> Ink {
    match r.glyph {
        '◆' => Ink::You,
        '●' => Ink::Alarm,
        '▲' => Ink::Warn,
        _ => Ink::Fg3,
    }
}

/// The rules table, in `room` rows from `y`; returns the row after it. Your inbox comes
/// first, so what doesn't fit is cut here: the note, then the later kinds, then rules from
/// the end, and the table itself where not one rule fits. Its last line says what was cut.
fn rules_table(c: &mut Canvas, x: u16, y: u16, w: u16, room: u16) -> u16 {
    // The heading, the column heads, a last line and the gap after the table are not rules.
    let rows = usize::from(room.saturating_sub(4));
    if rows == 0 {
        let cut = "not drawn: a taller pane shows them";
        section(c, x, y, w, "RULES", &[(cut, Pen::new(Ink::Fg2))]);
        return y + 1;
    }
    section(
        c,
        x,
        y,
        w,
        "RULES: WHAT REACHES YOU, AND WHAT YOU MUST DO",
        &[("* design, not built", Pen::new(Ink::Fg3))],
    );
    // Columns, as shares of the width: kind, first to, when, respond, shelve, tier.
    let cols = [
        0,
        w * 22 / 100,
        w * 36 / 100,
        w * 62 / 100,
        w * 79 / 100,
        w * 89 / 100,
    ];
    let heads = [
        "kind",
        "first to*",
        "reaches you when",
        "you respond",
        "shelve*",
        "tier",
    ];
    for (cx, head) in cols.iter().zip(heads) {
        c.text(x + cx, y + 1, head, Pen::new(Ink::Fg3));
    }
    // Where rows must go, the later kinds go first.
    let all = rules();
    let shown: Vec<&Rule> = all
        .iter()
        .filter(|r| !r.later || all.len() <= rows)
        .take(rows)
        .collect();
    let mut row = y + 2;
    for (i, r) in shown.iter().enumerate() {
        if i % 2 == 0 {
            c.panel(Rect::new(x, row, w, 1), Ink::Panel);
        }
        let fg = if r.later { Ink::Fg3 } else { Ink::Fg };
        let width_of = |k: usize| {
            cols.get(k + 1)
                .map_or(w, |n| *n)
                .saturating_sub(cols[k] + 1)
        };
        let at = c.text(x, row, &format!("{} ", r.glyph), Pen::new(glyph_ink(r)));
        c.text_in(at, row, r.kind, width_of(0).saturating_sub(2), Pen::new(fg));
        // Design, not built: routing to an orchestrator or both, and all shelving.
        let routed = if r.routed() { fg } else { Ink::Fg3 };
        c.text_in(x + cols[1], row, r.first_to, width_of(1), Pen::new(routed));
        c.text_in(x + cols[2], row, &r.when, width_of(2), Pen::new(fg));
        c.text_in(x + cols[3], row, r.respond, width_of(3), Pen::new(fg));
        c.text_in(x + cols[4], row, r.shelve, width_of(4), Pen::new(Ink::Fg3));
        let pen = if r.later {
            Pen::new(Ink::Fg3)
        } else {
            tier_pen(r.tier)
        };
        c.text_in(x + cols[5], row, r.tier.name(), width_of(5), pen);
        row += 1;
    }
    // Under the rows, the legend and then the note, as far as they fit.
    let lines = usize::from(room.saturating_sub(3)).saturating_sub(shown.len());
    let notes = wrap(RULES_NOTE, w);
    let cut_rules = all.len() - shown.len();
    let whole = cut_rules == 0 && notes.len() < lines;
    // Where something is cut, the last line is kept to say so.
    let kept = if whole { notes.len() + 1 } else { lines - 1 };
    if kept > 0 {
        legend(c, x, row, w);
        row += 1;
    }
    for line in notes.iter().take(kept.saturating_sub(1)) {
        c.text_in(x, row, line, w, Pen::new(Ink::Fg3));
        row += 1;
    }
    if !whole {
        let note_cut = kept <= notes.len();
        let cut = cut_words(cut_rules, note_cut);
        c.text_in(x, row, &cut, w, Pen::new(Ink::Fg2));
        row += 1;
    }
    row
}

/// What a short pane cut of the rules table and its note, in words that agree with how
/// much it was.
fn cut_words(rules: usize, note_cut: bool) -> String {
    match (rules, note_cut) {
        (0, _) => "the note is cut: a taller pane shows it".to_owned(),
        (1, false) => "+1 rule cut: a taller pane shows it".to_owned(),
        (1, true) => "+1 rule and the note cut: a taller pane shows them".to_owned(),
        (n, false) => format!("+{n} rules cut: a taller pane shows them"),
        (n, true) => format!("+{n} rules and the note cut: a taller pane shows them"),
    }
}

/// What the two tiers that would reach you mean, shorter where the table is narrow.
fn legend(c: &mut Canvas, x: u16, y: u16, w: u16) {
    let words = |push: &'static str, wait: &'static str| {
        [
            ("tiers, not applied: ", Pen::new(Ink::Fg3)),
            ("INTERRUPT", Pen::bold(Ink::You)),
            (push, Pen::new(Ink::Fg3)),
            ("QUEUE", Pen::new(Ink::You)),
            (wait, Pen::new(Ink::Fg3)),
        ]
    };
    let mut spans = words(" would push now · ", " would wait for your next look");
    if spans.iter().map(|(s, _)| width(s)).sum::<usize>() > usize::from(w) {
        spans = words(" would push · ", " would wait");
    }
    c.spans(x, y, &spans);
}

/// What the rules table is and isn't, under it. The tiers are computed here and applied
/// nowhere; `*` marks what is the design's alone. What a short pane cuts goes from the end.
const RULES_NOTE: &str = "* Design, not built: shelving, and the routing in gray under first to (a holder's own notices do go to it alone). musterd pushes each notice by your push target's own settings, whatever its tier; a webhook's quiet hours hold a health fail unless it sets quiet_allow_health_fail. Gray rows are kinds /v1 doesn't write yet. Every item needs a response, or it is not sent: the design's rule. AMBIENT strips and vitals · RECORD debrief only.";

/// Your inbox: each unread notice with its tier and why, newest first, in at most
/// `rows` rows; returns the row after.
fn inbox(m: &Model<'_>, c: &mut Canvas, a: &Attention, x: u16, y: u16, w: u16, rows: u16) -> u16 {
    let read = a
        .read
        .map_or_else(String::new, |r| format!("· read to #{r}"));
    let unread = format!(
        "{}{} unread as {} {read}",
        a.unread,
        if a.more { "+" } else { "" },
        counted(a.items.len(), "item")
    );
    section(c, x, y, w, "YOUR INBOX", &[(&unread, Pen::new(Ink::Fg3))]);
    let last = y + rows;
    let mut row = y + 1;
    if a.items.is_empty() {
        c.text_in(
            x,
            row,
            "nothing unread: every notice to you was read, or none came",
            w,
            Pen::new(Ink::Fg3),
        );
        return row + 1;
    }
    let narrow = c.width() < super::NARROW_BELOW;
    for (i, item) in a.items.iter().enumerate() {
        let need = if narrow { 2 } else { 1 };
        // Unless it is the last, a row is kept under it for how many are left out.
        let kept = u16::from(i + 1 < a.items.len());
        if row + need + kept > last {
            if row < last {
                let rest = format!("+{} more", a.items.len() - i);
                c.text_in(x, row, &rest, w, Pen::new(Ink::Fg3));
            }
            break;
        }
        row = inbox_item(m, c, item, x, row, w, narrow);
    }
    row
}

fn inbox_item(
    m: &Model<'_>,
    c: &mut Canvas,
    it: &Item,
    x: u16,
    y: u16,
    w: u16,
    narrow: bool,
) -> u16 {
    let queued = matches!(it.tier, Tier::Queue | Tier::Interrupt);
    if queued {
        c.panel(Rect::new(x, y, w, if narrow { 2 } else { 1 }), Ink::YouBg);
    }
    let glyph_ink = match it.glyph {
        '◆' => Ink::You,
        '●' | '✕' => Ink::Alarm,
        '▲' => Ink::Warn,
        _ => Ink::Fg3,
    };
    let at = c.text(x, y, &it.glyph.to_string(), Pen::new(glyph_ink));
    let at = c.text(at + 1, y, &format!("#{}", it.number), Pen::new(Ink::Fg3));
    let at = c.text(at + 1, y, &m.clock(it.at), Pen::new(Ink::Fg3));
    let kind_end = c.text_in(at + 1, y, &it.kind, 9, Pen::new(Ink::Fg));
    if let Some(task) = &it.task {
        c.hot(
            Rect::new(x, y, w, if narrow { 2 } else { 1 }),
            Target::Task(task.clone()),
        );
    }
    let why = format!("{} · {}", it.tier.name().to_lowercase(), it.why);
    let summary_pen = Pen::new(if queued { Ink::You } else { Ink::Fg });
    if narrow {
        c.text_right(x + w, y, &it.tier.name().to_lowercase(), tier_pen(it.tier));
        c.text_in(x + 2, y + 1, &it.summary, w.saturating_sub(2), summary_pen);
        return y + 2;
    }
    let sx = (at + 11).max(kind_end + 1);
    let why_w = u16::try_from(width(&why)).unwrap_or(0).min(w / 3);
    let why_x = (x + w).saturating_sub(why_w);
    c.text_in(
        sx,
        y,
        &it.summary,
        why_x.saturating_sub(sx + 2),
        summary_pen,
    );
    c.text_in(why_x, y, &why, why_w, Pen::new(Ink::Fg3));
    y + 1
}

/// Every inbox's unread count, from `/metrics`; returns the row after.
fn every_inbox(
    m: &Model<'_>,
    c: &mut Canvas,
    a: &Attention,
    x: u16,
    y: u16,
    w: u16,
    bottom: u16,
) -> u16 {
    section(
        c,
        x,
        y,
        w,
        "EVERY INBOX",
        &[("muster_inbox_unread", Pen::new(Ink::Fg3))],
    );
    let mut row = y + 1;
    if a.inboxes.is_empty() {
        // `musterd` writes no series when its read found none, and none when the read
        // failed: without one, who has unread notices isn't known.
        let why = if m.snapshot.metrics.is_some() {
            "not available: /metrics has no unread count"
        } else {
            "/metrics wasn't read"
        };
        for line in wrap(why, w) {
            c.text_in(x, row, &line, w, Pen::new(Ink::Fg3));
            row += 1;
        }
    } else {
        c.text(x, row, "agent", Pen::new(Ink::Fg3));
        c.text_right(x + w, row, "unread", Pen::new(Ink::Fg3));
        row += 1;
        let you = m.you_read().map(ToString::to_string);
        let most = usize::from(bottom.saturating_sub(row + 6).max(3));
        for (agent, n) in a.inboxes.iter().take(most) {
            let ink = if Some(agent) == you.as_ref() {
                Ink::You
            } else if *n > f64::from(INBOX_PAGE) {
                Ink::Warn
            } else {
                Ink::Fg
            };
            c.text_in(x, row, agent, w.saturating_sub(8), Pen::new(ink));
            c.text_right(x + w, row, &format!("{n:.0}"), Pen::new(Ink::Fg2));
            row += 1;
        }
        if let Some(text) = more_inboxes(a, most) {
            c.text_in(x, row, &text, w, Pen::new(Ink::Fg3));
            row += 1;
        }
    }
    let note = "push target and last push per agent: not available yet · the API keeps them the agent's own (DESIGN.md §8, item 6)";
    for line in wrap(note, w) {
        if row >= bottom {
            break;
        }
        c.text_in(x, row, &line, w, Pen::new(Ink::Fg3));
        row += 1;
    }
    row
}

/// What stands for the inboxes not listed, past the `most` rows of named ones: the rows
/// cut off and those the server didn't name. None when every inbox is listed.
fn more_inboxes(a: &Attention, most: usize) -> Option<String> {
    let cut = a.inboxes.len().saturating_sub(most);
    let Some(unnamed) = a.unnamed else {
        return (cut > 0).then(|| format!("+{cut} more"));
    };
    let unread: f64 = a.inboxes.iter().skip(most).map(|(_, n)| n).sum::<f64>() + unnamed.unread;
    let count = match unnamed.inboxes {
        Some(n) if cut + n == 1 => "+1 more inbox".to_owned(),
        Some(n) => format!("+{} more inboxes", cut + n),
        // An older server sums them without counting: there is at least one.
        None => format!("+{} or more inboxes", cut + 1),
    };
    Some(format!("{count} · {unread:.0} unread"))
}

/// What is scheduled to come back, and shelving, which isn't built yet.
fn shelved(m: &Model<'_>, c: &mut Canvas, a: &Attention, x: u16, y: u16, w: u16, bottom: u16) {
    if y + 3 > bottom {
        return;
    }
    section(c, x, y, w, "SHELVED AND SCHEDULED", &[]);
    let mut row = y + 1;
    for (id, at, title) in &a.scheduled {
        if row + 2 >= bottom {
            break;
        }
        let at_text = at
            .to_zoned_datetime(m.tz.clone())
            .strftime("%b %d %H:%M")
            .to_string();
        let x2 = c.text(x, row, "◷ ", Pen::new(Ink::Fg3));
        let x2 = c.text(x2, row, &id.to_string(), Pen::new(Ink::Fg));
        let end = c.text_right(
            x + w,
            row,
            &format!("{at_text} deferral"),
            Pen::new(Ink::Fg3),
        );
        c.text_in(
            x2 + 1,
            row,
            title,
            end.saturating_sub(x2 + 2),
            Pen::new(Ink::Fg2),
        );
        c.hot(Rect::new(x, row, w, 1), Target::Task(id.clone()));
        row += 1;
    }
    if a.scheduled.is_empty() {
        c.text_in(x, row, "nothing deferred", w, Pen::new(Ink::Fg3));
        row += 1;
    }
    if row < bottom {
        not_yet(
            c,
            x,
            row,
            w,
            "shelving, which expires and records who did it",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::cut_words;

    #[test]
    fn what_was_cut_is_one_thing_or_several() {
        assert_eq!(cut_words(1, false), "+1 rule cut: a taller pane shows it");
        assert_eq!(
            cut_words(2, false),
            "+2 rules cut: a taller pane shows them"
        );
        assert_eq!(
            cut_words(1, true),
            "+1 rule and the note cut: a taller pane shows them"
        );
    }
}
