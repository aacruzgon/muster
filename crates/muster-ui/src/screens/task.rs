//! Task detail (wireframe 05): what backs this close. The header states the verdict and
//! the evidence ladder's count; then the brief, acceptance (claimed, never verified by
//! what Muster records yet), the report and the notes; the provenance chain, each step
//! marked by its source; the links, the claims, cost (later) and the source legend; the
//! task's lane; and who was told. Its narrow form, below 100 columns and on `t`, keeps
//! that reading order as text, and is the text twin of `@<task>`.

#![expect(
    clippy::many_single_char_names,
    reason = "layout: x, y and w are a column, a row and a width in cells, c the canvas, m the model, p the provenance"
)]

use jiff::Timestamp;
use muster_api::{DecisionView, NoteView};
use muster_core::{DecisionAddressee, Status, TaskId};
use ratatui_core::layout::Rect;

use super::sheet::{self, Lines, chips, crumbs, right, text_runs, when};
use super::{
    NARROW_BELOW, Screen, fitted_keys, not_yet, own_row, section, share_cell, tab_row, too_narrow,
};
use crate::canvas::{Canvas, Pen, Target, width};
use crate::focus::{is_outside, outside_line};
use crate::graphic::{Graphic, Rung};
use crate::keys::{self, Does, On, Want, may, must};
use crate::markdown;
use crate::model::{Display, Model, short};
use crate::provenance::{Provenance, Source, Step, Story};
use crate::runs::{Ladder, StepRung};
use crate::theme::Ink;
use crate::words::counted;

/// The keys of the wide form.
const KEYS: [Want; 6] = [
    must(Does::Brief),
    must(Does::ItsAgent),
    may(Does::TextForm),
    must(Does::Back),
    may(Does::ReadNow),
    must(Does::Quit),
];

/// The narrow form's own, before the common ones. The ones that must be there keep their
/// place whatever the address takes; a narrow pane drops the words, then the others.
const NARROW_KEYS: [Want; 4] = [
    must(Does::Back),
    must(Does::Move).saying("scroll"),
    must(Does::Brief),
    must(Does::ItsAgent),
];

/// `own` with the key that reads what people from outside wrote after its `after` first ones, on
/// a task that has any.
fn with_outside(p: &Provenance, own: &[Want], after: usize, key: Want) -> Vec<Want> {
    let mut keys = own.to_vec();
    if p.notes.iter().any(is_outside) {
        keys.insert(after, key);
    }
    keys
}

/// What a row shows of a note: its first sentence, or the length and the link of one from
/// outside.
fn said(n: &NoteView) -> String {
    outside_line(n).unwrap_or_else(|| markdown::first_sentence(&n.body))
}

/// Draws task `id` over `from`'s tab row: the wide form, or the narrow form below
/// [`NARROW_BELOW`] columns or when `text` asks for it, scrolled by `scroll`. Returns the
/// largest scroll that still shows the narrow form's last line (0 for the wide form).
pub fn draw(
    m: &Model<'_>,
    c: &mut Canvas,
    from: Screen,
    id: &TaskId,
    text: bool,
    scroll: u16,
) -> u16 {
    if too_narrow(c) {
        return 0;
    }
    let address = format!("@{id}");
    let Some(p) = Provenance::new(m, id) else {
        tab_row(m, c, from);
        crumbs(m, c, from, &id.to_string());
        let room = c.width().saturating_sub(2);
        c.text_in(
            1,
            3,
            &format!("{id} isn't in the task list."),
            room,
            Pen::new(Ink::Fg),
        );
        c.text_in(
            1,
            4,
            &format!("$ muster show {id} --notes"),
            room,
            Pen::new(Ink::Fg2),
        );
        own_row(c, On::Task, &[must(Does::Back)], &address);
        return 0;
    };
    if text || c.width() < NARROW_BELOW {
        return narrow(m, c, &p, scroll);
    }
    tab_row(m, c, from);
    crumbs(m, c, from, &id.to_string());
    let w = c.width().saturating_sub(2);
    head(m, c, &p, 1, 3, w);
    let bottom = c.height().saturating_sub(1);
    // The lane's six rows, then who was told: its head, its notices and the line on
    // what can't be read, each block after a blank row.
    let lower = 10 + u16::try_from(p.told.len()).unwrap_or(0).min(4);
    let top = 6;
    let rows = bottom.saturating_sub(top + lower).max(8);
    let left = w * 38 / 100;
    let middle = w * 36 / 100;
    let right_w = w.saturating_sub(left + middle + 4);
    let xm = 1 + left + 2;
    let xr = xm + middle + 2;
    brief(m, c, &p, 1, top, left, rows);
    c.vrule(xm - 1, top, rows, Ink::Line);
    chain(m, c, &p, xm, top, middle, rows);
    c.vrule(xr - 1, top, rows, Ink::Line);
    facts(m, c, &p, xr, top, right_w, rows);
    let y = top + rows + 1;
    let y = lane(m, c, &p, 1, y, w);
    told(m, c, &p, 1, y + 1, w, bottom.saturating_sub(y + 1));
    let keys = with_outside(&p, &KEYS, 2, must(Does::Outside));
    fitted_keys(c, &keys::row(On::Task, &keys), &address);
    0
}

/// The task's status in words: `closed · done`, `claimed · mac:r4-notifier`.
fn status_words(p: &Provenance) -> String {
    let t = &p.task;
    match p.display {
        Display::Closed => {
            let outcome = t
                .outcome
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            format!("closed · {outcome}")
        }
        Display::Claimed => match &t.claim {
            Some(c) => format!("claimed · {}", c.agent),
            None => "claimed".to_owned(),
        },
        Display::OnYou => match &p.asks {
            Some(at) => format!("waits for your answer at {}", at.badge()),
            None => "blocked on you".to_owned(),
        },
        Display::Blocked => match t.blocked.as_ref().map(|b| b.on.to_string()) {
            Some(on) => format!("blocked on {on}"),
            None => "blocked".to_owned(),
        },
        Display::Waiting if let Some(at) = &p.gate => at.waiting_in(usize::MAX),
        Display::Waiting if p.maybe_ready => crate::model::PAST_THE_LIST.to_owned(),
        other => other.name().to_owned(),
    }
}

/// The verdict chip: `evidence: 4 of 7 rungs`, or of a run `gates: 4 of 6 passed`.
fn verdict(p: &Provenance) -> String {
    let (done, of) = (p.evidence(), p.rungs.len());
    if p.run.is_some() {
        format!("gates: {done} of {of} passed")
    } else {
        format!("evidence: {done} of {of} rungs")
    }
}

/// The status glyph's ink.
const fn glyph_ink(d: Display) -> Ink {
    match d {
        Display::OnYou => Ink::You,
        Display::Closed => Ink::Fg2,
        _ => Ink::Fg,
    }
}

/// The title and the chips under it.
fn head(m: &Model<'_>, c: &mut Canvas, p: &Provenance, x: u16, y: u16, w: u16) {
    let t = &p.task;
    let at = c.text(
        x,
        y,
        &format!("{} ", p.display.glyph()),
        Pen::bold(glyph_ink(p.display)),
    );
    let at = c.text(at, y, &t.id.to_string(), Pen::bold(Ink::Fg));
    c.text_in(
        at + 2,
        y,
        t.title.as_str(),
        (x + w).saturating_sub(at + 2),
        Pen::bold(Ink::Fg),
    );
    let mut items: Vec<(String, Pen)> = vec![
        (status_words(p), Pen::new(Ink::Fg)),
        (format!("p{}", t.priority.get()), Pen::new(Ink::Fg2)),
    ];
    let kind = t.kind.to_string();
    if kind != "task" {
        items.push((kind, Pen::new(Ink::Fg2)));
    }
    items.extend(
        t.labels
            .iter()
            .take(3)
            .map(|l| (l.clone(), Pen::new(Ink::Fg2))),
    );
    if let Some(parent) = p.links.iter().find(|l| l.kind == "parent") {
        items.push((
            format!("epic {} {}", parent.other, parent.title),
            Pen::new(Ink::Fg2),
        ));
    }
    let time = if p.display == Display::Closed {
        t.updated_at
    } else {
        t.created_at
    };
    items.push((when(m, time), Pen::new(Ink::Fg2)));
    items.push((verdict(p), Pen::bold(Ink::Pane).on(Ink::Fg)));
    if p.rungs.contains(&Rung::Breached) {
        let pen = Pen::bold(Ink::Pane).on(Ink::Alarm);
        items.push(("run breached".to_owned(), pen));
    }
    if let Some(serves) = &t.serves {
        let words = format!("serves {} · {} {}", serves.task, serves.step, serves.round);
        items.push((words, Pen::new(Ink::Fg2)));
    }
    if p.missed_audit {
        items.push((
            "missed audit".to_owned(),
            Pen::bold(Ink::Pane).on(Ink::Alarm),
        ));
    }
    if p.before_audits {
        items.push(("no audit recorded".to_owned(), Pen::new(Ink::Fg2)));
    }
    if p.audit().is_some_and(crate::provenance::Audit::stale) {
        items.push((
            "audit may be stale".to_owned(),
            Pen::bold(Ink::Fg).on(Ink::WarnBg),
        ));
    }
    // Last, so that a narrow pane drops it before the verdict: the chain's `created` step names
    // the creator too, for an imported task as well.
    if let Some(by) = &t.created_by {
        items.push((format!("created by {by}"), Pen::new(Ink::Fg2)));
    }
    chips(c, x + 2, y + 1, w.saturating_sub(2), &items);
    if let Some(why) = &p.failure {
        c.text_in(
            x + 2,
            y + 2,
            &format!("▲ not all read in full: {why}"),
            w,
            Pen::new(Ink::Warn),
        );
    } else if let Some(words) = partial_story(m, p) {
        c.text_in(x + 2, y + 2, &words, w, Pen::new(Ink::Fg3));
    }
}

/// What says that not all its events were read, when they weren't.
fn partial_story(m: &Model<'_>, p: &Provenance) -> Option<String> {
    let Story::Partial { since } = p.story else {
        return None;
    };
    Some(since.map_or_else(
        || "its events aren't read yet: they are read when it opens".to_owned(),
        |at| {
            format!(
                "its events since {} only: the rest are read when it opens",
                m.clock(at)
            )
        },
    ))
}

/// What stands for no claim rows: never claimed, or claimed with its events unread.
fn no_claims(p: &Provenance) -> &'static str {
    if p.task.claim_epoch.get() == 0 {
        "never claimed"
    } else {
        "not read yet"
    }
}

/// How long its claims were held and its leases lapsed.
fn held_and_lapsed(p: &Provenance) -> String {
    format!("held {} · lapsed {}", short(p.held), short(p.lapsed))
}

/// What [`held_and_lapsed`] is over when not every event was read.
const OF_EVENTS_READ: &str = "in events read";

/// What the acceptance criteria's marks stand for.
const CRITERIA: &str = "claimed = the worker's report says so; verified = an audit, test or check \
                        outside the worker: not recorded per criterion";

/// The left column: the brief, acceptance, the report and the notes.
fn brief(m: &Model<'_>, c: &mut Canvas, p: &Provenance, x: u16, y: u16, w: u16, rows: u16) {
    let bottom = y + rows;
    let t = &p.task;
    section(
        c,
        x,
        y,
        w,
        "BRIEF",
        &[("b: the whole task", Pen::new(Ink::Fg3))],
    );
    let mut row = y + 1;
    let body = markdown::flat(&t.body);
    if body.is_empty() {
        c.text_in(x, row, "no brief", w, Pen::new(Ink::Fg3));
        row += 1;
    }
    for line in markdown::wrap_plain(&body, w, 5) {
        c.text_in(x, row, &line, w, Pen::new(Ink::Fg));
        row += 1;
    }
    row += 1;
    let n = p.criteria.len().to_string();
    section(
        c,
        x,
        row,
        w,
        "ACCEPTANCE",
        &[
            (&n, Pen::new(Ink::Fg2)),
            ("· who says it is met", Pen::new(Ink::Fg3)),
        ],
    );
    row += 1;
    if p.criteria.is_empty() {
        c.text_in(x, row, "none given", w, Pen::new(Ink::Fg3));
        row += 1;
    }
    for crit in &p.criteria {
        if row >= bottom {
            break;
        }
        let (mark, said, ink) = if crit.claimed {
            ("◌", "claimed · report only", Ink::Warn)
        } else {
            ("○", "open", Ink::Fg3)
        };
        let tag = u16::try_from(width(said)).unwrap_or(0) + 2;
        c.text(x, row, mark, Pen::new(ink));
        c.text_in(
            x + 2,
            row,
            &crit.text,
            w.saturating_sub(tag + 2),
            Pen::new(Ink::Fg),
        );
        right(c, x, x + w, row, said, Pen::new(ink));
        row += 1;
    }
    for line in markdown::wrap_plain(CRITERIA, w, 2) {
        if row < bottom {
            c.text_in(x, row, &line, w, Pen::new(Ink::Fg3));
            row += 1;
        }
    }
    row += 1;
    if !t.decisions.is_empty() && row + 2 < bottom {
        row = questions(m, c, p, x, row, w, bottom) + 1;
    }
    if row + 2 < bottom {
        row = report(m, c, p, x, row, w, bottom);
    }
    if row + 2 < bottom {
        notes(m, c, p, x, row + 1, w, bottom);
    }
}

/// A question on the task as its two lines: its mark, whom it is to and who asked, with its
/// ink; then the question, its options and its answer.
fn question_lines(m: &Model<'_>, d: &DecisionView) -> (String, Ink, String) {
    let to = match &d.to {
        DecisionAddressee::Person => "you".to_owned(),
        DecisionAddressee::Agent(agent) => agent.to_string(),
    };
    let (mark, ink) = match (&d.answer, &d.to) {
        (Some(_), _) => ('✓', Ink::Fg2),
        (None, DecisionAddressee::Person) => ('◆', Ink::You),
        (None, DecisionAddressee::Agent(_)) => ('◇', Ink::Agent),
    };
    let head = format!("{mark} {} to {to} · {} · {}", d.n, d.by, m.ago(d.at));
    let mut text = format!("“{}”", markdown::flat(&d.question));
    if let Some(answer) = &d.answer {
        let by = d.answered_by.as_ref();
        let by = by.map_or_else(String::new, |by| format!("{by}: "));
        text = format!("{text} → {by}{}", markdown::flat(answer));
    } else if !d.options.is_empty() {
        let options: Vec<String> = d.options.iter().map(|o| markdown::flat(o)).collect();
        text = format!("{text} ({})", options.join(" / "));
    }
    (head, ink, text)
}

/// The task's questions: the open ones first, and of each the newest.
fn asked(p: &Provenance) -> Vec<&DecisionView> {
    let mut out: Vec<&DecisionView> = p.task.decisions.iter().collect();
    out.sort_by_key(|d| (d.answer.is_some(), std::cmp::Reverse(d.n)));
    out
}

/// How many of the task's questions are open: `1 open of 3`.
fn questions_open(p: &Provenance) -> String {
    let all = &p.task.decisions;
    let open = all.iter().filter(|d| d.answer.is_none()).count();
    format!("{open} open of {}", all.len())
}

/// The questions raised on the task, as many as fit; returns the row after them.
fn questions(
    m: &Model<'_>,
    c: &mut Canvas,
    p: &Provenance,
    x: u16,
    y: u16,
    w: u16,
    bottom: u16,
) -> u16 {
    let open = questions_open(p);
    section(c, x, y, w, "QUESTIONS", &[(&open, Pen::new(Ink::Fg2))]);
    let mut row = y + 1;
    let all = asked(p);
    // They leave the report and the notes some rows.
    let end = bottom.min(y + 2 + (bottom - y) / 2);
    for (i, d) in all.iter().enumerate() {
        let (head, ink, text) = question_lines(m, d);
        let lines = markdown::wrap_plain(&text, w.saturating_sub(2), 2);
        let rows = 1 + u16::try_from(lines.len()).unwrap_or(0);
        if row + rows > end {
            let more = format!("+{} more · t: every question", all.len() - i);
            c.text_in(x, row, &more, w, Pen::new(Ink::Fg3));
            return row + 1;
        }
        c.text_in(x, row, &head, w, Pen::new(ink));
        for (line, y) in lines.iter().zip(row + 1..) {
            c.text_in(x + 2, y, line, w.saturating_sub(2), Pen::new(Ink::Fg));
        }
        row += rows;
    }
    row
}

/// The report, quoted; returns the row after it.
fn report(
    m: &Model<'_>,
    c: &mut Canvas,
    p: &Provenance,
    x: u16,
    y: u16,
    w: u16,
    bottom: u16,
) -> u16 {
    let t = &p.task;
    let by = match (p.holder(), p.display == Display::Closed) {
        (Some(h), true) => format!("{h} · {}", m.clock(t.updated_at)),
        (Some(h), false) => h.to_string(),
        (None, _) => String::new(),
    };
    section(c, x, y, w, "REPORT", &[(&by, Pen::new(Ink::Fg3))]);
    let mut row = y + 1;
    if let Some(text) = t
        .report
        .as_deref()
        .map(markdown::flat)
        .filter(|r| !r.is_empty())
    {
        let most = usize::from(bottom.saturating_sub(row).min(4));
        for (i, line) in markdown::wrap_plain(&text, w.saturating_sub(1), most)
            .into_iter()
            .enumerate()
        {
            let lead = if i == 0 { "“" } else { " " };
            c.text_in(x, row, &format!("{lead}{line}"), w, Pen::new(Ink::Fg));
            row += 1;
        }
    } else {
        c.text_in(x, row, "no report yet", w, Pen::new(Ink::Fg3));
        row += 1;
    }
    row
}

/// The notes, newest first, as many as fit.
fn notes(m: &Model<'_>, c: &mut Canvas, p: &Provenance, x: u16, y: u16, w: u16, bottom: u16) {
    // No count of notes that weren't read.
    let n = if p.read.notes {
        p.notes.len().to_string()
    } else {
        String::new()
    };
    section(
        c,
        x,
        y,
        w,
        "NOTES",
        &[
            (&n, Pen::new(Ink::Fg2)),
            ("· newest first", Pen::new(Ink::Fg3)),
        ],
    );
    let mut first = y + 1;
    if let Some(said) = &p.read.notes_as_of {
        // Above the notes, so it is read before them.
        for line in markdown::wrap_plain(said, w, 2) {
            c.text_in(x, first, &line, w, Pen::new(Ink::Warn));
            first += 1;
        }
    } else if p.notes.is_empty() {
        c.text_in(x, first, no_notes(p), w, Pen::new(Ink::Fg3));
    }
    for (note, row) in p.notes.iter().rev().zip(first..bottom) {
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
            &said(note),
            (x + w).saturating_sub(at + 1),
            Pen::new(Ink::Fg),
        );
    }
}

/// How many events the lane draws: all there are, or those read.
fn lane_events(p: &Provenance) -> String {
    let read = if matches!(p.story, Story::Full) {
        ""
    } else {
        " read"
    };
    format!("{}{read}", counted(p.lane.events, "event"))
}

/// What stands for no notes: none, or that they weren't read.
const fn no_notes(p: &Provenance) -> &'static str {
    if p.read.notes {
        "none read"
    } else {
        "notes not read yet"
    }
}

/// What stands for its links where they weren't read.
fn links_unread(m: &Model<'_>, id: &TaskId) -> &'static str {
    if m.snapshot.busy_notes.contains_key(id) {
        "not read (server busy)"
    } else {
        "not read yet"
    }
}

/// What the ladder's audit check says, and its ink: of a run, `musterd`'s own verdict.
fn staleness(p: &Provenance) -> (String, Ink) {
    if let Some(run) = &p.run {
        return (run.verdict.clone(), run.ink);
    }
    let of = |a: &crate::provenance::Audit| {
        if p.audits.len() > 1 {
            format!("{} (newest of {} linked)", a.task, p.audits.len())
        } else {
            a.task.to_string()
        }
    };
    match (p.audit(), p.pr) {
        (Some(a), _) if a.stale() => (
            format!(
                "▲ audit {} passed, then {} note{} by its holders: it may not cover the merged head",
                of(a),
                a.after,
                if a.after == 1 { "" } else { "s" }
            ),
            Ink::Warn,
        ),
        (Some(a), _) if a.passed() => (format!("audit {} closed done", of(a)), Ink::Fg2),
        (Some(a), _) => match &a.outcome {
            Some(o) => (format!("audit {} closed {o}", of(a)), Ink::Fg2),
            None => (
                format!("audit {} {}: not done yet", of(a), a.display.name()),
                Ink::Fg2,
            ),
        },
        (None, pr) if !p.read.links => (
            pr.map_or_else(
                || "audit rung not read yet".to_owned(),
                |(n, _)| format!("audit rung not read yet (PR #{n})"),
            ),
            Ink::Fg3,
        ),
        (None, _) if p.before_audits => (
            "no audit recorded: from before audit tasks began".to_owned(),
            Ink::Fg3,
        ),
        (None, Some((n, _))) if p.missed_audit => (
            format!("✕ missed audit: no audit task links to it (PR #{n})"),
            Ink::Alarm,
        ),
        (None, Some((n, _))) => (format!("no audit linked yet (PR #{n})"), Ink::Fg3),
        (None, None) => (
            if p.read.notes {
                "no pull request named, no audit linked".to_owned()
            } else {
                "no audit linked · pull request: notes not read yet".to_owned()
            },
            Ink::Fg3,
        ),
    }
}

/// The middle column: the ladder, its staleness check and the provenance chain.
fn chain(m: &Model<'_>, c: &mut Canvas, p: &Provenance, x: u16, y: u16, w: u16, rows: u16) {
    section(
        c,
        x,
        y,
        w,
        "PROVENANCE",
        &[("how this is backed", Pen::new(Ink::Fg3))],
    );
    let names = p.names();
    let count = u16::try_from(names.len()).unwrap_or(u16::MAX).max(1);
    // A step's name may be longer than a rung's.
    let widest = if p.run.is_some() { 11 } else { 7 };
    let pitch = (w / count).clamp(1, widest);
    c.mark(
        Rect::new(x, y + 1, (pitch * count).saturating_sub(1).max(1), 1),
        Graphic::Ladder {
            rungs: p.rungs.clone(),
        },
    );
    for (i, name) in names.iter().enumerate() {
        let at = x + pitch * u16::try_from(i).unwrap_or(0);
        c.text_in(at, y + 2, name, pitch.saturating_sub(1), Pen::new(Ink::Fg3));
    }
    let (words, ink) = staleness(p);
    let bottom = y + rows;
    let top = if let Some(run) = &p.run {
        // What the run says of itself is never cut to a line: a breach says why there.
        let mut row = y + 3;
        for (words, ink) in [(words, ink), (p.counts(), Ink::Fg3)] {
            for line in markdown::wrap_plain(&words, w, 2) {
                c.text_in(x, row, &line, w, Pen::new(ink));
                row += 1;
            }
        }
        run_rows(m, c, run, x, row + 1, w, row + 1 + rows / 2) + 1
    } else {
        c.text_in(x, y + 3, &words, w, Pen::new(ink));
        c.text_in(x, y + 4, &p.counts(), w, Pen::new(Ink::Fg3));
        y + 6
    };
    let fit = usize::from(bottom.saturating_sub(top) / 2);
    let (skip, cut) = if p.steps.len() > fit {
        (p.steps.len() + 1 - fit, true)
    } else {
        (0, false)
    };
    let mut row = top;
    if cut {
        let words = format!("⋮ {skip} earlier steps · t: every step");
        c.text_in(x + 2, row, &words, w.saturating_sub(2), Pen::new(Ink::Fg3));
        row += 2;
    }
    if p.steps.is_empty() {
        not_yet(c, x, row, w, "no events read");
    }
    for s in p.steps.iter().skip(skip) {
        if row + 1 >= bottom.saturating_add(1) {
            break;
        }
        step(m, c, s, x, row, w);
        row += 2;
    }
}

/// A step's name with its round, once the run has entered it.
fn step_name(s: &StepRung) -> String {
    match s.round {
        0 => s.name.clone(),
        round => format!("{} {round}", s.name),
    }
}

/// What a step's row says after its name: who says that it passed and with what, or what it waits
/// for.
fn step_words(s: &StepRung) -> String {
    let fields = Some(s.fields.clone()).filter(|f| !f.is_empty());
    let said = Some(s.said.clone()).filter(|w| !w.is_empty());
    let parts: Vec<String> = [said, fields].into_iter().flatten().collect();
    parts.join(" · ")
}

/// A row for each step of the run, down to `bottom`: its rung, its name and round, whether
/// `musterd` enforced it or who reported it, its head, and when. Returns the row after them.
fn run_rows(
    m: &Model<'_>,
    c: &mut Canvas,
    run: &Ladder,
    x: u16,
    y: u16,
    w: u16,
    bottom: u16,
) -> u16 {
    let name_w = run.steps.iter().map(|s| width(&step_name(s))).max();
    let name_w = u16::try_from(name_w.unwrap_or(0)).unwrap_or(0).min(w / 3);
    let mut row = y;
    for (i, s) in run.steps.iter().enumerate() {
        if row + 1 >= bottom && i + 1 < run.steps.len() {
            let more = format!("+{} more · t: every step", run.steps.len() - i);
            c.text_in(x + 2, row, &more, w.saturating_sub(2), Pen::new(Ink::Fg3));
            return row + 1;
        }
        let (mark, ink) = s.rung.mark();
        c.text(x, row, &mark.to_string(), Pen::bold(ink));
        let reached = s.rung != Rung::Todo;
        let name_ink = if reached { Ink::Fg } else { Ink::Fg3 };
        c.text_in(x + 2, row, &step_name(s), name_w, Pen::new(name_ink));
        let at = x + 2 + name_w + 2;
        let clock = s.at.map_or_else(String::new, |at| m.clock(at));
        let mut end = c.text_right(x + w, row, &clock, Pen::new(Ink::Fg3));
        // The head it passed for keeps its place, whatever else is cut.
        if let Some(head) = &s.head {
            end = c.text_right(end.saturating_sub(1), row, head, Pen::new(Ink::Fg));
        }
        let at = s.source.map_or(at, |source| {
            c.text(
                at,
                row,
                &format!("{} ", source.glyph()),
                Pen::new(source.ink()),
            )
        });
        let ink = match s.rung {
            Rung::Paused => Ink::You,
            Rung::Breached => Ink::Alarm,
            _ => Ink::Fg2,
        };
        let room = end.saturating_sub(at + 1);
        c.text_in(at, row, &step_words(s), room, Pen::new(ink));
        row += 1;
    }
    row
}

/// One step, on two rows: its mark, what and its detail; when, who, and its source.
fn step(m: &Model<'_>, c: &mut Canvas, s: &Step, x: u16, y: u16, w: u16) {
    c.text(
        x + 1,
        y,
        &s.source.glyph().to_string(),
        Pen::new(s.source.ink()),
    );
    let detail_w = u16::try_from(width(&s.detail)).unwrap_or(0).min(w / 3);
    let at = c.text_in(
        x + 3,
        y,
        &s.what,
        w.saturating_sub(detail_w + 5),
        Pen::bold(s.ink),
    );
    right(c, at + 1, x + w, y, &s.detail, Pen::new(Ink::Fg3));
    let who = if s.who.is_empty() {
        m.clock(s.at)
    } else {
        format!("{} · {}", m.clock(s.at), s.who)
    };
    c.text_in(x + 3, y + 1, &who, w.saturating_sub(18), Pen::new(Ink::Fg2));
    let ink = if s.source == Source::Said {
        Ink::Warn
    } else {
        Ink::Fg3
    };
    right(c, x + 3, x + w, y + 1, s.source.short(), Pen::new(ink));
}

/// The right column: links, claims, cost (later) and the sources' legend.
fn facts(m: &Model<'_>, c: &mut Canvas, p: &Provenance, x: u16, y: u16, w: u16, rows: u16) {
    let bottom = y + rows;
    section(c, x, y, w, "LINKS", &[]);
    let mut row = y + 1;
    // What a run's step created is known without them.
    if p.links.is_empty() || !p.read.links {
        let none = if p.read.links {
            "none"
        } else {
            links_unread(m, &p.task.id)
        };
        c.text_in(x, row, none, w, Pen::new(Ink::Fg3));
        row += 1;
    }
    let shown = p.links.len().min(usize::from(rows / 4).max(1));
    for l in p.links.iter().take(shown) {
        let at = c.text_in(x, row, &format!("{:<11}", l.kind), 11, Pen::new(Ink::Fg3));
        let glyph = l.display.map_or('?', Display::glyph);
        let ink = l.display.map_or(Ink::Fg3, glyph_ink);
        let at = c.text(at + 1, row, &glyph.to_string(), Pen::new(ink));
        let at2 = c.text(at + 1, row, &l.other.to_string(), Pen::new(Ink::Fg));
        c.text_in(
            at2 + 1,
            row,
            &l.title,
            (x + w).saturating_sub(at2 + 1),
            Pen::new(Ink::Fg2),
        );
        c.hot(Rect::new(x, row, w, 1), Target::Task(l.other.clone()));
        row += 1;
    }
    if p.links.len() > shown {
        c.text_in(
            x,
            row,
            &format!("+{} more · b", p.links.len() - shown),
            w,
            Pen::new(Ink::Fg3),
        );
        row += 1;
    }
    row += 1;
    row = claims(m, c, p, x, row, w, bottom);
    row += 1;
    if row + 2 < bottom {
        section(
            c,
            x,
            row,
            w,
            "COST",
            &[("later: budgets", Pen::new(Ink::Fg3))],
        );
        not_yet(c, x, row + 1, w, "with the roadmap's budgets");
        row += 3;
    }
    if row + 3 < bottom {
        section(c, x, row, w, "SOURCES", &[]);
        row += 1;
        for s in Source::ALL {
            if row >= bottom {
                break;
            }
            c.text(x, row, &s.glyph().to_string(), Pen::new(s.ink()));
            c.text_in(
                x + 2,
                row,
                s.words(),
                w.saturating_sub(2),
                Pen::new(Ink::Fg2),
            );
            row += 1;
        }
        for line in markdown::wrap_plain(
            "musterd never calls GitHub; the UI makes no live lookup yet",
            w,
            2,
        ) {
            if row < bottom {
                c.text_in(x, row, &line, w, Pen::new(Ink::Fg3));
                row += 1;
            }
        }
    }
}

/// The claims, each a row, and how long they were held; returns the row after them.
fn claims(
    m: &Model<'_>,
    c: &mut Canvas,
    p: &Provenance,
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
        "CLAIMS",
        &[("epoch · agent · end", Pen::new(Ink::Fg3))],
    );
    let mut row = y + 1;
    if p.claims.is_empty() {
        c.text_in(x, row, no_claims(p), w, Pen::new(Ink::Fg3));
        return row + 1;
    }
    let most = usize::from(bottom.saturating_sub(row + 5).max(1));
    let skip = p.claims.len().saturating_sub(most);
    for cl in p.claims.iter().skip(skip) {
        let span = match cl.to {
            Some(to) => format!("{}–{}", m.clock(cl.from), m.clock(to)),
            None => format!("{}–", m.clock(cl.from)),
        };
        let end_ink = match cl.end {
            "expired" => Ink::Alarm,
            "held" => Ink::Fg,
            _ => Ink::Fg2,
        };
        let end = if cl.revived && cl.end == "held" {
            "revived"
        } else {
            cl.end
        };
        let at = c.text(x, row, &format!("{:<3}", cl.epoch), Pen::new(Ink::Fg2));
        let tail = u16::try_from(width(&span) + width(end) + 2).unwrap_or(0);
        let agent_end = c.text_in(
            at,
            row,
            &cl.agent.to_string(),
            w.saturating_sub(tail + 3),
            Pen::new(Ink::Fg),
        );
        c.hot(
            Rect::new(at, row, agent_end.saturating_sub(at), 1),
            Target::Agent(cl.agent.clone()),
        );
        right(
            c,
            agent_end,
            x + w,
            row,
            &format!("{span} {end}"),
            Pen::new(end_ink),
        );
        row += 1;
    }
    c.text_in(x, row, &held_and_lapsed(p), w, Pen::new(Ink::Fg3));
    if matches!(p.story, Story::Partial { .. }) {
        row += 1;
        c.text_in(x, row, OF_EVENTS_READ, w, Pen::new(Ink::Fg3));
    }
    row + 1
}

/// The share of the lane's window `at` is at.
fn lane_share(p: &Provenance, at: Timestamp) -> f64 {
    let (Some(from), Some(to)) = (p.lane.from, p.lane.to) else {
        return 0.0;
    };
    let span = to.duration_since(from).as_secs_f64();
    if span <= 0.0 {
        return 1.0;
    }
    (at.duration_since(from).as_secs_f64() / span).clamp(0.0, 1.0)
}

/// The lane's graphic.
fn lane_graphic(p: &Provenance) -> Graphic {
    Graphic::Lane {
        spans: p
            .lane
            .spans
            .iter()
            .map(|(a, b, k)| (lane_share(p, *a), lane_share(p, *b), *k))
            .collect(),
        marks: p
            .lane
            .marks
            .iter()
            .map(|(at, mk, _)| (lane_share(p, *at), *mk))
            .collect(),
    }
}

/// The task's lane: labels over it, the lane, the time axis and its note; returns the
/// row after them.
fn lane(m: &Model<'_>, c: &mut Canvas, p: &Provenance, x: u16, y: u16, w: u16) -> u16 {
    let head = format!(
        "{} · rev {} · {}.lane",
        lane_events(p),
        p.task.rev.get(),
        format_args!("@{}", p.task.id)
    );
    section(c, x, y, w, "LANE", &[(&head, Pen::new(Ink::Fg3))]);
    let label = 6;
    let lx = x + label;
    let lw = w.saturating_sub(label + 1);
    c.text(x, y + 3, "time", Pen::new(Ink::Fg3));
    // Labels on two rows over the lane, each where its mark is, the lower row first.
    let mut ends = [lx, lx];
    for (at, _, name) in &p.lane.marks {
        if name.is_empty() {
            continue;
        }
        let cell = lx + u16::try_from(share_cell(lane_share(p, *at), usize::from(lw))).unwrap_or(0);
        let nw = u16::try_from(width(name)).unwrap_or(0);
        let start = cell
            .saturating_sub(nw / 2)
            .max(lx)
            .min((lx + lw).saturating_sub(nw));
        let ink = if name == "expired" {
            Ink::Alarm
        } else {
            Ink::Fg3
        };
        for (row, i) in [(y + 2, 1), (y + 1, 0)] {
            if start >= ends[i] && start + nw <= lx + lw {
                c.text(start, row, name, Pen::new(ink));
                ends[i] = start + nw + 1;
                break;
            }
        }
    }
    c.mark(Rect::new(lx, y + 3, lw, 1), lane_graphic(p));
    if let (Some(from), Some(to)) = (p.lane.from, p.lane.to) {
        let span = to.duration_since(from);
        for i in 0..5_i32 {
            let at = from + span * i / 4;
            let cell =
                lx + u16::try_from(share_cell(f64::from(i) / 4.0, usize::from(lw))).unwrap_or(0);
            // The lane is drawn to the end of the minute, which isn't yet.
            let words = m.clock(at.min(m.now));
            let ww = u16::try_from(width(&words)).unwrap_or(0);
            let start = if i == 4 {
                cell.saturating_sub(ww)
            } else {
                cell.saturating_sub(ww / 2).max(lx)
            };
            c.text(start, y + 4, &words, Pen::new(Ink::Fg3));
        }
    }
    c.text_in(
        lx,
        y + 5,
        "renewals are not events (they extend a live lease): the lane shows them only as the claim bar",
        lw,
        Pen::new(Ink::Fg3),
    );
    y + 6
}

/// Who was told: your notices about the task, and what can't be read.
fn told(m: &Model<'_>, c: &mut Canvas, p: &Provenance, x: u16, y: u16, w: u16, rows: u16) {
    section(
        c,
        x,
        y,
        w,
        "WHO WAS TOLD",
        &[(
            "notices this task caused · and whether they arrived",
            Pen::new(Ink::Fg3),
        )],
    );
    let mut row = y + 1;
    let bottom = y + rows;
    for n in p.told.iter().rev().take(4) {
        if row >= bottom {
            break;
        }
        let at = c.text(x, row, &m.clock(n.created_at), Pen::new(Ink::Fg3));
        let at = c.text_in(
            at + 2,
            row,
            &format!("{:<15}", n.kind.to_string()),
            15,
            Pen::new(Ink::Fg),
        );
        let at = c.text_in(at + 1, row, &n.agent.to_string(), 22, Pen::new(Ink::Fg));
        c.text_in(
            at + 2,
            row,
            &format!("#{} in your inbox · {}", n.number.get(), n.summary),
            (x + w).saturating_sub(at + 2),
            Pen::new(Ink::Fg2),
        );
        row += 1;
    }
    if p.told.is_empty() && row < bottom {
        c.text_in(
            x,
            row,
            "no notice of yours about it is unread",
            w,
            Pen::new(Ink::Fg3),
        );
        row += 1;
    }
    if row < bottom {
        not_yet(
            c,
            x,
            row,
            w,
            "other agents' notices and pushes: /v1/inbox answers only for its own agent (DESIGN.md §8, item 6)",
        );
    }
}

/// The narrow form: the same reading order, as text.
fn narrow(m: &Model<'_>, c: &mut Canvas, p: &Provenance, scroll: u16) -> u16 {
    sheet::narrow_head(m, c, "Task");
    let room = c.width().saturating_sub(2);
    let mut l = Lines::new(room);
    let t = &p.task;
    l.add(&[
        (
            format!("{} ", p.display.glyph()),
            Pen::bold(glyph_ink(p.display)),
        ),
        (t.id.to_string(), Pen::bold(Ink::Fg)),
        (format!("  {}", t.title.as_str()), Pen::bold(Ink::Fg)),
    ]);
    l.add(&[
        (status_words(p), Pen::new(Ink::Fg)),
        (
            format!(" · p{} · {}", t.priority.get(), when(m, t.updated_at)),
            Pen::new(Ink::Fg2),
        ),
    ]);
    if let Some(by) = &t.created_by {
        l.text(format!("created by {by}"), Pen::new(Ink::Fg2));
    }
    narrow_ladder(m, &mut l, p);
    if let Some(why) = &p.failure {
        l.text(
            format!("▲ not all read in full: {why}"),
            Pen::new(Ink::Warn),
        );
    } else if let Some(words) = partial_story(m, p) {
        l.text(words, Pen::new(Ink::Fg3));
    }
    l.title("BRIEF", "b: the whole task");
    let body = markdown::flat(&t.body);
    if body.is_empty() {
        l.text("no brief", Pen::new(Ink::Fg3));
    } else {
        l.text(body, Pen::new(Ink::Fg));
    }
    l.title("ACCEPTANCE", "who says it is met");
    if p.criteria.is_empty() {
        l.text("none given", Pen::new(Ink::Fg3));
    }
    for crit in &p.criteria {
        let (mark, said, ink) = if crit.claimed {
            ("◌ ", " · claimed, report only", Ink::Warn)
        } else {
            ("○ ", " · open", Ink::Fg3)
        };
        l.add(&[
            (mark.to_owned(), Pen::new(ink)),
            (crit.text.clone(), Pen::new(Ink::Fg)),
            (said.to_owned(), Pen::new(ink)),
        ]);
    }
    l.text(CRITERIA, Pen::new(Ink::Fg3));
    narrow_questions(m, &mut l, p);
    provenance_title(&mut l);
    for s in &p.steps {
        l.add(&[
            (format!("{} ", m.clock(s.at)), Pen::new(Ink::Fg3)),
            (format!("{} ", s.source.glyph()), Pen::new(s.source.ink())),
            (s.what.clone(), Pen::new(s.ink)),
            (
                if s.who.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", s.who)
                },
                Pen::new(Ink::Fg2),
            ),
        ]);
    }
    narrow_rest(m, &mut l, p);
    let most = sheet::scrolled(c, &l.lines, 2, scroll);
    let keys = with_outside(p, &NARROW_KEYS, NARROW_KEYS.len(), may(Does::Outside));
    own_row(c, On::Task, &keys, &format!("@{}", t.id));
    most
}

/// The narrow form's evidence: the ladder, what it says, and what its marks stand for.
fn narrow_ladder(m: &Model<'_>, l: &mut Lines, p: &Provenance) {
    let mut ladder = vec![("evidence ".to_owned(), Pen::new(Ink::Fg2))];
    ladder.extend(text_runs(
        &Graphic::Ladder {
            rungs: p.rungs.clone(),
        },
        u16::try_from(p.rungs.len()).unwrap_or(u16::MAX),
    ));
    ladder.push((
        format!(" {} of {} · ", p.evidence(), p.rungs.len()),
        Pen::bold(Ink::Fg),
    ));
    let (words, ink) = staleness(p);
    ladder.push((words, Pen::new(ink)));
    l.add(&ladder);
    if let Some(run) = &p.run {
        narrow_run(m, l, run);
    } else {
        l.text(format!("  {}", p.names().join(" · ")), Pen::new(Ink::Fg3));
        legend(l);
    }
    l.text(p.counts(), Pen::new(Ink::Fg3));
    if let Some(serves) = &p.task.serves {
        let words = format!("serves {} · {} {}", serves.task, serves.step, serves.round);
        l.text(words, Pen::new(Ink::Fg2));
    }
}

/// The narrow form's questions, every one.
fn narrow_questions(m: &Model<'_>, l: &mut Lines, p: &Provenance) {
    if !p.task.decisions.is_empty() {
        l.title("QUESTIONS", &questions_open(p));
        for d in asked(p) {
            let (head, ink, text) = question_lines(m, d);
            l.text(head, Pen::new(ink));
            l.text(format!("  {text}"), Pen::new(Ink::Fg));
        }
    }
}

/// The narrow form's steps of the run, a line each, and what their marks stand for.
fn narrow_run(m: &Model<'_>, l: &mut Lines, run: &Ladder) {
    for s in &run.steps {
        let (mark, ink) = s.rung.mark();
        let reached = s.rung != Rung::Todo;
        let name_ink = if reached { Ink::Fg } else { Ink::Fg3 };
        let mut spans = vec![
            (format!("  {mark} "), Pen::bold(ink)),
            (step_name(s), Pen::new(name_ink)),
        ];
        let words = step_words(s);
        if !words.is_empty() {
            let source = s
                .source
                .map_or_else(String::new, |s| format!("{} ", s.glyph()));
            spans.push((format!("  {source}{words}"), Pen::new(Ink::Fg2)));
        }
        if let Some(head) = &s.head {
            spans.push((format!(" · head {head}"), Pen::new(Ink::Fg)));
        }
        if let Some(at) = s.at {
            spans.push((format!(" · {}", m.clock(at)), Pen::new(Ink::Fg3)));
        }
        l.add(&spans);
    }
    for group in [
        &["■ passed", "◑ on it now", "◇ waits on you"][..],
        &["□ not yet", "✕ breached"],
        &["● musterd enforced it", "□ an agent reported it"],
    ] {
        whole_items(l, group);
    }
}

/// The narrow ladder's legend: each glyph on a line with its words, at any width.
fn legend(l: &mut Lines) {
    for group in [
        &["■ Muster saw it", "◌ an agent says so", "□ not yet"][..],
        &["◑ on it now", "◇ waits on you", "▲ may be stale"],
        &["╌ not recorded / not read"],
    ] {
        whole_items(l, group);
    }
}

/// `items` joined by dots on indented lines, broken only between them.
fn whole_items(l: &mut Lines, items: &[&str]) {
    let mut line = String::new();
    for item in items {
        if !line.is_empty() {
            if width(&line) + width(" · ") + width(item) <= usize::from(l.room) {
                line.push_str(" · ");
            } else {
                l.text(line, Pen::new(Ink::Fg3));
                line = String::new();
            }
        }
        if line.is_empty() {
            line.push_str("  ");
        }
        line.push_str(item);
    }
    l.text(line, Pen::new(Ink::Fg3));
}

/// The provenance heading and what its marks stand for, under it where one line is too
/// narrow for both.
fn provenance_title(l: &mut Lines) {
    let marks = ["● Muster saw it", "◌ an agent says so"];
    let after = marks.join(" · ");
    if width("PROVENANCE  ") + width(&after) <= usize::from(l.room) {
        l.title("PROVENANCE", &after);
    } else {
        l.title("PROVENANCE", "");
        whole_items(l, &marks);
    }
}

/// The narrow form's notes, newest first, and its links.
fn narrow_notes_and_links(m: &Model<'_>, l: &mut Lines, p: &Provenance) {
    l.title("NOTES", "newest first");
    if let Some(said) = &p.read.notes_as_of {
        l.text(said.clone(), Pen::new(Ink::Warn));
    } else if !p.read.notes {
        l.text(no_notes(p), Pen::new(Ink::Fg3));
    }
    for n in p.notes.iter().rev() {
        l.add(&[
            (format!("{} ", m.clock(n.created_at)), Pen::new(Ink::Fg3)),
            (format!("{} ", n.kind), Pen::new(Ink::Fg2)),
            (said(n), Pen::new(Ink::Fg)),
        ]);
    }
    l.title("LINKS", "");
    if !p.read.links {
        l.text(links_unread(m, &p.task.id), Pen::new(Ink::Fg3));
    }
    for k in &p.links {
        l.add(&[
            (format!("{} ", k.kind), Pen::new(Ink::Fg3)),
            (
                format!("{} ", k.display.map_or('?', Display::glyph)),
                Pen::new(Ink::Fg2),
            ),
            (format!("{} ", k.other), Pen::new(Ink::Fg)),
            (k.title.clone(), Pen::new(Ink::Fg2)),
        ]);
    }
}

/// The narrow form after the provenance: the report, the notes, links, claims, the
/// lane, who was told and the sources.
fn narrow_rest(m: &Model<'_>, l: &mut Lines, p: &Provenance) {
    l.title("REPORT", "");
    match p
        .task
        .report
        .as_deref()
        .map(markdown::flat)
        .filter(|r| !r.is_empty())
    {
        Some(r) => l.text(format!("“{r}”"), Pen::new(Ink::Fg)),
        None => l.text("no report yet", Pen::new(Ink::Fg3)),
    }
    narrow_notes_and_links(m, l, p);
    if p.claims.is_empty() {
        l.title("CLAIMS", "");
        l.text(no_claims(p), Pen::new(Ink::Fg3));
    } else if matches!(p.story, Story::Partial { .. }) {
        l.title(
            "CLAIMS",
            &format!("{} · {OF_EVENTS_READ}", held_and_lapsed(p)),
        );
    } else {
        l.title("CLAIMS", &held_and_lapsed(p));
    }
    for cl in &p.claims {
        let to = cl.to.map_or_else(String::new, |t| m.clock(t));
        l.add(&[
            (format!("{} {} ", cl.epoch, cl.agent), Pen::new(Ink::Fg)),
            (
                format!("{}–{to} {}", m.clock(cl.from), cl.end),
                Pen::new(if cl.end == "expired" {
                    Ink::Alarm
                } else {
                    Ink::Fg2
                }),
            ),
        ]);
    }
    l.title("COST", "later: budgets");
    l.text(
        "not available yet: with the roadmap's budgets",
        Pen::new(Ink::Fg3),
    );
    l.title("LANE", &lane_events(p));
    let mut lane = vec![];
    lane.extend(text_runs(&lane_graphic(p), l.room.min(60)));
    l.add(&lane);
    if let (Some(from), Some(to)) = (p.lane.from, p.lane.to) {
        l.text(
            format!("{} → {}", m.clock(from), m.clock(to.min(m.now))),
            Pen::new(Ink::Fg3),
        );
    }
    l.title("WHO WAS TOLD", "your notices");
    for n in &p.told {
        l.text(
            format!(
                "{} {} #{} {}",
                m.clock(n.created_at),
                n.kind,
                n.number.get(),
                n.summary
            ),
            Pen::new(Ink::Fg2),
        );
    }
    l.text(
        "others' notices: not available yet (DESIGN.md §8, item 6)",
        Pen::new(Ink::Fg3),
    );
    l.title("SOURCES", "");
    for s in Source::ALL {
        l.add(&[
            (format!("{} ", s.glyph()), Pen::new(s.ink())),
            (s.words().to_owned(), Pen::new(Ink::Fg2)),
        ]);
    }
    l.text(
        "musterd never calls GitHub; the UI makes no live lookup yet",
        Pen::new(Ink::Fg3),
    );
    if p.task.status.known() == Some(&Status::Closed) && p.missed_audit {
        l.text(
            "✕ closed done, its pull request named, and no audit task links to it: a missed audit",
            Pen::new(Ink::Alarm),
        );
    }
}
