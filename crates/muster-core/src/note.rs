//! Notes on a task.

use core::fmt;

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
}
