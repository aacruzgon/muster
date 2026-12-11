//! A task as `muster show <id> --notes` prints it, opened by a click on a "needs you"
//! card or an agent's strip, until the detail screens (wireframes 05 and 06) exist.
//! It is drawn from the answers already read: the view reads each claimed task and each
//! task blocked on a person with its notes, so a click sends no request.

use muster_core::TaskId;
use ratatui_core::layout::Rect;

use super::{Screen, attention_line, keys_and_address, section, tab_row, wrap};
use crate::canvas::{Canvas, Pen, Target, width};
use crate::model::Model;
use crate::theme::Ink;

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
    let lines = lines(m, id, room);
    let top = 4;
    let bottom = c.height().saturating_sub(1);
    let visible = bottom.saturating_sub(top);
    let total = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let most = total.saturating_sub(visible);
    let scroll = scroll.min(most);
    for (i, (line, ink)) in lines
        .iter()
        .skip(usize::from(scroll))
        .take(usize::from(visible))
        .enumerate()
    {
        let y = top + u16::try_from(i).unwrap_or(0);
        c.text_in(1, y, line, room, Pen::new(*ink));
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
    // The whole of the text is a way back too, as a click outside a card would be.
    c.hot(Rect::new(0, top, w, visible), Target::Back);
    most
}

/// The text `muster show` prints, wrapped to `room` with each line's indent kept, and
/// each line's ink: the head in the body's ink, the rest secondary.
fn lines(m: &Model<'_>, id: &TaskId, room: u16) -> Vec<(String, Ink)> {
    let Some(detail) = m.snapshot.details.iter().find(|d| d.task.id == *id) else {
        return vec![
            (format!("{id} wasn't read with the last answers."), Ink::Fg),
            (format!("$ muster show {id} --notes"), Ink::Fg2),
        ];
    };
    let mut bytes = Vec::new();
    // Writing to memory doesn't fail.
    let _ = muster::commands::shared::format::detail(&mut bytes, detail);
    let text = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let ink = if i == 0 { Ink::Fg } else { Ink::Fg2 };
        let indent = line.len() - line.trim_start().len();
        let pad = " ".repeat(indent);
        let room = room
            .saturating_sub(u16::try_from(indent).unwrap_or(0))
            .max(8);
        if width(line) <= usize::from(room) + indent {
            out.push((line.to_owned(), ink));
            continue;
        }
        for part in wrap(line.trim_start(), room) {
            out.push((format!("{pad}{part}"), ink));
        }
    }
    out
}
