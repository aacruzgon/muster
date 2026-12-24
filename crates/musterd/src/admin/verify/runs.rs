//! Each task's procedure run, decoded as the store decodes it.
//!
//! `task.procedure` is a `FLEXIBLE` object, so the field checks see only that it is one. The
//! store reads it as a [`Run`] and, for a live run, decodes the pinned definition's steps and
//! looks the run's up among them.
//! `ready` and a claim of the next ready task log a task that fails either and pass over it, so
//! this is where one is reported. The definition of an ended run has to exist too: a definition
//! is never deleted, so one that is gone was lost. Whether a run agrees with its events is
//! [`super::standing`]'s.

use muster_core::{Run, SpawnExclusion, StepKind};
use serde::Deserialize;
use serde_json::Value;

use super::{Failing, Finding, SAMPLE, VerifyError, first};
use crate::admin::sql::{MAX_ANSWER, Sql};

/// The tables the check reads. It is skipped when one is missing, which is a finding itself.
pub(super) const TABLES: [&str; 2] = ["task", "procedure"];

/// The largest run a valid definition allows, in bytes of JSON without its report
/// (docs/procedures.md, "The run").
pub(crate) const LARGEST_RUN: usize = 500_000;

/// How many runs one query reads, 16: as many of the largest as fit in half of [`MAX_ANSWER`].
/// The other half is room for what is read beside each run, its id and its definition's steps,
/// which is a few KB.
pub(crate) const PAGE: usize = MAX_ANSWER / 2 / LARGEST_RUN;

/// The tasks with a run. A `procedure` that isn't an object is the field check's.
const WITH_RUN: &str = "SELECT VALUE id FROM task WHERE type::is_object(procedure) ORDER BY id";

/// The finding for the tasks whose run the store can't read, if there are any.
pub(super) async fn check(sql: &Sql) -> Result<Option<Finding>, VerifyError> {
    let ids = first(sql, WITH_RUN).await?;
    let ids: Vec<&str> = ids
        .as_array()
        .ok_or(VerifyError::Answer)?
        .iter()
        .map(|id| id.as_str().ok_or(VerifyError::Answer))
        .collect::<Result<_, _>>()?;
    let mut failing = Failing {
        count: 0,
        sample: Vec::new(),
    };
    for page in ids.chunks(PAGE) {
        // A report can be as large as a request, so only how it reads as JSON is asked, which is
        // how the store decodes it: as text or as nothing.
        // `record::id` fails the query on a project that isn't a record, which a damaged import
        // can leave: that run's definition is missing. When the steps are read and which of
        // their fields are the store's (`muster-store`'s `procedure_fields!`): an `ended` that
        // is `NULL` reads as a live run, and the store selects no steps for it.
        let query = format!(
            "SELECT id, procedure, procedure.report = NONE OR \
             string::slice(encoding::json::encode(procedure.report), 0, 1) IN ['\"', 'n'] \
             AS report_fits, IF type::is_record(project) {{ record::exists(type::record('procedure', \
             [record::id(project), procedure.name, procedure.version])) }} ELSE {{ false }} \
             AS defined, IF type::is_record(project) AND procedure.ended = NONE {{ type::record('procedure', \
             [record::id(project), procedure.name, procedure.version]).definition.step\
             .{{ name, kind, exclude: task.exclude }} }} AS steps OMIT procedure.report FROM {};",
            page.join(", ")
        );
        let rows = first(sql, &query).await?;
        for row in rows.as_array().ok_or(VerifyError::Answer)? {
            if !reads(row) {
                failing.count += 1;
                if failing.sample.len() < SAMPLE {
                    let id = row.get("id").and_then(Value::as_str);
                    failing
                        .sample
                        .push(id.ok_or(VerifyError::Answer)?.to_owned());
                }
            }
        }
    }
    Ok((failing.count > 0).then_some(Finding::Run { failing }))
}

/// What the store decodes of each step of a live run's definition (`muster-store`'s
/// `PinnedStep`): one step that doesn't decode fails the read, whichever step the run is at.
#[derive(Deserialize)]
struct Step {
    name: String,
    #[serde(rename = "kind")]
    _kind: StepKind,
    #[serde(rename = "exclude")]
    _exclude: Option<SpawnExclusion>,
}

/// Whether the store reads the row's run: it decodes, its definition exists, and the steps of
/// a live one's decode, its own among them.
fn reads(row: &Value) -> bool {
    let run = row.get("procedure").cloned().unwrap_or_default();
    let Ok(run) = serde_json::from_value::<Run>(run) else {
        return false;
    };
    let has_step = || {
        let steps = row.get("steps").cloned().unwrap_or_default();
        serde_json::from_value::<Vec<Step>>(steps)
            .is_ok_and(|steps| steps.iter().any(|step| step.name == run.step))
    };
    let holds = |key: &str| row.get(key) == Some(&Value::Bool(true));
    holds("report_fits") && holds("defined") && (run.ended.is_some() || has_step())
}
