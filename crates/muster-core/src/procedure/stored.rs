//! Runs and decisions that come from a file and not from [`crate::decide_step`]: an import
//! checks that each is one its rules could have written (docs/procedures.md, "Export, import
//! and restore").

use super::decision::{DECISION_BYTES, DECISIONS, check_question};
use super::definition::is_head;
use super::{
    Decision, DecisionError, Evidence, EvidenceRules, EvidenceValue, ProcedureDef, Run, StepKind,
};

/// The most heads, and the most authors, a run records.
const TRACKED: usize = 64;

/// Why a run isn't one its definition allows.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RunError {
    /// The run names another procedure.
    #[error("it follows {0}, not this definition")]
    Definition(String),
    /// The run names a step its definition doesn't have.
    #[error("its definition has no step {0}")]
    Step(String),
    /// A step's rounds don't count from 1, or the run's round isn't its step's.
    #[error("the round of {0} doesn't add up")]
    Round(String),
    /// Evidence that no accepted report of the step could have given.
    #[error("the evidence of {0} isn't what its definition asks for")]
    Evidence(String),
    /// More than 64 heads, one that isn't a head, or a current one that isn't among them.
    #[error("its heads don't add up")]
    Heads,
    /// More than 64 authors.
    #[error("it has more than 64 authors")]
    Authors,
    /// An awaited task at a step that spawns none, or of a run that has ended.
    #[error("it awaits a task at {0}, which waits for none")]
    Awaits(String),
    /// A live run at a `task` step that awaits no task, though entering one spawns it.
    #[error("it awaits no task at {0}, which waits for one")]
    Unawaited(String),
    /// A run is live though its task is closed, which ends it.
    #[error("it is live, and its task is closed")]
    Closed,
}

/// Whether `fields` are what a report under `rules` records: every field, of its type, and
/// nothing else but the head.
fn fits(rules: &EvidenceRules, fields: &Evidence, head: Option<&str>) -> bool {
    rules
        .iter()
        .all(|(name, kind)| fields.get(name).is_some_and(|value| kind.accepts(value)))
        && fields.iter().all(|(name, value)| {
            rules.contains_key(name)
                || (Some(name.as_str()) == head
                    && matches!(value, EvidenceValue::Text(text) if is_head(text)))
        })
}

impl ProcedureDef {
    /// Checks that `run` is one that following this definition could have left: its steps,
    /// their rounds and their evidence are the definition's, and its size is bounded as theirs
    /// is. It doesn't check that the gates were passed in order, which only the task's events
    /// say.
    ///
    /// # Errors
    /// The first thing that doesn't add up.
    pub fn check_run(&self, run: &Run) -> Result<(), RunError> {
        if run.name != self.name {
            return Err(RunError::Definition(run.name.clone()));
        }
        let step = |name: &str| {
            self.step
                .iter()
                .find(|step| step.name == name)
                .ok_or_else(|| RunError::Step(name.to_owned()))
        };
        let current = step(&run.step)?;
        if run.rounds.get(&run.step) != Some(&run.round) {
            return Err(RunError::Round(run.step.clone()));
        }
        for (name, round) in &run.rounds {
            step(name)?;
            if *round == 0 {
                return Err(RunError::Round(name.clone()));
            }
        }
        if !fits(&self.start.evidence, &run.start, None) {
            return Err(RunError::Evidence("[start]".to_owned()));
        }
        for (name, given) in &run.evidence {
            if !fits(&step(name)?.evidence, &given.fields, self.head.as_deref()) {
                return Err(RunError::Evidence(name.clone()));
            }
        }
        if run.heads.len() > TRACKED
            || !run.heads.iter().all(|head| is_head(head))
            || run
                .head
                .as_ref()
                .is_some_and(|head| !run.heads.contains(head))
        {
            return Err(RunError::Heads);
        }
        if run.authors.len() > TRACKED {
            return Err(RunError::Authors);
        }
        let waits = run.ended.is_none() && current.kind == StepKind::Task;
        match (&run.awaits, waits) {
            (Some(_), false) => Err(RunError::Awaits(run.step.clone())),
            (None, true) => Err(RunError::Unawaited(run.step.clone())),
            _ => Ok(()),
        }
    }
}

/// Checks that a task could hold `decisions`: at most [`DECISIONS`], numbered upwards, each
/// within the limits of [`crate::raise_decision`] and [`crate::answer_decision`], and answered
/// whole or not at all.
///
/// # Errors
/// The first that isn't one a task holds.
pub fn check_decisions(decisions: &[Decision]) -> Result<(), DecisionError> {
    if decisions.len() > DECISIONS {
        return Err(DecisionError::Held);
    }
    let mut last = 0;
    for decision in decisions {
        if decision.n <= last {
            return Err(DecisionError::Number(decision.n));
        }
        last = decision.n;
        check_question(&decision.question, &decision.options)?;
        match (
            &decision.answer,
            &decision.answered_by,
            &decision.answered_at,
        ) {
            (None, None, None) => {}
            (Some(answer), Some(_), Some(_)) => {
                if answer.trim().is_empty() {
                    return Err(DecisionError::NoAnswer);
                }
                if answer.len() > DECISION_BYTES {
                    return Err(DecisionError::AnswerSize);
                }
            }
            _ => return Err(DecisionError::PartAnswered(decision.n)),
        }
    }
    Ok(())
}
