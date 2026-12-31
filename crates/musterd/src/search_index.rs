//! The search index's keeper (docs/search-index.md, GitHub #455): it opens or builds the index
//! in `search_index`, follows the change feed into it, and applies the writes `musterd`'s own
//! routes hand it, so that a search right after a write sees it.
//!
//! **Two ways in, one position.** A route hands each task it wrote to ([`Indexer::changed`])
//! once the database has committed; [`Indexer::fresh`], which a search calls, waits until
//! every task handed over before it was called is read again and committed, so the search sees
//! it (the user's choice of freshness). The change feed is the other way in, and the only one
//! the index's recorded position comes from: every [`POLL`] the keeper reads the feed through
//! the follower the notifier and `/v1/stream` share ([`Follower`], ADR 0004's overlap rule), reads
//! again each task whose text a commit changed (`created`, `edited`, `note_added`), and
//! commits with the position the follower has reached, the newest stamp delivered plus one. A
//! commit made for a route's write keeps the position the feed last gave: SurrealDB doesn't
//! tell a writer its commit's stamp, and a position taken from anything else would let a crash
//! between a database commit and the index's skip a write that recovery never reads again
//! (the audit of #456). When it opens an index the keeper reads the feed again from [`OVERLAP`]
//! before the recorded position, to its end, before the index serves a search, so every commit
//! since is read again, a write the last `musterd` acknowledged and stopped before indexing
//! among them; reading a task twice changes nothing. A read of a task's text that fails then
//! leaves the task pending, as when the index serves; a read of the feed that fails
//! [`FEED_TRIES`] times in a row has the index built instead, which needs nothing from the feed
//! before it began, so a feed that can't be read doesn't keep search down.
//!
//! **Busy, never stale.** A search sees every write `musterd` acknowledged before it, or is
//! answered that it can't: the tasks handed over are the keeper's, not one index's, and are
//! applied before the next search is answered, however many builds, opens and failures come
//! between. Should a task's text not be read again (the database slow or failing), the waiting
//! searches are told the index is behind ([`NotReady::Behind`]), the task stays pending, and
//! the index serves on.
//!
//! **When the index is built.** With no index, one of another format or damaged, one whose
//! position is older than the feed keeps ([`FEED_KEPT`]), or one of another database, the
//! keeper builds one beside it from each project's pages of text ([`Store::index_texts`]),
//! taking its position from the clock before the first page is read, as the notifier does with
//! no cursor, and then follows the feed from the overlap before it. Meanwhile a search is told
//! the index is building ([`NotReady::Building`]), and a route's writes wait in the pending
//! tasks for the new index. A failed build is tried again after [`RETRY`].
//!
//! **The database's identity.** An index is of the database whose change feed holds every
//! commit since the overlap before its position. A database restored from an export holds the
//! records, but its feed starts when it was restored, since `surreal import` writes no change
//! of the records it loads ([`Store::feed_start`]); so an index whose position is older than
//! the start of the feed is built again, and a restore that skipped deleting it (restore step
//! 7) can't serve tasks the restored database doesn't have. A record in the database naming
//! the index couldn't tell: the export would carry it, and the restore bring it back.
//!
//! **Imports.** An import writes its tasks' and notes' history in one commit, marked
//! `imported`, and in the same commit one marker of the compact feed the keeper reads, naming
//! the import's new projects; the keeper never reads the imported history itself (GitHub
//! #497). The import route asks for a build once it commits ([`Indexer::rebuild`]); a
//! keeper that meets such a marker in the feed, stamped after its index's build began, builds
//! again too, so a crash between the import's commit and the route's ask loses nothing. An
//! imported commit stamped before the build began is skipped: the build read it, or it
//! committed during the build, and its route's ask then has the build made again. Should
//! `musterd` stop before that ask, the next start opens the index and builds again for an
//! imported commit within the overlap before the build began too.
//!
//! The index's calls block, so they run on tokio's blocking threads; the keeper does one thing
//! at a time, and answers [`Indexer::fresh`] between its reads of the feed.

use core::num::NonZeroU64;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::SignedDuration;
use muster_core::{EventVerb, TaskId, TaskText, Versionstamp};
use muster_search::{Builder, IndexError, Opened, SearchIndex};
use muster_store::{FeedPaging, Store, StoreError};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

use crate::AppState;
use crate::feed::{Follower, Page};
use crate::notifier::{OVERLAP, PAGE};

/// How often the keeper reads the change feed.
pub const POLL: Duration = Duration::from_secs(1);

/// How long a create's lookup of similar tasks may take in all, the wait for the index to take in
/// recent writes included (docs/duplicate-tasks.md). With the store's 2 s for the write itself
/// that leaves 250 ms of the 2.5 s the CLI gives an attempt.
pub const LOOKUP: Duration = Duration::from_millis(250);

/// How long the change feed keeps a commit (`CHANGEFEED 30d` on `task` and `event`), less a
/// day: an index whose position is older is built again, since the feed may no longer hold
/// every commit since.
pub const FEED_KEPT: SignedDuration = SignedDuration::from_hours(29 * 24);

/// How long the keeper waits before it tries a failed open or build again.
pub const RETRY: Duration = Duration::from_secs(5);

/// How many times in a row an opening reads the change feed before it builds the index instead:
/// a build needs nothing from the feed before it began, so a feed that can't be read, such as one
/// holding a change set past the SDK's reply limit, doesn't keep search down.
pub const FEED_TRIES: u32 = 3;

/// How long an opening waits before it reads the change feed again.
const FEED_RETRY: Duration = Duration::from_secs(1);

/// The most text a page of the build reads at once, in bytes.
pub const BUILD_PAGE_BYTES: NonZeroU64 = NonZeroU64::new(8 << 20).expect("not zero");

/// How many tasks the keeper reads again at a time.
const READ_AT_ONCE: usize = 16;

/// The most pages of the feed one poll reads; the rest wait for the next, so a search waiting
/// for [`Indexer::fresh`] isn't held behind a long catch-up.
const PAGES_A_POLL: usize = 20;

/// How long a position may go unrecorded while the feed brings no text to index: a commit
/// costs an fsync, so an idle server records its position only this often.
const IDLE_COMMIT: SignedDuration = SignedDuration::from_mins(1);

/// Why a search can't use the index now.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NotReady {
    /// `musterd` keeps no index: `search_index` has no default without a home directory.
    #[error("musterd keeps no search index")]
    Off,
    /// The index is being built, or opened.
    #[error("the search index is building")]
    Building,
    /// A write handed over couldn't be read again yet (the database was slow or failed): the
    /// index serves on, and takes the write in at the next search or read of the feed.
    #[error("the search index is still taking in recent writes")]
    Behind,
    /// The index couldn't be opened, built or brought up to date; the keeper tries again.
    #[error("the search index is unavailable: {0}")]
    Failed(String),
}

/// What the keeper is doing, for [`Indexer::state`].
#[derive(Debug, Clone)]
pub enum IndexState {
    /// No index is kept.
    Off,
    /// Opening, or building from nothing.
    Building,
    /// Serving searches.
    Ready(Arc<SearchIndex>),
    /// An open or a build failed, and is tried again after [`RETRY`].
    Failed(String),
}

enum Ask {
    /// A route wrote to this task, and the database committed it.
    Changed(TaskId),
    /// The index is to be built again: an import committed.
    Rebuild,
    /// A search wants the index with every write handed over so far.
    Fresh(oneshot::Sender<Result<Arc<SearchIndex>, NotReady>>),
}

/// What the routes and searches share with the keeper ([`run`]).
#[derive(Debug)]
pub struct Indexer {
    asks: mpsc::UnboundedSender<Ask>,
    taken: Mutex<Option<mpsc::UnboundedReceiver<Ask>>>,
    state: watch::Sender<IndexState>,
    /// How often the keeper reads the feed: [`POLL`], but for tests.
    poll: Mutex<Duration>,
    /// How long a create's lookup of similar tasks may take: [`LOOKUP`], but for tests.
    lookup: Mutex<Duration>,
}

impl core::fmt::Debug for Ask {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Changed(task) => write!(f, "Changed({task})"),
            Self::Rebuild => f.write_str("Rebuild"),
            Self::Fresh(_) => f.write_str("Fresh"),
        }
    }
}

impl Default for Indexer {
    fn default() -> Self {
        Self::new()
    }
}

impl Indexer {
    /// A keeper's handle, with no keeper running yet.
    pub fn new() -> Self {
        let (asks, taken) = mpsc::unbounded_channel();
        Self {
            asks,
            taken: Mutex::new(Some(taken)),
            state: watch::Sender::new(IndexState::Building),
            poll: Mutex::new(POLL),
            lookup: Mutex::new(LOOKUP),
        }
    }

    /// A keeper's handle for `config`: off from the start when it names no `search_index`, so
    /// that a search with no keeper running (the routes' tests) goes to the store.
    pub fn for_config(config: &crate::config::Config) -> Self {
        let indexer = Self::new();
        if config.search_index.is_none() {
            indexer.set(IndexState::Off);
        }
        indexer
    }

    /// Hands the keeper a task a route wrote to, once the database has committed it. It never
    /// waits; with no keeper running the task is dropped, and the feed brings it.
    pub fn changed(&self, task: &TaskId) {
        let _ = self.asks.send(Ask::Changed(task.clone()));
    }

    /// Has the keeper build the index again, as the import route does once an import commits:
    /// the import's tasks are new projects, and a build reads them as one. Searches are told
    /// the index is building until it is done. With no keeper running it is dropped, and the
    /// feed brings the import (the module's doc, "Imports").
    pub fn rebuild(&self) {
        let _ = self.asks.send(Ask::Rebuild);
    }

    /// The index, with every task handed over before this call read again and committed.
    ///
    /// # Errors
    /// When there is no index, it is building, or it couldn't be brought up to date.
    pub async fn fresh(&self) -> Result<Arc<SearchIndex>, NotReady> {
        match &*self.state.borrow() {
            IndexState::Off => return Err(NotReady::Off),
            IndexState::Building => return Err(NotReady::Building),
            IndexState::Failed(why) => return Err(NotReady::Failed(why.clone())),
            IndexState::Ready(_) => {}
        }
        let (tx, rx) = oneshot::channel();
        if self.asks.send(Ask::Fresh(tx)).is_err() {
            return Err(NotReady::Failed(
                "the search index's keeper stopped".to_owned(),
            ));
        }
        rx.await.unwrap_or_else(|_| {
            Err(NotReady::Failed(
                "the search index's keeper stopped".to_owned(),
            ))
        })
    }

    /// What the keeper is doing now.
    pub fn state(&self) -> IndexState {
        self.state.borrow().clone()
    }

    /// Waits until the keeper's state is `ready` (in tests and at startup checks).
    ///
    /// # Errors
    /// When the keeper stopped.
    pub async fn wait_ready(&self) -> Result<Arc<SearchIndex>, NotReady> {
        let mut rx = self.state.subscribe();
        loop {
            if let IndexState::Ready(index) = &*rx.borrow_and_update() {
                return Ok(Arc::clone(index));
            }
            if rx.changed().await.is_err() {
                return Err(NotReady::Failed(
                    "the search index's keeper stopped".to_owned(),
                ));
            }
        }
    }

    /// Reads the feed every `poll` instead of [`POLL`]: a test that must see what the routes'
    /// writes alone do sets it long. Public for the integration tests, in a build with the
    /// `test-env` feature, which a release never has.
    #[cfg(any(test, feature = "test-env"))]
    pub fn set_poll(&self, poll: Duration) {
        *self.poll.lock().unwrap_or_else(PoisonError::into_inner) = poll;
    }

    /// How long a create's lookup of similar tasks may take.
    pub(crate) fn lookup(&self) -> Duration {
        *self.lookup.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives a create's lookup `limit` instead of [`LOOKUP`]: a test of what it finds sets it
    /// long, so that a loaded machine doesn't skip it.
    #[cfg(any(test, feature = "test-env"))]
    pub fn set_lookup(&self, limit: Duration) {
        *self.lookup.lock().unwrap_or_else(PoisonError::into_inner) = limit;
    }

    /// The tasks handed over so far, when no keeper took them (the routes' tests); none of
    /// the asks may be a build's.
    #[cfg(test)]
    pub(crate) fn handed(&self) -> Vec<TaskId> {
        let (tasks, rebuilds) = self.asked();
        assert_eq!(rebuilds, 0, "a route asked for a build");
        tasks
    }

    /// The tasks handed over so far, and how many builds were asked for, when no keeper took
    /// them (the routes' tests).
    #[cfg(test)]
    pub(crate) fn asked(&self) -> (Vec<TaskId>, usize) {
        let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut tasks, mut rebuilds) = (Vec::new(), 0);
        if let Some(asks) = taken.as_mut() {
            while let Ok(ask) = asks.try_recv() {
                match ask {
                    Ask::Changed(task) => tasks.push(task),
                    Ask::Rebuild => rebuilds += 1,
                    Ask::Fresh(_) => {}
                }
            }
        }
        (tasks, rebuilds)
    }

    /// Says `index` serves with no keeper to answer for it, so that [`Self::fresh`] never
    /// returns (the routes' tests of what they do then).
    #[cfg(test)]
    pub(crate) fn never_answers(&self, index: SearchIndex) {
        self.set(IndexState::Ready(Arc::new(index)));
    }

    fn set(&self, state: IndexState) {
        self.state.send_replace(state);
    }

    fn take(&self) -> Option<mpsc::UnboundedReceiver<Ask>> {
        self.taken
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// What the index records with each commit, as its position (JSON).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mark {
    /// Where the feed is read from next: the newest stamp the feed delivered into the index,
    /// plus one, as the notifier's cursor is; or, until then, the clock when the build began.
    pub(crate) cursor: u64,
    /// The clock, in stamp space, when the build that made the index began.
    pub(crate) built: u64,
}

impl Mark {
    fn text(self) -> String {
        serde_json::to_string(&self).expect("a mark encodes")
    }

    fn of(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }

    fn cursor(self) -> Versionstamp {
        Versionstamp::from_raw(self.cursor)
    }

    fn built(self) -> Versionstamp {
        Versionstamp::from_raw(self.built)
    }
}

/// Runs a blocking call of the index on tokio's blocking threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, IndexError> + Send + 'static,
) -> Result<T, IndexError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(IndexError::Io(std::io::Error::other(e.to_string()))))
}

/// A build's task, aborted when the keeper drops it: a keeper that stops (its own task aborted,
/// as `musterd`'s shutdown and the tests' crashes do) leaves no build behind to finish later and
/// remove the generation the next keeper serves.
struct Aborting<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for Aborting<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> std::future::Future for Aborting<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx)
    }
}

/// The keeper, beside the notifier: opens or builds the index in `search_index` and keeps it
/// current. With no `search_index` it keeps none, and never ends.
///
/// # Errors
/// None it returns: a failure is logged and tried again; it runs until `musterd` stops.
pub async fn run<S: Store + 'static>(state: AppState<S>) -> anyhow::Result<()> {
    {
        let indexer = Arc::clone(state.search());
        let (Some(root), Some(asks)) = (state.config().search_index.clone(), indexer.take()) else {
            indexer.set(IndexState::Off);
            tracing::warn!("no search_index: musterd keeps no search index");
            return std::future::pending().await;
        };
        Keeper {
            state,
            indexer,
            root,
            asks,
            pending: BTreeSet::new(),
            paging: FeedPaging::background(),
        }
        .run()
        .await
    }
}

struct Keeper<S> {
    state: AppState<S>,
    indexer: Arc<Indexer>,
    root: PathBuf,
    asks: mpsc::UnboundedReceiver<Ask>,
    /// Tasks handed over and not yet applied. They are the keeper's, not one index's: a task
    /// handed over while an index is built, opened, or waited for after a failure is applied to
    /// the next index before it answers a search, since the build may have read its project
    /// before the write, and the feed brings it only a poll later.
    pending: BTreeSet<TaskId>,
    /// How many change sets its pages of the feed ask for: its own, sized by what it read.
    paging: FeedPaging,
}

/// Why tasks couldn't be applied to the index.
#[derive(Debug, thiserror::Error)]
enum Unapplied {
    /// A read of their text failed: they stay pending, and the index serves on.
    #[error("can't read the tasks' text: {0}")]
    Read(#[from] StoreError),
    /// The index failed: it is opened again.
    #[error(transparent)]
    Index(#[from] IndexError),
}

/// The index serving, and where in the feed it is.
struct Current {
    index: Arc<SearchIndex>,
    feed: Follower,
    /// When the build that made the index began.
    built: Versionstamp,
    /// An imported commit stamped before it is one the index holds: when the build began, if
    /// it was just built, or the overlap before that if it was opened (the module's doc,
    /// "Imports").
    imports_held: Versionstamp,
    /// The position the last commit recorded.
    recorded: Versionstamp,
    /// When it was recorded, in stamp space.
    recorded_at: Versionstamp,
}

impl Current {
    fn new(index: Arc<SearchIndex>, mark: Mark, opened: bool) -> Self {
        let cursor = mark.cursor();
        let imports_held = if opened {
            mark.built().saturating_sub(OVERLAP)
        } else {
            mark.built()
        };
        Self {
            index,
            feed: Follower::new(cursor.saturating_sub(OVERLAP), cursor),
            built: mark.built(),
            imports_held,
            recorded: cursor,
            recorded_at: cursor,
        }
    }

    /// Puts the follower back at the recorded position, so what the feed brought since is read
    /// again.
    fn back(&mut self) {
        self.feed = Follower::new(self.recorded.saturating_sub(OVERLAP), self.recorded);
    }
}

impl<S: Store + 'static> Keeper<S> {
    async fn run(mut self) -> anyhow::Result<()> {
        // Why the next index is built without opening the one there, if it is.
        let mut rebuild: Option<String> = None;
        loop {
            self.indexer.set(IndexState::Building);
            let built = match rebuild.take() {
                Some(why) => {
                    tracing::info!(why = %why, "building the search index again");
                    self.build().await
                }
                None => self.open_or_build().await,
            };
            let current = match built {
                Ok(current) => current,
                Err(e) => {
                    tracing::error!(error = %e, "the search index can't be opened or built; trying again");
                    self.indexer.set(IndexState::Failed(e.to_string()));
                    rebuild = self.wait(RETRY).await;
                    continue;
                }
            };
            self.indexer
                .set(IndexState::Ready(Arc::clone(&current.index)));
            match self.keep(current).await {
                Ok(why) => rebuild = Some(why),
                Err(e) => {
                    tracing::error!(error = %e, "the search index failed; opening it again");
                    self.indexer.set(IndexState::Failed(e.to_string()));
                    rebuild = self.wait(RETRY).await;
                }
            }
        }
    }

    /// Waits `for_`, answering every search meanwhile that the index isn't ready and keeping
    /// the tasks handed over for the next index; why it is to be built, if an import asked.
    async fn wait(&mut self, for_: Duration) -> Option<String> {
        let sleep = tokio::time::sleep(for_);
        tokio::pin!(sleep);
        let mut rebuild = None;
        loop {
            tokio::select! {
                () = &mut sleep => return rebuild,
                ask = self.asks.recv() => match ask {
                    Some(Ask::Fresh(reply)) => {
                        let _ = reply.send(Err(NotReady::Building));
                    }
                    Some(Ask::Changed(task)) => {
                        self.pending.insert(task);
                    }
                    Some(Ask::Rebuild) => rebuild = Some("an import committed".to_owned()),
                    None => std::future::pending::<()>().await,
                },
            }
        }
    }

    /// The index in `root`, opened if it can serve, built otherwise.
    async fn open_or_build(&mut self) -> anyhow::Result<Current> {
        let root = self.root.clone();
        let opened = blocking(move || SearchIndex::open(&root)).await?;
        let reason = match opened {
            Opened::Ready(index) => {
                let now = Versionstamp::at(self.state.now()).unwrap_or(Versionstamp::ZERO);
                match index.position().as_deref().and_then(Mark::of) {
                    Some(mark) if mark.cursor() < now.saturating_sub(FEED_KEPT) => {
                        "its position is older than the change feed keeps".to_owned()
                    }
                    Some(mark) => match self.feed_start().await {
                        Err(why) => why,
                        Ok(Some(start)) if start > mark.cursor().saturating_sub(OVERLAP) => {
                            "the database's change feed starts after its position: the \
                             database was restored or replaced"
                                .to_owned()
                        }
                        Ok(_) => {
                            tracing::info!(tasks = index.tasks(), "search index opened");
                            let mut current = Current::new(Arc::from(index), mark, true);
                            match self.catch_up(&mut current).await? {
                                None => return Ok(current),
                                Some(why) => why,
                            }
                        }
                    },
                    None => "it has no position in the change feed".to_owned(),
                }
            }
            Opened::Build(why) => why.to_string(),
        };
        tracing::info!(why = %reason, "building the search index");
        self.build().await
    }

    /// Where the database's change feed starts, read up to [`FEED_TRIES`] times; if it can't be
    /// read, or an import asks for a build meanwhile, why the index is built instead.
    async fn feed_start(&mut self) -> Result<Option<Versionstamp>, String> {
        let mut tries = 0;
        loop {
            match self.state.feed_store().feed_start().await {
                Ok(start) => return Ok(start),
                Err(e) => {
                    tries += 1;
                    tracing::warn!(error = %e, tries, "can't read where the change feed starts");
                    if tries >= FEED_TRIES {
                        return Err(format!("can't read where the change feed starts: {e}"));
                    }
                    if let Some(why) = self.wait(FEED_RETRY).await {
                        return Err(why);
                    }
                }
            }
        }
    }

    /// Builds a new index from every project's pages of text, answering searches meanwhile.
    async fn build(&mut self) -> anyhow::Result<Current> {
        loop {
            let start = Versionstamp::at(self.state.now()).unwrap_or(Versionstamp::ZERO);
            let mark = Mark {
                cursor: start.get(),
                built: start.get(),
            };
            let mut building = Aborting(tokio::spawn(build(
                self.state.clone(),
                self.root.clone(),
                mark,
            )));
            // An import that committed during the build, whose route asked for another: it may
            // be stamped before the build began, and not have been visible to it.
            let mut again = false;
            let index = loop {
                tokio::select! {
                    built = &mut building => break built??,
                    ask = self.asks.recv() => match ask {
                        Some(Ask::Fresh(reply)) => {
                            let _ = reply.send(Err(NotReady::Building));
                        }
                        // The build may have read its project before the write: the new index
                        // applies it before it answers a search.
                        Some(Ask::Changed(task)) => {
                            self.pending.insert(task);
                        }
                        Some(Ask::Rebuild) => again = true,
                        None => std::future::pending::<()>().await,
                    },
                }
            };
            if again {
                tracing::info!(
                    "an import committed during the build: building the search index again"
                );
                continue;
            }
            tracing::info!(tasks = index.tasks(), "search index built");
            return Ok(Current::new(Arc::new(index), mark, false));
        }
    }

    /// Keeps `current` up to date until it fails, or until it must be built again: then it
    /// returns why.
    async fn keep(&mut self, mut current: Current) -> anyhow::Result<String> {
        // An opened index has read the feed to its end ([`Self::catch_up`]), and a built one
        // holds every write committed before it began and the tasks handed over since: the
        // first read of the feed is a poll later.
        let every = *self
            .indexer
            .poll
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut poll = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = poll.tick() => {
                    if let Some(why) = self.follow(&mut current).await? {
                        return Ok(why);
                    }
                }
                ask = self.asks.recv() => {
                    let Some(ask) = ask else {
                        return std::future::pending().await;
                    };
                    let mut waiting = Vec::new();
                    let mut rebuild = take(ask, &mut self.pending, &mut waiting);
                    while let Ok(ask) = self.asks.try_recv() {
                        rebuild |= take(ask, &mut self.pending, &mut waiting);
                    }
                    if rebuild {
                        for reply in waiting {
                            let _ = reply.send(Err(NotReady::Building));
                        }
                        return Ok("an import committed".to_owned());
                    }
                    if waiting.is_empty() {
                        continue;
                    }
                    // Nothing handed over since the last commit: the index already holds every
                    // write, and a commit would cost each search an fsync and a reload.
                    let applied = if self.pending.is_empty() {
                        Ok(())
                    } else {
                        self.apply(&mut current, BTreeSet::new(), None).await
                    };
                    let answer = match &applied {
                        Ok(()) => Ok(Arc::clone(&current.index)),
                        // The tasks stay pending, and the next search or poll reads them again:
                        // these searches are answered busy, never without the writes.
                        Err(Unapplied::Read(e)) => {
                            tracing::warn!(error = %e, "can't read again the tasks handed to the search index");
                            Err(NotReady::Behind)
                        }
                        Err(e @ Unapplied::Index(_)) => Err(NotReady::Failed(e.to_string())),
                    };
                    for reply in waiting {
                        let _ = reply.send(answer.clone());
                    }
                    if let Err(e @ Unapplied::Index(_)) = applied {
                        return Err(e.into());
                    }
                }
            }
        }
    }

    /// Reads the feed from where `current` is, and applies what it brings with the routes'
    /// pending writes, recording the feed's new position. A read of the feed or of the tasks'
    /// text that fails leaves the follower where the last commit put it, so the next poll reads
    /// it all again. An import the build didn't read stops it: the index is built again, and
    /// why is returned.
    async fn follow(&mut self, current: &mut Current) -> anyhow::Result<Option<String>> {
        let read = match read_feed(self.state.feed_store(), &mut current.feed, &self.paging).await {
            Ok(read) => read,
            Err(e) => {
                tracing::warn!(error = %e, "can't read the change feed for the search index");
                current.back();
                return Ok(None);
            }
        };
        match self.take_in(current, read).await {
            Ok(why) => Ok(why),
            Err(Unapplied::Read(e)) => {
                tracing::warn!(error = %e, "can't read the tasks the change feed brought");
                current.back();
                Ok(None)
            }
            Err(e) => {
                current.back();
                Err(e.into())
            }
        }
    }

    /// Reads the feed to its end before an opened index serves: a write the last `musterd`
    /// acknowledged, and stopped before it committed to the index, comes back only through the
    /// feed, and a search must see it. A failed read of the tasks' text leaves them pending, as
    /// when the index serves: the first search reads them again, and is answered busy until it
    /// can. A read of the feed that fails [`FEED_TRIES`] times in a row has the index built
    /// instead, which needs nothing from the feed before it began. Only a failure of the index
    /// itself fails the open.
    async fn catch_up(&mut self, current: &mut Current) -> anyhow::Result<Option<String>> {
        let mut tries = 0;
        loop {
            let read = match read_feed(self.state.feed_store(), &mut current.feed, &self.paging)
                .await
            {
                Ok(read) => {
                    tries = 0;
                    read
                }
                Err(e) => {
                    tries += 1;
                    tracing::warn!(error = %e, tries, "can't read the change feed to open the search index");
                    if tries >= FEED_TRIES {
                        return Ok(Some(format!("can't read the change feed to its end: {e}")));
                    }
                    current.back();
                    if let Some(why) = self.wait(FEED_RETRY).await {
                        return Ok(Some(why));
                    }
                    continue;
                }
            };
            // The tasks the feed brought are pending from now: those whose text a failed read
            // leaves unapplied stay so, and the first search reads them again.
            self.pending.extend(read.changed.iter().cloned());
            match self.take_in(current, read).await {
                Ok(Some(why)) => return Ok(Some(why)),
                Ok(None) => {}
                Err(Unapplied::Read(e)) => {
                    tracing::warn!(error = %e, "can't read the tasks the change feed brought; they stay pending");
                }
                Err(e @ Unapplied::Index(_)) => return Err(e.into()),
            }
            if current.feed.catching_up().is_none() {
                return Ok(None);
            }
        }
    }

    /// Applies what a read of the feed brought, with the routes' pending writes, recording the
    /// feed's new position; why the index is to be built again, if the read brought an import.
    async fn take_in(
        &mut self,
        current: &mut Current,
        read: FeedRead,
    ) -> Result<Option<String>, Unapplied> {
        if read.imported.is_some_and(|at| at >= current.imports_held) {
            return Ok(Some("the change feed brought an import".to_owned()));
        }
        let changed = read.changed;
        let reached = current.feed.newest().and_then(Versionstamp::next);
        let idle_for = Versionstamp::at(self.state.now())
            .unwrap_or(Versionstamp::ZERO)
            .saturating_sub(IDLE_COMMIT);
        let record = reached.filter(|r| {
            *r > current.recorded
                && (!changed.is_empty()
                    || !self.pending.is_empty()
                    || current.recorded_at < idle_for)
        });
        if changed.is_empty() && self.pending.is_empty() && record.is_none() {
            return Ok(None);
        }
        self.apply(current, changed, record).await?;
        Ok(None)
    }

    /// Reads again `changed` and every pending task, replaces their documents, and commits,
    /// recording `record` if given and otherwise the position the last commit recorded. Should a
    /// read of their text fail, the documents already replaced are committed, at the position
    /// last recorded, and leave the pending tasks; the rest stay as they were. So a long list of
    /// pending tasks drains a part at a time while reads fail now and then, rather than be read
    /// again whole each time until every read of it succeeds (the re-audit of #504). The
    /// position doesn't move, so a crash before the next commit reads them again from the feed.
    async fn apply(
        &mut self,
        current: &mut Current,
        mut changed: BTreeSet<TaskId>,
        record: Option<Versionstamp>,
    ) -> Result<(), Unapplied> {
        changed.extend(self.pending.iter().cloned());
        let ids: Vec<TaskId> = changed.into_iter().collect();
        let mut done = 0;
        for chunk in ids.chunks(READ_AT_ONCE) {
            let texts: Vec<TaskText> = match self.state.store().task_texts(chunk).await {
                Ok(texts) => texts,
                Err(e) => {
                    if done > 0 {
                        self.commit(current, None, &ids[..done]).await?;
                    }
                    return Err(e.into());
                }
            };
            let gone: Vec<TaskId> = chunk
                .iter()
                .filter(|id| !texts.iter().any(|t| &t.task == *id))
                .cloned()
                .collect();
            let index = Arc::clone(&current.index);
            blocking(move || {
                index.replace(&texts)?;
                for id in &gone {
                    index.delete(id);
                }
                Ok(())
            })
            .await?;
            done += chunk.len();
        }
        self.commit(current, record, &ids).await?;
        Ok(())
    }

    /// Commits the documents of `applied`, recording `record` if given and otherwise the
    /// position the last commit recorded, and takes `applied` off the pending tasks.
    async fn commit(
        &mut self,
        current: &mut Current,
        record: Option<Versionstamp>,
        applied: &[TaskId],
    ) -> Result<(), IndexError> {
        let mark = Mark {
            cursor: record.unwrap_or(current.recorded).get(),
            built: current.built.get(),
        };
        let index = Arc::clone(&current.index);
        let text = mark.text();
        blocking(move || index.commit(Some(&text))).await?;
        for id in applied {
            self.pending.remove(id);
        }
        if let Some(record) = record {
            current.recorded = record;
            current.recorded_at = Versionstamp::at(self.state.now()).unwrap_or(record);
        }
        Ok(())
    }
}

/// What a read of the feed brought.
#[derive(Debug, Default)]
struct FeedRead {
    /// The tasks whose text the commits it delivered changed.
    changed: BTreeSet<TaskId>,
    /// The stamp of the newest imported commit it delivered.
    imported: Option<Versionstamp>,
}

/// Reads up to [`PAGES_A_POLL`] pages of the feed from where `feed` is. It reads through the
/// feed's store ([`AppState::feed_store`]), with the keeper's own `paging`, as each reader of the
/// feed does (GitHub #459). That paging is the compact background feed's
/// ([`FeedPaging::background`], GitHub #497): an import's commit brings no history, only a
/// marker naming its new projects, and the marker is how the keeper knows an import committed.
async fn read_feed<S: Store>(
    store: &S,
    feed: &mut Follower,
    paging: &FeedPaging,
) -> Result<FeedRead, StoreError> {
    let mut read = FeedRead::default();
    for _ in 0..PAGES_A_POLL {
        let since = feed.since();
        let page = store.changes_since_paged(since, PAGE, paging).await?;
        let Page { fresh, end } = feed.sort_read(page, paging.cut_short());
        for set in fresh {
            feed.delivered(set.versionstamp);
            if !set.projects.is_empty() {
                read.imported = Some(set.versionstamp);
            }
            for entry in &set.entries {
                if matches!(
                    entry.verb,
                    EventVerb::Created | EventVerb::Edited | EventVerb::NoteAdded
                ) && let Some(task) = &entry.task
                {
                    read.changed.insert(task.id.clone());
                }
            }
        }
        feed.finish(end);
        if feed.catching_up().is_none() {
            break;
        }
    }
    Ok(read)
}

/// Takes an ask into `pending` or `waiting`; whether it asks for a build.
fn take(
    ask: Ask,
    pending: &mut BTreeSet<TaskId>,
    waiting: &mut Vec<oneshot::Sender<Result<Arc<SearchIndex>, NotReady>>>,
) -> bool {
    match ask {
        Ask::Changed(task) => {
            pending.insert(task);
        }
        Ask::Fresh(reply) => waiting.push(reply),
        Ask::Rebuild => return true,
    }
    false
}

/// Builds the index in `root` from every project's pages of text, with `mark` as its
/// position.
async fn build<S: Store + 'static>(
    state: AppState<S>,
    root: PathBuf,
    mark: Mark,
) -> anyhow::Result<SearchIndex> {
    let builder = {
        let root = root.clone();
        blocking(move || Builder::start(&root)).await?
    };
    let builder = Arc::new(Mutex::new(Some(builder)));
    for project in state.store().projects().await? {
        let mut after = None;
        loop {
            let page = state
                .store()
                .index_texts(&project.key, after, BUILD_PAGE_BYTES)
                .await?;
            let Some(last) = page.last() else {
                break;
            };
            after = Some(last.task.number);
            let builder = Arc::clone(&builder);
            blocking(move || {
                let mut held = builder.lock().unwrap_or_else(PoisonError::into_inner);
                let b = held
                    .as_mut()
                    .expect("the builder is held until it finishes");
                for text in &page {
                    b.add(text)?;
                }
                Ok(())
            })
            .await?;
        }
    }
    let builder = builder
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .expect("the builder is held until it finishes");
    let text = mark.text();
    Ok(blocking(move || builder.finish(Some(&text))).await?)
}

/// Removes the index in `path`, as a restore must (docs/backup-and-recovery.md, "Restore",
/// step 7): the next start builds it again.
///
/// # Errors
/// When a file can't be removed.
pub fn remove(path: &Path) -> std::io::Result<()> {
    SearchIndex::remove(path)
}

#[cfg(test)]
mod tests;
