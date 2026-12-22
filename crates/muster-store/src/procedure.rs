//! Records and requests for the procedure transactions.
use jiff::Timestamp;
use muster_core::{AgentId, DecisionAddressee, ProcedureDef, ProjectKey};

use crate::{NotImplemented, PendingTask, StoreError, StoreResult};

/// A definition as stored, including its allocated version and provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcedureVersion {
    /// Project owning the definition.
    pub project: ProjectKey,
    /// Version allocated by the defining transaction.
    pub version: u32,
    /// Immutable contents.
    pub definition: ProcedureDef,
    /// Who defined it.
    pub defined_by: AgentId,
    /// When the definition was recorded.
    pub defined_at: Timestamp,
}

/// Filter for the live run board.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RunFilter {
    /// One project, or all.
    pub project: Option<ProjectKey>,
    /// Procedure name.
    pub procedure: Option<String>,
    /// Step name.
    pub step: Option<String>,
}

/// An agent's question and its intended addressee.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionQuestion {
    /// Question text.
    pub question: String,
    /// Suggested options.
    pub options: Vec<String>,
    /// Who should answer.
    pub to: DecisionAddressee,
}

/// A caller's response to a numbered question on the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionAnswer {
    /// Number of the question within the task.
    pub number: u32,
    /// Text of the answer.
    pub answer: String,
    /// Return a waiting run to its work step.
    pub send_back: bool,
    /// The caller's launcher, if one was supplied.
    pub launcher: Option<String>,
}

pub(super) fn pending<T>(operation: &'static str) -> std::future::Ready<StoreResult<T>> {
    std::future::ready(Err(StoreError::Unavailable(Box::new(NotImplemented {
        task: PendingTask::Procedures,
        operation,
    }))))
}

// Select the pinned definitions only for procedure tasks. The parent run and its
// definition are read beside the spawned task, in the same statement snapshot.
macro_rules! procedure_fields {
    () => {
        "serves.task.procedure AS parent_run, \
         IF procedure != NONE AND procedure.ended = NONE { \
           type::record('procedure', [record::id(project), procedure.name, procedure.version]).definition.step \
         } AS run_steps, \
         IF serves.task.procedure != NONE AND serves.task.procedure.ended = NONE { \
           type::record('procedure', [record::id(serves.task.project), serves.task.procedure.name, serves.task.procedure.version]).definition.step \
         } AS parent_steps, "
    };
}
pub(crate) use procedure_fields;
