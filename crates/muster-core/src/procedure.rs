//! Definitions and pure rules for procedures (docs/procedures.md).

mod definition;
mod run;
mod step;

pub use definition::{
    Evidence, EvidenceKind, EvidenceRules, EvidenceValue, ProcedureDef, ProcedureError,
    SpawnDefinition, SpawnExclusion, StartDefinition, StepBy, StepDefinition, StepKind,
};
pub use run::{Decision, DecisionAddressee, Run, RunEnd, Serves, StepEvidence};
pub use step::{
    GateActor, GateError, SpawnTask, StepAction, StepChange, StepEvent, StepFacts, check_gate,
    decide_step,
};
