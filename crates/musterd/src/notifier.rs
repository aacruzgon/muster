//! The notifier (docs/notices.md, ADR 0004 and 0006): task R4.
//!
//! It follows the change feed ([`Store::changes_since`]) every [`POLL`], from [`OVERLAP`]
//! before the newest stamp it has seen, and drops the stamps it already delivered, from a
//! set it bounds to the overlap. It reads one page ([`PAGE`]) at a time and handles it
//! before it reads the next: while a backlog lasts it reads the next page at once, past the
//! last full page, between its other work (the submitted notices, the pushes that end, the
//! cursor), and it goes back to the overlap once a page comes back short, or as soon as it
//! reaches a change set more than [`CATCH_UP_SPAN`] past the newest stamp any read had
//! returned when it last went back: a commit that a full page passed before it was visible
//! is read there, with no clock involved ([`crate::feed`], which `GET /v1/stream` shares).
//! What it holds is one page of change sets, the notices waiting for their push (at most
//! [`HOLD`] a recipient in each place, below) and what it read of the tasks' histories (its
//! place in up to 1,000 of them and, until it has caught up, at most about 16 MiB of events read
//! ahead, or one heavier page), never
//! the feed from the overlap to the end, which after a burst of writes ran to gigabytes
//! (#236). For each new change set it works out who is told
//! ([`muster_core::event_notices`]: the holder of the claim each commit began with, and the
//! subscribers; [`muster_core::run_notices`] and [`muster_core::decision_notices`] for a
//! procedure's run and a task's decisions), and which tasks it left ready (read only when a
//! subscriber would hear of it, for [`READS`] change sets at once), and writes the
//! notices into the inboxes ([`Store::write_notices`], at most [`WRITE_BATCH`] a transaction,
//! each written once). The notices written wait per recipient for the batch window ([`muster_core::PushBatch`],
//! `notifier_batch`, 5 seconds) and are then pushed to each recipient's target at once
//! ([`crate::push`]). Each recipient's push runs on its own, so one that hangs
//! holds back only that recipient's next batch, never another's (#219), and the feed reads
//! on at full speed meanwhile. A recipient's notices waiting for a push are kept in memory
//! only up to [`HOLD`] in each place (its window's batch, its notices held behind a push
//! still running); the rest are left owed in the store, where they were written, and read
//! back a page at a time for the push. The cursor, the newest stamp delivered plus one, is
//! saved in its file past a batch once every push of it and of the batches before it has
//! finished or timed out.
//!
//! A notice written for an agent with a push target is owed its push in the store until the
//! push ends ([`Store::settle_pushes`]): done when it was delivered or filtered out, one more
//! try when it failed, timed out or was paused. The retry of the owed pushes sweeps them at
//! the start and every `push.retry_every` after (#314, [`RetrySchedule`]), so a crash between
//! the write and the push repeats the push at the next start, and a push that didn't go is
//! tried again while `musterd` runs: `rex` push is at least once (docs/notices.md, "Delivery
//! guarantees"). A sweep lists, beside the feed, the recipients that owe a push, after reading
//! `counter:notices`; each recipient that may be tried again (after its wait from
//! `push.retry_backoff`, cut short by a push to it that is delivered, and never while a
//! provider's 429 pauses its webhook) and has no push running gets a retry of its own owed
//! notices, oldest first, through the same gate as the feed's pushes: while it runs, the
//! recipient's new notices wait behind it, so it never has two pushes at once and its owed
//! notices go before them. The same sweep gives up notices a day old even when the recipient
//! has to wait, without sending or counting a try. Both take only notices
//! numbered below the counter as the sweep read it, and below the recipient's first notice
//! waiting in memory: the rest are the feed's, whose pushes are still to come. It tells them
//! by their number, not by the clock, which a step back would have put behind the notices the
//! last process made (#220). Owed pushes that hang, or a store that can't list them, hold back
//! no other recipient's notices. A push is given up after [`RetrySchedule::tries`] tries or
//! [`PUSH_RETRY_WINDOW`] after the notice was made, recorded for `muster doctor`'s
//! `pending_pushes`.
//!
//! Besides the feed, the same write takes:
//!
//! - the deferral scan, on each poll: tasks whose deferral ended since the last
//!   ([`Store::deferrals_ended`]), a `ready` each if they are ready;
//! - the reaper's `lease_expiring` notices and anything else sent through [`Hub::submit`];
//! - the scan at a start with no cursor ([`ready_scan`]): before it follows the feed, a
//!   notifier that finds no cursor takes its starting point from the clock, raises
//!   `counter:notices` to the clock, and writes a `ready` for each task that is ready then
//!   (docs/notices.md, "The ready scan at a start with no cursor").
//!
//! It also keeps what its two metrics need (docs/operations.md, "Quiet failures"): the lag
//! from each commit's versionstamp to its notice written (`muster_notifier_lag_seconds`),
//! and the commits to `task` or `event` that the saved cursor hasn't passed (`Waiting`,
//! `muster_notifier_cursor_behind_seconds`).
//!
//! [`run`] takes its starting point when it is called, before its future is first polled, so
//! [`crate::serve_with_store`], which calls it before anything is served, has it before
//! `musterd` accepts a write.

use core::future::Future;
use core::num::{NonZeroU32, NonZeroU64};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use futures_util::future::join_all;
use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, DecisionAddressee, EventFacts, EventId, EventTask, EventVerb, HistoryEntry,
    HistoryPosition, LinkKind, NewNotice, Notice, NoticeKind, NoticeNumber, Past, ProjectKey,
    PushBatch, PushTarget, Readiness, ReadinessFacts, Revision, RunFacts, RunLabel, RunMove,
    SpawnRound, Status, Subscription, Task, TaskId, Versionstamp, assess, decision_notices,
    deferral_source, event_notices, event_source, is_imported, ready_notices, revision_source,
    run_notices, snapshot_holder, subscribers,
};
use muster_store::{
    ChangeSet, FeedPaging, HistoryRequest, Owing, PendingPush, PushSettled, ShowRequest, Store,
    StoreResult,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{Id as TaskRun, JoinSet};

use crate::AppState;
pub use crate::config::PUSH_RETRY_WINDOW;
use crate::config::RetrySchedule;
use crate::feed::{Follower, Page};
use crate::push::{Attempt, Outcome, Outgoing, PUSH_TIMEOUT, Pusher, urgent};

/// How often the notifier reads the change feed.
pub const POLL: Duration = Duration::from_secs(1);

/// How far before the newest stamp it has seen each read starts again (ADR 0004).
pub const OVERLAP: SignedDuration = SignedDuration::from_secs(5);

/// How far past the newest stamp read when it last went back to the overlap a catch-up
/// delivers before it goes back again, in stamp space. A commit visible up to
/// `OVERLAP - CATCH_UP_SPAN` after its stamp is never skipped (the proof is on
/// `Follower::sort` in `crate::feed`, which `GET /v1/stream` follows the feed with too).
pub const CATCH_UP_SPAN: SignedDuration = SignedDuration::from_secs(1);

/// The change sets one read of the feed asks for (ADR 0004's default page).
pub const PAGE: NonZeroU32 = NonZeroU32::new(100).expect("not zero");

/// The most notices one transaction writes.
pub const WRITE_BATCH: usize = 100;

/// How many change sets' readiness the notifier reads from the store at once: a close's links
/// alone are several requests one after the other, and read a change set at a time they held a
/// burst of writes minutes back (GitHub #260). The store's connection takes 256 transactions at
/// once, and the requests' reads share SurrealDB with these, so a few.
pub const READS: usize = 8;

/// How many ready tasks the scan at a start with no cursor writes notices for at a time.
pub const SCAN_PAGE: usize = 50;

/// The most of one recipient's notices waiting for a push that the notifier keeps in memory
/// in each place: its window's batch, and its notices held behind a push still running. The
/// rest stay owed in the store, read back a page of this size at a time, so no push carries
/// more. It is the feed's page, the write's batch and an inbox answer: a `rex` push of 100
/// lines is a few kilobytes, far under one argument's 128 KiB limit on Linux, and a `muster`
/// body of 100 notices tens of kilobytes; the provider formats show 10 lines of any batch.
pub const HOLD: usize = 100;

/// How many of a recipient's owed pushes a retry, or a read-back, reads at a time: [`HOLD`],
/// so no push carries more.
pub const RETRY_PAGE: NonZeroU32 = NonZeroU32::new(100).expect("not zero");

/// How many times the retry tries to read the owed pushes (`counter:notices`, then the
/// recipients that owe them, then each page) before it leaves them for the next sweep: the
/// reads that fail, in all.
pub const RETRY_READS: u32 = 3;

/// The most unpassed commits [`Waiting`] keeps: five and a half hours of N4's peak, long
/// after `notifier_cursor` has failed. Only the newest are dropped past it, so the oldest's
/// age stays right.
const MOST_WAITING: usize = 100_000;

/// What the notifier shares with the requests and the reaper.
#[derive(Debug)]
pub struct Hub {
    written: watch::Sender<u64>,
    submit: mpsc::UnboundedSender<Submission>,
    submitted: Mutex<Option<mpsc::UnboundedReceiver<Submission>>>,
    settings: Mutex<Settings>,
    /// The reads of the owed pushes that failed since the last sweep that read them all, or
    /// since this process started, which `muster doctor`'s `pending_pushes` reports.
    owed_read_failures: AtomicU64,
}

/// Notices handed to the notifier's write.
#[derive(Debug)]
struct Submission {
    notices: Vec<NewNotice>,
    /// Told whether they were written, when the sender waits to know.
    written: Option<oneshot::Sender<bool>>,
}

/// Where the notifier keeps its cursor and what it runs for `rex`, which tests replace.
#[derive(Debug, Clone)]
struct Settings {
    cursor: Option<PathBuf>,
    rex_program: OsString,
    push_timeout: Duration,
    /// The retry's schedule, when a test replaces the configuration's.
    retry: Option<RetrySchedule>,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    /// A hub with the default settings: the cursor where the configuration says
    /// (`notifier_cursor`), and `rex-agent` from `PATH`.
    pub fn new() -> Self {
        let (submit, submitted) = mpsc::unbounded_channel();
        Self {
            written: watch::Sender::new(0),
            submit,
            submitted: Mutex::new(Some(submitted)),
            owed_read_failures: AtomicU64::new(0),
            settings: Mutex::new(Settings {
                cursor: None,
                rex_program: OsString::from("rex-agent"),
                push_timeout: PUSH_TIMEOUT,
                retry: None,
            }),
        }
    }

    fn settings(&self) -> Settings {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Keeps the cursor at `path` instead of under `$HOME`.
    pub fn set_cursor_path(&self, path: PathBuf) {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cursor = Some(path);
    }

    /// Runs `program` for the `rex` adapter instead of `rex-agent`.
    pub fn set_rex_program(&self, program: impl Into<OsString>) {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rex_program = program.into();
    }

    /// Gives each push `timeout` instead of [`PUSH_TIMEOUT`].
    pub fn set_push_timeout(&self, timeout: Duration) {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_timeout = timeout;
    }

    /// Retries the owed pushes on `schedule` instead of the configuration's.
    pub fn set_retry(&self, schedule: RetrySchedule) {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retry = Some(schedule);
    }

    /// Wakes when the notifier writes notices: what the inbox's long poll waits on.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.written.subscribe()
    }

    /// Hands notices to the notifier's write, as the reaper's `lease_expiring` scan does.
    /// They are written and pushed like the feed's; dropped, and logged, only if the
    /// notifier has stopped, which stops the server.
    pub fn submit(&self, notices: Vec<NewNotice>) {
        let submission = Submission {
            notices,
            written: None,
        };
        if !submission.notices.is_empty() && self.submit.send(submission).is_err() {
            tracing::warn!("the notifier has stopped; notices dropped");
        }
    }

    /// Hands notices to the notifier's write, as the health timer does, and waits for it:
    /// whether they are in their inboxes. Their pushes follow as any notice's do.
    pub(crate) async fn write(&self, notices: Vec<NewNotice>) -> bool {
        let (written, result) = oneshot::channel();
        let submission = Submission {
            notices,
            written: Some(written),
        };
        self.submit.send(submission).is_ok() && result.await.unwrap_or(false)
    }

    /// How many reads of the owed pushes failed since the last sweep that read them all, or
    /// since this process started: a sweep a minute that succeeds clears a failure that has
    /// passed.
    pub fn owed_read_failures(&self) -> u64 {
        self.owed_read_failures.load(Ordering::Relaxed)
    }

    fn wake(&self) {
        self.written.send_modify(|n| *n = n.wrapping_add(1));
    }
}

// ---- The commits waiting ------------------------------------------------------------

/// The commits to `task` or `event`, the tables with a change feed, that `musterd` made and
/// the saved cursor hasn't passed, each by the instant just before it was sent
/// (docs/operations.md, "Quiet failures"). A commit's versionstamp is taken at or after that
/// instant, on the same clock, so a cursor past the instant has passed the commit. It lives
/// in memory: after a restart nothing from before it waits.
#[derive(Debug, Default)]
pub(crate) struct Waiting(Mutex<Commits>);

#[derive(Debug, Default)]
struct Commits {
    sent: BTreeSet<Timestamp>,
    /// The newest saved cursor.
    passed: Option<Versionstamp>,
}

impl Commits {
    fn passes(&self, sent: Timestamp) -> bool {
        let stamp = Versionstamp::at(sent).unwrap_or(Versionstamp::ZERO);
        self.passed.is_some_and(|cursor| stamp < cursor)
    }
}

impl Waiting {
    fn lock(&self) -> std::sync::MutexGuard<'_, Commits> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A commit sent at `sent` succeeded. The notifier may have read it and saved its
    /// cursor already, and then it never waited.
    pub(crate) fn committed(&self, sent: Timestamp) {
        let mut commits = self.lock();
        if !commits.passes(sent) && commits.sent.len() < MOST_WAITING {
            commits.sent.insert(sent);
        }
    }

    /// The notifier saved `cursor`.
    pub(crate) fn saved(&self, cursor: Versionstamp) {
        let mut commits = self.lock();
        commits.passed = commits.passed.max(Some(cursor));
        while commits
            .sent
            .first()
            .is_some_and(|sent| commits.passes(*sent))
        {
            commits.sent.pop_first();
        }
    }

    /// How long the oldest commit still waiting has waited at `now`; zero when none is.
    pub(crate) fn behind(&self, now: Timestamp) -> Duration {
        self.lock().sent.first().map_or(Duration::ZERO, |sent| {
            Duration::try_from(now.duration_since(*sent)).unwrap_or(Duration::ZERO)
        })
    }
}

// ---- The cursor ---------------------------------------------------------------------

/// The cursor's path: the hub's, or the configuration's `notifier_cursor`.
fn cursor_path(settings: &Settings, config: &crate::config::Config) -> anyhow::Result<PathBuf> {
    if let Some(path) = &settings.cursor {
        return Ok(path.clone());
    }
    config.notifier_cursor.clone().context(
        "no home directory to keep the notifier's cursor in: set notifier_cursor in musterd.toml",
    )
}

/// The saved cursor: `None` when there is no file. A file that holds anything but a stamp
/// is an error, never read as no cursor: a mistake there must not re-run the ready scan
/// quietly.
///
/// # Errors
/// When the file can't be read or doesn't hold a stamp.
pub fn read_cursor(path: &Path) -> anyhow::Result<Option<Versionstamp>> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let raw: u64 = text
                .trim()
                .parse()
                .with_context(|| format!("the notifier cursor {} isn't a stamp", path.display()))?;
            Ok(Some(Versionstamp::from_raw(raw)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("can't read {}", path.display())),
    }
}

/// Saves the cursor: written to a file beside it, then renamed over it.
///
/// # Errors
/// When the file can't be written.
pub fn write_cursor(path: &Path, cursor: Versionstamp) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("can't create {}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".new");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, format!("{}\n", cursor.get()))
        .with_context(|| format!("can't write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("can't save {}", path.display()))
}

/// Where the notifier starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// From a saved cursor, reading from the overlap before it.
    Cursor(Versionstamp),
    /// With no cursor: from the clock, after the ready scan (taken at `at`).
    NoCursor {
        /// The feed's starting point, `Versionstamp::at(at)`.
        from: Versionstamp,
        /// When it was taken.
        at: Timestamp,
    },
}

/// The notifier, beside the reaper. It takes its starting point now, from the cursor file or
/// the clock, and runs when polled; [`crate::serve_with_store`] calls it before anything is
/// served and drops it when the API stops. Every `await` in it is safe to stop at: the
/// cursor is saved only after what it covers was written and pushed, so a stop repeats at
/// most the last batch and the overlap, which the inbox writes once.
///
/// # Errors
/// When the cursor can't be read or saved, or the HTTP client can't be built; the server
/// stops with it.
pub fn run<S: Store + 'static>(
    state: AppState<S>,
) -> impl Future<Output = anyhow::Result<()>> + Send {
    let settings = state.notices().settings();
    let begun = state.now();
    let start = cursor_path(&settings, state.config()).and_then(|path| {
        let start = if let Some(cursor) = read_cursor(&path)? {
            Start::Cursor(cursor)
        } else {
            let at = begun;
            Start::NoCursor {
                from: Versionstamp::at(at).unwrap_or(Versionstamp::ZERO),
                at,
            }
        };
        Ok((path, start))
    });
    async move {
        let (path, start) = start?;
        let pusher = Pusher::new(
            state.config().push.webhook.clone(),
            settings.rex_program.clone(),
            settings.push_timeout,
        )?;
        let retry = settings
            .retry
            .unwrap_or_else(|| state.config().push.retry.clone());
        let mut notifier = Notifier::new(state, Arc::new(pusher), path, start, Arc::new(retry));
        notifier.run(start).await
    }
}

// ---- The loop -----------------------------------------------------------------------

struct Notifier<S> {
    state: AppState<S>,
    pusher: Arc<Pusher>,
    cursor_path: PathBuf,
    /// Its place in the change feed: from the overlap before the cursor, or the clock.
    feed: Follower,
    /// How many change sets its pages of the feed ask for: its own, sized by what it read.
    paging: FeedPaging,
    /// The deferral scan's last instant.
    deferrals_since: Timestamp,
    batch: PushBatch<Outgoing>,
    /// Each recipient in the window's batch: its notices there.
    overflow: BTreeMap<AgentId, Open>,
    /// The batches whose pushes haven't all ended, and the cursor each covers.
    pushes: Pushes,
    /// The sweep of the owed pushes listing them, beside the feed: one at a time, stopped
    /// with the notifier.
    sweeping: JoinSet<Option<Sweep>>,
    /// When it sweeps them, and how long a recipient waits after a push that didn't go.
    retry: Arc<RetrySchedule>,
    saved: Option<Versionstamp>,
    /// What it has read of the tasks' histories.
    histories: Histories,
}

/// A recipient's notices in the window's batch: the first one's number, how many the batch
/// holds, at most [`HOLD`], and those past them, left owed in the store.
#[derive(Debug)]
struct Open {
    first: NoticeNumber,
    held: usize,
    spilled: Option<Spill>,
}

/// What a sweep of the owed pushes found: `counter:notices` as it read it before it listed
/// anything, every notice numbered at or above it written since, and the recipients that
/// owe a push, each with its lowest owed number and earliest creation time.
#[derive(Debug)]
struct Sweep {
    below: NoticeNumber,
    owing: Vec<Owing>,
}

impl<S: Store + 'static> Notifier<S> {
    fn new(
        state: AppState<S>,
        pusher: Arc<Pusher>,
        cursor_path: PathBuf,
        start: Start,
        retry: Arc<RetrySchedule>,
    ) -> Self {
        // `seen` is the newest stamp known to have been read ([`Follower::new`]): the
        // cursor, which a read returned before it was saved, or the starting point itself.
        let (first, seen, deferrals_since, saved) = match start {
            Start::Cursor(cursor) => {
                let first = cursor.saturating_sub(OVERLAP);
                let since = Timestamp::from_millisecond(
                    i64::try_from(first.unix_millis()).unwrap_or(i64::MAX),
                )
                .unwrap_or(Timestamp::UNIX_EPOCH);
                (first, cursor, since, Some(cursor))
            }
            Start::NoCursor { from, at } => (from, from, at, None),
        };
        let window = state.config().notifier_batch;
        Self {
            state,
            pusher,
            cursor_path,
            feed: Follower::new(first, seen),
            paging: FeedPaging::background(),
            deferrals_since,
            batch: PushBatch::new(window),
            overflow: BTreeMap::new(),
            pushes: Pushes::default(),
            sweeping: JoinSet::new(),
            retry,
            saved,
            histories: Histories::default(),
        }
    }

    /// Runs from `start`.
    async fn run(&mut self, start: Start) -> anyhow::Result<()> {
        let mut submitted = Submitted::take(Arc::clone(self.state.notices()))?;
        // Nothing touches the store before the clock guard's first reading says the clock is
        // in step: the starting point is already taken, and the guard's reading, which lets
        // writes through, goes first.
        while self.state.vitals().clock() == crate::ClockState::BehindFeed {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if let Start::NoCursor { from, at } = start {
            self.no_cursor_start(from, at).await?;
        }
        let mut tick = tokio::time::interval(POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first sweep at once: what the last process left owed goes first.
        let mut sweeps = tokio::time::interval(self.retry.every());
        sweeps.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(error) = self.poll().await {
                        tracing::warn!(%error, "the notifier's read failed; the next poll tries again");
                    }
                }
                // A backlog: the next page now, not at the next poll, whatever pushes run: a
                // recipient's notices past [`HOLD`] wait in the store, not in memory.
                () = core::future::ready(()), if self.feed.catching_up().is_some() => {
                    let now = self.state.now();
                    if let Err(error) = self.read_page(now).await {
                        tracing::warn!(%error, "the notifier's read failed; the next poll tries again");
                    }
                }
                // The window of the batch ends: its pushes go now, not at the next poll.
                () = tokio::time::sleep(self.batch_wait()), if !self.batch.is_empty() => {}
                Some(submission) = submitted.recv() => self.deliver_submitted(submission).await,
                Some(done) = self.pushes.running.join_next_with_id(), if !self.pushes.running.is_empty() => {
                    self.push_ended(ended(done))?;
                }
                // The sweep lists the owed pushes beside the feed, so a store that can't list
                // them holds back no new notice.
                _ = sweeps.tick(), if self.sweeping.is_empty() => {
                    self.sweeping.spawn(list_owed(self.state.clone()));
                }
                Some(listed) = self.sweeping.join_next(), if !self.sweeping.is_empty() => {
                    if let Ok(Some(sweep)) = listed {
                        self.retry_owed(sweep);
                    }
                }
            }
            self.flush_if_due()?;
        }
    }

    async fn deliver_submitted(&mut self, submission: Submission) {
        let items = submission.notices.into_iter().map(|n| (n, None)).collect();
        let result = self.deliver(items, None).await;
        if let Err(error) = &result {
            tracing::warn!(%error, "the notifier couldn't write submitted notices");
        }
        if let Some(written) = submission.written {
            // A sender that stopped waiting needs no answer.
            let _ = written.send(result.is_ok());
        }
    }

    /// The start with no cursor: the counter raised to the clock, the ready scan, and the
    /// starting point saved as the cursor once the scan's pushes are done.
    async fn no_cursor_start(&mut self, from: Versionstamp, at: Timestamp) -> anyhow::Result<()> {
        let millis = u64::try_from(at.as_millisecond()).unwrap_or(0);
        loop {
            match self.scan(millis, at).await {
                Ok(()) => break,
                Err(error) => {
                    tracing::warn!(%error, "the ready scan at a start with no cursor failed; trying again");
                    tokio::time::sleep(POLL).await;
                }
            }
        }
        self.flush();
        while let Some(done) = self.pushes.running.join_next_with_id().await {
            self.push_ended(ended(done))?;
        }
        self.save(from)?;
        tracing::info!(
            cursor = from.get(),
            "the notifier started with no cursor, from the clock"
        );
        Ok(())
    }

    async fn scan(&mut self, millis: u64, at: Timestamp) -> StoreResult<()> {
        let store = self.state.feed_store();
        store
            .raise_notice_counter(NoticeNumber::new(millis))
            .await?;
        let subscriptions = store.subscriptions(at).await?;
        let ready = ready_scan(store, at).await?;
        for page in ready.chunks(SCAN_PAGE) {
            let notices: Vec<(NewNotice, Option<&HistoryEntry>)> = page
                .iter()
                .flat_map(|(id, rev)| {
                    ready_notices(id, None, &revision_source(*rev), &subscriptions, at)
                })
                .map(|n| (n, None))
                .collect();
            self.deliver(notices, None).await?;
        }
        Ok(())
    }

    /// One poll: a page of the feed and the deferral scan.
    async fn poll(&mut self) -> StoreResult<()> {
        let now = self.state.now();
        self.read_page(now).await?;
        self.deferral_scan(now).await
    }

    /// Reads one page of the feed and delivers its new change sets: past the last full page
    /// while the notifier catches up, otherwise from the overlap before the newest stamp
    /// delivered. A full page leaves it catching up, so the next page is read at once; a
    /// short one, or a read or a write that fails, sends the next read back to the overlap,
    /// at the next poll, where the change sets already delivered are dropped. A catch-up
    /// goes back to the overlap at once past [`CATCH_UP_SPAN`], by the rule on
    /// [`Follower::sort`], which reads no clock.
    async fn read_page(&mut self, now: Timestamp) -> StoreResult<()> {
        let since = self.feed.since();
        let page = self
            .state
            .feed_store()
            .changes_since_paged(since, PAGE, &self.paging)
            .await?;
        let Page { fresh, end } = self.feed.sort_read(page, self.paging.cut_short());
        if !fresh.is_empty() {
            let subscriptions = self.state.feed_store().subscriptions(now).await?;
            for sets in fresh.chunks(READS) {
                // Read together, delivered one at a time in the feed's order: a read that
                // fails stops at its change set, after those before it.
                let store = self.state.feed_store();
                let reads = sets
                    .iter()
                    .map(|set| ready_after(store, set, &subscriptions, now));
                for (set, ready) in sets.iter().zip(join_all(reads).await) {
                    let store = self.state.feed_store();
                    let histories = &mut self.histories;
                    let notices =
                        changeset_notices(store, histories, set, &ready?, &subscriptions, now)
                            .await?;
                    self.deliver(notices, Some(set.versionstamp)).await?;
                    self.feed.delivered(set.versionstamp);
                }
            }
        }
        self.feed.finish(end);
        // The pages read ahead serve the next page of a backlog; caught up, they are let go.
        if self.feed.catching_up().is_none() {
            self.histories.drop_pages();
        }
        Ok(())
    }

    async fn deferral_scan(&mut self, now: Timestamp) -> StoreResult<()> {
        if now <= self.deferrals_since {
            return Ok(());
        }
        let ended = self
            .state
            .feed_store()
            .deferrals_ended(self.deferrals_since, now)
            .await?;
        if !ended.is_empty() {
            let subscriptions = self.state.feed_store().subscriptions(now).await?;
            let mut notices = Vec::new();
            for id in ended {
                let Some((task, parent_defer)) =
                    ready_task(self.state.feed_store(), &id, now).await?
                else {
                    continue;
                };
                let end = [task.defer_until, parent_defer]
                    .into_iter()
                    .flatten()
                    .filter(|t| *t <= now)
                    .max()
                    .unwrap_or(now);
                for n in ready_notices(&id, None, &deferral_source(end), &subscriptions, now) {
                    notices.push((n, None));
                }
            }
            self.deliver(notices, None).await?;
        }
        self.deferrals_since = now;
        Ok(())
    }

    /// The notifier's write: the notices into their inboxes, at most [`WRITE_BATCH`] a
    /// transaction, then the requests waiting on an inbox woken and each notice written now
    /// added to its recipient's push batch. Notices from the feed name their commit's
    /// stamp, `committed`, and each one written counts its lag from it; the scans' and the
    /// submitted ones come from no commit and aren't measured.
    async fn deliver(
        &mut self,
        notices: Vec<(NewNotice, Option<&HistoryEntry>)>,
        committed: Option<Versionstamp>,
    ) -> StoreResult<()> {
        if notices.is_empty() {
            return Ok(());
        }
        // Urgency is the notice's and its source event's (a block's `after`, a breach's verb).
        let sources: HashMap<NoticeKey, &HistoryEntry> = notices
            .iter()
            .filter_map(|(notice, entry)| Some((key(notice), (*entry)?)))
            .collect();
        let new: Vec<NewNotice> = notices.into_iter().map(|(n, _)| n).collect();
        // The batch window is the process's own time, not a moment anything records.
        let now = Timestamp::now();
        for chunk in new.chunks(WRITE_BATCH) {
            let written = self
                .state
                .feed_store()
                .write_notices(chunk.to_vec())
                .await?;
            if written.is_empty() {
                continue;
            }
            self.state
                .metrics()
                .notices_written(written.iter().map(|n| n.kind.as_str()));
            if let Some(stamp) = committed {
                self.state
                    .metrics()
                    .notice_lag(lag(stamp, self.state.now()), written.len());
            }
            self.state.notices().wake();
            for notice in written {
                let source = sources
                    .get(&(
                        notice.agent.clone(),
                        notice.kind,
                        notice.task.clone(),
                        notice.source.clone(),
                    ))
                    .copied();
                let item = Outgoing {
                    urgent: urgent(&notice, source),
                    notice,
                };
                let agent = item.notice.agent.clone();
                let open = self.overflow.entry(agent.clone()).or_insert(Open {
                    first: item.notice.number,
                    held: 0,
                    spilled: None,
                });
                if open.spilled.is_none() && open.held < HOLD {
                    open.held += 1;
                    self.batch.add(agent, item, now);
                } else {
                    Spill::extend(&mut open.spilled, item.notice.number);
                }
            }
        }
        Ok(())
    }

    /// How long until the batch's window ends: the loop wakes then, not at its next poll, so
    /// no push is up to a poll late.
    fn batch_wait(&self) -> Duration {
        window_wait(&self.batch, Timestamp::now())
    }

    /// Pushes the batch once its window has passed, whatever pushes are still running; with
    /// nothing waiting and nothing in flight, saves the cursor past the newest stamp
    /// delivered.
    fn flush_if_due(&mut self) -> anyhow::Result<()> {
        if self.batch.due(Timestamp::now()) {
            self.start_pushes(self.state.now());
        } else if self.batch.is_empty()
            && self.pushes.is_idle()
            && let Some(cursor) = self.feed.newest().and_then(Versionstamp::next)
        {
            self.save(cursor)?;
        }
        Ok(())
    }

    /// Pushes everything waiting now.
    fn flush(&mut self) {
        let now = self.state.now();
        if !self.batch.is_empty() {
            self.start_pushes(now);
        }
    }

    /// Starts a push for each recipient of the batch, except one whose earlier push still
    /// runs: its notices wait, with those of any later batch, for that push to end.
    fn start_pushes(&mut self, now: Timestamp) {
        let batch = self.batch.take();
        let mut overflow = core::mem::take(&mut self.overflow);
        let number = self
            .pushes
            .started(self.feed.newest().and_then(Versionstamp::next), batch.len());
        for (agent, items) in batch {
            let queue = Queue {
                items,
                spilled: overflow.remove(&agent).and_then(|open| open.spilled),
            };
            if self.pushes.busy.contains_key(&agent) {
                let (waiting, batches) = self.pushes.held.entry(agent).or_default();
                waiting.append(queue);
                batches.push(number);
            } else {
                self.spawn_push(agent, queue, vec![number], now);
            }
        }
    }

    fn spawn_push(&mut self, agent: AgentId, queue: Queue, batches: Vec<u64>, now: Timestamp) {
        let run = self
            .pushes
            .running
            .spawn(push_queue(
                self.state.clone(),
                Arc::clone(&self.pusher),
                agent.clone(),
                queue,
                now,
                Arc::clone(&self.retry),
            ))
            .id();
        self.pushes.busy.insert(agent, (run, batches));
    }

    /// Retry through the same gate as the feed's pushes. A wait prevents sending, but
    /// not giving up a push for age. The grouped read tells us when that needs a scan.
    /// Only take notices below the counter the sweep read and below the first notice
    /// waiting for a feed push, including any held behind a running push.
    fn retry_owed(&mut self, sweep: Sweep) {
        let now = tokio::time::Instant::now();
        let cutoff = expiry_cutoff(self.state.now());
        self.pusher
            .keep_only(&sweep.owing.iter().map(|o| o.agent.clone()).collect());
        for owing in sweep.owing {
            let agent = &owing.agent;
            let below = self
                .overflow
                .get(agent)
                .map_or(sweep.below, |open| open.first.min(sweep.below));
            if let Some((_, batches)) = self.pushes.busy.get(agent) {
                // A continuous stream of feed pushes can keep the recipient busy at
                // every sweep. Check age between pushes, never racing a settlement.
                if !batches.is_empty() && owing.oldest <= cutoff {
                    let below = self
                        .pushes
                        .held
                        .get(agent)
                        .and_then(|(queue, _)| queue.items.first())
                        .map_or(below, |item| below.min(item.notice.number));
                    self.pushes
                        .expire_after
                        .insert(agent.clone(), (owing, below));
                }
                continue;
            }
            let retry = self
                .pusher
                .may_retry(agent, now)
                .then(|| Arc::clone(&self.retry));
            if retry.is_some() || owing.oldest <= cutoff {
                self.spawn_sweep(owing, below, retry);
            }
        }
    }

    /// Without a schedule this pass can only give up expired pushes.
    fn spawn_sweep(
        &mut self,
        owing: Owing,
        below: NoticeNumber,
        retry: Option<Arc<RetrySchedule>>,
    ) {
        let agent = owing.agent.clone();
        let run = self
            .pushes
            .running
            .spawn(retry_recipient(
                self.state.clone(),
                Arc::clone(&self.pusher),
                owing,
                below,
                retry,
            ))
            .id();
        // In no batch: the cursor doesn't wait for it.
        self.pushes.busy.insert(agent, (run, Vec::new()));
    }

    /// A recipient's push ended: its notices held since go out now, and the cursor is saved
    /// past the batches all of whose pushes have ended, oldest first.
    fn push_ended(&mut self, run: TaskRun) -> anyhow::Result<()> {
        let Some(agent) = self
            .pushes
            .busy
            .iter()
            .find_map(|(agent, (r, _))| (*r == run).then(|| agent.clone()))
        else {
            return Ok(());
        };
        if let Some((_, batches)) = self.pushes.busy.remove(&agent) {
            self.pushes.ended(&batches);
        }
        if let Some((owing, below)) = self.pushes.expire_after.remove(&agent) {
            self.spawn_sweep(owing, below, None);
        } else if let Some((queue, batches)) = self.pushes.held.remove(&agent) {
            self.spawn_push(agent, queue, batches, self.state.now());
        }
        if let Some(cursor) = self.pushes.passed() {
            self.save(cursor)?;
        }
        Ok(())
    }

    fn save(&mut self, cursor: Versionstamp) -> anyhow::Result<()> {
        if self.saved.is_some_and(|saved| saved >= cursor) {
            return Ok(());
        }
        write_cursor(&self.cursor_path, cursor)?;
        self.saved = Some(cursor);
        self.state.metrics().commits().saved(cursor);
        Ok(())
    }
}

/// The feed's pushes (#219). Each recipient's push of a batch runs on its own, so a push
/// that hangs holds back no other recipient's; a recipient has one push running at a time,
/// so its batches go out in order, the ones that came while it ran as one push after it.
/// The cursor passes a batch only once every push of it and of the batches before it has
/// ended, so a stop repeats at most the batches whose pushes hadn't all ended.
#[derive(Default)]
struct Pushes {
    /// The batches whose pushes haven't all ended, oldest first.
    batches: VecDeque<Batch>,
    /// The next batch's number.
    next: u64,
    /// The pushes running.
    running: JoinSet<()>,
    /// Each recipient with a push running: the push, and the batches its notices came from.
    busy: BTreeMap<AgentId, (TaskRun, Vec<u64>)>,
    /// A busy recipient's notices from the batches started since its push began, and those
    /// batches: its next push, once the running one ends.
    held: BTreeMap<AgentId, (Queue, Vec<u64>)>,
    /// One age check per running feed push, before the next held batch goes out.
    expire_after: BTreeMap<AgentId, (Owing, NoticeNumber)>,
}

/// One recipient's notices waiting for a push, oldest first: the first [`HOLD`] in memory,
/// and past them the rest, left owed in the store, where they were written. Once one is left
/// there every later one is too, so the push takes those in memory and then reads the rest
/// back in order.
#[derive(Debug, Default)]
struct Queue {
    items: Vec<Outgoing>,
    spilled: Option<Spill>,
}

/// A recipient's notices left owed in the store: those from `first` to `last`. Every owed
/// notice of the recipient between them is one of them: its notices are numbered in the
/// order written, and while they are left there each one written is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spill {
    first: NoticeNumber,
    last: NoticeNumber,
}

impl Spill {
    /// `spill` with `number`, the recipient's newest notice, left in the store too.
    fn extend(spill: &mut Option<Self>, number: NoticeNumber) {
        Self::join(
            spill,
            Self {
                first: number,
                last: number,
            },
        );
    }

    /// `spill` with `later`, which follows it, left in the store too.
    fn join(spill: &mut Option<Self>, later: Self) {
        *spill = Some(match *spill {
            Some(spill) => Self {
                first: spill.first,
                last: spill.last.max(later.last),
            },
            None => later,
        });
    }
}

impl Queue {
    /// Adds `later`, the recipient's notices that followed these: those in memory while
    /// fewer than [`HOLD`] are and none is left in the store, the rest left there.
    fn append(&mut self, later: Self) {
        for item in later.items {
            if self.spilled.is_none() && self.items.len() < HOLD {
                self.items.push(item);
            } else {
                Spill::extend(&mut self.spilled, item.notice.number);
            }
        }
        if let Some(spilled) = later.spilled {
            Spill::join(&mut self.spilled, spilled);
        }
    }
}

/// A batch started: the cursor it covers, and how many of its pushes haven't ended.
struct Batch {
    number: u64,
    cursor: Option<Versionstamp>,
    left: usize,
}

impl Pushes {
    /// Records a batch of `pushes` recipients, covering `cursor`; its number.
    fn started(&mut self, cursor: Option<Versionstamp>, pushes: usize) -> u64 {
        let number = self.next;
        self.next += 1;
        self.batches.push_back(Batch {
            number,
            cursor,
            left: pushes,
        });
        number
    }

    /// A push of each of `batches` ended.
    fn ended(&mut self, batches: &[u64]) {
        for batch in &mut self.batches {
            if batches.contains(&batch.number) {
                batch.left = batch.left.saturating_sub(1);
            }
        }
    }

    /// Drops the oldest batches whose pushes have all ended; the newest cursor they cover.
    fn passed(&mut self) -> Option<Versionstamp> {
        let mut cursor = None;
        while let Some(batch) = self.batches.front()
            && batch.left == 0
        {
            cursor = cursor.max(batch.cursor);
            self.batches.pop_front();
        }
        cursor
    }

    /// Whether no push is running or waiting.
    fn is_idle(&self) -> bool {
        self.batches.is_empty()
    }
}

/// Which push a join ended, whether it returned or panicked.
fn ended(done: Result<(TaskRun, ()), tokio::task::JoinError>) -> TaskRun {
    match done {
        Ok((run, ())) => run,
        Err(error) => error.id(),
    }
}

/// The notifier's end of [`Hub::submit`], given back to the hub when the notifier stops, so
/// a notifier started again on the same hub receives too.
struct Submitted {
    hub: Arc<Hub>,
    receiver: Option<mpsc::UnboundedReceiver<Submission>>,
}

impl Submitted {
    fn take(hub: Arc<Hub>) -> anyhow::Result<Self> {
        let receiver = hub
            .submitted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .context("a notifier is already running on this hub")?;
        Ok(Self {
            hub,
            receiver: Some(receiver),
        })
    }

    async fn recv(&mut self) -> Option<Submission> {
        match &mut self.receiver {
            Some(receiver) => receiver.recv().await,
            None => None,
        }
    }
}

impl Drop for Submitted {
    fn drop(&mut self) {
        if let Some(receiver) = self.receiver.take() {
            *self
                .hub
                .submitted
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(receiver);
        }
    }
}

/// How long the loop may sleep for the batch's window: what is left of it, zero once it has
/// passed or when nothing waits (the arm that sleeps is off then).
fn window_wait<T>(batch: &PushBatch<T>, now: Timestamp) -> Duration {
    batch
        .wait(now)
        .and_then(|left| Duration::try_from(left).ok())
        .unwrap_or_default()
}

/// The time from the commit stamped `stamp` to `now`: both are the server host's clock.
fn lag(stamp: Versionstamp, now: Timestamp) -> Duration {
    let millis = i64::try_from(stamp.unix_millis()).unwrap_or(i64::MAX);
    let committed = Timestamp::from_millisecond(millis).unwrap_or(now);
    Duration::try_from(now.duration_since(committed)).unwrap_or(Duration::ZERO)
}

type NoticeKey = (AgentId, NoticeKind, Option<TaskId>, String);

fn key(notice: &NewNotice) -> NoticeKey {
    (
        notice.agent.clone(),
        notice.kind,
        notice.task.clone(),
        notice.source.clone(),
    )
}

/// One sweep's list of the owed pushes ([`Sweep`]): `counter:notices` first, then the
/// recipients that owe a push, in one read ([`Store::owing_recipients`]). A read that fails is
/// logged, counted for `muster doctor` ([`Hub::owed_read_failures`]) and tried again after a
/// poll, [`RETRY_READS`] times in all; then the sweep lists nothing, and the owed pushes wait
/// for the next. A sweep that reads them all clears that count.
async fn list_owed<S: Store>(state: AppState<S>) -> Option<Sweep> {
    let mut failed = 0;
    let below = loop {
        match state.feed_store().notice_counter().await {
            Ok(next) => break next,
            Err(error) => {
                if !read_failed(&state, &mut failed, &error) {
                    return None;
                }
                tokio::time::sleep(POLL).await;
            }
        }
    };
    loop {
        match state.feed_store().owing_recipients().await {
            Ok(owing) => {
                state
                    .notices()
                    .owed_read_failures
                    .store(0, Ordering::Relaxed);
                return Some(Sweep { below, owing });
            }
            Err(error) => {
                if !read_failed(&state, &mut failed, &error) {
                    return None;
                }
                tokio::time::sleep(POLL).await;
            }
        }
    }
}

/// Logs a read of the owed pushes that failed and counts it for `muster doctor`; whether
/// to try again, which it does until [`RETRY_READS`] have failed.
fn read_failed<S: Store>(
    state: &AppState<S>,
    failed: &mut u32,
    error: &muster_store::StoreError,
) -> bool {
    state
        .notices()
        .owed_read_failures
        .fetch_add(1, Ordering::Relaxed);
    *failed += 1;
    if *failed >= RETRY_READS {
        tracing::warn!(%error, "can't read the owed pushes; they wait for the next sweep");
        return false;
    }
    tracing::warn!(%error, "can't read the owed pushes; trying again");
    true
}

/// A provider's pause holds off retries without counting a try. Either a pause or a
/// target read failure still lets the sweep give up old notices.
async fn retry_ready<S: Store>(state: &AppState<S>, pusher: &Pusher, agent: &AgentId) -> bool {
    match state.feed_store().push_target(agent).await {
        Ok(Some(target)) => {
            if let Some(until) = pusher.paused_until(&target, tokio::time::Instant::now()) {
                pusher.hold_off(agent, until);
                return false;
            }
            true
        }
        // The push settles them: nothing is owed without a target.
        Ok(None) => true,
        Err(error) => {
            tracing::warn!(%agent, %error, "can't read the push target; the owed pushes wait for the next sweep");
            false
        }
    }
}

fn expiry_cutoff(now: Timestamp) -> Timestamp {
    now.checked_sub(PUSH_RETRY_WINDOW).unwrap_or(Timestamp::MIN)
}

/// Sweep one recipient from its first owed notice up to (excluding) `below`, a page
/// of [`RETRY_PAGE`] at a time. A failed push ends retries for this sweep. If the
/// listing showed anything a day old, keep checking age even on later pages: a clock
/// step back can put an older notice after a newer one.
async fn retry_recipient<S: Store + 'static>(
    state: AppState<S>,
    pusher: Arc<Pusher>,
    owing: Owing,
    below: NoticeNumber,
    mut retry: Option<Arc<RetrySchedule>>,
) {
    let agent = owing.agent;
    let expire = owing.oldest <= expiry_cutoff(state.now());
    if retry.is_some() && !retry_ready(&state, &pusher, &agent).await {
        retry = None;
    }
    let mut after = NoticeNumber::new(owing.first.get().saturating_sub(1));
    while retry.is_some() || expire {
        let Some(page) = read_owed(&state, &agent, after, RETRY_PAGE).await else {
            return;
        };
        let mine: Vec<PendingPush> = page
            .into_iter()
            .take_while(|owed| owed.notice.number < below)
            .collect();
        let Some(last) = mine.last().map(|owed| owed.notice.number) else {
            break;
        };
        let more = mine.len() == HOLD;
        after = last;
        let now = state.now();
        let most_tries = retry.as_deref().map(RetrySchedule::tries);
        let (items, tries, given_up) = owed_items(mine, now, most_tries);
        if !given_up.is_empty() {
            tracing::warn!(
                %agent,
                notices = given_up.len(),
                "gave up pushing notices after their tries or a day; they stay in the inbox"
            );
            settle(&state, &agent, &given_up, PushSettled::GaveUp(now)).await;
        }
        if let Some(schedule) = &retry
            && !items.is_empty()
            && !push_one(
                state.clone(),
                Arc::clone(&pusher),
                agent.clone(),
                Load::Owed(items),
                tries,
                now,
                schedule,
            )
            .await
        {
            retry = None;
        }
        if !more {
            break;
        }
    }
    if retry.is_some() {
        pusher.owes_none(&agent);
    }
}

/// Holds `agent`'s retries off after a push to `target` that didn't go, its notices having
/// had `tries` tries at most ([`RetrySchedule::wait`]), and for as long as a provider's 429
/// pauses `target`, whichever is later.
fn hold_off(
    pusher: &Pusher,
    agent: &AgentId,
    target: &PushTarget,
    tries: u32,
    retry: &RetrySchedule,
) {
    let now = tokio::time::Instant::now();
    let until = now + retry.wait(tries);
    let until = pusher
        .paused_until(target, now)
        .map_or(until, |paused| paused.max(until));
    pusher.hold_off(agent, until);
}

/// Pushes one recipient's batch to its target within its timeout, and records how it ended
/// ([`Store::settle_pushes`]): done when delivered or filtered out, one more try when it
/// failed, timed out or was paused, and then the recipient's retries held off ([`hold_off`]),
/// its notices having had `tries` tries at most before. One delivered clears that hold, so the
/// recipient's owed notices follow at the next sweep. A recipient with no target now owes
/// nothing; one whose target, or whose notices' urgency, can't be read stays owed, without a try
/// counted. Whether it
/// went: delivered, filtered out, or owed nothing.
async fn push_one<S: Store + 'static>(
    state: AppState<S>,
    pusher: Arc<Pusher>,
    agent: AgentId,
    load: Load,
    tries: u32,
    now: Timestamp,
    retry: &RetrySchedule,
) -> bool {
    let numbers: Vec<NoticeNumber> = match &load {
        Load::New(items) => items.iter().map(|item| item.notice.number).collect(),
        Load::Owed(notices) => notices.iter().map(|notice| notice.number).collect(),
    };
    let attempt = if tries == 0 {
        Attempt::First
    } else {
        Attempt::Repeat
    };
    let target = match state.feed_store().push_target(&agent).await {
        Ok(Some(target)) => target,
        Ok(None) => {
            settle(&state, &agent, &numbers, PushSettled::Done).await;
            return true;
        }
        Err(error) => {
            tracing::warn!(%agent, %error, "can't read the push target; the notices stay in the inbox");
            return false;
        }
    };
    let items = match load {
        Load::New(items) => items,
        Load::Owed(notices) => match judged(state.feed_store(), &target, notices).await {
            Ok(items) => items,
            Err(error) => {
                tracing::warn!(%agent, %error, "can't read how urgent the owed notices are; they wait for the next sweep");
                return false;
            }
        },
    };
    let outcome = pusher
        .push(state.metrics(), &agent, &target, &items, now, attempt)
        .await;
    let went = matches!(outcome, Outcome::Ok | Outcome::Filtered);
    let settled = if went {
        PushSettled::Done
    } else {
        PushSettled::Failed
    };
    settle(&state, &agent, &numbers, settled).await;
    match outcome {
        // The target answers again (the Mac woke, the webhook is back): the recipient's owed
        // pushes go at the next sweep, not after the rest of their wait.
        Outcome::Ok => pusher.owes_none(&agent),
        // Nothing was sent, so nothing says the target answers.
        Outcome::Filtered => {}
        Outcome::Failed | Outcome::Timeout | Outcome::Paused => {
            hold_off(&pusher, &agent, &target, tries.saturating_add(1), retry);
        }
    }
    went
}

/// Pushes one recipient's queue: those in memory first, as one push, then those left owed
/// in the store, read back and pushed a page of [`HOLD`] at a time, in order. A push that
/// doesn't go (failed, timed out, paused) ends it: the notices not pushed stay owed, in the
/// inbox, for the retry ([`retry_recipient`]).
async fn push_queue<S: Store + 'static>(
    state: AppState<S>,
    pusher: Arc<Pusher>,
    agent: AgentId,
    queue: Queue,
    now: Timestamp,
    retry: Arc<RetrySchedule>,
) {
    let Queue { items, spilled } = queue;
    let went = items.is_empty()
        || push_one(
            state.clone(),
            Arc::clone(&pusher),
            agent.clone(),
            Load::New(items),
            0,
            now,
            &retry,
        )
        .await;
    match spilled {
        Some(spilled) if went => read_back(&state, &pusher, &agent, spilled, &retry).await,
        Some(spilled) => tracing::warn!(
            %agent,
            first = spilled.first.get(),
            last = spilled.last.get(),
            "a push didn't go; the notices after it stay owed for the retry"
        ),
        None => {}
    }
}

/// Reads back `agent`'s notices left owed in the store, `spill`, a page of [`HOLD`] at a time,
/// and pushes each page; it stops at a push that doesn't go, or a read that fails
/// [`RETRY_READS`] times, and leaves the rest owed for the retry.
async fn read_back<S: Store + 'static>(
    state: &AppState<S>,
    pusher: &Arc<Pusher>,
    agent: &AgentId,
    spill: Spill,
    retry: &RetrySchedule,
) {
    let mut after = NoticeNumber::new(spill.first.get().saturating_sub(1));
    loop {
        let Some(page) = read_owed(state, agent, after, RETRY_PAGE).await else {
            return;
        };
        let read = page.len();
        let mine: Vec<PendingPush> = page
            .into_iter()
            .take_while(|owed| owed.notice.number <= spill.last)
            .collect();
        let Some(last) = mine.last().map(|owed| owed.notice.number) else {
            return;
        };
        let more = mine.len() == read && read >= HOLD && last < spill.last;
        after = last;
        let tries = mine.iter().map(|owed| owed.tries).max().unwrap_or(0);
        let owed = mine.into_iter().map(|owed| owed.notice).collect();
        let went = push_one(
            state.clone(),
            Arc::clone(pusher),
            agent.clone(),
            Load::Owed(owed),
            tries,
            state.now(),
            retry,
        )
        .await;
        if !went && more {
            tracing::warn!(
                %agent,
                after = last.get(),
                last = spill.last.get(),
                "a push didn't go; the notices after it stay owed for the retry"
            );
        }
        if !went || !more {
            return;
        }
    }
}

/// A page of `agent`'s owed pushes after `after`, tried [`RETRY_READS`] times a poll apart;
/// none when every try failed, each counted for `muster doctor`.
async fn read_owed<S: Store>(
    state: &AppState<S>,
    agent: &AgentId,
    after: NoticeNumber,
    limit: NonZeroU32,
) -> Option<Vec<PendingPush>> {
    let mut tried = 0;
    loop {
        match state.feed_store().pending_pushes(agent, after, limit).await {
            Ok(page) => return Some(page),
            Err(error) => {
                state
                    .notices()
                    .owed_read_failures
                    .fetch_add(1, Ordering::Relaxed);
                tried += 1;
                if tried >= RETRY_READS {
                    tracing::warn!(%agent, %error, "can't read back the owed pushes; they wait for the next sweep");
                    return None;
                }
                tracing::warn!(%agent, %error, "can't read back the owed pushes; trying again");
                tokio::time::sleep(POLL).await;
            }
        }
    }
}

/// Records how a push ended; a store that can't leaves it owed, to be pushed again by the
/// retry, which the recipient drops as a repeat.
async fn settle<S: Store>(
    state: &AppState<S>,
    agent: &AgentId,
    numbers: &[NoticeNumber],
    settled: PushSettled,
) {
    if let Err(error) = state
        .feed_store()
        .settle_pushes(agent, numbers, settled)
        .await
    {
        tracing::warn!(%agent, %error, "can't record how a push ended; the retry pushes it again");
    }
}

/// The notices of one push.
#[derive(Debug)]
enum Load {
    /// As the notifier wrote them, with their urgency.
    New(Vec<Outgoing>),
    /// Read back from the store, which doesn't hold it ([`judged`]).
    Owed(Vec<Notice>),
}

/// One recipient's page of owed pushes as the notices to push, the most tries any of them has
/// had, and the numbers of those to give up: tried `most_tries` times, or made
/// [`PUSH_RETRY_WINDOW`] before `now` or earlier. Without `most_tries` check only age
/// and prepare nothing to send.
fn owed_items(
    page: Vec<PendingPush>,
    now: Timestamp,
    most_tries: Option<u32>,
) -> (Vec<Notice>, u32, Vec<NoticeNumber>) {
    let mut items = Vec::new();
    let mut most = 0;
    let mut given_up = Vec::new();
    let oldest = expiry_cutoff(now);
    for PendingPush { notice, tries } in page {
        if notice.created_at <= oldest || most_tries.is_some_and(|limit| tries >= limit) {
            given_up.push(notice.number);
            continue;
        }
        if most_tries.is_none() {
            continue;
        }
        most = most.max(tries);
        items.push(notice);
    }
    (items, most, given_up)
}

/// Owed notices with the urgency they were written with: a `blocked` is urgent when its source
/// event blocked the task on a person, and a `step` when its source event is a breach. Those
/// events are read from their tasks' histories, each history once, and only for a webhook:
/// `rex` has no use for urgency. One whose task or event is gone is normal.
///
/// # Errors
/// The store's: a notice whose urgency isn't known would be filtered out as normal, and its
/// push dropped.
async fn judged<S: Store>(
    store: &S,
    target: &PushTarget,
    notices: Vec<Notice>,
) -> StoreResult<Vec<Outgoing>> {
    let mut items: Vec<Outgoing> = notices
        .into_iter()
        .map(|notice| Outgoing {
            urgent: urgent(&notice, None),
            notice,
        })
        .collect();
    if *target == PushTarget::Rex {
        return Ok(items);
    }
    let mut wanted: BTreeMap<TaskId, HashMap<EventId, Vec<usize>>> = BTreeMap::new();
    for (i, Outgoing { notice, .. }) in items.iter().enumerate() {
        if matches!(notice.kind, NoticeKind::Blocked | NoticeKind::Step)
            && let (Some(task), Some(event)) = (&notice.task, &notice.event)
        {
            let events = wanted.entry(task.clone()).or_default();
            events.entry(event.clone()).or_default().push(i);
        }
    }
    for (task, mut events) in wanted {
        let mut after = None;
        while !events.is_empty() {
            let Some((page, next)) = history_page(store, &task, after).await? else {
                break;
            };
            for entry in page {
                for i in events.remove(&entry.id).unwrap_or_default() {
                    items[i].urgent = urgent(&items[i].notice, Some(&entry));
                }
            }
            if next.is_none() {
                break;
            }
            after = next;
        }
    }
    Ok(items)
}

// ---- The facts ----------------------------------------------------------------------

/// A task and its parent's deferral, if the task is `open` and ready at `now`
/// ([`muster_core::assess`] over its blockers' statuses, its parent's deferral and its runs).
async fn ready_task<S: Store>(
    store: &S,
    id: &TaskId,
    now: Timestamp,
) -> StoreResult<Option<(Task, Option<Timestamp>)>> {
    let task = match store.task(id).await {
        Ok(task) => task,
        Err(muster_store::StoreError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    if task.status() != Status::Open {
        return Ok(None);
    }
    let links = store.links(id, NonZeroU32::MIN).await?;
    let mut blockers = Vec::new();
    let mut parent_defer = None;
    for link in links.iter().filter(|l| l.to() == id) {
        match link.kind() {
            LinkKind::Blocks => blockers.push(store.task(link.from()).await?.status()),
            LinkKind::ParentOf => parent_defer = store.task(link.from()).await?.defer_until,
            _ => {}
        }
    }
    // A task whose run waits, at CI or an audit, isn't anybody's to start, nor is one spawned
    // for a round that is void.
    let standing = if task.procedure.is_some() || task.serves.is_some() {
        Some(store.run_standing(id).await?)
    } else {
        None
    };
    let spawn_round = match standing {
        Some(standing) if standing.void => SpawnRound::Void,
        // Whom the round excludes is the claim's to say: `ready` lists it for everyone.
        Some(_) if task.serves.is_some() => SpawnRound::Live {
            excluded_authors: None,
        },
        _ => SpawnRound::None,
    };
    let readiness = assess(&ReadinessFacts {
        run_step: standing.and_then(|standing| standing.step),
        spawn_round,
        status: task.status(),
        kind: task.kind,
        claim: task.claim(),
        blocker_statuses: &blockers,
        defer_until: task.defer_until,
        parent_defer_until: parent_defer,
        now,
    });
    Ok(matches!(readiness, Readiness::Ready(_)).then_some((task, parent_defer)))
}

/// The `open` tasks that are ready at `now`, each with its revision, in id order: the scan at
/// a start with no cursor. `Store::ready` lists exactly what [`muster_core::assess`] calls
/// ready; an expired claim, which it also lists, isn't `open`, and is left out. The tasks are
/// never read whole ([`Store::ready_revisions`]): hundreds of ready tasks with large bodies
/// were a reply past the SDK's limit, and the scan, retried every [`POLL`], reset the
/// connection every request shared (GitHub #459).
///
/// # Errors
/// The store's.
pub async fn ready_scan<S: Store>(
    store: &S,
    now: Timestamp,
) -> StoreResult<Vec<(TaskId, Revision)>> {
    store.ready_revisions(now).await
}

// ---- The histories --------------------------------------------------------------------

/// The most text one page of a task's history holds: a run's reports alone can take a whole
/// history past the SDK's reply limit (docs/concurrency.md, "No reply past the SDK's limit").
const HISTORY_BYTES: NonZeroU64 = NonZeroU64::new(4 << 20).expect("not zero");

/// The most events one page of a task's history holds: the store reads the size of each before
/// it reads them.
const HISTORY_ENTRIES: NonZeroU32 = NonZeroU32::new(1_000).expect("not zero");

/// How many tasks' histories [`Histories`] remembers the place of, a few hundred bytes each.
const HISTORIES: usize = 1_000;

/// The most memory [`Histories`] gives to the pages it read ahead, as [`weight`] counts it: as
/// much as the text of four pages of [`HISTORY_BYTES`], and more than 10,000 notes, so tasks
/// whose events alternate keep theirs. A page heavier than this by itself is held alone, until
/// it is read to its end, another page is read or the notifier has caught up with the feed.
const HISTORY_HELD: usize = 16 << 20;

/// About the heap `entry` takes: itself, its short strings, and its `before` and `after`, each
/// allocation as the allocator sizes it.
fn weight(entry: &HistoryEntry) -> usize {
    use serde_json::Value;
    /// What glibc takes for an allocation: 8 bytes of its own, rounded up to 16, 32 at least.
    fn block(bytes: usize) -> usize {
        if bytes == 0 {
            0
        } else {
            (bytes + 8).next_multiple_of(16).max(32)
        }
    }
    /// What the B-tree of a map of `len` fields takes, as it is when built by inserting the
    /// fields in order (as the database's reply is read, and the worst a tree comes out):
    /// each node has room for 11 fields, taken or not, and splits when full into one of 6 and
    /// one of 5, so the leaves of a map of more than 11 fields hold 6 each but the last, and
    /// every 7 further fields (6 and the one that goes up) take a leaf more. The same holds
    /// for the internal nodes above them, with 12 children. Only a run has maps this large.
    fn tree(len: usize) -> usize {
        /// A leaf: its parent, 11 keys and values, and two `u16`; an internal node has the 12
        /// pointers to its children besides.
        const LEAF: usize =
            (8 + 11 * size_of::<String>() + 11 * size_of::<Value>() + 4).next_multiple_of(8);
        const INTERNAL: usize = LEAF + 12 * size_of::<usize>();
        if len == 0 {
            return 0;
        }
        let mut nodes = if len <= 11 {
            1
        } else {
            (len - 11).div_ceil(7) + 1
        };
        let mut bytes = nodes * block(LEAF);
        while nodes > 1 {
            nodes = if nodes <= 12 {
                1
            } else {
                (nodes - 12).div_ceil(7) + 1
            };
            bytes += nodes * block(INTERNAL);
        }
        bytes
    }
    fn of(value: &Value) -> usize {
        match value {
            Value::String(text) => block(text.capacity()),
            Value::Array(items) => {
                let list = block(items.capacity() * size_of::<Value>());
                list + items.iter().map(of).sum::<usize>()
            }
            Value::Object(fields) => {
                let held = fields.iter().map(|(k, v)| block(k.capacity()) + of(v));
                tree(fields.len()) + held.sum::<usize>()
            }
            _ => 0,
        }
    }
    // Its id, its task's project and its actor's two names.
    let names = 4 * block(1);
    let values = [&entry.before, &entry.after];
    let values = values.into_iter().flatten().map(of).sum::<usize>();
    size_of::<HistoryEntry>() + names + values
}

/// A page of `task`'s history after `after`, in commit order, and where the next one starts if
/// more follow; none if the task is gone.
async fn history_page<S: Store>(
    store: &S,
    task: &TaskId,
    after: Option<HistoryPosition>,
) -> StoreResult<Option<(Vec<HistoryEntry>, Option<HistoryPosition>)>> {
    let request = ShowRequest {
        notes: None,
        events: Some(HistoryRequest {
            after,
            limit: HISTORY_ENTRIES,
        }),
        bytes: HISTORY_BYTES,
    };
    match store.show(task, &request).await {
        Ok(page) => Ok(Some((page.events, page.events_next))),
        Err(muster_store::StoreError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// What the notifier has read of the tasks' histories: a task's next event is read on from its
/// last, so a burst of events on one task reads its history once, not once for each. A history
/// only grows at its end, so what was read stays true, and what was read ahead serves the
/// later pages of a backlog, within [`HISTORY_HELD`].
#[derive(Debug, Default)]
struct Histories(HashMap<TaskId, Reading>);

/// How far one task's history was read.
#[derive(Debug, Default)]
struct Reading {
    /// What it says up to `at`.
    past: Past,
    at: Option<HistoryPosition>,
    /// The events after `at` that were read with it.
    ahead: VecDeque<HistoryEntry>,
    /// The [`weight`] of the page they were read in.
    weight: usize,
}

impl Reading {
    /// Reads the events in memory up to the one at `upto`; whether it got there.
    fn reach(&mut self, upto: HistoryPosition) -> bool {
        while let Some(entry) = self.ahead.pop_front() {
            let position = entry.task.as_ref().map(|t| t.position);
            if position > Some(upto) {
                self.ahead.push_front(entry);
                return true;
            }
            self.past.then(&entry);
            self.at = self.at.max(position);
        }
        // A page read to its end gives its buffer back.
        self.ahead = VecDeque::new();
        self.at >= Some(upto)
    }
}

impl Histories {
    /// What `task`'s history says up to the event at `upto`, with it; nothing if the task is
    /// gone.
    async fn past<S: Store>(
        &mut self,
        store: &S,
        task: &TaskId,
        upto: HistoryPosition,
    ) -> StoreResult<Past> {
        if self.0.len() >= HISTORIES && !self.0.contains_key(task) {
            self.0.clear();
        }
        // Out of the map while it is read, so one that fails is read again from its start.
        let mut reading = self.0.remove(task).unwrap_or_default();
        // A change set handled again, after a write that failed.
        if reading.at > Some(upto) {
            reading = Reading::default();
        }
        while !reading.reach(upto) {
            let page = match history_page(store, task, reading.at).await? {
                Some((page, _)) if !page.is_empty() => page,
                _ => break,
            };
            reading.weight = page.iter().map(weight).sum();
            if self.held() + reading.weight > HISTORY_HELD {
                self.drop_pages();
            }
            reading.ahead = page.into();
        }
        let past = reading.past.clone();
        self.0.insert(task.clone(), reading);
        Ok(past)
    }

    /// The [`weight`] of the pages in memory.
    fn held(&self) -> usize {
        let pages = self.0.values().filter(|r| !r.ahead.is_empty());
        pages.map(|r| r.weight).sum()
    }

    /// Lets the pages in memory go, and keeps each history's place.
    fn drop_pages(&mut self) {
        for reading in self.0.values_mut() {
            reading.ahead = VecDeque::new();
        }
    }
}

/// Whether a `ready` about a task in `project` would go to anyone at `now`. Whether a task is
/// ready takes several reads, so they are made only for a subscription that hears of it (#260).
fn ready_is_heard(subscriptions: &[Subscription], project: &ProjectKey, now: Timestamp) -> bool {
    !subscribers(subscriptions, Some(project), NoticeKind::Ready, now).is_empty()
}

/// The tasks that `set` left ready and a subscriber hears of, by the event that did: the task
/// itself for one that can make it ready on its own (`created`, `unblocked`, `reopened`), and
/// for a close each task it blocked. It needs nothing of the change sets before `set`, so
/// several are read at once ([`READS`]).
async fn ready_after<S: Store>(
    store: &S,
    set: &ChangeSet,
    subscriptions: &[Subscription],
    now: Timestamp,
) -> StoreResult<HashMap<EventId, Vec<TaskId>>> {
    let mut found = HashMap::new();
    let heard = |task: &TaskId| ready_is_heard(subscriptions, &task.project, now);
    // A close can leave a task of another project ready, so its links are read for a
    // subscription to any.
    let anywhere = subscriptions
        .iter()
        .any(|s| s.notices.contains(&NoticeKind::Ready) && s.expires_at.is_none_or(|t| t > now));
    if !anywhere {
        return Ok(found);
    }
    for entry in set.entries.iter().filter(|entry| !is_imported(entry)) {
        let Some(task) = entry.task.as_ref().map(|about| &about.id) else {
            continue;
        };
        let candidates = match entry.verb {
            EventVerb::Created | EventVerb::Unblocked | EventVerb::Reopened => vec![task.clone()],
            EventVerb::Closed => store
                .links(task, NonZeroU32::MIN)
                .await?
                .iter()
                .filter(|link| link.kind() == LinkKind::Blocks && link.from() == task)
                .map(|link| link.to().clone())
                .collect(),
            _ => continue,
        };
        let mut ready = Vec::new();
        for candidate in candidates {
            if heard(&candidate) && ready_task(store, &candidate, now).await?.is_some() {
                ready.push(candidate);
            }
        }
        if !ready.is_empty() {
            found.insert(entry.id.clone(), ready);
        }
    }
    Ok(found)
}

/// The notices one change set makes, with the event each came from: each event's own
/// ([`muster_core::event_notices`], [`muster_core::decision_notices`] and, for a run's,
/// [`run_event_notices`]), and a `ready` for each task a close left ready, `ready` being what
/// [`ready_after`] read of the set. An event an import wrote makes none of any kind.
async fn changeset_notices<'a, S: Store>(
    store: &S,
    histories: &mut Histories,
    set: &'a ChangeSet,
    ready: &HashMap<EventId, Vec<TaskId>>,
    subscriptions: &[Subscription],
    now: Timestamp,
) -> StoreResult<Vec<(NewNotice, Option<&'a HistoryEntry>)>> {
    let mut out = Vec::new();
    for entry in &set.entries {
        // Imported history is visible on the feed but never goes to an inbox.
        if is_imported(entry) {
            continue;
        }
        let Some(about) = &entry.task else {
            continue;
        };
        let task = &about.id;
        let holder = match entry.verb {
            EventVerb::NoteAdded => commit_holder(store, histories, set, about).await?,
            _ => None,
        };
        let left_ready = ready.get(&entry.id).map_or(&[][..], Vec::as_slice);
        let facts = EventFacts {
            entry,
            holder: holder.as_ref(),
            ready: left_ready.contains(task),
        };
        let mut notices = event_notices(&facts, subscriptions, now);
        notices.extend(decision_notices(entry, subscriptions, now));
        if entry.verb.records_run() {
            let of_run = run_event_notices(store, histories, set, entry, subscriptions, now);
            notices.extend(of_run.await?);
        }
        out.extend(notices.into_iter().map(|notice| (notice, Some(entry))));
        if entry.verb == EventVerb::Closed {
            let source = event_source(&entry.id);
            for dependant in left_ready {
                let notices =
                    ready_notices(dependant, Some(&entry.id), &source, subscriptions, now);
                out.extend(notices.into_iter().map(|notice| (notice, Some(entry))));
            }
        }
    }
    Ok(out)
}

/// The notices of `entry`, a run's event ([`muster_core::run_notices`]), with the facts it
/// takes: the run, its last send-back and its open decisions as the task's history has them at
/// the event, the definition the run pinned, where the commit found the run, and who holds the
/// task and the one the event made void.
async fn run_event_notices<S: Store>(
    store: &S,
    histories: &mut Histories,
    set: &ChangeSet,
    entry: &HistoryEntry,
    subscriptions: &[Subscription],
    now: Timestamp,
) -> StoreResult<Vec<NewNotice>> {
    let (Some(about), Some(change)) = (&entry.task, RunMove::of(entry)) else {
        return Ok(Vec::new());
    };
    let task = &about.id;
    let past = histories.past(store, task, about.position).await?;
    let current = match store.task(task).await {
        Ok(task) => task,
        Err(muster_store::StoreError::NotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    // An import's `procedure_started` doesn't name the run it brought: the task does.
    let run = past
        .run
        .or_else(|| current.procedure.as_deref().and_then(RunLabel::of));
    let definition = match &run {
        Some(run) => {
            let version = Some(run.version);
            match store.get_procedure(&task.project, &run.name, version).await {
                Ok(found) => Some(found.definition),
                Err(muster_store::StoreError::NotFound(_)) => None,
                Err(e) => return Err(e),
            }
        }
        None => None,
    };
    // The commit's run events about the task, in order.
    let mut moves: Vec<_> = set
        .entries
        .iter()
        .filter_map(|e| {
            let of = e.task.as_ref().filter(|t| &t.id == task)?;
            Some((of.position, RunMove::of(e)?))
        })
        .collect();
    moves.sort_by_key(|(position, _)| *position);
    let last = moves
        .last()
        .is_none_or(|(position, _)| *position == about.position);
    // A round that is void stays so and its task can't be claimed again, so whoever holds it
    // now held it then.
    let voided_holder = match change.voided() {
        Some(voided) => match store.task(voided).await {
            Ok(voided) => voided.claim().map(|claim| claim.agent.clone()),
            Err(muster_store::StoreError::NotFound(_)) => None,
            Err(e) => return Err(e),
        },
        None => None,
    };
    // An open decision is never dropped from its task, so one that was open then and isn't
    // there now has been answered since.
    let asks_person = current
        .decisions
        .iter()
        .filter(|d| past.open.contains(&d.n) && d.to == DecisionAddressee::Person)
        .map(|d| d.n)
        .collect();
    let ready = last
        && past.holder.is_none()
        && ready_is_heard(subscriptions, &task.project, now)
        && ready_task(store, task, now).await?.is_some();
    let facts = RunFacts {
        entry,
        change: &change,
        last,
        origin: moves.first().and_then(|(_, first)| first.origin()),
        run: run.as_ref(),
        definition: definition.as_ref(),
        back: past.back.as_ref(),
        holder: past.holder.as_ref(),
        voided_holder: voided_holder.as_ref(),
        asks_person: &asks_person,
        ready,
    };
    Ok(run_notices(&facts, subscriptions, now))
}

/// Whether an event of this verb says by itself who holds its task after it, as
/// [`Past::then`] reads it.
const fn sets_holder(verb: EventVerb) -> bool {
    matches!(
        verb,
        EventVerb::Claimed
            | EventVerb::Revived
            | EventVerb::Expired
            | EventVerb::Released
            | EventVerb::Closed
            | EventVerb::Blocked
    )
}

/// The holder of `task`'s claim when a commit began: from the `before` of an event of the
/// same change set that ended the claim, or else from the task's history up to `event`, the
/// change set's own part of it if that already says.
async fn commit_holder<S: Store>(
    store: &S,
    histories: &mut Histories,
    set: &ChangeSet,
    event: &EventTask,
) -> StoreResult<Option<AgentId>> {
    let ended = set
        .entries
        .iter()
        .filter(|e| e.task.as_ref().is_some_and(|t| t.id == event.id))
        .find_map(|e| snapshot_holder(e.before.as_ref()));
    if ended.is_some() {
        return Ok(ended);
    }
    // Otherwise the task's history up to the event says who held it: a claim or a revive
    // starts a holder, an event that ends the claim ends it. The last of those decides,
    // whatever came before, so when the commit wrote it (a close of a task nobody held, whose
    // report is a note after it) the history isn't read (#260).
    let position = |e: &HistoryEntry| e.task.as_ref().map(|t| t.position);
    let decides = set
        .entries
        .iter()
        .filter(|e| e.task.as_ref().is_some_and(|t| t.id == event.id))
        .filter(|e| position(e) < Some(event.position) && sets_holder(e.verb))
        .max_by_key(|e| position(e));
    if let Some(entry) = decides {
        let mut past = Past::default();
        past.then(entry);
        return Ok(past.holder);
    }
    let past = histories.past(store, &event.id, event.position).await?;
    Ok(past.holder)
}

#[cfg(test)]
pub(crate) mod tests;
