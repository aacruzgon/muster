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

pub(super) fn pending<T>(operation: &'static str) -> std::future::Ready<StoreResult<T>> {
    std::future::ready(Err(StoreError::Unavailable(Box::new(NotImplemented {
        task: PendingTask::Procedures,
        operation,
    }))))
}
