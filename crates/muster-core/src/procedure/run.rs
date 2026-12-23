use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{AgentId, TaskId};

use super::{Evidence, GateError};

/// Who may answer a decision. A person may answer either kind.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum DecisionAddressee {
    /// The user.
    #[default]
    Person,
    /// A named agent.
    Agent(AgentId),
}

impl TryFrom<String> for DecisionAddressee {
    type Error = crate::IdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value == "person" {
            Ok(Self::Person)
        } else {
            value.parse().map(Self::Agent)
        }
    }
}

impl From<DecisionAddressee> for String {
    fn from(value: DecisionAddressee) -> Self {
        match value {
            DecisionAddressee::Person => "person".into(),
            DecisionAddressee::Agent(agent) => agent.to_string(),
        }
    }
}

impl DecisionAddressee {
    /// Whether the caller may answer this question.
    pub fn may_answer(&self, caller: &AgentId, launcher: Option<&str>) -> bool {
        (caller.name() == "human" && launcher.is_none())
            || matches!(self, Self::Agent(agent) if agent == caller)
    }
}

/// A task's question and its answer, if given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// Number within the task, never reused.
    pub n: u32,
    /// The question.
    pub question: String,
    /// Choices suggested by the asker.
    pub options: Vec<String>,
    /// Who must answer.
    pub to: DecisionAddressee,
    /// The asker.
    pub by: AgentId,
    /// When the question was raised.
    pub at: Timestamp,
    /// The answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// Who answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<AgentId>,
    /// When the answer was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<Timestamp>,
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RunEnd {
    /// Passed the final gate.
    Done,
    /// The task was closed before the final gate.
    Abandoned,
    /// An agent detached the run.
    Detached,
    /// An outside fact broke a gate.
    Breached,
}

/// The last accepted evidence for a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepEvidence {
    /// The reported fields.
    pub fields: Evidence,
    /// Who supplied the evidence.
    pub by: AgentId,
    /// When it was accepted.
    pub at: Timestamp,
    /// The round in which it was accepted.
    pub round: u32,
}

/// One task's pinned procedure run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    /// Procedure name.
    pub name: String,
    /// Pinned definition version.
    pub version: u32,
    /// Current step.
    pub step: String,
    /// When this round started.
    pub since: Timestamp,
    /// Current step's round.
    pub round: u32,
    /// Rounds entered by step, including the current round.
    pub rounds: BTreeMap<String, u32>,
    /// Current head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Every distinct head accepted so far.
    pub heads: BTreeSet<String>,
    /// Evidence accepted when starting.
    pub start: Evidence,
    /// The latest gate evidence by step.
    pub evidence: BTreeMap<String, StepEvidence>,
    /// Report of the last work pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// The authors of the work.
    pub authors: BTreeSet<AgentId>,
    /// The spawned task for the current round, once its id has been assigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaits: Option<TaskId>,
    /// How many breaches were recorded.
    pub breaches: u32,
    /// How the run ended, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<RunEnd>,
}

impl Run {
    /// How much text it holds, in characters, as [`crate::Task::text_len`] counts a task's: the
    /// last work pass's report, the evidence it started with and each step's, together as
    /// compact JSON. Its other fields are small, and bounded by the rules.
    pub fn text_len(&self) -> u64 {
        let steps: Vec<&Evidence> = self.evidence.values().map(|e| &e.fields).collect();
        // Text and maps of integers and text always encode.
        serde_json::to_string(&(&self.report, &self.start, steps))
            .map_or(0, |text| text.chars().count() as u64)
    }

    /// Records the holder of a work step or the author of a reported head.
    ///
    /// **Whoever comes to hold the run's task at a `work` step must be recorded, in the
    /// transaction that gives it the claim.** [`crate::decide_step`] does it for the holder a
    /// run finds when it enters the step and for the one that passes or fails it, and can't see a claim
    /// made in between, nor an expired one revived there: by a renewal, or by a close or a
    /// block, which revive the claim and end it in one commit. The store must call this for
    /// each and write the run with the claim (`Store::claim`, `Store::renew`, `Store::close`
    /// and `Store::block` in `muster-store`). A release revives nothing: of an expired claim, it
    /// only marks it released. An agent left out that dies and is forced past is no author, so
    /// it could pass the checks and the audit of its own work.
    ///
    /// # Errors
    /// [`GateError::AuthorLimit`] if the run already has 64 other authors. The claim, pass or
    /// report that would add one more is then refused: it can't go on unrecorded.
    pub fn add_author(&mut self, agent: &AgentId) -> Result<(), GateError> {
        if !self.authors.contains(agent) {
            if self.authors.len() >= 64 {
                return Err(GateError::AuthorLimit);
            }
            self.authors.insert(agent.clone());
        }
        Ok(())
    }
}

/// The parent task and round served by a spawned task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Serves {
    /// The task following the run.
    pub task: TaskId,
    /// The spawning step.
    pub step: String,
    /// The spawning round.
    pub round: u32,
}

impl Serves {
    /// Whether this spawned task is still the task awaited by its run.
    pub fn is_live(&self, spawned: &TaskId, run: &Run) -> bool {
        run.ended.is_none()
            && run.step == self.step
            && run.round == self.round
            && run.awaits.as_ref() == Some(spawned)
    }
}
