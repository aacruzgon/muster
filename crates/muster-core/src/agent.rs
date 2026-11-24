//! Agents (docs/data-model.md, "Rules the schema can't express").

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::ids::AgentId;

/// What runs behind an agent id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AgentKind {
    /// A Claude Code session or worker.
    Claude,
    /// A Codex session or worker.
    Codex,
    /// You, at a terminal.
    Human,
}

/// An agent as recorded on its first request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// `machine:name`.
    pub id: AgentId,
    /// What it is.
    pub kind: AgentKind,
    /// The model it runs, as it reported it.
    pub model: Option<String>,
    /// Its `rex-agent` run name, when it is a worker.
    pub rex_agent_run: Option<String>,
    /// Its first request.
    pub first_seen: Timestamp,
    /// Its latest request, updated at most every [`Agent::LAST_SEEN_EVERY`].
    pub last_seen: Timestamp,
    /// When it was marked retired, after [`Agent::RETIRE_AFTER`] without a request.
    pub retired_at: Option<Timestamp>,
}

impl Agent {
    /// The shortest interval between two updates of `last_seen`.
    pub const LAST_SEEN_EVERY: SignedDuration = SignedDuration::from_mins(1);
    /// How long without a request before an agent is marked retired.
    pub const RETIRE_AFTER: SignedDuration = SignedDuration::from_hours(30 * 24);
}
