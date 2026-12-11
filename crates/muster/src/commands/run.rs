//! `muster run --task ID | --next -- COMMAND`: claim a task, run one command with the
//! claim, renew the lease while it runs, and close, block or release the task when it exits
//! (docs/cli-and-api.md, "muster run").
//!
//! A command may close or block its own task, as any holder may. Its token is then dead, so
//! the next renewal, or the write that would record the exit, gets "lease lost". That one
//! case is told apart from a task somebody took (`finished_by_command`): the command is
//! left running, nothing more is written, and its exit status is the answer.
//!
//! The command is a child in this process's own process group, with its terminal, so the
//! terminal's Ctrl-C and Ctrl-\ reach it directly: `SIGINT` and `SIGQUIT` are caught here
//! and dropped, and only `SIGTERM` and `SIGHUP` are passed on. A caught signal is back at
//! its default after `exec`, and the signal mask is cleared before anything starts, so the
//! command inherits neither.
//!
//! One thread renews, one forwards signals, and the main thread owns the child. Only the
//! main thread signals it, and only before it has reaped it, so a signal never goes to a pid
//! that another process has taken since.
//!
//! Standard output is the command's: everything here goes to stderr.

use std::ffi::OsString;
use std::fs::DirBuilder;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use jiff::SignedDuration;
use muster_api::{
    ActorView, BlockBody, ClaimBody, ClaimResponse, CloseBody, NextClaimBody, NoteBody, NoteView,
    ReleaseBody, RenewBody, RenewResponse, TaskDetail, TaskView,
};
use muster_core::{BlockedOn, ClaimToken, EventVerb, ExitCode, Lease, NoteKind, Outcome, TaskId};
use nix::sys::signal::{SigSet, Signal, kill};
use nix::unistd::Pid;
use signal_hook::consts::{SIGCHLD, SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use signal_hook::iterator::Signals;

use super::Context;
use super::shared;
use crate::cli::RunArgs;
use crate::config::Launch;
use crate::error::CliError;

/// What `MUSTER_LAUNCHER` says started the command, and what this process sends as its own
/// launcher.
const LAUNCHER: &str = "muster-run";

/// The lease when `--lease` is absent. It is always sent, so that the renewal's period is a
/// third of the lease the server gave.
const DEFAULT_LEASE: SignedDuration = SignedDuration::from_mins(15);

/// How long a command that lost its lease has between `SIGTERM` and `SIGKILL`.
const KILL_AFTER: Duration = Duration::from_secs(10);

/// How often the child is looked at when no signal says it changed: `SIGCHLD` normally
/// does.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// The most of a report file that is recorded. A request may be 4 MiB, and JSON can write
/// one byte as six.
const MAX_REPORT: usize = 512 * 1024;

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
}

impl RunError {
    fn exit_code(&self) -> ExitCode {
        match self {
            Self::NoAgent => ExitCode::BadInput,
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
/// command's own, not one of Muster's exit codes.
///
/// # Errors
/// What the claim fails with, and then nothing is started; exit 4 when someone else took the
/// task while the command ran; what recording its exit fails with.
pub fn run(ctx: Context, args: &RunArgs) -> Result<(), CliError> {
    match launch(ctx, args)? {
        0 => Ok(()),
        status => std::process::exit(i32::from(status)),
    }
}

/// Claims, runs and records, and the status to exit with.
fn launch(mut ctx: Context, args: &RunArgs) -> Result<u8, CliError> {
    if ctx.agent().name() == "human" {
        return Err(RunError::NoAgent.into());
    }
    // The command inherits this mask: std no longer clears it for a child.
    SigSet::empty()
        .thread_set_mask()
        .map_err(|e| RunError::Signals(e.into()))?;
    let run_id = new_run_id()?;
    ctx.client = ctx.client.with_launch(Launch {
        launcher: Some(LAUNCHER.to_owned()),
        run: Some(run_id.clone()),
    });
    // Before the claim, so a temporary directory that can't be written costs no claim.
    let mut report = ReportDir::create(&run_id)?;

    let lease = args
        .lease
        .unwrap_or_else(|| Lease::new(DEFAULT_LEASE).expect("15 minutes is a lease"));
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
    let started = start(&ctx, &args.command, &claimed, &run_id, &report.file());
    let (mut child, signals) = match started {
        Ok(started) => started,
        Err(e) => {
            give_back(&ctx, &claimed, &program, &e);
            return Err(e.into());
        }
    };
    let (status, claim) = supervise(&ctx, &claimed, lease, &mut child, signals)?;
    let ended = Ended::from(status);
    match claim {
        Claim::Held => {}
        Claim::Finished => return Ok(left_as_it_is(&claimed.task, ended, &program)),
        Claim::Lost(lost) => {
            report.keep_if_written();
            return Err(lost);
        }
    }
    let record = Record::plan(
        &program,
        ended,
        args.close_on_success,
        args.block_on,
        read_report(&report.file()),
    );
    match record.write(&ctx, &claimed.task, claimed.token.clone()) {
        Ok(did) => {
            say(format_args!(
                "{did} {} ({})",
                claimed.task,
                ended.describe(&program)
            ));
            Ok(ended.status())
        }
        // The command may have closed or blocked its task since the last renewal.
        Err(e) if e.exit_code() == ExitCode::LeaseLost && finished_by_command(&ctx, &claimed) => {
            Ok(left_as_it_is(&claimed.task, ended, &program))
        }
        Err(e) => {
            report.keep_if_written();
            Err(e)
        }
    }
}

/// Says that nothing was recorded because the command had finished its task itself, and
/// the status to exit with: the command's.
fn left_as_it_is(task: &TaskId, ended: Ended, program: &str) -> u8 {
    say(format_args!(
        "{program} closed or blocked {task} itself; nothing more to record ({})",
        ended.describe(program)
    ));
    ended.status()
}

/// Whether the command closed or blocked its task with the claim this run gave it: the
/// task's last `closed` or `blocked` event is this agent's, and it ended the claim of this
/// epoch. `--force` by another agent, a release and an expiry aren't, and neither is a
/// history that can't be read: the lease then counts as lost.
fn finished_by_command(ctx: &Context, claimed: &ClaimResponse) -> bool {
    let path = shared::task_path(&claimed.task, "");
    let query = [("events", "true".to_owned())];
    let Ok(detail) = shared::get::<TaskDetail>(ctx, &path, &query) else {
        return false;
    };
    let me = ActorView::Agent(ctx.agent().clone());
    detail
        .events
        .unwrap_or_default()
        .iter()
        .rev()
        .find(|e| matches!(e.verb.known(), Some(EventVerb::Closed | EventVerb::Blocked)))
        .is_some_and(|e| {
            let epoch = e.before.as_ref().and_then(|b| b.pointer("/claim/epoch"));
            e.actor == me
                && epoch.and_then(serde_json::Value::as_u64) == Some(claimed.epoch.get().into())
        })
}

/// One line on stderr. A terminal that has gone away is no reason to stop.
fn say(line: core::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "muster run: {line}");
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
    };
    shared::post(ctx, "/claims", &body)
}

/// Catches the signals, then starts the command with the claim in its environment: not
/// through a shell, and with this process's standard streams and process group.
fn start(
    ctx: &Context,
    command: &[OsString],
    claimed: &ClaimResponse,
    run_id: &str,
    report: &Path,
) -> Result<(Child, Signals), RunError> {
    // Caught before the command starts, so a `SIGTERM` that arrives meanwhile is passed to
    // it, not lost, and its `SIGCHLD` can't come too early.
    let signals =
        Signals::new([SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGCHLD]).map_err(RunError::Signals)?;
    let (program, arguments) = command.split_first().map_or_else(
        || (OsString::new(), &[][..]),
        |(first, rest)| (first.clone(), rest),
    );
    let child = Command::new(&program)
        .args(arguments)
        .env("MUSTER_AGENT", ctx.agent().name())
        .env("MUSTER_TASK", claimed.task.to_string())
        .env("MUSTER_TOKEN", claimed.token.expose())
        .env("MUSTER_PROJECT", claimed.task.project.to_string())
        .env("MUSTER_LAUNCHER", LAUNCHER)
        .env("MUSTER_RUN", run_id)
        .env("MUSTER_REPORT", report)
        .spawn()
        .map_err(|source| RunError::Start {
            program: program.to_string_lossy().into_owned(),
            source,
        })?;
    Ok((child, signals))
}

/// Releases a claim whose command never started, saying why. A release that fails is
/// printed: the lease then runs out as usual.
fn give_back(ctx: &Context, claimed: &ClaimResponse, program: &str, why: &RunError) {
    let mut note = format!("muster run couldn't start `{program}`: {why}");
    if let Some(source) = core::error::Error::source(why) {
        note = format!("{note}: {source}");
    }
    let record = Record::Release {
        note: Some(note),
        kind: NoteKind::Progress,
    };
    match record.write(ctx, &claimed.task, claimed.token.clone()) {
        Ok(did) => say(format_args!("{did} {}", claimed.task)),
        Err(e) => crate::print_problem(&e.problem(), ctx.output),
    }
}

/// What the main thread waits for besides the child itself.
enum Event {
    /// A signal this process caught.
    Signal(i32),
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
    claimed: &ClaimResponse,
    lease: Lease,
    child: &mut Child,
    mut signals: Signals,
) -> Result<(ExitStatus, Claim), CliError> {
    let (events, inbox) = mpsc::channel();
    let handle = signals.handle();
    let caught = events.clone();
    let forwarder = thread::spawn(move || {
        for signal in signals.forever() {
            if caught.send(Event::Signal(signal)).is_err() {
                break;
            }
        }
    });
    let ended = thread::scope(|scope| {
        let (stop, stopped) = mpsc::channel::<()>();
        scope.spawn(move || keep_renewing(ctx, claimed, lease, &stopped, &events));
        let ended = watch(child, &inbox);
        // The renewer leaves, after the request it may be in: none is in flight when the
        // exit is recorded.
        drop(stop);
        ended
    });
    handle.close();
    // It only forwards; nothing is lost if it panicked.
    let _ = forwarder.join();
    ended.map_err(|e| RunError::Wait(e).into())
}

/// Renews every third of the lease until `stopped`'s sender is dropped, or the claim is
/// over. A renewal that fails otherwise is tried again at the next turn.
fn keep_renewing(
    ctx: &Context,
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
    let mut next = Instant::now() + period;
    while let Err(RecvTimeoutError::Timeout) =
        stopped.recv_timeout(next.saturating_duration_since(Instant::now()))
    {
        next = Instant::now() + period;
        let Err(e) = shared::post::<_, RenewResponse>(ctx, &path, &body) else {
            continue;
        };
        match e.exit_code() {
            ExitCode::LeaseLost => {
                let event = if finished_by_command(ctx, claimed) {
                    Event::Finished
                } else {
                    Event::Lost(e)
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

/// Waits for the child. `SIGTERM` and `SIGHUP` are passed to it. A lost lease sends it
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
            Ok(Event::Signal(SIGTERM)) => send(child, Signal::SIGTERM),
            Ok(Event::Signal(SIGHUP)) => send(child, Signal::SIGHUP),
            // `SIGINT` and `SIGQUIT`: the terminal sent the command its own. `SIGCHLD`:
            // look again.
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

    /// Writes it with the claim's token, and what it did.
    fn write(
        self,
        ctx: &Context,
        task: &TaskId,
        token: ClaimToken,
    ) -> Result<&'static str, CliError> {
        let path = |rest| shared::task_path(task, rest);
        match self {
            Self::Close { report } => {
                let body = CloseBody {
                    token: Some(token),
                    force: false,
                    outcome: Outcome::Done,
                    report: Some(report),
                };
                shared::post::<_, TaskView>(ctx, &path("/close"), &body)?;
                Ok("closed")
            }
            Self::Release { note, kind } => {
                let body = ReleaseBody {
                    token,
                    note,
                    note_kind: kind,
                };
                shared::post::<_, TaskView>(ctx, &path("/release"), &body)?;
                Ok("released")
            }
            Self::Block { reason, report } => {
                let body = BlockBody {
                    token: Some(token),
                    force: false,
                    on: BlockedOn::Person,
                    reason,
                };
                shared::post::<_, TaskView>(ctx, &path("/block"), &body)?;
                // After the block, so nothing is written to a task that was taken.
                if let Some(text) = report {
                    let note = NoteBody {
                        kind: NoteKind::Report,
                        body: text,
                    };
                    shared::post::<_, NoteView>(ctx, &path("/notes"), &note)?;
                }
                Ok("blocked")
            }
        }
    }
}

/// The directory `MUSTER_REPORT` is in: new, of mode 700, and removed when this is dropped
/// unless it is [kept](Self::keep_if_written).
struct ReportDir {
    path: PathBuf,
    keep: bool,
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
        Ok(Self { path, keep: false })
    }

    /// The report file's path. The command makes the file, or doesn't.
    fn file(&self) -> PathBuf {
        self.path.join("report.md")
    }

    /// Keeps a report that couldn't be recorded, and says where it is.
    fn keep_if_written(&mut self) {
        if read_report(&self.file()).is_some() {
            self.keep = true;
            say(format_args!(
                "the report wasn't recorded; it is in {}",
                self.file().display()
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
    let read = || -> io::Result<Vec<u8>> {
        // Never through a symbolic link, which would record a file the command only named,
        // and without waiting: opening a FIFO would wait for a writer that never comes.
        // What was opened is then checked, so nothing can be swapped in after the check.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let mut bytes = Vec::new();
        file.take(MAX_REPORT as u64 + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    match read() {
        Ok(bytes) => report_text(&bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            say(format_args!("can't read the report file: {e}"));
            None
        }
    }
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
    fn a_run_id_is_16_lowercase_hex_digits_and_new_each_time() {
        let (a, b) = (new_run_id().unwrap(), new_run_id().unwrap());
        assert_eq!(a.len(), 16);
        assert!(a.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(a, b);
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
