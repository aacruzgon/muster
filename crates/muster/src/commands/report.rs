//! `muster report github`: waits for GitHub's results on the pull requests of a project's runs,
//! and reports them as evidence to the steps that name the checks (docs/ci-events.md).
//!
//! - `watcher` decides what to read and what follows from it. It never sleeps.
//! - `judge` says what a pull request's checks come to, as a pure function.
//! - `github` reads GitHub through `gh`, and holds the token.
//! - `streams` keeps `gh event listen` running for a few pull requests.
//! - `comments` relays what people write on the pull requests, if it is told to.
//!
//! This file puts them together: the loop, the thread that waits at the reporter's inbox, the
//! requests to `musterd`, the lock and the log. One channel brings every [`Wake`] to the loop.
//!
//! **Its requests are direct,** never through the connection helper, which would count against
//! this process's unit and end with it. While GitHub hasn't been read for 15 minutes they are
//! passive reads, so that the agent's `last_seen` means that the reporter works (`Presence`).

use std::collections::BTreeMap;
use std::fs::{DirBuilder, File, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use muster_api::{
    Growing, HistoryView, InboxPage, InboxPosition, MarkReadBody, NoteBody, NoteView,
    ProcedureView, RepoView, ReportStepBody, RunList, RunSummary, SubscribeBody, SubscriptionList,
    SubscriptionView, TaskView,
};
use muster_core::{ExitCode, InboxWait, NoticeKind, NoticeNumber, ProjectKey, TaskId};
use serde_json::json;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use self::comments::{Comments, ShownComment};
use self::github::{Gh, GithubError, Repository, Token, TokenError};
use self::streams::Streams;
use self::watcher::{Mode, Muster, Parts, Shown, TurnError, Unread, Watcher};
use super::shared::evidence::segment;
use super::shared::{self, Host, repo};
use super::{Context, Output};
use crate::cli::{ReportCommand, ReportGithubArgs};
use crate::client::{Client, Reads};
use crate::error::CliError;

pub mod comments;
pub mod github;
mod judge;
mod streams;
mod watcher;

/// How long the reporter counts as working after its last good read of GitHub.
const WORKING: Duration = Duration::from_mins(15);

/// How long wakes are gathered before the read that they share.
const SETTLE: Duration = Duration::from_secs(2);

/// The longest the loop waits at once, so that it soon sees that the machine slept.
const TICK: Duration = Duration::from_secs(15);

/// The longest pause between two tries at an inbox that can't be read.
const INBOX_PAUSE: Duration = Duration::from_secs(30);

/// What the reporter fails with besides a request.
#[derive(Debug, thiserror::Error)]
enum ReportError {
    #[error(
        "the reporter needs a name of its own, such as ci-reporter: give --agent, or set \
         MUSTER_AGENT (`human` is the person at the terminal)"
    )]
    Human,
    #[error(
        "MUSTER_TASK or MUSTER_TOKEN is set: a worker can't be the reporter, whose word on the \
         checks isn't the author's"
    )]
    Worker,
    #[error("no directory for the reporter's state: HOME and XDG_STATE_HOME are unset or relative")]
    NoState,
    #[error("can't use {}", path.display())]
    State {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("another reporter of this project runs on this machine: it holds {}", .0.display())]
    Running(PathBuf),
    #[error("project {0} maps no repository on GitHub: give --repo OWNER/NAME")]
    NoRepository(ProjectKey),
    #[error(
        "project {0} maps more than one repository on GitHub: say which with --repo OWNER/NAME"
    )]
    Repositories(ProjectKey),
    #[error(transparent)]
    Token(#[from] TokenError),
    #[error("can't set up signal handling")]
    Signals(#[source] io::Error),
    #[error(transparent)]
    Github(GithubError),
    /// `--once` and `--dry-run` did the rest.
    #[error("couldn't read {}", each(.0))]
    Unread(Vec<Unread>),
}

fn each(unread: &[Unread]) -> String {
    let each: Vec<_> = unread.iter().map(Unread::to_string).collect();
    each.join("; ")
}

impl ReportError {
    fn exit_code(&self) -> ExitCode {
        let refused = |one: &Unread| matches!(one.error, GithubError::Refused { .. });
        match self {
            Self::Unread(unread) if unread.iter().any(refused) => ExitCode::Unauthorized,
            Self::Unread(_)
            | Self::State { .. }
            | Self::Signals(_)
            | Self::Github(
                GithubError::Unreadable { .. } | GithubError::Query | GithubError::TooMany(_),
            ) => ExitCode::Internal,
            Self::Token(TokenError::File(e)) => e.exit_code(),
            Self::Token(TokenError::Owner(_))
            | Self::Github(GithubError::TokenRefused | GithubError::Refused { .. }) => {
                ExitCode::Unauthorized
            }
            Self::Github(
                GithubError::NoAnswer { .. }
                | GithubError::TimedOut
                | GithubError::Limited(_)
                | GithubError::Failed(_)
                | GithubError::Stopping,
            ) => ExitCode::Unreachable,
            _ => ExitCode::BadInput,
        }
    }
}

impl From<ReportError> for CliError {
    fn from(e: ReportError) -> Self {
        Self::command(e.exit_code(), e)
    }
}

impl From<TurnError> for CliError {
    fn from(e: TurnError) -> Self {
        match e {
            TurnError::Muster(e) => e,
            TurnError::Github(e) => ReportError::Github(e).into(),
        }
    }
}

/// A reason for the loop to look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wake {
    /// A notice arrived at the reporter's inbox.
    Notice,
    /// A pull request's stream printed something.
    Event {
        /// The pull request.
        pull: u64,
    },
    /// A pull request's stream ended.
    Ended {
        /// The pull request.
        pull: u64,
        /// Which of the children it was.
        number: u64,
    },
    /// The inbox couldn't be read.
    Inbox {
        /// Why.
        said: String,
    },
    /// The reporter is to end.
    Stop,
}

/// The time, and waiting for it: the process's own, or a test's.
pub trait Clock: Send + Sync {
    /// The wall clock, to compare with the times that GitHub and Muster give.
    fn now(&self) -> Timestamp;
    /// A clock that only runs forward, and not while the machine sleeps.
    fn steady(&self) -> Duration;
    /// Waits for the next wake, at most this long.
    fn wait(&self, wakes: &Receiver<Wake>, at_most: Duration) -> Option<Wake>;
}

/// The process's clocks.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock(Instant);

impl Default for SystemClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }

    fn steady(&self) -> Duration {
        self.0.elapsed()
    }

    fn wait(&self, wakes: &Receiver<Wake>, at_most: Duration) -> Option<Wake> {
        match wakes.recv_timeout(at_most) {
            Ok(wake) => Some(wake),
            Err(RecvTimeoutError::Timeout) => None,
            // The loop holds a sender itself, so this can't be. It would spin, so end it.
            Err(RecvTimeoutError::Disconnected) => Some(Wake::Stop),
        }
    }
}

/// Whether the reporter works: its last good read of GitHub is under 15 minutes old. Until the
/// first, and again after 15 minutes without one, it is away, and then sends nothing but passive
/// reads, so that Muster doesn't take it for a reporter that works.
#[derive(Debug, Default)]
struct Presence {
    /// Both clocks at the last good read: the steady one stands still while the machine sleeps.
    last: Mutex<Option<(Timestamp, Duration)>>,
    /// Always away: with `--dry-run`, which is to leave no trace.
    never: bool,
}

impl Presence {
    /// GitHub was read.
    fn read(&self, clock: &dyn Clock) {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((clock.now(), clock.steady()));
    }

    /// What was read is of no account any more.
    fn away(&self) {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// How long the reporter still counts as working; nothing if it doesn't.
    fn left(&self, clock: &dyn Clock) -> Duration {
        let last = *self.last.lock().unwrap_or_else(PoisonError::into_inner);
        let Some((wall, steady)) = last.filter(|_| !self.never) else {
            return Duration::ZERO;
        };
        let by_wall = Duration::try_from(clock.now().duration_since(wall)).unwrap_or_default();
        let age = clock.steady().saturating_sub(steady).max(by_wall);
        WORKING.saturating_sub(age)
    }

    fn working(&self, clock: &dyn Clock) -> bool {
        !self.left(clock).is_zero()
    }
}

/// The log: JSON lines, each with its time, and never with the token.
struct Log {
    out: Mutex<Box<dyn Write + Send>>,
    clock: Arc<dyn Clock>,
    secret: Option<String>,
}

impl Log {
    fn say(&self, mut line: serde_json::Value) {
        line["at"] = json!(self.clock.now());
        let mut text = line.to_string();
        if let Some(secret) = &self.secret {
            text = text.replace(secret.as_str(), "***");
        }
        let mut out = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        // Nothing to do if the log itself is gone.
        let _ = writeln!(out, "{text}").and_then(|()| out.flush());
    }

    /// The last line that a child printed, fit for the log.
    fn line(&self, output: &[u8]) -> String {
        github::last_line(output, self.secret.as_deref())
    }
}

/// What the reporter runs in: the process, or a test.
pub struct Surroundings {
    /// `gh`, looked up in `PATH` if it is a bare name.
    pub gh: PathBuf,
    /// The time.
    pub clock: Arc<dyn Clock>,
    /// Where the log goes.
    pub log: Box<dyn Write + Send>,
    /// Whether `SIGINT` and `SIGTERM` end the reporter instead of the process.
    pub signals: bool,
    /// How long a request waits at the inbox, at most `musterd`'s 60 seconds.
    pub poll: Duration,
}

impl core::fmt::Debug for Surroundings {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Surroundings")
            .field("gh", &self.gh)
            .field("signals", &self.signals)
            .finish_non_exhaustive()
    }
}

impl Default for Surroundings {
    fn default() -> Self {
        Self {
            gh: "gh".into(),
            clock: Arc::new(SystemClock::default()),
            log: Box::new(io::stderr()),
            signals: true,
            poll: Duration::try_from(InboxWait::MAX).unwrap_or(Duration::from_mins(1)),
        }
    }
}

/// Runs the command.
///
/// # Errors
/// Exit 1 for a caller that can't be the reporter, a second reporter or a project without a
/// repository; exit 8 for a token file that can't be used. With `--once` and `--dry-run`, what
/// the first read that failed failed with: exit 8 when GitHub refuses the token, 6 when it
/// doesn't answer.
pub fn run(ctx: Context, command: &ReportCommand) -> Result<(), CliError> {
    let ReportCommand::Github(args) = command;
    let ctx = direct(ctx);
    shared::with_process(&ctx, |host| {
        execute(&ctx, args, host, Surroundings::default())
    })
}

/// `ctx` with a client that has a connection of its own, and leaves no trace until GitHub has
/// been read.
#[must_use]
pub fn direct(ctx: Context) -> Context {
    Context {
        // `waiting` never goes through the helper.
        client: ctx
            .client
            .waiting(Duration::ZERO)
            .with_reads(Reads::Passive),
        ..ctx
    }
}

/// Runs `muster report github` in `around`, with the [`direct`] context.
///
/// # Errors
/// As [`run`].
pub fn execute(
    ctx: &Context,
    args: &ReportGithubArgs,
    host: &mut Host<'_>,
    around: Surroundings,
) -> Result<(), CliError> {
    if ctx.agent().name() == crate::config::HUMAN {
        return Err(ReportError::Human.into());
    }
    if ctx.env_claim().is_set() {
        return Err(ReportError::Worker.into());
    }
    let token = args
        .token_file
        .as_deref()
        .map(Token::read)
        .transpose()
        .map_err(ReportError::Token)?;
    let project = shared::project(ctx, host)?;
    let repository = repository(ctx, args, host, &project)?;
    let state = ctx.environment.state_dir().ok_or(ReportError::NoState)?;
    let state = state.join("report-github");
    let config = state.join("gh");
    make_private(&config)?;
    // `--dry-run` is safe beside a running reporter.
    let _lock = (!args.dry_run)
        .then(|| take_lock(&state.join(format!("{project}.lock"))))
        .transpose()?;

    let stop = Arc::new(AtomicBool::new(false));
    let (wakes, inbox) = mpsc::channel();
    if around.signals {
        catch(&stop, &wakes)?;
    }
    let clock = around.clock;
    let once = args.once || args.dry_run;
    let log = Log {
        // One reading prints what it found, or fails with what stopped it: a log says no more.
        out: Mutex::new(if once {
            Box::new(io::sink())
        } else {
            around.log
        }),
        clock: Arc::clone(&clock),
        secret: token.as_ref().map(|t| t.expose().to_owned()),
    };
    let presence = Arc::new(Presence {
        never: args.dry_run,
        ..Presence::default()
    });
    let mode = if args.dry_run {
        Mode::Say
    } else {
        Mode::Report
    };
    let kept = state.join(format!("{project}.pulls.json"));
    let comments = relayed(args, &repository, kept, mode);
    let mut gh = Gh::new(around.gh, repository, token, config, Arc::clone(&stop));
    if comments.is_some() {
        gh = gh.with_reviews();
    }
    let server = Server {
        passive: ctx.client.waiting(Duration::ZERO),
        working: ctx
            .client
            .waiting(Duration::ZERO)
            .with_reads(Reads::Recorded),
        project,
        presence: Arc::clone(&presence),
        clock: Arc::clone(&clock),
    };
    let streams = (!once).then(|| Streams::new(Box::new(|pull| gh.listen(pull)), wakes.clone()));
    let mut watcher = Watcher::new(Parts {
        muster: &server,
        github: &gh,
        repository: gh.repository().to_string(),
        mode,
        clock: &*clock,
        log: &log,
        presence: &presence,
        streams,
        comments,
    });
    if once {
        let (found, read) = read_once(&mut watcher, &*clock, &inbox, args.dry_run);
        // What was reported stays reported, so it is printed whatever failed after it. With
        // nothing but a failure there is nothing to print, not even that no run waits.
        if !found.is_empty() || read.is_ok() {
            print(ctx.output, host, gh.repository(), args.dry_run, &found)?;
        }
        return read;
    }
    log.say(json!({
        "event": "started", "project": server.project, "repository": gh.repository().to_string(),
    }));
    let reader = Inbox {
        passive: server.passive.waiting(Duration::ZERO),
        working: server.working.waiting(Duration::ZERO),
        presence: Arc::clone(&presence),
        clock: Arc::clone(&clock),
        stop: Arc::clone(&stop),
        wakes,
        poll: around.poll,
    };
    // Not waited for at the end: it may be in a long poll, and has nothing to finish.
    thread::spawn(move || reader.run());
    keep_watching(&mut watcher, &*clock, &inbox);
    stop.store(true, Ordering::SeqCst);
    log.say(json!({"event": "stopped"}));
    Ok(())
}

/// The comments to relay, if the command says to.
fn relayed(
    args: &ReportGithubArgs,
    repository: &Repository,
    kept: PathBuf,
    mode: Mode,
) -> Option<Comments> {
    let settings = comments::Settings {
        since: args.comments_since?,
        agents: args.agent_logins.clone(),
        pulls: repository.pulls(),
        kept,
        mode,
    };
    Some(Comments::new(settings))
}

/// Reads and reports until it is told to stop.
fn keep_watching<M: Muster, G: github::Forge>(
    watcher: &mut Watcher<'_, M, G>,
    clock: &dyn Clock,
    wakes: &Receiver<Wake>,
) {
    loop {
        // What failed is logged, and is due again after a pause.
        let _ = watcher.turn();
        let left = watcher.next_due().saturating_sub(clock.steady());
        let Some(wake) = clock.wait(wakes, left.min(TICK)) else {
            continue;
        };
        // Wakes come in bursts, as when `gh` attaches or two workflows end together.
        let settled = clock.steady() + SETTLE;
        let mut next = Some(wake);
        while let Some(wake) = next {
            if wake == Wake::Stop {
                return;
            }
            watcher.take(&wake);
            let left = settled.saturating_sub(clock.steady());
            next = (!left.is_zero()).then(|| clock.wait(wakes, left)).flatten();
        }
    }
}

/// One reading, and a second one of what needs two: what was found and reported, and what failed.
/// A pull request that GitHub wouldn't show keeps none of the others from it.
fn read_once<M: Muster, G: github::Forge>(
    watcher: &mut Watcher<'_, M, G>,
    clock: &dyn Clock,
    wakes: &Receiver<Wake>,
    dry_run: bool,
) -> (Found, Result<(), CliError>) {
    let mut found = BTreeMap::new();
    let read = read_into(&mut found, watcher, clock, wakes, dry_run).and_then(|()| {
        let unread = watcher.take_unread();
        if unread.is_empty() {
            Ok(())
        } else {
            Err(ReportError::Unread(unread).into())
        }
    });
    let found = Found {
        runs: found.into_values().collect(),
        comments: watcher.shown_comments(),
    };
    (found, read)
}

/// [`read_once`], up to the first failure that is about more than one pull request.
fn read_into<M: Muster, G: github::Forge>(
    found: &mut BTreeMap<TaskId, Shown>,
    watcher: &mut Watcher<'_, M, G>,
    clock: &dyn Clock,
    wakes: &Receiver<Wake>,
    dry_run: bool,
) -> Result<(), CliError> {
    /// A run that keeps moving is left as it is: the next `--once` finds it.
    const READS: usize = 5;
    for _ in 0..READS {
        let turned = watcher.turn();
        for shown in watcher.shown() {
            let reported = found
                .get(&shown.task)
                .is_some_and(|had| had.report != "nothing" && shown.report == "nothing");
            if !reported {
                found.insert(shown.task.clone(), shown);
            }
        }
        turned?;
        let Some(at) = watcher.brief().filter(|_| !dry_run) else {
            break;
        };
        while clock.steady() < at {
            if clock.wait(wakes, at.saturating_sub(clock.steady())) == Some(Wake::Stop) {
                return Err(ReportError::Github(GithubError::Stopping).into());
            }
        }
    }
    Ok(())
}

/// What `--once` and `--dry-run` found.
struct Found {
    runs: Vec<Shown>,
    /// The new comments, if they are relayed.
    comments: Option<Vec<ShownComment>>,
}

impl Found {
    fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.comments.as_ref().is_none_or(Vec::is_empty)
    }
}

/// Prints what `--once` and `--dry-run` found.
fn print(
    output: Output,
    host: &mut Host<'_>,
    repository: &Repository,
    dry_run: bool,
    found: &Found,
) -> Result<(), CliError> {
    let runs = &found.runs;
    let mut document = json!({
        "repository": repository.to_string(), "dry_run": dry_run, "runs": runs,
    });
    if let Some(comments) = &found.comments {
        document["comments"] = json!(comments);
    }
    host.emit(output, &document, |out| {
        if runs.is_empty() {
            writeln!(out, "no run waits for {repository}")?;
        }
        for run in runs {
            writeln!(
                out,
                "{} at {}: pull request #{}, head {}, {}",
                run.task, run.step, run.pull_request, run.head, run.merge
            )?;
            for check in &run.checks {
                writeln!(out, "  {}: {}, {}", check.name, check.state, check.detail)?;
            }
            let will = if dry_run { "would report" } else { "reported" };
            write!(out, "  {will}: {}", run.report)?;
            match &run.detail {
                Some(detail) => writeln!(out, " ({detail})")?,
                None => writeln!(out)?,
            }
        }
        let comments = found.comments.iter().flatten();
        for ShownComment {
            task,
            pull_request,
            comment,
            at,
            sorted,
        } in comments
        {
            writeln!(
                out,
                "{task}, pull request #{pull_request}: {comment} of {at}: {sorted}"
            )?;
        }
        Ok(())
    })
}

/// The repository: `--repo`, or the one that the project maps on GitHub.
fn repository(
    ctx: &Context,
    args: &ReportGithubArgs,
    host: &Host<'_>,
    project: &ProjectKey,
) -> Result<Repository, CliError> {
    if let Some(repository) = &args.repo {
        return Ok(repository.clone());
    }
    let projects = repo::projects(ctx, host, Timestamp::now())?;
    let mut mapped = projects
        .iter()
        .filter(|p| p.key == *project)
        .flat_map(|p| &p.repos)
        .filter_map(|r| match r {
            RepoView::Remote { url } => url.canonical().strip_prefix("github.com/"),
            RepoView::Path { .. } => None,
        })
        .filter_map(|path| path.parse::<Repository>().ok());
    match (mapped.next(), mapped.next()) {
        (Some(one), None) => Ok(one),
        (None, _) => Err(ReportError::NoRepository(project.clone()).into()),
        (Some(_), Some(_)) => Err(ReportError::Repositories(project.clone()).into()),
    }
}

/// Makes the directory, for this user alone, if it isn't there.
fn make_private(path: &Path) -> Result<(), ReportError> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|source| ReportError::State {
            path: path.to_owned(),
            source,
        })
}

/// Takes the lock that makes this the project's one reporter on this machine, for as long as the
/// file is open. The file is never removed: the next one would then lock another.
fn take_lock(path: &Path) -> Result<File, ReportError> {
    let failed = |source| ReportError::State {
        path: path.to_owned(),
        source,
    };
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(failed)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(ReportError::Running(path.to_owned())),
        Err(TryLockError::Error(source)) => Err(failed(source)),
    }
}

/// Turns `SIGINT` and `SIGTERM` into the end of the loop, and of a `gh` that it waits for.
fn catch(stop: &Arc<AtomicBool>, wakes: &Sender<Wake>) -> Result<(), ReportError> {
    let mut signals = Signals::new([SIGINT, SIGTERM]).map_err(ReportError::Signals)?;
    let (stop, wakes) = (Arc::clone(stop), wakes.clone());
    thread::spawn(move || {
        for _ in signals.forever() {
            stop.store(true, Ordering::SeqCst);
            if wakes.send(Wake::Stop).is_err() {
                break;
            }
        }
    });
    Ok(())
}

/// `musterd`, for one project.
struct Server {
    /// Its reads leave the agent as it was.
    passive: Client,
    working: Client,
    project: ProjectKey,
    presence: Arc<Presence>,
    clock: Arc<dyn Clock>,
}

impl Server {
    fn client(&self) -> &Client {
        if self.presence.working(&*self.clock) {
            &self.working
        } else {
            &self.passive
        }
    }
}

impl Muster for Server {
    fn runs(&self) -> Result<Vec<RunSummary>, CliError> {
        let query = [("project", self.project.as_str())];
        let list: RunList = self.client().read("/runs", &query)?;
        Ok(list.runs)
    }

    fn task(&self, id: &TaskId) -> Result<TaskView, CliError> {
        Ok(self.client().task_detail(id, false, false)?.task)
    }

    fn history(&self, id: &TaskId) -> Result<Vec<HistoryView>, CliError> {
        let detail = self.client().task_detail(id, false, true)?;
        Ok(detail.events.unwrap_or_default())
    }

    fn definition(&self, name: &str, version: u32) -> Result<ProcedureView, CliError> {
        let path = format!("/projects/{}/procedures/{}", self.project, segment(name));
        let version = version.to_string();
        Ok(self.client().read(&path, &[("version", &version)])?)
    }

    fn report(&self, id: &TaskId, step: &str, body: &ReportStepBody) -> Result<(), CliError> {
        let path = shared::task_path(id, &format!("/procedure/steps/{}", segment(step)));
        let _: TaskView = self.working.write(muster_api::Method::Post, &path, body)?;
        Ok(())
    }

    fn subscribe(&self) -> Result<(), CliError> {
        let body = SubscribeBody {
            project: Some(self.project.clone()),
            notices: [NoticeKind::Step].into(),
            expires_at: None,
            // Beside any kinds that somebody gave this agent.
            add: true,
        };
        let _: SubscriptionView =
            self.working
                .write(muster_api::Method::Post, "/subscriptions", &body)?;
        Ok(())
    }

    fn is_subscribed(&self) -> Result<bool, CliError> {
        let list: SubscriptionList = self.client().read("/subscriptions", &[])?;
        Ok(brings_steps(&list, &self.project))
    }

    fn notes(&self, id: &TaskId) -> Result<Vec<NoteView>, CliError> {
        let detail = self.client().task_detail(id, true, false)?;
        Ok(detail.notes.unwrap_or_default())
    }

    fn note(&self, id: &TaskId, note: &NoteBody) -> Result<(), CliError> {
        let path = shared::task_path(id, "/notes");
        let _: NoteView = self.working.write(muster_api::Method::Post, &path, note)?;
        Ok(())
    }
}

/// Whether one of the agent's live subscriptions brings the project's `step` notices: its own, or
/// one to every project. Somebody may have replaced its kinds instead of removing it.
fn brings_steps(list: &SubscriptionList, project: &ProjectKey) -> bool {
    list.subscriptions.iter().any(|s| {
        s.project.as_ref().is_none_or(|p| p == project)
            && s.notices.contains(&Growing::Known(NoticeKind::Step))
    })
}

/// The thread that waits at the reporter's inbox.
struct Inbox {
    passive: Client,
    working: Client,
    presence: Arc<Presence>,
    clock: Arc<dyn Clock>,
    stop: Arc<AtomicBool>,
    wakes: Sender<Wake>,
    /// How long a request waits for a notice.
    poll: Duration,
}

impl Inbox {
    fn run(self) {
        // The last notice that was taken but not marked read, which only a write can do.
        let mut unmarked: Option<NoticeNumber> = None;
        let mut pause = Duration::from_secs(1);
        while !self.stop.load(Ordering::SeqCst) {
            match self.look(&mut unmarked) {
                Ok(false) => pause = Duration::from_secs(1),
                Ok(true) => {
                    pause = Duration::from_secs(1);
                    if self.wakes.send(Wake::Notice).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let said = e.problem().detail().to_owned();
                    if self.wakes.send(Wake::Inbox { said }).is_err() {
                        return;
                    }
                    thread::sleep(pause);
                    pause = (pause * 2).min(INBOX_PAUSE);
                }
            }
        }
    }

    /// Waits for notices once, and says whether there were any. While the reporter is away the
    /// request is passive, and `after` keeps its place.
    fn look(&self, unmarked: &mut Option<NoticeNumber>) -> Result<bool, CliError> {
        let mut left = self.presence.left(&*self.clock);
        if !left.is_zero()
            && let Some(through) = *unmarked
        {
            self.mark(through)?;
            *unmarked = None;
            left = self.presence.left(&*self.clock);
        }
        let (client, wait) = if left.is_zero() {
            (&self.passive, self.poll)
        } else {
            // No longer than it counts as working, so that no try of this request is later.
            (
                &self.working,
                self.poll.min(left).max(Duration::from_secs(1)),
            )
        };
        let text = format!("{}s", wait.as_secs());
        let after = unmarked.map(|n| n.to_string());
        let mut query = vec![("wait", text.as_str())];
        query.extend(after.as_deref().map(|n| ("after", n)));
        let page: InboxPage = client.waiting(wait).read("/inbox", &query)?;
        let Some(last) = page.notices.last() else {
            return Ok(false);
        };
        *unmarked = Some(last.number);
        Ok(true)
    }

    fn mark(&self, through: NoticeNumber) -> Result<(), CliError> {
        let _: InboxPosition = self.working.write(
            muster_api::Method::Post,
            "/inbox/read",
            &MarkReadBody { through },
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
