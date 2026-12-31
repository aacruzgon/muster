//! Procedures as the store keeps them: the requests and records of their operations, their
//! definitions, and what the reads of a task select of its run. The transactions that move a
//! run are in `run.rs`.

use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use muster_core::{
    AgentId, Credential, DecisionAddressee, Evidence, EvidenceValue, GateError, Lease,
    ProcedureDef, ProjectKey, StepAction, StepKind, TaskId,
};
use serde::Deserialize;
use serde_json::{Value as Json, json};
use surrealdb::types::{Array, Object, RecordId, SurrealValue, Value};

use crate::import::ProcedureKey;
use crate::read::{BadRecord, known_project};
use crate::surreal::{Fail, Param, Stmt, SurrealStore, Tx, to_datetime};
use crate::{
    Missing, NotImplemented, PendingTask, Respond, StoreError, StoreResult, WriteContext, Written,
};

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

/// A live run, as the board lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRun {
    /// The task following the procedure.
    pub task: TaskId,
    /// Procedure name.
    pub name: String,
    /// The version it pinned.
    pub version: NonZeroU32,
    /// Current step.
    pub step: String,
    /// The step's round.
    pub round: u32,
    /// When the round began.
    pub since: Timestamp,
}

/// What readiness reads of the run a task follows, and of the one it serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunStanding {
    /// The kind of the step the task's live run is at, if it has one.
    pub step: Option<StepKind>,
    /// Whether the task was spawned for a round that is void.
    pub void: bool,
}

/// A run to start: of the latest version of a procedure of the task's project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcedureStart {
    /// Procedure name.
    pub name: String,
    /// The evidence its definition's `start` asks for.
    pub evidence: Evidence,
}

/// What a report of a step says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// The step passed.
    Pass,
    /// The step failed.
    Fail,
    /// The run has a new head.
    Head,
    /// The step starts again, in a new round.
    Retry,
}

/// A report on a task's run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRequest {
    /// The task following the run.
    pub task: TaskId,
    /// The step the caller names. A new head isn't about a step, so there it isn't read.
    pub step: String,
    /// What the report says.
    pub outcome: StepOutcome,
    /// The fields reported. A new head is the definition's `head` field, and nothing else.
    pub evidence: Evidence,
    /// A `work` step's report, with its pass.
    pub report: Option<String>,
    /// Why the step failed.
    pub reason: Option<String>,
    /// The claim token of the run's task or of a spawned one, `--force`, or nothing.
    pub credential: Credential,
    /// The caller's launcher, if it named one.
    pub launcher: Option<String>,
    /// The lease of a claim the report revives.
    pub lease: Lease,
}

impl StepRequest {
    /// The request as an action on a run of `definition`. A field the action has no use for is
    /// refused rather than dropped, so nobody takes it for recorded.
    pub(crate) fn action(&self, definition: &ProcedureDef) -> Result<StepAction<'_>, GateError> {
        let step = definition.step.iter().find(|step| step.name == self.step);
        let head_key = definition.head.as_deref();
        if self.report.is_some()
            && !(self.outcome == StepOutcome::Pass
                && step.is_none_or(|step| step.kind == StepKind::Work))
        {
            return Err(GateError::ReportUnused);
        }
        if self.reason.is_some() && self.outcome != StepOutcome::Fail {
            return Err(GateError::ReasonUnused);
        }
        let head = || match head_key.and_then(|key| self.evidence.get(key)) {
            Some(EvidenceValue::Text(head)) => Ok(Some(head.as_str())),
            Some(EvidenceValue::Int(_)) => Err(GateError::InvalidHead),
            None => Ok(None),
        };
        let only =
            |allowed: &dyn Fn(&str) -> bool| match self.evidence.keys().find(|name| !allowed(name))
            {
                Some(extra) => Err(GateError::Evidence(extra.clone())),
                None => Ok(()),
            };
        Ok(match self.outcome {
            // `decide_step` checks a pass's fields against its step.
            StepOutcome::Pass => StepAction::Pass {
                step: &self.step,
                evidence: &self.evidence,
                report: self.report.as_deref(),
            },
            StepOutcome::Fail => {
                only(&|name| {
                    Some(name) == head_key
                        || step.is_some_and(|step| step.evidence.contains_key(name))
                })?;
                StepAction::Fail {
                    step: &self.step,
                    head: head()?,
                    reason: self.reason.as_deref().unwrap_or_default(),
                }
            }
            StepOutcome::Head => {
                let key = head_key.ok_or(GateError::NoHead)?;
                only(&|name| name == key)?;
                StepAction::Head(head()?.ok_or_else(|| GateError::Evidence(key.to_owned()))?)
            }
            StepOutcome::Retry => {
                only(&|_| false)?;
                StepAction::Retry(&self.step)
            }
        })
    }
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

// ---------------------------------------------------------------------------------------------
// Definitions
// ---------------------------------------------------------------------------------------------

const PROCEDURE: Param = Param::new("procedure_id");
const PROJECT: Param = Param::new("project");
const PROJECT_KEY: Param = Param::new("project_key");
const NAME: Param = Param::new("name");
const VERSION: Param = Param::new("version");
const DEFINITION: Param = Param::new("definition");
const DEFINED_BY: Param = Param::new("defined_by");
const DEFINED_AT: Param = Param::new("defined_at");
const IDS: Param = Param::new("ids");
const ROWS: Param = Param::new("rows");

/// The keys of a project's definitions, and of one name's: a range of the record ids, so no
/// definition is read for them. The order isn't relied on.
const KEYS: &str = "SELECT VALUE record::id(id) FROM procedure:[$project_key]..[$project_key, ..]";
const KEYS_OF_NAME: &str = "SELECT VALUE record::id(id) \
    FROM procedure:[$project_key, $name]..[$project_key, $name, ..]";
/// The keys of every definition from a project on.
const KEYS_FROM: &str = "SELECT VALUE record::id(id) FROM procedure:[$project_key]..";
/// The keys of those of `$ids` that exist.
const KEYS_AMONG: &str = "SELECT VALUE record::id(id) FROM $ids";
const ONE: &str = "SELECT version, definition, defined_by, defined_at FROM ONLY $procedure_id";
const CREATE: &str = "CREATE $procedure_id SET project = $project, name = $name, \
    version = $version, definition = $definition, defined_by = $defined_by, \
    defined_at = $defined_at RETURN NONE";
const CREATE_ALL: &str = "INSERT INTO procedure $rows RETURN NONE";

/// `procedure:[project, name, version]`.
fn procedure_record(project: &ProjectKey, name: &str, version: u32) -> RecordId {
    let key: Array = vec![
        Value::String(project.as_str().to_owned()),
        Value::String(name.to_owned()),
        i64::from(version).into_value(),
    ]
    .into();
    RecordId::new("procedure", key)
}

/// The latest version of each name among the definitions `stmt` lists.
async fn latest(tx: &Tx, stmt: Stmt) -> Result<BTreeMap<String, u32>, Fail> {
    let mut res = tx.run(stmt).await?;
    let keys: Vec<Json> = res.take(0)?;
    let mut latest = BTreeMap::new();
    for key in keys {
        let (_, name, version): (String, String, u32) =
            serde_json::from_value(key).map_err(BadRecord::Fields)?;
        let newest = latest.entry(name).or_insert(version);
        *newest = version.max(*newest);
    }
    Ok(latest)
}

async fn latest_of(tx: &Tx, project: &ProjectKey, name: &str) -> Result<Option<u32>, Fail> {
    let keys = Stmt::new(KEYS_OF_NAME)
        .bind(PROJECT_KEY, project.as_str().to_owned())
        .bind(NAME, name.to_owned());
    Ok(latest(tx, keys).await?.remove(name))
}

/// One version of a definition; [`Missing::Procedure`] if it doesn't exist.
pub(crate) async fn version(
    tx: &Tx,
    project: &ProjectKey,
    name: &str,
    version: u32,
) -> Result<ProcedureVersion, Fail> {
    #[derive(Deserialize)]
    struct Row {
        version: u32,
        definition: ProcedureDef,
        defined_by: AgentId,
        defined_at: Timestamp,
    }
    let record = procedure_record(project, name, version);
    let mut res = tx.run(Stmt::new(ONE).bind(PROCEDURE, record)).await?;
    let row: Option<Json> = res.take(0)?;
    let row = row.ok_or_else(|| missing(project, name, NonZeroU32::new(version)))?;
    let row: Row = serde_json::from_value(row).map_err(BadRecord::Fields)?;
    Ok(ProcedureVersion {
        project: project.clone(),
        version: row.version,
        definition: row.definition,
        defined_by: row.defined_by,
        defined_at: row.defined_at,
    })
}

/// The version of `name` asked for, or its latest.
pub(crate) async fn definition(
    tx: &Tx,
    project: &ProjectKey,
    name: &str,
    asked: Option<NonZeroU32>,
) -> Result<ProcedureVersion, Fail> {
    let number = match asked {
        Some(asked) => asked.get(),
        None => latest_of(tx, project, name)
            .await?
            .ok_or_else(|| missing(project, name, None))?,
    };
    version(tx, project, name, number).await
}

fn missing(project: &ProjectKey, name: &str, version: Option<NonZeroU32>) -> Fail {
    Fail::Store(StoreError::NotFound(Missing::Procedure {
        project: project.clone(),
        name: name.to_owned(),
        version,
    }))
}

/// The key of every definition, or of one project's, in order: by project, name and version.
pub(crate) async fn keys(tx: &Tx, project: Option<&ProjectKey>) -> Result<Vec<ProcedureKey>, Fail> {
    let stmt = match project {
        Some(project) => Stmt::new(KEYS).bind(PROJECT_KEY, project.as_str().to_owned()),
        // Below every project's key, since none is empty.
        None => Stmt::new(KEYS_FROM).bind(PROJECT_KEY, String::new()),
    };
    read_keys(tx, stmt).await
}

async fn read_keys(tx: &Tx, stmt: Stmt) -> Result<Vec<ProcedureKey>, Fail> {
    let keys: Vec<Json> = tx.run(stmt).await?.take(0)?;
    let mut keys = keys
        .into_iter()
        .map(|key| serde_json::from_value(key).map_err(|e| BadRecord::Fields(e).into()))
        .collect::<Result<Vec<ProcedureKey>, Fail>>()?;
    keys.sort();
    Ok(keys)
}

/// Those of `wanted` that exist, whole. Each is a reply of its own, as in [`list_procedures`].
pub(crate) async fn existing(
    tx: &Tx,
    wanted: &BTreeSet<ProcedureKey>,
) -> Result<BTreeMap<ProcedureKey, ProcedureDef>, Fail> {
    let ids: Vec<RecordId> = wanted
        .iter()
        .map(|(project, name, version)| procedure_record(project, name, *version))
        .collect();
    let mut found = BTreeMap::new();
    for ids in ids.chunks(1000) {
        for key in read_keys(tx, Stmt::new(KEYS_AMONG).bind(IDS, ids.to_vec())).await? {
            let held = version(tx, &key.0, &key.1, key.2).await?;
            found.insert(key, held.definition);
        }
    }
    Ok(found)
}

/// Creates each of `versions` as it is: an import's. One that exists fails the transaction.
pub(crate) async fn create_all(tx: &Tx, versions: &[&ProcedureVersion]) -> Result<(), Fail> {
    for page in versions.chunks(256) {
        let mut rows = Vec::with_capacity(page.len());
        for procedure in page {
            let name = &procedure.definition.name;
            let contents =
                serde_json::to_value(&procedure.definition).map_err(BadRecord::Fields)?;
            let mut row = Object::new();
            row.insert(
                "id",
                procedure_record(&procedure.project, name, procedure.version),
            );
            row.insert(
                "project",
                RecordId::new("project", procedure.project.as_str()),
            );
            row.insert("name", name.clone());
            row.insert("version", i64::from(procedure.version));
            row.insert("definition", contents);
            row.insert("defined_by", procedure.defined_by.to_string());
            row.insert("defined_at", to_datetime(procedure.defined_at)?);
            rows.push(row);
        }
        tx.run(Stmt::new(CREATE_ALL).bind(ROWS, rows)).await?;
    }
    Ok(())
}

/// [`crate::Store::define_procedure`].
pub(crate) async fn define_procedure(
    store: &SurrealStore,
    ctx: &WriteContext,
    project: &ProjectKey,
    definition: &ProcedureDef,
    respond: Respond<'_, ProcedureVersion>,
) -> StoreResult<Written<ProcedureVersion>> {
    definition.validate().map_err(GateError::from)?;
    let contents = &serde_json::to_value(definition)
        .map_err(|e| StoreError::Unavailable(Box::new(BadRecord::Fields(e))))?;
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                known_project(&tx, project).await?;
                let version = latest_of(&tx, project, &definition.name)
                    .await?
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or(BadRecord::Key("procedure"))?;
                tx.run(
                    Stmt::new(CREATE)
                        .bind(
                            PROCEDURE,
                            procedure_record(project, &definition.name, version),
                        )
                        .bind(PROJECT, RecordId::new("project", project.as_str()))
                        .bind(NAME, definition.name.clone())
                        .bind(VERSION, i64::from(version))
                        .bind(DEFINITION, contents.clone())
                        .bind(DEFINED_BY, ctx.agent.to_string())
                        .bind(DEFINED_AT, to_datetime(ctx.now)?),
                )
                .await?;
                Ok(ProcedureVersion {
                    project: project.clone(),
                    version,
                    definition: definition.clone(),
                    defined_by: ctx.agent.clone(),
                    defined_at: ctx.now,
                })
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::list_procedures`]. Each definition is a reply of its own: one can be as large
/// as a request, and a project may have many.
pub(crate) async fn list_procedures(
    store: &SurrealStore,
    project: &ProjectKey,
) -> StoreResult<Vec<ProcedureVersion>> {
    store
        .read(|tx| async move {
            let result = async {
                known_project(&tx, project).await?;
                let keys = Stmt::new(KEYS).bind(PROJECT_KEY, project.as_str().to_owned());
                let mut procedures = Vec::new();
                for (name, number) in latest(&tx, keys).await? {
                    procedures.push(version(&tx, project, &name, number).await?);
                }
                Ok(procedures)
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::get_procedure`].
pub(crate) async fn get_procedure(
    store: &SurrealStore,
    project: &ProjectKey,
    name: &str,
    asked: Option<NonZeroU32>,
) -> StoreResult<ProcedureVersion> {
    store
        .read(|tx| async move {
            let result = async {
                known_project(&tx, project).await?;
                definition(&tx, project, name, asked).await
            }
            .await;
            (tx, result)
        })
        .await
}

// ---------------------------------------------------------------------------------------------
// What the reads of a task select of its run
// ---------------------------------------------------------------------------------------------

/// The facts about a task's run and the round it serves, beside the task's row and in the same
/// statement's snapshot: the pinned steps of its own live run (`run_steps`), and the run it
/// serves (`parent_run`) with that run's steps (`parent_steps`).
///
/// Only the fields the rules read are selected. A step's spawned-task body is up to 64 KiB and
/// a run's report as large as a close's, and a page reads these for every candidate, so whole
/// they made a reply past the SDK's limit (GitHub #459). `commit.rs` decodes them. A run whose
/// definition is missing reads as having no steps, which fails its own decode and not the page.
///
/// No `IF` block, which would have 4.0.1 compile the statement on every call (muster-871): the
/// condition is on the definition's record id, so a run that isn't live reads `false.definition`,
/// `NONE`. `AND` doesn't read its second operand when its first is false. Not
/// `(condition AND steps) || NONE`, which reads an empty step list as `NONE`.
macro_rules! procedure_fields {
    () => {
        "serves.task.procedure.{ name, version, step, since, round, awaits, ended, authors } \
           AS parent_run, \
         ((procedure != NONE AND procedure.ended = NONE) \
           AND type::record('procedure', [record::id(project), procedure.name, procedure.version])) \
           .definition.step.{ name, kind, exclude: task.exclude } AS run_steps, \
         ((serves.task.procedure != NONE AND serves.task.procedure.ended = NONE) \
           AND type::record('procedure', [record::id(serves.task.project), serves.task.procedure.name, serves.task.procedure.version])) \
           .definition.step.{ name, kind, exclude: task.exclude } AS parent_steps, "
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
