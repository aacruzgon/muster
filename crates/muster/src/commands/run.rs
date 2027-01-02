//! `muster run --task ID | --next -- COMMAND`: claim a task, run one command with the
//! claim, renew the lease while it runs, and close, block or release the task when it exits
//! (docs/cli-and-api.md, "muster run").
//!
//! A command may close or block its own task, as any holder may. Its token is then dead, so
//! the next renewal, or the write that would record the exit, gets "lease lost". That one
//! case is told apart from a task somebody took (`who_ended`): the command is left running,
//! nothing more is written, and its exit status is the answer. A history that the server is
//! too busy to read tells neither: it is asked again, and never taken for a lost lease.
//!
//! The command is a child in this process's own process group, with its terminal, so the
//! terminal's Ctrl-C and Ctrl-\ reach it directly: `SIGINT` and `SIGQUIT` are caught here
//! and dropped, and only `SIGTERM` and `SIGHUP` that are for `muster run` alone are passed on:
//! what a process sent, or what the kernel sent to the leader of the session, as a terminal's
//! hangup does. When the kernel sent it to a process that leads nothing, the whole foreground
//! group got it, the command included. A caught signal is back at its default after `exec`,
//! and the signal mask is cleared before anything starts, so the command inherits neither.
//! The one exception is a `SIGHUP` that was ignored when this process started, as `nohup`
//! asks: it isn't caught, and stays ignored here and in the command (`hangup_ignored`).
//!
//! The signals are caught before the claim, so one that arrives between the claim and the
//! command's start gives the claim back instead of ending this process with the claim held.
//! One that arrives in the last instant, after that check and before the command is running,
//! may have reached no one, since the terminal's group didn't hold the command yet or it
//! was still this process's own copy before `exec`: `forward_early` passes those on.
//! And a command that was killed by a signal is answered in kind: once everything is
//! recorded, this process dies of the same signal (`die_of`), so a shell loop around it
//! stops on Ctrl-C.
//!
//! One thread renews, one forwards signals, and the main thread owns the child. Only the
//! main thread signals it, and only before it has reaped it, so a signal never goes to a pid
//! that another process has taken since.
//!
//! A deploy that raises the server's oldest supported CLI while a run is going leaves this
//! process refused: it then makes its requests through the newly installed `muster`
//! (`handover`).
//!
//! **A task that follows a procedure** (docs/procedures.md, "Without Rex"): with
//! `--close-on-success`, exit 0 of a task whose run is live doesn't close it: the server
//! refuses that close as bad input, and the run is read then. When the run is at a `work`
//! step, it passes that step instead, with the report file as the step's report and the
//! evidence the command wrote to `MUSTER_EVIDENCE`, a file of `KEY=VALUE` lines, and releases
//! the claim the pass left; the run closes the task at its end. A pass the server refuses (missing evidence, a stale head) releases the task
//! with a note saying why, and `muster run` exits 1; when that release fails too, the report
//! and the evidence are kept, and the release's failure is the answer. A release that fails
//! after an accepted pass is only said: the run has the report. When the run is past its
//! `work` step, or has moved since the command started (sent back to its `work` step, say),
//! the step isn't the command's to pass: the task is released with the report as a note, and
//! the run goes on without it. Either way, an evidence file that doesn't read is kept, and
//! the note says why its evidence isn't there. The round the run is in is read before the command starts, for
//! that comparison.
//!
//! Standard output is the command's: everything here goes to stderr.

mod handover;

use core::fmt::Write as _;
use std::ffi::OsString;
use std::fs::DirBuilder;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use muster_api::{
    ActorView, BlockBody, ClaimBody, ClaimResponse, CloseBody, NextClaimBody, NoteBody, NoteView,
    ProcedureView, ReleaseBody, RenewBody, RenewResponse, TaskDetail, TaskView,
};
use muster_core::{
    BlockedOn, EventVerb, ExitCode, Lease, LeasePolicy, NoteKind, Outcome, StepKind, TaskId,
    readable,
};
use nix::sys::signal::{SigSet, Signal, kill};
use nix::unistd::{Pid, getsid};
use signal_hook::consts::{
    SIGABRT, SIGBUS, SIGCHLD, SIGFPE, SIGHUP, SIGILL, SIGINT, SIGKILL, SIGQUIT, SIGSEGV, SIGSTOP,
    SIGSYS, SIGTERM, SIGTRAP, SIGXCPU, SIGXFSZ,
};
use signal_hook::iterator::SignalsInfo;
use signal_hook::iterator::exfiltrator::WithOrigin;
use signal_hook::low_level::siginfo::Cause;

use self::handover::Handover;
use super::Context;
use super::shared::{self, evidence};
use crate::cli::{EvidenceArg, RunArgs};
use crate::config::Launch;
use crate::error::CliError;

/// What `MUSTER_LAUNCHER` says started the command, and what this process sends as its own
/// launcher.
const LAUNCHER: &str = "muster-run";

/// The lease to request: `--lease` when given, otherwise [`LeasePolicy::DEFAULT_LEASE`]. It
/// is always sent, so that the renewal's period is a third of the lease the server gave.
fn resolved_lease(requested: Option<Lease>) -> Lease {
    requested.unwrap_or_else(|| {
        Lease::new(LeasePolicy::DEFAULT_LEASE).expect("default lease is within Lease bounds")
    })
}

/// How long a command that lost its lease has between `SIGTERM` and `SIGKILL`.
const KILL_AFTER: Duration = Duration::from_secs(10);

/// How far a renewal's timing is moved from every third of the lease, either way, as a
/// fraction of it: so that runs started together don't renew together.
const JITTER: f64 = 0.1;

/// How often the child is looked at when no signal says it changed: `SIGCHLD` normally
/// does.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// The most of a report file that is recorded. A request may be 4 MiB, and JSON can write
/// one byte as six.
const MAX_REPORT: usize = 512 * 1024;

/// The most of a block's reason that goes to the installed `muster` as an argument, which
/// Linux caps at 128 KiB; the whole of a longer one is added as the report note.
const MAX_REASON_ARGUMENT: usize = 64 * 1024;

/// The most of `MUSTER_EVIDENCE` that is read: room for a step's 32 fields of 200 characters.
const MAX_EVIDENCE: usize = 64 * 1024;

/// How many times the installed `muster` itself asks for a history `musterd` answers busy:
/// its client sends a busy read twice more. This run's own client doesn't (`muster run` reads
/// again by itself), so each busy answer from the installed one counts for that many reads,
/// and a history that stays busy takes about as long either way (GitHub #516).
const INSTALLED_READS: u32 = 3;

/// How many times the task's history, or its run before the command starts, is read while
/// `musterd` answers busy, [`BUSY_PAUSE`] apart: its pages wait a second for a turn (GitHub
/// #464), so about ten seconds in all.
const HISTORY_TRIES: u32 = 5;

/// The pause before a busy history is read again: the busy answer's `Retry-After`.
const BUSY_PAUSE: Duration = Duration::from_secs(1);

/// What `muster run` fails with besides a request.
#[derive(Debug, thiserror::Error)]
enum RunError {
    /// No `--agent` and no `MUSTER_AGENT`, or the person's own name.
    #[error(
        "`muster run` needs an agent name of its own: give --agent, or set MUSTER_AGENT \
         (`human` is the person at the terminal)"
    )]
    NoAgent,
    /// No randomness for the run's id.
    #[error("can't make the run's id: {0}")]
    RunId(String),
    /// The report file's directory can't be made.
    #[error("can't make the report directory {}", path.display())]
    ReportDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The signal handlers or the signal mask can't be set.
    #[error("can't set up signal handling")]
    Signals(#[source] io::Error),
    /// The command can't be started.
    #[error("can't run `{program}`")]
    Start {
        program: String,
        #[source]
        source: io::Error,
    },
    /// The command can't be waited for.
    #[error("can't wait for the command")]
    Wait(#[source] io::Error),
    /// `MUSTER_EVIDENCE` has a line that isn't `KEY=VALUE`, is too long, or can't be read.
    /// Whoever says this keeps the file.
    #[error("the evidence file {} doesn't read and is kept: {why}", path.display())]
    Evidence { path: PathBuf, why: String },
    /// The server refused the pass of the run's step.
    #[error("`{program}` exited 0, and the pass of `{step}` on {task} was refused: {why}")]
    PassRefused {
        task: TaskId,
        step: String,
        program: String,
        why: String,
    },
    /// The claim is over, and the history that says who ended it stayed busy.
    #[error(
        "the claim on {task} is over, and the server was too busy to read its history and \
         tell whether `{program}` closed or blocked it itself: look with \
         `muster show {task} --events`"
    )]
    HistoryBusy { task: TaskId, program: String },
}

impl RunError {
    fn exit_code(&self) -> ExitCode {
        match self {
            Self::NoAgent | Self::Evidence { .. } | Self::PassRefused { .. } => ExitCode::BadInput,
            // A command that isn't there or can't be executed is the caller's to fix.
            Self::Start { source, .. }
                if matches!(
                    source.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                ExitCode::BadInput
            }
            _ => ExitCode::Internal,
        }
    }
}

impl From<RunError> for CliError {
    fn from(e: RunError) -> Self {
        Self::command(e.exit_code(), e)
    }
}

/// Runs the command. When what it ran exits with anything but 0, this ends the process with
/// that status (128 plus the number for a signal) and doesn't return: the status is the
/// command's own, not one of Muster's exit codes. When it was killed by a signal, this dies of
/// that signal instead, where it can.
///
/// # Errors
/// What the claim fails with, and then nothing is started; exit 4 when someone else took the
/// task while the command ran; what recording its exit fails with.
pub fn run(ctx: Context, args: &RunArgs) -> Result<(), CliError> {
    let done = launch(ctx, args)?;
    if let Some(signal) = done.signal {
        die_of(signal);
    }
    match done.status {
        0 => Ok(()),
        status => std::process::exit(i32::from(status)),
    }
}

/// How `muster run` ends once everything is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Done {
    /// The exit status: the command's, or 128 plus the signal.
    status: u8,
    /// The signal the command was killed by, or that ended `muster run` before it started.
    signal: Option<u8>,
}

impl Done {
    const fn of(ended: Ended) -> Self {
        Self {
            status: ended.status(),
            signal: match ended {
                Ended::Exited(_) => None,
                Ended::Killed(signal) => Some(signal),
            },
        }
    }
}

/// Whether this process can end by `signal` as the command did. Not `SIGKILL` and `SIGSTOP`,
/// which nothing can be reset for, and not a fault (`SIGSEGV`, `SIGABRT`...): the command
/// crashed, and this process crashing too, with a core dump of its own, says nothing true.
/// Nor `SIGQUIT`: its default action is a core dump as well, and a dump of `muster run`, which
/// has done nothing wrong, would only fill a disk or a crash reporter; the command's own
/// dump, if it made one, is the one that matters, and this process exits with 128+3.
fn can_die_of(signal: u8) -> bool {
    ![
        SIGKILL, SIGSTOP, SIGQUIT, SIGABRT, SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGSYS, SIGTRAP,
        SIGXCPU, SIGXFSZ,
    ]
    .contains(&i32::from(signal))
}

/// Ends this process by `signal`, with the default action restored, so that a shell that
/// waits for it sees a process that was killed by `SIGINT` and stops its loop. Returns only
/// when it can't be done, and the exit status is then 128 plus the signal.
fn die_of(signal: u8) {
    if can_die_of(signal) {
        // Restores the default and raises it; it ends the process, or aborts if it can't.
        let _ = signal_hook::low_level::emulate_default_handler(i32::from(signal));
    }
}

/// Claims, runs and records, and how to end.
fn launch(mut ctx: Context, args: &RunArgs) -> Result<Done, CliError> {
    if ctx.agent().name() == crate::config::HUMAN {
        return Err(RunError::NoAgent.into());
    }
    // The command inherits this mask: std no longer clears it for a child.
    SigSet::empty()
        .thread_set_mask()
        .map_err(|e| RunError::Signals(e.into()))?;
    let run_id = new_run_id()?;
    // The command inherits `MUSTER_ORCHESTRATOR` too, if it is set.
    let orchestrator = ctx.client.orchestrator().cloned();
    ctx.client = ctx.client.with_launch(Launch {
        launcher: Some(LAUNCHER.to_owned()),
        run: Some(run_id.clone()),
        orchestrator,
    });
    // Before the claim, so a temporary directory that can't be written costs no claim.
    let mut report = ReportDir::create(&run_id)?;
    let handover = Handover::new(&run_id);
    // And so is this: from here a Ctrl-C is a message, not the end of this process.
    let (events, inbox) = mpsc::channel();
    let _catcher = Catcher::start(&events)?;

    let lease = resolved_lease(args.lease);
    let claimed = claim(&ctx, args.task.as_ref(), lease)?;
    say(format_args!(
        "claimed {} until {} (epoch {}), run {run_id}",
        claimed.task,
        claimed.lease_until,
        claimed.epoch.get()
    ));

    let program = args
        .command
        .first()
        .map_or_else(Default::default, |p| p.to_string_lossy().into_owned());
    // The round the run is in, before the command can move it: a run that moves while the
    // command runs is not passed on (`run_instead`).
    let at_start = if args.close_on_success {
        round_at_start(&ctx, &claimed)
    } else {
        Ok(None)
    };
    // A signal that came while the claim was made or the run was read: the command isn't there
    // to get it, so it is for this process, which gives the claim back and goes.
    if let Some(signal) = interrupted(&inbox) {
        let note =
            format!("muster run was interrupted by signal {signal} before `{program}` started");
        give_back(&ctx, &handover, &claimed, note);
        return Ok(Done {
            status: Ended::Killed(signal).status(),
            signal: Some(signal),
        });
    }
    let at_start = match at_start {
        Ok(round) => round,
        Err(e) => {
            let note = format!(
                "muster run couldn't read the task's run before starting `{program}`: {}",
                e.problem().detail()
            );
            give_back(&ctx, &handover, &claimed, note);
            return Err(e);
        }
    };
    let mut child = match start(&ctx, &args.command, &claimed, &run_id, &report) {
        Ok(child) => child,
        Err(e) => {
            give_back(
                &ctx,
                &handover,
                &claimed,
                format!("muster run couldn't start `{program}`: {e}{}", cause_of(&e)),
            );
            return Err(e.into());
        }
    };
    forward_early(&child, &inbox);
    let (status, claim) = supervise(
        &ctx, &handover, &claimed, lease, &mut child, &events, &inbox,
    )?;
    let ended = Ended::from(status);
    match claim {
        Claim::Held => {}
        Claim::Finished => return Ok(left_as_it_is(&claimed.task, ended, &program)),
        Claim::Lost(lost) => {
            report.keep_if_written();
            return Err(lost);
        }
    }
    let at = Recording {
        ctx: &ctx,
        handover: &handover,
        claimed: &claimed,
        ended,
        program,
        at_start,
    };
    record(&at, &mut report, args)
}

/// Records how the command ended ([`Record::plan`]), and how to end. A close the server
/// refuses as bad input may be of a task whose run is live: [`run_instead`] then records what
/// the run takes.
fn record(at: &Recording<'_>, report: &mut ReportDir, args: &RunArgs) -> Result<Done, CliError> {
    let Recording {
        ctx,
        handover,
        claimed,
        ended,
        ref program,
        ..
    } = *at;
    let record = Record::plan(
        program,
        ended,
        args.close_on_success,
        args.block_on,
        read_report(&report.file()),
    );
    let closing = match &record {
        Record::Close { report } => Some(report.clone()),
        _ => None,
    };
    match record.write(ctx, handover, claimed) {
        Ok(did) => Ok(recorded(did, claimed, ended, program)),
        Err(e) => match closing {
            Some(text) if e.exit_code() == ExitCode::BadInput => run_instead(at, report, &text, e),
            _ => unrecorded(ctx, handover, claimed, report, ended, program.clone(), e),
        },
    }
}

/// Says what was recorded, and ends as the command did.
fn recorded(did: &str, claimed: &ClaimResponse, ended: Ended, program: &str) -> Done {
    say(format_args!(
        "{did} {} ({})",
        claimed.task,
        ended.describe(program)
    ));
    Done::of(ended)
}

/// What recording a command's end needs.
struct Recording<'a> {
    ctx: &'a Context,
    handover: &'a Handover,
    claimed: &'a ClaimResponse,
    ended: Ended,
    program: String,
    /// The round the task's run was in when the command started, with `--close-on-success`;
    /// none without a live run.
    at_start: Option<Position>,
}

/// A round of a run: which run, which step, which time the step was entered. A run that has
/// moved since is in another round, even if back at the same step, and a run detached and
/// started again is another run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Position {
    name: String,
    version: u32,
    step: String,
    round: u32,
    since: jiff::Timestamp,
}

impl Position {
    /// The round `task`'s run is in, if the run is live.
    fn of(task: TaskView) -> Option<Self> {
        task.procedure
            .filter(|run| run.ended.is_none())
            .map(|run| Self {
                name: run.name,
                version: run.version,
                step: run.step,
                round: run.round,
                since: run.since,
            })
    }
}

/// The round the claimed task's run is in before the command starts: what [`run_instead`]
/// holds the run to afterwards. A busy answer is no answer: it is read again [`BUSY_PAUSE`]
/// later, up to [`HISTORY_TRIES`] times, as the history is.
fn round_at_start(ctx: &Context, claimed: &ClaimResponse) -> Result<Option<Position>, CliError> {
    let mut tries = HISTORY_TRIES;
    loop {
        match ctx.client.task_detail(&claimed.task, false, false) {
            Ok(detail) => return Ok(Position::of(detail.task)),
            Err(e) => {
                let e = CliError::from(e);
                tries -= 1;
                if e.exit_code() != ExitCode::Busy || tries == 0 {
                    return Err(e);
                }
                thread::sleep(BUSY_PAUSE);
            }
        }
    }
}

/// The close of exit 0 was refused (`refused`): if the task's run is live, the close never
/// could be, and the run takes the end instead (the module's docs). A run at a `work` step in
/// the round it was in when the command started is passed, with the report `text` and the
/// evidence file. A run past its `work` step, or one that moved while the command ran (sent
/// back to its `work` step, say), is left to itself: the task is released with the report as
/// a note. A task with no live run ends as the refusal does.
fn run_instead(
    at: &Recording<'_>,
    report: &mut ReportDir,
    text: &str,
    refused: CliError,
) -> Result<Done, CliError> {
    let Recording {
        ctx,
        handover,
        claimed,
        ended,
        ref program,
        ref at_start,
    } = *at;
    let unrecorded = |report: &mut ReportDir, e| {
        unrecorded(ctx, handover, claimed, report, ended, program.clone(), e)
    };
    let leave = |report: &mut ReportDir, why: String| {
        say(format_args!("{why}"));
        // The evidence the command wrote goes in the note with the report. A file that doesn't
        // read is kept, and the note says why it isn't there.
        let evidence = match read_evidence(&report.evidence()) {
            Ok(given) => evidence_lines(&given),
            Err(unread) => {
                let path = report.evidence();
                report.keep_evidence();
                format!("{}\n\n", RunError::Evidence { path, why: unread })
            }
        };
        let release = Record::Release {
            note: Some(format!(
                "{}; {why}\n\n{evidence}{text}",
                ended.describe(program)
            )),
            kind: NoteKind::Report,
        };
        match release.write(ctx, handover, claimed) {
            Ok(did) => Ok(recorded(did, claimed, ended, program)),
            Err(e) => unrecorded(report, e),
        }
    };
    let (now, work) = match live_step(ctx, handover, claimed) {
        Ok(Some(live)) => live,
        Ok(None) => return unrecorded(report, refused),
        Err(e) => return unrecorded(report, e),
    };
    if !work {
        let why = format!(
            "the run is at `{}`, past its work step, so muster run leaves the task to it",
            now.step
        );
        return leave(report, why);
    }
    if at_start.as_ref() != Some(&now) {
        let why = format!(
            "the run entered `{}` (round {}) at {}, while `{program}` ran, so muster run doesn't \
             pass it and leaves the task to the run",
            now.step, now.round, now.since
        );
        return leave(report, why);
    }
    // A release that fails as well leaves the task held: the report and the evidence are
    // kept, and the run ends as a write that fails does.
    let refuse = |report: &mut ReportDir, e: RunError, given: &[EvidenceArg]| {
        let release = Record::Release {
            note: Some(refused_note(&e, given, text)),
            kind: NoteKind::Progress,
        };
        match release.write(ctx, handover, claimed) {
            Ok(did) => {
                say(format_args!("{did} {}", claimed.task));
                // A file that didn't read is in no note, so it stays.
                if matches!(e, RunError::Evidence { .. }) {
                    report.keep_evidence();
                }
                Err(e.into())
            }
            Err(failed) => {
                say(format_args!("{e}"));
                unrecorded(report, failed)
            }
        }
    };
    let evidence = match read_evidence(&report.evidence()) {
        Ok(evidence) => evidence,
        Err(why) => {
            let path = report.evidence();
            return refuse(report, RunError::Evidence { path, why }, &[]);
        }
    };
    let pass = Record::Pass {
        step: now.step.clone(),
        evidence: evidence.clone(),
        report: text.to_owned(),
    };
    match pass.write(ctx, handover, claimed) {
        Ok(did) => Ok(recorded(did, claimed, ended, program)),
        Err(e) if e.exit_code() == ExitCode::BadInput => {
            let why = RunError::PassRefused {
                task: claimed.task.clone(),
                step: now.step,
                program: program.clone(),
                why: e.problem().detail().to_owned(),
            };
            refuse(report, why, &evidence)
        }
        Err(e) => unrecorded(report, e),
    }
}

/// The note a release leaves when a pass couldn't be made: why, the evidence it was given,
/// then the report, which would otherwise be lost.
fn refused_note(why: &RunError, evidence: &[EvidenceArg], report: &str) -> String {
    format!(
        "muster run didn't pass the run's step: {why}\n\n{}{report}",
        evidence_lines(evidence)
    )
}

/// `Evidence:`, a `KEY=VALUE` line for each field, and a blank line; nothing for none.
fn evidence_lines(evidence: &[EvidenceArg]) -> String {
    let mut lines = String::new();
    if !evidence.is_empty() {
        lines.push_str("Evidence:\n");
        for given in evidence {
            let _ = writeln!(lines, "{}={}", given.key, given.value);
        }
        lines.push('\n');
    }
    lines
}

/// The round the task's run is in now, if the run is live, and whether its step is a `work`
/// step: what `--close-on-success` passes instead of closing the task. Read as every request
/// of the run is, through the installed `muster` once the server refuses this one, and by the
/// definition version the run pins.
fn live_step(
    ctx: &Context,
    handover: &Handover,
    claimed: &ClaimResponse,
) -> Result<Option<(Position, bool)>, CliError> {
    let id = claimed.task.to_string();
    let detail = handover.request(
        || Ok(ctx.client.task_detail(&claimed.task, false, false)?),
        |installed| {
            let shown = installed.muster(ctx, claimed, &["show", &id], "")?;
            serde_json::from_slice::<TaskDetail>(&shown)
                .map_err(|e| CliError::command(ExitCode::Internal, e))
        },
    )?;
    let Some(now) = Position::of(detail.task) else {
        return Ok(None);
    };
    let project = &claimed.task.project;
    let definition = handover.request(
        || evidence::definition(ctx, project, &now.name, Some(now.version)),
        |installed| {
            let version = now.version.to_string();
            let project = project.to_string();
            let shown = installed.muster(
                ctx,
                claimed,
                &[
                    "--project",
                    &project,
                    "procedure",
                    "show",
                    &now.name,
                    "--version",
                    &version,
                ],
                "",
            )?;
            serde_json::from_slice::<ProcedureView>(&shown)
                .map_err(|e| CliError::command(ExitCode::Internal, e))
        },
    )?;
    let work = definition
        .definition
        .step
        .iter()
        .find(|s| s.name == now.step)
        .is_some_and(|s| s.kind.known() == Some(&StepKind::Work));
    Ok(Some((now, work)))
}

/// The evidence the command wrote to `MUSTER_EVIDENCE`: one `KEY=VALUE` per line, blank
/// lines skipped. No file is no evidence, which the server refuses if the step needs some. At
/// most [`MAX_EVIDENCE`] bytes, read as the report is: never through a link, never waiting.
fn read_evidence(path: &Path) -> Result<Vec<EvidenceArg>, String> {
    let bytes = match read_private(path, MAX_EVIDENCE) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    if bytes.len() > MAX_EVIDENCE {
        return Err(format!("it is over {} KiB", MAX_EVIDENCE / 1024));
    }
    let text = String::from_utf8(bytes).map_err(|_| "it isn't UTF-8 text".to_owned())?;
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(n, line)| {
            line.parse::<EvidenceArg>()
                .map_err(|e| format!("line {}: {e}", n + 1))
        })
        .collect()
}

/// How to end when the write that records the exit failed with `e`. A command that had closed
/// or blocked its task itself, since the last renewal, ends the run as it ended. Otherwise the
/// report is kept, and a history too busy to say which it was is exit 5, not a lost lease.
fn unrecorded(
    ctx: &Context,
    handover: &Handover,
    claimed: &ClaimResponse,
    report: &mut ReportDir,
    ended: Ended,
    program: String,
    e: CliError,
) -> Result<Done, CliError> {
    let who = if e.exit_code() == ExitCode::LeaseLost {
        who_ended(ctx, handover, claimed)
    } else {
        Ender::Other
    };
    match who {
        Ender::Command => Ok(left_as_it_is(&claimed.task, ended, &program)),
        Ender::Other => {
            report.keep_if_written();
            Err(e)
        }
        Ender::Unknown => {
            report.keep_if_written();
            let task = claimed.task.clone();
            Err(CliError::command(
                ExitCode::Busy,
                RunError::HistoryBusy { task, program },
            ))
        }
    }
}

/// The signal, if any, that ends this process before the command has started: the first of
/// `SIGINT`, `SIGQUIT`, `SIGTERM` and `SIGHUP` that was caught since the signals were. Where
/// it came from doesn't matter: with no command, nothing else got it.
fn interrupted(inbox: &Receiver<Event>) -> Option<u8> {
    inbox.try_iter().find_map(|event| match event {
        Event::Signal(caught) if [SIGINT, SIGQUIT, SIGTERM, SIGHUP].contains(&caught.signal) => {
            u8::try_from(caught.signal).ok()
        }
        _ => None,
    })
}

/// Passes on the signals caught since [`interrupted`] looked, which was before the command
/// was started. The terminal sends its Ctrl-C to the foreground group as it is at that
/// instant: a command still being made isn't in it, or is a copy of this process that hasn't
/// run `exec` yet and drops the signal with its image. So the signal reached nobody, and
/// without this the run would carry on as if it had never come. The cost is that a signal
/// that did reach the command, because it came just after `exec`, is delivered a second time.
fn forward_early(child: &Child, inbox: &Receiver<Event>) {
    for event in inbox.try_iter() {
        if let Event::Signal(caught) = event {
            let signal = match caught.signal {
                SIGINT => Signal::SIGINT,
                SIGQUIT => Signal::SIGQUIT,
                SIGTERM => Signal::SIGTERM,
                SIGHUP => Signal::SIGHUP,
                _ => continue,
            };
            send(child, signal);
        }
    }
}

/// Says that nothing was recorded because the command had finished its task itself, and how
/// to end: as the command did.
fn left_as_it_is(task: &TaskId, ended: Ended, program: &str) -> Done {
    say(format_args!(
        "{program} closed or blocked {task} itself; nothing more to record ({})",
        ended.describe(program)
    ));
    Done::of(ended)
}

/// Who ended the claim this run made, as the task's history says.
enum Ender {
    /// The command: the task's last `closed` or `blocked` event is this agent's, and it
    /// ended the claim of this epoch.
    Command,
    /// Anyone or anything else: `--force` by another agent, a release, an expiry, or a
    /// history that can't be read.
    Other,
    /// Unknown: `musterd` was too busy to read the history every time it was asked.
    Unknown,
}

/// Reads the task's history to say who ended the claim, through the installed `muster` once
/// the server refuses this CLI. A busy answer, from either, is no answer: it is read again
/// [`BUSY_PAUSE`] later, up to [`HISTORY_TRIES`] times ([`INSTALLED_READS`] counted for
/// each of the installed one's). Any other failure counts as
/// [`Ender::Other`], a lost lease.
fn who_ended(ctx: &Context, handover: &Handover, claimed: &ClaimResponse) -> Ender {
    let mut tries = HISTORY_TRIES;
    // Every page: the last `closed` or `blocked` event is in the newest.
    let detail = loop {
        let mut reads = 1;
        let read = handover.request(
            || Ok(ctx.client.task_detail(&claimed.task, false, true)?),
            |installed| {
                reads = INSTALLED_READS;
                let id = claimed.task.to_string();
                let shown = installed.muster(ctx, claimed, &["show", &id, "--events"], "")?;
                serde_json::from_slice::<TaskDetail>(&shown)
                    .map_err(|e| CliError::command(ExitCode::Internal, e))
            },
        );
        match read {
            Ok(detail) => break detail,
            Err(e) if e.exit_code() == ExitCode::Busy => {
                tries = tries.saturating_sub(reads);
                if tries == 0 {
                    return Ender::Unknown;
                }
                thread::sleep(BUSY_PAUSE);
            }
            Err(_) => return Ender::Other,
        }
    };
    let me = ActorView::Agent(ctx.agent().clone());
    let mine = detail
        .events
        .unwrap_or_default()
        .iter()
        .rev()
        .find(|e| matches!(e.verb.known(), Some(EventVerb::Closed | EventVerb::Blocked)))
        .is_some_and(|e| {
            let epoch = e.before.as_ref().and_then(|b| b.pointer("/claim/epoch"));
            e.actor == me
                && epoch.and_then(serde_json::Value::as_u64) == Some(claimed.epoch.get().into())
        });
    if mine { Ender::Command } else { Ender::Other }
}

/// One line on stderr. A terminal that has gone away is no reason to stop.
fn say(line: core::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{}", line_of(line));
}

/// What [`say`] prints, with what a terminal would act on written out.
fn line_of(line: core::fmt::Arguments<'_>) -> String {
    format!("muster run: {}", readable(&line.to_string()))
}

/// 16 random lowercase hexadecimal digits.
fn new_run_id() -> Result<String, RunError> {
    let mut bytes = [0; 8];
    getrandom::fill(&mut bytes).map_err(|e| RunError::RunId(e.to_string()))?;
    Ok(hex::encode(bytes))
}

/// Claims `task`, or the top ready task of the project found as for `claim`.
fn claim(ctx: &Context, task: Option<&TaskId>, lease: Lease) -> Result<ClaimResponse, CliError> {
    if let Some(id) = task {
        let body = ClaimBody { lease: Some(lease) };
        return shared::post(ctx, &shared::task_path(id, "/claim"), &body);
    }
    let mut project = None;
    shared::with_process(ctx, |host| {
        project = shared::optional_project(ctx, host)?;
        Ok(())
    })?;
    let body = NextClaimBody {
        project,
        labels: std::collections::BTreeSet::new(),
        lease: Some(lease),
        by: None,
    };
    shared::post(ctx, "/claims", &body)
}

/// Starts the command with the claim in its environment: not through a shell, and with this
/// process's standard streams and process group.
fn start(
    ctx: &Context,
    command: &[OsString],
    claimed: &ClaimResponse,
    run_id: &str,
    report: &ReportDir,
) -> Result<Child, RunError> {
    let (program, arguments) = command.split_first().map_or_else(
        || (OsString::new(), &[][..]),
        |(first, rest)| (first.clone(), rest),
    );
    Command::new(&program)
        .args(arguments)
        .env("MUSTER_AGENT", ctx.agent().name())
        .env("MUSTER_TASK", claimed.task.to_string())
        .env("MUSTER_TOKEN", claimed.token.expose())
        .env("MUSTER_PROJECT", claimed.task.project.to_string())
        .env("MUSTER_LAUNCHER", LAUNCHER)
        .env("MUSTER_RUN", run_id)
        .env("MUSTER_REPORT", report.file())
        .env("MUSTER_EVIDENCE", report.evidence())
        .spawn()
        .map_err(|source| RunError::Start {
            program: program.to_string_lossy().into_owned(),
            source,
        })
}

/// `: ` and the error's source, if it has one.
fn cause_of(e: &RunError) -> String {
    core::error::Error::source(e).map_or_else(String::new, |source| format!(": {source}"))
}

/// Releases a claim whose command never ran, with `note` saying why. A release that fails is
/// printed: the lease then runs out as usual.
fn give_back(ctx: &Context, handover: &Handover, claimed: &ClaimResponse, note: String) {
    let record = Record::Release {
        note: Some(note),
        kind: NoteKind::Progress,
    };
    match record.write(ctx, handover, claimed) {
        Ok(did) => say(format_args!("{did} {}", claimed.task)),
        Err(e) => crate::print_problem(&e.problem(), ctx.output),
    }
}

/// One signal this process caught.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Caught {
    /// Its number.
    signal: i32,
    /// Whether it is for this process alone, so the command hasn't got it. A process sent
    /// it, or the kernel did, to the leader of the session: that is all a terminal's hangup
    /// reaches, until the leader is gone. When the kernel sent it to a process that isn't
    /// the leader, it was the whole foreground group's, the command's included.
    for_this_process_alone: bool,
}

/// Whether a signal with this `cause`, from `pid`, was sent by a process. Linux says what
/// the kernel sent (`SI_KERNEL`, with no pid). macOS sets no code at all, and gives for a
/// terminal's hangup the pid of the process that closed the terminal: there it can't be told
/// from a `kill`, and counts as sent, so a hangup is passed on there as well. A signal from
/// another pid namespace is pid 0 too, but Linux's cause then says it was sent.
fn sent_by_a_process(cause: Cause, pid: Option<i32>) -> bool {
    match cause {
        Cause::Kernel => false,
        Cause::Unknown => pid.is_some_and(|pid| pid != 0),
        _ => true,
    }
}

/// Whether this process was started ignoring `SIGHUP`, as `nohup` starts it. Reading the
/// disposition takes `unsafe`, but a child inherits an ignored signal across `exec`, so a
/// shell sends itself one and either dies of it or doesn't. Ask with no signal blocked, since
/// a blocked one would look ignored, and before a handler is installed: a caught signal is at
/// its default in the shell. `musterd admin restore-test` asks the same way.
fn hangup_ignored() -> io::Result<bool> {
    let status = Command::new("/bin/sh")
        .args(["-c", "kill -s HUP $$"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    match (status.signal(), status.success()) {
        (Some(SIGHUP), _) => Ok(false),
        (None, true) => Ok(true),
        _ => Err(io::Error::other(format!("the SIGHUP probe: {status}"))),
    }
}

/// The thread that turns the signals into events, from before the claim until it is dropped.
struct Catcher {
    handle: signal_hook::iterator::Handle,
    thread: Option<thread::JoinHandle<()>>,
}

impl Catcher {
    fn start(events: &Sender<Event>) -> Result<Self, RunError> {
        // `SIGCHLD` first: started ignoring it, this process couldn't wait for the probe's shell.
        let mut signals = SignalsInfo::<WithOrigin>::new([SIGCHLD]).map_err(RunError::Signals)?;
        // Asked before `SIGHUP` is caught: a handler would undo what `nohup` set up.
        let hangup = (!hangup_ignored().map_err(RunError::Signals)?).then_some(SIGHUP);
        for signal in [SIGINT, SIGQUIT, SIGTERM].into_iter().chain(hangup) {
            signals
                .handle()
                .add_signal(signal)
                .map_err(RunError::Signals)?;
        }
        let handle = signals.handle();
        let events = events.clone();
        // Under `ssh -t host muster run ...` this process is the session's leader.
        let leader = getsid(None).is_ok_and(|session| session == Pid::this());
        let thread = thread::spawn(move || {
            for origin in signals.forever() {
                let caught = Caught {
                    signal: origin.signal,
                    for_this_process_alone: leader
                        || sent_by_a_process(origin.cause, origin.process.map(|p| p.pid)),
                };
                if events.send(Event::Signal(caught)).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            handle,
            thread: Some(thread),
        })
    }
}

impl Drop for Catcher {
    fn drop(&mut self) {
        self.handle.close();
        // It only forwards; nothing is lost if it panicked.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the main thread waits for besides the child itself.
enum Event {
    /// A signal this process caught.
    Signal(Caught),
    /// A renewal got "lease lost" because the command had closed or blocked its task.
    Finished,
    /// A renewal got "lease lost", and somebody else took the task.
    Lost(CliError),
}

/// What became of the claim while the command ran, as far as the renewals saw.
enum Claim {
    /// Nothing says it ended.
    Held,
    /// The command closed or blocked its task.
    Finished,
    /// The lease was lost, with the renewal's error.
    Lost(CliError),
}

/// Waits for the command, renewing the lease and passing signals on while it runs: its exit
/// status, and what became of the claim.
fn supervise(
    ctx: &Context,
    handover: &Handover,
    claimed: &ClaimResponse,
    lease: Lease,
    child: &mut Child,
    events: &Sender<Event>,
    inbox: &Receiver<Event>,
) -> Result<(ExitStatus, Claim), CliError> {
    let ended = thread::scope(|scope| {
        let (stop, stopped) = mpsc::channel::<()>();
        scope.spawn(move || keep_renewing(ctx, handover, claimed, lease, &stopped, events));
        let ended = watch(child, inbox);
        // The renewer leaves, after the request it may be in: none is in flight when the
        // exit is recorded.
        drop(stop);
        ended
    });
    ended.map_err(|e| RunError::Wait(e).into())
}

/// Renews every third of the lease until `stopped`'s sender is dropped, or the claim is
/// over. A renewal that fails otherwise is tried again at the next turn.
fn keep_renewing(
    ctx: &Context,
    handover: &Handover,
    claimed: &ClaimResponse,
    lease: Lease,
    stopped: &Receiver<()>,
    events: &Sender<Event>,
) {
    let period = lease.get().unsigned_abs() / 3;
    let path = shared::task_path(&claimed.task, "/renew");
    let body = RenewBody {
        token: claimed.token.clone(),
        lease: Some(lease),
    };
    let mut next = Instant::now() + jittered(period, fastrand::f64());
    while let Err(RecvTimeoutError::Timeout) =
        stopped.recv_timeout(next.saturating_duration_since(Instant::now()))
    {
        next = Instant::now() + jittered(period, fastrand::f64());
        let renewed = handover.request(
            || shared::post::<_, RenewResponse>(ctx, &path, &body).map(drop),
            |installed| {
                let (id, lease) = (claimed.task.to_string(), String::from(lease));
                installed
                    .muster(ctx, claimed, &["renew", &id, "--lease", &lease], "")
                    .map(drop)
            },
        );
        let Err(e) = renewed else {
            continue;
        };
        match e.exit_code() {
            ExitCode::LeaseLost => {
                let event = match who_ended(ctx, handover, claimed) {
                    Ender::Command => Event::Finished,
                    Ender::Other => Event::Lost(e),
                    // No reason to stop the command: the next renewal looks again.
                    Ender::Unknown => continue,
                };
                // The main thread may have stopped listening: the command has exited,
                // and recording that gets the same answer.
                let _ = events.send(event);
                return;
            }
            // Busy, or unreachable: quietly, since the command may own the screen.
            ExitCode::Busy | ExitCode::Unreachable => {}
            _ => crate::print_problem(&e.problem(), ctx.output),
        }
    }
}

/// `period` moved by up to [`JITTER`] of it either way: `unit`, from 0 up to but not
/// including 1, is where in that range.
fn jittered(period: Duration, unit: f64) -> Duration {
    period.mul_f64(1.0 - JITTER + 2.0 * JITTER * unit)
}

/// Waits for the child. `SIGTERM` and `SIGHUP` that a process sent are passed to it. A lost lease sends it
/// `SIGTERM`, and `SIGKILL` [`KILL_AFTER`] later if it is still running.
fn watch(child: &mut Child, events: &Receiver<Event>) -> io::Result<(ExitStatus, Claim)> {
    let mut claim = Claim::Held;
    let mut kill_at: Option<Instant> = None;
    loop {
        // Until this reaps it, the child's pid is its own, running or not.
        if let Some(status) = child.try_wait()? {
            return Ok((status, claim));
        }
        let mut wait = LOOK_EVERY;
        if let Some(at) = kill_at {
            let left = at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                child.kill()?;
                kill_at = None;
                continue;
            }
            wait = wait.min(left);
        }
        match events.recv_timeout(wait) {
            Ok(Event::Signal(Caught {
                signal: SIGTERM,
                for_this_process_alone: true,
            })) => send(child, Signal::SIGTERM),
            Ok(Event::Signal(Caught {
                signal: SIGHUP,
                for_this_process_alone: true,
            })) => send(child, Signal::SIGHUP),
            // `SIGINT` and `SIGQUIT`: the terminal sent the command its own. The kernel's
            // `SIGHUP` and `SIGTERM` went to the whole group. `SIGCHLD`: look again.
            Ok(Event::Signal(_)) | Err(RecvTimeoutError::Timeout) => {}
            Ok(Event::Finished) => claim = Claim::Finished,
            Ok(Event::Lost(e)) => {
                send(child, Signal::SIGTERM);
                kill_at = Some(Instant::now() + KILL_AFTER);
                claim = Claim::Lost(e);
            }
            // Both senders are gone: nothing to wait for but the child.
            Err(RecvTimeoutError::Disconnected) => thread::sleep(wait),
        }
    }
}

/// Sends `signal` to a child that hasn't been reaped.
fn send(child: &Child, signal: Signal) {
    if let Ok(pid) = i32::try_from(child.id()) {
        // It fails only if the child has just exited, which the next look sees.
        let _ = kill(Pid::from_raw(pid), signal);
    }
}

/// How the command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// With this exit code.
    Exited(u8),
    /// By this signal.
    Killed(u8),
}

impl From<ExitStatus> for Ended {
    fn from(status: ExitStatus) -> Self {
        // A process that was waited for either exited, with a code of one byte, or was
        // killed by a signal, whose number is below 128.
        let byte = |n: i32| u8::try_from(n).unwrap_or(u8::MAX);
        match (status.code(), status.signal()) {
            (Some(code), _) => Self::Exited(byte(code)),
            (None, signal) => Self::Killed(byte(signal.unwrap_or_default())),
        }
    }
}

impl Ended {
    /// The status `muster run` exits with: the command's, as a shell would give it.
    const fn status(self) -> u8 {
        match self {
            Self::Exited(code) => code,
            Self::Killed(signal) => signal.saturating_add(128),
        }
    }

    fn describe(self, program: &str) -> String {
        match self {
            Self::Exited(code) => format!("{program} exited {code}"),
            Self::Killed(signal) => format!("{program} was killed by signal {signal}"),
        }
    }
}

/// What is written to the task when the command has exited.
#[derive(Debug, PartialEq, Eq)]
enum Record {
    /// `close --outcome done`.
    Close { report: String },
    /// `release`, with a note if there is something to say.
    Release {
        note: Option<String>,
        kind: NoteKind,
    },
    /// `block --on person`, then the whole report as a note if the reason isn't all of it.
    Block {
        reason: String,
        report: Option<String>,
    },
    /// `step pass ID STEP --evidence ... --report -`: a live run's step, where a close would
    /// be refused.
    Pass {
        step: String,
        evidence: Vec<EvidenceArg>,
        report: String,
    },
}

impl Record {
    /// The exit mapping (docs/cli-and-api.md, "muster run").
    fn plan(
        program: &str,
        ended: Ended,
        close_on_success: bool,
        block_on: Option<u8>,
        report: Option<String>,
    ) -> Self {
        let how = ended.describe(program);
        match ended {
            Ended::Exited(0) if close_on_success => Self::Close {
                report: report.unwrap_or(how),
            },
            Ended::Exited(0) => Self::Release {
                kind: if report.is_some() {
                    NoteKind::Report
                } else {
                    NoteKind::Progress
                },
                note: report,
            },
            Ended::Exited(code) if block_on == Some(code) => {
                let reason = report
                    .as_deref()
                    .and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
                    .map_or(how, str::to_owned);
                Self::Block {
                    report: report.filter(|text| text.trim() != reason),
                    reason,
                }
            }
            _ => match report {
                Some(text) => Self::Release {
                    note: Some(format!("{how}\n\n{text}")),
                    kind: NoteKind::Report,
                },
                None => Self::Release {
                    note: Some(how),
                    kind: NoteKind::Progress,
                },
            },
        }
    }

    /// Writes it with the claim's token, and what it did. Each request is one the installed
    /// `muster` can make instead, should the server refuse this CLI.
    fn write(
        self,
        ctx: &Context,
        handover: &Handover,
        claimed: &ClaimResponse,
    ) -> Result<&'static str, CliError> {
        let path = |rest| shared::task_path(&claimed.task, rest);
        let id = claimed.task.to_string();
        let installed = |arguments: &[&str], input: &str, by: &Handover| {
            by.muster(ctx, claimed, arguments, input).map(drop)
        };
        match self {
            Self::Close { report } => {
                let body = CloseBody {
                    duplicate_of: None,
                    token: Some(claimed.token.clone()),
                    force: false,
                    outcome: Outcome::Done,
                    report: Some(report.clone()),
                };
                handover.request(
                    || shared::post::<_, TaskView>(ctx, &path("/close"), &body).map(drop),
                    |by| {
                        let close = ["close", &id, "--outcome", "done", "--report", "-"];
                        installed(&close, &report, by)
                    },
                )?;
                Ok("closed")
            }
            Self::Pass {
                step,
                evidence,
                report,
            } => {
                pass(ctx, handover, claimed, &step, &evidence, &report)?;
                Ok("passed the run's step on")
            }
            Self::Release { note, kind } => {
                let body = ReleaseBody {
                    token: claimed.token.clone(),
                    note: note.clone(),
                    note_kind: kind,
                };
                handover.request(
                    || shared::post::<_, TaskView>(ctx, &path("/release"), &body).map(drop),
                    |by| {
                        let mut release = vec!["release", &id];
                        if note.is_some() {
                            release.extend(["--note", "-", "--note-kind", kind_argument(kind)]);
                        }
                        installed(&release, note.as_deref().unwrap_or_default(), by)
                    },
                )?;
                Ok("released")
            }
            Self::Block { reason, report } => {
                let body = BlockBody {
                    token: Some(claimed.token.clone()),
                    force: false,
                    on: BlockedOn::Person,
                    reason: reason.clone(),
                };
                let short = &reason[..reason.floor_char_boundary(MAX_REASON_ARGUMENT)];
                let mut cut = false;
                handover.request(
                    || shared::post::<_, TaskView>(ctx, &path("/block"), &body).map(drop),
                    |by| {
                        cut = short.len() < reason.len();
                        let why = format!("--reason={short}");
                        installed(&["block", &id, "--on", "person", &why], "", by)
                    },
                )?;
                // After the block, so nothing is written to a task that was taken.
                if let Some(text) = report.or_else(|| cut.then(|| reason.clone())) {
                    let note = NoteBody {
                        kind: NoteKind::Report,
                        body: text.clone(),
                        source: None,
                    };
                    handover.request(
                        || shared::post::<_, NoteView>(ctx, &path("/notes"), &note).map(drop),
                        |by| {
                            let add = ["note", &id, "--kind", "report", "--body", "-"];
                            installed(&add, &text, by)
                        },
                    )?;
                }
                Ok("blocked")
            }
        }
    }
}

/// [`Record::Pass`]: the run's step passed with the claim's token, as `muster step pass` does,
/// then the claim released if the pass left it held, as it does unless it ended the run: the
/// claim doesn't outlive the command, and a run that comes back to its `work` step finds the
/// task ready for whoever is next.
fn pass(
    ctx: &Context,
    handover: &Handover,
    claimed: &ClaimResponse,
    step: &str,
    evidence: &[EvidenceArg],
    report: &str,
) -> Result<(), CliError> {
    let id = claimed.task.to_string();
    let task = handover.request(
        || {
            super::step::pass(
                ctx,
                &claimed.task,
                step,
                evidence,
                Some(report.to_owned()),
                Some(claimed.token.clone()),
                false,
            )
        },
        |by| {
            let given: Vec<String> = evidence
                .iter()
                .map(|e| format!("--evidence={}={}", e.key, e.value))
                .collect();
            let mut pass = vec!["step", "pass", &id, step];
            pass.extend(given.iter().map(String::as_str));
            pass.extend(["--report", "-"]);
            let shown = by.muster(ctx, claimed, &pass, report)?;
            serde_json::from_slice::<TaskView>(&shown)
                .map_err(|e| CliError::command(ExitCode::Internal, e))
        },
    )?;
    let held = task
        .claim
        .is_some_and(|c| c.agent == *ctx.agent() && c.epoch == claimed.epoch);
    if held {
        let release = Record::Release {
            note: None,
            kind: NoteKind::Progress,
        };
        // The pass is recorded, report and all: a claim left held only runs out with its
        // lease, so a failed release is said and the run ends as the command did.
        if let Err(e) = release.write(ctx, handover, claimed) {
            crate::print_problem(&e.problem(), ctx.output);
            say(format_args!(
                "passed `{step}` on {}, but couldn't release the claim: it ends with its lease",
                claimed.task
            ));
        }
    }
    Ok(())
}

/// The `--note-kind` of the two kinds a run's release writes.
fn kind_argument(kind: NoteKind) -> &'static str {
    if kind == NoteKind::Report {
        "report"
    } else {
        "progress"
    }
}

/// The directory `MUSTER_REPORT` is in: new, of mode 700, and removed when this is dropped
/// unless it is [kept](Self::keep_if_written).
struct ReportDir {
    path: PathBuf,
    keep: bool,
    /// Whether stderr has said the evidence file is kept, which it says once.
    said_evidence: bool,
}

impl ReportDir {
    fn create(run_id: &str) -> Result<Self, RunError> {
        let path = std::env::temp_dir().join(format!("muster-run-{run_id}"));
        // Absolute, since the command may change directory; `TMPDIR` may be relative.
        let path = std::path::absolute(&path).unwrap_or(path);
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|source| RunError::ReportDir {
                path: path.clone(),
                source,
            })?;
        Ok(Self {
            path,
            keep: false,
            said_evidence: false,
        })
    }

    /// The report file's path. The command makes the file, or doesn't.
    fn file(&self) -> PathBuf {
        self.path.join("report.md")
    }

    /// The evidence file's path, `MUSTER_EVIDENCE`. The command makes the file, or doesn't.
    fn evidence(&self) -> PathBuf {
        self.path.join("evidence")
    }

    /// Keeps a report, and an evidence file, that couldn't be recorded, and says where they
    /// are.
    fn keep_if_written(&mut self) {
        if read_report(&self.file()).is_some() {
            self.keep = true;
            say(format_args!(
                "the report wasn't recorded; it is in {}",
                self.file().display()
            ));
        }
        self.keep_evidence();
    }

    /// Keeps an evidence file, if there is one, and says where it is.
    fn keep_evidence(&mut self) {
        if !self.said_evidence && std::fs::symlink_metadata(self.evidence()).is_ok() {
            self.keep = true;
            self.said_evidence = true;
            say(format_args!(
                "the evidence wasn't recorded; it is in {}",
                self.evidence().display()
            ));
        }
    }
}

impl Drop for ReportDir {
    fn drop(&mut self) {
        if !self.keep {
            // Left behind in the temporary directory if it can't be removed.
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// The report file's text: none if the command wrote no file, or only blank space. At most
/// [`MAX_REPORT`] bytes of it, and what isn't UTF-8 is replaced. A file that can't be read
/// is said on stderr and counts as none, so the task is still recorded.
fn read_report(path: &Path) -> Option<String> {
    match read_private(path, MAX_REPORT) {
        Ok(bytes) => report_text(&bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            say(format_args!("can't read the report file: {e}"));
            None
        }
    }
}

/// Up to `max` bytes of the file at `path`, and one more if it is longer, read never through
/// a symbolic link, which would record a file the command only named, and without waiting:
/// opening a FIFO would wait for a writer that never comes. What was opened is then checked,
/// so nothing can be swapped in after the check.
fn read_private(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn report_text(bytes: &[u8]) -> Option<String> {
    let mut end = bytes.len().min(MAX_REPORT);
    let cut = end < bytes.len();
    // Not in the middle of a character.
    while cut && end > 0 && bytes[end] & 0b1100_0000 == 0b1000_0000 {
        end -= 1;
    }
    let mut text = String::from_utf8_lossy(&bytes[..end]).into_owned();
    if text.trim().is_empty() {
        return None;
    }
    if cut {
        text.push_str("\n\n[... cut: a report is at most 512 KiB]");
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use signal_hook::low_level::siginfo::Sent;

    use super::*;

    fn plan(ended: Ended, close: bool, block_on: Option<u8>, report: Option<&str>) -> Record {
        Record::plan("job", ended, close, block_on, report.map(str::to_owned))
    }

    fn release(note: Option<&str>, kind: NoteKind) -> Record {
        Record::Release {
            note: note.map(str::to_owned),
            kind,
        }
    }

    #[test]
    fn hidden_characters_in_what_it_says_are_written_out() {
        let why = "a\u{1b}[2Jb\u{202e}c\u{9b}d";
        assert_eq!(
            line_of(format_args!("can't close uwb-1: {why}")),
            "muster run: can't close uwb-1: a\\u{1b}[2Jb\\u{202e}c\\u{9b}d"
        );
    }

    #[test]
    fn exit_0_closes_only_with_close_on_success() {
        let ok = Ended::Exited(0);
        let close = |report: &str| Record::Close {
            report: report.to_owned(),
        };
        assert_eq!(plan(ok, true, None, Some("done it")), close("done it"));
        assert_eq!(plan(ok, true, None, None), close("job exited 0"));
        assert_eq!(
            plan(ok, false, None, Some("done it")),
            release(Some("done it"), NoteKind::Report)
        );
        assert_eq!(
            plan(ok, false, None, None),
            release(None, NoteKind::Progress)
        );
    }

    #[test]
    fn block_ons_code_blocks_with_the_reports_first_line() {
        let three = Ended::Exited(3);
        let block = |reason: &str, report: Option<&str>| Record::Block {
            reason: reason.to_owned(),
            report: report.map(str::to_owned),
        };
        assert_eq!(
            plan(three, true, Some(3), Some("need a key\nfor the deploy\n")),
            block("need a key", Some("need a key\nfor the deploy\n"))
        );
        // The reason says it all: no note repeats it.
        assert_eq!(
            plan(three, false, Some(3), Some("need a key\n")),
            block("need a key", None)
        );
        assert_eq!(
            plan(three, false, Some(3), Some("\n  \nneed a key")),
            block("need a key", None)
        );
        assert_eq!(
            plan(three, false, Some(3), None),
            block("job exited 3", None)
        );
    }

    #[test]
    fn any_other_end_releases_saying_how() {
        for (ended, how) in [
            (Ended::Exited(1), "job exited 1"),
            (Ended::Killed(9), "job was killed by signal 9"),
        ] {
            // `--close-on-success` and another `--block-on` code change nothing.
            assert_eq!(
                plan(ended, true, Some(3), None),
                release(Some(how), NoteKind::Progress)
            );
            assert_eq!(
                plan(ended, false, None, Some("got halfway")),
                release(Some(&format!("{how}\n\ngot halfway")), NoteKind::Report)
            );
        }
        // A signal whose status is `--block-on`'s code is still a signal.
        assert_eq!(
            plan(Ended::Killed(9), false, Some(137), None),
            release(Some("job was killed by signal 9"), NoteKind::Progress)
        );
    }

    #[test]
    fn the_status_is_the_commands_own_or_128_plus_the_signal() {
        assert_eq!(Ended::Exited(0).status(), 0);
        assert_eq!(Ended::Exited(255).status(), 255);
        assert_eq!(Ended::Killed(9).status(), 137);
        assert_eq!(Ended::Killed(15).status(), 143);
        // A raw wait status: exit code in the high byte, a signal in the low one.
        assert_eq!(Ended::from(ExitStatus::from_raw(3 << 8)), Ended::Exited(3));
        assert_eq!(Ended::from(ExitStatus::from_raw(15)), Ended::Killed(15));
    }

    #[test]
    fn a_blank_report_is_none_and_a_long_one_is_cut_between_characters() {
        assert_eq!(report_text(b""), None);
        assert_eq!(report_text(b" \n\t\n"), None);
        assert_eq!(report_text(b"ok\n").as_deref(), Some("ok\n"));
        assert_eq!(report_text(b"a\xffb").as_deref(), Some("a\u{fffd}b"));
        // `é` is two bytes, and the limit falls between them.
        let long = format!("a{}", "é".repeat(MAX_REPORT));
        let text = report_text(long.as_bytes()).unwrap();
        let (kept, note) = text.split_once("\n\n").unwrap();
        assert_eq!(kept.len(), MAX_REPORT - 1);
        assert!(long.starts_with(kept));
        assert_eq!(note, "[... cut: a report is at most 512 KiB]");
        let exact = "b".repeat(MAX_REPORT);
        assert_eq!(report_text(exact.as_bytes()), Some(exact));
    }

    #[test]
    fn a_report_that_isnt_a_regular_file_is_none_and_never_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_report(&dir.path().join("absent")), None);
        assert_eq!(read_report(dir.path()), None);
        let fifo = dir.path().join("fifo");
        let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        assert_eq!(read_report(&fifo), None);
        // A link, to a file or to the FIFO, isn't followed.
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "not the command's report").unwrap();
        for target in [&secret, &fifo] {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert_eq!(read_report(&link), None, "{target:?}");
            std::fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    fn a_renewal_is_moved_by_at_most_a_tenth_either_way() {
        let period = Duration::from_secs(300);
        assert_eq!(jittered(period, 0.0), Duration::from_secs(270));
        assert_eq!(jittered(period, 0.5), period);
        assert!(jittered(period, 0.999_999) < Duration::from_secs(330));
        let (mut least, mut most) = (period, period);
        for _ in 0..10_000 {
            let moved = jittered(period, fastrand::f64());
            assert!(
                (Duration::from_secs(270)..Duration::from_secs(330)).contains(&moved),
                "{moved:?}"
            );
            (least, most) = (least.min(moved), most.max(moved));
        }
        // It does move: the whole range is used, not one end of it.
        assert!(least < Duration::from_secs(275) && most > Duration::from_secs(325));
        // A short lease's third keeps the same proportions.
        let third = Duration::from_millis(333);
        assert!(jittered(third, 0.0) >= Duration::from_millis(299));
        assert!(jittered(third, 0.999_999) <= Duration::from_millis(367));
    }

    #[test]
    fn only_a_signal_a_process_sent_is_passed_on() {
        // Linux says when the kernel sent it, and gives no pid then.
        assert!(!sent_by_a_process(Cause::Kernel, None));
        assert!(!sent_by_a_process(Cause::Kernel, Some(0)));
        // Without a cause (macOS, always) a pid is a sender, and none is not.
        assert!(!sent_by_a_process(Cause::Unknown, Some(0)));
        assert!(!sent_by_a_process(Cause::Unknown, None));
        assert!(sent_by_a_process(Cause::Unknown, Some(4242)));
        // `kill`, from this namespace or from another one, where the pid reads as 0.
        for pid in [Some(4242), Some(0), None] {
            assert!(sent_by_a_process(Cause::Sent(Sent::User), pid), "{pid:?}");
            assert!(sent_by_a_process(Cause::Sent(Sent::Queue), pid), "{pid:?}");
        }
    }

    #[test]
    fn this_process_dies_of_the_commands_signal_unless_that_would_be_untrue() {
        for signal in [SIGHUP, SIGINT, SIGTERM] {
            assert!(can_die_of(u8::try_from(signal).unwrap()), "{signal}");
        }
        // Nothing resets these, or they are the command's crash, not ours; and `SIGQUIT`
        // would make this process dump core, which says nothing true either.
        for signal in [
            SIGKILL, SIGSTOP, SIGQUIT, SIGSEGV, SIGABRT, SIGBUS, SIGILL, SIGFPE,
        ] {
            assert!(!can_die_of(u8::try_from(signal).unwrap()), "{signal}");
        }
        assert_eq!(
            Done::of(Ended::Killed(2)),
            Done {
                status: 130,
                signal: Some(2)
            }
        );
        assert_eq!(
            Done::of(Ended::Exited(7)),
            Done {
                status: 7,
                signal: None
            }
        );
    }

    #[test]
    fn signals_caught_while_the_command_started_are_passed_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let (ready, got) = (dir.path().join("ready"), dir.path().join("got"));
        // `perl` unblocks `SIGINT` and installs a handler unconditionally — unlike POSIX `sh`,
        // which refuses to trap an inherited `SIG_IGN` (e.g. a backgrounded `cargo test ... &`) —
        // and waits without spawning `touch`/`sleep` subprocesses under load.
        let mut child = Command::new("perl")
            .args([
                "-MPOSIX",
                "-e",
                r#"
                    POSIX::sigprocmask(POSIX::SIG_UNBLOCK, POSIX::SigSet->new(POSIX::SIGINT));
                    $SIG{INT} = sub {
                        open my $f, ">>", $ARGV[1] or die $!;
                        print $f "INT\n";
                        close $f;
                        exit 0;
                    };
                    open my $r, ">", $ARGV[0] or die $!;
                    close $r;
                    for (1..600) { select(undef, undef, undef, 0.1); }
                "#,
            ])
            .args([&ready, &got])
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        while !ready.exists() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        if !ready.exists() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not signal readiness within 30 s");
        }
        let (events, inbox) = mpsc::channel();
        for signal in [SIGCHLD, SIGINT] {
            let caught = Caught {
                signal,
                for_this_process_alone: false,
            };
            events.send(Event::Signal(caught)).unwrap();
        }
        forward_early(&child, &inbox);
        assert!(inbox.try_recv().is_err(), "everything caught is dealt with");
        // Bounded, so that a signal that isn't passed on fails this test rather than
        // leaving it, and the loop it started, running for ever.
        let until = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= until {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            status.and_then(|s| s.code()),
            Some(0),
            "SIGINT was passed on"
        );
        assert_eq!(std::fs::read_to_string(&got).unwrap(), "INT\n");
    }

    #[test]
    fn a_run_id_is_16_lowercase_hex_digits_and_new_each_time() {
        let (a, b) = (new_run_id().unwrap(), new_run_id().unwrap());
        assert_eq!(a.len(), 16);
        assert!(a.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(a, b);
    }

    #[test]
    fn absent_lease_uses_the_shared_default_lease() {
        assert_eq!(resolved_lease(None).get(), LeasePolicy::DEFAULT_LEASE);
        let custom: Lease = "30m".parse().unwrap();
        assert_eq!(resolved_lease(Some(custom)), custom);
    }

    #[test]
    fn the_report_directory_is_private_and_removed() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = ReportDir::create(&new_run_id().unwrap()).unwrap();
        let path = dir.path.clone();
        assert!(path.is_absolute());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        std::fs::write(dir.file(), "text").unwrap();
        // A link the command left there is removed, not what it points to.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("kept"), "kept").unwrap();
        std::os::unix::fs::symlink(outside.path(), path.join("link")).unwrap();
        drop(dir);
        assert!(!path.exists());
        assert!(outside.path().join("kept").exists());
    }
}
