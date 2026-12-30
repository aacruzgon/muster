use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::TaskId;

/// Fields supplied in a report or at the start of a run.
pub type Evidence = BTreeMap<String, EvidenceValue>;
/// Required fields and their types: at most 32 in a valid definition.
pub type EvidenceRules = BTreeMap<String, EvidenceKind>;

/// A value supplied as evidence. The definition distinguishes the string types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EvidenceValue {
    /// An integer.
    Int(i64),
    /// Text, a head, or a task id.
    Text(String),
}

/// The shape of a required evidence field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EvidenceKind {
    /// An integer.
    Int,
    /// A full lowercase Git object id.
    Sha,
    /// At most 200 characters, with no control characters.
    Text,
    /// A task id.
    Task,
}

pub(super) fn is_head(text: &str) -> bool {
    matches!(text.len(), 40 | 64)
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

impl EvidenceKind {
    pub(super) fn accepts(self, value: &EvidenceValue) -> bool {
        match (self, value) {
            (Self::Int, EvidenceValue::Int(_)) => true,
            (Self::Sha, EvidenceValue::Text(text)) => is_head(text),
            (Self::Text, EvidenceValue::Text(text)) => {
                text.chars().count() <= 200 && !text.chars().any(char::is_control)
            }
            (Self::Task, EvidenceValue::Text(text)) => text.parse::<TaskId>().is_ok(),
            _ => false,
        }
    }
}

/// What a step waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StepKind {
    /// Work under the run task's claim.
    Work,
    /// An outside check for the current head.
    Check,
    /// A verdict from a spawned task.
    Task,
    /// An answer to every open decision.
    Decision,
    /// An outside fact.
    Record,
}

/// Who may report a step's result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StepBy {
    /// The run task's holder.
    Holder,
    /// Any agent.
    Anyone,
    /// An agent outside the run's authors.
    NotAuthor,
    /// The spawned task's holder, outside the run's authors.
    TaskHolder,
    /// An agent named human with no launcher.
    Person,
}

/// Who can't claim the task a step spawns: a set that grows in `/v1`, whose values this build
/// enforces. A definition that names another is refused, since its exclusion wouldn't be kept.
///
/// Not `#[non_exhaustive]`, on purpose: the store matches it exhaustively, so a new value
/// doesn't compile until the store says whom it excludes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnExclusion {
    /// Any author of the work served by the task.
    Authors,
}

/// Data for a task spawned on entry to a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnDefinition {
    /// Title template.
    pub title: String,
    /// Labels on the new task.
    #[serde(default)]
    pub labels: BTreeSet<String>,
    /// Inline body template.
    pub body: String,
    /// An optional claim exclusion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<SpawnExclusion>,
}

/// The evidence a new run requires.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartDefinition {
    /// Required evidence fields.
    #[serde(default)]
    pub evidence: EvidenceRules,
}

/// One node of a procedure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepDefinition {
    /// Name within the procedure.
    pub name: String,
    /// The gate's kind.
    pub kind: StepKind,
    /// Who may report. Work and task steps have implicit reporters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<StepBy>,
    /// Required pass evidence.
    #[serde(default)]
    pub evidence: EvidenceRules,
    /// The outside checks that a check step's reporter waits for, by name. They mean something
    /// to the reporter only: no gate reads them (docs/ci-events.md, "The required checks").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<String>>,
    /// Where a pass leads. Its absence ends the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// Where a failure leads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fail: Option<String>,
    /// The task a task step spawns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<SpawnDefinition>,
    /// Whether an out-of-order record is accepted as a breach.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub breach: bool,
}

impl StepDefinition {
    /// The effective reporter, or none for a decision step.
    pub const fn reporter(&self) -> Option<StepBy> {
        match self.kind {
            StepKind::Work => Some(StepBy::Holder),
            StepKind::Task => Some(StepBy::TaskHolder),
            StepKind::Decision => None,
            StepKind::Check | StepKind::Record => self.by,
        }
    }
}

/// The immutable contents of one project procedure version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcedureDef {
    /// Name within the project.
    pub name: String,
    /// What the procedure does.
    #[serde(default)]
    pub description: String,
    /// The evidence key holding the current head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The earliest step reset by a new head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_new_head: Option<String>,
    /// Required starting evidence.
    #[serde(default)]
    pub start: StartDefinition,
    /// Steps, with the entry step first.
    pub step: Vec<StepDefinition>,
}

/// A definition that breaks a graph or gate rule.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProcedureError {
    /// A procedure has no steps or more than 16.
    #[error("a procedure needs 1 to 16 steps")]
    StepCount,
    /// A name is empty, too long, or not a path segment.
    #[error("invalid name {0:?}")]
    Name(String),
    /// A step, or `[start]`, requires more than 32 evidence fields.
    #[error("{0} needs more than 32 evidence fields")]
    EvidenceCount(String),
    /// Two steps have the same name.
    #[error("step {0} is defined twice")]
    DuplicateStep(String),
    /// An edge names a step that doesn't exist.
    #[error("unknown step {0}")]
    UnknownStep(String),
    /// A next edge loops or a node is unreachable.
    #[error("next must reach every step once and end")]
    PassPath,
    /// A failure edge moves forward.
    #[error("failure at {0} must go to an earlier step")]
    FailurePath(String),
    /// The gate's options do not fit its kind.
    #[error("invalid gate configuration at {0}")]
    Gate(String),
    /// A step that isn't a check names checks, or a check step names none, more than 32, one
    /// twice, or one that is blank, over 200 characters or has a control character.
    #[error(
        "invalid checks at {0}: only a check step names them, 1 to 32 different names, each 1 to \
         200 characters, not blank, with no control characters"
    )]
    Checks(String),
    /// The head and reset step don't describe a valid head reset.
    #[error("invalid head field or reset step")]
    Head,
    /// A template references evidence that cannot be known on entry.
    #[error("invalid task template at {0}")]
    Template(String),
}

/// Walk placeholders without interpreting any text substituted for them.
pub(super) fn render(
    template: &str,
    mut field: impl FnMut(&str) -> Option<String>,
) -> Option<String> {
    let mut result = String::new();
    let mut rest = template;
    while let Some((literal, after)) = rest.split_once('{') {
        if literal.contains('}') {
            return None;
        }
        let (name, next) = after.split_once('}')?;
        result.push_str(literal);
        result.push_str(&field(name)?);
        rest = next;
    }
    if rest.contains('}') {
        return None;
    }
    result.push_str(rest);
    Some(result)
}

fn check_name(name: &str) -> Result<(), ProcedureError> {
    if !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        Ok(())
    } else {
        Err(ProcedureError::Name(name.to_owned()))
    }
}

/// The most evidence fields a step, or the start, may require. A value is at most 200
/// characters, so this bounds the evidence a run holds, and with it every reply and change set
/// that carries the run whole (docs/procedures.md, "The run").
const EVIDENCE_FIELDS: usize = 32;

/// The most checks a step may name.
const CHECKS: usize = 32;

/// Checks how many fields `at` requires, and their names, which reports and templates use.
fn check_evidence(at: &str, rules: &EvidenceRules) -> Result<(), ProcedureError> {
    if rules.len() > EVIDENCE_FIELDS {
        return Err(ProcedureError::EvidenceCount(at.to_owned()));
    }
    rules.keys().try_for_each(|name| check_name(name))
}

impl ProcedureDef {
    /// The pass path, in execution order. Every valid step appears exactly once.
    pub(super) fn path(&self) -> Result<Vec<&StepDefinition>, ProcedureError> {
        if !(1..=16).contains(&self.step.len()) {
            return Err(ProcedureError::StepCount);
        }
        let mut names = BTreeMap::new();
        for step in &self.step {
            check_name(&step.name)?;
            if names.insert(step.name.as_str(), step).is_some() {
                return Err(ProcedureError::DuplicateStep(step.name.clone()));
            }
        }
        let mut path = Vec::new();
        let mut seen = BTreeSet::new();
        let mut next = Some(self.step[0].name.as_str());
        while let Some(name) = next {
            let step = names
                .get(name)
                .ok_or_else(|| ProcedureError::UnknownStep(name.to_owned()))?;
            if !seen.insert(name) {
                return Err(ProcedureError::PassPath);
            }
            path.push(*step);
            next = step.next.as_deref();
        }
        if path.len() != self.step.len() {
            return Err(ProcedureError::PassPath);
        }
        Ok(path)
    }

    /// Checks the pass path, failure edges, evidence fields, gate configuration, named
    /// checks and template fields.
    ///
    /// # Errors
    /// Returns the first invalid part of the definition.
    pub fn validate(&self) -> Result<(), ProcedureError> {
        check_name(&self.name)?;
        let path = self.path()?;
        check_evidence("[start]", &self.start.evidence)?;
        let mut available: BTreeSet<_> = self.start.evidence.keys().map(String::as_str).collect();
        for (index, step) in path.iter().enumerate() {
            if let Some(fail) = &step.on_fail {
                let target = position(&path, fail)?;
                if target >= index {
                    return Err(ProcedureError::FailurePath(step.name.clone()));
                }
            }
            check_evidence(&step.name, &step.evidence)?;
            step.validate_gate()?;
            step.validate_checks()?;
            if let Some(task) = &step.task {
                let value = |name: &str| {
                    (matches!(name, "id" | "title") || available.contains(name)).then(String::new)
                };
                if task.body.len() > 64 * 1024
                    || task.title.trim().is_empty()
                    || render(&task.title, value).is_none()
                    || render(&task.body, value).is_none()
                {
                    return Err(ProcedureError::Template(step.name.clone()));
                }
            }
            available.extend(step.evidence.keys().map(String::as_str));
        }
        self.validate_head(&path)
    }

    fn validate_head(&self, path: &[&StepDefinition]) -> Result<(), ProcedureError> {
        match (&self.head, &self.on_new_head) {
            (None, None) => Ok(()),
            (Some(head), Some(reset)) => {
                let reset = position(path, reset)?;
                let mut found = false;
                for (index, step) in path.iter().enumerate() {
                    if let Some(kind) = step.evidence.get(head) {
                        if *kind != EvidenceKind::Sha
                            || (index < reset && step.kind != StepKind::Work)
                        {
                            return Err(ProcedureError::Head);
                        }
                        found = true;
                    }
                }
                if found {
                    Ok(())
                } else {
                    Err(ProcedureError::Head)
                }
            }
            _ => Err(ProcedureError::Head),
        }
    }
}

impl StepDefinition {
    fn validate_gate(&self) -> Result<(), ProcedureError> {
        let valid = match self.kind {
            StepKind::Work => self.by.is_none_or(|by| by == StepBy::Holder),
            StepKind::Task => self.by.is_none_or(|by| by == StepBy::TaskHolder),
            StepKind::Decision => self.by.is_none() && self.evidence.is_empty(),
            StepKind::Check | StepKind::Record => {
                matches!(
                    self.by,
                    Some(StepBy::Anyone | StepBy::NotAuthor | StepBy::Person | StepBy::Holder)
                )
            }
        };
        if valid
            && (self.kind == StepKind::Task) == self.task.is_some()
            && (!self.breach || self.kind == StepKind::Record)
        {
            Ok(())
        } else {
            Err(ProcedureError::Gate(self.name.clone()))
        }
    }

    fn validate_checks(&self) -> Result<(), ProcedureError> {
        let Some(checks) = &self.checks else {
            return Ok(());
        };
        let named = |name: &String| {
            !name.trim().is_empty()
                && name.chars().count() <= 200
                && !name.chars().any(char::is_control)
        };
        let different: BTreeSet<_> = checks.iter().collect();
        if self.kind == StepKind::Check
            && (1..=CHECKS).contains(&checks.len())
            && different.len() == checks.len()
            && checks.iter().all(named)
        {
            Ok(())
        } else {
            Err(ProcedureError::Checks(self.name.clone()))
        }
    }
}

pub(super) fn position(path: &[&StepDefinition], name: &str) -> Result<usize, ProcedureError> {
    path.iter()
        .position(|step| step.name == name)
        .ok_or_else(|| ProcedureError::UnknownStep(name.to_owned()))
}
