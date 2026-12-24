//! `POST /v1/import`: read a bounded JSONL file before opening the transaction.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{
    DecisionView, DefinitionView, ExportLine, Growing, ImportFormat, ImportReport, LinkView,
    MAX_IMPORT_BYTES, ProcedureView, RunView, ServesView, SpawnView, StepView, TaskView,
};
use muster_core::{
    Blocked, ClaimEpoch, Decision, EvidenceKind, EvidenceRules, Link, Note, ProcedureDef, Project,
    Run, Serves, SpawnDefinition, StartDefinition, Status, StepDefinition, StepEvidence, Task,
    TaskRecord,
};
use muster_store::{ImportFile, Imported, ProcedureVersion, Store};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::support::{MAX_BODY, Query, Seen, Write, bad_input, extract_write, reply, stored};
use crate::AppState;
use crate::error::{ApiError, ApiResult};

const MAX_TASKS: usize = 10_000;
/// One task or note writes one history entry, a link two, and a task's run and its decisions
/// one each. Background readers use the
/// compact feed, so a large import's quiet history is read only by an explicit stream.
const MAX_EVENTS: usize = 60_000;

pub(super) async fn import<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    mut query: Query,
    request: Request,
) -> ApiResult<Response> {
    let format = query.one::<ImportFormat>("from")?.unwrap_or_default();
    query.finish()?;
    if format != ImportFormat::Muster {
        return Err(bad_input("Beads import isn't built yet"));
    }
    let Write { ctx, body: file } =
        extract_write(request, &state, MAX_IMPORT_BYTES, decode).await?;
    let tasks = u32::try_from(file.tasks.len()).map_err(|_| bad_input("too many tasks"))?;
    let notes = u32::try_from(file.notes.len()).map_err(|_| bad_input("too many notes"))?;
    let respond = stored(StatusCode::OK, move |result: &Imported| ImportReport {
        tasks,
        links: result.links,
        notes,
        skipped_links: result.skipped_links.iter().map(LinkView::from).collect(),
    });
    let written = state.store().import(&ctx, &file, &respond).await?;
    // The search index is built again, so it reads the import's new projects as one: on a
    // replay too, which can answer before the first request asked (docs/search-index.md).
    state.search().rebuild();
    Ok(reply(written, &respond))
}

/// Hash the re-encoded typed lines incrementally. JSON strings escape newlines, so
/// framing by LF is unambiguous even for multiline bodies. No second JSON tree per file.
pub(crate) fn decode(bytes: &[u8]) -> ApiResult<(ImportFile, Value)> {
    let mut file = ImportFile::default();
    let mut hash = Sha256::new();
    let mut events = 0;
    for (i, raw) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        let line = i + 1;
        let record: ExportLine = serde_json::from_slice(raw).map_err(|e| {
            // Serde counts lines within the one line it was given.
            let why = e.to_string();
            let why = why.rsplit_once(" at line ").map_or(&*why, |(why, _)| why);
            bad_input(format!("line {line}: {why} (column {})", e.column()))
        })?;
        hash.update(
            serde_json::to_vec(&record)
                .map_err(|_| ApiError::internal("couldn't encode import line"))?,
        );
        hash.update(b"\n");
        events += match record {
            ExportLine::Project(_) | ExportLine::Procedure(_) | ExportLine::Unknown(_) => 0,
            ExportLine::Task(ref task) => {
                1 + usize::from(task.procedure.is_some()) + usize::from(!task.decisions.is_empty())
            }
            ExportLine::Note(_) => 1,
            ExportLine::Link(_) => 2,
        };
        if events > MAX_EVENTS {
            return Err(bad_input(format!(
                "line {line}: an import writes at most {MAX_EVENTS} history entries, one for \
                 each task and note, one more for a task's run and for its decisions, and two \
                 for each link"
            )));
        }
        // What `define` takes, and what `verify` and every read of one can answer whole.
        if matches!(record, ExportLine::Procedure(_)) && raw.len() > MAX_BODY {
            return Err(bad_input(format!(
                "line {line}: a procedure takes at most {MAX_BODY} bytes"
            )));
        }
        push(&mut file, line, record).map_err(|why| bad_input(format!("line {line}: {why}")))?;
    }
    Ok((file, Value::String(hex::encode(hash.finalize()))))
}

fn push(file: &mut ImportFile, line: usize, record: ExportLine) -> Result<(), String> {
    match record {
        ExportLine::Unknown(fields) => return Err(format!("unknown record {}", fields["record"])),
        ExportLine::Procedure(p) => file.procedures.push((line, procedure(*p)?)),
        ExportLine::Project(p) => file.projects.push((
            line,
            Project {
                key: p.key,
                name: p.name,
                repos: p.repos.into_iter().map(Into::into).collect(),
                next_number: p.next_number,
                created_at: p.created_at,
            },
        )),
        ExportLine::Task(t) => {
            if file.tasks.len() >= MAX_TASKS {
                return Err(format!("an import takes at most {MAX_TASKS} tasks"));
            }
            file.tasks.push((line, task(*t)?));
        }
        ExportLine::Note(n) => file.notes.push((
            line,
            Note {
                task: n.task,
                author: n.author,
                kind: known(n.kind)?,
                body: n.body,
                created_at: n.created_at,
            },
        )),
        ExportLine::Link(l) => file.links.push((
            line,
            Link::new(known(l.kind)?, l.from, l.to).map_err(|e| e.to_string())?,
        )),
    }
    Ok(())
}

fn known<T>(value: Growing<T>) -> Result<T, String> {
    match value {
        Growing::Known(v) => Ok(v),
        Growing::Unknown(name) => Err(format!("unsupported value {name:?}")),
    }
}

/// A definition, whose record is named as its contents are. A value this build doesn't know
/// (a step's kind, who may report it) can't be enforced, so it is refused.
fn procedure(p: ProcedureView) -> Result<ProcedureVersion, String> {
    if p.name != p.definition.name {
        return Err(format!(
            "procedure {} holds the definition of {}",
            p.name, p.definition.name
        ));
    }
    if p.version == 0 {
        return Err(format!("procedure {}: versions count from 1", p.name));
    }
    Ok(ProcedureVersion {
        project: p.project,
        version: p.version,
        definition: definition(p.definition)?,
        defined_by: p.defined_by,
        defined_at: p.defined_at,
    })
}

fn definition(d: DefinitionView) -> Result<ProcedureDef, String> {
    Ok(ProcedureDef {
        name: d.name,
        description: d.description,
        head: d.head,
        on_new_head: d.on_new_head,
        start: StartDefinition {
            evidence: rules(d.start.map(|start| start.evidence).unwrap_or_default())?,
        },
        step: d.step.into_iter().map(step).collect::<Result<_, _>>()?,
    })
}

fn rules(
    rules: std::collections::BTreeMap<String, Growing<EvidenceKind>>,
) -> Result<EvidenceRules, String> {
    rules
        .into_iter()
        .map(|(name, kind)| Ok((name, known(kind)?)))
        .collect()
}

fn step(s: StepView) -> Result<StepDefinition, String> {
    let spawn = |t: SpawnView| {
        Ok::<_, String>(SpawnDefinition {
            title: t.title,
            labels: t.labels,
            body: t.body,
            exclude: t.exclude.map(known).transpose()?,
        })
    };
    Ok(StepDefinition {
        name: s.name,
        kind: known(s.kind)?,
        by: s.by.map(known).transpose()?,
        evidence: rules(s.evidence)?,
        next: s.next,
        on_fail: s.on_fail,
        task: s.task.map(spawn).transpose()?,
        breach: s.breach,
    })
}

fn run(r: RunView) -> Result<Run, String> {
    Ok(Run {
        name: r.name,
        version: r.version,
        step: r.step,
        since: r.since,
        round: r.round,
        rounds: r.rounds,
        head: r.head,
        heads: r.heads,
        start: r.start,
        evidence: r
            .evidence
            .into_iter()
            .map(|(step, e)| {
                let given = StepEvidence {
                    fields: e.fields,
                    by: e.by,
                    at: e.at,
                    round: e.round,
                };
                (step, given)
            })
            .collect(),
        report: r.report,
        authors: r.authors,
        awaits: r.awaits,
        breaches: r.breaches,
        ended: r.ended.map(known).transpose()?,
    })
}

fn serves(s: ServesView) -> Serves {
    Serves {
        task: s.task,
        step: s.step,
        round: s.round,
    }
}

fn decision(d: DecisionView) -> Decision {
    Decision {
        n: d.n,
        question: d.question,
        options: d.options,
        to: d.to,
        by: d.by,
        at: d.at,
        answer: d.answer,
        answered_by: d.answered_by,
        answered_at: d.answered_at,
    }
}

/// Check the tokenless claim fields before discarding them. `TaskRecord` then checks
/// the stored status, blocked reason, outcome and report together.
fn task(t: TaskView) -> Result<Task, String> {
    let mut status = known(t.status)?;
    if status.holds_claim() != t.claim.is_some()
        || t.claim
            .as_ref()
            .is_some_and(|c| c.epoch != t.claim_epoch || c.epoch == ClaimEpoch::NEVER)
        || t.last_claim.as_ref().is_some_and(|c| {
            c.epoch > t.claim_epoch || (t.claim.is_some() && c.epoch == t.claim_epoch)
        })
    {
        return Err(format!("inconsistent claim on {}", t.id));
    }
    if status == Status::InProgress {
        status = Status::Open;
    }
    let blocked = match t.blocked {
        Some(b) => Some(Blocked {
            reason: b.reason,
            on: known(b.on)?,
            since: b.since,
        }),
        None => None,
    };
    Task::try_from(TaskRecord {
        procedure: t.procedure.map(|r| run(r).map(Box::new)).transpose()?,
        serves: t.serves.map(serves),
        decisions: t.decisions.into_iter().map(decision).collect(),
        id: t.id,
        title: t.title,
        body: t.body,
        kind: known(t.kind)?,
        priority: t.priority,
        status,
        labels: t.labels,
        acceptance: t.acceptance,
        files: t.files,
        claim: None,
        last_claim: None,
        claim_epoch: t.claim_epoch,
        blocked,
        defer_until: t.defer_until,
        outcome: t.outcome.map(known).transpose()?,
        report: t.report,
        rev: t.rev,
        created_at: t.created_at,
        updated_at: t.updated_at,
    })
    .map_err(|e| e.to_string())
}
