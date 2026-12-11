//! A task as `muster show <id> --notes` prints it, opened by a click on a "needs you"
//! card or an agent's strip, until the detail screens (wireframes 05 and 06) exist.
//! It is drawn from the answers already read: the view reads each claimed task and each
//! task blocked on a person with its notes, so a click sends no request. The body,
//! the acceptance criteria, the report and the notes are Markdown, set as text styles
//! only ([`crate::markdown`]).

use muster_api::{ActorView, TaskDetail};
use muster_core::TaskId;

use super::{Screen, attention_line, keys_and_address, section, tab_row, wrap};
use crate::canvas::{Canvas, Pen, width};
use crate::markdown::{self, Line};
use crate::model::Model;
use crate::theme::Ink;

/// The widest the task's text is set, in cells: a reading measure. On a wider pane
/// it stays left-aligned and wraps here.
pub const MEASURE: u16 = 120;

/// Draws task `id` over `from`'s chrome, scrolled down `scroll` lines; returns the
/// largest scroll that still shows the last line.
pub fn draw(m: &Model<'_>, c: &mut Canvas, from: Screen, id: &TaskId, scroll: u16) -> u16 {
    tab_row(m, c, from);
    attention_line(m, c);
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
    let lines = lines(m, id, measure);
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
    keys_and_address(
        c,
        &[("esc", "back"), ("j k", "scroll"), ("q", "quit")],
        &format!("@task/{id}"),
    );
    most
}

/// The task as `muster show <id> --notes` prints it, with its Markdown set: the
/// body, the acceptance criteria, the report and each note's body. The head comes from
/// the CLI's own printer; the sections after it are laid out as it lays them out.
fn lines(m: &Model<'_>, id: &TaskId, room: u16) -> Vec<Line> {
    let Some(detail) = m.snapshot.details.iter().find(|d| d.task.id == *id) else {
        return vec![
            Line::text(
                format!("{id} wasn't read with the last answers."),
                Pen::new(Ink::Fg),
            ),
            Line::text(format!("$ muster show {id} --notes"), Pen::new(Ink::Fg2)),
        ];
    };
    let t = &detail.task;
    let mut out = head(detail, room);
    let title = |out: &mut Vec<Line>, name: &str| {
        out.push(Line::blank());
        out.push(Line::text(name, Pen::bold(Ink::Fg2)));
    };
    if !t.body.trim().is_empty() {
        out.push(Line::blank());
        out.extend(markdown(&t.body, 2, room));
    }
    if !t.acceptance.is_empty() {
        title(&mut out, "acceptance");
        for item in &t.acceptance {
            out.extend(hang(
                markdown::render(item, room.saturating_sub(4), Ink::Fg),
                "  • ",
            ));
        }
    }
    if !t.files.is_empty() {
        title(&mut out, "files");
        for file in &t.files {
            out.extend(plain(&format!("  - {file}"), room, Pen::new(Ink::Fg2)));
        }
    }
    if let Some(report) = t.report.as_deref().filter(|r| !r.trim().is_empty()) {
        title(&mut out, "report");
        out.extend(markdown(report, 2, room));
    }
    if !detail.links.is_empty() {
        title(&mut out, "links");
        for l in &detail.links {
            let text = format!("  {} {} {}", l.from, l.kind, l.to);
            out.extend(plain(&text, room, Pen::new(Ink::Fg2)));
        }
    }
    if let Some(notes) = &detail.notes {
        title(&mut out, "notes");
        for (i, n) in notes.iter().enumerate() {
            if i > 0 {
                out.push(Line::blank());
            }
            let head = format!("  {} {} ({}):", n.created_at, n.author, n.kind);
            out.extend(plain(&head, room, Pen::new(Ink::Fg2)));
            out.extend(markdown(&n.body, 4, room));
        }
    }
    if let Some(events) = &detail.events {
        title(&mut out, "events");
        for e in events {
            let who = match &e.actor {
                ActorView::Agent(agent) => agent.to_string(),
                ActorView::System(system) => system.to_string(),
            };
            let text = format!("  {}  {}  {who}", e.at, e.verb);
            out.extend(plain(&text, room, Pen::new(Ink::Fg2)));
        }
    }
    out
}

/// The head `muster show` prints: the task's line, then its fields, each wrapped with
/// its indent kept. Every section that may hold Markdown is left out here.
fn head(detail: &TaskDetail, room: u16) -> Vec<Line> {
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
    let text = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let pen = if i == 0 {
            Pen::bold(Ink::Fg)
        } else {
            Pen::new(Ink::Fg2)
        };
        out.extend(plain(line, room, pen));
    }
    out
}

/// Markdown set in `room` after an indent of `indent`.
fn markdown(text: &str, indent: u16, room: u16) -> Vec<Line> {
    markdown::render(text, room.saturating_sub(indent).max(8), Ink::Fg)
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

/// A line of plain text wrapped to `room`, its indent kept on every line.
fn plain(line: &str, room: u16, pen: Pen) -> Vec<Line> {
    let indent = line.len() - line.trim_start().len();
    let pad = " ".repeat(indent);
    let inner = room
        .saturating_sub(u16::try_from(indent).unwrap_or(0))
        .max(8);
    if width(line) <= usize::from(inner) + indent {
        return vec![Line::text(line, pen)];
    }
    wrap(line.trim_start(), inner)
        .into_iter()
        .map(|part| Line::text(format!("{pad}{part}"), pen))
        .collect()
}
