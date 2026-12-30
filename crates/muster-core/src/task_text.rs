//! One task's text as the search index holds it (docs/search-index.md): its title, its body,
//! and its newest notes as one field, up to [`NOTES_BYTES`] of them; of the body and of each
//! note, only the [`indexed_part`]. The store reads it and the index (`muster-search`) indexes
//! it, so the rule of what is kept is here, once.

use crate::{TaskId, indexed_part};

/// The most note text the search index holds for one task, in bytes: its newest notes, up to
/// this much (decided by the user on 2026-12-14). Notes have no bound in number, and the index
/// replaces a task's document whole, so every write to a task reads its notes again. Indexing a
/// document takes about 4 MiB of memory a MiB of prose, and up to 19 MiB a MiB where every
/// word is new (docs/search-index.md, "Notes"). With a body of at most
/// [`INDEXED_CHARS`](crate::INDEXED_CHARS) characters (256 KiB), the most a task's document
/// takes is about 25 MiB, well inside `musterd`'s `368M`.
pub const NOTES_BYTES: usize = 1 << 20;

/// A task's text, for its document in the search index.
///
/// ```
/// use muster_core::TaskText;
///
/// let mut text = TaskText::new("uwb-17".parse().unwrap(), "Relay restart", "After the outage.");
/// // The newest note first, then each older one.
/// assert!(text.add_older_note("The relay came back."));
/// assert!(text.add_older_note("Restarting the relay."));
/// assert_eq!(text.notes(), "The relay came back.\nRestarting the relay.\n");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskText {
    /// The task.
    pub task: TaskId,
    /// Its title.
    pub title: String,
    /// Its body, as far as search indexes it ([`indexed_part`]).
    pub body: String,
    /// Its notes, newest first, each on a line of its own, at most [`NOTES_BYTES`].
    notes: String,
    /// Whether a note was cut or left out at [`NOTES_BYTES`].
    full: bool,
}

impl TaskText {
    /// A task's text with no notes yet.
    pub fn new(task: TaskId, title: impl Into<String>, body: impl Into<String>) -> Self {
        let mut body = body.into();
        body.truncate(indexed_part(&body).len());
        Self {
            task,
            title: title.into(),
            body,
            notes: String::new(),
            full: false,
        }
    }

    /// Adds a note older than every note added so far: notes go in newest first. Of each, only
    /// the [`indexed_part`] counts. Past
    /// [`NOTES_BYTES`] the note that crosses it keeps its end, cut where a word starts so that no
    /// word is held in part, and every older note is left out: false once the notes are full,
    /// when the reader may stop reading them.
    pub fn add_older_note(&mut self, note: &str) -> bool {
        if self.full {
            return false;
        }
        let note = indexed_part(note);
        let room = self.room();
        // A note takes its length and its line's end.
        if note.len() < room {
            self.notes.push_str(note);
            self.notes.push('\n');
            return true;
        }
        if room > 0 {
            self.notes
                .push_str(&note[word_start_after(note, room - 1)..]);
            self.notes.push('\n');
        }
        self.full = true;
        false
    }

    /// The bytes of note text still to be held before [`NOTES_BYTES`], its lines' ends included:
    /// a store may read older notes until their lengths reach it.
    pub fn room(&self) -> usize {
        if self.full {
            0
        } else {
            NOTES_BYTES.saturating_sub(self.notes.len())
        }
    }

    /// The notes' text: the newest first, a line each, as far as [`NOTES_BYTES`] allows.
    pub fn notes(&self) -> &str {
        &self.notes
    }

    /// Whether some note text was left out at [`NOTES_BYTES`].
    pub fn notes_cut(&self) -> bool {
        self.full
    }
}

/// Where the longest suffix of `text` of at most `max` bytes starts, at a character boundary,
/// with no run of letters and digits (a word, as the analyzer reads it) cut in two.
fn word_start_after(text: &str, max: usize) -> usize {
    if max >= text.len() {
        return 0;
    }
    let mut start = text.ceil_char_boundary(text.len() - max);
    // A cut inside a word moves on to the word's end.
    let before_is_word = text[..start]
        .chars()
        .next_back()
        .is_some_and(char::is_alphanumeric);
    if before_is_word {
        start = text[start..]
            .char_indices()
            .find(|(_, c)| !c.is_alphanumeric())
            .map_or(text.len(), |(at, _)| start + at);
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text() -> TaskText {
        TaskText::new("lt01-7".parse().unwrap(), "title", "body")
    }

    /// The body and each note are held as far as search indexes them, cut between characters,
    /// and a note's cut part counts towards no cap.
    #[test]
    fn the_body_and_each_note_are_cut_at_the_indexed_characters() {
        let long = "\u{e9}".repeat(crate::INDEXED_CHARS + 5);
        let mut t = TaskText::new("lt01-7".parse().unwrap(), "title", long.clone());
        assert_eq!(t.body, crate::indexed_part(&long));
        assert_eq!(t.body.chars().count(), crate::INDEXED_CHARS);
        assert!(t.add_older_note(&long));
        assert!(t.add_older_note("older"));
        assert_eq!(
            t.notes(),
            format!("{}\nolder\n", crate::indexed_part(&long))
        );
        assert!(!t.notes_cut());
    }

    #[test]
    fn notes_are_kept_whole_up_to_the_cap_newest_first() {
        let mut t = text();
        assert!(t.add_older_note("newest"));
        assert!(t.add_older_note("older"));
        assert_eq!(t.notes(), "newest\nolder\n");
        assert!(!t.notes_cut());
        assert_eq!(t.room(), NOTES_BYTES - 13);
    }

    /// Adds notes, each as long as is indexed or less, until `left` bytes of room remain.
    fn fill(t: &mut TaskText, left: usize) {
        while t.room() > left {
            let room = t.room();
            let len = (room - left - 1).min(crate::INDEXED_CHARS);
            assert!(t.add_older_note(&"x".repeat(len)));
            // Or this never ends.
            assert_eq!(t.room(), room - len - 1);
        }
    }

    #[test]
    fn the_note_that_crosses_the_cap_keeps_its_end_and_older_notes_are_left_out() {
        let mut t = text();
        fill(&mut t, 19);
        let filled = t.notes().len();
        assert!(!t.add_older_note("radio watchdog relay outage"));
        assert!(t.notes_cut());
        assert_eq!(t.room(), 0);
        assert!(t.notes().len() <= NOTES_BYTES);
        assert!(
            t.notes().ends_with("\n relay outage\n"),
            "{:?}",
            &t.notes()[filled..]
        );
        assert!(!t.add_older_note("oldest"));
        assert!(!t.notes().contains("oldest"));
    }

    /// A note as long as the room left has none for its line's end, so it is cut too, and what is
    /// kept of it fills the cap to the byte.
    #[test]
    fn a_note_as_long_as_the_room_left_is_cut() {
        let mut t = text();
        fill(&mut t, 5);
        assert!(!t.add_older_note("a bcd"));
        assert!(t.notes_cut());
        assert!(t.notes().ends_with("x\n bcd\n"));
        assert_eq!(t.notes().len(), NOTES_BYTES);
    }

    /// Notes that fill the cap to the byte leave no room: an older note, even an empty one, adds
    /// nothing, so the notes never pass [`NOTES_BYTES`] (the audit of #456).
    #[test]
    fn notes_that_fill_the_cap_exactly_take_no_more() {
        let mut t = text();
        fill(&mut t, 0);
        assert_eq!(t.notes().len(), NOTES_BYTES);
        assert_eq!(t.room(), 0);
        assert!(!t.add_older_note("relay"));
        for _ in 0..3 {
            assert!(!t.add_older_note(""));
        }
        assert_eq!(t.notes().len(), NOTES_BYTES);
        assert!(t.notes_cut());
        // An empty note while there is room is a line of its own, as any note is.
        let mut t = text();
        for _ in 0..3 {
            assert!(t.add_older_note(""));
        }
        assert_eq!(t.notes(), "\n\n\n");
    }

    #[test]
    fn a_cut_never_splits_a_character_or_a_word() {
        assert_eq!(word_start_after("relay caf\u{e9}", 4), 11);
        assert_eq!(word_start_after("\u{e9}\u{e9} ab", 4), 4);
        assert_eq!(word_start_after("\u{2713}abc", 4), 3);
        assert_eq!(word_start_after("ab, cd", 3), 3);
        assert_eq!(word_start_after("ab, cd", 4), 2);
        assert_eq!(word_start_after("ab", 9), 0);
        assert_eq!(word_start_after("abcdef", 3), 6);
    }
}
