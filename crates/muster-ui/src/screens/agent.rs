//! Agent detail (wireframe 06): what an agent is trying to do, whether it is healthy,
//! how long it has run without you, and how good its kind is at this role. Identity and
//! the lease ring at the top; intent, its plan, its notes and the peek (later) on the
//! left; the heartbeat, supervision against a tolerance, the track record, steering (the
//! commands, later the buttons) and its inbox on the right. Its narrow form, below 100
//! columns and on `t`, is the text twin of `@agent/<id>`.

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model, d the detail"
)]

use jiff::SignedDuration;
use muster_core::{Agent, AgentId};
use ratatui_core::layout::Rect;

use super::sheet::{self, Lines, chips, crumbs, right, text_runs, when};
use super::{NARROW_BELOW, Screen, fitted_keys, not_yet, own_row, section, tab_row, too_narrow};
use crate::agent_detail::{AgentDetail, HEARTBEAT, Record, Touch};
use crate::canvas::{Canvas, Pen, Target, width};
use crate::focus::{RECORD_WITHIN, Role};
use crate::graphic::{Graphic, Tone};
use crate::keys::{self, Does, On, Want, may, must};
use crate::markdown;
use crate::model::{LeaseLength, Model, short};
use crate::theme::Ink;
use crate::words::{counted, days, noun};

/// The keys of the wide form.
const KEYS: [Want; 5] = [
    must(Does::ItsTask),
    may(Does::TextForm),
    must(Does::Back),
    may(Does::ReadNow),
    must(Does::Quit),
];

/// The narrow form's own, before the common ones. The ones that must be there keep their
/// place whatever the address takes; a narrow pane drops the words, then the others.
const NARROW_KEYS: [Want; 3] = [
    must(Does::Back),
    must(Does::Move).saying("scroll"),
    must(Does::ItsTask),
];

/// Draws agent `agent` over `from`'s tab row: the wide form, or the narrow form below
/// [`NARROW_BELOW`] columns or when `text` asks for it, scrolled by `scroll`. Returns the
/// largest scroll that still shows the narrow form's last line (0 for the wide form).
pub fn draw(
    m: &Model<'_>,
    c: &mut Canvas,
    from: Screen,
    agent: &AgentId,
    text: bool,
    scroll: u16,
) -> u16 {
    if too_narrow(c) {
        return 0;
    }
    let d = AgentDetail::new(m, agent);
    if text || c.width() < NARROW_BELOW {
        return narrow(m, c, &d, scroll);
    }
    tab_row(m, c, from);
    crumbs(m, c, from, &format!("agents › {agent}"));
    let w = c.width().saturating_sub(2);
    head(m, c, &d, 1, 3, w);
    let top = 7;
    let bottom = c.height().saturating_sub(1);
    let rows = bottom.saturating_sub(top + 1);
    let left = w * 40 / 100;
    let xr = 1 + left + 2;
    let rw = w.saturating_sub(left + 2);
    intent(m, c, &d, 1, top, left, rows);
    c.vrule(xr - 1, top, rows, Ink::Line);
    health(m, c, &d, xr, top, rw, rows);
    fitted_keys(c, &keys::row(On::Agent, &KEYS), &format!("@agent/{agent}"));
    0
}

/// The lease left of its claim, how long it is, and its tone.
fn lease(m: &Model<'_>, d: &AgentDetail) -> Option<(SignedDuration, LeaseLength, Tone)> {
    let claim = d.task.as_ref()?.claim.as_ref()?;
    let left = claim.lease_until.duration_since(m.now);
    let tone = if left <= SignedDuration::ZERO {
        Tone::Alarm
    } else if left < m.lease_warn {
        Tone::Warn
    } else {
        Tone::Calm
    };
    Some((left, LeaseLength::of(claim), tone))
}

/// The name, what it is on, the lease ring and its identity's chips.
fn head(m: &Model<'_>, c: &mut Canvas, d: &AgentDetail, x: u16, y: u16, w: u16) {
    let glyph = if d.task.is_some() { "◑ " } else { "○ " };
    let at = c.text(x, y, glyph, Pen::bold(Ink::Fg));
    let at = c.text(at, y, &d.agent.to_string(), Pen::bold(Ink::Fg));
    let on = match &d.task {
        Some(t) => {
            let more = if d.more_claims > 0 {
                format!(" (+{} more)", d.more_claims)
            } else {
                String::new()
            };
            format!("working on {} · {}{more}", t.id, t.title.as_str())
        }
        None => "holds no claim".to_owned(),
    };
    let ring_x = (x + w).saturating_sub(4);
    let end = c.text_in(
        at + 2,
        y,
        &on,
        ring_x.saturating_sub(at + 16),
        Pen::new(Ink::Fg2),
    );
    if let Some(t) = &d.task {
        c.hot(
            Rect::new(at + 2, y, end.saturating_sub(at + 2), 1),
            Target::Task(t.id.clone()),
        );
    }
    if let Some((left, length, tone)) = lease(m, d) {
        let words = if left <= SignedDuration::ZERO {
            "lease ran out".to_owned()
        } else {
            format!("lease {} left", short(left))
        };
        right(
            c,
            at,
            ring_x.saturating_sub(1),
            y,
            &words,
            Pen::new(tone.ink()),
        );
        right(
            c,
            at,
            ring_x.saturating_sub(1),
            y + 1,
            &format!("of {}", length.words()),
            Pen::new(Ink::Fg3),
        );
        c.mark(Rect::new(ring_x, y, 4, 2), m.ring(length, left, tone));
    }
    let mut items: Vec<(String, Pen)> = Vec::new();
    let quiet = Pen::new(Ink::Fg2);
    if let Some(make) = &d.make {
        items.push((make.words(), Pen::new(Ink::Fg)));
    }
    items.push((format!("role {}", d.role.name()), quiet));
    if let Some(v) = &d.view {
        if let Some(l) = &v.launcher {
            items.push((format!("launcher {l}"), quiet));
        }
        if let Some(r) = &v.run {
            items.push((format!("run {r}"), quiet));
        }
        items.push((format!("machine {}", v.machine), quiet));
        items.push((format!("first seen {}", when(m, v.first_seen)), quiet));
        items.push((format!("seen {} ago", m.ago(v.last_seen)), quiet));
    } else {
        items.push(("not in the agents list".to_owned(), Pen::new(Ink::Fg3)));
    }
    items.push((
        d.unread.map_or_else(
            || "inbox unread: n/a".to_owned(),
            |n| format!("inbox {n:.0} unread"),
        ),
        quiet,
    ));
    items.push(("push target: n/a".to_owned(), Pen::new(Ink::Fg3)));
    // The chips stop short of the lease's words and ring.
    chips(c, x + 2, y + 1, ring_x.saturating_sub(x + 14), &items);
    if let Some(why) = &d.failure {
        c.text_in(
            x + 2,
            y + 2,
            &format!("▲ not all read in full: {why}"),
            w.saturating_sub(8),
            Pen::new(Ink::Warn),
        );
    } else if !d.full && d.task.is_some() {
        c.text_in(
            x + 2,
            y + 2,
            "its task's events are read when it opens",
            w.saturating_sub(8),
            Pen::new(Ink::Fg3),
        );
    }
}

/// The left column: intent, the plan, the notes and the peek.
fn intent(m: &Model<'_>, c: &mut Canvas, d: &AgentDetail, x: u16, y: u16, w: u16, rows: u16) {
    let bottom = y + rows;
    section(
        c,
        x,
        y,
        w,
        "INTENT",
        &[("from the brief", Pen::new(Ink::Fg3))],
    );
    let mut row = y + 1;
    if d.intent.is_empty() {
        c.text_in(
            x,
            row,
            if d.task.is_some() {
                "no brief"
            } else {
                "no task"
            },
            w,
            Pen::new(Ink::Fg3),
        );
        row += 1;
    }
    for line in markdown::wrap_plain(&d.intent, w, 4) {
        c.text_in(x, row, &line, w, Pen::new(Ink::Fg));
        row += 1;
    }
    row += 1;
    row = plan(m, c, d, x, row, w, bottom);
    row += 1;
    let peek_rows = 4;
    // No count of notes that weren't read.
    let n = if d.notes_read {
        d.notes.len().to_string()
    } else {
        String::new()
    };
    section(
        c,
        x,
        row,
        w,
        "NOTES",
        &[
            (&n, Pen::new(Ink::Fg2)),
            ("· newest first", Pen::new(Ink::Fg3)),
        ],
    );
    row += 1;
    if let Some(said) = &d.notes_as_of {
        // Above the notes, so it is read before them.
        for line in markdown::wrap_plain(said, w, 2) {
            c.text_in(x, row, &line, w, Pen::new(Ink::Warn));
            row += 1;
        }
    } else if d.notes.is_empty() {
        c.text_in(x, row, no_notes(d), w, Pen::new(Ink::Fg3));
        row += 1;
    }
    for note in &d.notes {
        if row + peek_rows >= bottom {
            break;
        }
        let at = c.text(x, row, &m.clock(note.created_at), Pen::new(Ink::Fg3));
        let kind = note.kind.to_string();
        let ink = if kind == "question" {
            Ink::You
        } else {
            Ink::Fg2
        };
        let at = c.text_in(at + 2, row, &format!("{kind:<9}"), 9, Pen::new(ink));
        c.text_in(
            at + 1,
            row,
            &markdown::first_sentence(&note.body),
            (x + w).saturating_sub(at + 1),
            Pen::new(Ink::Fg),
        );
        row += 1;
    }
    row += 1;
    if row + 2 <= bottom {
        section(
            c,
            x,
            row,
            w,
            "PEEK",
            &[("last lines of its Rex pane", Pen::new(Ink::Fg3))],
        );
        not_yet(
            c,
            x,
            row + 1,
            w,
            "a read-only rex capture is DESIGN.md §11, question 4",
        );
    }
}

/// The plan the agent posted, ticked as it ticked it; returns the row after it.
fn plan(
    m: &Model<'_>,
    c: &mut Canvas,
    d: &AgentDetail,
    x: u16,
    y: u16,
    w: u16,
    bottom: u16,
) -> u16 {
    let when = d
        .plan
        .as_ref()
        .map_or_else(String::new, |p| format!("note {}", m.clock(p.at)));
    section(
        c,
        x,
        y,
        w,
        "ITS PLAN",
        &[
            (&when, Pen::new(Ink::Fg3)),
            ("· ticked by its own notes", Pen::new(Ink::Fg3)),
        ],
    );
    let mut row = y + 1;
    let Some(p) = &d.plan else {
        for line in markdown::wrap_plain(no_plan(d), w, 2) {
            c.text_in(x, row, &line, w, Pen::new(Ink::Fg3));
            row += 1;
        }
        return row;
    };
    let current = p.steps.iter().position(|(_, done)| !done);
    let most = usize::from(bottom.saturating_sub(row + 8).max(2));
    for (i, (text, done)) in p.steps.iter().enumerate().take(most) {
        let (mark, ink) = match (done, Some(i) == current) {
            (true, _) => ("✓", Ink::Fg2),
            (false, true) => ("◑", Ink::Fg),
            (false, false) => ("○", Ink::Fg3),
        };
        c.text(x, row, mark, Pen::new(ink));
        c.text_in(
            x + 2,
            row,
            text,
            w.saturating_sub(2),
            Pen::new(if *done { Ink::Fg2 } else { Ink::Fg }),
        );
        row += 1;
    }
    if p.steps.len() > most {
        c.text_in(
            x + 2,
            row,
            &format!("+{} more", p.steps.len() - most),
            w,
            Pen::new(Ink::Fg3),
        );
        row += 1;
    }
    let at = c.text_in(
        x,
        row,
        &format!(
            "{} of {} by its own notes · ",
            p.done(),
            counted(p.steps.len(), "step")
        ),
        w,
        Pen::new(Ink::Fg3),
    );
    c.text_in(
        at,
        row,
        "the agent says so",
        (x + w).saturating_sub(at),
        Pen::new(Ink::Warn),
    );
    row + 1
}

/// The right column: heartbeat, supervision, the track record, steering and its inbox.
fn health(m: &Model<'_>, c: &mut Canvas, d: &AgentDetail, x: u16, y: u16, w: u16, rows: u16) {
    let bottom = y + rows;
    let mut row = heartbeat(m, c, d, x, y, w) + 1;
    row = supervision(m, c, d, x, row, w) + 1;
    row = record(c, d, x, row, w) + 1;
    if row + 5 <= bottom {
        row = steer(c, d, x, row, w) + 1;
    }
    if row + 2 <= bottom {
        section(
            c,
            x,
            row,
            w,
            "ITS INBOX",
            &[("holder notices", Pen::new(Ink::Fg3))],
        );
        let unread = d.unread.map_or_else(
            || "unread: not in /metrics".to_owned(),
            |n| format!("{n:.0} unread (muster_inbox_unread)"),
        );
        let at = c.text_in(x, row + 1, &unread, w, Pen::new(Ink::Fg2));
        not_yet(
            c,
            at + 2,
            row + 1,
            (x + w).saturating_sub(at + 2),
            "its notices: DESIGN.md §8, item 6",
        );
    }
}

/// The heartbeat: its claim's last 3 hours, notes as dots; returns the row after it.
fn heartbeat(m: &Model<'_>, c: &mut Canvas, d: &AgentDetail, x: u16, y: u16, w: u16) -> u16 {
    section(
        c,
        x,
        y,
        w,
        "HEARTBEAT",
        &[(
            &format!("last {} · the claim, notes", short(HEARTBEAT)),
            Pen::new(Ink::Fg3),
        )],
    );
    let label = 10;
    let Some(t) = &d.task else {
        not_yet(c, x, y + 1, w, "it holds no claim");
        return y + 2;
    };
    let span = HEARTBEAT.as_secs_f64() / 60.0;
    let ago = |at: jiff::Timestamp| m.drawn_age(m.now.duration_since(at)).as_secs_f64() / 60.0;
    let claimed = t.claim.as_ref().map(|cl| ago(cl.claimed_at));
    let notes: Vec<f64> = d
        .notes
        .iter()
        .map(|n| ago(n.created_at))
        .filter(|a| *a <= span)
        .collect();
    // A silence is only as long as the notes were read.
    let quiet_from = d
        .notes
        .first()
        .map(|n| n.created_at)
        .or_else(|| t.claim.as_ref().map(|cl| cl.claimed_at))
        .filter(|at| {
            d.seen_until
                .is_some_and(|until| until.duration_since(*at) >= crate::model::QUIET_AFTER)
        })
        .map(ago);
    // Past what was read, nothing is drawn as silence.
    let unread_from = match d.seen_until {
        None => Some(claimed.unwrap_or(span).min(span)),
        Some(until) => (until < m.now).then(|| ago(until).min(span)),
    };
    c.text(x, y + 1, "notes", Pen::new(Ink::Fg2));
    c.mark(
        Rect::new(x + label, y + 1, w.saturating_sub(label), 2),
        Graphic::Timeline {
            span,
            notes,
            claimed,
            quiet_from,
            unread_from,
        },
    );
    let hours = format!("−{}", short(HEARTBEAT));
    let at = c.text(x + label, y + 3, &hours, Pen::new(Ink::Fg3));
    right(c, x + label, x + w, y + 3, "now", Pen::new(Ink::Fg3));
    if unread_from.is_some() {
        let words = d.seen_until.map_or_else(
            || "░ notes not read".to_owned(),
            |until| format!("░ notes not read since {}", m.clock(until)),
        );
        let room = (x + w).saturating_sub(at + 6);
        c.text_in(at + 2, y + 3, &words, room, Pen::new(Ink::Warn));
    }
    c.text(x, y + 4, "lease", Pen::new(Ink::Fg2));
    not_yet(
        c,
        x + label,
        y + 4,
        w.saturating_sub(label),
        "its sawtooth: a renewal writes no event",
    );
    c.text(x, y + 5, "turns", Pen::new(Ink::Fg2));
    not_yet(
        c,
        x + label,
        y + 5,
        w.saturating_sub(label),
        "turns and tokens aren't recorded",
    );
    y + 6
}

/// One bullet of supervision in `area` (two rows): a label on two rows, the bar, and
/// its words under it.
fn bullet(
    m: &Model<'_>,
    c: &mut Canvas,
    area: Rect,
    label: [&str; 2],
    since: SignedDuration,
    tolerance: Option<SignedDuration>,
    words: &str,
) {
    let (x, y, w) = (area.x, area.y, area.width);
    let lw = 16;
    c.text(x, y, label[0], Pen::new(Ink::Fg2));
    c.text(x, y + 1, label[1], Pen::new(Ink::Fg2));
    let mins = m.drawn_age(since).as_secs_f64() / 60.0;
    let tol = tolerance.map(|t| t.as_secs_f64() / 60.0);
    let max = tol
        .map_or(mins * 1.25, |t| t * 1.5)
        .max(mins * 1.1)
        .max(60.0);
    let tone = if tolerance.is_some_and(|t| since > t) {
        Tone::Warn
    } else {
        Tone::Calm
    };
    c.mark(
        Rect::new(x + lw, y, w.saturating_sub(lw), 1),
        Graphic::Bullet {
            value: mins,
            max,
            marker: tol,
            tone,
        },
    );
    let at = c.text(x + lw, y + 1, &short(since), Pen::bold(tone.ink()));
    c.text_in(
        at,
        y + 1,
        words,
        (x + w).saturating_sub(at),
        Pen::new(Ink::Fg3),
    );
}

/// Supervision: since a person and since the orchestrator acted, against the tolerance;
/// returns the row after it.
fn supervision(m: &Model<'_>, c: &mut Canvas, d: &AgentDetail, x: u16, y: u16, w: u16) -> u16 {
    section(
        c,
        x,
        y,
        w,
        "SUPERVISION",
        &[("how long it has run without you", Pen::new(Ink::Fg3))],
    );
    let Some(t) = &d.touch else {
        not_yet(c, x, y + 1, w, "it holds no claim");
        return y + 2;
    };
    if !d.full {
        c.text_in(x, y + 1, UNSUPERVISED_UNREAD, w, Pen::new(Ink::Fg3));
        return y + 2;
    }
    let tolerance = t.tolerance.map(|(d, _)| d);
    bullet(
        m,
        c,
        Rect::new(x, y + 1, w, 2),
        ["since you", "touched it"],
        t.since_human,
        tolerance,
        &tolerance_words(t),
    );
    bullet(
        m,
        c,
        Rect::new(x, y + 3, w, 2),
        ["since the", "orchestrator"],
        t.since_orchestrator,
        None,
        &orchestrator_words(m, t),
    );
    let mut row = y + 5;
    if let Some(said) = runs_unread(t, &d.record) {
        c.text_in(x, row, &said, w, Pen::new(Ink::Warn));
        row += 1;
    }
    for line in markdown::wrap_plain(&who(t), w, 2) {
        c.text_in(x, row, &line, w, Pen::new(Ink::Fg3));
        row += 1;
    }
    row
}

/// The orchestrator's bullet in words: who last acted, and when.
fn orchestrator_words(m: &Model<'_>, t: &Touch) -> String {
    match (&t.orchestrator, t.orchestrated) {
        (Some(o), Some(at)) => format!(" · {o} last acted at {}", m.clock(at)),
        (Some(o), None) if t.recorded => format!(" · {o} hasn't acted since the claim"),
        (Some(o), None) => {
            format!(" · no orchestrator acted since the claim ({o} is the first responder)")
        }
        (None, _) => " · no orchestrator acted since the claim".to_owned(),
    }
}

/// Why there are no bullets before the task is read in full: who touched it isn't known.
const UNSUPERVISED_UNREAD: &str = "its events aren't read yet";

/// What stands for no notes: none, or that they weren't read.
const fn no_notes(d: &AgentDetail) -> &'static str {
    if d.notes_read {
        "none read"
    } else {
        "notes not read yet"
    }
}

/// What stands for no plan: none among the notes, or that they weren't read.
fn no_plan(d: &AgentDetail) -> &'static str {
    if d.notes_read {
        "none posted: none of its notes has a task list (- [ ] a step)"
    } else if d.notes_as_of.is_some() {
        "plan not read (server busy)"
    } else {
        "plan not read yet"
    }
}

/// What the two bullets measure.
fn who(t: &Touch) -> String {
    let orchestrator = if t.recorded {
        "the one its launcher recorded"
    } else {
        "a non-holder with no launcher"
    };
    format!(
        "you = an agent named {} · orchestrator = {orchestrator}",
        Agent::HUMAN
    )
}

/// Why too few runs for a tolerance may not be too few: tasks of the record not read.
fn runs_unread(t: &Touch, r: &Record) -> Option<String> {
    let unread = r.tasks.saturating_sub(r.read);
    (t.tolerance.is_none() && unread > 0).then(|| {
        format!(
            "tolerance: {} not read, their runs not counted",
            counted(unread, "task")
        )
    })
}

/// The tolerance in words.
fn tolerance_words(t: &Touch) -> String {
    let since = t
        .human
        .map_or_else(|| " · none since the claim".to_owned(), |_| String::new());
    match t.tolerance {
        Some((d, n)) => format!(
            "{since} · tolerance ~{} (median run without a person, {})",
            short(d),
            counted(n, "run")
        ),
        None => format!(
            "{since} · tolerance: not enough history ({} of {})",
            t.runs,
            counted(crate::agent_detail::TOLERANCE_RUNS, "run")
        ),
    }
}

/// One of the record's figures: a number, what it counts, and how many tasks it leaves
/// out because what it counts from wasn't read.
struct Figure {
    value: String,
    what: &'static str,
    ink: Ink,
    unread: usize,
}

impl Figure {
    /// What stands beside a number that leaves tasks out.
    fn not_read(&self) -> Option<String> {
        (self.unread > 0).then(|| format!("{} not read", self.unread))
    }
}

/// What stands for a number when nothing it counts from was read.
const NO_NUMBER: &str = "–";

/// The record's figures, in two rows of four.
fn figures(r: &Record, role: Role) -> [Figure; 8] {
    // What the task list says of every task.
    let listed = |v: usize, what| Figure {
        value: v.to_string(),
        what,
        ink: Ink::Fg,
        unread: 0,
    };
    // What only the events of the tasks read in full say.
    let unread = r.tasks.saturating_sub(r.read);
    let events = |value: String, what| Figure {
        value: if unread > 0 && r.read == 0 {
            NO_NUMBER.to_owned()
        } else {
            value
        },
        what,
        ink: Ink::Fg,
        unread,
    };
    // What the audits of the closes judged say.
    let audits = |value: String, what, ink| {
        let none = r.unjudged > 0 && r.judged == 0;
        Figure {
            value: if none { NO_NUMBER.to_owned() } else { value },
            what,
            ink: if none { Ink::Fg } else { ink },
            unread: r.unjudged,
        }
    };
    let n = |v: usize| v.to_string();
    let median = r.median_claim.map_or_else(|| NO_NUMBER.to_owned(), short);
    match role {
        Role::Worker => [
            listed(r.tasks, noun(r.tasks, "task held", "tasks held")),
            listed(r.done, "closed done"),
            events(n(r.released), "released"),
            audits(
                format!("{}/{}", r.audited, r.due),
                noun(r.due, "close audited", "closes audited"),
                Ink::Fg,
            ),
            audits(
                n(r.missed),
                if r.missed == 1 {
                    "missed audit · fail"
                } else {
                    "missed audits · fail"
                },
                if r.missed > 0 { Ink::Alarm } else { Ink::Fg },
            ),
            events(
                n(r.expired),
                noun(r.expired, "lease expiry", "lease expiries"),
            ),
            events(median, "median claim"),
            events(n(r.taken_back), "taken back"),
        ],
        Role::Auditor => [
            listed(r.tasks, noun(r.tasks, "audit held", "audits held")),
            listed(r.done, "closed done"),
            events(n(r.released), "released"),
            listed(r.other, "closed otherwise"),
            listed(r.open, "open"),
            events(
                n(r.expired),
                noun(r.expired, "lease expiry", "lease expiries"),
            ),
            events(median, "median claim"),
            events(n(r.taken_back), "taken back"),
        ],
    }
}

/// The track record; returns the row after it.
fn record(c: &mut Canvas, d: &AgentDetail, x: u16, y: u16, w: u16) -> u16 {
    let make = d
        .make
        .as_ref()
        .map_or_else(|| d.agent.to_string(), crate::focus::Make::words);
    let after = format!(
        "{make} · {} role · last {}",
        d.role.name(),
        days(RECORD_WITHIN)
    );
    section(c, x, y, w, "TRACK RECORD", &[(&after, Pen::new(Ink::Fg3))]);
    let col = w / 4;
    let room = col.saturating_sub(1);
    let figures = figures(&d.record, d.role);
    // What a number leaves out stands beside it where each fits, else on a row of its
    // own under its label.
    let beside = figures.iter().all(|f| {
        f.not_read()
            .is_none_or(|n| width(&f.value) + width(" · ") + width(&n) <= usize::from(room))
    });
    let tall = if beside { 2 } else { 3 };
    for (i, f) in figures.iter().enumerate() {
        let i = u16::try_from(i).unwrap_or(0);
        let cx = x + col * (i % 4);
        let cy = y + 1 + (i / 4) * tall;
        let end = c.text_in(cx, cy, &f.value, room, Pen::bold(f.ink));
        c.text_in(cx, cy + 1, f.what, room, Pen::new(Ink::Fg2));
        let Some(n) = f.not_read() else { continue };
        let pen = Pen::new(Ink::Warn);
        if beside {
            c.text_in(
                end,
                cy,
                &format!(" · {n}"),
                (cx + room).saturating_sub(end),
                pen,
            );
        } else {
            c.text_in(cx, cy + 2, &n, room, pen);
        }
    }
    let foot = record_foot(&d.record);
    c.text_in(x, y + 1 + 2 * tall, &foot, w, Pen::new(Ink::Fg3));
    y + 2 + 2 * tall
}

/// The record's foot: how audits are counted, and how much was read.
fn record_foot(r: &Record) -> String {
    let before = if r.before_audits > 0 {
        format!(
            " · {} from before audit tasks began: no audit recorded, not counted",
            r.before_audits
        )
    } else {
        String::new()
    };
    format!(
        "audits are linked audit tasks; a missed audit counts as a fail{before} · {} of {} read in full",
        r.read, r.tasks
    )
}

/// The steering rows: what each does and its command.
fn steer_rows(d: &AgentDetail) -> [(&'static str, String); 4] {
    let run = d
        .view
        .as_ref()
        .and_then(|v| v.run.clone())
        .unwrap_or_else(|| d.agent.name().to_owned());
    let task = d
        .task
        .as_ref()
        .map_or_else(|| "<task>".to_owned(), |t| t.id.to_string());
    [
        ("message", format!("$ rex-agent tell {run} \"…\"")),
        ("its task", format!("$ muster show {task} --notes")),
        (
            "take back",
            format!("$ muster block {task} --force … && muster unblock {task}"),
        ),
        ("release", format!("$ rex-agent close {run}")),
    ]
}

/// The steering commands: v1 shows each command, not a button; returns the row after.
fn steer(c: &mut Canvas, d: &AgentDetail, x: u16, y: u16, w: u16) -> u16 {
    section(
        c,
        x,
        y,
        w,
        "STEER",
        &[(
            "later: v1 shows the command, not the button",
            Pen::new(Ink::Fg3),
        )],
    );
    for (i, (what, cmd)) in steer_rows(d).iter().enumerate() {
        let row = y + 1 + u16::try_from(i).unwrap_or(0);
        c.text_in(x, row, &format!("[{what}]"), 12, Pen::new(Ink::Fg3));
        c.text_in(x + 13, row, cmd, w.saturating_sub(13), Pen::new(Ink::Fg2));
    }
    y + 5
}

/// The narrow form: the same reading order, as text.
fn narrow(m: &Model<'_>, c: &mut Canvas, d: &AgentDetail, scroll: u16) -> u16 {
    sheet::narrow_head(m, c, "Agent");
    let room = c.width().saturating_sub(2);
    let mut l = Lines::new(room);
    l.add(&[
        (
            if d.task.is_some() { "◑ " } else { "○ " }.to_owned(),
            Pen::bold(Ink::Fg),
        ),
        (d.agent.to_string(), Pen::bold(Ink::Fg)),
    ]);
    match &d.task {
        Some(t) => l.text(
            format!("working on {} · {}", t.id, t.title.as_str()),
            Pen::new(Ink::Fg2),
        ),
        None => l.text("holds no claim", Pen::new(Ink::Fg2)),
    }
    if let Some((left, length, tone)) = lease(m, d) {
        let mut runs = vec![("lease ".to_owned(), Pen::new(Ink::Fg2))];
        runs.extend(text_runs(&m.ring(length, left, tone), 4));
        runs.push((
            format!(" {} left of {}", short(left), length.words()),
            Pen::new(tone.ink()),
        ));
        l.add(&runs);
    }
    let mut id = vec![format!("role {}", d.role.name())];
    if let Some(make) = &d.make {
        id.insert(0, make.words());
    }
    if let Some(v) = &d.view {
        id.extend(v.launcher.iter().map(|l| format!("launcher {l}")));
        id.extend(v.run.iter().map(|r| format!("run {r}")));
        id.push(format!("machine {}", v.machine));
        id.push(format!("first seen {}", when(m, v.first_seen)));
        id.push(format!("seen {} ago", m.ago(v.last_seen)));
    } else {
        id.push("not in the agents list".to_owned());
    }
    l.text(id.join(" · "), Pen::new(Ink::Fg3));
    l.title("INTENT", "from the brief");
    l.text(
        if d.intent.is_empty() {
            "none".to_owned()
        } else {
            d.intent.clone()
        },
        Pen::new(Ink::Fg),
    );
    l.title("ITS PLAN", "the agent says so");
    match &d.plan {
        Some(p) => {
            for (text, done) in &p.steps {
                l.add(&[
                    (
                        if *done { "✓ " } else { "○ " }.to_owned(),
                        Pen::new(Ink::Fg2),
                    ),
                    (text.clone(), Pen::new(Ink::Fg)),
                ]);
            }
            l.text(
                format!(
                    "{} of {} by its own notes",
                    p.done(),
                    counted(p.steps.len(), "step")
                ),
                Pen::new(Ink::Warn),
            );
        }
        None if !d.notes_read => l.text(no_plan(d), Pen::new(Ink::Fg3)),
        None => l.text("none posted", Pen::new(Ink::Fg3)),
    }
    narrow_rest(m, &mut l, d);
    let most = sheet::scrolled(c, &l.lines, 2, scroll);
    own_row(c, On::Agent, &NARROW_KEYS, &format!("@agent/{}", d.agent));
    most
}

/// How many notes the detail read, and up to when.
fn notes_read(m: &Model<'_>, d: &AgentDetail) -> String {
    match d.seen_until {
        Some(until) if until < m.now => {
            format!(
                "{} up to {}",
                counted(d.notes.len(), "note"),
                m.clock(until)
            )
        }
        _ if d.notes_read => counted(d.notes.len(), "note"),
        _ => "notes not read".to_owned(),
    }
}

/// The narrow form after the plan: supervision, the record, notes, heartbeat and inbox.
fn narrow_rest(m: &Model<'_>, l: &mut Lines, d: &AgentDetail) {
    l.title("SUPERVISION", "without you");
    match &d.touch {
        Some(_) if !d.full => l.text(UNSUPERVISED_UNREAD, Pen::new(Ink::Fg3)),
        Some(t) => {
            l.text(
                format!(
                    "since you touched it {}{}",
                    short(t.since_human),
                    tolerance_words(t)
                ),
                Pen::new(Ink::Fg),
            );
            l.text(
                format!(
                    "since the orchestrator {}{}",
                    short(t.since_orchestrator),
                    orchestrator_words(m, t)
                ),
                Pen::new(Ink::Fg2),
            );
            if let Some(said) = runs_unread(t, &d.record) {
                l.text(said, Pen::new(Ink::Warn));
            }
            l.text(who(t), Pen::new(Ink::Fg3));
        }
        None => l.text("it holds no claim", Pen::new(Ink::Fg3)),
    }
    let make = d
        .make
        .as_ref()
        .map_or_else(|| d.agent.to_string(), crate::focus::Make::words);
    l.title(
        "TRACK RECORD",
        &format!("{make} · {} · {}", d.role.name(), days(RECORD_WITHIN)),
    );
    for f in figures(&d.record, d.role) {
        let mut runs = vec![
            (format!("{} ", f.value), Pen::bold(f.ink)),
            (f.what.to_owned(), Pen::new(Ink::Fg2)),
        ];
        if let Some(n) = f.not_read() {
            runs.push((format!(" · {n}"), Pen::new(Ink::Warn)));
        }
        l.add(&runs);
    }
    l.text(record_foot(&d.record), Pen::new(Ink::Fg3));
    l.title("NOTES", "newest first");
    if let Some(said) = &d.notes_as_of {
        l.text(said.clone(), Pen::new(Ink::Warn));
    } else if d.notes.is_empty() {
        l.text(no_notes(d), Pen::new(Ink::Fg3));
    }
    for n in &d.notes {
        l.add(&[
            (format!("{} ", m.clock(n.created_at)), Pen::new(Ink::Fg3)),
            (format!("{} ", n.kind), Pen::new(Ink::Fg2)),
            (markdown::first_sentence(&n.body), Pen::new(Ink::Fg)),
        ]);
    }
    l.title("HEARTBEAT", "turns and tokens: not recorded");
    if let Some(t) = d.task.as_ref().and_then(|t| t.claim.as_ref()) {
        let notes = notes_read(m, d);
        l.text(
            format!("claimed {} · {notes}", m.clock(t.claimed_at)),
            Pen::new(Ink::Fg2),
        );
    }
    l.title("STEER", "later: v1 shows the command, not the button");
    for (what, cmd) in steer_rows(d) {
        l.add(&[
            (format!("[{what}] "), Pen::new(Ink::Fg3)),
            (cmd, Pen::new(Ink::Fg2)),
        ]);
    }
    l.title("PEEK", "last lines of its Rex pane");
    l.text(
        "not available yet: a read-only rex capture is DESIGN.md §11, question 4",
        Pen::new(Ink::Fg3),
    );
    l.title("ITS INBOX", "");
    l.text(
        d.unread.map_or_else(
            || "unread: not in /metrics".to_owned(),
            |n| format!("{n:.0} unread"),
        ),
        Pen::new(Ink::Fg2),
    );
    l.text(
        "its notices: not available yet (DESIGN.md §8, item 6)",
        Pen::new(Ink::Fg3),
    );
}
