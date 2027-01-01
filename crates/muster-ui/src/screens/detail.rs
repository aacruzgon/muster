//! A task as `muster show <id> --notes` prints it, opened by `b` in the task's detail
//! (wireframe 05) to read the whole of it.
//! It is drawn from the answers already read: the view reads each claimed task and each
//! task blocked on a person with its notes, so a click sends no request. The body,
//! the acceptance criteria, the report and the notes are Markdown, set as text styles
//! only ([`crate::markdown`]).
//!
//! In the vivid style ([`Style`]) field labels and section titles take the key ink,
//! task ids the link ink, file paths the path ink, agents are bold and times are
//! dimmed; the quiet style keeps the gray of before. The laid-out lines are kept in a
//! [`Layout`] and set again only when the task, the measure or the theme changes, so a
//! redraw (a scroll, the clock's tick) only paints.

use jiff::Timestamp;
use muster_api::{ActorView, TaskDetail};
use muster_core::TaskId;

use super::{NARROW_BELOW, Screen, fitted_keys, section, tab_row, team, too_narrow};
use crate::canvas::{Canvas, Pen, width};
use crate::focus::outside_line;
use crate::keys::{self, Does, On, may, must};
use crate::markdown::{self, Line};
use crate::model::{DeferralForm, Model};
use crate::theme::{Ink, Style, Theme};

/// The widest the task's text is set, in cells: a reading measure. On a wider pane
/// it stays left-aligned and wraps here.
pub const MEASURE: u16 = 120;

/// What an opened task's lines are laid out from: its id, the task as read, what says its
/// notes are from an earlier poll, when it is deferred to, the measure and the theme.
type Key = (
    TaskId,
    Option<TaskDetail>,
    Option<String>,
    Option<String>,
    u16,
    Theme,
);

/// An opened task's lines as last laid out, and what they were laid out from: the
/// task as read, the measure and the theme. Setting Markdown is the costly part of a
/// frame, so a frame that changes none of these only paints.
#[derive(Debug, Default)]
pub struct Layout {
    key: Option<Key>,
    lines: Vec<Line>,
    builds: u64,
}

impl Layout {
    /// How many times the lines have been laid out.
    pub const fn builds(&self) -> u64 {
        self.builds
    }

    /// The lines of task `id` at `measure` in `theme`, laid out again only when one of
    /// them, or the task as read, changed.
    fn lines(&mut self, m: &Model<'_>, id: &TaskId, measure: u16, theme: Theme) -> &[Line] {
        let detail = m.snapshot.details.iter().find(|d| d.task.id == *id);
        let busy = m.busy_notes(id, false);
        // When it is deferred to, as this screen says it: what it says changes with the
        // year, so it is part of the key.
        let until = detail
            .and_then(|d| d.task.defer_until)
            .map(|at| m.deferral_end(at, DeferralForm::Full));
        let fresh = self.key.as_ref().is_some_and(|(kid, kd, kb, ku, km, kt)| {
            kid == id
                && kd.as_ref() == detail
                && *kb == busy
                && *ku == until
                && *km == measure
                && *kt == theme
        });
        if !fresh {
            self.lines = lines(detail, until.as_deref(), id, measure, theme.style());
            // Above the task, so it is read before the notes it is about.
            if let Some(said) = busy.as_ref().filter(|_| detail.is_some()) {
                let said = Line::text(said.clone(), Pen::new(Ink::Warn));
                self.lines.splice(0..0, [said, Line::blank()]);
            }
            self.key = Some((id.clone(), detail.cloned(), busy, until, measure, theme));
            self.builds += 1;
        }
        &self.lines
    }
}

/// Draws task `id` over `from`'s chrome, scrolled down `scroll` lines; returns the
/// largest scroll that still shows the last line. It lays the task out afresh; the
/// live view keeps a [`Layout`] and calls [`draw_with`].
pub fn draw(m: &Model<'_>, c: &mut Canvas, from: Screen, id: &TaskId, scroll: u16) -> u16 {
    draw_with(m, c, from, id, scroll, &mut Layout::default())
}

/// [`draw`], with the lines kept in `layout` between frames.
pub fn draw_with(
    m: &Model<'_>,
    c: &mut Canvas,
    from: Screen,
    id: &TaskId,
    scroll: u16,
    layout: &mut Layout,
) -> u16 {
    if too_narrow(c) {
        return 0;
    }
    tab_row(m, c, from);
    team::overview_line(m, c);
    let w = c.width();
    let room = w.saturating_sub(2);
    let command = format!("$ muster show {id} --notes");
    section(
        c,
        1,
        3,
        room,
        &id.to_string(),
        &[(&command, Pen::new(Ink::Fg3))],
    );
    let measure = room.min(MEASURE);
    let theme = c.theme();
    let lines = layout.lines(m, id, measure, theme);
    let top = 4;
    let bottom = c.height().saturating_sub(1);
    let visible = bottom.saturating_sub(top);
    let total = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let most = total.saturating_sub(visible);
    let scroll = scroll.min(most);
    for (i, line) in lines
        .iter()
        .skip(usize::from(scroll))
        .take(usize::from(visible))
        .enumerate()
    {
        let y = top + u16::try_from(i).unwrap_or(0);
        line.draw(c, 1, y, measure);
    }
    if most > 0 {
        let shown = format!(
            " lines {}–{} of {total} ",
            scroll + 1,
            (scroll + visible).min(total)
        );
        c.text_right(w.saturating_sub(1), 3, &shown, Pen::new(Ink::Fg3));
    }
    let style = match theme.style() {
        Style::Vivid => "colour: vivid",
        Style::Quiet => "colour: quiet",
    };
    // A narrow pane keeps every key and drops the words it has no room for.
    let style = if w >= NARROW_BELOW { style } else { "colour" };
    let wanted = [
        must(Does::Back),
        must(Does::Move).saying("scroll"),
        must(Does::Style).saying(style),
        may(Does::ReadNow),
        must(Does::Quit),
    ];
    let hints = keys::row(On::Brief, &wanted);
    fitted_keys(c, &hints, &format!("@task/{id}"));
    most
}

/// The pens of the task view's parts in one style.
#[derive(Debug, Clone, Copy)]
struct Pens {
    /// A section's title, and a field's label.
    title: Pen,
    label: Pen,
    /// Text of a field or a line.
    value: Pen,
    /// Secondary words: a link's kind, a note's kind.
    quiet: Pen,
    /// A time.
    time: Pen,
    /// A task's id.
    id: Pen,
    /// An agent's or a system's name.
    who: Pen,
    /// A file's path.
    path: Pen,
    /// The task's status.
    status: Pen,
}

impl Pens {
    const fn of(style: Style) -> Self {
        match style {
            Style::Vivid => Self {
                title: Pen::bold(Ink::Key),
                label: Pen::new(Ink::Key),
                value: Pen::new(Ink::Fg),
                quiet: Pen::new(Ink::Fg2),
                time: Pen::new(Ink::Fg3),
                id: Pen::new(Ink::Link),
                who: Pen::bold(Ink::Fg),
                path: Pen::new(Ink::Path),
                status: Pen::bold(Ink::Fg),
            },
            Style::Quiet => Self {
                title: Pen::bold(Ink::Fg2),
                label: Pen::new(Ink::Fg2),
                value: Pen::new(Ink::Fg2),
                quiet: Pen::new(Ink::Fg2),
                time: Pen::new(Ink::Fg2),
                id: Pen::new(Ink::Fg2),
                who: Pen::new(Ink::Fg2),
                path: Pen::new(Ink::Fg2),
                status: Pen::new(Ink::Fg2),
            },
        }
    }
}

/// The task as `muster show <id> --notes` prints it, with its Markdown set: the
/// body, the acceptance criteria, the report and each note's body. The head comes from
/// the CLI's own printer; the sections after it are laid out as it lays them out. `until`
/// is when the task is deferred to, as the screens say it.
fn lines(
    detail: Option<&TaskDetail>,
    until: Option<&str>,
    id: &TaskId,
    room: u16,
    style: Style,
) -> Vec<Line> {
    let Some(detail) = detail else {
        return vec![
            Line::text(
                format!("{id} wasn't read with the last answers."),
                Pen::new(Ink::Fg),
            ),
            Line::text(format!("$ muster show {id} --notes"), Pen::new(Ink::Fg2)),
        ];
    };
    let p = Pens::of(style);
    let t = &detail.task;
    let mut out = head(detail, until, room, style);
    let title = |out: &mut Vec<Line>, name: &str| {
        out.push(Line::blank());
        out.push(Line::text(name, p.title));
    };
    if !t.body.trim().is_empty() {
        out.push(Line::blank());
        out.extend(markdown(&t.body, 2, room, style));
    }
    if !t.acceptance.is_empty() {
        title(&mut out, "acceptance");
        for item in &t.acceptance {
            out.extend(hang(
                markdown::render(item, room.saturating_sub(4), style),
                "  • ",
            ));
        }
    }
    if !t.files.is_empty() {
        title(&mut out, "files");
        for file in &t.files {
            out.extend(runs(
                &[("  - ".to_owned(), p.quiet), (file.clone(), p.path)],
                room,
            ));
        }
    }
    if let Some(report) = t.report.as_deref().filter(|r| !r.trim().is_empty()) {
        title(&mut out, "report");
        out.extend(markdown(report, 2, room, style));
    }
    if !detail.links.is_empty() {
        title(&mut out, "links");
        for l in &detail.links {
            let spans = [
                ("  ".to_owned(), p.quiet),
                (l.from.to_string(), p.id),
                (format!(" {} ", l.kind), p.quiet),
                (l.to.to_string(), p.id),
            ];
            out.extend(runs(&spans, room));
        }
    }
    if let Some(notes) = &detail.notes {
        title(&mut out, "notes");
        for (i, n) in notes.iter().enumerate() {
            if i > 0 {
                out.push(Line::blank());
            }
            let spans = [
                ("  ".to_owned(), p.quiet),
                (n.created_at.to_string(), p.time),
                (" ".to_owned(), p.quiet),
                (n.author.to_string(), p.who),
                (format!(" ({}):", n.kind), p.quiet),
            ];
            out.extend(runs(&spans, room));
            if let Some(line) = outside_line(n) {
                out.extend(runs(&[("    ".to_owned(), p.quiet), (line, p.value)], room));
            } else {
                out.extend(markdown(&n.body, 4, room, style));
            }
        }
    }
    if let Some(events) = &detail.events {
        title(&mut out, "events");
        for e in events {
            let who = match &e.actor {
                ActorView::Agent(agent) => agent.to_string(),
                ActorView::System(system) => system.to_string(),
            };
            let spans = [
                ("  ".to_owned(), p.quiet),
                (e.at.to_string(), p.time),
                (format!("  {}  ", e.verb), p.value),
                (who, p.who),
            ];
            out.extend(runs(&spans, room));
        }
    }
    out
}

/// The head `muster show` prints, but for when the task is deferred to, which `until`
/// says: the task's line, then its fields, each wrapped with
/// its indent kept. Every section that may hold Markdown is left out here. In the vivid
/// style a field's label takes the key ink, its times are dimmed and the agent holding
/// or last holding the claim is bold.
fn head(detail: &TaskDetail, until: Option<&str>, room: u16, style: Style) -> Vec<Line> {
    let mut head = detail.clone();
    head.task.body.clear();
    head.task.acceptance.clear();
    head.task.files.clear();
    head.task.report = None;
    head.links.clear();
    head.notes = None;
    head.events = None;
    let mut bytes = Vec::new();
    // Writing to memory doesn't fail.
    let _ = muster::commands::shared::format::detail(&mut bytes, &head);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    // The CLI prints the instant in UTC; the screens say when a deferral ends one way.
    if let (Some(at), Some(until)) = (detail.task.defer_until, until) {
        text = text.replacen(
            &format!("\n  deferred  until {at}\n"),
            &format!("\n  deferred  until {until}\n"),
            1,
        );
    }
    let p = Pens::of(style);
    let agents: Vec<String> = [
        detail.task.claim.as_ref().map(|c| c.agent.to_string()),
        detail.task.last_claim.as_ref().map(|c| c.agent.to_string()),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if i == 0 {
            let id = detail.task.id.to_string();
            let spans = match line.strip_prefix(id.as_str()) {
                Some(rest) if style == Style::Vivid => {
                    vec![(id, p.id.strong()), (rest.to_owned(), Pen::bold(Ink::Fg))]
                }
                _ => vec![(line.to_owned(), Pen::bold(Ink::Fg))],
            };
            out.extend(runs(&spans, room));
            continue;
        }
        let (lead, value) = field(line, &agents, &p);
        out.extend(hanging(&lead, &value, room));
    }
    out
}

/// The narrowest column a value hangs in when one of its words is cut anyway.
const MIN_HANGING: u16 = 12;

/// `value` wrapped after `lead`, its later lines under its first: a field of the head,
/// whose value hangs under its column.
fn hanging(lead: &[(String, Pen)], value: &[(String, Pen)], room: u16) -> Vec<Line> {
    let pad: usize = lead.iter().map(|(t, _)| width(t)).sum();
    let pad = u16::try_from(pad).unwrap_or(u16::MAX);
    let fits =
        value.iter().map(|(t, _)| width(t)).sum::<usize>() + usize::from(pad) <= usize::from(room);
    // A word of the value wider than the column but not the line (a time on a narrow
    // pane) would be cut mid-word: then the field wraps as one run of text, where such
    // a word gets a line of its own, whole. A word wider than the whole line (a long
    // address) is cut either way, so it is cut inside the column and the field keeps
    // its hanging indent, unless the column is too narrow to read. A lead that leaves
    // no column wraps as one run too: a later line of a free-text field can read as a
    // label of any width with nothing after it.
    let column = room.saturating_sub(pad);
    let longest = value
        .iter()
        .flat_map(|(t, _)| t.split_whitespace())
        .map(width)
        .max()
        .unwrap_or(0);
    let cut_anyway = longest > usize::from(room) && column >= MIN_HANGING;
    if fits || column == 0 || (longest > usize::from(column) && !cut_anyway) {
        let all: Vec<(String, Pen)> = lead.iter().chain(value).cloned().collect();
        return runs(&all, room);
    }
    markdown::wrap(value, column)
        .into_iter()
        .enumerate()
        .map(|(i, parts)| {
            let line = Line {
                spans: parts,
                fill: None,
            };
            if i == 0 {
                let mut spans = lead.to_vec();
                spans.extend(line.spans);
                Line { spans, fill: None }
            } else {
                line.indented(pad)
            }
        })
        .collect()
}

/// Runs of text, each in its pen.
type Runs = Vec<(String, Pen)>;

/// A field's line of the head, `  label    value`, as its lead (the indent, the label
/// and the gap after it) and its value: the label in the label pen, then each word of
/// the value, a time in the time pen and an agent's name in the agent's.
fn field(line: &str, agents: &[String], p: &Pens) -> (Runs, Runs) {
    let indent = line.len() - line.trim_start().len();
    let rest = &line[indent..];
    let Some(gap) = rest.find("  ") else {
        return (Vec::new(), vec![(line.to_owned(), p.value)]);
    };
    let label = &rest[..gap];
    let after = &rest[gap..];
    let value = after.trim_start();
    let lead = vec![
        (line[..indent].to_owned(), p.value),
        (label.to_owned(), p.label),
        (after[..after.len() - value.len()].to_owned(), p.value),
    ];
    let mut spans: Runs = Vec::new();
    let status = label == "status";
    for piece in value.split_inclusive(' ') {
        let word = piece.trim_end_matches([' ', ',', ':', ')']);
        let pen = if status {
            p.status
        } else if word.parse::<Timestamp>().is_ok() || (label == "deferred" && word != "until") {
            p.time
        } else if agents.iter().any(|a| a == word) {
            p.who
        } else {
            p.value
        };
        match spans.last_mut() {
            Some((text, last)) if *last == pen => text.push_str(piece),
            _ => spans.push((piece.to_owned(), pen)),
        }
    }
    (lead, spans)
}

/// Markdown set in `room` after an indent of `indent`.
fn markdown(text: &str, indent: u16, room: u16, style: Style) -> Vec<Line> {
    markdown::render(text, room.saturating_sub(indent).max(8), style)
        .into_iter()
        .map(|l| l.indented(indent))
        .collect()
}

/// `lines` after `marker` on the first and as many spaces on the rest.
fn hang(lines: Vec<Line>, marker: &str) -> Vec<Line> {
    let pad = u16::try_from(width(marker)).unwrap_or(0);
    lines
        .into_iter()
        .enumerate()
        .map(|(i, mut l)| {
            if i == 0 {
                l.spans.insert(0, (marker.to_owned(), Pen::new(Ink::Fg2)));
                l.fill = l.fill.map(|(from, ink)| (from + pad, ink));
                l
            } else {
                l.indented(pad)
            }
        })
        .collect()
}

/// A line of styled runs wrapped to `room`, the first run's leading spaces kept as the
/// indent of every line. A line that fits is kept as it is, its spacing included.
fn runs(spans: &[(String, Pen)], room: u16) -> Vec<Line> {
    let line = Line {
        spans: spans.to_vec(),
        fill: None,
    };
    let plain = line.plain();
    let indent = plain.len() - plain.trim_start().len();
    let inner = room
        .saturating_sub(u16::try_from(indent).unwrap_or(0))
        .max(8);
    if width(&plain) <= usize::from(inner) + indent {
        return vec![line];
    }
    markdown::wrap(spans, inner)
        .into_iter()
        .map(|parts| {
            Line {
                spans: parts,
                fill: None,
            }
            .indented(u16::try_from(indent).unwrap_or(0))
        })
        .collect()
}
