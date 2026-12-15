//! The search index's keeper (docs/search-index.md, GitHub #455): it opens or builds the index
//! in `search_index`, follows the change feed into it, and applies the writes `musterd`'s own
//! routes hand it, so that a search right after a write sees it.
//!
//! **Two ways in, one position.** A route hands over the tasks it wrote once the database has
//! committed. [`Indexer::fresh`] waits until the keeper has read and indexed every task handed
//! over before the call. The change feed is the other way in, and the only one the index's
//! recorded position comes from: every [`POLL`] the keeper reads the feed through
//! the follower the notifier and `/v1/stream` share ([`Follower`], ADR 0004's overlap rule), reads
//! again each task whose text a commit changed (`created`, `edited`, `note_added`), and
//! commits with the position the follower has reached, the newest stamp delivered plus one. A
//! commit made for a route's write keeps the position the feed last gave: SurrealDB doesn't
//! tell a writer its commit's stamp, and a position taken from anything else would let a crash
//! between a database commit and the index's skip a write that recovery never reads again
//! (the audit of #456). At a start the keeper reads the feed again from [`OVERLAP`] before the
//! recorded position, so every commit since is read again; reading a task twice changes
//! nothing.
//!
//! **When the index is built.** With no index, one of another format or damaged, or one whose
//! position is older than the feed keeps ([`FEED_KEPT`]), the keeper builds one beside it
//! from each project's pages of text ([`Store::index_texts`]), taking its position from the
//! clock before the first page is read, as the notifier does with no cursor, and then follows
//! the feed from the overlap before it. Meanwhile a search is told the index is building
//! ([`NotReady::Building`]), and a route's writes are left to the feed. A failed build is
//! tried again after [`RETRY`].
//!
//! The index's calls block, so they run on tokio's blocking threads; the keeper does one thing
//! at a time, and answers [`Indexer::fresh`] between its reads of the feed.

use core::num::NonZeroU64;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::SignedDuration;
use muster_core::{EventVerb, ProjectKey, TaskId, TaskText, Versionstamp};
use muster_search::{Builder, IndexError, Opened, SearchIndex};
use muster_store::{FeedPaging, Store, StoreError};
use tokio::sync::{mpsc, oneshot, watch};

use crate::AppState;
use crate::feed::{Follower, Page};
use crate::notifier::{OVERLAP, PAGE};

/// How often the keeper reads the change feed.
pub const POLL: Duration = Duration::from_secs(1);

/// How long the change feed keeps a commit (`CHANGEFEED 30d` on `task` and `event`), less a
/// day: an index whose position is older is built again, since the feed may no longer hold
/// every commit since.
pub const FEED_KEPT: SignedDuration = SignedDuration::from_hours(29 * 24);

/// How long the keeper waits before it tries a failed open, build or read of the feed again.
pub const RETRY: Duration = Duration::from_secs(5);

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
    /// A route committed a batch of tasks in one write.
    ChangedMany(Vec<TaskId>),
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
}

impl core::fmt::Debug for Ask {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Changed(task) => write!(f, "Changed({task})"),
            Self::ChangedMany(tasks) => write!(f, "ChangedMany({})", tasks.len()),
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
        }
    }

    /// Hands the keeper a task a route wrote to, once the database has committed it. It never
    /// waits; with no keeper running the task is dropped, and the feed brings it.
    pub fn changed(&self, task: &TaskId) {
        let _ = self.asks.send(Ask::Changed(task.clone()));
    }

    /// Hands the keeper the tasks from one committed write without waiting for indexing.
    pub(crate) fn changed_many(&self, tasks: Vec<TaskId>) {
        if !tasks.is_empty() {
            let _ = self.asks.send(Ask::ChangedMany(tasks));
        }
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
    /// writes alone do sets it long.
    #[cfg(test)]
    pub(crate) fn set_poll(&self, poll: Duration) {
        *self.poll.lock().unwrap_or_else(PoisonError::into_inner) = poll;
    }

    /// The tasks handed over so far, when no keeper took them (the routes' tests).
    #[cfg(test)]
    pub(crate) fn handed(&self) -> Vec<TaskId> {
        let mut taken = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out = Vec::new();
        if let Some(asks) = taken.as_mut() {
            while let Ok(ask) = asks.try_recv() {
                match ask {
                    Ask::Changed(task) => out.push(task),
                    Ask::ChangedMany(tasks) => out.extend(tasks),
                    Ask::Fresh(_) => {}
                }
            }
        }
        out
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

/// A recorded position: the newest stamp the feed delivered into the index, plus one, as the
/// notifier's cursor is.
fn position_text(cursor: Versionstamp) -> String {
    cursor.get().to_string()
}

fn position_of(text: &str) -> Option<Versionstamp> {
    text.trim().parse().ok().map(Versionstamp::from_raw)
}

/// Runs a blocking call of the index on tokio's blocking threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, IndexError> + Send + 'static,
) -> Result<T, IndexError> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(IndexError::Io(std::io::Error::other(e.to_string()))))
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
    /// How many change sets its pages of the feed ask for: its own, sized by what it read.
    paging: FeedPaging,
}

/// The index serving, and where in the feed it is.
struct Current {
    index: Arc<SearchIndex>,
    feed: Follower,
    /// The position the last commit recorded.
    recorded: Versionstamp,
    /// When it was recorded, in stamp space.
    recorded_at: Versionstamp,
    /// Tasks handed over and not yet applied.
    pending: BTreeSet<TaskId>,
}

impl Current {
    fn new(index: Arc<SearchIndex>, cursor: Versionstamp) -> Self {
        Self {
            index,
            feed: Follower::new(cursor.saturating_sub(OVERLAP), cursor),
            recorded: cursor,
            recorded_at: cursor,
            pending: BTreeSet::new(),
        }
    }
}

impl<S: Store + 'static> Keeper<S> {
    async fn run(mut self) -> anyhow::Result<()> {
        loop {
            self.indexer.set(IndexState::Building);
            let current = match self.open_or_build().await {
                Ok(current) => current,
                Err(e) => {
                    tracing::error!(error = %e, "the search index can't be opened or built; trying again");
                    self.indexer.set(IndexState::Failed(e.to_string()));
                    self.wait(RETRY).await;
                    continue;
                }
            };
            self.indexer
                .set(IndexState::Ready(Arc::clone(&current.index)));
            if let Err(e) = self.keep(current).await {
                tracing::error!(error = %e, "the search index failed; opening it again");
                self.indexer.set(IndexState::Failed(e.to_string()));
                self.wait(RETRY).await;
            }
        }
    }

    /// Waits `for_`, answering every search meanwhile that the index isn't ready and leaving
    /// the routes' writes to the feed.
    async fn wait(&mut self, for_: Duration) {
        let sleep = tokio::time::sleep(for_);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                () = &mut sleep => return,
                ask = self.asks.recv() => match ask {
                    Some(Ask::Fresh(reply)) => {
                        let _ = reply.send(Err(NotReady::Building));
                    }
                    Some(Ask::Changed(_) | Ask::ChangedMany(_)) => {}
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
                match index.position().as_deref().and_then(position_of) {
                    Some(cursor) if cursor >= now.saturating_sub(FEED_KEPT) => {
                        tracing::info!(tasks = index.tasks(), "search index opened");
                        return Ok(Current::new(Arc::from(index), cursor));
                    }
                    Some(_) => "its position is older than the change feed keeps".to_owned(),
                    None => "it has no position in the change feed".to_owned(),
                }
            }
            Opened::Build(why) => why.to_string(),
        };
        tracing::info!(why = %reason, "building the search index");
        self.build().await
    }

    /// Builds a new index from every project's pages of text, answering searches meanwhile.
    async fn build(&mut self) -> anyhow::Result<Current> {
        let start = Versionstamp::at(self.state.now()).unwrap_or(Versionstamp::ZERO);
        let state = self.state.clone();
        let root = self.root.clone();
        let building = tokio::spawn(build(state, root, start));
        tokio::pin!(building);
        loop {
            tokio::select! {
                built = &mut building => {
                    let index = built??;
                    tracing::info!(tasks = index.tasks(), "search index built");
                    return Ok(Current::new(Arc::new(index), start));
                }
                ask = self.asks.recv() => match ask {
                    Some(Ask::Fresh(reply)) => {
                        let _ = reply.send(Err(NotReady::Building));
                    }
                    // The feed brings it: the build follows the feed from before it began.
                    Some(Ask::Changed(_) | Ask::ChangedMany(_)) => {}
                    None => std::future::pending::<()>().await,
                },
            }
        }
    }

    /// Keeps `current` up to date until it fails.
    async fn keep(&mut self, mut current: Current) -> anyhow::Result<()> {
        // The first read of the feed is a poll after the index opens: a write `musterd` made
        // while it was down is one a client never had acknowledged, and it waits at most that.
        let every = *self
            .indexer
            .poll
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut poll = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = poll.tick() => self.follow(&mut current).await?,
                ask = self.asks.recv() => {
                    let Some(ask) = ask else {
                        return std::future::pending().await;
                    };
                    let mut waiting = Vec::new();
                    take(ask, &mut current.pending, &mut waiting);
                    while let Ok(ask) = self.asks.try_recv() {
                        take(ask, &mut current.pending, &mut waiting);
                    }
                    if waiting.is_empty() {
                        continue;
                    }
                    // Nothing handed over since the last commit: the index already holds every
                    // write, and a commit would cost each search an fsync and a reload.
                    let applied = if current.pending.is_empty() {
                        Ok(())
                    } else {
                        self.apply(&mut current, Changes::default(), None).await
                    };
                    let answer = match &applied {
                        Ok(()) => Ok(Arc::clone(&current.index)),
                        Err(e) => Err(NotReady::Failed(e.to_string())),
                    };
                    for reply in waiting {
                        let _ = reply.send(answer.clone());
                    }
                    applied?;
                }
            }
        }
    }

    /// Reads the feed from where `current` is, and applies what it brings with the routes'
    /// pending writes, recording the feed's new position. A read that fails leaves the
    /// follower where the last commit put it, so the next poll reads it all again.
    async fn follow(&self, current: &mut Current) -> anyhow::Result<()> {
        let changed =
            match read_feed(self.state.feed_store(), &mut current.feed, &self.paging).await {
                Ok(changed) => changed,
                Err(e) => {
                    tracing::warn!(error = %e, "can't read the change feed for the search index");
                    current.feed =
                        Follower::new(current.recorded.saturating_sub(OVERLAP), current.recorded);
                    return Ok(());
                }
            };
        let reached = current.feed.newest().and_then(Versionstamp::next);
        let idle_for = Versionstamp::at(self.state.now())
            .unwrap_or(Versionstamp::ZERO)
            .saturating_sub(IDLE_COMMIT);
        let record = reached.filter(|r| {
            *r > current.recorded
                && (!changed.is_empty()
                    || !current.pending.is_empty()
                    || current.recorded_at < idle_for)
        });
        if changed.is_empty() && current.pending.is_empty() && record.is_none() {
            return Ok(());
        }
        if let Err(e) = self.apply(current, changed, record).await {
            // What the feed brought is read again from the last recorded position.
            current.feed =
                Follower::new(current.recorded.saturating_sub(OVERLAP), current.recorded);
            return Err(e);
        }
        Ok(())
    }

    /// Reads again `changed` and every pending task, replaces their documents, and commits,
    /// recording `record` if given and otherwise the position the last commit recorded.
    async fn apply(
        &self,
        current: &mut Current,
        mut changed: Changes,
        record: Option<Versionstamp>,
    ) -> anyhow::Result<()> {
        for project in &changed.projects {
            self.index_project(current, project).await?;
        }
        changed.tasks.extend(current.pending.iter().cloned());
        let ids: Vec<TaskId> = changed.tasks.into_iter().collect();
        for chunk in ids.chunks(READ_AT_ONCE) {
            let texts: Vec<TaskText> = self.state.store().task_texts(chunk).await?;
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
        }
        let position = record.unwrap_or(current.recorded);
        let index = Arc::clone(&current.index);
        let text = position_text(position);
        blocking(move || index.commit(Some(&text))).await?;
        for id in &ids {
            current.pending.remove(id);
        }
        if let Some(record) = record {
            current.recorded = record;
            current.recorded_at = Versionstamp::at(self.state.now()).unwrap_or(record);
        }
        Ok(())
    }

    /// An import's marker names new projects. Reading their text a page at a time also
    /// recovers a crash between the database commit and the route's handoff.
    async fn index_project(&self, current: &Current, project: &ProjectKey) -> anyhow::Result<()> {
        let mut after = None;
        loop {
            let texts = self
                .state
                .store()
                .index_texts(project, after, BUILD_PAGE_BYTES)
                .await?;
            let Some(last) = texts.last() else { break };
            after = Some(last.task.number);
            let index = Arc::clone(&current.index);
            blocking(move || {
                index.replace(&texts)?;
                Ok(())
            })
            .await?;
        }
        Ok(())
    }
}

/// Text changed by ordinary events and projects introduced by import markers.
#[derive(Debug, Default)]
struct Changes {
    tasks: BTreeSet<TaskId>,
    projects: BTreeSet<ProjectKey>,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.tasks.is_empty() && self.projects.is_empty()
    }
}

/// Reads up to [`PAGES_A_POLL`] pages of the feed from where `feed` is: the tasks whose text the
/// commits it delivers changed. It reads through the feed's store ([`AppState::feed_store`]),
/// with the keeper's own `paging`, as each reader of the feed does (GitHub #459).
async fn read_feed<S: Store>(
    store: &S,
    feed: &mut Follower,
    paging: &FeedPaging,
) -> Result<Changes, StoreError> {
    let mut changed = Changes::default();
    for _ in 0..PAGES_A_POLL {
        let since = feed.since();
        let page = store.changes_since_paged(since, PAGE, paging).await?;
        let Page { fresh, end } = feed.sort_read(page, paging.cut_short());
        for set in fresh {
            feed.delivered(set.versionstamp);
            changed.projects.extend(set.projects);
            for entry in &set.entries {
                if matches!(
                    entry.verb,
                    EventVerb::Created | EventVerb::Edited | EventVerb::NoteAdded
                ) && let Some(task) = &entry.task
                {
                    changed.tasks.insert(task.id.clone());
                }
            }
        }
        feed.finish(end);
        if feed.catching_up().is_none() {
            break;
        }
    }
    Ok(changed)
}

fn take(
    ask: Ask,
    pending: &mut BTreeSet<TaskId>,
    waiting: &mut Vec<oneshot::Sender<Result<Arc<SearchIndex>, NotReady>>>,
) {
    match ask {
        Ask::Changed(task) => {
            pending.insert(task);
        }
        Ask::ChangedMany(tasks) => pending.extend(tasks),
        Ask::Fresh(reply) => waiting.push(reply),
    }
}

/// Builds the index in `root` from every project's pages of text, with `start` as its
/// position.
async fn build<S: Store + 'static>(
    state: AppState<S>,
    root: PathBuf,
    start: Versionstamp,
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
    let text = position_text(start);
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
