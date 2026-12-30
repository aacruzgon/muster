//! Notes on a task.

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
        };
        assert_eq!(note("").text_len(), 0);
        assert_eq!(note("caf\u{e9} \u{2713}").text_len(), 6);
    }
}
