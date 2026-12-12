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
//! is read there, with no clock involved. What it holds is one page of change sets and the
//! notices waiting for their push, never the feed from the overlap to the end, which after
//! a burst of writes ran to gigabytes (#236). For each new change set it works out who is told
//! ([`muster_core::event_notices`]: the holder of the claim each commit began with, and the
//! subscribers), and which tasks it left ready, and writes the notices into the inboxes
//! ([`Store::write_notices`], at most [`WRITE_BATCH`] a transaction, each written once). The
//! notices written wait per recipient for the batch window ([`muster_core::PushBatch`],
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
//! try when it failed, timed out or was paused. A notifier that starts pushes again every
//! notice still owed, so a crash between the write and the push repeats the push: `rex` push
//! is at least once (docs/notices.md, "Delivery guarantees"). That retry runs beside the
//! feed, not ahead of it, so owed pushes that hang, or a store that can't list them, hold
//! back no new notice; it takes only notices made before the notifier started, whose pushes
//! the feed never makes again.
//! It gives a push up after [`PUSH_TRIES`] tries or [`PUSH_RETRY_WINDOW`] after the notice
//! was made, recorded for `muster doctor`'s `pending_pushes`.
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
use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, EventFacts, EventVerb, HistoryEntry, LinkKind, NewNotice, Notice, NoticeKind,
    NoticeNumber, PushBatch, Readiness, ReadinessFacts, Status, Subscription, Task, TaskId,
    Versionstamp, assess, deferral_source, event_notices, event_source, ready_notices,
    revision_source, snapshot_blocked_on, snapshot_holder,
};
use muster_store::{ChangeSet, PendingPush, PushSettled, ReadyQuery, Store, StoreResult};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{Id as TaskRun, JoinSet};

use crate::AppState;
use crate::push::{Outcome, Outgoing, PUSH_TIMEOUT, Pusher, urgent};

/// How often the notifier reads the change feed.
pub const POLL: Duration = Duration::from_secs(1);

/// How far before the newest stamp it has seen each read starts again (ADR 0004).
pub const OVERLAP: SignedDuration = SignedDuration::from_secs(5);

/// How far past the newest stamp read when it last went back to the overlap a catch-up
/// delivers before it goes back again, in stamp space. A commit visible up to
/// `OVERLAP - CATCH_UP_SPAN` after its stamp is never skipped (the proof is on the
/// notifier's `read_page`).
pub const CATCH_UP_SPAN: SignedDuration = SignedDuration::from_secs(1);

/// The change sets one read of the feed asks for (ADR 0004's default page).
pub const PAGE: NonZeroU32 = NonZeroU32::new(100).expect("not zero");

/// The most notices one transaction writes.
pub const WRITE_BATCH: usize = 100;

/// How many ready tasks the scan at a start with no cursor writes notices for at a time.
pub const SCAN_PAGE: usize = 50;

/// The most of one recipient's notices waiting for a push that the notifier keeps in memory
/// in each place: its window's batch, and its notices held behind a push still running. The
/// rest stay owed in the store, read back a page of this size at a time, so no push carries
/// more. It is the feed's page, the write's batch and an inbox answer: a `rex` push of 100
/// lines is a few kilobytes, far under one argument's 128 KiB limit on Linux, and a `muster`
/// body of 100 notices tens of kilobytes; the provider formats show 10 lines of any batch.
pub const HOLD: usize = 100;

/// How many owed pushes a starting notifier reads at a time.
pub const RETRY_PAGE: NonZeroU32 = NonZeroU32::new(100).expect("not zero");

/// The tries after which a push is given up: the first push and four restarts.
pub const PUSH_TRIES: u32 = 5;

/// How long after a notice was made a starting notifier still pushes it.
pub const PUSH_RETRY_WINDOW: SignedDuration = SignedDuration::from_hours(24);

/// How many times a starting notifier tries to read a page of the owed pushes before it
/// leaves them for the next start.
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
    /// The reads of the owed pushes that failed since this process started, which
    /// `muster doctor`'s `pending_pushes` reports.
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

    /// How many reads of the owed pushes failed since this process started.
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
    // Before anything this process makes a notice from: the owed-push retry takes only
    // notices made earlier, so it never pushes again one the scan or the feed owns.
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
        let mut notifier = Notifier::new(state, Arc::new(pusher), path, start);
        notifier.run(start, begun).await
    }
}

// ---- The loop -----------------------------------------------------------------------

struct Notifier<S> {
    state: AppState<S>,
    pusher: Arc<Pusher>,
    cursor_path: PathBuf,
    /// Where the first read starts: the overlap before the cursor, or the clock.
    first: Versionstamp,
    newest: Option<Versionstamp>,
    /// Where the next read starts while the notifier catches up: past the last full page.
    catching_up: Option<Versionstamp>,
    /// The last stamp a catch-up delivers before it reads the overlap again:
    /// [`CATCH_UP_SPAN`] past `seen` when the last reading of the overlap began.
    bound: Versionstamp,
    /// The newest stamp any read of the feed has returned, delivered or not.
    seen: Versionstamp,
    delivered: BTreeSet<Versionstamp>,
    /// The deferral scan's last instant.
    deferrals_since: Timestamp,
    batch: PushBatch<Outgoing>,
    /// Each recipient in the window's batch: how many of its notices the batch holds, at
    /// most [`HOLD`], and those past them, left owed in the store.
    overflow: BTreeMap<AgentId, (usize, Option<Spill>)>,
    /// The batches whose pushes haven't all ended, and the cursor each covers.
    pushes: Pushes,
    /// The retry of the owed pushes, beside the feed; stopped with the notifier.
    retrying: JoinSet<()>,
    saved: Option<Versionstamp>,
}

impl<S: Store + 'static> Notifier<S> {
    fn new(state: AppState<S>, pusher: Arc<Pusher>, cursor_path: PathBuf, start: Start) -> Self {
        // `seen` starts at the newest stamp known to have been read: the cursor, which a
        // read returned before it was saved, or with no cursor the starting point itself,
        // past which nothing has been read. A stamp no read has returned would let the first
        // catch-up run past a commit that is still to become visible.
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
            first,
            newest: None,
            catching_up: None,
            // The start reads from `first` as a reading of the overlap does.
            bound: stamp_after(seen, CATCH_UP_SPAN),
            seen,
            delivered: BTreeSet::new(),
            deferrals_since,
            batch: PushBatch::new(window),
            overflow: BTreeMap::new(),
            pushes: Pushes::default(),
            retrying: JoinSet::new(),
            saved,
        }
    }

    /// Runs from `start`; `begun` is the instant [`run`] was called, before any notice this
    /// process writes was made.
    async fn run(&mut self, start: Start, begun: Timestamp) -> anyhow::Result<()> {
        let mut submitted = Submitted::take(Arc::clone(self.state.notices()))?;
        // Nothing touches the store before the clock guard's first reading says the clock is
        // in step: the starting point is already taken, and the guard's reading, which lets
        // writes through, goes first.
        while self.state.vitals().clock() == crate::ClockState::BehindFeed {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // `begun`, not now: the scan at a start with no cursor writes its notices at the
        // start's instant, and the reaper may hand over a warning made before now.
        self.retrying.spawn(retry_owed(
            self.state.clone(),
            Arc::clone(&self.pusher),
            begun,
        ));
        if let Start::NoCursor { from, at } = start {
            self.no_cursor_start(from, at).await?;
        }
        let mut tick = tokio::time::interval(POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(error) = self.poll().await {
                        tracing::warn!(%error, "the notifier's read failed; the next poll tries again");
                    }
                }
                // A backlog: the next page now, not at the next poll, whatever pushes run: a
                // recipient's notices past [`HOLD`] wait in the store, not in memory.
                () = core::future::ready(()), if self.catching_up.is_some() => {
                    let now = self.state.now();
                    if let Err(error) = self.read_page(now).await {
                        tracing::warn!(%error, "the notifier's read failed; the next poll tries again");
                    }
                }
                Some(submission) = submitted.recv() => self.deliver_submitted(submission).await,
                Some(done) = self.pushes.running.join_next_with_id(), if !self.pushes.running.is_empty() => {
                    self.push_ended(ended(done))?;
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
        let store = self.state.store();
        store
            .raise_notice_counter(NoticeNumber::new(millis))
            .await?;
        let subscriptions = store.subscriptions(at).await?;
        let ready = ready_scan(store, at).await?;
        for page in ready.chunks(SCAN_PAGE) {
            let notices: Vec<(NewNotice, Option<&HistoryEntry>)> = page
                .iter()
                .flat_map(|task| {
                    ready_notices(
                        &task.id,
                        None,
                        &revision_source(task.rev),
                        &subscriptions,
                        at,
                    )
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
    /// seen. A full page leaves it catching up, so the next page is read at once; a short
    /// one, or a read or a write that fails, sends the next read back to the overlap, at the
    /// next poll, where the change sets already delivered are dropped.
    ///
    /// A catch-up delivers nothing past `bound`: at the first change set beyond it, it reads
    /// the overlap again at once, from `OVERLAP` before the newest stamp delivered, and the
    /// bound moves to [`CATCH_UP_SPAN`] past the newest stamp read so far (`seen`), which is
    /// past that change set, so the catch-up always moves on. No commit that becomes
    /// visible within `OVERLAP - CATCH_UP_SPAN` of its stamp `s` is skipped, and no clock is
    /// read. A read returns only stamps that exist when it is made, so once a read has
    /// returned a stamp past `s + visible`, `s` is visible to every read after it; until
    /// then `seen`, and with it every bound set and every stamp delivered, stays under
    /// `s + visible + CATCH_UP_SPAN`. The first reading of the overlap after that read (at
    /// the bound, or at a poll once a page comes back short) therefore starts at or before
    /// `s` and finds it. If no such read comes, the writes have stopped, the pages come back
    /// short, and each poll reads the overlap from before `s` until it is visible.
    async fn read_page(&mut self, now: Timestamp) -> StoreResult<()> {
        let since = match self.catching_up.take() {
            Some(next) => next,
            None => self.reread(),
        };
        let page = self.state.store().changes_since(since, PAGE).await?;
        let full = page.len() >= usize::try_from(PAGE.get()).unwrap_or(usize::MAX);
        let last = page.last().map(|set| set.versionstamp);
        if let Some(last) = last {
            self.seen = self.seen.max(last);
        }
        let bound = self.bound;
        let mut fresh: Vec<ChangeSet> = page
            .into_iter()
            .filter(|set| !self.delivered.contains(&set.versionstamp))
            .collect();
        let past_bound = fresh.iter().position(|set| set.versionstamp > bound);
        if let Some(at) = past_bound {
            fresh.truncate(at);
        }
        if !fresh.is_empty() {
            let subscriptions = self.state.store().subscriptions(now).await?;
            for set in &fresh {
                let notices =
                    changeset_notices(self.state.store(), set, &subscriptions, now).await?;
                self.deliver(notices, Some(set.versionstamp)).await?;
                self.delivered.insert(set.versionstamp);
                self.newest = Some(
                    self.newest
                        .map_or(set.versionstamp, |n| n.max(set.versionstamp)),
                );
            }
        }
        if let Some(newest) = self.newest {
            let floor = newest.saturating_sub(OVERLAP);
            self.delivered.retain(|stamp| *stamp >= floor);
        }
        self.catching_up = if past_bound.is_some() {
            Some(self.reread())
        } else {
            last.and_then(Versionstamp::next).filter(|_| full)
        };
        Ok(())
    }

    /// Where a reading of the overlap starts, `OVERLAP` before the newest stamp delivered;
    /// the catch-up from it delivers up to [`CATCH_UP_SPAN`] past the newest stamp read.
    fn reread(&mut self) -> Versionstamp {
        self.bound = stamp_after(self.seen, CATCH_UP_SPAN);
        self.newest
            .map_or(self.first, |newest| newest.saturating_sub(OVERLAP))
    }

    async fn deferral_scan(&mut self, now: Timestamp) -> StoreResult<()> {
        if now <= self.deferrals_since {
            return Ok(());
        }
        let ended = self
            .state
            .store()
            .deferrals_ended(self.deferrals_since, now)
            .await?;
        if !ended.is_empty() {
            let subscriptions = self.state.store().subscriptions(now).await?;
            let mut notices = Vec::new();
            for id in ended {
                let Some((task, parent_defer)) = ready_task(self.state.store(), &id, now).await?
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
        // Urgency is the notice's and its source event's (a block's `after`).
        let mut blocked_on = HashMap::new();
        for (notice, entry) in &notices {
            if let Some(entry) = entry {
                blocked_on.insert(key(notice), snapshot_blocked_on(entry.after.as_ref()));
            }
        }
        let new: Vec<NewNotice> = notices.into_iter().map(|(n, _)| n).collect();
        // The batch window is the process's own time, not a moment anything records.
        let now = Timestamp::now();
        for chunk in new.chunks(WRITE_BATCH) {
            let written = self.state.store().write_notices(chunk.to_vec()).await?;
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
                let on = blocked_on
                    .get(&(
                        notice.agent.clone(),
                        notice.kind,
                        notice.task.clone(),
                        notice.source.clone(),
                    ))
                    .copied()
                    .flatten();
                let item = Outgoing {
                    urgent: urgent(&notice, on),
                    notice,
                };
                let agent = item.notice.agent.clone();
                let (held, spilled) = self.overflow.entry(agent.clone()).or_default();
                if spilled.is_none() && *held < HOLD {
                    *held += 1;
                    self.batch.add(agent, item, now);
                } else {
                    Spill::extend(spilled, item.notice.number);
                }
            }
        }
        Ok(())
    }

    /// Pushes the batch once its window has passed, whatever pushes are still running; with
    /// nothing waiting and nothing in flight, saves the cursor past the newest stamp
    /// delivered.
    fn flush_if_due(&mut self) -> anyhow::Result<()> {
        if self.batch.due(Timestamp::now()) {
            self.start_pushes(self.state.now());
        } else if self.batch.is_empty()
            && self.pushes.is_idle()
            && let Some(cursor) = self.newest.and_then(Versionstamp::next)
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
            .started(self.newest.and_then(Versionstamp::next), batch.len());
        for (agent, items) in batch {
            let queue = Queue {
                items,
                spilled: overflow.remove(&agent).and_then(|(_, spilled)| spilled),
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
            ))
            .id();
        self.pushes.busy.insert(agent, (run, batches));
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
        if let Some((queue, batches)) = self.pushes.held.remove(&agent) {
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

/// The first stamp `by` after `stamp`'s millisecond, in stamp space.
fn stamp_after(stamp: Versionstamp, by: SignedDuration) -> Versionstamp {
    let by = u64::try_from(by.as_millis()).unwrap_or(0);
    let millis = stamp.unix_millis().saturating_add(by);
    Versionstamp::from_raw(millis.saturating_mul(1 << 16))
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

/// Pushes again every notice made before `started` that is still owed its push, a page at a
/// time: those a crash left between their write and their push, and those whose push failed
/// before. It runs beside the feed, so it holds back no new notice, and it leaves alone the
/// notices made since, whose pushes the feed's batches own. One tried [`PUSH_TRIES`] times,
/// or made [`PUSH_RETRY_WINDOW`] ago or more, is given up instead. A read that fails is
/// logged, counted for `muster doctor` ([`Hub::owed_read_failures`]) and tried again after a
/// poll, [`RETRY_READS`] times in all; then the rest waits for the next start.
async fn retry_owed<S: Store + 'static>(
    state: AppState<S>,
    pusher: Arc<Pusher>,
    started: Timestamp,
) {
    let mut after = None;
    let mut failed = 0;
    loop {
        let page = match state
            .store()
            .pending_pushes(after.clone(), RETRY_PAGE)
            .await
        {
            Ok(page) => page,
            Err(error) => {
                state
                    .notices()
                    .owed_read_failures
                    .fetch_add(1, Ordering::Relaxed);
                failed += 1;
                if failed >= RETRY_READS {
                    tracing::warn!(%error, "can't read the owed pushes; they wait for the next start");
                    return;
                }
                tracing::warn!(%error, "can't read the owed pushes; trying again");
                tokio::time::sleep(POLL).await;
                continue;
            }
        };
        let full = page.len() >= usize::try_from(RETRY_PAGE.get()).unwrap_or(usize::MAX);
        let Some(last) = page.last() else {
            return;
        };
        after = Some((last.notice.agent.clone(), last.notice.number));
        let page: Vec<PendingPush> = page
            .into_iter()
            .filter(|owed| owed.notice.created_at < started)
            .collect();
        let now = state.now();
        let (batch, given_up) = owed_batch(state.store(), page, now).await;
        for (agent, numbers) in given_up {
            tracing::warn!(
                %agent,
                notices = numbers.len(),
                "gave up pushing notices after {PUSH_TRIES} tries or a day; they stay in the inbox"
            );
            settle(&state, &agent, &numbers, PushSettled::GaveUp(now)).await;
        }
        push_all(&state, &pusher, batch, now).await;
        if !full {
            return;
        }
    }
}

/// Pushes each recipient's batch to its target, all at once, each within its timeout, and
/// records how each ended ([`Store::settle_pushes`]): done when delivered or filtered out,
/// one more try when it failed, timed out or was paused. A recipient with no target now owes
/// nothing; one whose target can't be read stays owed, without a try counted.
async fn push_all<S: Store + 'static>(
    state: &AppState<S>,
    pusher: &Arc<Pusher>,
    batch: BTreeMap<AgentId, Vec<Outgoing>>,
    now: Timestamp,
) {
    let mut sends = JoinSet::new();
    for (agent, items) in batch {
        sends.spawn(push_one(
            state.clone(),
            Arc::clone(pusher),
            agent,
            items,
            now,
        ));
    }
    while sends.join_next().await.is_some() {}
}

/// Pushes one recipient's batch to its target within its timeout, and records how it ended,
/// as [`push_all`] says. Whether it went: delivered, filtered out, or owed nothing.
async fn push_one<S: Store + 'static>(
    state: AppState<S>,
    pusher: Arc<Pusher>,
    agent: AgentId,
    items: Vec<Outgoing>,
    now: Timestamp,
) -> bool {
    let numbers: Vec<NoticeNumber> = items.iter().map(|item| item.notice.number).collect();
    let target = match state.store().push_target(&agent).await {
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
    let outcome = pusher
        .push(state.metrics(), &agent, &target, &items, now)
        .await;
    let went = matches!(outcome, Outcome::Ok | Outcome::Filtered);
    let settled = if went {
        PushSettled::Done
    } else {
        PushSettled::Failed
    };
    settle(&state, &agent, &numbers, settled).await;
    went
}

/// Pushes one recipient's queue: those in memory first, as one push, then those left owed
/// in the store, read back and pushed a page of [`HOLD`] at a time, in order. A push that
/// doesn't go (failed, timed out, paused) ends it, as a failed push isn't tried again while
/// `musterd` runs: the notices not pushed stay owed, in the inbox, for the next start.
async fn push_queue<S: Store + 'static>(
    state: AppState<S>,
    pusher: Arc<Pusher>,
    agent: AgentId,
    queue: Queue,
    now: Timestamp,
) {
    let Queue { items, spilled } = queue;
    let went = items.is_empty()
        || push_one(
            state.clone(),
            Arc::clone(&pusher),
            agent.clone(),
            items,
            now,
        )
        .await;
    match spilled {
        Some(spilled) if went => read_back(&state, &pusher, &agent, spilled).await,
        Some(spilled) => tracing::warn!(
            %agent,
            first = spilled.first.get(),
            last = spilled.last.get(),
            "a push didn't go; the notices after it stay owed for the next start"
        ),
        None => {}
    }
}

/// Reads back `agent`'s notices left owed in the store, `spill`, a page of [`HOLD`] at a time,
/// and pushes each page; it stops at a push that doesn't go, or a read that fails
/// [`RETRY_READS`] times, and leaves the rest owed for the next start.
async fn read_back<S: Store + 'static>(
    state: &AppState<S>,
    pusher: &Arc<Pusher>,
    agent: &AgentId,
    spill: Spill,
) {
    let limit = u32::try_from(HOLD)
        .ok()
        .and_then(NonZeroU32::new)
        .unwrap_or(RETRY_PAGE);
    let mut after = NoticeNumber::new(spill.first.get().saturating_sub(1));
    loop {
        let Some(page) = read_owed(state, agent, after, limit).await else {
            return;
        };
        let read = page.len();
        let mine: Vec<Notice> = page
            .into_iter()
            .map(|owed| owed.notice)
            .take_while(|notice| notice.agent == *agent && notice.number <= spill.last)
            .collect();
        let Some(last) = mine.last().map(|notice| notice.number) else {
            return;
        };
        let more = mine.len() == read && read >= HOLD && last < spill.last;
        after = last;
        let mut items = Vec::with_capacity(mine.len());
        for notice in mine {
            let on = blocked_on(state.store(), &notice).await;
            items.push(Outgoing {
                urgent: urgent(&notice, on),
                notice,
            });
        }
        let went = push_one(
            state.clone(),
            Arc::clone(pusher),
            agent.clone(),
            items,
            state.now(),
        )
        .await;
        if !went && more {
            tracing::warn!(
                %agent,
                after = last.get(),
                last = spill.last.get(),
                "a push didn't go; the notices after it stay owed for the next start"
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
        match state
            .store()
            .pending_pushes(Some((agent.clone(), after)), limit)
            .await
        {
            Ok(page) => return Some(page),
            Err(error) => {
                state
                    .notices()
                    .owed_read_failures
                    .fetch_add(1, Ordering::Relaxed);
                tried += 1;
                if tried >= RETRY_READS {
                    tracing::warn!(%agent, %error, "can't read back the owed pushes; they wait for the next start");
                    return None;
                }
                tracing::warn!(%agent, %error, "can't read back the owed pushes; trying again");
                tokio::time::sleep(POLL).await;
            }
        }
    }
}

/// Records how a push ended; a store that can't leaves it owed, to be pushed again at the
/// next start, which the recipient drops as a repeat.
async fn settle<S: Store>(
    state: &AppState<S>,
    agent: &AgentId,
    numbers: &[NoticeNumber],
    settled: PushSettled,
) {
    if let Err(error) = state.store().settle_pushes(agent, numbers, settled).await {
        tracing::warn!(%agent, %error, "can't record how a push ended; it is tried again at the next start");
    }
}

/// The owed pushes of one page as one batch per recipient, and those to give up: tried
/// [`PUSH_TRIES`] times, or made [`PUSH_RETRY_WINDOW`] before `now` or earlier. Each keeps the
/// urgency it was written with: a `blocked` is urgent when its source event blocked the task
/// on a person.
async fn owed_batch<S: Store>(
    store: &S,
    page: Vec<PendingPush>,
    now: Timestamp,
) -> (
    BTreeMap<AgentId, Vec<Outgoing>>,
    BTreeMap<AgentId, Vec<NoticeNumber>>,
) {
    let mut batch: BTreeMap<AgentId, Vec<Outgoing>> = BTreeMap::new();
    let mut given_up: BTreeMap<AgentId, Vec<NoticeNumber>> = BTreeMap::new();
    let oldest = now.checked_sub(PUSH_RETRY_WINDOW).unwrap_or(Timestamp::MIN);
    for PendingPush { notice, tries } in page {
        if tries >= PUSH_TRIES || notice.created_at <= oldest {
            given_up
                .entry(notice.agent.clone())
                .or_default()
                .push(notice.number);
            continue;
        }
        let on = blocked_on(store, &notice).await;
        batch
            .entry(notice.agent.clone())
            .or_default()
            .push(Outgoing {
                urgent: urgent(&notice, on),
                notice,
            });
    }
    (batch, given_up)
}

/// What a `blocked` notice's source event blocked its task on, from the task's history; none
/// for another kind, or when the history can't be read.
async fn blocked_on<S: Store>(store: &S, notice: &Notice) -> Option<muster_core::BlockedOn> {
    if notice.kind != NoticeKind::Blocked {
        return None;
    }
    let (Some(task), Some(event)) = (&notice.task, &notice.event) else {
        return None;
    };
    let events = store.events(task).await.ok()?;
    events
        .iter()
        .find(|e| e.id == *event)
        .and_then(|e| snapshot_blocked_on(e.after.as_ref()))
}

// ---- The facts ----------------------------------------------------------------------

/// A task and its parent's deferral, if the task is `open` and ready at `now`
/// ([`muster_core::assess`] over its blockers' statuses and its parent's deferral).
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
    let readiness = assess(&ReadinessFacts {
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

/// The `open` tasks that are ready at `now`, in id order: the scan at a start with no
/// cursor. `Store::ready` lists exactly what [`muster_core::assess`] calls ready; an expired
/// claim, which it also lists, isn't `open`, and is left out.
///
/// # Errors
/// The store's.
pub async fn ready_scan<S: Store>(store: &S, now: Timestamp) -> StoreResult<Vec<Task>> {
    let query = ReadyQuery {
        project: None,
        labels: BTreeSet::new(),
        limit: NonZeroU32::MAX,
    };
    let mut ready: Vec<Task> = store
        .ready(&query, now)
        .await?
        .into_iter()
        .filter(|t| t.status() == Status::Open)
        .collect();
    ready.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(ready)
}

/// The notices one change set makes, with the event each came from: each event's own
/// ([`muster_core::event_notices`]), and a `ready` for each task a close left ready.
async fn changeset_notices<'a, S: Store>(
    store: &S,
    set: &'a ChangeSet,
    subscriptions: &[Subscription],
    now: Timestamp,
) -> StoreResult<Vec<(NewNotice, Option<&'a HistoryEntry>)>> {
    let mut out = Vec::new();
    for entry in &set.entries {
        let Some(task) = entry.task.as_ref().map(|t| &t.id) else {
            continue;
        };
        let holder = match entry.verb {
            EventVerb::NoteAdded => commit_holder(store, set, task, &entry.id).await?,
            _ => None,
        };
        let ready = match entry.verb {
            EventVerb::Created | EventVerb::Unblocked | EventVerb::Reopened => {
                ready_task(store, task, now).await?.is_some()
            }
            _ => false,
        };
        let facts = EventFacts {
            entry,
            holder: holder.as_ref(),
            ready,
        };
        for notice in event_notices(&facts, subscriptions, now) {
            out.push((notice, Some(entry)));
        }
        if entry.verb == EventVerb::Closed {
            for link in store.links(task, NonZeroU32::MIN).await? {
                if link.kind() == LinkKind::Blocks && link.from() == task {
                    let dependant = link.to();
                    if ready_task(store, dependant, now).await?.is_some() {
                        for notice in ready_notices(
                            dependant,
                            Some(&entry.id),
                            &event_source(&entry.id),
                            subscriptions,
                            now,
                        ) {
                            out.push((notice, Some(entry)));
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

/// The holder of `task`'s claim when a commit began: from the `before` of an event of the
/// same change set that ended the claim, or else from the task's history before `event`.
async fn commit_holder<S: Store>(
    store: &S,
    set: &ChangeSet,
    task: &TaskId,
    event: &muster_core::EventId,
) -> StoreResult<Option<AgentId>> {
    let ended = set
        .entries
        .iter()
        .filter(|e| e.task.as_ref().is_some_and(|t| &t.id == task))
        .find_map(|e| snapshot_holder(e.before.as_ref()));
    if ended.is_some() {
        return Ok(ended);
    }
    // Otherwise the task's history up to the event says who held it: a claim or a revive
    // starts a holder, an event that ends the claim ends it.
    let events = match store.events(task).await {
        Ok(events) => events,
        Err(muster_store::StoreError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut holder = None;
    for e in &events {
        if e.id == *event {
            break;
        }
        match e.verb {
            EventVerb::Claimed | EventVerb::Revived => holder = snapshot_holder(e.after.as_ref()),
            EventVerb::Expired | EventVerb::Released | EventVerb::Closed | EventVerb::Blocked => {
                holder = None;
            }
            _ => {}
        }
    }
    Ok(holder)
}

#[cfg(test)]
pub(crate) mod tests;
