//! One task's text as the index holds it: its title, its body, and its notes as one field, up
//! to [`NOTES_BYTES`] of them.

use muster_core::TaskId;

/// The most note text the index holds for one task, in bytes: its notes in the order they were
/// written, the oldest first, up to this much. Notes have no bound in number and may each be
/// 4 MiB, and the index replaces a task's document whole, so every write to a task reads its
/// notes again. Indexing a document takes about 5 MiB of memory a MiB of prose, and up to
/// 19 MiB a MiB where every word is new (docs/search-index.md, "Notes"), so with a body of
/// 4 MiB, the most a task's document takes is about 100 MiB, inside `musterd`'s `368M`.
pub const NOTES_BYTES: usize = 1 << 20;

/// A task's text, for its document in the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskText {
    /// The task.
    pub task: TaskId,
    /// Its title.
    pub title: String,
    /// Its body.
    pub body: String,
    /// Its notes, oldest first, each on a line of its own, at most [`NOTES_BYTES`].
    notes: String,
    /// Whether a note was cut or left out at [`NOTES_BYTES`].
    full: bool,
}

impl TaskText {
    /// A task's text with no notes yet.
    pub fn new(task: TaskId, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            task,
            title: title.into(),
            body: body.into(),
            notes: String::new(),
            full: false,
        }
    }

    /// Adds a note, the next in the order they were written. Past [`NOTES_BYTES`] the rest of
    /// the note is left out, cut where a word ends so that no word is held in part, and so is
    /// every later note: false once the notes are full, when the reader may stop reading them.
    pub fn add_note(&mut self, note: &str) -> bool {
        if self.full {
            return false;
        }
        // A note takes its length and its line's end.
        let room = NOTES_BYTES.saturating_sub(self.notes.len());
        if note.len() < room {
            self.notes.push_str(note);
            self.notes.push('\n');
            return true;
        }
        if room > 0 {
            self.notes
                .push_str(&note[..word_end_before(note, room - 1)]);
            self.notes.push('\n');
        }
        self.full = true;
        false
    }

    /// The notes' text: every note, a line each, as far as [`NOTES_BYTES`] allows.
    pub fn notes(&self) -> &str {
        &self.notes
    }

    /// Whether some note text was left out at [`NOTES_BYTES`].
    pub fn notes_cut(&self) -> bool {
        self.full
    }
}

/// The longest prefix of `text` of at most `max` bytes that ends at a character boundary and
/// cuts no run of letters and digits (a word, as the analyzer reads it) in two.
fn word_end_before(text: &str, max: usize) -> usize {
    if max >= text.len() {
        return text.len();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    // A cut inside a word moves back to the word's start.
    let next_is_word = text[end..]
        .chars()
        .next()
        .is_some_and(char::is_alphanumeric);
    if next_is_word {
        end = text[..end]
            .char_indices()
            .rev()
            .find(|(_, c)| !c.is_alphanumeric())
            .map_or(0, |(at, c)| at + c.len_utf8());
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text() -> TaskText {
        TaskText::new("lt01-7".parse().unwrap(), "title", "body")
    }

    #[test]
    fn notes_are_kept_whole_up_to_the_cap() {
        let mut t = text();
        assert!(t.add_note("first"));
        assert!(t.add_note("second"));
        assert_eq!(t.notes(), "first\nsecond\n");
        assert!(!t.notes_cut());
    }

    #[test]
    fn the_note_that_crosses_the_cap_is_cut_where_a_word_ends_and_later_notes_are_left_out() {
        let mut t = text();
        let filler = "x".repeat(NOTES_BYTES - 20);
        assert!(t.add_note(&filler));
        assert!(!t.add_note("relay outage watchdog radio"));
        assert!(t.notes_cut());
        assert!(t.notes().len() <= NOTES_BYTES);
        assert!(
            t.notes().ends_with("\nrelay outage \n"),
            "{:?}",
            &t.notes()[filler.len()..]
        );
        assert!(!t.add_note("later"));
        assert!(!t.notes().contains("later"));
    }

    /// Notes that fill the cap to the byte leave no room: a later note, even an empty one,
    /// adds nothing, so the notes never pass [`NOTES_BYTES`] (the audit of #456).
    #[test]
    fn notes_that_fill_the_cap_exactly_take_no_more() {
        let mut t = text();
        assert!(t.add_note(&"x".repeat(NOTES_BYTES - 1)));
        assert_eq!(t.notes().len(), NOTES_BYTES);
        assert!(!t.add_note("relay"));
        for _ in 0..3 {
            assert!(!t.add_note(""));
        }
        assert_eq!(t.notes().len(), NOTES_BYTES);
        assert!(t.notes_cut());
        // An empty note while there is room is a line of its own, as any note is.
        let mut t = text();
        for _ in 0..3 {
            assert!(t.add_note(""));
        }
        assert_eq!(t.notes(), "\n\n\n");
    }

    #[test]
    fn a_cut_never_splits_a_character_or_a_word() {
        assert_eq!(word_end_before("caf\u{e9} relay", 4), 0);
        assert_eq!(word_end_before("ab \u{e9}\u{e9}", 4), 3);
        assert_eq!(word_end_before("ab, cd", 3), 3);
        assert_eq!(word_end_before("ab, cd", 5), 4);
        assert_eq!(word_end_before("ab", 9), 2);
    }
}
