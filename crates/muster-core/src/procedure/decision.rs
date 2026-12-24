//! Raising and answering a decision (docs/procedures.md, "Decisions"): what a task may hold,
//! and who may answer.

use jiff::Timestamp;

use crate::AgentId;

use super::definition::position;
use super::{Decision, DecisionAddressee, ProcedureDef, ProcedureError, Run, StepKind};

/// The most decisions a task holds. The schema's `ASSERT` has the same limit.
pub const DECISIONS: usize = 20;
/// The most bytes a decision's question and options take together, and the most its answer
/// takes.
pub const DECISION_BYTES: usize = 8 * 1024;
/// The most options a question suggests. They are choices to read in a line each, so ten is
/// more than a person weighs; the cap is what keeps the byte limit meaningful, since a request
/// can carry thousands of options of no text at all, and every write of the run writes all of
/// the task's decisions again.
pub const DECISION_OPTIONS: usize = 10;

/// Why a decision isn't raised or answered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DecisionError {
    /// A question of nothing but spaces.
    #[error("a decision needs a question")]
    NoQuestion,
    /// An answer of nothing but spaces.
    #[error("a decision needs an answer")]
    NoAnswer,
    /// An option of nothing but spaces.
    #[error("an option needs text")]
    NoOption,
    /// More than [`DECISION_OPTIONS`] options.
    #[error("a question takes at most {DECISION_OPTIONS} options")]
    TooManyOptions,
    /// The question with its options is past [`DECISION_BYTES`].
    #[error("a question and its options take at most {DECISION_BYTES} bytes")]
    QuestionSize,
    /// The answer is past [`DECISION_BYTES`].
    #[error("an answer takes at most {DECISION_BYTES} bytes")]
    AnswerSize,
    /// The task holds [`DECISIONS`] decisions, and none is answered.
    #[error("the task has {DECISIONS} open decisions")]
    TooMany,
    /// The run has passed its last `decision` step, so nothing would wait for the answer.
    #[error("the run is at {step}, past its decision step: raise the question as a new task")]
    TooLate {
        /// The run's current step.
        step: String,
    },
    /// The task holds no decision with this number.
    #[error("the task has no decision {0}")]
    Unknown(u32),
    /// The decision has its answer.
    #[error("decision {0} is already answered")]
    Answered(u32),
    /// The caller is neither the addressee nor a person.
    #[error("only {} may answer this decision", String::from(.0.clone()))]
    Addressee(DecisionAddressee),
    /// More than [`DECISIONS`] stored, answered or not.
    #[error("a task holds at most {DECISIONS} decisions")]
    Held,
    /// A stored decision whose number isn't above the one before it.
    #[error("decision {0} is out of order")]
    Number(u32),
    /// A stored answer without who gave it and when, or the other way round.
    #[error("decision {0} is only part answered")]
    PartAnswered(u32),
    /// A task's decision numbers ran out.
    #[error("the task has no more decision numbers")]
    Exhausted,
    /// The run's definition doesn't have its step.
    #[error(transparent)]
    Definition(#[from] ProcedureError),
}

/// Whether a question and its options are within a decision's limits.
pub(super) fn check_question(question: &str, options: &[String]) -> Result<(), DecisionError> {
    if question.trim().is_empty() {
        return Err(DecisionError::NoQuestion);
    }
    if options.len() > DECISION_OPTIONS {
        return Err(DecisionError::TooManyOptions);
    }
    if options.iter().any(|option| option.trim().is_empty()) {
        return Err(DecisionError::NoOption);
    }
    if question.len() + options.iter().map(String::len).sum::<usize>() > DECISION_BYTES {
        return Err(DecisionError::QuestionSize);
    }
    Ok(())
}

/// The task's decisions once `by` has raised `question`, the new one last. `live` is the task's
/// live run and its definition, if it has one.
///
/// A task that holds [`DECISIONS`] lets its oldest answered one go, which stays in its events.
/// The newest is always kept, so the next number is never one that was used.
///
/// # Errors
/// Why the question isn't taken.
pub fn raise_decision(
    held: &[Decision],
    live: Option<(&Run, &ProcedureDef)>,
    question: &str,
    options: &[String],
    to: &DecisionAddressee,
    by: &AgentId,
    now: Timestamp,
) -> Result<Vec<Decision>, DecisionError> {
    check_question(question, options)?;
    if let Some((run, definition)) = live {
        let path = definition.path()?;
        let current = position(&path, &run.step)?;
        let last = path
            .iter()
            .rposition(|step| step.kind == StepKind::Decision);
        if last.is_some_and(|last| current > last) {
            return Err(DecisionError::TooLate {
                step: run.step.clone(),
            });
        }
    }
    let n = held
        .iter()
        .map(|decision| decision.n)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(DecisionError::Exhausted)?;
    let mut decisions = held.to_vec();
    while decisions.len() >= DECISIONS {
        let oldest = decisions
            .iter()
            .position(|decision| decision.answer.is_some())
            .ok_or(DecisionError::TooMany)?;
        decisions.remove(oldest);
    }
    decisions.push(Decision {
        n,
        question: question.to_owned(),
        options: options.to_vec(),
        to: to.clone(),
        by: by.clone(),
        at: now,
        answer: None,
        answered_by: None,
        answered_at: None,
    });
    Ok(decisions)
}

/// The task's decisions once `by` has answered number `n`. What the answer does to a run is
/// [`crate::decide_step`]'s, with these decisions as its facts.
///
/// # Errors
/// Why the answer isn't taken.
pub fn answer_decision(
    held: &[Decision],
    n: u32,
    answer: &str,
    by: &AgentId,
    launcher: Option<&str>,
    now: Timestamp,
) -> Result<Vec<Decision>, DecisionError> {
    let mut decisions = held.to_vec();
    let decision = decisions
        .iter_mut()
        .find(|decision| decision.n == n)
        .ok_or(DecisionError::Unknown(n))?;
    if !decision.to.may_answer(by, launcher) {
        return Err(DecisionError::Addressee(decision.to.clone()));
    }
    if decision.answer.is_some() {
        return Err(DecisionError::Answered(n));
    }
    if answer.trim().is_empty() {
        return Err(DecisionError::NoAnswer);
    }
    if answer.len() > DECISION_BYTES {
        return Err(DecisionError::AnswerSize);
    }
    decision.answer = Some(answer.to_owned());
    decision.answered_by = Some(by.clone());
    decision.answered_at = Some(now);
    Ok(decisions)
}
