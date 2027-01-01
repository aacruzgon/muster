//! Agents (docs/data-model.md, "Rules the schema can't express").

use core::fmt;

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
    /// An Antigravity (`agy`) session or worker.
    Agy,
    /// You, at a terminal.
    Human,
    /// Any other agent: a named agent that sends no kind is recorded as one.
    Other,
}

impl AgentKind {
    /// The wire name, such as `claude`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Human => "human",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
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
    /// What started it, as it reported it: `rex-agent`, `muster-run` or another launcher's
    /// own name.
    pub launcher: Option<String>,
    /// The launcher's id for the run, such as a `rex-agent` run's name.
    pub run: Option<String>,
    /// The agent that orchestrates it, on any machine, as its launcher reported it.
    pub orchestrator: Option<AgentId>,
    /// Its first request.
    pub first_seen: Timestamp,
    /// Its latest request, updated at most every [`Agent::LAST_SEEN_EVERY`].
    pub last_seen: Timestamp,
    /// When it was marked retired, after [`Agent::RETIRE_AFTER`] without a request.
    pub retired_at: Option<Timestamp>,
}

impl Agent {
    /// The agent name for the person at a terminal (`<machine>:human`): used when neither
    /// `--agent` nor `MUSTER_AGENT` gives one, and inferred as [`AgentKind::Human`] when
    /// no `Muster-Agent-Kind` header is sent.
    pub const HUMAN: &str = "human";
    /// The shortest interval between two updates of `last_seen`.
    pub const LAST_SEEN_EVERY: SignedDuration = SignedDuration::from_mins(1);
    /// How long without a request before an agent is marked retired.
    pub const RETIRE_AFTER: SignedDuration = SignedDuration::from_hours(30 * 24);
}

/// Whether a caller is a person: an agent named [`Agent::HUMAN`] that names no launcher
/// (docs/procedures.md, "Security"). The one rule for what only a person may do: answer any
/// decision, pass a step whose `by` is `person`, and read what somebody from outside wrote. The
/// machine token vouches for the machine only, so this stops a mistake, not a hostile agent.
#[must_use]
pub fn is_person(caller: &AgentId, launcher: Option<&str>) -> bool {
    caller.name() == Agent::HUMAN && launcher != Some("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_person_is_an_agent_named_human_with_no_launcher() {
        let is = |id: &str, launcher| is_person(&id.parse().unwrap(), launcher);
        assert!(is("mac:human", None));
        assert!(!is("mac:human", Some("rex-agent")));
        assert!(!is("mac:human", Some("")));
        for other in ["mac:orch", "mac:human-2", "human:orch"] {
            assert!(!is(other, None), "{other}");
        }
    }

    #[test]
    fn a_kind_shows_its_wire_name() {
        for kind in [
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Agy,
            AgentKind::Human,
            AgentKind::Other,
        ] {
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                serde_json::Value::from(kind.to_string())
            );
        }
    }

    #[test]
    fn an_agent_is_retired_after_30_days() {
        assert_eq!(Agent::RETIRE_AFTER, SignedDuration::from_hours(720));
    }
}
