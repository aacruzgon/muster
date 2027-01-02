//! What the reporter does at each wake: it reads the runs, then GitHub, judges, reads both again
//! and reports (docs/ci-events.md, "What it reports, and when" and "Repeats and order").
//!
//! It starts no thread and never sleeps: [`Watcher::turn`] does what is due by the
//! [`Clock`](super::Clock), and [`Watcher::next_due`] says when something will be. Muster and
//! GitHub are traits, so the tests put a world of their own between any two reads.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_api::{
    Growing, HistoryView, NoteBody, NoteView, ProcedureView, ReportOutcome, ReportStepBody,
    RunSummary, TaskView,
};
use muster_core::{Evidence, EvidenceKind, EvidenceValue, TaskId};
use serde::Serialize;
use serde_json::json;

use super::comments::{self, Comments, ShownComment, With};
use super::github::{Attempts, Forge, GithubError, Mergeable, Pull, Until};
use super::judge::{self, Attempted, Snapshot, State, Verdict, WorkflowRun};
use super::streams::{self, Streams};
use super::{Clock, Log, Presence, Wake};
use crate::error::CliError;

/// How often everything is read, whatever the events say.
pub(super) const SWEEP: Duration = Duration::from_mins(10);

/// How often a pull request without a live stream is read.
pub(super) const WITHOUT_STREAM: Duration = Duration::from_mins(2);

/// How long after the first the second read is that a new head or a conflict needs.
pub(super) const SECOND_READ: Duration = Duration::from_secs(30);

/// How often Muster is asked whether the subscription is still there: nothing says that it was
/// removed.
const SUBSCRIPTION_LOOK: Duration = Duration::from_mins(1);

/// How long a check that stopped, or a conflict that keeps the checks from starting, is left
/// for somebody to do something about it.
const PATIENCE: SignedDuration = SignedDuration::from_mins(10);

/// The pause before a judgement that was overtaken is made again.
const OVERTAKEN: Duration = Duration::from_secs(2);

/// The pauses after reads that failed in a row.
const AFTER_FAILURE: [Duration; 5] = [
    Duration::from_secs(30),
    Duration::from_mins(1),
    Duration::from_mins(2),
    Duration::from_mins(4),
    Duration::from_mins(5),
];

/// The longest wait that GitHub's word is taken for. Its limits are renewed every hour, so a
/// longer one is a mistake, and the next answer says again how long.
const LONGEST: Duration = Duration::from_hours(1);

/// How far the wall clock may run ahead of the steady one between two turns before the machine
/// is taken to have slept.
const SLEPT: SignedDuration = SignedDuration::from_secs(20);

/// What is asked of Muster: `musterd`, and a world of their own in the tests.
pub(super) trait Muster {
    /// The project's live runs.
    fn runs(&self) -> Result<Vec<RunSummary>, CliError>;
    /// A task, with its run.
    fn task(&self, id: &TaskId) -> Result<TaskView, CliError>;
    /// A task's history, oldest first.
    fn history(&self, id: &TaskId) -> Result<Vec<HistoryView>, CliError>;
    /// A version of a procedure.
    fn definition(&self, name: &str, version: u32) -> Result<ProcedureView, CliError>;
    /// Reports on a run's step.
    fn report(&self, id: &TaskId, step: &str, body: &ReportStepBody) -> Result<(), CliError>;
    /// Subscribes to the project's `step` notices.
    fn subscribe(&self) -> Result<(), CliError>;
    /// Whether a live subscription brings the project's `step` notices.
    fn is_subscribed(&self) -> Result<bool, CliError>;
    /// A task's notes, oldest first, those from outside without their text.
    fn notes(&self, id: &TaskId) -> Result<Vec<NoteView>, CliError>;
    /// Adds a note to a task, if it has none of the same source.
    fn note(&self, id: &TaskId, note: &NoteBody) -> Result<(), CliError>;
}

/// Whether to report what is found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Report,
    /// `--dry-run`: only say what would be reported.
    Say,
}

/// Why a turn couldn't read or report everything.
#[derive(Debug, thiserror::Error)]
pub(super) enum TurnError {
    #[error(transparent)]
    Muster(#[from] CliError),
    #[error(transparent)]
    Github(#[from] GithubError),
}

/// What a run needs of GitHub: its place, and what its definition says of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Watch {
    procedure: String,
    version: u32,
    step: String,
    round: u32,
    since: Timestamp,
    /// The definition's name for the head.
    head_field: String,
    head: String,
    heads: BTreeSet<String>,
    /// The pull request's number.
    pull: u64,
    /// The required checks, while the run is at the step that names them.
    checks: Option<Vec<String>>,
    /// Whether a failure of the step goes back to a `work` step.
    to_work: bool,
}

impl Watch {
    /// What to watch of `task`'s run, if anything (docs/ci-events.md, "Which pull requests it
    /// watches"): it is at a `check` step that names `checks` or past one, it has a head, and an
    /// earlier step's evidence has a `pr` that is declared an `int`.
    pub(super) fn of(task: &TaskView, definition: &ProcedureView) -> Option<Self> {
        let run = task.procedure.as_ref().filter(|run| run.ended.is_none())?;
        let steps = &definition.definition.step;
        let mut path = Vec::new();
        let mut at = steps.first();
        while let Some(step) = at.filter(|_| path.len() < steps.len()) {
            path.push(step);
            if step.name == run.step {
                break;
            }
            at = step
                .next
                .as_ref()
                .and_then(|next| steps.iter().find(|s| s.name == *next));
        }
        let (current, earlier) = path.split_last().filter(|(s, _)| s.name == run.step)?;
        let names = |step: &muster_api::StepView| {
            step.checks
                .clone()
                .filter(|_| step.kind == Growing::Known(muster_core::StepKind::Check))
        };
        if !path.iter().any(|step| names(step).is_some()) {
            return None;
        }
        let pull = earlier.iter().rev().find_map(|step| {
            let declared = step.evidence.get("pr")?;
            let given = run.evidence.get(&step.name)?.fields.get("pr")?;
            match (declared, given) {
                (Growing::Known(EvidenceKind::Int), EvidenceValue::Int(n)) => {
                    u64::try_from(*n).ok().filter(|n| *n > 0)
                }
                _ => None,
            }
        })?;
        let back = current.on_fail.as_ref();
        let to_work = steps.iter().any(|step| {
            Some(&step.name) == back && step.kind == Growing::Known(muster_core::StepKind::Work)
        });
        Some(Self {
            to_work,
            procedure: run.name.clone(),
            version: run.version,
            step: run.step.clone(),
            round: run.round,
            since: run.since,
            head_field: definition.definition.head.clone()?,
            head: run.head.clone()?,
            heads: run.heads.clone(),
            pull,
            checks: names(current),
        })
    }

    /// Whether the run is where `other` found it: the same step, round and head.
    fn is_where(&self, other: &Self) -> bool {
        let of = |w: &Self| (w.version, w.round, w.since);
        of(self) == of(other)
            && self.procedure == other.procedure
            && self.step == other.step
            && self.head == other.head
    }
}

/// A live run, watched or not.
#[derive(Debug)]
struct Entry {
    /// Its line on the board when it was last read.
    place: RunSummary,
    watch: Option<Watch>,
    /// When it was last read, by the steady clock.
    read: Option<Duration>,
    /// A time to read it at besides the regular one.
    at: Option<Duration>,
    /// That this time ends the wait between two reads that have to agree, or for a judgement
    /// that was overtaken: `--once` waits for it.
    brief: bool,
    /// The pull request's head, if it isn't the run's, and when it was first read.
    moved: Option<(String, Duration)>,
    /// When a conflict without any checks was first read, with nothing else read since.
    conflict: Option<Duration>,
    /// Whether its pull request may have checks to wait for: open, and not from a fork.
    ours: bool,
    /// What was logged of it once, so it isn't at every read.
    told: Option<&'static str>,
    shown: Option<Shown>,
    /// It isn't read before this but by the sweep: GitHub wouldn't say something of this one.
    hold: Option<Duration>,
    /// How many times in a row that was so.
    failures: usize,
    /// What GitHub said the last time, if its last read failed.
    unread: Option<GithubError>,
}

impl Entry {
    const fn new(place: RunSummary) -> Self {
        Self {
            place,
            watch: None,
            read: None,
            at: None,
            brief: false,
            moved: None,
            conflict: None,
            ours: false,
            told: None,
            shown: None,
            hold: None,
            failures: 0,
            unread: None,
        }
    }

    /// Has it read at `at`, if nothing has it read sooner.
    fn read_at(&mut self, at: Duration) {
        self.at = Some(self.at.map_or(at, |had| had.min(at)));
    }

    /// Has it read again at `at`, which `--once` waits for.
    fn read_again(&mut self, at: Duration) {
        self.read_at(at);
        self.brief = true;
    }
}

/// A watched run, as `--once` and `--dry-run` print it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Shown {
    pub(super) task: TaskId,
    pub(super) step: String,
    pub(super) pull_request: u64,
    /// The run's head.
    pub(super) head: String,
    /// What GitHub says of merging it: `mergeable`, `conflicting` or `unknown`.
    pub(super) merge: &'static str,
    /// Each required check, while the run waits for them.
    pub(super) checks: Vec<ShownCheck>,
    /// What was reported, or would be: `nothing`, `pass`, `fail` or `head`.
    pub(super) report: &'static str,
    /// The failure's reason, the new head, or why nothing is reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) detail: Option<String>,
}

/// A required check, as [`Shown`] has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ShownCheck {
    pub(super) name: String,
    /// `green`, `red`, `stopped` or `pending`.
    pub(super) state: &'static str,
    pub(super) detail: String,
}

/// What to report of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Finding {
    Pass,
    Fail(String),
    Head(String),
}

impl Finding {
    const fn name(&self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail(_) => "fail",
            Self::Head(_) => "head",
        }
    }

    fn detail(&self) -> Option<&str> {
        match self {
            Self::Pass => None,
            Self::Fail(text) | Self::Head(text) => Some(text),
        }
    }
}

/// The results that a step was failed on, when that sent the run to a step that isn't work.
#[derive(Debug)]
struct Failed {
    head: String,
    runs: Vec<WorkflowRun>,
}

/// A pull request that GitHub wouldn't show, or not in a way that can be read.
#[derive(Debug)]
pub(super) struct Unread {
    task: TaskId,
    pull: u64,
    pub(super) error: GithubError,
}

impl Unread {
    pub(super) fn new(task: &TaskId, pull: u64, error: GithubError) -> Self {
        Self {
            task: task.clone(),
            pull,
            error,
        }
    }
}

impl core::fmt::Display for Unread {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Self { task, pull, error } = self;
        write!(f, "pull request #{pull} ({task}): {}", said(error))
    }
}

/// The subscription to the project's `step` notices, as far as the reporter knows.
#[derive(Debug, Default)]
struct Subscription {
    /// Whether it was there when Muster last said.
    there: bool,
    /// When to ask for it again, or to make it, by the steady clock.
    at: Duration,
    /// How many of these requests in a row have failed.
    failures: usize,
}

/// The reporter's memory between two wakes. All of it can be lost: the next reads say it again.
pub(super) struct Watcher<'a, M, G> {
    muster: &'a M,
    github: &'a G,
    /// The repository, `owner/name`.
    repository: String,
    mode: Mode,
    clock: &'a dyn Clock,
    log: &'a Log,
    presence: &'a Presence,
    streams: Option<Streams<'a>>,
    entries: BTreeMap<TaskId, Entry>,
    definitions: BTreeMap<(String, u32), ProcedureView>,
    /// By task and step.
    failed_on: BTreeMap<(TaskId, String), Failed>,
    /// When to read the board and everything on it.
    sweep: Duration,
    /// Whether the board has changed, as a notice says.
    board: bool,
    /// Nothing is read before this: a read failed, or GitHub asked to wait.
    hold: Option<Duration>,
    /// How many turns in a row have failed.
    failures: usize,
    subscription: Subscription,
    /// Both clocks at the last turn.
    last: (Timestamp, Duration),
    /// People's comments, if they are to be relayed.
    comments: Option<Comments>,
}

impl<M, G> core::fmt::Debug for Watcher<'_, M, G> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Watcher")
            .field("entries", &self.entries)
            .finish_non_exhaustive()
    }
}

/// What a [`Watcher`] works with.
pub(super) struct Parts<'a, M, G> {
    pub(super) muster: &'a M,
    pub(super) github: &'a G,
    pub(super) repository: String,
    pub(super) mode: Mode,
    pub(super) clock: &'a dyn Clock,
    pub(super) log: &'a Log,
    pub(super) presence: &'a Presence,
    pub(super) streams: Option<Streams<'a>>,
    pub(super) comments: Option<Comments>,
}

impl<'a, M: Muster, G: Forge> Watcher<'a, M, G> {
    pub(super) fn new(parts: Parts<'a, M, G>) -> Self {
        let now = (parts.clock.now(), parts.clock.steady());
        Self {
            muster: parts.muster,
            github: parts.github,
            repository: parts.repository,
            mode: parts.mode,
            clock: parts.clock,
            log: parts.log,
            presence: parts.presence,
            streams: parts.streams,
            entries: BTreeMap::new(),
            definitions: BTreeMap::new(),
            failed_on: BTreeMap::new(),
            sweep: now.1,
            board: true,
            hold: None,
            failures: 0,
            subscription: Subscription::default(),
            last: now,
            comments: parts.comments,
        }
    }

    /// Takes a wake in: what it is about is due now.
    pub(super) fn take(&mut self, wake: &Wake) {
        let now = self.clock.steady();
        match wake {
            Wake::Notice => {
                self.log.say(json!({"event": "wake", "by": "notice"}));
                self.board = true;
            }
            Wake::Event { pull } => {
                self.log
                    .say(json!({"event": "wake", "by": "github", "pull_request": pull}));
                if let Some(streams) = &self.streams {
                    streams.taken(*pull);
                }
                for entry in self.entries.values_mut() {
                    if entry.watch.as_ref().is_some_and(|w| w.pull == *pull) {
                        entry.read_at(now);
                    }
                }
                // It may have been a review.
                if let Some(comments) = &mut self.comments {
                    comments.due = now;
                }
            }
            Wake::Ended { pull, number } => {
                let ended = self
                    .streams
                    .as_mut()
                    .and_then(|s| s.ended(*pull, *number, now));
                if let Some(ended) = ended {
                    self.log.say(json!({
                        "event": "stream_ended", "pull_request": ended.pull,
                        "status": ended.status, "said": self.log.line(&ended.output),
                        "again_in_seconds": ended.again.as_secs(),
                    }));
                }
            }
            Wake::Inbox { said } => {
                self.log
                    .say(json!({"event": "inbox_failed", "error": said}));
            }
            Wake::Stop => {}
        }
    }

    /// When something is due next, by the steady clock.
    pub(super) fn next_due(&self) -> Duration {
        let reads = if self.board {
            Duration::ZERO
        } else {
            self.entries
                .values()
                .filter_map(|entry| self.due_at(entry))
                .chain(self.subscription_due())
                .chain(self.comments.as_ref().map(|c| c.due))
                .fold(self.sweep, Duration::min)
        };
        // A stream is started whatever GitHub's answers were: it may be all that works.
        let streams = self.streams.as_ref().and_then(Streams::next);
        let reads = reads.max(self.hold.unwrap_or_default());
        streams.map_or(reads, |at| at.min(reads))
    }

    /// When a run is to be read next: a watched one at its regular pace, or sooner if something
    /// said so; one that isn't watched only when the board shows that it moved.
    fn due_at(&self, entry: &Entry) -> Option<Duration> {
        let Some(read) = entry.read else {
            return Some(Duration::ZERO);
        };
        let watch = entry.watch.as_ref()?;
        // One whose pull request is closed or a fork's only at the sweep.
        let live = self.streams.as_ref().is_some_and(|s| s.live(watch.pull));
        let pace = if live || !entry.ours {
            SWEEP
        } else {
            WITHOUT_STREAM
        };
        let regular = read + pace;
        let at = entry.at.map_or(regular, |at| at.min(regular));
        Some(at.max(entry.hold.unwrap_or_default()))
    }

    /// When the soonest of the second reads is due that a run waits for, for `--once`.
    pub(super) fn brief(&self) -> Option<Duration> {
        self.entries
            .values()
            .filter(|e| e.brief)
            .filter_map(|e| e.at)
            .min()
    }

    /// The watched runs, as they were last read.
    pub(super) fn shown(&self) -> Vec<Shown> {
        self.entries
            .values()
            .filter_map(|e| e.shown.clone())
            .collect()
    }

    /// The comments that the last read of them found new, if they are relayed.
    pub(super) fn shown_comments(&self) -> Option<Vec<ShownComment>> {
        Some(self.comments.as_ref()?.shown().to_vec())
    }

    /// The pull requests whose last read failed, for errors that were only about them or about a
    /// comment on them.
    pub(super) fn take_unread(&mut self) -> Vec<Unread> {
        let unread = |(id, entry): (&TaskId, &mut Entry)| {
            let error = entry.unread.take()?;
            Some(Unread::new(id, entry.watch.as_ref()?.pull, error))
        };
        let mut all: Vec<_> = self.entries.iter_mut().filter_map(unread).collect();
        if let Some(comments) = &mut self.comments {
            all.extend(comments.take_unread());
        }
        all
    }

    /// Does what is due.
    ///
    /// # Errors
    /// The first read or report that failed. It is logged, and done again later. One that is
    /// about a single pull request is none: everything else is done all the same, and
    /// [`Watcher::take_unread`] has it.
    pub(super) fn turn(&mut self) -> Result<(), TurnError> {
        let (now, steady) = (self.clock.now(), self.clock.steady());
        self.notice_sleep(now, steady);
        if let Some(streams) = &mut self.streams {
            for (pull, e) in streams.tend(steady) {
                self.log.say(json!({
                    "event": "stream_failed", "pull_request": pull, "error": e.to_string(),
                }));
            }
        }
        if self.hold.is_some_and(|until| until > steady) {
            return Ok(());
        }
        self.hold = None;
        let sweep = self.sweep <= steady;
        let due = self
            .entries
            .values()
            .any(|e| self.due_at(e).is_some_and(|at| at <= steady));
        if sweep || self.board || due {
            let good = self
                .pass(sweep, steady)
                .inspect_err(|error| self.failed(error))?;
            self.failures = 0;
            if good {
                self.presence.read(self.clock);
            }
            if sweep {
                self.sweep = steady + SWEEP;
            }
        }
        self.tend_subscription();
        self.tend_comments(sweep)
    }

    /// Reads the comments if it is time, or at a `sweep`, which also finds the deleted ones. Their
    /// failures put off only them, unless GitHub asks to wait.
    fn tend_comments(&mut self, sweep: bool) -> Result<(), TurnError> {
        let steady = self.clock.steady();
        let due = |comments: &mut Comments| sweep || comments.due <= steady;
        let Some(mut comments) = self.comments.take_if(due) else {
            return Ok(());
        };
        let runs = self.entries.iter().map(|(id, entry)| {
            let pull = entry.watch.as_ref().map(|watch| watch.pull);
            (id, pull, entry.place.round > 1)
        });
        let watched = comments.follow(runs, self.log);
        let with = With {
            muster: self.muster,
            github: self.github,
            log: self.log,
        };
        let read = comments.read(&with, &watched, sweep);
        let pause = match &read {
            Ok(_) => {
                comments.failures = 0;
                comments::PACE
            }
            Err(_) => {
                let pause = pause_after(comments.failures);
                comments.failures += 1;
                pause
            }
        };
        comments.due = steady + pause;
        self.comments = Some(comments);
        match read {
            Ok(pulls) => self.look_sooner(&pulls, steady),
            Err(error) => {
                let waits = matches!(error, TurnError::Github(GithubError::Limited(_)));
                if waits || matches!(error, TurnError::Muster(_)) {
                    self.failed(&error);
                } else {
                    self.log.say(json!({
                        "event": "comments_failed", "error": said(&error),
                        "again_in_seconds": pause.as_secs(),
                    }));
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// The comments were read with the pull requests they are on: one with a new head is looked
    /// at now.
    fn look_sooner(&mut self, pulls: &BTreeMap<u64, Pull>, steady: Duration) {
        for entry in self.entries.values_mut() {
            let Some(watch) = entry.watch.as_ref().filter(|_| entry.moved.is_none()) else {
                continue;
            };
            let pull = pulls.get(&watch.pull).filter(|p| p.open && !p.fork);
            if pull.is_some_and(|pull| pull.head != watch.head) {
                entry.read_at(steady);
            }
        }
    }

    /// A wall clock that ran ahead of the steady one means that the machine slept. Events were
    /// missed, and what was read before is old.
    fn notice_sleep(&mut self, now: Timestamp, steady: Duration) {
        let (wall, before) = self.last;
        self.last = (now, steady);
        let awake = SignedDuration::try_from(steady.saturating_sub(before));
        let slept = now.duration_since(wall) - awake.unwrap_or(SignedDuration::MAX);
        if slept <= SLEPT {
            return;
        }
        self.log
            .say(json!({"event": "woke", "slept_seconds": slept.as_secs()}));
        self.presence.away();
        self.subscription = Subscription::default();
        self.hold = None;
        self.board = true;
        // The comments are read with it.
        self.sweep = steady;
        if let Some(streams) = &mut self.streams {
            streams.restart(steady);
        }
    }

    /// Logs what failed and puts the next reads off.
    fn failed(&mut self, error: &TurnError) {
        let (now, steady) = (self.clock.now(), self.clock.steady());
        let pause = pause_after(self.failures);
        self.failures += 1;
        let asked = match error {
            TurnError::Github(GithubError::Limited(Until::After(wait))) => *wait,
            TurnError::Github(GithubError::Limited(Until::At(at))) => until(now, *at),
            _ => Duration::ZERO,
        };
        let wait = pause.max(asked.min(LONGEST));
        self.hold = Some(steady + wait);
        // Everything that was due still is, and the board is read again with it.
        self.board = true;
        let of = match error {
            TurnError::Muster(_) => "muster",
            TurnError::Github(_) => "github",
        };
        self.log.say(json!({
            "event": "read_failed", "of": of, "error": said(error),
            "again_in_seconds": wait.as_secs(),
        }));
    }

    /// Logs what GitHub wouldn't say of one run's pull request, and puts off only that one.
    fn put_off(&mut self, id: &TaskId, watch: &Watch, error: GithubError) {
        let steady = self.clock.steady();
        let entry = self.entry(id);
        let pause = pause_after(entry.failures);
        entry.failures += 1;
        entry.hold = Some(steady + pause);
        entry.read_at(steady + pause);
        // What was about to be reported wasn't.
        entry.shown = None;
        let line = json!({"event": "read_failed", "of": "github", "error": said(&error),
                          "again_in_seconds": pause.as_secs()});
        entry.unread = Some(error);
        self.say(id, watch, line);
    }

    /// When the subscription is to be looked at or made next; never while the reporter is away,
    /// or if it isn't to stay.
    fn subscription_due(&self) -> Option<Duration> {
        let wanted = self.streams.is_some()
            && self.mode == Mode::Report
            && self.presence.working(self.clock);
        wanted.then_some(self.subscription.at)
    }

    /// Subscribes to the project's `step` notices, once GitHub answers, and again if Muster no
    /// longer has the subscription. Whatever comes of it, the next request is only after a pause.
    fn tend_subscription(&mut self) {
        let steady = self.clock.steady();
        if self.subscription_due().is_none_or(|at| at > steady) {
            return;
        }
        if self.subscription.there {
            match self.muster.is_subscribed() {
                Ok(true) => {
                    self.subscription.at = steady + SUBSCRIPTION_LOOK;
                    self.subscription.failures = 0;
                    return;
                }
                Ok(false) => {
                    self.log.say(json!({"event": "subscription_lost"}));
                    self.subscription = Subscription::default();
                }
                // It may well be there, so nothing is made of it.
                Err(e) => return self.put_off_subscription("subscription_unread", &e),
            }
        }
        match self.muster.subscribe() {
            Ok(()) => {
                self.subscription = Subscription {
                    there: true,
                    at: steady + SUBSCRIPTION_LOOK,
                    failures: 0,
                };
                // A run may have moved after the board read but before notices could reach us.
                self.board = true;
            }
            Err(e) => self.put_off_subscription("subscribe_failed", &e),
        }
    }

    /// Logs what Muster wouldn't do about the subscription, and puts the next request off, longer
    /// each time.
    fn put_off_subscription(&mut self, event: &'static str, error: &CliError) {
        let pause = pause_after(self.subscription.failures);
        self.subscription.failures += 1;
        self.subscription.at = self.clock.steady() + pause;
        self.log.say(json!({
            "event": event, "error": error.problem().detail(),
            "again_in_seconds": pause.as_secs(),
        }));
    }

    /// One reading: the board, the runs that are due, their pull requests, and what follows.
    /// Says whether GitHub was read well.
    fn pass(&mut self, sweep: bool, steady: Duration) -> Result<bool, TurnError> {
        self.read_board()?;
        let due: Vec<TaskId> = self
            .entries
            .iter()
            .filter(|(_, e)| sweep || self.due_at(e).is_some_and(|at| at <= steady))
            .map(|(id, _)| id.clone())
            .collect();
        // Each run before its pull request, so that what is judged was read after its round began.
        let mut watched = Vec::new();
        for id in due {
            let watch = self.read_run(&id)?;
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };
            if entry.watch.as_ref().map(|w| (w.pull, &w.head))
                != watch.as_ref().map(|w| (w.pull, &w.head))
            {
                entry.conflict = None;
            }
            entry.watch.clone_from(&watch);
            if let Some(watch) = watch {
                watched.push((id, watch));
            } else {
                entry.read = Some(steady);
                entry.at = None;
                entry.shown = None;
            }
        }
        if watched.is_empty() && !sweep {
            self.tend_streams(steady);
            return Ok(false);
        }
        let numbers: BTreeSet<u64> = watched.iter().map(|(_, w)| w.pull).collect();
        let pulls = self.github.pulls(&Vec::from_iter(numbers))?;
        let (mut judged, mut put_off) = (false, false);
        for (id, watch) in watched {
            let entry = self.entry(&id);
            entry.read = Some(steady);
            entry.at = None;
            entry.brief = false;
            match self.look(&id, &watch, pulls.get(&watch.pull)) {
                Ok(()) => {
                    let entry = self.entry(&id);
                    entry.hold = None;
                    entry.failures = 0;
                    entry.unread = None;
                    judged |= entry.ours && watch.checks.is_some();
                }
                // What GitHub won't say of one pull request doesn't keep the others waiting.
                Err(TurnError::Github(e)) if of_one(&e) => {
                    self.put_off(&id, &watch, e);
                    put_off = true;
                }
                Err(e) => {
                    // Its turn comes again, with what GitHub or Muster asks for in between.
                    let entry = self.entry(&id);
                    entry.read = None;
                    // What was about to be reported may not have been.
                    entry.shown = None;
                    self.tend_streams(steady);
                    return Err(e);
                }
            }
        }
        self.tend_streams(steady);
        // If GitHub refuses every one that waits for checks, it may be the token that can't read
        // them, and a reporter with that token isn't working.
        Ok(judged || !put_off)
    }

    /// Brings the entries up to the board: new runs, those that moved, those that are gone.
    fn read_board(&mut self) -> Result<(), CliError> {
        let runs = self.muster.runs()?;
        self.board = false;
        let mut had = std::mem::take(&mut self.entries);
        for place in runs {
            let id = place.task.clone();
            let entry = had
                .remove(&id)
                .filter(|entry| entry.place == place)
                .unwrap_or_else(|| Entry::new(place));
            self.entries.insert(id, entry);
        }
        self.failed_on
            .retain(|(id, _), _| self.entries.contains_key(id));
        Ok(())
    }

    /// What to watch of the task's run, read now.
    fn read_run(&mut self, id: &TaskId) -> Result<Option<Watch>, CliError> {
        let task = self.muster.task(id)?;
        let Some(run) = &task.procedure else {
            return Ok(None);
        };
        let key = (run.name.clone(), run.version);
        if !self.definitions.contains_key(&key) {
            // Definitions never change, so one that was read is kept.
            let definition = self.muster.definition(&key.0, key.1)?;
            self.definitions.insert(key.clone(), definition);
        }
        Ok(Watch::of(&task, &self.definitions[&key]))
    }

    /// Has the pull requests that wait for checks a stream each, those that came first if there
    /// are too many, and ends the others' subscriptions.
    fn tend_streams(&mut self, steady: Duration) {
        let Some(streams) = &mut self.streams else {
            return;
        };
        let waiting = self
            .entries
            .values()
            .filter(|e| e.ours)
            .filter_map(|e| e.watch.as_ref())
            .filter(|w| w.checks.is_some())
            .map(|w| (w.since, w.pull))
            .collect();
        let wanted = first_come(waiting);
        let dropped = streams.want(&wanted, steady);
        for pull in dropped {
            if let Err(e) = self.github.unsubscribe(pull) {
                self.log.say(json!({
                    "event": "unsubscribe_failed", "pull_request": pull, "error": said(&e),
                }));
            }
        }
    }

    /// Looks at one run's pull request, read after the run, and reports what follows.
    fn look(&mut self, id: &TaskId, watch: &Watch, pull: Option<&Pull>) -> Result<(), TurnError> {
        let ignored = match pull {
            None => Some("GitHub has no such pull request"),
            Some(p) if !p.open => Some("the pull request is closed or merged"),
            Some(p) if p.fork => Some("the pull request is from a fork"),
            Some(_) => None,
        };
        let entry = self.entry(id);
        entry.ours = ignored.is_none();
        let Some(pull) = pull.filter(|_| ignored.is_none()) else {
            entry.moved = None;
            entry.conflict = None;
            let news = entry.told != ignored;
            entry.told = ignored;
            if news {
                self.say(id, watch, json!({"event": "ignored", "why": ignored}));
            }
            let merge = pull.map_or(Mergeable::Unknown, |p| p.mergeable);
            self.show(
                id,
                watch,
                merge,
                Vec::new(),
                ("nothing", ignored.map(Into::into)),
            );
            return Ok(());
        };
        if pull.head != watch.head {
            return self.moved(id, watch, pull);
        }
        entry.told = None;
        entry.moved = None;
        if let Some(checks) = &watch.checks {
            return self.judge(id, watch, pull, checks);
        }
        let shown = ("nothing", Some("the run is past its checks".to_owned()));
        self.show(id, watch, pull.mergeable, Vec::new(), shown);
        Ok(())
    }

    /// The pull request's head isn't the run's: reports it once two reads agree, since GitHub may
    /// answer with an older one for a moment, and whoever pushed may report it meanwhile.
    fn moved(&mut self, id: &TaskId, watch: &Watch, pull: &Pull) -> Result<(), TurnError> {
        let steady = self.clock.steady();
        let entry = self.entry(id);
        entry.conflict = None;
        let first = match &entry.moved {
            Some((head, at)) if *head == pull.head => *at,
            _ => {
                entry.moved = Some((pull.head.clone(), steady));
                steady
            }
        };
        if watch.heads.contains(&pull.head) {
            let why = "the pull request is back at a head the run has seen, which a person has to \
                       report";
            let news = steady >= first + SECOND_READ && entry.told != Some(why);
            if news {
                entry.told = Some(why);
                self.say(
                    id,
                    watch,
                    json!({"event": "ignored", "why": why, "to": pull.head}),
                );
            }
            let shown = ("nothing", Some(why.to_owned()));
            self.show(id, watch, pull.mergeable, Vec::new(), shown);
            return Ok(());
        }
        let finding = Finding::Head(pull.head.clone());
        if self.mode == Mode::Say || steady < first + SECOND_READ {
            self.entry(id).read_again(first + SECOND_READ);
            self.show_first(id, watch, pull, Vec::new(), &finding);
            return Ok(());
        }
        self.show_finding(id, watch, pull, Vec::new(), &finding);
        let Some(now) = self.still_there(id, watch)? else {
            return Ok(());
        };
        self.report(id, &now, &finding).map(drop)
    }

    /// Judges the checks of the run's head.
    fn judge(
        &mut self,
        id: &TaskId,
        watch: &Watch,
        pull: &Pull,
        checks: &[String],
    ) -> Result<(), TurnError> {
        let counted = self.counted(watch, pull)?;
        if counted.is_empty() {
            return self.without_checks(id, watch, pull, checks);
        }
        self.entry(id).conflict = None;
        let snapshot = Snapshot {
            draft: pull.draft,
            runs: self.jobs_of(&counted, checks)?,
        };
        let states = judge::states(checks, &snapshot);
        let shown = shown_checks(&states, pull.draft);
        let failure = || Finding::Fail(judge::reason(&watch.head, &states, pull.draft));
        let verdict = judge::verdict(&states, &snapshot.runs);
        self.say(
            id,
            watch,
            json!({"event": "judged", "checks": shown_map(&states), "verdict": match verdict {
                Verdict::Pass => "pass",
                Verdict::Fail => "fail",
                Verdict::Stopped(_) => "stopped",
                Verdict::Pending | Verdict::Unfinished => "pending",
            }}),
        );
        let finding = match verdict {
            Verdict::Pass => Finding::Pass,
            Verdict::Fail => failure(),
            Verdict::Stopped(at) => {
                let ends = at.max(watch.since) + PATIENCE;
                let left = until(self.clock.now(), ends);
                if !left.is_zero() {
                    let at = self.clock.steady() + left;
                    self.entry(id).read_at(at);
                    let why = format!("a check has stopped: it fails at {ends}");
                    self.show(id, watch, pull.mergeable, shown, ("nothing", Some(why)));
                    return Ok(());
                }
                failure()
            }
            Verdict::Pending | Verdict::Unfinished => {
                let why = if verdict == Verdict::Pending {
                    "a check is pending"
                } else {
                    "a workflow run hasn't finished, and may have a check of the same name"
                };
                let report = ("nothing", Some(why.to_owned()));
                self.show(id, watch, pull.mergeable, shown, report);
                return Ok(());
            }
        };
        if finding != Finding::Pass && self.failed_before(id, watch, &counted) {
            let why = "the step has failed on the same results already, and that gave nobody work";
            let report = ("nothing", Some(why.to_owned()));
            self.show(id, watch, pull.mergeable, shown, report);
            return Ok(());
        }
        self.show_finding(id, watch, pull, shown, &finding);
        self.conclude(id, watch, pull, &counted, &finding)
    }

    /// Whether the step was failed on these very results, and that gave nobody work. Failing it
    /// again would say nothing new: another `check` step may pass again on them at once, and the
    /// run would go round and round between the two. So it stays at the step, where it shows as
    /// waiting, until there are other results or another head. A merge conflict that kept the
    /// checks from starting is a result too: no workflow runs at all.
    fn failed_before(&self, id: &TaskId, watch: &Watch, judged: &[WorkflowRun]) -> bool {
        self.failed_on
            .get(&(id.clone(), watch.step.clone()))
            .is_some_and(|had| had.head == watch.head && judge::unchanged(&had.runs, judged))
    }

    /// No workflow run counts for the head: a merge conflict keeps GitHub from starting any, and
    /// that fails the round after a while, once two reads in a row show the conflict.
    fn without_checks(
        &mut self,
        id: &TaskId,
        watch: &Watch,
        pull: &Pull,
        checks: &[String],
    ) -> Result<(), TurnError> {
        let steady = self.clock.steady();
        let empty = Snapshot {
            draft: pull.draft,
            runs: Vec::new(),
        };
        let shown = shown_checks(&judge::states(checks, &empty), pull.draft);
        if pull.mergeable != Mergeable::Conflicting {
            self.entry(id).conflict = None;
            let why = "no workflow run on this head yet".to_owned();
            self.show(id, watch, pull.mergeable, shown, ("nothing", Some(why)));
            return Ok(());
        }
        let ends = self.arrived(id, watch)?.max(watch.since) + PATIENCE;
        let left = until(self.clock.now(), ends);
        let entry = self.entry(id);
        let first = *entry.conflict.get_or_insert(steady);
        let again = (first + SECOND_READ).max(steady + left);
        let finding = Finding::Fail(
            "merge conflict with the base branch: GitHub starts no checks until it is merged in"
                .to_owned(),
        );
        if !left.is_zero() {
            entry.read_at(again);
            let why =
                format!("a merge conflict keeps the checks from starting: it fails at {ends}");
            self.show(id, watch, pull.mergeable, shown, ("nothing", Some(why)));
            return Ok(());
        }
        if self.failed_before(id, watch, &[]) {
            let why = "the step has failed on the same conflict already, and that gave nobody work";
            let report = ("nothing", Some(why.to_owned()));
            self.show(id, watch, pull.mergeable, shown, report);
            return Ok(());
        }
        if self.mode == Mode::Say || steady < first + SECOND_READ {
            self.entry(id).read_again(again);
            self.show_first(id, watch, pull, shown, &finding);
            return Ok(());
        }
        self.show_finding(id, watch, pull, shown, &finding);
        self.conclude(id, watch, pull, &[], &finding)
    }

    /// When the run's head came to it, as its history says: a new head at the step itself starts
    /// no new round.
    fn arrived(&self, id: &TaskId, watch: &Watch) -> Result<Timestamp, CliError> {
        let head = |event: &HistoryView| {
            let head = event.after.as_ref()?.pointer("/procedure/head")?.as_str()?;
            Some((head == watch.head, event.at))
        };
        let history = self.muster.history(id)?;
        Ok(history
            .iter()
            .rev()
            .filter_map(head)
            .take_while(|(same, _)| *same)
            .last()
            .map_or(watch.since, |(_, at)| at))
    }

    /// The workflow runs that count for the run's head, read now.
    fn counted(&self, watch: &Watch, pull: &Pull) -> Result<Vec<WorkflowRun>, GithubError> {
        let listed = self.github.runs(&watch.head)?;
        Ok(judge::counting(listed, &self.repository, &pull.branch))
    }

    /// The jobs of those that have completed, those of earlier attempts too where the newest
    /// lacks a required check.
    fn jobs_of(
        &self,
        counted: &[WorkflowRun],
        checks: &[String],
    ) -> Result<Vec<Attempted>, GithubError> {
        let mut runs = Vec::new();
        for run in counted {
            let mut attempted = Attempted {
                run: run.clone(),
                jobs: Vec::new(),
                all: Vec::new(),
            };
            if run.conclusion.is_some() {
                attempted.jobs = self.github.jobs(run.id, Attempts::Latest)?;
                let has = |name: &String| attempted.jobs.iter().any(|job| job.name == *name);
                if run.attempt > 1 && !checks.iter().all(has) {
                    attempted.all = self.github.jobs(run.id, Attempts::All)?;
                }
            }
            runs.push(attempted);
        }
        Ok(runs)
    }

    /// Reads the workflow runs that were judged and the run once more, and reports only if
    /// neither has moved: a re-run or a new round may have begun meanwhile.
    fn conclude(
        &mut self,
        id: &TaskId,
        watch: &Watch,
        pull: &Pull,
        judged: &[WorkflowRun],
        finding: &Finding,
    ) -> Result<(), TurnError> {
        if self.mode == Mode::Say {
            return Ok(());
        }
        let again = self.counted(watch, pull)?;
        if !judge::unchanged(judged, &again) {
            self.overtaken(id, watch, "the workflow runs changed");
            return Ok(());
        }
        let Some(now) = self.still_there(id, watch)? else {
            return Ok(());
        };
        let accepted = self.report(id, &now, finding)?;
        if accepted && matches!(finding, Finding::Fail(_)) && !watch.to_work {
            let failed = Failed {
                head: watch.head.clone(),
                runs: judged.to_vec(),
            };
            self.failed_on
                .insert((id.clone(), watch.step.clone()), failed);
        }
        Ok(())
    }

    /// The run, read again, if it is where it was.
    fn still_there(&mut self, id: &TaskId, watch: &Watch) -> Result<Option<Watch>, TurnError> {
        let now = self.read_run(id)?.filter(|now| now.is_where(watch));
        if now.is_none() {
            self.overtaken(id, watch, "the run moved");
        }
        Ok(now)
    }

    /// Throws a judgement away, to start over.
    fn overtaken(&mut self, id: &TaskId, watch: &Watch, why: &'static str) {
        self.say(id, watch, json!({"event": "overtaken", "why": why}));
        let again = self.clock.steady() + OVERTAKEN;
        let entry = self.entry(id);
        entry.read_again(again);
        if let Some(shown) = &mut entry.shown {
            shown.report = "nothing";
            shown.detail = Some(why.to_owned());
        }
    }

    /// Reports `finding` of the run, and says whether Muster took it. That it refuses is an
    /// ordinary outcome: somebody else was first, or the run has moved, and the next read says
    /// which.
    fn report(&mut self, id: &TaskId, watch: &Watch, finding: &Finding) -> Result<bool, TurnError> {
        let (outcome, head, reason) = match finding {
            Finding::Pass => (ReportOutcome::Pass, &watch.head, None),
            Finding::Fail(reason) => (ReportOutcome::Fail, &watch.head, Some(reason.clone())),
            Finding::Head(head) => (ReportOutcome::Head, head, None),
        };
        let body = ReportStepBody {
            outcome,
            evidence: Evidence::from([(
                watch.head_field.clone(),
                EvidenceValue::Text(head.clone()),
            )]),
            report: None,
            reason,
            // The reporter holds no task, so it joins no run's authors.
            token: None,
            force: false,
        };
        match self.muster.report(id, &watch.step, &body) {
            Ok(()) => {
                self.say(
                    id,
                    watch,
                    json!({"event": "reported", "report": finding.name(),
                           "detail": finding.detail()}),
                );
                // The run has moved, or has another head.
                self.board = true;
                let entry = self.entry(id);
                entry.read = None;
                entry.moved = None;
                entry.conflict = None;
                Ok(true)
            }
            Err(e) if refused(&e) => {
                let why = e.problem().detail().to_owned();
                self.say(
                    id,
                    watch,
                    json!({"event": "refused", "report": finding.name(), "why": why}),
                );
                if let Some(shown) = &mut self.entry(id).shown {
                    shown.detail = Some(format!("refused: {why}"));
                    shown.report = "nothing";
                }
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The entry of a run that is being looked at.
    fn entry(&mut self, id: &TaskId) -> &mut Entry {
        self.entries
            .get_mut(id)
            .expect("a run that is looked at is on the board")
    }

    /// Shows what a second read has to agree with: `--dry-run` doesn't wait for that one, and
    /// says what would be reported if it did.
    fn show_first(
        &mut self,
        id: &TaskId,
        watch: &Watch,
        pull: &Pull,
        checks: Vec<ShownCheck>,
        finding: &Finding,
    ) {
        if self.mode == Mode::Say {
            self.show_finding(id, watch, pull, checks, finding);
            return;
        }
        let why = match finding {
            Finding::Head(head) => format!("only one read has shown the new head {head}"),
            _ => "only one read has shown the merge conflict".to_owned(),
        };
        self.show(id, watch, pull.mergeable, checks, ("nothing", Some(why)));
    }

    fn show_finding(
        &mut self,
        id: &TaskId,
        watch: &Watch,
        pull: &Pull,
        checks: Vec<ShownCheck>,
        finding: &Finding,
    ) {
        let report = (finding.name(), finding.detail().map(str::to_owned));
        self.show(id, watch, pull.mergeable, checks, report);
    }

    fn show(
        &mut self,
        id: &TaskId,
        watch: &Watch,
        merge: Mergeable,
        checks: Vec<ShownCheck>,
        (report, detail): (&'static str, Option<String>),
    ) {
        self.entry(id).shown = Some(Shown {
            task: id.clone(),
            step: watch.step.clone(),
            pull_request: watch.pull,
            head: watch.head.clone(),
            merge: merge.name(),
            checks,
            report,
            detail,
        });
    }

    /// Logs `line` with the task, the pull request and the head.
    fn say(&self, id: &TaskId, watch: &Watch, mut line: serde_json::Value) {
        line["task"] = json!(id);
        line["pull_request"] = json!(watch.pull);
        line["head"] = json!(watch.head);
        self.log.say(line);
    }
}

/// The pull requests that get a stream, of those whose runs came to wait for checks at these
/// times: the first few, each once.
fn first_come(mut waiting: Vec<(Timestamp, u64)>) -> Vec<u64> {
    waiting.sort_unstable();
    let mut wanted = Vec::new();
    for (_, pull) in waiting {
        if !wanted.contains(&pull) && wanted.len() < streams::AT_MOST {
            wanted.push(pull);
        }
    }
    wanted
}

/// The pause after a read that failed, `before` others in a row having failed before it.
fn pause_after(before: usize) -> Duration {
    AFTER_FAILURE[before.min(AFTER_FAILURE.len() - 1)]
}

/// Whether the error may be about one pull request only, as against GitHub, the network or the
/// token's whole use.
pub(super) const fn of_one(e: &GithubError) -> bool {
    matches!(
        e,
        GithubError::Refused { .. } | GithubError::Unreadable { .. } | GithubError::TooMany(_)
    )
}

/// Whether Muster understood what it was sent and refused it, as against not having got it.
pub(super) fn refused(e: &CliError) -> bool {
    use muster_core::ExitCode::{AlreadyClaimed, BadInput, LeaseLost, NotFound};
    matches!(
        e.exit_code(),
        BadInput | NotFound | AlreadyClaimed | LeaseLost
    )
}

/// How long until `at`, or nothing if it has passed.
fn until(now: Timestamp, at: Timestamp) -> Duration {
    Duration::try_from(at.duration_since(now)).unwrap_or_default()
}

/// An error and what caused it, on one line.
pub(super) fn said(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(e) = cause {
        text = format!("{text}: {e}");
        cause = e.source();
    }
    text
}

fn shown_checks(states: &[(&str, State)], draft: bool) -> Vec<ShownCheck> {
    states
        .iter()
        .map(|(name, state)| ShownCheck {
            name: (*name).to_owned(),
            state: state.name(),
            detail: state.says(draft, false),
        })
        .collect()
}

fn shown_map(states: &[(&str, State)]) -> BTreeMap<String, &'static str> {
    states
        .iter()
        .map(|(name, state)| ((*name).to_owned(), state.name()))
        .collect()
}

#[cfg(test)]
mod tests;
