//! The inbox and the attention model (wireframe 07): how what Muster recorded became
//! what reached you. The funnel, your attention budget, the rule for each kind of notice,
//! your inbox with each notice's tier and why, every inbox's unread count, and what is
//! scheduled to come back. Your inbox is the one thing here you act on: each notice opens
//! what it concerns, and your read position moves to one of them, or past them all
//! (DESIGN.md, section 5). What is design and not built is said where it is drawn: shelving,
//! the rules' first-to routing, and delivery by tier (the tiers are computed here, and
//! nothing is pushed, held or shelved by them).

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model"
)]

use muster_core::{INBOX_PAGE, NoticeNumber};
use ratatui_core::layout::Rect;

use super::{
    NARROW_BELOW, Screen, TOO_OLD, ask_row, chip, draw_keys, fit_keys, not_yet, own_row,
    scroll_marker, section, tab_row, too_narrow, view_keys, wrap,
};
use crate::attention::{
    Attention, CHATTER_AT, FLOOD_OVER, FLOOD_WINDOW, INTERRUPT_BUDGET, Item, MIX_TARGET, Rule,
    Tier, rules,
};
use crate::canvas::{Canvas, Pen, Target, fit, width};
use crate::graphic::{Graphic, Tone};
use crate::keys::{self, Does, On, Want, may, must, tab};
use crate::model::{DeferralForm, Model, Yours};
use crate::theme::Ink;
use crate::words::{counted, counted_rounded, noun};

/// What the inbox shows, as the keys and the wheel set it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// The selected notice, by its number, so a poll that moves its row keeps it. Once it
    /// is read, the next newer one is.
    pub selected: Option<NoticeNumber>,
    /// The first item shown.
    pub from: u16,
    /// Scroll so the selected item is shown: set when the keys move it.
    pub follow: bool,
    /// Whether the selection moved by itself to the next notice to read, as the one it was
    /// on was read: `n` then stays on it.
    pub landed: bool,
    /// Whether each flood's notices are shown on their own.
    pub expand: bool,
    /// The newest notice listed when all were to be marked read, while that waits for a yes:
    /// one that came since isn't marked with them. None once there is nothing left to mark.
    pub asks: Option<NoticeNumber>,
}

/// What a frame of the inbox holds for the keys and the wheel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Drawn {
    /// The list's cells, for the wheel.
    pub area: Rect,
    /// The furthest [`Options::from`] goes: 0 when every item is shown.
    pub most: u16,
    /// The items listed, newest first.
    pub items: Vec<Item>,
    /// Which of those are on the pane: none where it has no room for one.
    pub shown: std::ops::Range<usize>,
    /// The rows over the key row that a question too long for it has.
    pub question: u16,
}

/// Draws the inbox in `screen`'s form, as `options` says; returns what it drew.
pub fn draw_with(m: &Model<'_>, c: &mut Canvas, screen: Screen, options: &mut Options) -> Drawn {
    if too_narrow(c) {
        // Nothing is asked that isn't on the screen.
        options.asks = None;
        return Drawn::default();
    }
    if screen.is_text() || c.width() < NARROW_BELOW {
        narrow(m, c, options)
    } else {
        wide(m, c, options)
    }
}

/// Asks in place of the key row whether to mark all read, when [`Options::asks`] says so and
/// some of it is still unread; returns the rows it took over that row, none when it isn't
/// asked.
fn ask_all(m: &Model<'_>, c: &mut Canvas, options: &mut Options) -> Option<u16> {
    let through = options.asks.take()?;
    let you = m.snapshot.you.as_ref()?;
    let count = Some(you.unread_to(through)).filter(|n| *n > 0)?;
    let question = format!("Mark {} read?", counted(count, "notice"));
    let above = ask_row(c, &question, Screen::Inbox.address())?;
    options.asks = Some(through);
    Some(above)
}

/// What acts on your inbox, by key; `e` only where a flood is folded or was unfolded. The
/// `short` form is for a narrow pane: a click or the wheel does without `j` and `k`, and the
/// words go to what marks notices read.
fn own_keys(a: &Attention, options: &Options, short: bool) -> Vec<Want> {
    if a.items.is_empty() {
        return Vec::new();
    }
    let mut keys = vec![
        must(Does::Open),
        if short {
            must(Does::NextUnread).saying("next")
        } else {
            must(Does::NextUnread)
        },
        must(Does::ReadToHere),
        must(Does::ReadAll),
    ];
    if !short {
        keys.insert(0, may(Does::Move));
    }
    if a.items.len() != a.unfolded.len() {
        keys.push(if options.expand {
            must(Does::Expand).saying("fold")
        } else {
            must(Does::Expand)
        });
    }
    keys
}

fn wide(m: &Model<'_>, c: &mut Canvas, options: &mut Options) -> Drawn {
    tab_row(m, c, Screen::Inbox);
    let a = match Attention::new(m) {
        Yours::Known(a) => a,
        other => {
            unavailable(m, c, &other, 1, c.width().saturating_sub(2));
            options.asks = None;
            own_row(c, On::Inbox, &[], Screen::Inbox.address());
            return Drawn::default();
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
    // An empty inbox needs its heading and a line.
    let inbox_least = if a.items.is_empty() { 2 } else { 8 };
    let rules_room = bottom.saturating_sub(y + inbox_least);
    let rules_end = rules_table(
        c,
        &rules(m.stale_after),
        1,
        y,
        left.saturating_sub(2),
        rules_room,
    );
    let every_end = every_inbox(m, c, &a, right_x, y, right_w, bottom);
    c.vrule(1 + left, y, bottom.saturating_sub(y) + 1, Ink::Line);
    let y2 = rules_end + 1;
    let area = Rect::new(1, y2, left.saturating_sub(2), bottom.saturating_sub(y2) + 1);
    let (_, mut drawn) = inbox(m, c, &a, area, options, false);
    shelved(m, c, &a, right_x, every_end + 1, right_w, bottom);
    if let Some(above) = ask_all(m, c, options) {
        drawn.question = above;
        return drawn;
    }
    let own = own_keys(&a, options, false);
    own_row(c, On::Inbox, &own, Screen::Inbox.address());
    drawn
}

/// The narrow form: your inbox first, then the budget, the funnel, the rules and every
/// inbox, as text. What a short pane has no room for is named on its last row.
fn narrow(m: &Model<'_>, c: &mut Canvas, options: &mut Options) -> Drawn {
    let room = c.width().saturating_sub(2);
    c.panel(Rect::new(0, 0, c.width(), 1), Ink::Panel);
    let at = c.text(1, 0, "muster", Pen::bold(Ink::Fg));
    let at = c.text(at + 1, 0, tab(Screen::Inbox).0, Pen::bold(Ink::Fg));
    chip(m, c, at + 2, 0);
    let a = match Attention::new(m) {
        Yours::Known(a) => a,
        other => {
            unavailable(m, c, &other, 1, room);
            options.asks = None;
            view_keys(c, Screen::Inbox, &[], Screen::Inbox.address());
            return Drawn::default();
        }
    };
    let bottom = c.height().saturating_sub(2);
    c.text_in(1, 1, &counts_words(&a), room, Pen::new(Ink::Fg2));
    let y = silent_rows(c, &a, 1, 2, room);
    // Half of what is left, and what a notice takes with its heading, the keys and the count
    // of the rest where half is less.
    let left = bottom.saturating_sub(y);
    let area = Rect::new(1, y, room, (left / 2).max(left.min(5)));
    let (end, mut drawn) = inbox(m, c, &a, area, options, true);
    let mut y = end + 1;
    let mut left_out = Vec::new();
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
    } else {
        left_out.push("the funnel");
    }
    if y + 3 < bottom {
        y = narrow_rules(c, &rules(m.stale_after), y, room, bottom) + 1;
    } else {
        left_out.push("the rules");
    }
    if left_out.is_empty() && y + 2 < bottom {
        every_inbox(m, c, &a, 1, y, room, bottom);
    } else {
        left_out.push("every inbox");
    }
    if !left_out.is_empty() {
        let words = format!("not drawn: {} · a taller pane does", left_out.join(", "));
        c.text_in(1, bottom, &words, room, Pen::new(Ink::Fg2));
    }
    if let Some(above) = ask_all(m, c, options) {
        drawn.question = above;
    } else {
        let own = if keys_under_heading(area) {
            Vec::new()
        } else {
            own_keys(&a, options, true)
        };
        view_keys(c, Screen::Inbox, &own, Screen::Inbox.address());
    }
    drawn
}

/// Whether the narrow form's inbox has a row in `area` for its own keys; they are in the key
/// row otherwise.
const fn keys_under_heading(area: Rect) -> bool {
    area.height > 1
}

/// The narrow form's rules, a row each from `y` and above `bottom`: of the kinds `/v1`
/// writes. The last row says how many were cut. Returns the row after.
fn narrow_rules(c: &mut Canvas, all: &[Rule], y: u16, room: u16, bottom: u16) -> u16 {
    section(
        c,
        1,
        y,
        room,
        "RULES",
        &[("kind → tier (computed, not applied)", Pen::new(Ink::Fg3))],
    );
    let mut y = y + 1;
    let built: Vec<&Rule> = all.iter().filter(|r| !r.later).collect();
    let rows = usize::from(bottom.saturating_sub(y));
    let shown = if built.len() > rows {
        rows.saturating_sub(1)
    } else {
        built.len()
    };
    for r in &built[..shown] {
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
    if shown < built.len() {
        let cut = cut_words(built.len() - shown, false);
        c.text_in(1, y, &cut, room, Pen::new(Ink::Fg2));
        y += 1;
    }
    y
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
    format!("{} · {SHELVING}", counts_words(a))
}

/// `interrupts this hour 1 of 4 · queued 2`.
fn counts_words(a: &Attention) -> String {
    format!(
        "interrupts this hour {} of {INTERRUPT_BUDGET} · queued {}",
        a.interrupts_hour, a.queued
    )
}

/// The interrupts as far as they fit in `room`, and how many more there are. One alone is
/// whole whatever the room; of several the first is cut where not even it fits.
fn few(alarms: &[String], room: u16) -> String {
    let all = alarms.join("  ");
    if alarms.len() < 2 || width(&all) <= usize::from(room) {
        return all;
    }
    let more = |shown: usize| format!("  +{} more", alarms.len() - shown);
    (1..alarms.len())
        .rev()
        .map(|n| format!("{}{}", alarms[..n].join("  "), more(n)))
        .find(|text| width(text) <= usize::from(room))
        .unwrap_or_else(|| {
            let more = more(1);
            let left = room.saturating_sub(u16::try_from(width(&more)).unwrap_or(0));
            format!("{}{more}", fit(&alarms[0], left))
        })
}

/// What the status line says of shelving, which isn't built: no count of it is drawn.
const SHELVING: &str = "shelving: not built";

/// The chip, the silent orchestrator before anything a narrow pane may cut, the budget's
/// counts and where notices are pushed. Several quiet projects leave room for the counts.
fn status_line(m: &Model<'_>, c: &mut Canvas, a: &Attention) {
    let mut x = chip(m, c, 1, 1) + 3;
    let alarms = interrupts(a);
    let mut budget = budget_words(a);
    if !alarms.is_empty() {
        let room = c.width().saturating_sub(x);
        let after = |words: &str| u16::try_from(width(words) + 4).unwrap_or(u16::MAX);
        if alarms.len() > 1
            && width(&alarms.join("  ")) > usize::from(room - after(&budget).min(room))
        {
            // The chip counts them, and each has its line on the overview.
            budget = counts_words(a);
        }
        let text = few(&alarms, room.saturating_sub(after(&budget)));
        x = c.text_in(x, 1, &text, room, Pen::bold(Ink::Alarm)) + 4;
    }
    let x = c.text(x, 1, &budget, Pen::new(Ink::Fg2));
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
        [] => format!(
            "none · over {FLOOD_OVER} in {} min is shown as one item",
            FLOOD_WINDOW.as_mins()
        ),
        [f] => format!("1, grouped: {}", f.2),
        many => format!("{}, each grouped as one item", many.len()),
    };
    c.text_in(x + label, y + 9, &floods, bar, Pen::new(Ink::Fg2));
    c.text_in(x, y + 10, "chatter", label, Pen::new(Ink::Fg));
    let chatter = match a.chatter.as_slice() {
        [] => format!(
            "none · a check changing {CHATTER_AT}× in {} min is held as one",
            FLOOD_WINDOW.as_mins()
        ),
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
fn rules_table(c: &mut Canvas, all: &[Rule], x: u16, y: u16, w: u16, room: u16) -> u16 {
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

/// Your inbox in `area`: each unread notice with its tier and why, newest first, from
/// where `options` says; returns the row after, and what was drawn. With `keys_here` its
/// keys are under its heading, as the narrow form's key row has no room for them beside the
/// other views'.
fn inbox(
    m: &Model<'_>,
    c: &mut Canvas,
    a: &Attention,
    area: Rect,
    options: &mut Options,
    keys_here: bool,
) -> (u16, Drawn) {
    let Rect { x, y, width: w, .. } = area;
    let items = if options.expand {
        &a.unfolded
    } else {
        &a.items
    };
    inbox_head(c, a, items, x, y, w);
    let mut row = y + 1;
    let Some(newest) = items.first() else {
        let nothing = if a.more {
            "the notices after these are read with the next poll"
        } else {
            "nothing unread: every notice to you was read, or none came"
        };
        c.text_in(x, row, nothing, w, Pen::new(Ink::Fg3));
        (options.selected, options.from) = (None, 0);
        return (row + 1, Drawn::default());
    };
    let narrow = c.width() < NARROW_BELOW;
    if keys_here && keys_under_heading(area) {
        let (keys, gap) = fit_keys(&keys::row(On::Inbox, &own_keys(a, options, narrow)), w, w);
        draw_keys(c, x, row, &keys, gap.min(2));
        row += 1;
    }
    let selected = settle(options, items, newest);
    let list = Rect::new(x, row, w, (y + area.height).saturating_sub(row));
    let (shown, most) = window(
        items.len(),
        if narrow { 2 } else { 1 },
        list.height,
        options,
        selected,
    );
    if shown.start > 0 {
        scroll_marker(c, x, row, w, shown.start, true);
        row += 1;
    }
    for (i, item) in items.iter().enumerate().take(shown.end).skip(shown.start) {
        row = inbox_item(
            m,
            c,
            item,
            Rect::new(x, row, w, 1),
            narrow,
            selected == Some(i),
        );
    }
    if row < list.bottom() {
        scroll_marker(c, x, row, w, items.len() - shown.end, false);
    }
    let drawn = Drawn {
        area: list,
        most,
        items: items.clone(),
        shown,
        question: 0,
    };
    (row, drawn)
}

/// The inbox's heading: how many are unread and up to where you have read, and on the
/// right what marks them all read.
fn inbox_head(c: &mut Canvas, a: &Attention, items: &[Item], x: u16, y: u16, w: u16) {
    let read = a
        .read
        .map_or_else(String::new, |r| format!("· read to #{r}"));
    let unread = format!(
        "{}{} unread as {} {read}",
        a.unread,
        if a.more { "+" } else { "" },
        counted(items.len(), "item")
    );
    let title = "YOUR INBOX";
    let used = width(title) + 1 + width(&unread);
    let all = format!(" {READ_MARK} all read ");
    let (hint, room) = (format!(" · {READ_MARK} reads to there"), usize::from(w));
    let button = !items.is_empty() && used + 2 + width(&all) <= room;
    let hinted = button && used + width(&hint) + 2 + width(&all) <= room;
    let hint = if hinted { hint.as_str() } else { "" };
    let (quiet, unread) = (Pen::new(Ink::Fg3), unread.as_str());
    section(c, x, y, w, title, &[(unread, quiet), (hint, quiet)]);
    if button {
        let pen = Pen::new(Ink::Fg).on(Ink::Panel2);
        let at = c.text_right(x + w, y, &all, pen);
        // On a pane with no row for the inbox the key row is drawn over this one.
        if y + 1 < c.height() {
            c.hot(Rect::new(at, y, x + w - at, 1), Target::Key('M'));
        }
    }
}

/// What marks a notice read, and every one below it.
const READ_MARK: char = '✓';

/// Keeps the selection on its notice: its own item or the group it is folded into, else the
/// next newer one, which is the next to read when it was marked read, else the newest there
/// is. Returns where it is in `items`.
fn settle(options: &mut Options, items: &[Item], newest: &Item) -> Option<usize> {
    let selected = options.selected?;
    let own = items.iter().position(|i| i.notices.contains(&selected));
    options.landed |= own.is_none();
    let next = || items.iter().rposition(|i| i.number >= selected);
    let at = own.or_else(next).unwrap_or(0);
    options.selected = Some(items.get(at).unwrap_or(newest).number);
    Some(at)
}

/// Which of `n` items, each `each` rows tall, `room` rows show from [`Options::from`], a
/// row kept each way for how many are left out; and the furthest that goes. The selected
/// one is among them when the keys moved it. A room for an item and one such row shows one
/// whatever the scroll, and a smaller one shows none.
fn window(
    n: usize,
    each: usize,
    room: u16,
    options: &mut Options,
    selected: Option<usize>,
) -> (std::ops::Range<usize>, u16) {
    let room = usize::from(room);
    if n * each <= room {
        options.from = 0;
        return (0..n, 0);
    }
    if room <= each {
        options.from = 0;
        return (0..0, 0);
    }
    let end = |from: usize| {
        let left = room.saturating_sub(usize::from(from > 0));
        if (n - from) * each <= left {
            n
        } else {
            n.min(from + (left.saturating_sub(1) / each).max(1))
        }
    };
    let most = n - (room.saturating_sub(1) / each).clamp(1, n);
    let mut from = usize::from(options.from).min(most);
    if let Some(at) = selected.filter(|_| options.follow) {
        from = from.min(at);
        while end(from) <= at && from < most {
            from += 1;
        }
    }
    options.from = u16::try_from(from).unwrap_or(u16::MAX);
    (from..end(from), u16::try_from(most).unwrap_or(u16::MAX))
}

/// One item from `at`, a row of its own, or two in the narrow form; returns the row after.
fn inbox_item(
    m: &Model<'_>,
    c: &mut Canvas,
    it: &Item,
    at: Rect,
    narrow: bool,
    selected: bool,
) -> u16 {
    let Rect { x, y, width: w, .. } = at;
    let area = Rect::new(x, y, w, if narrow { 2 } else { 1 });
    let queued = matches!(it.tier, Tier::Queue | Tier::Interrupt);
    if queued {
        c.panel(area, Ink::YouBg);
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
    let why = format!("{} · {}", it.tier.name().to_lowercase(), it.why);
    let summary_pen = Pen::new(if queued { Ink::You } else { Ink::Fg });
    // What marks it read has the last two cells of its first row.
    let end = (x + w).saturating_sub(2);
    if narrow {
        c.text_right(end, y, &it.tier.name().to_lowercase(), tier_pen(it.tier));
        c.text_in(x + 2, y + 1, &it.summary, w.saturating_sub(2), summary_pen);
    } else {
        let sx = (at + 11).max(kind_end + 1);
        let why_w = u16::try_from(width(&why)).unwrap_or(0).min(w / 3);
        let why_x = end.saturating_sub(why_w);
        let room = why_x.saturating_sub(sx + 2);
        c.text_in(sx, y, &it.summary, room, summary_pen);
        c.text_in(why_x, y, &why, why_w, Pen::new(Ink::Fg3));
    }
    c.text(end + 1, y, &READ_MARK.to_string(), Pen::new(Ink::Fg2));
    if selected {
        c.text(x.saturating_sub(1), y, "›", Pen::bold(Ink::Fg));
        c.highlight(area);
    }
    c.hot(area, Target::Notice(it.number));
    c.hot(Rect::new(end, y, 2, 1), Target::ReadThrough(it.through));
    area.bottom()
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
    if a.inboxes.is_empty() && a.none_unread {
        c.text_in(
            x,
            row,
            "0 unread: every inbox is read",
            w,
            Pen::new(Ink::Fg2),
        );
        row += 1;
    } else if a.inboxes.is_empty() {
        // Without a series `musterd` couldn't read them, or is too old to write one that
        // says there are none: who has unread notices isn't known.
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
        let x2 = c.text(x, row, "◷ ", Pen::new(Ink::Fg3));
        let id_text = id.to_string();
        // The end is never cut: where it is long, the word after it goes first, then the
        // title, then the id.
        let until = m.deferral_end(*at, DeferralForm::Full);
        let long = format!("{until} deferral");
        let room = usize::from((x + w).saturating_sub(x2 + 1));
        let until = if width(&id_text) + width(&long) <= room {
            long
        } else {
            until
        };
        let taken = u16::try_from(width(&until)).unwrap_or(u16::MAX);
        let id_room = (x + w).saturating_sub(x2.saturating_add(taken).saturating_add(1));
        let x2 = c.text_in(x2, row, &id_text, id_room, Pen::new(Ink::Fg));
        let end = c.text_right(x + w, row, &until, Pen::new(Ink::Fg3));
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
    use jiff::tz::TimeZone;

    use super::{Attention, Options, SILENT_ROWS, cut_words, few, rules, rules_table, silent_rows};
    use super::{status_line, window};
    use crate::canvas::{Canvas, Pixels};
    use crate::model::{Model, Yours};
    use crate::snapshot::Snapshot;
    use crate::theme::{Mode, Theme};

    fn canvas(cols: u16) -> Canvas {
        Canvas::new(cols, 60, Theme::new(Mode::Light), Pixels::TextOnly)
    }

    fn rows(c: Canvas) -> Vec<String> {
        let f = c.finish();
        (0..f.cells.area.height)
            .map(|y| {
                let row: String = (0..f.cells.area.width)
                    .map(|x| f.cells[(x, y)].symbol())
                    .collect();
                row.trim_end().to_owned()
            })
            .collect()
    }

    /// The fixture's attention, with `n` projects whose orchestrator is quiet, and `then`.
    fn quiet(n: usize, then: impl FnOnce(&Model<'_>, &Attention)) {
        let s: Snapshot =
            serde_json::from_str(include_str!("../../tests/fixtures/since-you-left.json"))
                .expect("the fixture");
        let m = Model::new(&s, s.taken_at, TimeZone::UTC);
        let Yours::Known(mut a) = Attention::new(&m) else {
            panic!("your inbox was read");
        };
        a.quiet_projects = (1..=n)
            .map(|i| format!("p{i}: mac:orch-{i} silent 12m, 1 claim held"))
            .collect();
        then(&m, &a);
    }

    #[test]
    fn the_narrow_form_counts_the_quiet_projects_it_has_no_row_for() {
        for n in 1..=6 {
            quiet(n, |_, a| {
                let mut c = canvas(54);
                let end = silent_rows(&mut c, a, 1, 2, 52);
                assert_eq!(usize::from(end), 2 + n.min(SILENT_ROWS), "{n}");
                let page = rows(c);
                assert!(page[2].contains("● p1: "), "{n}: {page:?}");
                let last = &page[usize::from(end) - 1];
                if n <= 3 {
                    assert!(last.contains(&format!("● p{n}: ")), "{n}: {last}");
                } else {
                    let more = format!("● +{} more projects silent", n - 2);
                    assert_eq!(last.trim(), more);
                }
            });
        }
    }

    /// However many projects are quiet, the status line still has the budget's counts, and
    /// says how many projects it doesn't name.
    #[test]
    fn quiet_projects_leave_the_status_line_its_counts() {
        for n in 2..=6 {
            for cols in [100, 130, 171, 240] {
                quiet(n, |m, a| {
                    let mut c = canvas(cols);
                    status_line(m, &mut c, a);
                    let line = rows(c)[1].clone();
                    let counts = "interrupts this hour 1 of 4 · queued 3";
                    assert!(line.contains(counts), "{n}, {cols}: {line}");
                    assert!(line.contains("● p1: mac:"), "{n}, {cols}: {line}");
                    let named = (1..=n)
                        .filter(|i| line.contains(&format!("● p{i}: ")))
                        .count();
                    let more = format!("+{} more", n - named);
                    assert_eq!(line.contains(&more), named < n, "{n}, {cols}: {line}");
                });
            }
        }
    }

    #[test]
    fn one_interrupt_is_whole_and_several_are_counted_where_they_dont_fit() {
        let alarms = [
            "● one two".to_owned(),
            "● three".to_owned(),
            "● four".to_owned(),
        ];
        assert_eq!(few(&alarms[..1], 3), "● one two");
        assert_eq!(few(&alarms, 40), "● one two  ● three  ● four");
        assert_eq!(few(&alarms, 26), "● one two  ● three  ● four");
        assert_eq!(few(&alarms, 25), "● one two  +2 more");
        let two = ["● a long name".to_owned(), "● b".to_owned()];
        assert_eq!(few(&two, 17), "● a lon…  +1 more");
    }

    /// The table never takes more than its room, a row under it kept; what of it goes first
    /// is the kinds that come later; and its legend is whole at any width.
    #[test]
    fn the_rules_table_stays_in_its_room_and_drops_the_later_kinds_first() {
        let all = rules(crate::model::STALE_AFTER);
        for w in [64, 84, 112] {
            for room in 5..=40 {
                let mut c = canvas(w + 2);
                let end = rules_table(&mut c, &all, 1, 2, w, room);
                assert!(end < 2 + room, "{w}, {room}: ends at {end}");
                let page = rows(c);
                let text = page.join("\n");
                let drawn = page
                    .iter()
                    .filter(|l| l.chars().nth(2) == Some(' '))
                    .filter(|l| matches!(l.chars().nth(1), Some('◆' | '●' | '▲' | '✕' | '·')));
                let (n, later) = (
                    drawn.clone().count(),
                    drawn
                        .filter(|l| [" ask", " close", " no_"].iter().any(|k| l.contains(k)))
                        .count(),
                );
                assert!(
                    later == 0 || n == all.len(),
                    "{w}, {room}: {n} rows, {later} later\n{text}"
                );
                if text.contains("tiers, not applied") {
                    let whole = if w < 84 {
                        "INTERRUPT would push · QUEUE would wait"
                    } else {
                        "INTERRUPT would push now · QUEUE would wait for your next look"
                    };
                    assert!(text.contains(whole), "{w}, {room}:\n{text}");
                }
            }
        }
    }

    /// Whatever the scroll, the rows drawn and the counts of what is hidden fit the room, and
    /// the selected item is shown once the keys moved it.
    #[test]
    fn the_inboxs_window_holds_the_selection_and_fits() {
        for (n, each) in [(1, 1), (8, 1), (8, 2), (100, 1), (19, 2)] {
            for room in 0..=24_u16 {
                for selected in [None, Some(0), Some(n / 2), Some(n - 1)] {
                    for from in [0, 1, 5, 200] {
                        let mut o = Options {
                            from,
                            follow: true,
                            ..Options::default()
                        };
                        let (shown, most) = window(n, each, room, &mut o, selected);
                        // The count under the list gives way to the one item shown.
                        let above = usize::from(shown.start > 0);
                        let whole = shown.len() * each + above == usize::from(room);
                        let below = usize::from(shown.end < n && !(shown.len() == 1 && whole));
                        let marks = above + below;
                        let case = format!("{n} x {each} in {room}, {selected:?} from {from}");
                        assert!(o.from <= most, "{case}");
                        assert!(
                            shown.len() * each + marks <= usize::from(room).max(1),
                            "{case}: {shown:?}"
                        );
                        if let Some(at) = selected.filter(|_| usize::from(room) > each) {
                            assert!(shown.contains(&at), "{case}: {shown:?}");
                        }
                    }
                }
            }
        }
    }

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
