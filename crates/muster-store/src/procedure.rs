//! Records and requests for the procedure transactions.
use jiff::Timestamp;
use muster_core::{AgentId, DecisionAddressee, ProcedureDef, ProjectKey};
use serde_json::{Value as Json, json};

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

/// The facts about a task's run and the round it serves, beside the task's row and in the same
/// statement's snapshot: the pinned steps of its own live run (`run_steps`), and the run it
/// serves (`parent_run`) with that run's steps (`parent_steps`).
///
/// Only the fields the rules read are selected. A step's spawned-task body is up to 64 KiB and
/// a run's report as large as a close's, and a page reads these for every candidate, so whole
/// they made a reply past the SDK's limit (GitHub #459). `commit.rs` decodes them. A run whose
/// definition is missing reads as having no steps, a bad record of its own: a method called on
/// `NONE` would fail the whole page.
macro_rules! procedure_fields {
    () => {
        "serves.task.procedure.{ name, version, step, since, round, awaits, ended, authors } \
           AS parent_run, \
         IF procedure != NONE AND procedure.ended = NONE { \
           (type::record('procedure', [record::id(project), procedure.name, procedure.version]).definition.step \
             ?? []).map(|$s| { name: $s.name, kind: $s.kind, exclude: $s.task.exclude }) \
         } AS run_steps, \
         IF serves.task.procedure != NONE AND serves.task.procedure.ended = NONE { \
           (type::record('procedure', [record::id(serves.task.project), serves.task.procedure.name, serves.task.procedure.version]).definition.step \
             ?? []).map(|$s| { name: $s.name, kind: $s.kind, exclude: $s.task.exclude }) \
         } AS parent_steps, "
    };
}
pub(crate) use procedure_fields;

/// The fields a candidate's query leaves out (`OMIT`): every one a write can make as large as
/// its request, and which no readiness rule reads. [`without_large_fields`] puts them back
/// empty for the decode.
macro_rules! large_fields {
    () => {
        "body, report, acceptance, files, decisions, \
         procedure.report, procedure.evidence, procedure.start"
    };
}
pub(crate) use large_fields;

/// A candidate's row with its [`large_fields`] put back empty, so it decodes. A task read so is
/// judged, never written or handed out.
pub(crate) fn without_large_fields(fields: &mut serde_json::Map<String, Json>) {
    fields.insert("body".to_owned(), Json::String(String::new()));
    for omitted in ["acceptance", "files"] {
        fields.insert(omitted.to_owned(), Json::Array(Vec::new()));
    }
    if let Some(Json::Object(run)) = fields.get_mut("procedure") {
        for omitted in ["evidence", "start"] {
            run.insert(omitted.to_owned(), json!({}));
        }
    }
}
