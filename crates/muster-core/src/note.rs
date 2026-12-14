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
    /// How much text the note carries, in characters, as [`crate::Task::text_len`] counts a
    /// task's: its body. An export's page of notes is cut by it (GitHub #444).
    #[must_use]
    pub fn text_len(&self) -> u64 {
        u64::try_from(self.body.chars().count()).unwrap_or(u64::MAX)
    }
}
