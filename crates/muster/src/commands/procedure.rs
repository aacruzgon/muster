//! `muster procedure define|list|show|start|detach|gate` (docs/procedures.md).
//!
//! - **define** reads a TOML definition into the API's `ProcedureBody` and sends it to the
//!   project (`--project`, the repo's mapping or `MUSTER_PROJECT`). A `task` step's `body`
//!   names a file, read relative to the current directory and sent inline, at most 64 KiB: a
//!   definition stores the text, not the path, so a run never depends on the file again.
//!   `musterd` checks the definition and refuses one that doesn't hold (exit 1).
//! - **list** gives the project's procedures, the latest version of each; `--runs` gives
//!   the live runs instead, the project's or every project's when none is found, and
//!   `--step` only those at one step.
//! - **show** gives a procedure's latest version, or `--version`'s, such as a run pins.
//! - **start** starts a run of the latest version on a task, its evidence typed by that
//!   version ([`evidence`]).
//! - **detach** ends a live run as `detached`, leaving the task as it is.
//! - **gate** asks whether the caller could pass a step now. It writes nothing, exits 0 when it
//!   could, and exit 1 with the reason when it couldn't, as any refused gate.

use core::num::NonZeroU32;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use muster_api::{
    DetachProcedureBody, GateView, ProcedureBody, ProcedureList, ProcedureView, RunList,
    StartProcedureBody, TaskView,
};
use muster_core::ExitCode;

use super::Context;
use super::shared::evidence::{self, segment};
use super::shared::{self, Host, format};
use crate::cli::{
    ProcedureCommand, ProcedureDefineArgs, ProcedureGateArgs, ProcedureListArgs, ProcedureShowArgs,
    ProcedureStartArgs,
};
use crate::error::CliError;

/// The largest body file a `task` step may name (docs/procedures.md, "Definitions").
pub const MAX_BODY_FILE: u64 = 64 * 1024;

/// What `define` and `gate` refuse themselves.
#[derive(Debug, thiserror::Error)]
enum ProcedureFailure {
    #[error("can't read {}", .0.display())]
    Read(PathBuf, #[source] std::io::Error),
    #[error("{} isn't a procedure definition", .0.display())]
    Toml(PathBuf, #[source] toml::de::Error),
    #[error("step `{step}`'s body file {} is over 64 KiB", path.display())]
    BodyTooLarge { step: String, path: PathBuf },
    #[error("{} isn't UTF-8 text", .0.display())]
    NotText(PathBuf),
    #[error("{id} can't pass `{step}` now: {reason}")]
    Gate {
        id: String,
        step: String,
        reason: String,
    },
}

fn failure(e: ProcedureFailure) -> CliError {
    CliError::command(ExitCode::BadInput, e)
}

/// Runs the command.
///
/// # Errors
/// Exit 1 for a definition that can't be read or is refused, and for a gate that doesn't
/// hold; what the request fails with.
pub fn run(ctx: &Context, command: &ProcedureCommand) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, command, host))
}

pub(super) fn execute(
    ctx: &Context,
    command: &ProcedureCommand,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    match command {
        ProcedureCommand::Define(a) => define(ctx, a, host),
        ProcedureCommand::List(a) => list(ctx, a, host),
        ProcedureCommand::Show(a) => show(ctx, a, host),
        ProcedureCommand::Start(a) => start(ctx, a, host),
        ProcedureCommand::Detach(a) => {
            let body = DetachProcedureBody {
                reason: host.text(Some(&a.reason))?.unwrap_or_default(),
            };
            let task: TaskView =
                shared::post(ctx, &shared::task_path(&a.id, "/procedure/detach"), &body)?;
            host.emit(ctx.output, &task, |out| {
                format::stepped(out, "detached the run of", &task)
            })
        }
        ProcedureCommand::Gate(a) => gate(ctx, a, host),
    }
}

fn define(ctx: &Context, args: &ProcedureDefineArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let body = read_definition(host.dir, &args.file)?;
    let project = shared::project(ctx, host)?;
    let view: ProcedureView = shared::post(ctx, &format!("/projects/{project}/procedures"), &body)?;
    host.emit(ctx.output, &view, |out| {
        format::procedure(out, "defined", &view)
    })
}

fn list(ctx: &Context, args: &ProcedureListArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    if args.runs {
        let mut query = Vec::new();
        if let Some(project) = shared::optional_project(ctx, host)? {
            query.push(("project", project.to_string()));
        }
        if let Some(step) = &args.step {
            query.push(("step", step.clone()));
        }
        let runs: RunList = shared::get(ctx, "/runs", &query)?;
        return host.emit(ctx.output, &runs, |out| format::runs(out, &runs.runs));
    }
    let project = shared::project(ctx, host)?;
    let list: ProcedureList = shared::get(ctx, &format!("/projects/{project}/procedures"), &[])?;
    host.emit(ctx.output, &list, |out| {
        list.procedures
            .iter()
            .try_for_each(|p| format::procedure_line(out, p))
    })
}

fn show(ctx: &Context, args: &ProcedureShowArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let project = shared::project(ctx, host)?;
    let version = args.version.map(NonZeroU32::get);
    let view = evidence::definition(ctx, &project, &args.name, version)?;
    host.emit(ctx.output, &view, |out| format::procedure(out, "", &view))
}

fn start(ctx: &Context, args: &ProcedureStartArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let definition = evidence::definition(ctx, &args.id.project, &args.name, None)?;
    let body = StartProcedureBody {
        name: args.name.clone(),
        evidence: evidence::typed(&evidence::start_rules(&definition), &args.evidence)?,
    };
    let task: TaskView = shared::post(ctx, &shared::task_path(&args.id, "/procedure"), &body)?;
    host.emit(ctx.output, &task, |out| {
        format::stepped(out, "started a run on", &task)
    })
}

fn gate(ctx: &Context, args: &ProcedureGateArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let path = shared::task_path(
        &args.id,
        &format!("/procedure/gate/{}", segment(&args.step)),
    );
    let gate: GateView = shared::get(ctx, &path, &[])?;
    if !gate.allowed {
        return Err(failure(ProcedureFailure::Gate {
            id: args.id.to_string(),
            step: args.step.clone(),
            reason: gate
                .reason
                .unwrap_or_else(|| "the server gave no reason".to_owned()),
        }));
    }
    host.emit(ctx.output, &gate, |out| {
        writeln!(out, "{} may pass {}", args.id, args.step)
    })
}

/// The definition in `file`, with each `task` step's body file read in.
///
/// # Errors
/// Exit 1 for a file that can't be read, isn't TOML of a definition, or names a body file
/// that can't be read, is over [`MAX_BODY_FILE`] or isn't UTF-8.
pub fn read_definition(dir: &Path, file: &Path) -> Result<ProcedureBody, CliError> {
    let path = dir.join(file);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| failure(ProcedureFailure::Read(path.clone(), e)))?;
    let mut body: ProcedureBody =
        toml::from_str(&text).map_err(|e| failure(ProcedureFailure::Toml(path.clone(), e)))?;
    for step in &mut body.step {
        if let Some(task) = &mut step.task {
            task.body = body_file(&dir.join(&task.body), &step.name)?;
        }
    }
    Ok(body)
}

/// A body file's text, of at most [`MAX_BODY_FILE`] bytes.
fn body_file(path: &Path, step: &str) -> Result<String, CliError> {
    let read = |e| failure(ProcedureFailure::Read(path.to_owned(), e));
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_BODY_FILE + 1).read_to_end(&mut bytes))
        .map_err(read)?;
    if bytes.len() as u64 > MAX_BODY_FILE {
        return Err(failure(ProcedureFailure::BodyTooLarge {
            step: step.to_owned(),
            path: path.to_owned(),
        }));
    }
    String::from_utf8(bytes).map_err(|_| failure(ProcedureFailure::NotText(path.to_owned())))
}

#[cfg(test)]
mod tests {
    use muster_core::{EvidenceKind, SpawnExclusion, StepBy, StepKind};

    use super::*;

    const PR: &str = r#"
name = "pr"
description = "A code task from claim to merge"
head = "head"
on_new_head = "ci"

[start]
evidence = { issue = "int" }

[[step]]
name = "build"
kind = "work"
evidence = { pr = "int", head = "sha", branch = "text" }
next = "audit"

[[step]]
name = "audit"
kind = "task"
task = { title = "Audit PR #{pr}: {title}", labels = ["audit"], body = "procedures/pr-audit.md", exclude = "authors" }
evidence = { head = "sha" }
next = "merge"
on_fail = "build"

[[step]]
name = "merge"
kind = "record"
by = "not_author"
evidence = { merge = "sha" }
breach = true
"#;

    fn dir_with(definition: &str, body: Option<&[u8]>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pr.toml"), definition).unwrap();
        if let Some(body) = body {
            std::fs::create_dir(dir.path().join("procedures")).unwrap();
            std::fs::write(dir.path().join("procedures/pr-audit.md"), body).unwrap();
        }
        dir
    }

    #[test]
    fn a_toml_definition_becomes_the_body_with_its_task_body_read_in() {
        let dir = dir_with(PR, Some(b"Audit {head}.\n"));
        let body = read_definition(dir.path(), Path::new("pr.toml")).unwrap();
        assert_eq!(body.name, "pr");
        assert_eq!(body.head.as_deref(), Some("head"));
        assert_eq!(body.start.unwrap().evidence["issue"], EvidenceKind::Int);
        let kinds: Vec<StepKind> = body.step.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, [StepKind::Work, StepKind::Task, StepKind::Record]);
        let task = body.step[1].task.as_ref().unwrap();
        // The text, never the path.
        assert_eq!(task.body, "Audit {head}.\n");
        assert_eq!(task.exclude, Some(SpawnExclusion::Authors));
        assert_eq!(body.step[2].by, Some(StepBy::NotAuthor));
        assert!(body.step[2].breach);
    }

    #[test]
    fn a_body_file_is_read_relative_to_the_current_directory() {
        // Not the definition's own: `procedures/pr.toml` names `procedures/pr-audit.md`.
        let dir = dir_with(PR, Some(b"x"));
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::rename(dir.path().join("pr.toml"), dir.path().join("sub/pr.toml")).unwrap();
        let body = read_definition(dir.path(), Path::new("sub/pr.toml")).unwrap();
        assert_eq!(body.step[1].task.as_ref().unwrap().body, "x");
        let e = read_definition(&dir.path().join("sub"), Path::new("pr.toml")).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        assert!(
            e.problem().detail().contains("pr-audit.md"),
            "{:?}",
            e.problem()
        );
    }

    #[test]
    fn a_body_file_of_64_kib_is_taken_and_one_byte_more_refused() {
        let at = vec![b'a'; 64 * 1024];
        let dir = dir_with(PR, Some(&at));
        let body = read_definition(dir.path(), Path::new("pr.toml")).unwrap();
        assert_eq!(body.step[1].task.as_ref().unwrap().body.len(), 64 * 1024);
        let over = vec![b'a'; 64 * 1024 + 1];
        let dir = dir_with(PR, Some(&over));
        let e = read_definition(dir.path(), Path::new("pr.toml")).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        assert!(e.problem().detail().contains("64 KiB"), "{:?}", e.problem());
    }

    #[test]
    fn what_isnt_a_definition_is_bad_input() {
        for (definition, says) in [
            ("name = ", "isn't a procedure definition"),
            // A field the API doesn't take: refused, not dropped.
            (
                "name = \"pr\"\nfrobs = 1\n[[step]]\nname = \"b\"\nkind = \"work\"\n",
                "frobs",
            ),
            (
                "name = \"pr\"\n[[step]]\nname = \"b\"\nkind = \"loop\"\n",
                "loop",
            ),
        ] {
            let dir = dir_with(definition, None);
            let e = read_definition(dir.path(), Path::new("pr.toml")).unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::BadInput, "{definition}");
            assert!(
                e.problem().detail().contains(says),
                "{definition}: {:?}",
                e.problem()
            );
        }
        let dir = dir_with(PR, Some(&[0xff, 0xfe]));
        let e = read_definition(dir.path(), Path::new("pr.toml")).unwrap_err();
        assert!(e.problem().detail().contains("UTF-8"), "{:?}", e.problem());
        let e = read_definition(dir.path(), Path::new("missing.toml")).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::BadInput);
    }
}
