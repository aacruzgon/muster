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
    /// How much text it holds: the characters of its body, which a page of notes is cut by
    /// as well as by a count (GitHub #443).
    pub fn text_len(&self) -> u64 {
        self.body.chars().count() as u64
    }
}
