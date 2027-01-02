//! `muster roadmap`: where a project is, and the changes to its plan (docs/living-roadmap.md).
//!
//! - With no subcommand it shows the plan, and writes nothing: the phases, and of the current one
//!   what is under way, ready or blocked (`text`). An id shows one phase, epic or task with
//!   all that is under it, `--closed` every phase in full, `--drift` where the plan and the work
//!   disagree, and `--markdown` the block that a file such as `docs/roadmap.md` holds
//!   (`markdown`).
//! - `--all`, or no project to show, lists every project's roadmap with who answers for it
//!   ([`mod@list`]).
//! - **init, place, replace, apply** each send one request, which `musterd` makes whole or not at
//!   all, and print what it did, or with `--dry-run` what it would do.
//!
//! The project is found as for every command. A command that names a task needs none: without
//! `--project` it is the project of the task or epic named.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use muster_api::{
    ProjectView, RoadmapBody, RoadmapChangeBody, RoadmapChanges, RoadmapView, ServerStatus,
};
use muster_core::{ExitCode, PlanReason, ProjectKey, ReasonError, TaskId, Title};

use super::shared::{self, CommandError, Host, repo, until};
use super::{Context, Output};
use crate::cli::{
    RoadmapApplyArgs, RoadmapArgs, RoadmapCommand, RoadmapInitArgs, RoadmapPlaceArgs,
    RoadmapReplaceArgs,
};
use crate::error::CliError;

pub mod list;
mod markdown;
mod text;

pub(super) use text::STANDING;
// What `muster-ui` says of a plan too.
pub use text::{about, drift_cure, drift_name, no_current, where_to};

/// What the command refuses itself.
#[derive(Debug, thiserror::Error)]
enum RoadmapFailure {
    #[error("the reason is refused")]
    Reason(#[source] ReasonError),
    #[error(
        "a change takes none of the arguments that show a plan: give {command} its own after it"
    )]
    ViewArguments { command: &'static str },
    #[error("--all shows every project's roadmap: leave out --project, or --all")]
    AllOfOne,
    #[error("can't read {}", .0.display())]
    Read(PathBuf, #[source] std::io::Error),
    #[error("{from} isn't a list of changes: {{\"reason\": \"...\", \"changes\": [...]}}")]
    Changes {
        from: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("{project} has no roadmap to write: start one with muster roadmap init")]
    NoRoadmap { project: ProjectKey },
    #[error("nothing was written to {}", path.display())]
    Markers {
        path: PathBuf,
        #[source]
        source: markdown::MarkerError,
    },
    #[error("can't write {}", .0.display())]
    Write(PathBuf, #[source] std::io::Error),
}

fn failure(e: RoadmapFailure) -> CliError {
    let code = match e {
        RoadmapFailure::Write(..) => ExitCode::Internal,
        _ => ExitCode::BadInput,
    };
    CliError::command(code, e)
}

/// Runs the command.
///
/// # Errors
/// Exit 1 for arguments, a file or a change that is refused; what the request fails with: exit 2
/// for a task that doesn't exist, exit 3 for a replaced task that somebody holds.
pub fn run(ctx: &Context, args: &RoadmapArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &RoadmapArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let Some(change) = &args.change else {
        return show(ctx, args, host);
    };
    // clap can't refuse these beside a subcommand without refusing the global flags there too.
    let dated = args.at.is_some() || args.since.is_some();
    if args.id.is_some() || args.all || args.closed || args.drift || args.markdown || dated {
        return Err(failure(RoadmapFailure::ViewArguments {
            command: match change {
                RoadmapCommand::Init(_) => "init",
                RoadmapCommand::Place(_) => "place",
                RoadmapCommand::Replace(_) => "replace",
                RoadmapCommand::Apply(_) => "apply",
            },
        }));
    }
    match change {
        RoadmapCommand::Init(a) => init(ctx, a, host),
        RoadmapCommand::Place(a) => place(ctx, a, host),
        RoadmapCommand::Replace(a) => replace(ctx, a, host),
        RoadmapCommand::Apply(a) => apply(ctx, a, host),
    }
}

/// `--project`, or the project of the task that the command names.
fn project_of(ctx: &Context, named: &TaskId) -> ProjectKey {
    ctx.project.clone().unwrap_or_else(|| named.project.clone())
}

// ---- showing the plan -------------------------------------------------------------------------

fn show(ctx: &Context, args: &RoadmapArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    if args.all && ctx.project.is_some() {
        return Err(failure(RoadmapFailure::AllOfOne));
    }
    let mut query = Vec::new();
    for (name, time) in [("at", &args.at), ("since", &args.since)] {
        if let Some(time) = time {
            query.push((name, until::parse(time)?.to_string()));
        }
    }
    let project = match &args.id {
        Some(id) => Some(project_of(ctx, id)),
        None if args.all => None,
        // These are of one project, so finding none is refused.
        None if args.closed || args.drift || args.markdown || !query.is_empty() => {
            Some(shared::project(ctx, host)?)
        }
        None => shared::optional_project(ctx, host)?,
    };
    let Some(project) = project else {
        return list::execute(ctx, host);
    };
    if args.markdown {
        return block(ctx, &project, args.into.as_deref(), host);
    }
    if let Some(id) = &args.id {
        query.push(("under", id.to_string()));
    }
    if args.closed {
        query.push(("closed", "true".to_owned()));
    }
    let view = read(ctx, &project, &query)?;
    let how = if args.since.is_some() {
        text::How::Since
    } else if args.drift {
        text::How::Drift
    } else if args.id.is_some() {
        text::How::Part
    } else if args.closed {
        text::How::Full
    } else {
        text::How::Brief
    };
    host.emit(ctx.output, &view, |out| text::plan(out, &view, how))
}

fn read(
    ctx: &Context,
    project: &ProjectKey,
    query: &[(&'static str, String)],
) -> Result<RoadmapView, CliError> {
    shared::get(ctx, &format!("/projects/{project}/roadmap"), query)
}

/// The plan as it is when there is one project and nobody asked for a part of it.
fn show_only(ctx: &Context, project: &ProjectView, host: &mut Host<'_>) -> Result<(), CliError> {
    let view = read(ctx, &project.key, &[])?;
    host.emit(ctx.output, &view, |out| {
        text::plan(out, &view, text::How::Brief)
    })
}

/// `musterd`'s clock: what "seen 2 min ago" and the date of a generated block are told by, so a
/// machine whose clock is off says the same as the others.
fn server_time(ctx: &Context) -> Result<Timestamp, CliError> {
    let status: ServerStatus = shared::get(ctx, "/status", &[])?;
    Ok(status.now)
}

/// `--markdown`, and `--into`.
fn block(
    ctx: &Context,
    project: &ProjectKey,
    into: Option<&Path>,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    if ctx.output == Output::Json {
        return Err(CommandError::MarkdownIsText.into());
    }
    let view = read(ctx, project, &[])?;
    if view.root.is_none() {
        return Err(failure(RoadmapFailure::NoRoadmap {
            project: project.clone(),
        }));
    }
    let block = markdown::block(&view, server_time(ctx)?);
    let Some(into) = into else {
        return host.emit(Output::Human, &(), |out| out.write_all(block.as_bytes()));
    };
    let path = host.dir.join(into);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| failure(RoadmapFailure::Read(path.clone(), e)))?;
    let text = markdown::splice(&text, &block).map_err(|source| {
        failure(RoadmapFailure::Markers {
            path: path.clone(),
            source,
        })
    })?;
    write_whole(&path, &text).map_err(|e| failure(RoadmapFailure::Write(path, e)))?;
    host.emit(Output::Human, &(), |out| {
        writeln!(out, "wrote {project}'s roadmap into {}", into.display())
    })
}

/// Writes `text` over the file `path` names, whole or not at all, since most of it is somebody's own
/// writing: to a file beside it, which then takes its place and its permissions. Where `path` is a
/// symbolic link, that is the link's target.
fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    let file = path.canonicalize()?;
    // Only `/` has no parent, and it is no file.
    let dir = file.parent().unwrap_or(&file);
    let mut next = tempfile::NamedTempFile::new_in(dir)?;
    next.write_all(text.as_bytes())?;
    next.as_file()
        .set_permissions(std::fs::metadata(&file)?.permissions())?;
    next.as_file().sync_all()?;
    next.persist(&file).map_err(|e| e.error)?;
    Ok(())
}

// ---- changing it ------------------------------------------------------------------------------

fn reason(given: &str) -> Result<PlanReason, CliError> {
    PlanReason::new(given).map_err(|e| failure(RoadmapFailure::Reason(e)))
}

fn init(ctx: &Context, args: &RoadmapInitArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let title = args.title.as_deref().map(Title::new).transpose();
    let body = RoadmapBody {
        reason: reason(&args.reason)?,
        dry_run: args.dry_run,
        changes: vec![RoadmapChangeBody::Root {
            title: title.map_err(CommandError::Title)?,
            epic: args.epic.clone(),
            adopt: args.adopt.clone().unwrap_or_default(),
            // `--adopt` alone.
            adopt_all: args.adopt.as_ref().is_some_and(Vec::is_empty),
        }],
    };
    let project = match &args.epic {
        Some(epic) => project_of(ctx, epic),
        None => shared::project(ctx, host)?,
    };
    send(ctx, &project, &body, host)?;
    // The kept list says which epic is each project's root.
    repo::forget(ctx, host);
    Ok(())
}

fn place(ctx: &Context, args: &RoadmapPlaceArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    // The plan that changes is the one the task goes to. A task taken out has only its own.
    let to = [&args.under, &args.before, &args.after];
    let named = to.into_iter().flatten().next().unwrap_or(&args.id);
    let body = RoadmapBody {
        reason: reason(&args.reason)?,
        dry_run: args.dry_run,
        changes: vec![RoadmapChangeBody::Place {
            task: args.id.clone(),
            under: args.under.clone(),
            before: args.before.clone(),
            after: args.after.clone(),
            out: args.out,
        }],
    };
    send(ctx, &project_of(ctx, named), &body, host)
}

fn replace(ctx: &Context, args: &RoadmapReplaceArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let body = RoadmapBody {
        reason: reason(&args.reason)?,
        dry_run: args.dry_run,
        changes: vec![RoadmapChangeBody::Replace {
            old: args.old.clone(),
            with: args.with.clone(),
        }],
    };
    let project = match args.old.first() {
        Some(old) => project_of(ctx, old),
        None => shared::project(ctx, host)?,
    };
    send(ctx, &project, &body, host)
}

fn apply(ctx: &Context, args: &RoadmapApplyArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let (from, text) = if args.file == Path::new("-") {
        ("standard input".to_owned(), host.stdin_text()?)
    } else {
        let path = host.dir.join(&args.file);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| failure(RoadmapFailure::Read(path.clone(), e)))?;
        (path.display().to_string(), text)
    };
    let mut body: RoadmapBody = serde_json::from_str(&text)
        .map_err(|source| failure(RoadmapFailure::Changes { from, source }))?;
    body.dry_run |= args.dry_run;
    let project = shared::project(ctx, host)?;
    send(ctx, &project, &body, host)?;
    repo::forget(ctx, host);
    Ok(())
}

fn send(
    ctx: &Context,
    project: &ProjectKey,
    body: &RoadmapBody,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let path = format!("/projects/{project}/roadmap");
    let done: RoadmapChanges = shared::post(ctx, &path, body)?;
    host.emit(ctx.output, &done, |out| text::changes(out, &done))
}

#[cfg(test)]
mod tests;
