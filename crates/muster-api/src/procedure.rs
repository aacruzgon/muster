//! Wire bodies and views for procedure definitions, pinned runs and decisions.
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{
    AgentId, ClaimToken, DecisionAddressee, Evidence, EvidenceKind, EvidenceRules, ProcedureDef,
    ProjectKey, RunEnd, SpawnDefinition, SpawnExclusion, StartDefinition, StepBy, StepDefinition,
    StepKind, TaskId,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::{Growing, schema};

/// A reported evidence field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum FieldValue {
    /// Signed integer.
    Int(i64),
    /// Text, task id or head, as required by the definition.
    Text(String),
}

/// Evidence required when starting the procedure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartBody {
    /// Required evidence fields and their types.
    #[serde(default)]
    #[schema(schema_with = schema::evidence_rules_body)]
    pub evidence: BTreeMap<String, EvidenceKind>,
}

/// Template for a spawned task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnBody {
    /// Title template.
    pub title: String,
    /// Labels on the spawned task.
    #[serde(default)]
    pub labels: BTreeSet<String>,
    /// Inline body template.
    pub body: String,
    /// Optional claim exclusion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::exclusion_or_null, required = false)]
    pub exclude: Option<SpawnExclusion>,
}

/// One gate in the procedure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StepBody {
    /// Step name.
    pub name: String,
    /// Gate kind.
    #[schema(schema_with = schema::step_kind)]
    pub kind: StepKind,
    /// Who may report the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::reporter, required = false)]
    pub by: Option<StepBy>,
    /// Required evidence fields and their types.
    #[serde(default)]
    #[schema(schema_with = schema::evidence_rules_body)]
    pub evidence: BTreeMap<String, EvidenceKind>,
    /// The outside checks the step's reporter waits for, by name. The server doesn't read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::check_names_body, required = false)]
    pub checks: Option<Vec<String>>,
    /// Step after a pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// Step after a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fail: Option<String>,
    /// Task to create on entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<SpawnBody>,
    /// Record an out-of-order report as a breach.
    #[serde(default)]
    pub breach: bool,
}

/// The immutable contents of a procedure version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcedureBody {
    /// Procedure name.
    pub name: String,
    /// What this procedure does.
    #[serde(default)]
    pub description: String,
    /// Evidence key holding the head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Earliest gate to reset on a new head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_new_head: Option<String>,
    /// Required initial evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<StartBody>,
    /// The steps, entry step first.
    pub step: Vec<StepBody>,
}

impl From<ProcedureBody> for ProcedureDef {
    fn from(body: ProcedureBody) -> Self {
        Self {
            name: body.name,
            description: body.description,
            head: body.head,
            on_new_head: body.on_new_head,
            start: StartDefinition {
                evidence: body.start.map(|start| start.evidence).unwrap_or_default(),
            },
            step: body.step.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<StepBody> for StepDefinition {
    fn from(step: StepBody) -> Self {
        Self {
            name: step.name,
            kind: step.kind,
            by: step.by,
            evidence: step.evidence,
            checks: step.checks,
            next: step.next,
            on_fail: step.on_fail,
            task: step.task.map(|task| SpawnDefinition {
                title: task.title,
                labels: task.labels,
                body: task.body,
                exclude: task.exclude,
            }),
            breach: step.breach,
        }
    }
}

/// Evidence required when starting the procedure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StartView {
    /// Required evidence fields and their types.
    #[serde(default)]
    #[schema(schema_with = schema::evidence_rules)]
    pub evidence: BTreeMap<String, Growing<EvidenceKind>>,
}

/// Template for a spawned task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SpawnView {
    /// Title template.
    pub title: String,
    /// Labels on the spawned task.
    #[serde(default)]
    pub labels: BTreeSet<String>,
    /// Inline body template.
    pub body: String,
    /// Optional claim exclusion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::exclusion_view, required = false)]
    pub exclude: Option<Growing<SpawnExclusion>>,
}

/// One gate in the procedure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StepView {
    /// Step name.
    pub name: String,
    /// Gate kind.
    #[schema(schema_with = schema::step_kind)]
    pub kind: Growing<StepKind>,
    /// Who may report the gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::reporter, required = false)]
    pub by: Option<Growing<StepBy>>,
    /// Required evidence fields and their types.
    #[serde(default)]
    #[schema(schema_with = schema::evidence_rules)]
    pub evidence: BTreeMap<String, Growing<EvidenceKind>>,
    /// The outside checks the step's reporter waits for, by name. The server doesn't read them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::check_names, required = false)]
    pub checks: Option<Vec<String>>,
    /// Step after a pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// Step after a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fail: Option<String>,
    /// Task to create on entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<SpawnView>,
    /// Record an out-of-order report as a breach.
    #[serde(default)]
    pub breach: bool,
}

/// The immutable contents of a procedure version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DefinitionView {
    /// Procedure name.
    pub name: String,
    /// What this procedure does.
    #[serde(default)]
    pub description: String,
    /// Evidence key holding the head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Earliest gate to reset on a new head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_new_head: Option<String>,
    /// Required initial evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<StartView>,
    /// The steps, entry step first.
    pub step: Vec<StepView>,
}

/// Evidence rules as a view has them.
fn rules(rules: &EvidenceRules) -> BTreeMap<String, Growing<EvidenceKind>> {
    rules
        .iter()
        .map(|(name, kind)| (name.clone(), (*kind).into()))
        .collect()
}

impl From<&ProcedureDef> for DefinitionView {
    fn from(d: &ProcedureDef) -> Self {
        Self {
            name: d.name.clone(),
            description: d.description.clone(),
            head: d.head.clone(),
            on_new_head: d.on_new_head.clone(),
            start: Some(StartView {
                evidence: rules(&d.start.evidence),
            }),
            step: d.step.iter().map(Into::into).collect(),
        }
    }
}

impl From<&StepDefinition> for StepView {
    fn from(step: &StepDefinition) -> Self {
        Self {
            name: step.name.clone(),
            kind: step.kind.into(),
            by: step.by.map(Into::into),
            evidence: rules(&step.evidence),
            checks: step.checks.clone(),
            next: step.next.clone(),
            on_fail: step.on_fail.clone(),
            task: step.task.as_ref().map(|task| SpawnView {
                title: task.title.clone(),
                labels: task.labels.clone(),
                body: task.body.clone(),
                exclude: task.exclude.map(Into::into),
            }),
            breach: step.breach,
        }
    }
}

/// One version of a project procedure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProcedureView {
    /// Owning project.
    #[schema(schema_with = schema::project_key)]
    pub project: ProjectKey,
    /// Procedure name.
    pub name: String,
    /// Version pinned by a run.
    pub version: u32,
    /// Immutable definition.
    pub definition: DefinitionView,
    /// Who defined it.
    #[schema(schema_with = schema::agent_id)]
    pub defined_by: AgentId,
    /// When it was defined.
    #[schema(schema_with = schema::timestamp)]
    pub defined_at: Timestamp,
}

/// Procedures in one project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProcedureList {
    /// Procedure definitions.
    pub procedures: Vec<ProcedureView>,
}

/// Start a pinned procedure run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartProcedureBody {
    /// Procedure name.
    pub name: String,
    /// Initial evidence.
    #[serde(default)]
    #[schema(value_type = BTreeMap<String, FieldValue>)]
    pub evidence: Evidence,
}

/// Detach a live run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DetachProcedureBody {
    /// Why this run is being detached.
    pub reason: String,
}

/// The action requested on a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReportOutcome {
    /// Report a pass.
    Pass,
    /// Report a failure.
    Fail,
    /// Report a new head. It isn't about a step, so the path's step isn't read.
    Head,
    /// Re-enter the current step.
    Retry,
}

/// Report evidence or re-enter a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportStepBody {
    /// Requested action.
    pub outcome: ReportOutcome,
    /// Reported fields, including the head.
    #[serde(default)]
    #[schema(value_type = BTreeMap<String, FieldValue>)]
    pub evidence: Evidence,
    /// Work report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// Reason for a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Claim credential when required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::token_or_null)]
    pub token: Option<ClaimToken>,
    /// Force a work pass or return to a seen head.
    #[serde(default)]
    pub force: bool,
}

impl ReportStepBody {
    /// The credential the body presents.
    ///
    /// # Errors
    /// When the body gives both a token and `force`.
    pub fn credential(&self) -> Result<muster_core::Credential, crate::TokenAndForce> {
        crate::body::credential(self.token.as_ref(), self.force)
    }
}

/// Raise a question on a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RaiseDecisionBody {
    /// The question.
    pub question: String,
    /// Addressee, defaulting to person.
    #[serde(default)]
    #[schema(value_type = String)]
    pub to: DecisionAddressee,
    /// Possible answers: at most 10, none empty.
    #[serde(default)]
    pub options: Vec<String>,
}

/// Answer a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AnswerDecisionBody {
    /// The answer.
    pub answer: String,
    /// Fail the current decision step.
    #[serde(default)]
    pub send_back: bool,
}

/// A question on a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DecisionView {
    /// Number within the task, never reused.
    pub n: u32,
    /// The question.
    pub question: String,
    /// Choices suggested by the asker.
    pub options: Vec<String>,
    /// Who must answer.
    #[schema(value_type = String)]
    pub to: DecisionAddressee,
    /// The asker.
    #[schema(schema_with = schema::agent_id)]
    pub by: AgentId,
    /// When the question was raised.
    #[schema(schema_with = schema::timestamp)]
    pub at: Timestamp,
    /// The answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// Who answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>)]
    pub answered_by: Option<AgentId>,
    /// When the answer was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::timestamp_or_null)]
    pub answered_at: Option<Timestamp>,
}

impl From<&muster_core::Decision> for DecisionView {
    fn from(v: &muster_core::Decision) -> Self {
        Self {
            n: v.n,
            question: v.question.clone(),
            options: v.options.clone(),
            to: v.to.clone(),
            by: v.by.clone(),
            at: v.at,
            answer: v.answer.clone(),
            answered_by: v.answered_by.clone(),
            answered_at: v.answered_at,
        }
    }
}

/// One accepted report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EvidenceView {
    /// The reported fields.
    #[schema(value_type = BTreeMap<String, FieldValue>)]
    pub fields: Evidence,
    /// Who supplied the evidence.
    #[schema(schema_with = schema::agent_id)]
    pub by: AgentId,
    /// When it was accepted.
    #[schema(schema_with = schema::timestamp)]
    pub at: Timestamp,
    /// The round in which it was accepted.
    pub round: u32,
}

impl From<&muster_core::StepEvidence> for EvidenceView {
    fn from(v: &muster_core::StepEvidence) -> Self {
        Self {
            fields: v.fields.clone(),
            by: v.by.clone(),
            at: v.at,
            round: v.round,
        }
    }
}

/// One pinned run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunView {
    /// Procedure name.
    pub name: String,
    /// Pinned definition version.
    pub version: u32,
    /// Current step.
    pub step: String,
    /// When this round started.
    #[schema(schema_with = schema::timestamp)]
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
    #[schema(value_type = BTreeMap<String, FieldValue>)]
    pub start: Evidence,
    /// The latest gate evidence by step.
    pub evidence: BTreeMap<String, EvidenceView>,
    /// Report of the last work pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// The authors of the work.
    #[schema(value_type = Vec<String>)]
    pub authors: BTreeSet<AgentId>,
    /// The spawned task for the current round, once its id has been assigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::task_id_or_null)]
    pub awaits: Option<TaskId>,
    /// How many breaches were recorded.
    pub breaches: u32,
    /// How the run ended, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(schema_with = schema::run_end, required = false)]
    pub ended: Option<Growing<RunEnd>>,
}

impl From<&muster_core::Run> for RunView {
    fn from(v: &muster_core::Run) -> Self {
        Self {
            name: v.name.clone(),
            step: v.step.clone(),
            rounds: v.rounds.clone(),
            head: v.head.clone(),
            heads: v.heads.clone(),
            start: v.start.clone(),
            report: v.report.clone(),
            authors: v.authors.clone(),
            awaits: v.awaits.clone(),
            version: v.version,
            since: v.since,
            round: v.round,
            breaches: v.breaches,
            ended: v.ended.map(Into::into),
            evidence: v
                .evidence
                .iter()
                .map(|(k, e)| (k.clone(), e.into()))
                .collect(),
        }
    }
}

/// A spawned task’s parent and round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServesView {
    /// The task following the run.
    #[schema(schema_with = schema::task_id)]
    pub task: TaskId,
    /// The spawning step.
    pub step: String,
    /// The spawning round.
    pub round: u32,
}

impl From<&muster_core::Serves> for ServesView {
    fn from(v: &muster_core::Serves) -> Self {
        Self {
            task: v.task.clone(),
            step: v.step.clone(),
            round: v.round,
        }
    }
}

/// Read-only verdict for a gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GateView {
    /// Whether the earlier gates have passed, this gate is current and the caller may pass it.
    pub allowed: bool,
    /// Reason the gate is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A live run on the board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunSummary {
    /// Task following the procedure.
    #[schema(schema_with = schema::task_id)]
    pub task: TaskId,
    /// Procedure name.
    pub name: String,
    /// Current step.
    pub step: String,
    /// Current round.
    pub round: u32,
    /// Time the round began.
    #[schema(schema_with = schema::timestamp)]
    pub since: Timestamp,
}

/// Live runs matching the filters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunList {
    /// The runs.
    pub runs: Vec<RunSummary>,
}

/// Filters for the run board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct RunsParams {
    /// Limit the result to this project.
    #[param(value_type = Option<schema::ProjectKeyParam>, inline)]
    pub project: Option<ProjectKey>,
    /// Procedure name.
    pub procedure: Option<String>,
    /// Current step.
    pub step: Option<String>,
}

/// Select a particular definition version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ProcedureParams {
    /// Version, latest when absent.
    #[param(value_type = Option<u32>, minimum = 1)]
    pub version: Option<std::num::NonZeroU32>,
}

/// Select the contents of an export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ExportParams {
    /// Limit the result to this project.
    #[param(value_type = Option<schema::ProjectKeyParam>, inline)]
    pub project: Option<ProjectKey>,
    /// Include procedure definition records.
    pub procedures: Option<bool>,
}
