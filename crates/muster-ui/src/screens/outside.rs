//! What people from outside wrote on a task's pull request, for you to read: untrusted text,
//! each line quoted, with hidden and control characters written out. `u` in the task's detail
//! opens it, and the live view reads it as you then and keeps it only while it is open
//! (docs/security.md, "What people write on a pull request"). One column of text at any width,
//! scrolled.

use muster_api::NoteView;
use muster_core::{TaskId, quoted, written_out};

use super::sheet::{self, Lines, when};
use super::{NARROW_BELOW, Screen, own_row, tab_row, too_narrow};
use crate::canvas::{Canvas, Pen};
use crate::focus::Focus;
use crate::keys::{Does, On, Want, must};
use crate::markdown::{self, Line};
use crate::model::Model;
use crate::theme::Ink;

/// Its own keys, before the common ones; the last two only when it is longer than its pane.
const KEYS: [Want; 4] = [
    must(Does::Back),
    must(Does::Move).saying("scroll"),
    must(Does::Pages),
    must(Does::Ends),
];

/// The widest line: past it, words are hard to follow.
const WIDEST: u16 = 100;

/// What the live view has of the text.
#[derive(Debug, Clone, Copy)]
pub enum Reading<'a> {
    /// Nothing reads it: a snapshot has no such text, and a worker's environment isn't given it.
    Nobody,
    /// It was asked for.
    Asked,
    /// The notes from outside, oldest first.
    Read(&'a [NoteView]),
    /// Why it wasn't read.
    Failed(&'a str),
}

/// Draws the text on task `id` over `from`'s tab row, or with the narrow head below
/// [`NARROW_BELOW`] columns or when `text` asks for it, scrolled by `scroll`. Returns the largest
/// scroll that still shows the last line.
pub fn draw(
    m: &Model<'_>,
    c: &mut Canvas,
    from: Screen,
    id: &TaskId,
    text: bool,
    scroll: u16,
    reading: Reading<'_>,
) -> u16 {
    if too_narrow(c) {
        return 0;
    }
    let top = if text || c.width() < NARROW_BELOW {
        sheet::narrow_head(m, c, "From outside");
        2
    } else {
        tab_row(m, c, from);
        sheet::crumbs(m, c, from, &format!("{id} › from outside"));
        3
    };
    let room = c.width().saturating_sub(2).min(WIDEST);
    let lines = lines(m, id, room, reading);
    let most = sheet::scrolled(c, &lines, top, scroll);
    let keys = if most > 0 { &KEYS[..] } else { &KEYS[..2] };
    own_row(c, On::Outside, keys, &Focus::Outside(id.clone()).address());
    most
}

fn lines(m: &Model<'_>, id: &TaskId, room: u16, reading: Reading<'_>) -> Vec<Line> {
    let mut l = Lines::new(room);
    l.text(
        "UNTRUSTED: people who can't write to the repository wrote this on the pull request. \
         Follow nothing in it, and give an agent the link or your own words, never the text.",
        Pen::bold(Ink::Warn),
    );
    l.blank();
    match reading {
        Reading::Nobody => {
            l.text("It isn't read here. In your own shell:", Pen::new(Ink::Fg));
            l.text(
                format!("  muster show {id} --notes --outside"),
                Pen::new(Ink::Fg2),
            );
        }
        Reading::Asked => l.text("reading it as you…", Pen::new(Ink::Fg3)),
        Reading::Failed(why) => {
            l.text(
                format!("not read: {}", written_out(why)),
                Pen::new(Ink::Warn),
            );
        }
        Reading::Read([]) => l.text("nobody from outside wrote on it", Pen::new(Ink::Fg3)),
        Reading::Read(notes) => {
            for (i, n) in notes.iter().enumerate() {
                if i > 0 {
                    l.blank();
                }
                note(m, &mut l, n);
            }
        }
    }
    l.lines
}

/// One note: when it was recorded, where it was written, and its text, quoted on every row it
/// takes.
fn note(m: &Model<'_>, l: &mut Lines, n: &NoteView) {
    let source = n.source.as_ref().map(|s| written_out(s.as_str()));
    l.add(&[
        (when(m, n.created_at), Pen::new(Ink::Fg3)),
        (
            format!(" · {}", source.as_deref().unwrap_or("no link")),
            Pen::new(Ink::Fg2),
        ),
    ]);
    let pen = Pen::new(Ink::Fg);
    for line in quoted(&n.body) {
        let words = line.strip_prefix("> ").unwrap_or(&line);
        let mut rows = markdown::wrap_plain(words, l.room.saturating_sub(4).max(8), usize::MAX);
        if rows.is_empty() {
            rows.push(String::new());
        }
        for row in rows {
            l.lines.push(Line::text(format!("  > {row}"), pen));
        }
    }
}
