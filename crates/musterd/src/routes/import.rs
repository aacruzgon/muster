//! `POST /v1/import`: read a bounded file before opening the transaction. A Muster export is
//! taken as it is; a Beads file and a Markdown plan are each converted here to one new
//! project, so that every client gets the same tasks, a refusal names the line of the file
//! the user has, and one transaction and one set of limits serve all three.

mod beads;
mod draft;
mod entries;
mod gate;
mod markdown;

use std::collections::BTreeSet;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use muster_api::{
    DecisionView, ExportLine, Growing, ImportFormat, ImportReport, LinkView, MAX_IMPORT_BYTES,
    MAX_PLAN_BYTES, ProcedureBody, ProcedureView, RunView, ServesView, TaskView,
};
use muster_core::{
    Blocked, ClaimEpoch, Decision, Link, LinkKind, Note, Project, ProjectKey, Run, Serves, Status,
    StepEvidence, Task, TaskRecord,
};
use muster_store::{ImportFile, Imported, ProcedureVersion, Store, WriteContext};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::timeout;

use self::draft::{Converted, Draft};
use self::entries::Entries;
#[cfg(test)]
pub(super) use self::entries::{MAX_ENTRIES, MAX_LINE_ENTRIES};
pub(crate) use self::gate::ImportGate;
use self::gate::{ARRIVAL, busy};
use super::support::{Head, MAX_BODY, Query, Seen, Unread, bad_input, reply, stored};
use crate::AppState;
use crate::error::{ApiError, ApiResult};

const MAX_TASKS: usize = 10_000;
/// Each is written on its own, and a file that creates 130,000 of them outlasts the store's
/// deadline, holding its room meanwhile. N4 has 50 (docs/requirements.md).
pub(super) const MAX_PROJECTS: usize = 1_000;
/// One task or note writes one history entry, a link two, and a task's run and its decisions
/// one each. A link that puts a task already in the database under one of the file's writes three,
/// so any that puts a task of a project that isn't in the file under one counts as that: only the
/// transaction knows whether the task is there. A file writes no more than it counts. Background
/// readers use the compact feed, so a large import's quiet history is read only by an explicit
/// stream.
const MAX_EVENTS: usize = 60_000;
/// The most bytes of a `procedure` line: a definition as large as `define` takes ([`MAX_BODY`]),
/// and room for what its export adds. That is the fields around it (its project, name, version,
/// author and time, under 400 bytes) and the defaults its author may have left out (under 60 a
/// step, of at most 16). `verify` and every read of a definition can answer a line of this size
/// whole.
pub(super) const MAX_PROCEDURE_LINE: usize = MAX_BODY + (4 << 10);

pub(super) async fn import<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    mut query: Query,
    request: Request,
) -> ApiResult<Response> {
    let format = query.one::<ImportFormat>("from")?.unwrap_or_default();
    let project = query.one::<ProjectKey>("project")?;
    query.finish()?;
    let source = match (format, project) {
        (ImportFormat::Muster, None) => Source::Muster,
        (ImportFormat::Muster, Some(_)) => {
            return Err(bad_input(
                "a Muster export names its projects, so project is refused",
            ));
        }
        (_, None) => {
            return Err(bad_input(
                "the file names no project: give project, the key of the one to create",
            ));
        }
        (ImportFormat::Beads, Some(project)) => Source::Beads(project),
        (ImportFormat::Markdown, Some(project)) => Source::Markdown(project),
    };
    let limit = source.limit();
    let unread = Unread::new(request, &state)?;
    let gate = state.imports();
    // Held until the transaction ends, since the store may write the file more than once.
    let mut room = match gate.room().await {
        Ok(room) => room,
        Err(busy) => {
            // Without a turn it is answered unread, and its client may see only that the
            // connection closed.
            if let Ok(_turn) = gate.discard().await {
                let _ = timeout(ARRIVAL, unread.discard(limit)).await;
            }
            return Err(busy);
        }
    };
    let (head, bytes) = timeout(ARRIVAL, unread.read(limit))
        .await
        .map_err(|_| busy("the file took too long to arrive: try again"))??;
    room.fit(bytes.len());
    let (ctx, Converted { file, left_out }) = {
        let _turn = gate.turn().await?;
        let converted = source.convert(head, &bytes, state.now())?;
        // Gone before another file has its turn, and before the transaction.
        drop(bytes);
        converted
    };
    let tasks = u32::try_from(file.tasks.len()).map_err(|_| bad_input("too many tasks"))?;
    let notes = u32::try_from(file.notes.len()).map_err(|_| bad_input("too many notes"))?;
    let respond = stored(StatusCode::OK, move |result: &Imported| ImportReport {
        tasks,
        links: result.links,
        notes,
        procedures: result.procedures,
        skipped_links: result.skipped_links.iter().map(LinkView::from).collect(),
        skipped_ranks: result.skipped_ranks.clone(),
        left_out: left_out.clone(),
    });
    let written = state.store().import(&ctx, &file, &respond).await?;
    // The search index is built again, so it reads the import's new projects as one: on a
    // replay too, which can answer before the first request asked (docs/search-index.md).
    state.search().rebuild();
    Ok(reply(written, &respond))
}

/// What a file is, with the project that one which names none creates.
#[derive(Debug)]
enum Source {
    Muster,
    Beads(ProjectKey),
    Markdown(ProjectKey),
}

impl Source {
    /// The most bytes such a file may have.
    const fn limit(&self) -> usize {
        match self {
            Self::Muster | Self::Beads(_) => MAX_IMPORT_BYTES,
            Self::Markdown(_) => MAX_PLAN_BYTES,
        }
    }

    /// The file as tasks, and what the store needs of the request.
    fn convert(
        self,
        head: Head,
        bytes: &[u8],
        now: Timestamp,
    ) -> ApiResult<(WriteContext, Converted)> {
        // A file in another format is hashed as it was sent.
        let sent = || Value::String(hex::encode(Sha256::digest(bytes)));
        Ok(match self {
            Self::Muster => {
                let (file, typed) = decode(bytes)?;
                let left_out = Vec::new();
                (head.context(&typed, now), Converted { file, left_out })
            }
            Self::Beads(project) => {
                let ctx = head.context(&sent(), now);
                let lines = beads::read(bytes)?;
                let made = beads::convert(lines, &ctx.agent, Draft::new(project, now))?;
                (ctx, made)
            }
            Self::Markdown(project) => {
                let ctx = head.context(&sent(), now);
                let plan = markdown::read(bytes)?;
                (ctx, markdown::convert(plan, Draft::new(project, now))?)
            }
        })
    }
}

/// A refusal of the file, at the line that caused it.
fn refused(line: usize, why: impl core::fmt::Display) -> ApiError {
    bad_input(format!("line {line}: {why}"))
}

/// The history entries an import has written so far, of [`MAX_EVENTS`].
#[derive(Debug, Default)]
struct Room {
    events: usize,
}

impl Room {
    fn take(&mut self, line: usize, entries: usize) -> ApiResult<()> {
        self.events += entries;
        if self.events > MAX_EVENTS {
            return Err(refused(
                line,
                format!(
                    "an import writes at most {MAX_EVENTS} history entries, one for each task \
                     and note, one more for a task's run and for its decisions, and two for \
                     each link, or three if it puts a task of a project that isn't in the file \
                     under one of the file's"
                ),
            ));
        }
        Ok(())
    }
}

fn room_for_project(file: &ImportFile) -> Result<(), String> {
    if file.projects.len() >= MAX_PROJECTS {
        return Err(format!("an import takes at most {MAX_PROJECTS} projects"));
    }
    Ok(())
}

fn room_for_task(file: &ImportFile) -> Result<(), String> {
    if file.tasks.len() >= MAX_TASKS {
        return Err(format!("an import takes at most {MAX_TASKS} tasks"));
    }
    Ok(())
}

/// Hash the re-encoded typed lines incrementally. JSON strings escape newlines, so
/// framing by LF is unambiguous even for multiline bodies. No second JSON tree per file.
pub(crate) fn decode(bytes: &[u8]) -> ApiResult<(ImportFile, Value)> {
    let mut file = ImportFile::default();
    let mut hash = Sha256::new();
    let mut room = Room::default();
    let mut held = Entries::default();
    for (i, raw) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        let line = i + 1;
        let refused = |why| refused(line, why);
        // Before the line is parsed, which takes many times its size.
        held.count(raw).map_err(|e| refused(explain(&e)))?;
        let record: ExportLine = parse(raw).map_err(refused)?;
        hash.update(
            serde_json::to_vec(&record)
                .map_err(|_| ApiError::internal("couldn't encode import line"))?,
        );
        hash.update(b"\n");
        let entries = match record {
            ExportLine::Project(_) | ExportLine::Procedure(_) | ExportLine::Unknown(_) => 0,
            ExportLine::Task(ref task) => {
                1 + usize::from(task.procedure.is_some()) + usize::from(!task.decisions.is_empty())
            }
            ExportLine::Note(_) => 1,
            ExportLine::Link(_) => 2,
        };
        room.take(line, entries)?;
        if matches!(record, ExportLine::Procedure(_)) && raw.len() > MAX_PROCEDURE_LINE {
            return Err(refused(format!(
                "a procedure takes at most {MAX_PROCEDURE_LINE} bytes"
            )));
        }
        push(&mut file, line, raw, record).map_err(refused)?;
    }
    // Known only now, since a project's line may come after its links.
    let projects: BTreeSet<_> = file.projects.iter().map(|(_, p)| &p.key).collect();
    for (line, link) in &file.links {
        if link.kind() == LinkKind::ParentOf && !projects.contains(&link.to().project) {
            room.take(*line, 1)?;
        }
    }
    Ok((file, Value::String(hex::encode(hash.finalize()))))
}

fn parse<T: DeserializeOwned>(raw: &[u8]) -> Result<T, String> {
    serde_json::from_slice(raw).map_err(|e| explain(&e))
}

/// Why a line can't be read, and at which column.
fn explain(e: &serde_json::Error) -> String {
    // Serde counts lines within the one line it was given.
    let why = e.to_string();
    let why = why.rsplit_once(" at line ").map_or(&*why, |(why, _)| why);
    // It may quote a value of the file, whatever that holds.
    format!("{} (column {})", draft::shown(why, 300), e.column())
}

fn push(file: &mut ImportFile, line: usize, raw: &[u8], record: ExportLine) -> Result<(), String> {
    match record {
        ExportLine::Unknown(fields) => return Err(format!("unknown record {}", fields["record"])),
        ExportLine::Procedure(p) => file.procedures.push((line, procedure(*p, raw)?)),
        ExportLine::Project(p) => {
            room_for_project(file)?;
            file.projects.push((
                line,
                Project {
                    key: p.key,
                    name: p.name,
                    repos: p.repos.into_iter().map(Into::into).collect(),
                    next_number: p.next_number,
                    roadmap: p.roadmap,
                    created_at: p.created_at,
                },
            ));
        }
        ExportLine::Task(t) => {
            room_for_task(file)?;
            file.tasks.push((line, task(*t)?));
        }
        // What a reader was shown in place of the text, which an export has whole.
        ExportLine::Note(n) if n.withheld && false => {
            return Err("the note's text is withheld, so this is no export's line".to_owned());
        }
        ExportLine::Note(n) => file.notes.push((
            line,
            Note {
                task: n.task,
                author: n.author,
                kind: known(n.kind)?,
                body: n.body,
                created_at: n.created_at,
                source: n.source,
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

/// A `procedure` line's definition, read as `define` reads one: a view passes over a field it
/// doesn't know, and `ProcedureBody` refuses it.
#[derive(Deserialize)]
struct Defined {
    definition: ProcedureBody,
}

/// A definition, whose record is named as its contents are. A field or a value this build
/// doesn't know (a step's kind, who may report it) may be a gate it can't enforce, so it is
/// refused and never dropped.
fn procedure(p: ProcedureView, raw: &[u8]) -> Result<ProcedureVersion, String> {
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
        definition: parse::<Defined>(raw)?.definition.into(),
        defined_by: p.defined_by,
        defined_at: p.defined_at,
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
        rank: t.rank,
        rev: t.rev,
        created_by: t.created_by,
        created_at: t.created_at,
        updated_at: t.updated_at,
    })
    .map_err(|e| e.to_string())
}
