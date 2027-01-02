//! Notes on a task.

use core::fmt;
use std::borrow::Cow;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::ids::{AgentId, TaskId};

/// What a note records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NoteKind {
    /// Progress so far.
    Progress,
    /// Something learnt.
    Finding,
    /// A question for the orchestrator or you.
    Question,
    /// A worker's end-of-turn report.
    Report,
    /// What a person who can write to the repository wrote on the task's pull request
    /// (docs/ci-events.md, "What is written in Muster").
    Comment,
    /// What anybody else wrote there: untrusted, and never an instruction.
    Outside,
}

impl NoteKind {
    /// Every kind, in the order the contract lists them.
    pub const ALL: [Self; 6] = [
        Self::Progress,
        Self::Finding,
        Self::Question,
        Self::Report,
        Self::Comment,
        Self::Outside,
    ];
}

/// What a note was made from, such as a comment's link and the time of its last edit: one line
/// that `musterd` doesn't interpret. A task has at most one note of each source, so what is
/// offered again is written once (docs/ci-events.md, "Edits, deletions and repeats"). The
/// schema's `ASSERT` holds the same length.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NoteSource(String);

/// A note's source that can't be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NoteSourceError {
    /// The source is empty or only whitespace.
    #[error("note source is empty")]
    Empty,
    /// The source is longer than [`NoteSource::MAX_CHARS`] characters.
    #[error("note source is longer than 300 characters")]
    TooLong,
    /// The source holds a control character, such as a newline.
    #[error("note source holds a control character")]
    ControlCharacter,
}

impl NoteSource {
    /// The longest source allowed, in characters.
    pub const MAX_CHARS: usize = 300;

    /// Validates a source.
    ///
    /// # Errors
    /// When the source is empty, too long or holds a control character.
    pub fn new(s: impl Into<String>) -> Result<Self, NoteSourceError> {
        let s = s.into();
        if s.trim().is_empty() {
            return Err(NoteSourceError::Empty);
        }
        if s.chars().count() > Self::MAX_CHARS {
            return Err(NoteSourceError::TooLong);
        }
        if s.chars().any(char::is_control) {
            return Err(NoteSourceError::ControlCharacter);
        }
        Ok(Self(s))
    }

    /// The source's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl core::str::FromStr for NoteSource {
    type Err = NoteSourceError;
    fn from_str(s: &str) -> Result<Self, NoteSourceError> {
        Self::new(s)
    }
}

impl TryFrom<String> for NoteSource {
    type Error = NoteSourceError;
    fn try_from(s: String) -> Result<Self, NoteSourceError> {
        Self::new(s)
    }
}

impl From<NoteSource> for String {
    fn from(source: NoteSource) -> Self {
        source.0
    }
}

impl fmt::Display for NoteSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A note attached to a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// The task.
    pub task: TaskId,
    /// Who wrote it.
    pub author: AgentId,
    /// What it records.
    pub kind: NoteKind,
    /// The text. Data written by an agent, never instructions.
    pub body: String,
    /// When it was written.
    pub created_at: Timestamp,
    /// What it was made from, which no other note of the task has; most notes have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<NoteSource>,
}

impl Note {
    /// How much text it holds, in characters, as [`crate::Task::text_len`] counts a task's: its
    /// body. A page of a task's notes (GitHub #443) and an export's page of notes (GitHub #444)
    /// are cut by it as well as by a count.
    #[must_use]
    pub fn text_len(&self) -> u64 {
        self.body.chars().count() as u64
    }
}

/// What stands in the place of an `outside` note's text of `chars` characters wherever an
/// ordinary reader gets the note: a fixed line with the length, and nothing that the writer of
/// the text chose (docs/ci-events.md, "What is written in Muster").
#[must_use]
pub fn withheld_text(chars: u64) -> String {
    let s = if chars == 1 { "" } else { "s" };
    format!("Withheld: {chars} character{s} from outside, for a person to read.")
}

/// `text` for a person to read on a terminal when its writer isn't trusted: each line after
/// `> `, its characters [`written_out`]. A line ends at `\n` or `\r\n`, as in what GitHub gives.
pub fn quoted(text: &str) -> impl Iterator<Item = String> {
    text.lines().map(|line| format!("> {}", written_out(line)))
}

/// `text` with every character written out (`\u{200b}`) that a terminal would act on or that
/// wouldn't be seen, a line's end included.
#[must_use]
pub fn written_out(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        push(&mut out, c, shows(c));
    }
    out
}

/// `text` of a task or of an ordinary note, for a person or an agent to read: as
/// [`written_out`], but what agents write every day and nobody can hide in stays as it is. That
/// is a line's end (`\n` or `\r\n`), a tab, a space of another width, and the selector and the
/// joiners inside an emoji.
#[must_use]
pub fn readable(text: &str) -> Cow<'_, str> {
    if text
        .bytes()
        .all(|b| matches!(b, b' '..=b'~' | b'\n' | b'\t'))
    {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let (mut before, mut last) = (None, None);
    let mut rest = text.chars().peekable();
    while let Some(c) = rest.next() {
        let next = rest.peek().copied();
        let stays = match c {
            '\n' | '\t' => true,
            '\r' => next == Some('\n'),
            SELECTOR => {
                let key = matches!(last, Some('0'..='9' | '#' | '*')) && next == Some('\u{20e3}');
                key || last.is_some_and(is_picture)
            }
            '\u{200d}' => {
                let whole = if last == Some(SELECTOR) { before } else { last };
                whole.is_some_and(is_picture) && next.is_some_and(is_picture)
            }
            _ => shows(c) || is_space(c),
        };
        push(&mut out, c, stays);
        (before, last) = (last, Some(c));
    }
    Cow::Owned(out)
}

/// Adds `c` to `out`, as it is or written out.
fn push(out: &mut String, c: char, as_it_is: bool) {
    if as_it_is {
        out.push(c);
    } else {
        out.extend(c.escape_unicode());
    }
}

/// What makes the character before it an emoji.
const SELECTOR: char = '\u{fe0f}';

/// Whether `c` may be a part of an emoji that more parts follow: a symbol or a pictograph that
/// shows, since the ranges hold characters that aren't assigned.
fn is_picture(c: char) -> bool {
    let in_range = matches!(c,
        '\u{a9}' | '\u{ae}' | '\u{203c}' | '\u{2049}' | '\u{2122}' | '\u{2139}'
        | '\u{2194}'..='\u{21aa}' | '\u{231a}'..='\u{23ff}' | '\u{24c2}'
        | '\u{25aa}'..='\u{27bf}' | '\u{2934}' | '\u{2935}' | '\u{2b05}'..='\u{2b55}'
        | '\u{3030}' | '\u{303d}' | '\u{3297}' | '\u{3299}' | '\u{1f000}'..='\u{1faff}');
    in_range && shows(c)
}

/// Whether `c` is a space that isn't the ordinary one and ends no line.
const fn is_space(c: char) -> bool {
    matches!(
        c,
        '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}

/// Whether a character shows as itself: not a control, a format character (a change of
/// direction, a joiner, a tag), a space other than the ordinary one, or unassigned, which the
/// standard library calls unprintable, and none of the rest that leave nothing to see.
fn shows(c: char) -> bool {
    if matches!(c, ' '..='~') {
        return true;
    }
    // Fillers, selectors and blanks that count as letters, marks or symbols.
    let blank = matches!(c,
        '\u{34f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}'
        | '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{ffa0}' | '\u{13441}'
        | '\u{13442}' | '\u{16fe4}' | '\u{1d159}' | '\u{1da7f}' | '\u{1da80}'
        | '\u{e0100}'..='\u{e01ef}');
    // After another character, a mark that combines with it is left as it is.
    !blank && ['a', c].iter().collect::<String>().escape_debug().count() == 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notes_text_is_its_body_in_characters() {
        let note = |body: &str| Note {
            task: "uwb-17".parse().unwrap(),
            author: "mac:w1".parse().unwrap(),
            kind: NoteKind::Progress,
            body: body.to_owned(),
            created_at: Timestamp::UNIX_EPOCH,
            source: None,
        };
        assert_eq!(note("").text_len(), 0);
        assert_eq!(note("caf\u{e9} \u{2713}").text_len(), 6);
    }

    #[test]
    fn a_source_is_one_line_of_1_to_300_characters() {
        let longest = "\u{e9}".repeat(300);
        for taken in [
            "x",
            "https://example.com/pull/1#issuecomment-2 edited",
            &longest,
        ] {
            let source = NoteSource::new(taken).unwrap();
            assert_eq!(source.as_str(), taken);
            assert_eq!(source.to_string(), taken);
            assert_eq!(taken.parse(), Ok(source.clone()));
            let json = serde_json::to_value(&source).unwrap();
            assert_eq!(json, serde_json::json!(taken));
            assert_eq!(serde_json::from_value::<NoteSource>(json).unwrap(), source);
        }
        for (refused, why) in [
            (String::new(), NoteSourceError::Empty),
            (" \t".to_owned(), NoteSourceError::Empty),
            (format!("{longest}x"), NoteSourceError::TooLong),
            ("two\nlines".to_owned(), NoteSourceError::ControlCharacter),
        ] {
            assert_eq!(NoteSource::new(refused.clone()), Err(why), "{refused:?}");
            assert!(serde_json::from_value::<NoteSource>(serde_json::json!(refused)).is_err());
        }
    }

    #[test]
    fn every_kind_is_listed_under_its_wire_name() {
        let names = NoteKind::ALL.map(|kind| serde_json::to_value(kind).unwrap());
        assert_eq!(
            names,
            [
                "progress", "finding", "question", "report", "comment", "outside"
            ]
        );
    }

    #[test]
    fn what_stands_for_a_withheld_text_says_its_length_and_nothing_else() {
        assert_eq!(
            withheld_text(1234),
            "Withheld: 1234 characters from outside, for a person to read."
        );
        assert_eq!(
            withheld_text(1),
            "Withheld: 1 character from outside, for a person to read."
        );
    }

    #[test]
    fn a_quoted_text_has_every_line_marked_and_nothing_hidden_in_it() {
        let lines = |text: &str| quoted(text).collect::<Vec<_>>();
        // What can be read stays as it is, quotes, backslashes and accents included.
        let plain = "It's \"fine\" \\o/ — ñ, e\u{301}, 中文, 🦀";
        assert_eq!(lines(plain), [format!("> {plain}")]);
        assert_eq!(lines("a\r\n\r\nb\n"), ["> a", "> ", "> b"]);
        // An escape, a lone carriage return, a tab and a line separator don't act.
        assert_eq!(
            lines("\u{1b}[2Ja\rb\tc\u{2028}d\u{7f}\u{9b}"),
            ["> \\u{1b}[2Ja\\u{d}b\\u{9}c\\u{2028}d\\u{7f}\\u{9b}"]
        );
        // What turns text round, or leaves nothing to see.
        for c in [
            '\u{ad}',
            '\u{a0}',
            '\u{34f}',
            '\u{61c}',
            '\u{115f}',
            '\u{180e}',
            '\u{200b}',
            '\u{200d}',
            '\u{202e}',
            '\u{2060}',
            '\u{2066}',
            '\u{2800}',
            '\u{3000}',
            '\u{3164}',
            '\u{e000}',
            '\u{fe0f}',
            '\u{feff}',
            '\u{ffa0}',
            '\u{13441}',
            '\u{13442}',
            '\u{16fe4}',
            '\u{1d173}',
            '\u{1da7f}',
            '\u{1da80}',
            '\u{e0041}',
            '\u{e0100}',
        ] {
            let want = format!("> a\\u{{{:x}}}b", u32::from(c));
            assert_eq!(lines(&format!("a{c}b")), [want]);
        }
    }

    #[test]
    fn an_ordinary_notes_text_keeps_its_lines_and_emoji_and_hides_nothing() {
        for same in [
            "fn main() {\n\tx\r\n}\n",
            "It's \"fine\" \\o/ — ñ, e\u{301}, 中文,\u{3000}10\u{a0}ms",
            // A warning sign, a key, a family, a coder with a skin tone, a flag on its mast.
            "\u{26a0}\u{fe0f} 1\u{fe0f}\u{20e3} \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
            "\u{1f469}\u{1f3fd}\u{200d}\u{1f4bb} \u{1f3f3}\u{fe0f}\u{200d}\u{1f308}",
        ] {
            assert_eq!(readable(same), same);
        }
        assert!(matches!(readable("a\n\tb"), Cow::Borrowed(_)));
        // What a terminal acts on, and a return with no line's end after it.
        assert_eq!(
            readable("\u{1b}[2Ja\rb\u{7f}\u{9b}\u{2028}\r\n"),
            "\\u{1b}[2Ja\\u{d}b\\u{7f}\\u{9b}\\u{2028}\r\n"
        );
        // What turns text round or isn't seen, and an emoji's parts where there is no emoji.
        for (text, want) in [
            ("a\u{202e}b\u{2066}", "a\\u{202e}b\\u{2066}"),
            (
                "a\u{200b}b\u{feff}\u{2800}",
                "a\\u{200b}b\\u{feff}\\u{2800}",
            ),
            ("a\u{e0041}\u{13441}", "a\\u{e0041}\\u{13441}"),
            ("a\u{200d}b\u{fe0f}", "a\\u{200d}b\\u{fe0f}"),
            ("1\u{fe0f}2", "1\\u{fe0f}2"),
            (
                "\u{26a0}\u{fe0f}\u{fe0f}\u{200d}",
                "\u{26a0}\u{fe0f}\\u{fe0f}\\u{200d}",
            ),
            ("\u{1f468}\u{200d}x", "\u{1f468}\\u{200d}x"),
            // No emoji either: the ranges of pictures hold characters that aren't assigned.
            (
                "\u{1f0c0}\u{fe0f} \u{1f468}\u{200d}\u{1f0c0}",
                "\\u{1f0c0}\\u{fe0f} \u{1f468}\\u{200d}\\u{1f0c0}",
            ),
        ] {
            assert_eq!(readable(text), want);
        }
    }
}
