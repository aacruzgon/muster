//! Definitions and pure rules for procedures (docs/procedures.md).

mod decision;
mod definition;
mod run;
mod step;
mod stored;

pub use decision::{
    DECISION_BYTES, DECISION_OPTIONS, DECISIONS, DecisionError, answer_decision, raise_decision,
};
pub use definition::{
    Evidence, EvidenceKind, EvidenceRules, EvidenceValue, ProcedureDef, ProcedureError,
    SpawnDefinition, SpawnExclusion, StartDefinition, StepBy, StepDefinition, StepKind,
};
pub use run::{Decision, DecisionAddressee, Run, RunEnd, Serves, StepEvidence};
pub use step::{
    GateActor, GateError, SpawnTask, StepAction, StepChange, StepEvent, StepFacts, check_gate,
    decide_step,
};
pub use stored::{RunError, check_decisions};
