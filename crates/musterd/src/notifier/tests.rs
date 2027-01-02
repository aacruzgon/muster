//! The notifier against T0's `MemStore`: who is told about each change, the ready scans,
//! the lease warnings the reaper hands it, the inbox's long poll, the cursor, and the push
//! of a batch. Real time drives its loop (a poll a second, a 200 ms batch window).

use core::num::{NonZeroU32, NonZeroU64};
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, AgentKind, BlockedOn, ClaimToken, Credential, EditGuard, EventId, EventVerb,
    HistoryEntry, HistoryPosition, Lease, Link, NewNotice, Note, NoteKind, NoteSource, Notice,
    NoticeKind, NoticeNumber, Outcome, Priority, Project, ProjectKey, ProjectName, PushTarget,
    RepoMatch, SearchText, Subscription, Task, TaskId, TaskKind, Title, Versionstamp,
};
use muster_store::{
    AgentReport, ArchivableEvents, BlockRequest, ChangeSet, ClaimGranted, ClaimRequest,
    ClaimTarget, CloseRequest, DatabaseStatus, ExpiredLease, ExportPages, FeedPaging, Inbox,
    InboxQuery, NewNote, NewTask, Owing, PushBacklog, PushSettled, ReadyQuery, Renewed,
    RequestHash, Respond, SearchHit, ShowRequest, Store, StoreResult, StoredResponse, TaskFilter,
    TaskPatch, TaskSnapshot, WriteContext, Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use tokio::task::JoinHandle;

use super::{read_cursor, run};
use crate::AppState;
use crate::config::Config;

mod expiry;

// ---- A store that lets a test commit during the ready scan --------------------------

/// `MemStore`, with a close that commits right after `ready` has read: a commit made during
/// the scan at a start with no cursor, after its tasks were read. The health timer's tests
/// use it too, for writes of notices that fail.
pub(crate) struct Hooked {
    inner: Arc<MemStore>,
    during_scan: Mutex<Option<(WriteContext, CloseRequest)>>,
    /// Whether reading the owed pushes fails.
    owed_unreadable: std::sync::atomic::AtomicBool,
    /// Whether reading `counter:notices` fails.
    counter_unreadable: std::sync::atomic::AtomicBool,
    /// Each read of a page of owed pushes: whose, and the number it read after.
    owed_reads: Mutex<Vec<(AgentId, NoticeNumber)>>,
    /// What the coming writes of notices do, the first first; they succeed once it is empty.
    pub(crate) notice_faults: Mutex<VecDeque<NoticeFault>>,
    /// How many pages of a task's history were read.
    shows: std::sync::atomic::AtomicUsize,
    /// Where each read of a task's history (`show`) read its events on from.
    shown_after: Mutex<Vec<Option<HistoryPosition>>>,
    /// While set, every read of a task's history fails.
    failing_shows: std::sync::atomic::AtomicBool,
    /// How many times the unread inboxes were read.
    pub(crate) unread_reads: std::sync::atomic::AtomicUsize,
    /// How long each read of the unread inboxes takes at least.
    pub(crate) unread_delay: Mutex<Duration>,
    /// When set, every read of the unread inboxes fails with this fault.
    pub(crate) unread_fault: Mutex<Option<UnreadFault>>,
    /// The reads of the feed and the writes of notices, in order.
    feed_calls: Mutex<Vec<FeedCall>>,
    /// How long each read of the feed takes at least.
    pub(crate) read_delay: Mutex<Duration>,
    /// When each read of the feed ended, with the change sets it returned.
    reads: Mutex<Vec<(std::time::Instant, usize)>>,
    /// When each write of notices began.
    writes: Mutex<Vec<std::time::Instant>>,
    /// How long each read of the subscriptions takes at least: the notifier reads them once
    /// for each page with new change sets.
    subscriptions_delay: Mutex<Duration>,
    /// A change set that isn't visible yet: reads leave it out until one returns a full page
    /// past it, and it is visible from then on, as a commit that finished late would be.
    pub(crate) hidden: Mutex<Option<Versionstamp>>,
    /// Whether a full page passed the hidden change set.
    pub(crate) passed_hidden: std::sync::atomic::AtomicBool,
    /// When not zero, the hidden change set stays hidden until a read returns a stamp more
    /// than this past its own, rather than until a full page passes it.
    hidden_for: Mutex<SignedDuration>,
    /// The paging each read of the feed was given, by its address, in order.
    pub(crate) pagings: Mutex<Vec<u64>>,
    /// When not zero, a read of the feed returns at most this many change sets, and one that
    /// left some out says it was cut short ([`FeedPaging::cut_short`]), as the store's does
    /// after a page that failed or past half its deadline.
    pub(crate) cut_reads_at: std::sync::atomic::AtomicUsize,
    /// While set, every read of the feed returns no change set, as one made before any commit
    /// would: a test makes several commits and lets the next read find them all at once.
    pub(crate) feed_paused: std::sync::atomic::AtomicBool,
    /// When set, the read after the next full page of the feed fails, once.
    pub(crate) fail_after_full: std::sync::atomic::AtomicBool,
    /// Whether the read in progress is the one after a full page that must fail.
    fail_next: std::sync::atomic::AtomicBool,
    /// Where the change feed starts, as `Store::feed_start` tells it: a restored database's
    /// starts when it was restored. `None` leaves it to the store.
    pub(crate) feed_start: Mutex<Option<Versionstamp>>,
    /// The tasks whose history the feed carries as an import's (`after.imported`). A
    /// background reader's page ([`FeedPaging::background`]) holds, as the store's compact feed
    /// does, their project's marker in place of that history.
    pub(crate) imported: Mutex<BTreeSet<TaskId>>,
    /// When set, a build's read of a project's page after its first waits for a permit of
    /// this, once: the build has read the project's tasks, and a test writes behind it.
    pub(crate) build_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// What runs in an import's transaction, before it writes.
    pub(crate) during_import: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// What runs when a task is created, before the store writes it.
    pub(crate) during_create: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Whether a build's read is waiting at the gate.
    pub(crate) build_held: std::sync::atomic::AtomicBool,
    /// How many of the next reads of tasks' text (`task_texts`) fail, as SurrealDB past its
    /// deadline would.
    pub(crate) failing_texts: Mutex<usize>,
    /// While set, every read of where the feed starts fails.
    pub(crate) failing_feed_start: std::sync::atomic::AtomicBool,
    /// While set, every read of the feed fails, as one holding a change set past the SDK's
    /// reply limit would (the re-audit of #504).
    pub(crate) failing_feed: std::sync::atomic::AtomicBool,
    /// When set, the next read of the projects fails, once: a build fails.
    pub(crate) failing_build: std::sync::atomic::AtomicBool,
    /// How many of the next reads of the feed fail, as `failing_feed` does.
    pub(crate) failing_feed_reads: std::sync::atomic::AtomicUsize,
    /// How many of the next reads of where the feed starts fail.
    pub(crate) failing_feed_starts: std::sync::atomic::AtomicUsize,
    /// Every this-many-th read of tasks' text fails, counting from the first read (0: none).
    pub(crate) failing_text_every: std::sync::atomic::AtomicUsize,
    /// How many reads of tasks' text it was asked for.
    pub(crate) text_reads: std::sync::atomic::AtomicUsize,
    /// The reads of tasks and of their links, which say whether a task is ready.
    readiness: Mutex<ReadinessReads>,
}

/// What [`Hooked`] counts of the reads of tasks and links, and what they do.
#[derive(Debug, Default)]
struct ReadinessReads {
    /// How many there were.
    made: usize,
    /// How many are being answered, and the most there were at once.
    running: usize,
    most_at_once: usize,
    /// How long each takes at least.
    delay: Duration,
    /// The task whose reads fail.
    failing: Option<TaskId>,
}

/// A read of the feed, with the change sets it returned, or a write of notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedCall {
    Read(usize),
    Write,
}

/// How a read of the unread inboxes fails in tests.
#[derive(Debug, Clone, Copy)]
pub(crate) enum UnreadFault {
    /// The store's own transaction deadline expired (`TransactionTimedOut`).
    TimedOut,
    /// A non-timeout database error.
    Unavailable,
}

/// How a write of notices fails.
#[derive(Debug, Clone, Copy)]
pub(crate) enum NoticeFault {
    /// It writes nothing.
    Refused,
    /// It commits, and its answer is lost.
    AnswerLost,
}

impl Hooked {
    pub(crate) fn new(inner: Arc<MemStore>) -> Self {
        Self {
            inner,
            during_scan: Mutex::new(None),
            owed_unreadable: std::sync::atomic::AtomicBool::new(false),
            counter_unreadable: std::sync::atomic::AtomicBool::new(false),
            owed_reads: Mutex::new(Vec::new()),
            notice_faults: Mutex::new(VecDeque::new()),
            shows: std::sync::atomic::AtomicUsize::new(0),
            shown_after: Mutex::new(Vec::new()),
            failing_shows: std::sync::atomic::AtomicBool::new(false),
            unread_reads: std::sync::atomic::AtomicUsize::new(0),
            unread_delay: Mutex::new(Duration::ZERO),
            unread_fault: Mutex::new(None),
            feed_calls: Mutex::new(Vec::new()),
            read_delay: Mutex::new(Duration::ZERO),
            reads: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
            subscriptions_delay: Mutex::new(Duration::ZERO),
            hidden: Mutex::new(None),
            passed_hidden: std::sync::atomic::AtomicBool::new(false),
            hidden_for: Mutex::new(SignedDuration::ZERO),
            pagings: Mutex::new(Vec::new()),
            cut_reads_at: std::sync::atomic::AtomicUsize::new(0),
            feed_paused: std::sync::atomic::AtomicBool::new(false),
            fail_after_full: std::sync::atomic::AtomicBool::new(false),
            fail_next: std::sync::atomic::AtomicBool::new(false),
            feed_start: Mutex::new(None),
            imported: Mutex::new(BTreeSet::new()),
            build_gate: Mutex::new(None),
            during_import: Mutex::new(None),
            during_create: Mutex::new(None),
            build_held: std::sync::atomic::AtomicBool::new(false),
            failing_texts: Mutex::new(0),
            failing_feed_start: std::sync::atomic::AtomicBool::new(false),
            failing_feed: std::sync::atomic::AtomicBool::new(false),
            failing_build: std::sync::atomic::AtomicBool::new(false),
            failing_feed_reads: std::sync::atomic::AtomicUsize::new(0),
            failing_feed_starts: std::sync::atomic::AtomicUsize::new(0),
            failing_text_every: std::sync::atomic::AtomicUsize::new(0),
            text_reads: std::sync::atomic::AtomicUsize::new(0),
            readiness: Mutex::new(ReadinessReads::default()),
        }
    }

    /// Takes one off `left` if it isn't 0: whether it wasn't, so this call fails.
    fn take_one(left: &std::sync::atomic::AtomicUsize) -> bool {
        left.try_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |n| n.checked_sub(1),
        )
        .is_ok()
    }

    fn readiness(&self) -> std::sync::MutexGuard<'_, ReadinessReads> {
        self.readiness
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts a read of `id` or its links, for as long as it takes.
    async fn readiness_read(&self, id: &TaskId) -> StoreResult<()> {
        let (delay, failing) = {
            let mut reads = self.readiness();
            reads.made += 1;
            reads.running += 1;
            reads.most_at_once = reads.most_at_once.max(reads.running);
            (reads.delay, reads.failing.as_ref() == Some(id))
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        self.readiness().running -= 1;
        if failing {
            return Err(muster_store::StoreError::Unavailable("no task".into()));
        }
        Ok(())
    }

    /// How many reads of the feed it answered.
    pub(crate) fn feed_reads(&self) -> usize {
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    fn record(&self, call: FeedCall) {
        self.feed_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    async fn after_ready(&self) {
        let pending = self
            .during_scan
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((ctx, request)) = pending {
            let _ = self.inner.close(&ctx, request, &rsp).await.unwrap();
        }
    }
}

impl Store for Hooked {
    async fn index_texts(
        &self,
        project: &ProjectKey,
        after: Option<muster_core::TaskNumber>,
        bytes: NonZeroU64,
    ) -> StoreResult<Vec<muster_core::TaskText>> {
        let read = self.inner.index_texts(project, after, bytes).await;
        let gate = if after.is_some() {
            self.build_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        } else {
            None
        };
        if let Some(gate) = gate {
            self.build_held
                .store(true, std::sync::atomic::Ordering::SeqCst);
            drop(gate.acquire().await.unwrap());
        }
        read
    }
    async fn task_texts(&self, ids: &[TaskId]) -> StoreResult<Vec<muster_core::TaskText>> {
        let failing = {
            let mut left = self
                .failing_texts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let failing = *left > 0;
            *left = left.saturating_sub(1);
            failing
        };
        let read = self
            .text_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let every = self
            .failing_text_every
            .load(std::sync::atomic::Ordering::SeqCst);
        if failing || (every > 0 && read.is_multiple_of(every)) {
            return Err(muster_store::StoreError::Busy);
        }
        self.inner.task_texts(ids).await
    }
    async fn ready(&self, query: &ReadyQuery, now: Timestamp) -> StoreResult<Vec<Task>> {
        let read = self.inner.ready(query, now).await;
        self.after_ready().await;
        read
    }
    async fn task(&self, id: &TaskId) -> StoreResult<Task> {
        self.readiness_read(id).await?;
        self.inner.task(id).await
    }
    async fn tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        self.inner.tasks(filter).await
    }
    async fn search(
        &self,
        project: Option<&ProjectKey>,
        text: &SearchText,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<SearchHit>> {
        self.inner.search(project, text, limit).await
    }
    async fn links(&self, id: &TaskId, depth: NonZeroU32) -> StoreResult<Vec<Link>> {
        self.readiness_read(id).await?;
        self.inner.links(id, depth).await
    }
    async fn graph(
        &self,
        id: &TaskId,
        depth: NonZeroU32,
    ) -> StoreResult<muster_store::DependencyGraph> {
        self.inner.graph(id, depth).await
    }
    async fn project_graph(
        &self,
        query: &muster_store::ProjectGraphQuery,
        now: Timestamp,
    ) -> StoreResult<muster_store::ProjectGraph> {
        self.inner.project_graph(query, now).await
    }

    async fn notes(&self, id: &TaskId) -> StoreResult<Vec<Note>> {
        self.inner.notes(id).await
    }
    async fn events(&self, id: &TaskId) -> StoreResult<Vec<HistoryEntry>> {
        self.inner.events(id).await
    }
    async fn show(&self, id: &TaskId, request: &ShowRequest) -> StoreResult<TaskSnapshot> {
        use std::sync::atomic::Ordering::SeqCst;
        self.shows.fetch_add(1, SeqCst);
        if let Some(events) = &request.events {
            self.shown_after
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(events.after);
        }
        if self.failing_shows.load(SeqCst) {
            return Err(muster_store::StoreError::Unavailable("no history".into()));
        }
        self.inner.show(id, request).await
    }
    fn export_scoped(
        &self,
        scope: muster_store::ExportScope,
        page: NonZeroU32,
        bytes: NonZeroU64,
    ) -> ExportPages {
        self.inner.export_scoped(scope, page, bytes)
    }
    async fn archivable_events(
        &self,
        now: Timestamp,
        from: Option<&TaskId>,
        limit: NonZeroU32,
    ) -> StoreResult<ArchivableEvents> {
        self.inner.archivable_events(now, from, limit).await
    }
    async fn delete_archived_events(&self, now: Timestamp, ids: &[EventId]) -> StoreResult<u64> {
        self.inner.delete_archived_events(now, ids).await
    }
    async fn import(
        &self,
        ctx: &WriteContext,
        file: &muster_store::ImportFile,
        respond: Respond<'_, muster_store::Imported>,
    ) -> StoreResult<Written<muster_store::Imported>> {
        if let Some(look) = &*self
            .during_import
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            look();
        }
        self.inner.import(ctx, file, respond).await
    }
    async fn create_task(
        &self,
        ctx: &WriteContext,
        task: NewTask,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        if let Some(look) = &*self
            .during_create
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            look();
        }
        self.inner.create_task(ctx, task, respond).await
    }
    async fn edit_task(
        &self,
        ctx: &WriteContext,
        id: &TaskId,
        patch: TaskPatch,
        guard: EditGuard,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.inner.edit_task(ctx, id, patch, guard, respond).await
    }
    async fn link(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, Link>,
    ) -> StoreResult<Written<Link>> {
        self.inner.link(ctx, link, respond).await
    }
    async fn unlink(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        self.inner.unlink(ctx, link, respond).await
    }
    async fn claim(
        &self,
        ctx: &WriteContext,
        request: ClaimRequest,
        respond: Respond<'_, ClaimGranted>,
    ) -> StoreResult<Written<ClaimGranted>> {
        self.inner.claim(ctx, request, respond).await
    }
    async fn renew(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        lease: Lease,
        respond: Respond<'_, Renewed>,
    ) -> StoreResult<Written<Renewed>> {
        self.inner.renew(ctx, task, token, lease, respond).await
    }
    async fn release(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        note: Option<NewNote>,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.inner.release(ctx, task, token, note, respond).await
    }
    async fn close(
        &self,
        ctx: &WriteContext,
        request: CloseRequest,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.inner.close(ctx, request, respond).await
    }
    async fn block(
        &self,
        ctx: &WriteContext,
        request: BlockRequest,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.inner.block(ctx, request, respond).await
    }
    async fn unblock(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.inner.unblock(ctx, task, respond).await
    }
    async fn reopen(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        why: String,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.inner.reopen(ctx, task, why, respond).await
    }
    async fn defer(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        until: Option<Timestamp>,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.inner.defer(ctx, task, until, respond).await
    }
    async fn add_note(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        kind: NoteKind,
        body: String,
        source: Option<NoteSource>,
        respond: Respond<'_, Note>,
    ) -> StoreResult<Written<Note>> {
        self.inner
            .add_note(ctx, task, kind, body, source, respond)
            .await
    }
    async fn expire_leases(&self, now: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        self.inner.expire_leases(now).await
    }
    async fn expire_all(&self, now: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        self.inner.expire_all(now).await
    }
    async fn changes_since_paged(
        &self,
        since: Versionstamp,
        limit: NonZeroU32,
        paging: &FeedPaging,
    ) -> StoreResult<Vec<ChangeSet>> {
        self.pagings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(paging.reader());
        let mut page = self.changes_since(since, limit).await?;
        let cut = self.cut_reads_at.load(std::sync::atomic::Ordering::SeqCst);
        paging.set_cut_short(cut != 0 && page.len() > cut);
        if cut != 0 {
            page.truncate(cut);
        }
        if paging.is_background() {
            for set in &mut page {
                let mut projects = Vec::new();
                set.entries.retain(|entry| {
                    let imported = entry
                        .after
                        .as_ref()
                        .is_some_and(|after| after["imported"] == true);
                    if imported
                        && let Some(task) = &entry.task
                        && !projects.contains(&task.id.project)
                    {
                        projects.push(task.id.project.clone());
                    }
                    !imported
                });
                set.projects.extend(projects);
            }
        }
        Ok(page)
    }
    async fn changes_since(
        &self,
        since: Versionstamp,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<ChangeSet>> {
        let delay = *self
            .read_delay
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if self.failing_feed.load(std::sync::atomic::Ordering::SeqCst)
            || Self::take_one(&self.failing_feed_reads)
        {
            return Err(muster_store::StoreError::Unavailable(
                "the change feed can't be read".into(),
            ));
        }
        if self.feed_paused.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        if self
            .fail_next
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(muster_store::StoreError::Unavailable(
                "the change feed".into(),
            ));
        }
        let hidden = *self.hidden.lock().unwrap_or_else(PoisonError::into_inner);
        let hidden_for = *self
            .hidden_for
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let page = match hidden {
            Some(hidden) if since <= hidden => {
                let more = limit.checked_add(1).unwrap_or(limit);
                let mut page = self.inner.changes_since(since, more).await?;
                page.retain(|set| set.versionstamp != hidden);
                page.truncate(usize::try_from(limit.get()).unwrap_or(usize::MAX));
                let full = page.len() == usize::try_from(limit.get()).unwrap_or(usize::MAX);
                if full && page.last().is_some_and(|set| set.versionstamp > hidden) {
                    if hidden_for.is_zero() {
                        *self.hidden.lock().unwrap_or_else(PoisonError::into_inner) = None;
                    }
                    self.passed_hidden
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                page
            }
            _ => self.inner.changes_since(since, limit).await?,
        };
        // With `hidden_for`, the hidden change set is visible once a read returns a stamp
        // more than that past it, whichever page it is in, as a commit that finished that
        // long after its stamp would be.
        if let Some(hidden) = hidden
            && !hidden_for.is_zero()
        {
            let millis = u64::try_from(hidden_for.as_millis()).unwrap();
            let visible_at = Versionstamp::from_raw(hidden.get() + (millis << 16));
            if page.last().is_some_and(|set| set.versionstamp > visible_at) {
                *self.hidden.lock().unwrap_or_else(PoisonError::into_inner) = None;
            }
        }
        self.record(FeedCall::Read(page.len()));
        self.reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((std::time::Instant::now(), page.len()));
        if page.len() == usize::try_from(limit.get()).unwrap_or(usize::MAX)
            && self
                .fail_after_full
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.fail_next
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let imported = self
            .imported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut page = page;
        for entry in page.iter_mut().flat_map(|set| set.entries.iter_mut()) {
            if entry
                .task
                .as_ref()
                .is_some_and(|t| imported.contains(&t.id))
            {
                let after = entry.after.get_or_insert_with(|| serde_json::json!({}));
                after["imported"] = true.into();
            }
        }
        Ok(page)
    }
    async fn feed_start(&self) -> StoreResult<Option<Versionstamp>> {
        if self
            .failing_feed_start
            .load(std::sync::atomic::Ordering::SeqCst)
            || Self::take_one(&self.failing_feed_starts)
        {
            return Err(muster_store::StoreError::Busy);
        }
        let start = *self
            .feed_start
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match start {
            Some(start) => Ok(Some(start)),
            None => self.inner.feed_start().await,
        }
    }
    async fn deferrals_ended(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> StoreResult<Vec<TaskId>> {
        self.inner.deferrals_ended(after, until).await
    }
    async fn status(&self) -> StoreResult<DatabaseStatus> {
        self.inner.status().await
    }
    async fn projects(&self) -> StoreResult<Vec<Project>> {
        if self
            .failing_build
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(muster_store::StoreError::Busy);
        }
        self.inner.projects().await
    }
    async fn project(&self, key: &ProjectKey) -> StoreResult<Project> {
        self.inner.project(key).await
    }
    async fn project_for_repo(&self, repo: &RepoMatch) -> StoreResult<Project> {
        self.inner.project_for_repo(repo).await
    }
    async fn create_project(
        &self,
        ctx: &WriteContext,
        key: ProjectKey,
        name: ProjectName,
        respond: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        self.inner.create_project(ctx, key, name, respond).await
    }
    async fn map_repo(
        &self,
        ctx: &WriteContext,
        key: &ProjectKey,
        repo: RepoMatch,
        respond: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        self.inner.map_repo(ctx, key, repo, respond).await
    }
    async fn subscribe(
        &self,
        ctx: &WriteContext,
        subscription: Subscription,
        respond: Respond<'_, Subscription>,
    ) -> StoreResult<Written<Subscription>> {
        self.inner.subscribe(ctx, subscription, respond).await
    }
    async fn extend_subscription(
        &self,
        ctx: &WriteContext,
        project: Option<&ProjectKey>,
        notices: BTreeSet<NoticeKind>,
        respond: Respond<'_, Subscription>,
    ) -> StoreResult<Written<Subscription>> {
        self.inner
            .extend_subscription(ctx, project, notices, respond)
            .await
    }
    async fn unsubscribe(
        &self,
        ctx: &WriteContext,
        agent: &AgentId,
        project: Option<&ProjectKey>,
        respond: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        self.inner.unsubscribe(ctx, agent, project, respond).await
    }
    async fn subscriptions(&self, now: Timestamp) -> StoreResult<Vec<Subscription>> {
        let delay = *self
            .subscriptions_delay
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        self.inner.subscriptions(now).await
    }
    async fn write_notices(&self, notices: Vec<NewNotice>) -> StoreResult<Vec<Notice>> {
        self.record(FeedCall::Write);
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(std::time::Instant::now());
        let fault = self
            .notice_faults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        match fault {
            None => self.inner.write_notices(notices).await,
            Some(NoticeFault::Refused) => Err(muster_store::StoreError::Busy),
            Some(NoticeFault::AnswerLost) => {
                let _ = self.inner.write_notices(notices).await?;
                Err(muster_store::StoreError::Busy)
            }
        }
    }
    async fn unread_inboxes(&self) -> StoreResult<Option<Vec<muster_store::UnreadInbox>>> {
        self.unread_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let delay = *self
            .unread_delay
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let fault = *self
            .unread_fault
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match fault {
            Some(UnreadFault::TimedOut) => Err(muster_store::StoreError::Unavailable(Box::new(
                muster_store::TransactionTimedOut {
                    after: muster_store::TRANSACTION_TIMEOUT,
                },
            ))),
            Some(UnreadFault::Unavailable) => Err(muster_store::StoreError::Unavailable(
                "database error".into(),
            )),
            None => self.inner.unread_inboxes().await,
        }
    }
    async fn raise_notice_counter(&self, next: NoticeNumber) -> StoreResult<()> {
        self.inner.raise_notice_counter(next).await
    }
    async fn notice_counter(&self) -> StoreResult<NoticeNumber> {
        if self
            .counter_unreadable
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(muster_store::StoreError::Unavailable(
                "notice counter".into(),
            ));
        }
        self.inner.notice_counter().await
    }
    async fn inbox(&self, query: &InboxQuery) -> StoreResult<Inbox> {
        self.inner.inbox(query).await
    }
    async fn mark_inbox_read(
        &self,
        ctx: &WriteContext,
        through: NoticeNumber,
        respond: Respond<'_, NoticeNumber>,
    ) -> StoreResult<Written<NoticeNumber>> {
        self.inner.mark_inbox_read(ctx, through, respond).await
    }
    async fn set_push(
        &self,
        ctx: &WriteContext,
        target: Option<PushTarget>,
        respond: Respond<'_, Option<PushTarget>>,
    ) -> StoreResult<Written<Option<PushTarget>>> {
        self.inner.set_push(ctx, target, respond).await
    }
    async fn set_push_if_unset(
        &self,
        ctx: &WriteContext,
        target: PushTarget,
        respond: Respond<'_, Option<PushTarget>>,
    ) -> StoreResult<Written<Option<PushTarget>>> {
        self.inner.set_push_if_unset(ctx, target, respond).await
    }
    async fn push_target(&self, agent: &AgentId) -> StoreResult<Option<PushTarget>> {
        self.inner.push_target(agent).await
    }
    async fn purge_requests(&self, before: Timestamp) -> StoreResult<u64> {
        self.inner.purge_requests(before).await
    }
    async fn purge_notices(&self, before: Timestamp) -> StoreResult<u64> {
        self.inner.purge_notices(before).await
    }
    async fn owing_recipients(&self) -> StoreResult<Vec<muster_store::Owing>> {
        if self
            .owed_unreadable
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(muster_store::StoreError::Unavailable("owed pushes".into()));
        }
        self.inner.owing_recipients().await
    }
    async fn pending_pushes(
        &self,
        agent: &AgentId,
        after: NoticeNumber,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<muster_store::PendingPush>> {
        if self
            .owed_unreadable
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(muster_store::StoreError::Unavailable("owed pushes".into()));
        }
        self.owed_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((agent.clone(), after));
        self.inner.pending_pushes(agent, after, limit).await
    }
    async fn settle_pushes(
        &self,
        agent: &AgentId,
        numbers: &[NoticeNumber],
        settled: muster_store::PushSettled,
    ) -> StoreResult<()> {
        self.inner.settle_pushes(agent, numbers, settled).await
    }
    async fn push_backlog(&self, since: Timestamp) -> StoreResult<muster_store::PushBacklog> {
        self.inner.push_backlog(since).await
    }
    async fn purge_feed_copies(&self, before: Timestamp) -> StoreResult<u64> {
        self.inner.purge_feed_copies(before).await
    }
    async fn retire_agents(&self, before: Timestamp) -> StoreResult<Vec<AgentId>> {
        self.inner.retire_agents(before).await
    }
    async fn agents(
        &self,
        scope: muster_store::AgentScope,
    ) -> StoreResult<Vec<muster_core::Agent>> {
        self.inner.agents(scope).await
    }
    async fn touch_agent(&self, report: AgentReport<'_>, now: Timestamp) -> StoreResult<()> {
        self.inner.touch_agent(report, now).await
    }
    async fn record_machine_sample(
        &self,
        ctx: &WriteContext,
        reading: muster_core::MachineReading,
        respond: Respond<'_, muster_core::MachineSample>,
    ) -> StoreResult<Written<muster_core::MachineSample>> {
        self.inner
            .record_machine_sample(ctx, reading, respond)
            .await
    }
    async fn machine_samples(
        &self,
        since: Timestamp,
    ) -> StoreResult<Vec<muster_core::MachineSample>> {
        self.inner.machine_samples(since).await
    }
    async fn purge_machine_samples(&self, before: Timestamp) -> StoreResult<u64> {
        self.inner.purge_machine_samples(before).await
    }
}

// ---- The fixture --------------------------------------------------------------------

fn t0() -> Timestamp {
    "2026-12-10T12:00:00Z".parse().unwrap()
}

fn config() -> Config {
    Config::parse(
        r#"
bind = "100.64.0.1:7070"
allowed_peers = ["host-b"]
machine_tokens = "/tmp/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
notifier_batch = "PT0.2S"
"#,
        std::path::Path::new("musterd.toml"),
        None,
    )
    .unwrap()
}

fn rsp<T: std::fmt::Debug>(t: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".into(),
        body: format!("{t:?}").into_bytes(),
    }
}

fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

struct Fx {
    mem: Arc<MemStore>,
    store: Arc<Hooked>,
    clock: MemClock,
    state: AppState<Hooked>,
    dir: tempfile::TempDir,
    keys: u64,
    running: Option<JoinHandle<anyhow::Result<()>>>,
    /// How far the notifier's clock is off the store's, whose clock makes the stamps.
    skew: Arc<Mutex<SignedDuration>>,
}

impl Drop for Fx {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            running.abort();
        }
    }
}

impl Fx {
    async fn new() -> Self {
        let clock = MemClock::new(t0());
        let mem = Arc::new(MemStore::new(clock.clone()));
        let store = Arc::new(Hooked::new(Arc::clone(&mem)));
        let now = clock.clone();
        let skew = Arc::new(Mutex::new(SignedDuration::ZERO));
        let off = Arc::clone(&skew);
        let state = AppState::new(Arc::clone(&store), config()).with_clock(Arc::new(move || {
            now.now() + *off.lock().unwrap_or_else(PoisonError::into_inner)
        }));
        let dir = tempfile::tempdir().unwrap();
        state.notices().set_cursor_path(dir.path().join("cursor"));
        let mut fx = Self {
            mem,
            store,
            clock,
            state,
            dir,
            keys: 0,
            running: None,
            skew,
        };
        for key in ["uwb", "web"] {
            let ctx = fx.ctx("mac:orch");
            let _ = fx
                .mem
                .create_project(&ctx, key.parse().unwrap(), key.parse().unwrap(), &rsp)
                .await
                .unwrap();
        }
        fx
    }

    fn cursor_path(&self) -> PathBuf {
        self.dir.path().join("cursor")
    }

    fn tick(&self) {
        self.clock.advance(SignedDuration::from_millis(1)).unwrap();
    }

    fn ctx(&mut self, who: &str) -> WriteContext {
        self.keys += 1;
        let mut hash = [0_u8; 32];
        hash[..8].copy_from_slice(&self.keys.to_be_bytes());
        self.tick();
        WriteContext {
            agent: agent(who),
            idempotency: format!("key-{}", self.keys).parse().unwrap(),
            request_hash: RequestHash(hash),
            now: self.clock.now(),
        }
    }

    async fn seen(&self, who: &str) {
        let who = agent(who);
        self.mem
            .touch_agent(
                AgentReport {
                    agent: &who,
                    kind: AgentKind::Claude,
                    model: None,
                    launcher: None,
                    run: None,
                    orchestrator: None,
                },
                self.clock.now(),
            )
            .await
            .unwrap();
    }

    async fn task_in(
        &mut self,
        project: &str,
        kind: TaskKind,
        blocks: &[&TaskId],
        parent: Option<&TaskId>,
    ) -> TaskId {
        let ctx = self.ctx("mac:orch");
        let new = NewTask {
            project: project.parse().unwrap(),
            title: Title::new("a task").unwrap(),
            body: String::new(),
            kind,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: blocks.iter().map(|t| (*t).clone()).collect(),
            parent: parent.cloned(),
        };
        match self.mem.create_task(&ctx, new, &rsp).await.unwrap() {
            Written::Fresh(task) => task.id,
            Written::Replayed(r) => panic!("{r:?}"),
        }
    }

    async fn task(&mut self) -> TaskId {
        self.task_in("uwb", TaskKind::Task, &[], None).await
    }

    async fn watch(&mut self, who: &str, project: Option<&str>, kinds: &[NoticeKind]) {
        let ctx = self.ctx(who);
        let s = Subscription {
            agent: agent(who),
            project: project.map(|p| p.parse().unwrap()),
            notices: Subscription::wanted(kinds.iter().copied().collect()).unwrap(),
            expires_at: None,
        };
        let _ = self.mem.subscribe(&ctx, s, &rsp).await.unwrap();
    }

    async fn claim(&mut self, who: &str, task: &TaskId) -> ClaimGranted {
        let ctx = self.ctx(who);
        let request = ClaimRequest {
            target: ClaimTarget::Task(task.clone()),
            lease: Lease::new(SignedDuration::from_mins(15)).unwrap(),
        };
        match self.mem.claim(&ctx, request, &rsp).await.unwrap() {
            Written::Fresh(granted) => granted,
            Written::Replayed(r) => panic!("{r:?}"),
        }
    }

    fn close_request(task: &TaskId, credential: Credential) -> CloseRequest {
        CloseRequest {
            task: task.clone(),
            credential,
            outcome: Outcome::Done,
            duplicate_of: None,
            report: None,
        }
    }

    async fn close(&mut self, who: &str, task: &TaskId, credential: Credential) {
        let ctx = self.ctx(who);
        let _ = self
            .mem
            .close(&ctx, Self::close_request(task, credential), &rsp)
            .await
            .unwrap();
    }

    async fn note(&mut self, who: &str, task: &TaskId) {
        self.note_of(NoteKind::Progress, who, task, "hello").await;
    }

    async fn note_of(&mut self, kind: NoteKind, who: &str, task: &TaskId, body: &str) {
        let ctx = self.ctx(who);
        let _ = self
            .mem
            .add_note(&ctx, task, kind, body.into(), None, &rsp)
            .await
            .unwrap();
    }

    /// Starts the notifier: it takes its starting point now.
    fn start(&mut self) {
        let future = run(self.state.clone());
        self.running = Some(tokio::spawn(future));
    }

    /// Stops it, as a kill would: nothing after the last await it reached runs.
    async fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            running.abort();
            let _ = running.await;
        }
    }

    async fn inbox(&self, who: &str) -> Vec<Notice> {
        self.mem
            .inbox(&InboxQuery {
                agent: agent(who),
                after: Some(NoticeNumber::NONE),
                limit: NonZeroU32::new(100).unwrap(),
            })
            .await
            .unwrap()
            .notices
    }

    /// Waits until `who`'s inbox holds `n` notices, and a poll more to show no others come.
    async fn settle(&self, who: &str, n: usize) -> Vec<Notice> {
        comes(async || self.inbox(who).await.len() >= n).await;
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        self.inbox(who).await
    }
}

fn kinds(notices: &[Notice]) -> Vec<(NoticeKind, String)> {
    notices
        .iter()
        .map(|n| {
            (
                n.kind,
                n.task
                    .as_ref()
                    .map_or_else(String::new, ToString::to_string),
            )
        })
        .collect()
}

/// A start with a cursor, so no ready scan runs.
fn with_cursor(fx: &Fx) {
    let now = Versionstamp::at(fx.clock.now()).unwrap();
    super::write_cursor(&fx.cursor_path(), now).unwrap();
}

// ---- Who is told --------------------------------------------------------------------

/// The holder hears of another agent's note and of a forced close, which ends its notices;
/// its own note tells it nothing. A subscriber hears of the claim only when it names
/// `claimed`, and of the close.
#[tokio::test]
async fn the_holder_and_subscribers_are_told_once_each() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let task = fx.task().await;
    fx.watch("mac:orch", Some("uwb"), &[NoticeKind::Closed])
        .await;
    fx.watch("mac:claims", None, &[NoticeKind::Claimed]).await;
    fx.watch("mac:web", Some("web"), &[NoticeKind::Closed])
        .await;
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = fx.claim("mac:w1", &task).await;
    fx.note("mac:w1", &task).await;
    fx.note("mac:orch", &task).await;
    fx.close("mac:orch", &task, Credential::Force).await;
    let w1 = fx.settle("mac:w1", 2).await;
    assert_eq!(
        kinds(&w1),
        [
            (NoticeKind::NoteAdded, task.to_string()),
            (NoticeKind::TakenBack, task.to_string())
        ]
    );
    // The note came from an event, which the notice names; numbers rise.
    assert!(w1.iter().all(|n| n.event.is_some()));
    assert!(w1[0].number < w1[1].number);
    assert_eq!(
        kinds(&fx.inbox("mac:orch").await),
        [(NoticeKind::Closed, task.to_string())]
    );
    assert_eq!(
        kinds(&fx.inbox("mac:claims").await),
        [(NoticeKind::Claimed, task.to_string())]
    );
    assert!(fx.inbox("mac:web").await.is_empty(), "expected nothing");
}

/// A person's comment on the pull request reaches the holder as `note_added`, and who names
/// `comment` as that; one from outside isn't told to the holder. No notice holds a word of
/// either, or who wrote it: each is compared whole.
#[tokio::test]
async fn a_comment_is_told_by_what_kind_of_note_it_is() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let task = fx.task().await;
    fx.watch("mac:orch", Some("uwb"), &[NoticeKind::Comment])
        .await;
    let _ = fx.claim("mac:w1", &task).await;
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    for kind in [NoteKind::Comment, NoteKind::Outside] {
        fx.note_of(kind, "pc:stranger", &task, "zebrafinch").await;
    }
    let lines = |notices: &[Notice]| -> Vec<String> {
        for notice in notices {
            let whole = serde_json::to_string(&crate::inbox::view(notice)).unwrap();
            assert!(!whole.contains("zebrafinch"), "{whole}");
            assert!(!whole.contains("stranger"), "{whole}");
        }
        notices.iter().map(muster_core::summary).collect()
    };
    assert_eq!(
        lines(&fx.settle("mac:orch", 2).await),
        [
            format!("{task}: a person commented on the pull request"),
            format!("{task}: somebody from outside commented, for a person to read"),
        ]
    );
    assert_eq!(
        lines(&fx.inbox("mac:w1").await),
        [format!("{task}: another agent added a note")]
    );
}

/// Closing a task's last blocker makes it ready: a `ready` naming the close's event.
#[tokio::test]
async fn closing_the_last_blocker_tells_subscribers_the_task_is_ready() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let waiting = fx.task().await;
    let first = fx.task_in("uwb", TaskKind::Task, &[&waiting], None).await;
    let second = fx.task_in("uwb", TaskKind::Task, &[&waiting], None).await;
    fx.watch("mac:orch", Some("uwb"), &[NoticeKind::Ready])
        .await;
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    fx.close("mac:orch", &first, Credential::Force).await;
    // The blockers were created ready, and say so; `waiting` isn't, while one is open.
    let about = |told: Vec<Notice>| {
        told.into_iter()
            .filter(|n| n.task.as_ref() == Some(&waiting))
            .collect::<Vec<_>>()
    };
    let told = fx.settle("mac:orch", 2).await;
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(about(told).is_empty(), "one blocker still open");
    fx.close("mac:orch", &second, Credential::Force).await;
    let told = about(fx.settle("mac:orch", 3).await);
    assert_eq!(kinds(&told), [(NoticeKind::Ready, waiting.to_string())]);
    assert_eq!(told[0].source, told[0].event.as_ref().unwrap().as_str());
}

/// A deferral that ends writes nothing, so the deferral scan finds it.
#[tokio::test]
async fn a_deferral_that_ends_makes_its_task_ready() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let task = fx.task().await;
    let until = fx.clock.now() + SignedDuration::from_secs(1);
    let ctx = fx.ctx("mac:orch");
    let _ = fx.mem.defer(&ctx, &task, Some(until), &rsp).await.unwrap();
    fx.watch("mac:orch", None, &[NoticeKind::Ready]).await;
    fx.start();
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert!(fx.inbox("mac:orch").await.is_empty(), "expected nothing");
    fx.clock.set(until + SignedDuration::from_millis(1));
    let told = fx.settle("mac:orch", 1).await;
    assert_eq!(kinds(&told), [(NoticeKind::Ready, task.to_string())]);
    assert_eq!(told[0].source, format!("defer:{until}"));
    assert_eq!(told[0].event, None);
}

// ---- The ready scan at a start with no cursor ---------------------------------------

/// The notifier reads and writes through its own store, never the requests': `musterd serve`
/// gives it a connection of its own, so a reply too large for the SDK, which resets the
/// connection it came on, can't fail the requests' calls (GitHub #459).
#[tokio::test]
async fn the_notifier_works_through_its_own_store() {
    let mut fx = Fx::new().await;
    let ready = fx.task().await;
    fx.watch("mac:uwb", Some("uwb"), &[NoticeKind::Ready]).await;
    // The requests' store holds nothing: a notifier that read it would announce nothing.
    let requests = Arc::new(Hooked::new(Arc::new(MemStore::new(fx.clock.clone()))));
    let now = fx.clock.clone();
    fx.state = AppState::new(requests, config())
        .with_clock(Arc::new(move || now.now()))
        .with_feed_store(Arc::clone(&fx.store));
    fx.state.notices().set_cursor_path(fx.cursor_path());
    fx.start();
    let told = fx.settle("mac:uwb", 1).await;
    let tasks: Vec<_> = told.iter().filter_map(|n| n.task.clone()).collect();
    assert_eq!(tasks, vec![ready.clone()]);
    // And the change feed it follows after the scan is its store's too.
    let later = fx.task().await;
    let told = fx.settle("mac:uwb", 2).await;
    let tasks: Vec<_> = told.iter().filter_map(|n| n.task.clone()).collect();
    assert_eq!(tasks, vec![ready, later]);
}

/// A `ready` for each `open` task that is ready, and none for an epic, a blocked or claimed
/// task, a deferred task or one with a deferred parent, or a task with an open blocker; none
/// to a subscription without `ready` or for another project. The counter is raised to the
/// clock first, and the starting point is saved as the cursor.
#[tokio::test]
async fn the_scan_at_a_start_with_no_cursor_announces_what_is_ready() {
    let mut fx = Fx::new().await;
    let ready = fx.task().await;
    let epic = fx.task_in("uwb", TaskKind::Epic, &[], None).await;
    let blocked = fx.task().await;
    let ctx = fx.ctx("mac:orch");
    let _ = fx
        .mem
        .block(
            &ctx,
            BlockRequest {
                task: blocked.clone(),
                credential: Credential::NoToken,
                on: BlockedOn::Person,
                reason: "a question".into(),
            },
            &rsp,
        )
        .await
        .unwrap();
    let claimed = fx.task().await;
    let _ = fx.claim("mac:w1", &claimed).await;
    let deferred = fx.task().await;
    let ctx = fx.ctx("mac:orch");
    let later = fx.clock.now() + SignedDuration::from_hours(1);
    let _ = fx
        .mem
        .defer(&ctx, &deferred, Some(later), &rsp)
        .await
        .unwrap();
    let parent = fx.task_in("uwb", TaskKind::Epic, &[], None).await;
    let ctx = fx.ctx("mac:orch");
    let _ = fx
        .mem
        .defer(&ctx, &parent, Some(later), &rsp)
        .await
        .unwrap();
    let child = fx.task_in("uwb", TaskKind::Task, &[], Some(&parent)).await;
    let waiting = fx.task().await;
    let free_blocker = fx.task_in("uwb", TaskKind::Task, &[&waiting], None).await;
    let other = fx.task_in("web", TaskKind::Task, &[], None).await;
    fx.watch("mac:uwb", Some("uwb"), &[NoticeKind::Ready]).await;
    fx.watch("mac:all", None, &[]).await;
    fx.watch("mac:noready", Some("uwb"), &[NoticeKind::Blocked])
        .await;
    fx.watch("mac:web", Some("web"), &[NoticeKind::Ready]).await;
    let clock_ms = u64::try_from(fx.clock.now().as_millisecond()).unwrap();
    let start = Versionstamp::at(fx.clock.now()).unwrap();
    fx.start();
    // `free_blocker` itself is ready: it waits on nothing.
    let uwb = fx.settle("mac:uwb", 2).await;
    let mut tasks: Vec<String> = uwb
        .iter()
        .map(|n| n.task.as_ref().unwrap().to_string())
        .collect();
    tasks.sort();
    let mut expected = vec![ready.to_string(), free_blocker.to_string()];
    expected.sort();
    assert_eq!(tasks, expected);
    for n in &uwb {
        assert_eq!(n.kind, NoticeKind::Ready);
        assert_eq!(n.event, None);
        assert_eq!(n.source, "rev:1");
        assert!(n.number.get() >= clock_ms, "{} < {clock_ms}", n.number);
    }
    let mut all: Vec<String> = fx
        .inbox("mac:all")
        .await
        .iter()
        .map(|n| n.task.as_ref().unwrap().to_string())
        .collect();
    all.sort();
    let mut every = vec![
        ready.to_string(),
        free_blocker.to_string(),
        other.to_string(),
    ];
    every.sort();
    assert_eq!(all, every);
    assert!(fx.inbox("mac:noready").await.is_empty(), "expected nothing");
    assert_eq!(
        kinds(&fx.inbox("mac:web").await),
        [(NoticeKind::Ready, other.to_string())]
    );
    for not in [&epic, &blocked, &claimed, &deferred, &child, &waiting] {
        assert!(!tasks.contains(&not.to_string()), "{not}");
    }
    assert_eq!(read_cursor(&fx.cursor_path()).unwrap(), Some(start));
}

/// A crash before the cursor is saved: the restart scans again, writes nothing new for the
/// tasks that haven't changed, and writes what is outstanding.
#[tokio::test]
async fn a_restart_before_the_cursor_is_saved_scans_again_and_writes_only_whats_new() {
    let mut fx = Fx::new().await;
    let first = fx.task().await;
    fx.watch("mac:orch", Some("uwb"), &[NoticeKind::Ready])
        .await;
    fx.start();
    let told = fx.settle("mac:orch", 1).await;
    assert_eq!(kinds(&told), [(NoticeKind::Ready, first.to_string())]);
    fx.stop().await;
    // The cursor is lost, as if the crash came before it was saved.
    std::fs::remove_file(fx.cursor_path()).unwrap();
    let second = fx.task().await;
    fx.clock.advance(SignedDuration::from_secs(1)).unwrap();
    fx.start();
    let told = fx.settle("mac:orch", 2).await;
    assert_eq!(
        kinds(&told),
        [
            (NoticeKind::Ready, first.to_string()),
            (NoticeKind::Ready, second.to_string())
        ]
    );
}

/// A commit made during the scan, after the scan read its task, is still found in the feed:
/// the feed starts from the point taken before the scan.
#[tokio::test]
async fn a_commit_during_the_scan_is_picked_up_from_the_feed() {
    let mut fx = Fx::new().await;
    let waiting = fx.task().await;
    let blocker = fx.task_in("uwb", TaskKind::Task, &[&waiting], None).await;
    fx.watch("mac:orch", Some("uwb"), &[NoticeKind::Ready])
        .await;
    fx.start();
    // The close commits right after the scan's read, which saw `waiting` blocked.
    let ctx = fx.ctx("mac:orch");
    *fx.store.during_scan.lock().unwrap() =
        Some((ctx, Fx::close_request(&blocker, Credential::Force)));
    let told = fx.settle("mac:orch", 2).await;
    let tasks: Vec<String> = told
        .iter()
        .map(|n| n.task.as_ref().unwrap().to_string())
        .collect();
    assert!(
        tasks.contains(&blocker.to_string()),
        "the scan's own: {told:?}"
    );
    assert!(tasks.contains(&waiting.to_string()), "the feed's: {told:?}");
    let from_feed = told
        .iter()
        .find(|n| n.task.as_ref() == Some(&waiting))
        .unwrap();
    assert!(from_feed.event.is_some());
}

// ---- Lease warnings -----------------------------------------------------------------

/// The reaper's scan hands `lease_expiring` to the notifier's write: once per lease end, and
/// again for a lease renewed and left to run out again.
#[tokio::test]
async fn a_lease_running_out_warns_its_holder_once_per_lease_end() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let task = fx.task().await;
    let granted = fx.claim("mac:w1", &task).await;
    fx.start();
    // 15m lease, warn_before 5m: at 10m01s left 4m59s.
    fx.clock.advance(SignedDuration::from_secs(601)).unwrap();
    let state = fx.state.clone();
    assert_eq!(
        crate::reaper::warn_leases(&state, fx.clock.now())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        crate::reaper::warn_leases(&state, fx.clock.now())
            .await
            .unwrap(),
        1
    );
    let told = fx.settle("mac:w1", 1).await;
    assert_eq!(
        kinds(&told),
        [(NoticeKind::LeaseExpiring, task.to_string())]
    );
    assert_eq!(told[0].source, granted.lease_until.to_string());
    // Renewed, then left to run out again.
    let ctx = fx.ctx("mac:w1");
    let _ = fx
        .mem
        .renew(
            &ctx,
            &task,
            &granted.token,
            Lease::new(SignedDuration::from_mins(15)).unwrap(),
            &rsp,
        )
        .await
        .unwrap();
    fx.clock.advance(SignedDuration::from_secs(601)).unwrap();
    let _ = crate::reaper::warn_leases(&state, fx.clock.now())
        .await
        .unwrap();
    let told = fx.settle("mac:w1", 2).await;
    assert_eq!(told.len(), 2);
    assert_ne!(told[0].source, told[1].source);
}

// ---- The inbox's long poll ----------------------------------------------------------

#[tokio::test]
async fn a_long_poll_answers_when_a_notice_is_written() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    clock.start(&mut fx).await;
    let state = fx.state.clone();
    let waiting = |after, wait: &str| {
        let (state, wait) = (state.clone(), wait.parse().unwrap());
        tokio::spawn(async move {
            crate::inbox::read(&state, &agent("mac:w1"), after, Some(wait))
                .await
                .unwrap()
        })
    };
    let wait = waiting(None, "30s");
    real_time(Duration::from_millis(500)).await;
    assert!(!wait.is_finished(), "it waits until something happens");
    fx.note("mac:orch", &task).await;
    // The clock moves one poll of the notifier's on, and the 30 s never run out.
    clock.poll(&fx).await;
    until("the long poll's answer", async || wait.is_finished()).await;
    let inbox = wait.await.unwrap();
    assert_eq!(
        kinds(&inbox.notices),
        [(NoticeKind::NoteAdded, task.to_string())]
    );
    // With nothing to answer, the wait runs out and answers nothing.
    let wait = waiting(Some(inbox.notices[0].number), "1s");
    real_time(Duration::from_millis(500)).await;
    assert!(!wait.is_finished(), "its second hasn't passed");
    until("the wait to run out", async || {
        clock.advance(Duration::from_secs(1)).await;
        wait.is_finished()
    })
    .await;
    assert!(wait.await.unwrap().notices.is_empty(), "expected nothing");
}

/// A stop ends a long poll at once, answering what there is, so a waiting `muster inbox` never
/// holds up the server's graceful drain (GitHub #216); a poll that starts after the stop
/// doesn't wait at all.
#[tokio::test]
async fn a_stop_ends_a_long_poll_at_once() {
    let fx = Fx::new().await;
    // Its clock never moves, so no wait here runs out.
    let _clock = StoppedClock::new();
    let waiting = || {
        let state = fx.state.clone();
        tokio::spawn(async move {
            crate::inbox::read(&state, &agent("mac:w1"), None, Some("60s".parse().unwrap())).await
        })
    };
    let wait = waiting();
    real_time(Duration::from_millis(200)).await;
    assert!(
        !wait.is_finished(),
        "the poll waits until something happens"
    );
    fx.state.stop();
    until("the stop to end the wait", async || wait.is_finished()).await;
    let inbox = wait.await.unwrap().unwrap();
    assert!(inbox.notices.is_empty(), "expected nothing");

    let late = waiting();
    until("a poll after the stop", async || late.is_finished()).await;
    let inbox = late.await.unwrap().unwrap();
    assert!(inbox.notices.is_empty(), "expected nothing");
}

// ---- Pushes and the cursor ----------------------------------------------------------

/// Notices for one recipient within the window are one push; the cursor is saved past what
/// was delivered once the push has finished.
#[tokio::test]
async fn a_batch_is_one_push_per_recipient_and_the_cursor_follows() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let calls = fx.dir.path().join("calls");
    let program = fx.dir.path().join("rex-agent");
    muster_testkit::script::write_executable(
        &program,
        &format!(
            "#!/bin/sh\nprintf '%s\\n==\\n' \"$3\" >> '{}'\n",
            calls.display()
        ),
    );
    fx.state.notices().set_rex_program(program.into_os_string());
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    fx.seen("mac:w1").await;
    let ctx = fx.ctx("mac:w1");
    let _ = fx
        .mem
        .set_push(&ctx, Some(PushTarget::Rex), &rsp)
        .await
        .unwrap();
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    fx.note("mac:orch", &task).await;
    fx.note("mac:a2", &task).await;
    let told = fx.settle("mac:w1", 2).await;
    assert_eq!(told.len(), 2);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let pushed = std::fs::read_to_string(&calls).unwrap();
    assert_eq!(
        pushed,
        format!(
            "[muster #{}] {task}: another agent added a note\n\
             [muster #{}] {task}: another agent added a note\n==\n",
            told[0].number, told[1].number
        )
    );
    let cursor = read_cursor(&fx.cursor_path()).unwrap().unwrap();
    let newest = fx
        .mem
        .changes_since(Versionstamp::ZERO, NonZeroU32::new(1000).unwrap())
        .await
        .unwrap()
        .last()
        .unwrap()
        .versionstamp;
    assert_eq!(Some(cursor), newest.next());
}

/// A batch goes out when its window ends, not at the next poll (#304): a notice the poll
/// wrote is pushed with the clock still short of the next one.
#[tokio::test]
async fn a_batch_is_pushed_when_its_window_ends_not_at_the_next_poll() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let log = rex_logging_pushes(&fx, "nobody");
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    fx.push_to_rex("mac:w1").await;
    clock.start(&mut fx).await;
    fx.note("mac:orch", &task).await;
    clock.poll(&fx).await;
    fx.told("mac:w1", 1).await;
    clock.window_over_before_the_poll(&fx).await;
    pushes_made(&log, 1).await;
}

/// The loop sleeps for what is left of the batch's window, no more and not nothing: a wait of
/// zero while the window is open would wake it again at once, and spin.
#[test]
fn the_loop_sleeps_for_what_is_left_of_the_batchs_window() {
    let window = SignedDuration::from_millis(200);
    let opened = t0();
    let mut batch = muster_core::PushBatch::new(window);
    assert_eq!(super::window_wait(&batch, opened), Duration::ZERO);
    batch.add(agent("mac:w1"), (), opened);
    assert_eq!(
        super::window_wait(&batch, opened),
        Duration::from_millis(200)
    );
    assert_eq!(
        super::window_wait(&batch, opened + SignedDuration::from_millis(50)),
        Duration::from_millis(150)
    );
    assert_eq!(super::window_wait(&batch, opened + window), Duration::ZERO);
    assert_eq!(
        super::window_wait(&batch, opened + SignedDuration::from_secs(3)),
        Duration::ZERO
    );
}

/// Each push in a `rex` log written as `"$2\n$3\n==\n"`: its recipient and the first word
/// of each of its lines, `[muster #N]`.
fn pushes_in(log: &Path) -> Vec<(String, Vec<String>)> {
    let pushed = std::fs::read_to_string(log).unwrap_or_default();
    pushed
        .split("==\n")
        .filter(|push| !push.is_empty())
        .map(|push| {
            let mut lines = push.lines();
            let who = lines.next().unwrap().to_owned();
            let notices = lines
                .map(|line| line.split_once(']').map_or(line, |(n, _)| n).to_owned())
                .map(|n| format!("{n}]"))
                .collect();
            (who, notices)
        })
        .collect()
}

/// A `rex` stand-in that logs every push to the file it returns, as [`pushes_in`] reads it,
/// and whose first push to `hangs` then hangs for 10 minutes. Pushes run at once here, and the
/// Mac's `sh` writes a `printf`'s pieces one by one, so each push's record is put together
/// first and appended in one write.
fn rex_logging_pushes(fx: &Fx, hangs: &str) -> PathBuf {
    let log = fx.dir.path().join("calls");
    let marker = fx.dir.path().join("hung");
    let program = fx.dir.path().join("rex-agent");
    muster_testkit::script::write_executable(
        &program,
        &format!(
            "#!/bin/sh\nrecord=$(mktemp)\nprintf '%s\\n%s\\n==\\n' \"$2\" \"$3\" > \"$record\"\n\
             cat \"$record\" >> '{}'\nrm -f \"$record\"\n\
             if [ \"$2\" = {hangs} ] && mkdir '{}' 2>/dev/null; then exec sleep 600; fi\n",
            log.display(),
            marker.display()
        ),
    );
    fx.state.notices().set_rex_program(program.into_os_string());
    log
}

/// One recipient's push that hangs holds back no other recipient's (#219): the other's
/// batches go out each window while it hangs. The hanging recipient's next batch waits for
/// its push to end and follows it, in order; the cursor passes the hanging batch only once
/// its push has ended.
#[tokio::test]
async fn a_hanging_push_holds_back_no_other_recipients_pushes() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let hang = Duration::from_secs(20);
    fx.state.notices().set_push_timeout(hang);
    let log = rex_logging_pushes(&fx, "mac:slow");
    let slow = fx.task().await;
    let _ = fx.claim("mac:slow", &slow).await;
    fx.push_to_rex("mac:slow").await;
    let fast = fx.task().await;
    let _ = fx.claim("mac:fast", &fast).await;
    fx.push_to_rex("mac:fast").await;
    clock.start(&mut fx).await;
    fx.all_passed().await;
    let before = read_cursor(&fx.cursor_path()).unwrap();
    let to = |who: &str| -> Vec<Vec<String>> {
        pushes_in(&log)
            .into_iter()
            .filter(|(w, _)| w == who)
            .map(|(_, n)| n)
            .collect()
    };
    // A batch a round: mac:slow's first push hangs, and mac:fast's go on behind it. The clock
    // never reaches the hang's timeout here.
    let notes = 4;
    for round in 1..=notes {
        fx.note("mac:orch", &slow).await;
        fx.note("mac:orch", &fast).await;
        clock.poll(&fx).await;
        fx.told("mac:slow", round).await;
        fx.told("mac:fast", round).await;
        clock.window_over(&fx).await;
        until("mac:fast's push while mac:slow's hangs", async || {
            to("mac:fast").concat().len() == round && !to("mac:slow").is_empty()
        })
        .await;
        // Logged, a push still has to end before the recipient's next batch can go.
        until("mac:fast's push to end", async || {
            fx.all_owed()
                .await
                .iter()
                .all(|(who, ..)| who == "mac:slow")
        })
        .await;
    }
    assert_eq!(to("mac:fast").len(), notes, "a push a batch");
    assert_eq!(to("mac:slow").len(), 1, "one push to mac:slow at a time");
    assert_eq!(
        read_cursor(&fx.cursor_path()).unwrap(),
        before,
        "the cursor waits for the hanging batch"
    );

    // The hang ends at its timeout; mac:slow's next batch follows, and the cursor passes all.
    clock.advance(hang).await;
    fx.all_passed().await;
    let pushes = pushes_in(&log);
    let slow_pushes: Vec<Vec<String>> = pushes
        .iter()
        .filter(|(w, _)| w == "mac:slow")
        .map(|(_, n)| n.clone())
        .collect();
    assert_eq!(slow_pushes.len(), 2, "{pushes:?}");
    let in_order: Vec<String> = fx
        .inbox("mac:slow")
        .await
        .iter()
        .map(|n| format!("[muster #{}]", n.number))
        .collect();
    assert_eq!(in_order.len(), notes);
    assert_eq!(
        slow_pushes.concat(),
        in_order,
        "mac:slow's notices in order"
    );
}

/// A stop while one recipient's push hangs, with its next notices held behind it, leaves
/// owed only that recipient's notices: the next start pushes them again, once, in order,
/// and repeats nothing to the recipient whose pushes had ended (#219).
#[tokio::test]
async fn a_stop_while_a_push_hangs_repeats_only_that_recipients_owed_pushes() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    fx.state.notices().set_push_timeout(Duration::from_secs(30));
    let log = rex_logging_pushes(&fx, "mac:slow");
    let slow = fx.task().await;
    let _ = fx.claim("mac:slow", &slow).await;
    fx.push_to_rex("mac:slow").await;
    let fast = fx.task().await;
    let _ = fx.claim("mac:fast", &fast).await;
    fx.push_to_rex("mac:fast").await;
    fx.start();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let notes = 8;
    for _ in 0..notes {
        fx.note("mac:orch", &slow).await;
        fx.note("mac:orch", &fast).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    tokio::time::sleep(Duration::from_millis(2_000)).await;
    let to = |pushes: &[(String, Vec<String>)], who: &str| -> Vec<Vec<String>> {
        pushes
            .iter()
            .filter(|(w, _)| w == who)
            .map(|(_, n)| n.clone())
            .collect()
    };
    let first = pushes_in(&log);
    assert_eq!(to(&first, "mac:fast").concat().len(), notes, "{first:?}");
    assert_eq!(to(&first, "mac:slow").len(), 1, "{first:?}");
    assert!(
        to(&first, "mac:slow")[0].len() < notes,
        "some of mac:slow's notices are held behind its push: {first:?}"
    );
    fx.stop().await;
    let slow_inbox: Vec<u64> = fx
        .inbox("mac:slow")
        .await
        .iter()
        .map(|n| n.number.get())
        .collect();
    assert_eq!(slow_inbox.len(), notes);
    let mut owed = fx.owed().await;
    owed.sort();
    let want: Vec<(String, u64, u32)> = slow_inbox
        .iter()
        .map(|n| ("mac:slow".to_owned(), *n, 0))
        .collect();
    assert_eq!(owed, want, "only mac:slow's notices are owed");

    // Started again, on a clock past the notices' (the retry takes those made before it).
    fx.clock.advance(SignedDuration::from_secs(1)).unwrap();
    fx.start();
    assert_eq!(fx.wait_owed(&[]).await, []);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let all = pushes_in(&log);
    let again = &all[first.len()..];
    let in_order: Vec<String> = slow_inbox
        .iter()
        .map(|n| format!("[muster #{n}]"))
        .collect();
    assert_eq!(to(again, "mac:fast"), Vec::<Vec<String>>::new(), "{all:?}");
    assert_eq!(to(again, "mac:slow"), [in_order], "{all:?}");
    assert_eq!(fx.inbox("mac:fast").await.len(), notes);
    assert_eq!(fx.inbox("mac:slow").await.len(), notes);
}

/// The cursor passes a batch only once every push of it and of the batches before it has
/// ended, whatever order they end in; a push that carries held notices of several batches
/// counts toward each.
#[test]
fn the_cursor_passes_only_batches_whose_pushes_and_all_before_have_ended() {
    let stamp = |n: u64| Some(Versionstamp::from_raw(n));
    let mut pushes = super::Pushes::default();
    let first = pushes.started(stamp(10), 2);
    let second = pushes.started(stamp(20), 2);
    let third = pushes.started(stamp(30), 1);
    // The second batch's pushes end first: the first batch still holds the cursor.
    pushes.ended(&[second]);
    pushes.ended(&[second]);
    assert_eq!(pushes.passed(), None);
    pushes.ended(&[first]);
    assert_eq!(pushes.passed(), None);
    assert!(!pushes.is_idle());
    // One push carried the first batch's last recipient and its held third batch.
    pushes.ended(&[first, third]);
    assert_eq!(pushes.passed(), stamp(30));
    assert!(pushes.is_idle());
    assert_eq!(pushes.passed(), None);
}

/// A push that panics still names its run, so it frees its recipient and counts toward its
/// batches; otherwise the cursor would stop for good.
#[tokio::test]
async fn a_push_that_panics_still_ends_its_run() {
    let mut running = tokio::task::JoinSet::new();
    let run = running.spawn(async { panic!("a push that panics") }).id();
    let done = running.join_next_with_id().await.unwrap();
    assert!(done.is_err());
    assert_eq!(super::ended(done), run);
}

// ---- A backlog ----------------------------------------------------------------------

impl Fx {
    /// Every notice in `who`'s inbox, a page at a time.
    async fn whole_inbox(&self, who: &str) -> Vec<Notice> {
        let mut all: Vec<Notice> = Vec::new();
        loop {
            let after = all.last().map_or(NoticeNumber::NONE, |n| n.number);
            let page = self
                .mem
                .inbox(&InboxQuery {
                    agent: agent(who),
                    after: Some(after),
                    limit: NonZeroU32::new(100).unwrap(),
                })
                .await
                .unwrap()
                .notices;
            if page.is_empty() {
                return all;
            }
            all.extend(page);
        }
    }
}

/// A backlog of several pages is handled a page at a time (#236): the first page's notices
/// are written before the second page is read, the next page follows at once rather than at
/// the next poll (no poll comes while the clock is stopped), every notice is written once, and
/// the cursor passes the last commit.
#[tokio::test]
async fn a_backlog_is_handled_a_page_at_a_time() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    let page = usize::try_from(super::PAGE.get()).unwrap();
    let notes = page * 5 + 20;
    for _ in 0..notes {
        fx.note("mac:orch", &task).await;
    }
    let clock = StoppedClock::new();
    // The first poll reads the first page; the clock never moves, so the rest can't wait for
    // another.
    clock.start(&mut fx).await;
    fx.told("mac:w1", notes).await;
    // The task's history was read once for each page of its notes, not for each note.
    let shows = fx.store.shows.load(std::sync::atomic::Ordering::SeqCst);
    assert!((1..=8).contains(&shows), "{shows}");
    let calls = fx
        .store
        .feed_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let first_write = calls.iter().position(|c| *c == FeedCall::Write).unwrap();
    assert_eq!(
        calls[..first_write],
        [FeedCall::Read(page)],
        "the first page was delivered before the next was read: {calls:?}"
    );
    let full_reads = calls.iter().filter(|c| **c == FeedCall::Read(page)).count();
    assert!(full_reads >= 5, "{calls:?}");

    clock.window_over(&fx).await;
    fx.all_passed().await;
    assert_eq!(fx.whole_inbox("mac:w1").await.len(), notes, "nothing twice");
}

/// Tokio's clock, stopped until the test moves it: the notifier's polls, a push's timeout and
/// the retry's sweeps come when the test says, however slow the machine is. Everything else runs
/// as ever, the `rex` stand-ins and the batch window ([`Timestamp::now`]) included, so a test
/// waits for those by what they did ([`until`]).
///
/// A paused clock moves on by itself whenever the runtime is idle, except while a blocking task
/// runs ([`tokio::time::pause`], "Preventing auto-advance"): this holds one until it is dropped.
struct StoppedClock {
    _held: std::sync::mpsc::Sender<()>,
}

impl StoppedClock {
    fn new() -> Self {
        tokio::time::pause();
        let (held, dropped) = std::sync::mpsc::channel::<()>();
        drop(tokio::task::spawn_blocking(move || dropped.recv()));
        Self { _held: held }
    }

    /// Moves the clock `by`, and by the millisecond more that tokio rounds a timer's end up to.
    async fn advance(&self, by: Duration) {
        tokio::time::advance(by + Duration::from_millis(1)).await;
    }

    /// Starts the notifier, and waits until its first poll has read the feed. The clock moves
    /// only until then.
    async fn start(&self, fx: &mut Fx) {
        let before = fx.store.feed_reads();
        fx.start();
        until("the first poll", async || {
            self.advance(Duration::ZERO).await;
            fx.store.feed_reads() > before
        })
        .await;
    }

    /// Lets the notifier poll once, and waits until it has read the feed.
    async fn poll(&self, fx: &Fx) {
        let before = fx.store.feed_reads();
        self.advance(super::POLL).await;
        until("a poll", async || fx.store.feed_reads() > before).await;
    }

    /// Waits until every notice written before the call has left its batch window, for a push or
    /// to wait behind one. The window is over once its real time has passed, and the notifier
    /// looks after each poll: the second poll's read comes after the look that followed the
    /// first's.
    async fn window_over(&self, fx: &Fx) {
        let window = Duration::try_from(fx.state.config().notifier_batch).unwrap();
        real_time(window + Duration::from_millis(1)).await;
        self.poll(fx).await;
        self.poll(fx).await;
    }

    /// As [`StoppedClock::window_over`], with no poll in between: only the loop's own timer
    /// for the window ends it. The clock moves a window at a time, more than once in case the
    /// window opened a moment after its notice could be read, and always short of the next poll.
    async fn window_over_before_the_poll(&self, fx: &Fx) {
        let window = Duration::try_from(fx.state.config().notifier_batch).unwrap();
        assert!((window + Duration::from_millis(1)) * 4 < super::POLL);
        for _ in 0..4 {
            real_time(window + Duration::from_millis(1)).await;
            self.advance(window).await;
        }
    }
}

/// Lets `wait` of real time pass, whether or not tokio's clock is stopped.
async fn real_time(wait: Duration) {
    tokio::task::spawn_blocking(move || std::thread::sleep(wait))
        .await
        .unwrap();
}

/// Waits in real time until `done`, and returns whether it came. The minute it gives up after
/// is no part of what a test checks: it is for a `done` that never comes.
async fn comes(mut done: impl AsyncFnMut() -> bool) -> bool {
    let started = std::time::Instant::now();
    while !done().await {
        if started.elapsed() >= Duration::from_secs(60) {
            return false;
        }
        real_time(Duration::from_millis(10)).await;
    }
    true
}

/// Waits until `done` [`comes`], and fails if it doesn't.
async fn until(what: &str, done: impl AsyncFnMut() -> bool) {
    assert!(comes(done).await, "still waiting for {what}");
}

impl Fx {
    /// Waits until `who`'s inbox holds `n` notices.
    async fn told(&self, who: &str, n: usize) {
        until("the notices", async || {
            self.whole_inbox(who).await.len() >= n
        })
        .await;
    }

    /// Waits until the cursor has passed every commit made: every push of theirs has ended.
    async fn all_passed(&self) {
        let passed = self.newest_stamp().await.and_then(Versionstamp::next);
        until("the cursor to pass every commit", async || {
            read_cursor(&self.cursor_path()).unwrap() == passed
        })
        .await;
    }
}

/// A push that hangs through a backlog of many pages never slows the catch-up (#219, #236):
/// the pages follow one another at once while it hangs, rather than a page a poll, and the
/// inbox fills. The hanging recipient's notices wait in memory only up to [`super::HOLD`]:
/// no push carries more, and every notice its pushes didn't deliver is still owed, once.
#[tokio::test]
async fn a_hanging_push_never_slows_the_catch_up_and_no_push_passes_the_cap() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let hang = Duration::from_secs(20);
    fx.state.notices().set_push_timeout(hang);
    // The first two pushes hang until their timeout: all there are here.
    let log = rex_hanging_on(&fx, "mac:w1", &[1, 2]);
    fx.push_to_rex("mac:w1").await;
    // Notes, spread over tasks so that no task's history grows long.
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let task = fx.task().await;
        let _ = fx.claim("mac:w1", &task).await;
        tasks.push(task);
    }
    fx.note("mac:orch", &tasks[0]).await;
    clock.start(&mut fx).await;
    fx.told("mac:w1", 1).await;
    clock.window_over(&fx).await;
    pushes_made(&log, 1).await;

    // Two backlogs while it hangs, each its own batch. One poll finds each; then the clock
    // stands still, so a page that waited for the next poll, or for the push to end, would
    // never be read.
    let page = usize::try_from(super::PAGE.get()).unwrap();
    let mut notes = 1;
    for _ in 0..2 {
        for i in 0..page * 12 {
            fx.note("mac:orch", &tasks[i % tasks.len()]).await;
        }
        notes += page * 12;
        clock.poll(&fx).await;
        fx.told("mac:w1", notes).await;
        clock.window_over(&fx).await;
    }
    let told = fx.whole_inbox("mac:w1").await;
    assert_eq!(told.len(), notes, "every note told");
    let numbers: BTreeSet<NoticeNumber> = told.iter().map(|n| n.number).collect();
    assert_eq!(numbers.len(), notes, "each once");
    assert_eq!(pushes_in(&log).len(), 1, "the first push still hangs");

    // It times out, and so does the one after it: each push carried at most the cap, none
    // twice, and every notice not delivered is still owed.
    clock.advance(hang).await;
    pushes_made(&log, 2).await;
    clock.advance(hang).await;
    fx.all_passed().await;
    let pushes = pushes_in(&log);
    assert_eq!(
        pushes.iter().map(|(_, n)| n.len()).collect::<Vec<_>>(),
        [1, super::HOLD]
    );
    let lines: Vec<String> = pushes.into_iter().flat_map(|(_, n)| n).collect();
    let once: BTreeSet<&String> = lines.iter().collect();
    assert_eq!(once.len(), lines.len(), "no notice pushed twice");
    let owed = fx.all_owed().await;
    let owed_numbers: BTreeSet<u64> = owed.iter().map(|(_, n, _)| *n).collect();
    let all: BTreeSet<u64> = numbers.iter().map(|n| n.get()).collect();
    assert_eq!(
        owed_numbers, all,
        "every notice still owed: none delivered, none lost"
    );
    for (_, number, tries) in owed {
        let tried = once.contains(&format!("[muster #{number}]"));
        assert_eq!(tries, u32::from(tried), "#{number}");
    }
}

/// One window's batch of more than the cap, to a recipient with no push running, goes out as
/// pushes of at most [`super::HOLD`]: the rest is left owed and read back. The first poll
/// catches up on every note, a change set each, and the window can't end before the next poll,
/// which comes only when the clock moves.
#[tokio::test]
async fn a_windows_batch_past_the_cap_is_pushed_a_page_at_a_time() {
    let hold = super::HOLD;
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    // No push here hangs: none has the number 0.
    let log = rex_hanging_on(&fx, "mac:w1", &[0]);
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    fx.push_to_rex("mac:w1").await;
    let notes = hold * 2 + 50;
    for _ in 0..notes {
        fx.note("mac:orch", &task).await;
    }
    clock.start(&mut fx).await;
    fx.told("mac:w1", notes).await;
    clock.window_over(&fx).await;
    fx.all_passed().await;
    let sizes: Vec<usize> = pushes_in(&log).iter().map(|(_, n)| n.len()).collect();
    assert!(sizes.iter().all(|n| *n <= hold), "{sizes:?}");
    assert_eq!(sizes.iter().sum::<usize>(), notes, "each once: {sizes:?}");
}

/// A recipient's notices that come while its push hangs: the first [`super::HOLD`] wait in
/// memory, and `extra` more are left owed in the store. Once the hang ends, those in memory
/// go out as one push and the rest are read back a page of `HOLD` at a time, all in inbox
/// order, none twice; nothing is owed after but the push that hung, and the cursor passes
/// all. Another recipient's pushes go out meanwhile.
async fn notices_past_the_cap_while_a_push_hangs(extra: usize) {
    let hold = super::HOLD;
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let hang = Duration::from_secs(20);
    fx.state.notices().set_push_timeout(hang);
    let log = rex_logging_pushes(&fx, "mac:slow");
    let slow = fx.task().await;
    let _ = fx.claim("mac:slow", &slow).await;
    fx.push_to_rex("mac:slow").await;
    let fast = fx.task().await;
    let _ = fx.claim("mac:fast", &fast).await;
    fx.push_to_rex("mac:fast").await;
    let to = |who: &str| -> Vec<Vec<String>> {
        pushes_in(&log)
            .into_iter()
            .filter(|(w, _)| w == who)
            .map(|(_, n)| n)
            .collect()
    };
    // mac:slow's first push, of one notice, hangs.
    fx.note("mac:orch", &slow).await;
    clock.start(&mut fx).await;
    fx.told("mac:slow", 1).await;
    clock.window_over(&fx).await;
    pushes_made(&log, 1).await;
    for _ in 0..hold + extra {
        fx.note("mac:orch", &slow).await;
    }
    fx.note("mac:orch", &fast).await;
    clock.poll(&fx).await;
    fx.told("mac:slow", 1 + hold + extra).await;
    fx.told("mac:fast", 1).await;
    clock.window_over(&fx).await;
    pushes_made(&log, 2).await;
    assert_eq!(
        to("mac:fast").concat().len(),
        1,
        "mac:fast pushed meanwhile"
    );
    assert_eq!(to("mac:slow").len(), 1, "mac:slow's push still hangs");
    // Logged, a push still has to end; one that hadn't when the clock moves would time out.
    until("mac:fast's push to end", async || {
        fx.all_owed()
            .await
            .iter()
            .all(|(who, ..)| who == "mac:slow")
    })
    .await;

    clock.advance(hang).await;
    fx.all_passed().await;
    let inbox: Vec<Notice> = fx.whole_inbox("mac:slow").await;
    assert_eq!(inbox.len(), 1 + hold + extra);
    let in_order: Vec<String> = inbox
        .iter()
        .map(|n| format!("[muster #{}]", n.number))
        .collect();
    let slow_pushes = to("mac:slow");
    let mut sizes = vec![1, hold];
    let mut left = extra;
    while left > 0 {
        sizes.push(left.min(hold));
        left -= left.min(hold);
    }
    assert_eq!(
        slow_pushes.iter().map(Vec::len).collect::<Vec<_>>(),
        sizes,
        "the push that hung, those in memory, then pages read back"
    );
    assert_eq!(slow_pushes.concat(), in_order, "in order, none twice");
    assert_eq!(
        fx.all_owed().await,
        [("mac:slow".to_owned(), inbox[0].number.get(), 1)],
        "only the push that timed out is owed"
    );
}

/// Exactly the cap waits in memory and goes out as one push; nothing is read back.
#[tokio::test]
async fn the_cap_of_notices_behind_a_hanging_push_waits_in_memory() {
    notices_past_the_cap_while_a_push_hangs(0).await;
}

/// One notice past the cap is left owed and read back after the hang.
#[tokio::test]
async fn one_notice_past_the_cap_is_read_back_after_the_hang() {
    notices_past_the_cap_while_a_push_hangs(1).await;
}

/// A long hang's notices are read back a page at a time, in order.
#[tokio::test]
async fn a_long_hangs_notices_are_read_back_a_page_at_a_time() {
    notices_past_the_cap_while_a_push_hangs(super::HOLD * 2 + 50).await;
}

/// A `rex` stand-in that logs every push as [`rex_logging_pushes`] does, and whose pushes to
/// `who` numbered in `hang` (counted from 1) hang for 10 minutes. It counts a push before it logs
/// it, so a stop that kills one already logged never leaves the next to take its number.
fn rex_hanging_on(fx: &Fx, who: &str, hang: &[usize]) -> PathBuf {
    let log = fx.dir.path().join("calls");
    let count = fx.dir.path().join("count");
    let program = fx.dir.path().join("rex-agent");
    let hang: Vec<String> = hang.iter().map(ToString::to_string).collect();
    muster_testkit::script::write_executable(
        &program,
        &format!(
            "#!/bin/sh\nn=0\nif [ \"$2\" = {who} ]; then\n\
             n=$(( $(cat '{count}' 2>/dev/null || echo 0) + 1 ))\necho $n > '{count}'\nfi\n\
             record=$(mktemp)\nprintf '%s\\n%s\\n==\\n' \"$2\" \"$3\" > \"$record\"\n\
             cat \"$record\" >> '{log}'\nrm -f \"$record\"\n\
             case $n in {cases}) exec sleep 600;; esac\n",
            log = log.display(),
            count = count.display(),
            cases = hang.join("|"),
        ),
    );
    fx.state.notices().set_rex_program(program.into_os_string());
    log
}

/// A push that doesn't go while notices are read back ends the read-back: the cursor waits
/// for it as for any push of the batch, the notices not pushed stay owed, those never tried
/// with no try counted, and the recipient's next batch still goes. None is tried again before
/// `push.retry_every`; the next start pushes every one of them once, in order, and none
/// that went before.
#[tokio::test]
async fn a_push_that_fails_while_reading_back_leaves_the_rest_for_the_retry() {
    let hold = super::HOLD;
    let extra = 250;
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let hang = Duration::from_secs(20);
    fx.state.notices().set_push_timeout(hang);
    // The first push hangs, and so does the first page read back.
    let log = rex_hanging_on(&fx, "mac:slow", &[1, 3]);
    let slow = fx.task().await;
    let _ = fx.claim("mac:slow", &slow).await;
    fx.push_to_rex("mac:slow").await;
    let sizes = || -> Vec<usize> { pushes_in(&log).iter().map(|(_, n)| n.len()).collect() };
    fx.note("mac:orch", &slow).await;
    clock.start(&mut fx).await;
    fx.told("mac:slow", 1).await;
    clock.window_over(&fx).await;
    pushes_made(&log, 1).await;
    for _ in 0..hold + extra {
        fx.note("mac:orch", &slow).await;
    }
    clock.poll(&fx).await;
    fx.told("mac:slow", 1 + hold + extra).await;
    // Every one of them waits behind the first push before it ends. One still in its window
    // then would be the recipient's next batch, which goes whatever became of the read-back.
    clock.window_over(&fx).await;
    let all_written = fx.newest_stamp().await.and_then(Versionstamp::next);

    // The first page read back hangs: the cursor hasn't passed the batch it belongs to.
    clock.advance(hang).await;
    pushes_made(&log, 3).await;
    assert_eq!(sizes(), [1, hold, hold], "the first page read back hangs");
    assert_ne!(
        read_cursor(&fx.cursor_path()).unwrap(),
        all_written,
        "the cursor waits for the read-back"
    );

    // It times out: the cursor passes the batch, so the read-back is over, and the rest of it
    // stays owed, untried, and none of it is pushed before the retry's wait.
    clock.advance(hang).await;
    fx.all_passed().await;
    clock.window_over(&fx).await;
    let inbox: Vec<u64> = fx
        .whole_inbox("mac:slow")
        .await
        .iter()
        .map(|n| n.number.get())
        .collect();
    assert_eq!(sizes(), [1, hold, hold], "nothing past the failed page");
    // The pushes that hung count a try each; the rest were never tried.
    let want: Vec<(String, u64, u32)> = inbox
        .iter()
        .enumerate()
        .filter(|(i, _)| *i == 0 || *i > hold)
        .map(|(i, n)| ("mac:slow".to_owned(), *n, u32::from(i <= 2 * hold)))
        .collect();
    assert_eq!(fx.all_owed().await, want);

    // The recipient's next batch still goes, and is settled before the stop (or the next
    // start would rightly push it again).
    fx.note("mac:orch", &slow).await;
    clock.poll(&fx).await;
    fx.told("mac:slow", inbox.len() + 1).await;
    clock.window_over(&fx).await;
    pushes_made(&log, 4).await;
    assert_eq!(sizes(), [1, hold, hold, 1]);
    assert_eq!(fx.wait_all_owed(&want).await, want);
    let before = pushes_in(&log).len();

    // Started again, on a clock past the notices': every notice still owed is pushed once,
    // in order, and none that went before.
    fx.stop().await;
    fx.clock.advance(SignedDuration::from_secs(1)).unwrap();
    clock.start(&mut fx).await;
    assert_eq!(fx.wait_all_owed(&[]).await, []);
    clock.window_over(&fx).await;
    let again: Vec<String> = pushes_in(&log)[before..]
        .iter()
        .flat_map(|(_, n)| n.clone())
        .collect();
    let owed_then: Vec<String> = want
        .iter()
        .map(|(_, n, _)| format!("[muster #{n}]"))
        .collect();
    assert_eq!(again, owed_then, "each owed notice once, in order");
}

/// Waits until `log` holds `n` pushes.
async fn pushes_made(log: &Path, n: usize) {
    until("the pushes", async || pushes_in(log).len() >= n).await;
}

impl Fx {
    /// The newest change set's stamp.
    async fn newest_stamp(&self) -> Option<Versionstamp> {
        let mut newest = None;
        let mut since = Versionstamp::ZERO;
        loop {
            let sets = self
                .mem
                .changes_since(since, NonZeroU32::new(1000).unwrap())
                .await
                .unwrap();
            let Some(last) = sets.last() else {
                return newest;
            };
            newest = Some(last.versionstamp);
            since = last.versionstamp.next().unwrap();
        }
    }

    /// Waits until every owed push is `want`; what is owed then.
    async fn wait_all_owed(&self, want: &[(String, u64, u32)]) -> Vec<(String, u64, u32)> {
        comes(async || self.all_owed().await == want).await;
        self.all_owed().await
    }
}

/// A notice for a test of the queue.
fn queued(number: u64) -> crate::push::Outgoing {
    crate::push::Outgoing {
        notice: Notice {
            agent: agent("mac:w1"),
            number: NoticeNumber::new(number),
            kind: NoticeKind::NoteAdded,
            task: None,
            event: None,
            source: format!("s{number}"),
            created_at: t0(),
            detail: None,
            health: None,
        },
        urgent: false,
    }
}

fn queue_of(numbers: core::ops::RangeInclusive<u64>) -> super::Queue {
    let mut queue = super::Queue::default();
    queue.append(super::Queue {
        items: numbers.map(queued).collect(),
        spilled: None,
    });
    queue
}

fn numbers_in(queue: &super::Queue) -> Vec<u64> {
    queue.items.iter().map(|i| i.notice.number.get()).collect()
}

/// Notices `first` to `last` left owed, as a queue records them.
fn spill(first: u64, last: u64) -> Option<super::Spill> {
    let mut spill = None;
    super::Spill::join(
        &mut spill,
        super::Spill {
            first: NoticeNumber::new(first),
            last: NoticeNumber::new(last),
        },
    );
    spill
}

/// A queue keeps the first [`super::HOLD`] in memory and leaves the rest owed, from the first
/// past the cap; once it has left one there it leaves every later one, so the order holds.
#[test]
fn a_queue_keeps_the_cap_in_memory_and_leaves_the_rest_owed() {
    let hold = u64::try_from(super::HOLD).unwrap();
    let at_cap = queue_of(1..=hold);
    assert_eq!(numbers_in(&at_cap), (1..=hold).collect::<Vec<_>>());
    assert_eq!(at_cap.spilled, None);

    let past = queue_of(1..=hold + 1);
    assert_eq!(numbers_in(&past), (1..=hold).collect::<Vec<_>>());
    assert_eq!(past.spilled, spill(hold + 1, hold + 1));

    // Held notices short of the cap, then a batch that fills it and runs past.
    let mut waiting = queue_of(1..=hold - 2);
    waiting.append(queue_of(hold - 1..=hold + 3));
    assert_eq!(numbers_in(&waiting), (1..=hold).collect::<Vec<_>>());
    assert_eq!(waiting.spilled, spill(hold + 1, hold + 3));

    // Once one is left owed, a later batch's are too, and its own overflow extends the range.
    let mut later = queue_of(hold + 4..=hold + 5);
    later.spilled = spill(hold + 6, hold + 9);
    waiting.append(later);
    assert_eq!(numbers_in(&waiting).len(), super::HOLD);
    assert_eq!(waiting.spilled, spill(hold + 1, hold + 9));

    // The same even with room in memory, which the notifier never leaves beside notices left
    // owed today: a later notice kept in memory would be pushed before those read back.
    let mut gapped = queue_of(1..=2);
    gapped.spilled = spill(3, 4);
    gapped.append(queue_of(5..=6));
    assert_eq!(numbers_in(&gapped), [1, 2]);
    assert_eq!(gapped.spilled, spill(3, 6));
}

/// A commit that becomes visible only after a full page has passed it, at the head of a
/// burst the notifier can't keep up with, so that every page it reads is full, is still
/// told (ADR 0004's overlap): the catch-up goes back to the overlap once it has delivered
/// `CATCH_UP_SPAN` past the newest stamp read when it last went back, and finds it there.
#[tokio::test]
async fn a_commit_visible_late_at_the_head_of_a_burst_is_still_told() {
    late_commit_in_a_burst(|_| None).await;
}

/// The same with the notifier's clock a minute ahead of the store's through the burst,
/// then a minute behind it while the backlog drains: the catch-up's rule reads stamps
/// only, so the clock changes nothing. (A rule that went back to the overlap only within
/// the overlap of the clock never did with the clock ahead, and lost the late commit.)
#[tokio::test]
async fn a_late_commit_is_told_whichever_way_the_notifiers_clock_steps() {
    late_commit_in_a_burst(|block| match block {
        0 => Some(SignedDuration::from_mins(1)),
        71 => Some(SignedDuration::from_mins(-1)),
        _ => None,
    })
    .await;
}

/// A burst of 3,500 notes in 7 s, the 30th visible only once a full page has passed it,
/// with the notifier's clock set off the store's by `skew(block)` where it gives one:
/// block 0 is before the burst, 71 once 3,000 notes are told, when the newest stamp is
/// past the late commit by more than the overlap.
async fn late_commit_in_a_burst(skew: impl Fn(u32) -> Option<SignedDuration>) {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    // A page with new change sets takes 300 ms to handle: about 330 change sets a second,
    // slower than the burst, so every page the notifier reads in it is full.
    *fx.store
        .subscriptions_delay
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Duration::from_millis(300);
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let task = fx.task().await;
        let _ = fx.claim("mac:w1", &task).await;
        tasks.push(task);
    }
    fx.start();
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    // The burst: 50 notes each 100 ms for 7 s, on a clock that keeps pace with real time.
    // The 30th note's commit becomes visible only once a full page has passed it.
    if let Some(skew) = skew(0) {
        *fx.skew.lock().unwrap_or_else(PoisonError::into_inner) = skew;
    }
    let real = tokio::time::Instant::now();
    let clock = fx.clock.now();
    let mut notes = 0;
    for block in 1..=70_u32 {
        for _ in 0..50 {
            fx.note("mac:orch", &tasks[notes % tasks.len()]).await;
            notes += 1;
            if notes == 30 {
                let since = Versionstamp::at(clock).unwrap();
                let sets = fx
                    .mem
                    .changes_since(since, NonZeroU32::new(1000).unwrap())
                    .await
                    .unwrap();
                *fx.store
                    .hidden
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) =
                    Some(sets.last().unwrap().versionstamp);
            }
        }
        if let Some(skew) = skew(block) {
            *fx.skew.lock().unwrap_or_else(PoisonError::into_inner) = skew;
        }
        let elapsed = Duration::from_millis(100) * block;
        let due = clock + SignedDuration::try_from(elapsed).unwrap();
        if fx.clock.now() < due {
            fx.clock.set(due);
        }
        tokio::time::sleep_until(real + elapsed).await;
    }
    let mut told = Vec::new();
    let mut stepped = false;
    comes(async || {
        told = fx.whole_inbox("mac:w1").await;
        if !stepped && told.len() >= 3_000 {
            stepped = true;
            if let Some(skew) = skew(71) {
                *fx.skew.lock().unwrap_or_else(PoisonError::into_inner) = skew;
            }
        }
        told.len() >= notes
    })
    .await;
    assert!(
        fx.store
            .passed_hidden
            .load(std::sync::atomic::Ordering::SeqCst),
        "a full page passed the commit before it was visible"
    );
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let told = fx.whole_inbox("mac:w1").await.len().max(told.len());
    assert_eq!(
        told, notes,
        "every note told, the late one too, and none twice"
    );
}

/// A backlog whose commits lie further apart than `CATCH_UP_SPAN` still moves on: each
/// going back to the overlap raises the bound past the newest stamp read, so the next
/// commit is delivered rather than read again and again.
#[tokio::test]
async fn a_backlog_with_gaps_wider_than_the_span_moves_on() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    let page = usize::try_from(super::PAGE.get()).unwrap();
    let notes = page * 3;
    for _ in 0..notes {
        fx.clock.advance(SignedDuration::from_secs(2)).unwrap();
        fx.note("mac:orch", &task).await;
    }
    fx.start();
    comes(async || fx.whole_inbox("mac:w1").await.len() >= notes).await;
    let told = fx.whole_inbox("mac:w1").await;
    assert_eq!(told.len(), notes, "every note told");
}

/// At a start with no cursor, nothing has been read yet, so the first catch-up goes back to
/// the overlap at `CATCH_UP_SPAN` past the starting point, not past a stamp no read has
/// returned. A backlog that builds up while the ready scan runs, its 30th commit visible
/// only once a full page has passed it, is all told, the late commit too. (Counting the
/// start as if the overlap after the starting point had been read let the catch-up deliver
/// six seconds of full pages before it went back, and the overlap it then read began past
/// the late commit.)
#[tokio::test]
async fn a_late_commit_in_the_backlog_after_a_start_with_no_cursor_is_still_told() {
    let mut fx = Fx::new().await;
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let task = fx.task().await;
        let _ = fx.claim("mac:w1", &task).await;
        tasks.push(task);
    }
    // The setup's commits lie well before the starting point.
    fx.clock.advance(SignedDuration::from_mins(1)).unwrap();
    let from = Versionstamp::at(fx.clock.now()).unwrap();
    // The ready scan reads the subscriptions, and takes two seconds doing it.
    *fx.store
        .subscriptions_delay
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Duration::from_secs(2);
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // While it runs: 700 notes 10 ms apart, seven seconds of full pages.
    let notes = 700;
    for i in 0..notes {
        fx.clock.advance(SignedDuration::from_millis(10)).unwrap();
        fx.note("mac:orch", &tasks[i % tasks.len()]).await;
    }
    let sets = fx
        .mem
        .changes_since(from, NonZeroU32::new(1000).unwrap())
        .await
        .unwrap();
    assert_eq!(
        sets.len(),
        notes,
        "the backlog lies after the starting point"
    );
    *fx.store
        .hidden
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(sets[29].versionstamp);
    *fx.store
        .subscriptions_delay
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Duration::ZERO;
    comes(async || fx.whole_inbox("mac:w1").await.len() >= notes).await;
    let told = fx.whole_inbox("mac:w1").await;
    assert!(
        fx.store
            .passed_hidden
            .load(std::sync::atomic::Ordering::SeqCst),
        "a full page passed the commit before it was visible"
    );
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let told = fx.whole_inbox("mac:w1").await.len().max(told.len());
    assert_eq!(
        told, notes,
        "every note told, the late one too, and none twice"
    );
}

/// At a start with no cursor, a reading of the overlap never goes back before the starting
/// point: the commits just before it, which the ready scan stands in for, aren't told when
/// a commit after it brings them within the overlap. (A reading from `OVERLAP` before the
/// newest stamp delivered told the three notes before the start at the first poll after
/// the one after it.)
#[tokio::test]
async fn a_start_with_no_cursor_tells_nothing_from_before_its_starting_point() {
    let mut fx = Fx::new().await;
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    for _ in 0..3 {
        fx.note("mac:orch", &task).await;
    }
    fx.clock.advance(SignedDuration::from_millis(100)).unwrap();
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    fx.note("mac:orch", &task).await;
    let _ = fx.settle("mac:w1", 1).await;
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(
        fx.inbox("mac:w1").await.len(),
        1,
        "only the note after the starting point"
    );
}

/// The bound ADR 0004 states: a commit visible 3.5 s after its stamp, under the
/// `OVERLAP - CATCH_UP_SPAN` (4 s) the catch-up guarantees, is still told. A full page
/// passes it while it is hidden, the notifier reads the overlap again from past it at the
/// head, and only then a backlog arrives whose full pages carry the stamps read more than
/// 3.5 s past it: the catch-up through them goes back to the overlap before it has
/// delivered `OVERLAP` past the commit. (With a `CATCH_UP_SPAN` as long as the overlap it
/// delivers five seconds past the stamp read at the head before it goes back, and the
/// overlap it then reads begins past the commit.)
#[tokio::test]
async fn a_commit_visible_3_5_s_after_its_stamp_is_still_told() {
    let mut fx = Fx::new().await;
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let task = fx.task().await;
        let _ = fx.claim("mac:w1", &task).await;
        tasks.push(task);
    }
    fx.clock.advance(SignedDuration::from_secs(10)).unwrap();
    with_cursor(&fx);
    *fx.store
        .hidden_for
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = SignedDuration::from_millis(3_500);
    // 20 notes, the late one, and 150 more, 2 ms apart: the first page passes it.
    let mut notes = 0;
    let mut late = None;
    for i in 0..171 {
        fx.clock.advance(SignedDuration::from_millis(2)).unwrap();
        fx.note("mac:orch", &tasks[i % tasks.len()]).await;
        notes += 1;
        if i == 20 {
            let sets = fx
                .mem
                .changes_since(
                    Versionstamp::at(fx.clock.now()).unwrap(),
                    NonZeroU32::new(10).unwrap(),
                )
                .await
                .unwrap();
            late = Some(sets.last().unwrap().versionstamp);
        }
    }
    *fx.store
        .hidden
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = late;
    fx.start();
    // The notifier reaches the head and reads the overlap again at its polls, the late
    // commit still hidden.
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert!(
        fx.store
            .passed_hidden
            .load(std::sync::atomic::Ordering::SeqCst),
        "a full page passed the commit before it was visible"
    );
    assert_eq!(fx.whole_inbox("mac:w1").await.len(), notes - 1);
    // Then the backlog, written while no read is under way: 1,000 notes 7.5 ms apart, from
    // 0.6 s to 8.1 s past the late commit.
    *fx.store
        .read_delay
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Duration::from_secs(2);
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    fx.clock.advance(SignedDuration::from_millis(300)).unwrap();
    for i in 0..1_000 {
        fx.clock
            .advance(SignedDuration::from_micros(7_500))
            .unwrap();
        fx.note("mac:orch", &tasks[i % tasks.len()]).await;
        notes += 1;
    }
    *fx.store
        .read_delay
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Duration::ZERO;
    comes(async || fx.whole_inbox("mac:w1").await.len() >= notes).await;
    let told = fx.whole_inbox("mac:w1").await;
    assert!(
        fx.store
            .hidden
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none(),
        "a read returned a stamp 3.5 s past the late commit"
    );
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let told = fx.whole_inbox("mac:w1").await.len().max(told.len());
    assert_eq!(
        told, notes,
        "every note told, the late one too, and none twice"
    );
}

// ---- Owed pushes --------------------------------------------------------------------

/// A stand-in `rex-agent` that logs `<agent> <text>` to `calls` and exits with `status`, or,
/// for `slow`, never answers.
fn stand_in(fx: &Fx, status: u8, slow: Option<&str>) -> PathBuf {
    let calls = fx.dir.path().join("calls");
    let program = fx.dir.path().join("rex-agent");
    let hang = slow.map_or_else(String::new, |who| {
        format!("if [ \"$2\" = '{who}' ]; then exec sleep 30; fi\n")
    });
    muster_testkit::script::write_executable(
        &program,
        &format!(
            "#!/bin/sh\n{hang}printf '%s %s\\n' \"$2\" \"$3\" >> '{}'\nexit {status}\n",
            calls.display()
        ),
    );
    fx.state.notices().set_rex_program(program.into_os_string());
    calls
}

fn calls(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Waits until `path` holds `n` calls.
async fn called(path: &std::path::Path, n: usize) -> Vec<String> {
    comes(async || calls(path).len() >= n).await;
    calls(path)
}

impl Fx {
    async fn push_to_rex(&mut self, who: &str) {
        self.seen(who).await;
        let ctx = self.ctx(who);
        let _ = self
            .mem
            .set_push(&ctx, Some(PushTarget::Rex), &rsp)
            .await
            .unwrap();
    }

    /// A notice written as the notifier writes one, with no push after it: what a crash
    /// between the two leaves.
    async fn written(&self, who: &str, task: &TaskId, source: &str, at: Timestamp) -> Notice {
        let mut written = self
            .mem
            .write_notices(vec![NewNotice {
                agent: agent(who),
                kind: NoticeKind::Closed,
                task: Some(task.clone()),
                event: None,
                source: source.into(),
                created_at: at,
                detail: None,
                health: None,
            }])
            .await
            .unwrap();
        written.pop().unwrap()
    }

    async fn owed(&self) -> Vec<(String, u64, u32)> {
        self.all_owed().await
    }

    /// Every owed push, recipient by recipient, a page at a time.
    async fn all_owed(&self) -> Vec<(String, u64, u32)> {
        let mut all = Vec::new();
        for owing in self.mem.owing_recipients().await.unwrap() {
            let who = owing.agent;
            let mut after = NoticeNumber::NONE;
            loop {
                let page = self
                    .mem
                    .pending_pushes(&who, after, NonZeroU32::new(100).unwrap())
                    .await
                    .unwrap();
                let Some(last) = page.last() else {
                    break;
                };
                after = last.notice.number;
                all.extend(
                    page.into_iter()
                        .map(|p| (p.notice.agent.to_string(), p.notice.number.get(), p.tries)),
                );
            }
        }
        all
    }

    async fn wait_owed(&self, want: &[(String, u64, u32)]) -> Vec<(String, u64, u32)> {
        self.wait_all_owed(want).await
    }
}

/// A notice written before a crash and never pushed is pushed when the notifier starts
/// again, and is then no longer owed.
#[tokio::test]
async fn a_push_a_crash_left_owed_is_pushed_at_the_next_start() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let log = stand_in(&fx, 0, None);
    let task = fx.task().await;
    fx.push_to_rex("mac:w1").await;
    let notice = fx
        .written(
            "mac:w1",
            &task,
            "ev-1",
            fx.clock.now() - SignedDuration::from_secs(1),
        )
        .await;
    assert_eq!(
        fx.owed().await,
        [("mac:w1".to_owned(), notice.number.get(), 0)]
    );
    fx.start();
    assert_eq!(
        called(&log, 1).await,
        [format!("mac:w1 [muster #{}] {task}: closed", notice.number)]
    );
    assert_eq!(fx.wait_owed(&[]).await, []);
    // Started again, it owes nothing and pushes nothing.
    fx.stop().await;
    fx.start();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(calls(&log).len(), 1);
}

/// After a clock step back and a crash, the notices the last process made carry a
/// `created_at` on the clock that was ahead, after this start's: they are still pushed once,
/// as written before the start, and a notice written after the start is left to the feed's
/// own push (#220).
#[tokio::test]
async fn an_owed_push_made_on_a_clock_that_was_ahead_is_pushed_at_the_next_start() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let log = stand_in(&fx, 0, None);
    let task = fx.task().await;
    fx.push_to_rex("mac:w1").await;
    fx.watch("mac:w1", Some("uwb"), &[NoticeKind::Closed]).await;
    let ahead = fx
        .written(
            "mac:w1",
            &task,
            "ev-ahead",
            fx.clock.now() + SignedDuration::from_secs(90),
        )
        .await;
    fx.start();
    assert_eq!(
        called(&log, 1).await,
        [format!("mac:w1 [muster #{}] {task}: closed", ahead.number)]
    );
    assert_eq!(fx.wait_owed(&[]).await, []);
    // A close after the start is pushed once, by the feed's batch.
    fx.close("mac:orch", &task, Credential::Force).await;
    let pushed = called(&log, 2).await;
    let closed = fx.inbox("mac:w1").await.pop().unwrap();
    assert!(closed.number > ahead.number);
    assert_eq!(
        pushed[1],
        format!("mac:w1 [muster #{}] {task}: closed", closed.number)
    );
    assert_eq!(fx.wait_owed(&[]).await, []);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(calls(&log).len(), 2, "a notice was pushed twice");
}

/// A store that can't read `counter:notices` holds back no new notice: the sweep tries it
/// [`super::RETRY_READS`] times in all, beside the feed, and then leaves the owed push for the
/// next sweep, while the notifier writes and pushes a new notice. The next sweep that reads
/// it pushes the owed one and clears the failed reads doctor reports.
#[tokio::test]
async fn a_counter_that_cant_be_read_holds_back_no_new_notice() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    fx.state.notices().set_retry(schedule(4_000, &[4_000]));
    let log = stand_in(&fx, 0, None);
    fx.push_to_rex("mac:w2").await;
    fx.watch("mac:w2", Some("uwb"), &[NoticeKind::Closed]).await;
    let task = fx.task().await;
    let owed = fx
        .written(
            "mac:w2",
            &task,
            "ev-0",
            fx.clock.now() - SignedDuration::from_secs(1),
        )
        .await;
    fx.store
        .counter_unreadable
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    fx.close("mac:orch", &task, Credential::Force).await;
    let pushed = called(&log, 1).await;
    let closed = fx.inbox("mac:w2").await.pop().unwrap();
    assert_ne!(closed.number, owed.number);
    assert_eq!(
        pushed,
        [format!("mac:w2 [muster #{}] {task}: closed", closed.number)]
    );
    let failures = || fx.state.notices().owed_read_failures();
    comes(async || failures() >= u64::from(super::RETRY_READS)).await;
    assert_eq!(failures(), u64::from(super::RETRY_READS));
    let want = [("mac:w2".to_owned(), owed.number.get(), 0)];
    assert_eq!(fx.wait_owed(&want).await, want);
    fx.store
        .counter_unreadable
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let pushed = called(&log, 2).await;
    assert_eq!(
        pushed[1],
        format!("mac:w2 [muster #{}] {task}: closed", owed.number)
    );
    assert_eq!(fx.wait_owed(&[]).await, []);
    assert_eq!(fx.state.notices().owed_read_failures(), 0);
}

/// A push that fails stays owed with a try counted, is tried again at each start, and is
/// given up after its fifth try, as is one made a day ago, untried; doctor's backlog counts
/// both.
#[tokio::test]
async fn a_failed_push_is_tried_again_at_each_start_and_given_up_after_five() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let log = stand_in(&fx, 1, None);
    let task = fx.task().await;
    fx.push_to_rex("mac:w1").await;
    let old = fx
        .written(
            "mac:w1",
            &task,
            "ev-old",
            fx.clock.now() - SignedDuration::from_hours(24),
        )
        .await;
    let notice = fx
        .written(
            "mac:w1",
            &task,
            "ev-1",
            fx.clock.now() - SignedDuration::from_secs(1),
        )
        .await;
    let n = notice.number.get();
    let w1 = |tries: u32| ("mac:w1".to_owned(), n, tries);
    // Three tries spent before.
    for _ in 0..3 {
        fx.mem
            .settle_pushes(&agent("mac:w1"), &[notice.number], PushSettled::Failed)
            .await
            .unwrap();
    }
    fx.start();
    assert_eq!(fx.wait_owed(&[w1(4)]).await, [w1(4)]);
    assert_eq!(
        called(&log, 1).await.len(),
        1,
        "only the young one was tried"
    );
    fx.stop().await;
    fx.start();
    assert_eq!(fx.wait_owed(&[w1(5)]).await, [w1(5)]);
    assert_eq!(called(&log, 2).await.len(), 2);
    fx.stop().await;
    fx.start();
    assert_eq!(fx.wait_owed(&[]).await, []);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(calls(&log).len(), 2, "a push given up isn't tried");
    let backlog = fx
        .mem
        .push_backlog(fx.clock.now() - SignedDuration::from_hours(1))
        .await
        .unwrap();
    assert_eq!(
        backlog,
        PushBacklog {
            pending: 0,
            gave_up: vec![muster_store::GivenUpPushes {
                agent: agent("mac:w1"),
                count: 2,
                latest: fx.clock.now(),
            }]
        }
    );
    // Both stay in the inbox.
    let inbox = fx.inbox("mac:w1").await;
    assert_eq!(
        inbox.iter().map(|n| n.number).collect::<Vec<_>>(),
        [old.number, notice.number]
    );
}

/// Pushes to several recipients run at once: one whose `rex-agent` hangs doesn't hold back
/// another's, the cursor is saved once the hanging one has timed out, and only its notice
/// stays owed, with a try counted.
#[tokio::test]
async fn pushes_to_several_recipients_run_at_once_and_a_timeout_ends_the_batch() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let hang = Duration::from_secs(20);
    fx.state.notices().set_push_timeout(hang);
    let log = rex_logging_pushes(&fx, "mac:w1");
    for who in ["mac:w1", "mac:w2"] {
        fx.push_to_rex(who).await;
        fx.watch(who, Some("uwb"), &[NoticeKind::Closed]).await;
    }
    let task = fx.task().await;
    clock.start(&mut fx).await;
    // The cursor passes the setup; the close comes after it.
    fx.all_passed().await;
    let before = read_cursor(&fx.cursor_path()).unwrap();
    fx.close("mac:orch", &task, Credential::Force).await;
    clock.poll(&fx).await;
    fx.told("mac:w1", 1).await;
    fx.told("mac:w2", 1).await;
    clock.window_over(&fx).await;
    pushes_made(&log, 2).await;
    let w1 = fx.inbox("mac:w1").await[0].number;
    let w2 = fx.inbox("mac:w2").await[0].number;
    let mut pushed = pushes_in(&log);
    pushed.sort();
    let push = |who: &str, n| (who.to_owned(), vec![format!("[muster #{n}]")]);
    assert_eq!(pushed, [push("mac:w1", w1), push("mac:w2", w2)]);
    // w2's push ends while w1's still hangs, so the cursor hasn't moved.
    let owed = |tries| [("mac:w1".to_owned(), w1.get(), tries)];
    assert_eq!(fx.wait_owed(&owed(0)).await, owed(0));
    assert_eq!(read_cursor(&fx.cursor_path()).unwrap(), before);
    clock.advance(hang).await;
    assert_eq!(fx.wait_owed(&owed(1)).await, owed(1));
    fx.all_passed().await;
    assert!(
        read_cursor(&fx.cursor_path()).unwrap() > before,
        "the cursor moved once the batch ended"
    );
}

/// Owed pushes that hang hold back no new notice: the retry runs beside the feed, so a close
/// made after the start reaches its subscriber's inbox and push while the retry still waits
/// on its own push's timeout.
#[tokio::test]
async fn owed_pushes_that_hang_hold_back_no_new_notice() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let hang = Duration::from_secs(20);
    fx.state.notices().set_push_timeout(hang);
    let log = rex_logging_pushes(&fx, "mac:w1");
    for who in ["mac:w1", "mac:w2"] {
        fx.push_to_rex(who).await;
    }
    fx.watch("mac:w2", Some("uwb"), &[NoticeKind::Closed]).await;
    let task = fx.task().await;
    let owed = fx
        .written(
            "mac:w1",
            &task,
            "ev-0",
            fx.clock.now() - SignedDuration::from_secs(1),
        )
        .await;
    clock.start(&mut fx).await;
    pushes_made(&log, 1).await;
    // The clock stops well short of the retry's timeout, so its push hangs throughout.
    fx.close("mac:orch", &task, Credential::Force).await;
    clock.poll(&fx).await;
    fx.told("mac:w2", 1).await;
    clock.window_over(&fx).await;
    pushes_made(&log, 2).await;
    let told = fx.inbox("mac:w2").await;
    let push = |who: &str, n| (who.to_owned(), vec![format!("[muster #{n}]")]);
    assert_eq!(
        pushes_in(&log),
        [push("mac:w1", owed.number), push("mac:w2", told[0].number)]
    );
    let want = |tries| [("mac:w1".to_owned(), owed.number.get(), tries)];
    assert_eq!(fx.wait_owed(&want(0)).await, want(0), "still hanging");
    // The hanging retry ends at its timeout, one more try counted.
    clock.advance(hang).await;
    assert_eq!(fx.wait_owed(&want(1)).await, want(1));
}

/// A store that can't list the owed pushes holds back no new notice either: the sweep gives
/// up after its reads, counted for doctor, and the owed push waits for the next sweep.
#[tokio::test]
async fn an_owed_list_that_cant_be_read_holds_back_no_new_notice() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let log = stand_in(&fx, 0, None);
    fx.push_to_rex("mac:w2").await;
    fx.watch("mac:w2", Some("uwb"), &[NoticeKind::Closed]).await;
    let task = fx.task().await;
    let owed = fx
        .written(
            "mac:w2",
            &task,
            "ev-0",
            fx.clock.now() - SignedDuration::from_secs(1),
        )
        .await;
    fx.store
        .owed_unreadable
        .store(true, std::sync::atomic::Ordering::Relaxed);
    clock.start(&mut fx).await;
    fx.close("mac:orch", &task, Credential::Force).await;
    clock.poll(&fx).await;
    fx.told("mac:w2", 2).await;
    clock.window_over_before_the_poll(&fx).await;
    let pushed = called(&log, 1).await;
    // The sweep reads a poll apart, and has reads left: the push didn't wait for its last.
    let failed = fx.state.notices().owed_read_failures();
    assert!(failed < u64::from(super::RETRY_READS), "{failed}");
    let told = fx.inbox("mac:w2").await;
    let closed = told.last().unwrap();
    assert_ne!(closed.number, owed.number);
    assert_eq!(
        pushed,
        [format!("mac:w2 [muster #{}] {task}: closed", closed.number)]
    );
    clock.advance(super::POLL).await;
    let failures = || fx.state.notices().owed_read_failures();
    comes(async || failures() >= u64::from(super::RETRY_READS)).await;
    assert_eq!(failures(), u64::from(super::RETRY_READS));
    // The close's push is settled once the stand-in has exited, a moment after its log.
    let want = [("mac:w2".to_owned(), owed.number.get(), 0)];
    assert_eq!(fx.wait_owed(&want).await, want);
}

/// The retry of the owed pushes leaves the notices of the scan at a start with no cursor to
/// the scan's push, which owns them, and doesn't push them a second time while that push is
/// still in flight, nor right after it fails: the retry waits a minute first.
#[tokio::test]
async fn the_owed_push_retry_leaves_the_no_cursor_scan_to_its_own_push() {
    let mut fx = Fx::new().await;
    fx.state.notices().set_push_timeout(Duration::from_secs(3));
    let calls = fx.dir.path().join("calls");
    let program = fx.dir.path().join("rex-agent");
    // Logs each push, then hangs past the timeout, so the scan's push stays in flight.
    muster_testkit::script::write_executable(
        &program,
        &format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"$2\" \"$3\" >> '{}'\nexec sleep 30\n",
            calls.display()
        ),
    );
    fx.state.notices().set_rex_program(program.into_os_string());
    fx.push_to_rex("mac:w1").await;
    fx.watch("mac:w1", Some("uwb"), &[NoticeKind::Ready]).await;
    let _ = fx.task().await;
    // The retry's first read fails, so its next read comes a poll later, while the scan's
    // push is in flight.
    fx.store
        .owed_unreadable
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fx.start();
    // A moment passes after the start, as on a real clock: the scan's notices are made at
    // the start's instant, which the retry, going by number, doesn't look at.
    let _ = fx.clock.advance(SignedDuration::from_millis(5)).unwrap();
    let _ = called(&calls, 1).await;
    fx.store
        .owed_unreadable
        .store(false, std::sync::atomic::Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let pushed = std::fs::read_to_string(&calls)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(
        pushed.len(),
        1,
        "the scan's notice was pushed twice: {pushed:?}"
    );
}

/// The first notice the notifier writes may take the very number the sweep read from
/// `counter:notices`: the retry leaves it to the feed's push, which owns it, and doesn't push
/// it a second time while that push is still in flight.
#[tokio::test]
async fn the_owed_push_retry_leaves_the_notice_numbered_at_the_counter_to_the_feed() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    fx.state.notices().set_push_timeout(Duration::from_secs(3));
    let log = fx.dir.path().join("calls");
    let program = fx.dir.path().join("rex-agent");
    // Logs each push, then hangs past the timeout, so the feed's push stays in flight.
    muster_testkit::script::write_executable(
        &program,
        &format!(
            "#!/bin/sh\nprintf '%s %s\\n' \"$2\" \"$3\" >> '{}'\nexec sleep 30\n",
            log.display()
        ),
    );
    fx.state.notices().set_rex_program(program.into_os_string());
    fx.push_to_rex("mac:w1").await;
    fx.watch("mac:w1", Some("uwb"), &[NoticeKind::Closed]).await;
    let task = fx.task().await;
    // Closed past the cursor, before the start: the feed's first read has it.
    fx.close("mac:orch", &task, Credential::Force).await;
    // No notice yet: the counter the retry reads is the first number.
    assert_eq!(fx.mem.notice_counter().await.unwrap(), NoticeNumber::FIRST);
    // The retry's reads of the owed pushes fail until the feed's push is in flight, so it
    // reads them while that push hangs.
    fx.store
        .owed_unreadable
        .store(true, std::sync::atomic::Ordering::Relaxed);
    fx.start();
    let _ = called(&log, 1).await;
    fx.store
        .owed_unreadable
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let closed = fx.inbox("mac:w1").await.pop().unwrap();
    assert_eq!(closed.number, NoticeNumber::FIRST);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let pushed = calls(&log);
    assert_eq!(
        pushed.len(),
        1,
        "the feed's notice was pushed twice: {pushed:?}"
    );
    // A read of the owed pushes succeeded, after the push was in flight.
    assert!(fx.state.notices().owed_read_failures() < u64::from(super::RETRY_READS));
}

// ---- The retry while the notifier runs (#314) -------------------------------------------

/// A retry schedule of a sweep every `every` milliseconds and these waits, in milliseconds.
fn schedule(every: u64, waits: &[u64]) -> crate::config::RetrySchedule {
    let ms = |n: u64| SignedDuration::from_millis(i64::try_from(n).unwrap());
    let waits: Vec<SignedDuration> = waits.iter().copied().map(ms).collect();
    crate::config::RetrySchedule::new(ms(every), &waits).unwrap()
}

/// An outage that lasts nearly the whole day still ends in a push: each try that fails waits
/// as the default schedule says (the clock moved on by each wait, the real wait made short),
/// and the fifth try, about 22 hours after the first, comes before the push is given up.
#[tokio::test]
async fn a_push_through_an_outage_of_most_of_a_day_still_goes() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    // The default's tries, with short real waits; the clock stands in for the default's.
    fx.state
        .notices()
        .set_retry(schedule(100, &[500, 500, 500, 500]));
    let log = rex_counting(&fx, &[1, 2, 3, 4], &[]);
    fx.push_to_rex("mac:w1").await;
    let task = fx.task().await;
    let made = fx.clock.now();
    let owed = fx.written("mac:w1", &task, "ev-0", made).await;
    fx.start();
    for (tries, wait) in crate::config::DEFAULT_RETRY_BACKOFF.iter().enumerate() {
        let tries = u32::try_from(tries + 1).unwrap();
        let want = [("mac:w1".to_owned(), owed.number.get(), tries)];
        assert_eq!(fx.wait_owed(&want).await, want, "after try {tries}");
        fx.clock.advance(*wait).unwrap();
    }
    assert!(fx.clock.now().duration_since(made) < SignedDuration::from_hours(23));
    assert_eq!(fx.wait_owed(&[]).await, []);
    let line = format!("mac:w1 [muster #{}] {task}: closed", owed.number);
    assert_eq!(calls(&log).iter().filter(|l| **l == line).count(), 5);
    let backlog = fx
        .mem
        .push_backlog(made - SignedDuration::from_hours(1))
        .await
        .unwrap();
    assert_eq!(
        backlog,
        PushBacklog {
            pending: 0,
            gave_up: vec![]
        },
        "delivered, not given up"
    );
}

/// A `rex` stand-in that logs `<recipient> <text>` for each push, and `done` when one ends,
/// to the file it returns; its pushes numbered in `fail` (counted from 1) exit 1, and those
/// in `slow` take 3 s first.
fn rex_counting(fx: &Fx, fail: &[usize], slow: &[usize]) -> PathBuf {
    let log = fx.dir.path().join("calls");
    let count = fx.dir.path().join("count");
    let program = fx.dir.path().join("rex-agent");
    let cases = |ns: &[usize]| {
        if ns.is_empty() {
            "0".to_owned()
        } else {
            ns.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("|")
        }
    };
    muster_testkit::script::write_executable(
        &program,
        &format!(
            "#!/bin/sh
n=$(( $(cat '{count}' 2>/dev/null || echo 0) + 1 ))
echo $n > '{count}'
             printf '%s %s\\n' \"$2\" \"$3\" >> '{log}'
             case $n in {slow}) sleep 3;; esac
             echo done >> '{log}'
             case $n in {fail}) exit 1;; esac
exit 0
",
            count = count.display(),
            log = log.display(),
            slow = cases(slow),
            fail = cases(fail),
        ),
    );
    fx.state.notices().set_rex_program(program.into_os_string());
    log
}

/// A push that fails is tried again while the notifier runs, with no restart, once its wait
/// has passed, and a retry that fails waits for the schedule's next, longer wait: then it
/// goes, is owed no more, and is pushed no fourth time.
#[tokio::test]
async fn a_push_that_fails_is_tried_again_while_the_notifier_runs() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    // The second wait is eight times the first.
    fx.state
        .notices()
        .set_retry(schedule(300, &[300, 2_400, 2_400, 2_400]));
    let log = rex_counting(&fx, &[1, 2], &[]);
    fx.push_to_rex("mac:w1").await;
    fx.watch("mac:w1", Some("uwb"), &[NoticeKind::Closed]).await;
    let task = fx.task().await;
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    fx.close("mac:orch", &task, Credential::Force).await;
    // No later than the second failure, however late this sees it: the last look before it.
    let mut retry_failed = std::time::Instant::now();
    until("the second failure", async || {
        let looked = std::time::Instant::now();
        let failed = calls(&log).len() >= 4;
        if !failed {
            retry_failed = looked;
        }
        failed
    })
    .await;
    let closed = fx.inbox("mac:w1").await.pop().unwrap();
    let w1 = |tries| [("mac:w1".to_owned(), closed.number.get(), tries)];
    assert_eq!(fx.wait_owed(&w1(2)).await, w1(2));
    let _ = called(&log, 6).await;
    let waited = retry_failed.elapsed();
    assert!(
        waited >= Duration::from_millis(2_100),
        "the third try came {waited:?} after the second failed"
    );
    let line = format!("mac:w1 [muster #{}] {task}: closed", closed.number);
    assert_eq!(
        calls(&log),
        [&*line, "done", &*line, "done", &*line, "done"]
    );
    assert_eq!(fx.wait_owed(&[]).await, []);
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(calls(&log).len(), 6, "pushed again after it went");
}

/// A push that is delivered clears its recipient's backoff: once the Mac that slept through
/// two pushes takes a new notice's, the two owed ones follow at the next sweep, not after the
/// rest of their wait, oldest first, in one push, each once.
#[tokio::test]
async fn a_push_that_goes_lets_the_owed_ones_follow_at_the_next_sweep() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    // A sweep every 200 ms, and ten minutes' wait after each push that fails: far longer than
    // this waits for the owed ones to follow.
    fx.state
        .notices()
        .set_retry(schedule(200, &[600_000, 600_000, 600_000, 600_000]));
    // The Mac sleeps through the first two pushes.
    let log = rex_counting(&fx, &[1, 2], &[]);
    fx.push_to_rex("mac:w1").await;
    fx.watch("mac:w1", Some("uwb"), &[NoticeKind::Closed]).await;
    let tasks = [fx.task().await, fx.task().await, fx.task().await];
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut numbers = Vec::new();
    for (i, task) in tasks.iter().enumerate() {
        fx.close("mac:orch", task, Credential::Force).await;
        let _ = called(&log, 2 * (i + 1)).await;
        numbers.push(fx.inbox("mac:w1").await.pop().unwrap().number);
        if i < 2 {
            let want: Vec<(String, u64, u32)> = numbers
                .iter()
                .map(|n| ("mac:w1".to_owned(), n.get(), 1))
                .collect();
            assert_eq!(fx.wait_owed(&want).await, want, "after push {}", i + 1);
        }
    }
    let pushed = called(&log, 9).await;
    let line = |i: usize| format!("[muster #{}] {}: closed", numbers[i], tasks[i]);
    assert_eq!(
        pushed,
        [
            format!("mac:w1 {}", line(0)),
            "done".to_owned(),
            format!("mac:w1 {}", line(1)),
            "done".to_owned(),
            format!("mac:w1 {}", line(2)),
            "done".to_owned(),
            format!("mac:w1 {}", line(0)),
            line(1),
            "done".to_owned(),
        ],
        "the owed ones follow the push that went"
    );
    assert_eq!(fx.wait_owed(&[]).await, []);
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(calls(&log).len(), 9, "pushed again after it went");
}

/// The notifier's retries of a push that failed are repeats: a sleeping Mac's first push and
/// two retries that fail too make one failure in its machine's run of `rex` failures, not
/// three, while `/metrics` counts all three.
#[tokio::test]
async fn a_retry_that_fails_again_adds_nothing_to_the_machines_rex_failures() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    // Two quick retries, then a minute's wait, past the end of the test.
    fx.state
        .notices()
        .set_retry(schedule(200, &[200, 200, 60_000, 60_000]));
    let log = rex_counting(&fx, &[1, 2, 3], &[]);
    fx.push_to_rex("mac:w1").await;
    fx.watch("mac:w1", Some("uwb"), &[NoticeKind::Closed]).await;
    let task = fx.task().await;
    fx.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    fx.close("mac:orch", &task, Credential::Force).await;
    assert_eq!(called(&log, 6).await.len(), 6);
    let closed = fx.inbox("mac:w1").await.pop().unwrap();
    let owed = [("mac:w1".to_owned(), closed.number.get(), 3)];
    assert_eq!(fx.wait_owed(&owed).await, owed);
    let attempts: Vec<(String, u64)> = fx
        .state
        .metrics()
        .rex()
        .active(std::time::Instant::now())
        .map(|(machine, streak)| (machine.to_string(), streak.attempts))
        .collect();
    assert_eq!(attempts, [("mac".to_owned(), 1)]);
    assert_eq!(
        fx.state
            .metrics()
            .count(crate::metrics::Counter::Push("rex", "failed")),
        3
    );
}

/// A push filtered out sends nothing, so it says nothing of whether the target answers: the
/// recipient's wait after a push that failed stands, where a push delivered would end it.
#[tokio::test]
async fn a_push_filtered_out_leaves_the_recipients_wait_alone() {
    let mut fx = Fx::new().await;
    let task = fx.task().await;
    fx.seen("mac:w1").await;
    let name: muster_core::WebhookName = "team".parse().unwrap();
    let webhooks = Config::parse(
        r#"
bind = "100.64.0.1:7070"
allowed_peers = ["host-b"]
machine_tokens = "/tmp/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
[push.webhook.team]
format = "ntfy"
url = "https://ntfy.example.net/t"
kinds = ["health"]
"#,
        std::path::Path::new("musterd.toml"),
        None,
    )
    .unwrap()
    .push
    .webhook;
    let pusher = Arc::new(
        crate::push::Pusher::new(webhooks, "rex-agent".into(), crate::push::PUSH_TIMEOUT).unwrap(),
    );
    let ctx = fx.ctx("mac:w1");
    let _ = fx
        .mem
        .set_push(&ctx, Some(PushTarget::Webhook(name)), &rsp)
        .await
        .unwrap();
    let notice = fx
        .written(
            "mac:w1",
            &task,
            "ev-1",
            fx.clock.now() - SignedDuration::from_secs(1),
        )
        .await;
    let now = tokio::time::Instant::now();
    pusher.hold_off(&agent("mac:w1"), now + Duration::from_secs(30));
    let went = super::push_one(
        fx.state.clone(),
        Arc::clone(&pusher),
        agent("mac:w1"),
        super::Load::New(vec![crate::push::Outgoing {
            notice,
            urgent: false,
        }]),
        0,
        fx.clock.now(),
        &schedule(1_000, &[1_000]),
    )
    .await;
    assert!(went);
    assert_eq!(fx.owed().await, []);
    assert!(!pusher.may_retry(&agent("mac:w1"), now + Duration::from_secs(29)));
    assert!(pusher.may_retry(&agent("mac:w1"), now + Duration::from_secs(30)));
}

/// A sweep lists each recipient that owes a push once, with its first owed notice, and the
/// retry reads the recipient's owed pushes from there, not from the start of its inbox: the
/// notices before it, settled, are never read again (#387).
#[tokio::test]
async fn a_retry_reads_from_the_recipients_first_owed_notice() {
    let mut fx = Fx::new().await;
    let log = rex_counting(&fx, &[], &[]);
    fx.push_to_rex("mac:w1").await;
    fx.push_to_rex("mac:w2").await;
    let task = fx.task().await;
    let before = fx.clock.now() - SignedDuration::from_secs(1);
    let mut w1 = Vec::new();
    for source in ["ev-1", "ev-2", "ev-3"] {
        w1.push(fx.written("mac:w1", &task, source, before).await.number);
    }
    let w2 = fx.written("mac:w2", &task, "ev-4", before).await.number;
    fx.mem
        .settle_pushes(&agent("mac:w1"), &w1[..1], PushSettled::Done)
        .await
        .unwrap();
    let sweep = super::list_owed(fx.state.clone()).await.unwrap();
    assert_eq!(
        sweep.owing,
        [
            Owing {
                agent: agent("mac:w1"),
                first: w1[1],
                oldest: before
            },
            Owing {
                agent: agent("mac:w2"),
                first: w2,
                oldest: before
            },
        ]
    );
    let settings = fx.state.notices().settings();
    let pusher = Arc::new(
        crate::push::Pusher::new(
            std::collections::BTreeMap::new(),
            settings.rex_program,
            settings.push_timeout,
        )
        .unwrap(),
    );
    super::retry_recipient(
        fx.state.clone(),
        Arc::clone(&pusher),
        sweep.owing[0].clone(),
        sweep.below,
        Some(Arc::new(schedule(1_000, &[1_000]))),
    )
    .await;
    let line = |n: NoticeNumber| format!("mac:w1 [muster #{n}] {task}: closed");
    assert_eq!(
        calls(&log),
        [
            line(w1[1]),
            format!("[muster #{}] {task}: closed", w1[2]),
            "done".to_owned()
        ]
    );
    let reads = fx
        .store
        .owed_reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        reads,
        [(agent("mac:w1"), NoticeNumber::new(w1[1].get() - 1))]
    );
    assert_eq!(fx.owed().await, [("mac:w2".to_owned(), w2.get(), 0)]);
}

/// A retry takes only the recipient's notices below its first one waiting in the window's
/// batch, whatever counter the sweep read: those are its batch's to push, once, after the
/// retry, which runs as the recipient's push.
#[tokio::test]
async fn a_retry_leaves_the_notices_waiting_in_the_batch_to_their_push() {
    let mut fx = Fx::new().await;
    let log = rex_counting(&fx, &[], &[]);
    fx.push_to_rex("mac:w1").await;
    let task = fx.task().await;
    let earlier = fx
        .written(
            "mac:w1",
            &task,
            "ev-0",
            fx.clock.now() - SignedDuration::from_secs(1),
        )
        .await;
    let settings = fx.state.notices().settings();
    let pusher = crate::push::Pusher::new(
        std::collections::BTreeMap::new(),
        settings.rex_program,
        settings.push_timeout,
    )
    .unwrap();
    let stamp = Versionstamp::at(fx.clock.now()).unwrap();
    let mut notifier = super::Notifier::new(
        fx.state.clone(),
        Arc::new(pusher),
        fx.cursor_path(),
        super::Start::Cursor(stamp),
        Arc::new(crate::config::RetrySchedule::default()),
    );
    let new = NewNotice {
        agent: agent("mac:w1"),
        kind: NoticeKind::Closed,
        task: Some(task.clone()),
        event: None,
        source: "ev-1".into(),
        created_at: fx.clock.now(),
        detail: None,
        health: None,
    };
    notifier.deliver(vec![(new, None)], None).await.unwrap();
    let waiting = fx.inbox("mac:w1").await.pop().unwrap();
    assert!(waiting.number > earlier.number);
    let line = |n: NoticeNumber| format!("mac:w1 [muster #{n}] {task}: closed");
    // A sweep that read the counter past both.
    notifier.retry_owed(super::Sweep {
        below: NoticeNumber::new(u64::from(u32::MAX)),
        owing: fx.mem.owing_recipients().await.unwrap(),
    });
    // The batch's window passes while the retry runs: its push waits for the retry's.
    notifier.flush();
    while let Some(done) = notifier.pushes.running.join_next_with_id().await {
        notifier.push_ended(super::ended(done)).unwrap();
    }
    assert_eq!(
        calls(&log),
        [
            line(earlier.number),
            "done".to_owned(),
            line(waiting.number),
            "done".to_owned()
        ]
    );
    assert_eq!(fx.owed().await, []);
}

/// The retry is the recipient's push: its new notices wait for it to end and follow it, so
/// they never go beside it or before the owed ones.
#[tokio::test]
async fn a_recipients_new_notices_wait_behind_the_retry_of_its_owed_ones() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    // The retry at the start is the first push, and takes 3 s.
    let log = rex_counting(&fx, &[], &[1]);
    fx.push_to_rex("mac:w1").await;
    fx.watch("mac:w1", Some("uwb"), &[NoticeKind::Closed]).await;
    let task = fx.task().await;
    let owed = fx
        .written(
            "mac:w1",
            &task,
            "ev-0",
            fx.clock.now() - SignedDuration::from_secs(1),
        )
        .await;
    fx.start();
    let _ = called(&log, 1).await;
    fx.close("mac:orch", &task, Credential::Force).await;
    let pushed = called(&log, 4).await;
    let closed = fx.inbox("mac:w1").await.pop().unwrap();
    assert!(closed.number > owed.number);
    assert_eq!(
        pushed,
        [
            format!("mac:w1 [muster #{}] {task}: closed", owed.number),
            "done".to_owned(),
            format!("mac:w1 [muster #{}] {task}: closed", closed.number),
            "done".to_owned(),
        ]
    );
    assert_eq!(fx.wait_owed(&[]).await, []);
}

/// The rest of a read-back that a failed push left owed, and the notices whose pushes
/// failed, are pushed by the retry while the notifier runs: each once, in order, a page at a
/// time, and none that went before.
#[tokio::test]
async fn the_retry_pushes_what_a_failed_read_back_left_owed() {
    let hold = super::HOLD;
    let extra = 150;
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    let clock = StoppedClock::new();
    let hang = Duration::from_secs(20);
    fx.state.notices().set_push_timeout(hang);
    // A sweep a minute, and a minute's wait: past the two pushes that hang.
    let minute = Duration::from_secs(60);
    fx.state
        .notices()
        .set_retry(schedule(60_000, &[60_000, 60_000, 60_000, 60_000]));
    // The first push hangs, and so does the first page read back.
    let log = rex_hanging_on(&fx, "mac:slow", &[1, 3]);
    let slow = fx.task().await;
    let _ = fx.claim("mac:slow", &slow).await;
    fx.push_to_rex("mac:slow").await;
    fx.note("mac:orch", &slow).await;
    clock.start(&mut fx).await;
    fx.told("mac:slow", 1).await;
    clock.window_over(&fx).await;
    pushes_made(&log, 1).await;
    for _ in 0..hold + extra {
        fx.note("mac:orch", &slow).await;
    }
    clock.poll(&fx).await;
    fx.told("mac:slow", 1 + hold + extra).await;
    clock.window_over(&fx).await;
    let sizes = || -> Vec<usize> { pushes_in(&log).iter().map(|(_, n)| n.len()).collect() };
    clock.advance(hang).await;
    pushes_made(&log, 3).await;
    assert_eq!(sizes(), [1, hold, hold], "the first page read back hangs");
    // The first push, the page that hung and the 50 after it, retried in pages, in order.
    let inbox: Vec<u64> = fx
        .whole_inbox("mac:slow")
        .await
        .iter()
        .map(|n| n.number.get())
        .collect();
    assert_eq!(inbox.len(), 1 + hold + extra);
    let owed: Vec<String> = inbox
        .iter()
        .enumerate()
        .filter(|(i, _)| *i == 0 || *i > hold)
        .map(|(_, n)| format!("[muster #{n}]"))
        .collect();
    // It times out, and a sweep comes once the wait after it is over: moved past both at once,
    // since the clock must then stand still for the retry's own pushes to end in time.
    clock.advance(hang).await;
    fx.all_passed().await;
    assert_eq!(sizes(), [1, hold, hold], "none before the wait is over");
    clock.advance(minute * 2).await;
    pushes_made(&log, 5).await;
    assert_eq!(fx.wait_all_owed(&[]).await, []);
    clock.window_over(&fx).await;
    assert_eq!(sizes(), [1, hold, hold, hold, 1 + extra - hold]);
    let again: Vec<String> = pushes_in(&log)[3..]
        .iter()
        .flat_map(|(_, n)| n.clone())
        .collect();
    assert_eq!(again, owed, "each owed notice once, in order");
}

/// After a push that didn't go, a recipient's retries wait for the backoff, or for as long as a
/// provider's 429 pauses its webhook, whichever is later.
#[test]
fn a_retry_waits_for_the_backoff_or_the_providers_pause() {
    let pusher = crate::push::Pusher::new(
        std::collections::BTreeMap::new(),
        "rex-agent".into(),
        crate::push::PUSH_TIMEOUT,
    )
    .unwrap();
    let retry = schedule(1_000, &[1_000, 8_000]);
    let w1 = agent("mac:w1");
    let w2 = agent("mac:w2");
    let team = PushTarget::Webhook("team".parse().unwrap());
    let PushTarget::Webhook(name) = &team else {
        unreachable!()
    };
    let now = tokio::time::Instant::now();
    pusher.pause(name, now + Duration::from_secs(30));
    super::hold_off(&pusher, &w1, &team, 1, &retry);
    assert!(!pusher.may_retry(&w1, now + Duration::from_secs(29)));
    assert!(pusher.may_retry(&w1, now + Duration::from_secs(31)));
    super::hold_off(&pusher, &w2, &PushTarget::Rex, 2, &retry);
    assert!(!pusher.may_retry(&w2, now + Duration::from_secs(7)));
    assert!(pusher.may_retry(&w2, now + Duration::from_secs(9)));
    // A recipient that owes nothing is forgotten.
    pusher.keep_only(&BTreeSet::from([w1.clone()]));
    assert!(pusher.may_retry(&w2, now));
    assert!(!pusher.may_retry(&w1, now));
}

/// While a provider's 429 pauses its webhook, a retry pushes nothing and counts no try, and
/// the recipient's retries wait for the pause to end.
#[tokio::test]
async fn a_retry_waits_out_a_providers_pause_and_counts_no_try() {
    let mut fx = Fx::new().await;
    let task = fx.task().await;
    fx.seen("mac:w1").await;
    let team: crate::push::Pusher = crate::push::Pusher::new(
        std::collections::BTreeMap::new(),
        "rex-agent".into(),
        crate::push::PUSH_TIMEOUT,
    )
    .unwrap();
    let pusher = Arc::new(team);
    let name: muster_core::WebhookName = "team".parse().unwrap();
    let ctx = fx.ctx("mac:w1");
    let _ = fx
        .mem
        .set_push(&ctx, Some(PushTarget::Webhook(name.clone())), &rsp)
        .await
        .unwrap();
    // The sweep first learns of the shared webhook's pause when a push is
    // already a day old. It must still give up that push on this same sweep.
    let _ = fx
        .written(
            "mac:w1",
            &task,
            "ev-0",
            fx.clock.now() - super::PUSH_RETRY_WINDOW,
        )
        .await;
    let owed = fx
        .written(
            "mac:w1",
            &task,
            "ev-1",
            fx.clock.now() - SignedDuration::from_secs(1),
        )
        .await;
    let now = tokio::time::Instant::now();
    pusher.pause(&name, now + Duration::from_secs(30));
    super::retry_recipient(
        fx.state.clone(),
        Arc::clone(&pusher),
        fx.mem.owing_recipients().await.unwrap().pop().unwrap(),
        owed.number.next().unwrap(),
        Some(Arc::new(schedule(1_000, &[1_000]))),
    )
    .await;
    assert_eq!(
        fx.owed().await,
        [("mac:w1".to_owned(), owed.number.get(), 0)]
    );
    let backlog = fx.mem.push_backlog(fx.clock.now()).await.unwrap();
    assert_eq!(backlog.gave_up_count(), 1);
    assert!(!pusher.may_retry(&agent("mac:w1"), now + Duration::from_secs(29)));
    assert!(pusher.may_retry(&agent("mac:w1"), now + Duration::from_secs(30)));
}

/// A stop while a retry pushes its second page of a recipient's owed notices repeats only that
/// page at the next start: the first page went and is owed no more, and each notice of the
/// second goes once more, in order, none skipped.
#[tokio::test]
async fn a_stop_during_a_retry_repeats_only_the_page_in_flight() {
    let hold = super::HOLD;
    let extra = 30;
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    // The retry's second push, its second page, hangs until the stop.
    let log = rex_hanging_on(&fx, "mac:w1", &[2]);
    fx.push_to_rex("mac:w1").await;
    let task = fx.task().await;
    let made = fx.clock.now() - SignedDuration::from_secs(1);
    let mut owed = Vec::new();
    for i in 0..hold + extra {
        let notice = fx.written("mac:w1", &task, &format!("ev-{i}"), made).await;
        owed.push(notice.number);
    }
    let tags = |numbers: &[NoticeNumber]| -> Vec<String> {
        numbers.iter().map(|n| format!("[muster #{n}]")).collect()
    };
    fx.start();
    pushes_made(&log, 2).await;
    fx.stop().await;
    let pushed = pushes_in(&log);
    assert_eq!(
        pushed.iter().map(|(_, n)| n.clone()).collect::<Vec<_>>(),
        [tags(&owed[..hold]), tags(&owed[hold..])]
    );
    let left: Vec<(String, u64, u32)> = owed[hold..]
        .iter()
        .map(|n| ("mac:w1".to_owned(), n.get(), 0))
        .collect();
    assert_eq!(fx.wait_all_owed(&left).await, left);
    fx.start();
    pushes_made(&log, 3).await;
    assert_eq!(fx.wait_all_owed(&[]).await, []);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let pushed = pushes_in(&log);
    assert_eq!(pushed.len(), 3, "pushed again after it went: {pushed:?}");
    assert_eq!(pushed[2].1, tags(&owed[hold..]));
}

// ---- The metrics ---------------------------------------------------------------------

/// The lag is from the commit's versionstamp to its notice written, and the saved cursor
/// then passes the commit.
#[tokio::test]
async fn the_lag_is_measured_from_the_commits_versionstamp() {
    let mut fx = Fx::new().await;
    with_cursor(&fx);
    fx.watch("mac:orch", Some("uwb"), &[NoticeKind::Claimed])
        .await;
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    // The commit's report, as the SurrealDB store makes it.
    fx.state.metrics().commits().committed(fx.clock.now());
    fx.clock.advance(SignedDuration::from_secs(40)).unwrap();
    let waited = fx.state.metrics().commits().behind(fx.clock.now());
    assert_eq!(waited, Duration::from_secs(40));

    fx.start();
    assert_eq!(fx.settle("mac:orch", 1).await.len(), 1);
    fx.state
        .metrics()
        .sample(std::time::Instant::now() + Duration::from_secs(61));
    let lag = fx.state.metrics().hour().counts.lag;
    assert_eq!(lag.count, 1);
    assert_eq!((lag.within_ms(30_000), lag.within_ms(60_000)), (0, 1));
    let waiting = fx.state.metrics().commits().behind(fx.clock.now());
    assert_eq!(waiting, Duration::ZERO);
}

/// The notices of one change set, with what it left ready read first, as a page's are.
async fn set_notices<'a>(
    fx: &Fx,
    histories: &mut super::Histories,
    set: &'a ChangeSet,
    subscriptions: &[Subscription],
    now: Timestamp,
) -> StoreResult<Vec<(NewNotice, Option<&'a HistoryEntry>)>> {
    let ready = super::ready_after(&*fx.mem, set, subscriptions, now).await?;
    super::changeset_notices(&*fx.mem, histories, set, &ready, subscriptions, now).await
}

#[tokio::test]
async fn imported_creations_stay_on_the_feed_but_send_no_ready_notice() {
    let mut fx = Fx::new().await;
    fx.watch("mac:reader", None, &[NoticeKind::Ready]).await;
    let task = fx.task().await;
    let now = fx.clock.now();
    let subscriptions = fx.mem.subscriptions(now).await.unwrap();
    let mut sets = fx
        .mem
        .changes_since(Versionstamp::ZERO, NonZeroU32::MIN)
        .await
        .unwrap();
    let set = sets.first_mut().unwrap();
    assert_eq!(set.entries[0].task.as_ref().unwrap().id, task);
    let mut read = super::Histories::default();
    let normal = set_notices(&fx, &mut read, set, &subscriptions, now)
        .await
        .unwrap();
    assert_eq!(normal.len(), 1);
    set.entries[0].after.as_mut().unwrap()["imported"] = true.into();
    let quiet = set_notices(&fx, &mut read, set, &subscriptions, now)
        .await
        .unwrap();
    assert_eq!(quiet.len(), 0);
}

/// No notice of any kind comes of an event an import wrote, whatever its verb, though each of
/// these makes at least one when no import wrote it (docs/procedures.md, "Export, import and
/// restore").
#[tokio::test]
async fn no_event_an_import_wrote_makes_a_notice_of_any_kind() {
    let mut fx = Fx::new().await;
    fx.watch("mac:reader", None, &NoticeKind::SUBSCRIBER).await;
    let task = fx.task().await;
    let _ = fx.claim("mac:holder", &task).await;
    let ready = fx.task().await;
    let now = fx.clock.now();
    let subscriptions = fx.mem.subscriptions(now).await.unwrap();
    let mut sets = fx
        .mem
        .changes_since(Versionstamp::ZERO, super::PAGE)
        .await
        .unwrap();
    let mut set = sets.pop().unwrap();
    assert_eq!(set.entries[0].task.as_ref().unwrap().id, ready);
    let held = serde_json::json!({"claim": {"agent": "mac:holder"}});
    let run = serde_json::json!({"step": "ci", "round": 1, "ended": null});
    let decision = serde_json::json!({"decision": {"n": 1, "question": "?", "options": [],
        "to": "person", "by": "mac:holder", "at": now, "answer": "yes"}, "decisions": []});
    let at = |id: &TaskId| muster_core::EventTask {
        id: id.clone(),
        ..set.entries[0].task.clone().unwrap()
    };
    let (of_task, of_ready) = (at(&task), at(&ready));
    let mut kinds = BTreeSet::new();
    let mut read = super::Histories::default();
    for verb in EventVerb::ALL {
        let after = match verb {
            _ if verb.records_run() => &run,
            _ if verb.records_decisions() => &decision,
            _ => &held,
        };
        let entry = &mut set.entries[0];
        entry.verb = verb;
        entry.before = Some(held.clone());
        entry.after = Some(after.clone());
        let becomes_ready = matches!(
            verb,
            EventVerb::Created | EventVerb::Unblocked | EventVerb::Reopened
        );
        entry.task = Some(if becomes_ready { &of_ready } else { &of_task }.clone());
        let normal = set_notices(&fx, &mut read, &set, &subscriptions, now)
            .await
            .unwrap();
        kinds.extend(normal.iter().map(|(n, _)| n.kind));
        let silent = matches!(
            verb,
            EventVerb::Edited
                | EventVerb::Revived
                | EventVerb::Deferred
                | EventVerb::Linked
                | EventVerb::Unlinked
                | EventVerb::ProcedureStarted
                | EventVerb::StepReported
                // Until the living roadmap's slice 5 sends `plan`.
                | EventVerb::Placed
        );
        assert_eq!(normal.is_empty(), silent, "{verb:?}");
        set.entries[0].after.as_mut().unwrap()["imported"] = true.into();
        let quiet = set_notices(&fx, &mut read, &set, &subscriptions, now)
            .await
            .unwrap();
        assert!(quiet.is_empty(), "{verb:?}: {quiet:?}");
    }
    for kind in [NoticeKind::Step, NoticeKind::Decision, NoticeKind::Answered] {
        assert!(kinds.contains(&kind), "{kinds:?}");
    }
}

/// What a task's history says at an event is the same whether the notifier reads on from the
/// event before, starts there, or handles it again, and it never reads a history twice.
#[tokio::test]
async fn a_history_is_read_on_from_the_event_before() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut fx = Fx::new().await;
    let task = fx.task().await;
    for who in ["mac:w1", "mac:w2"] {
        let granted = fx.claim(who, &task).await;
        fx.note("mac:orch", &task).await;
        let ctx = fx.ctx(who);
        let _ = fx
            .mem
            .release(&ctx, &task, &granted.token, None, &rsp)
            .await
            .unwrap();
    }
    // Longer than a page.
    for _ in 0..super::HISTORY_ENTRIES.get() {
        fx.note("mac:orch", &task).await;
    }
    let events = fx.mem.events(&task).await.unwrap();
    let positions: Vec<_> = events
        .iter()
        .map(|e| e.task.as_ref().unwrap().position)
        .collect();
    let mut expected = muster_core::Past::default();
    let mut read = super::Histories::default();
    let mut holders = BTreeSet::new();
    for (event, position) in events.iter().zip(&positions) {
        expected.then(event);
        let past = read.past(&*fx.store, &task, *position).await.unwrap();
        assert_eq!(past, expected, "{position}");
        holders.extend(past.holder.map(|holder| holder.to_string()));
    }
    assert_eq!(holders.len(), 2);
    assert_eq!(fx.store.shows.load(SeqCst), 2, "two pages");
    // Handled again from an earlier one, and with no page kept.
    let first = &events[1];
    let again = read.past(&*fx.store, &task, positions[1]).await.unwrap();
    assert_eq!(first.verb, EventVerb::Claimed);
    assert_eq!(again.holder, Some(agent("mac:w1")));
    read.drop_pages();
    let last = positions.last().unwrap();
    assert_eq!(read.past(&*fx.store, &task, *last).await.unwrap(), expected);
    fx.store.failing_shows.store(true, SeqCst);
    let mut unread = super::Histories::default();
    assert!(unread.past(&*fx.store, &task, *last).await.is_err());
}

/// Tasks whose events alternate, more of them than would fill the memory given to pages of the
/// longest histories, keep theirs: each short history is read once.
#[tokio::test]
async fn histories_of_tasks_whose_events_alternate_are_read_once_each() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut fx = Fx::new().await;
    let mut tasks = Vec::new();
    for _ in 0..10 {
        let task = fx.task().await;
        let _ = fx.claim("mac:w1", &task).await;
        tasks.push(task);
    }
    for _ in 0..3 {
        for task in &tasks {
            fx.note("mac:orch", task).await;
        }
    }
    let mut histories = Vec::new();
    for task in &tasks {
        histories.push(fx.mem.events(task).await.unwrap());
    }
    let mut read = super::Histories::default();
    for n in 0..histories[0].len() {
        for (task, history) in tasks.iter().zip(&histories) {
            let position = history[n].task.as_ref().unwrap().position;
            let _ = read.past(&*fx.store, task, position).await.unwrap();
        }
    }
    assert_eq!(fx.store.shows.load(SeqCst), tasks.len());
}

/// The pages read ahead never take more memory than [`super::HISTORY_HELD`]: past it they are
/// let go, and each history's place is kept.
#[tokio::test]
async fn the_pages_of_histories_in_memory_are_bounded() {
    let mut fx = Fx::new().await;
    let size = 1 << 20;
    let count = super::HISTORY_HELD / size + 4;
    let mut tasks = Vec::new();
    for _ in 0..count {
        let task = fx.task().await;
        let ctx = fx.ctx("mac:orch");
        let edit = TaskPatch {
            body: Some("x".repeat(size)),
            ..TaskPatch::default()
        };
        let _ = fx
            .mem
            .edit_task(&ctx, &task, edit, EditGuard::RespectClaim, &rsp)
            .await
            .unwrap();
        tasks.push(task);
    }
    let mut read = super::Histories::default();
    for task in &tasks {
        // Up to its creation: the edit, a megabyte, is read ahead.
        let created = fx.mem.events(task).await.unwrap().remove(0);
        let position = created.task.unwrap().position;
        let _ = read.past(&*fx.store, task, position).await.unwrap();
        let held: usize = read
            .0
            .values()
            .flat_map(|r| &r.ahead)
            .map(super::weight)
            .sum();
        assert!((size..=super::HISTORY_HELD).contains(&held), "{held}");
    }
    assert_eq!(read.0.len(), count);
    assert!(read.0.values().all(|r| r.at.is_some()));
}

/// The notifier keeps a task's place in its history from one page of the feed to the next: an
/// event in a later page reads on from there, not from the history's start.
#[tokio::test]
async fn a_history_is_read_on_from_its_place_in_the_next_page_of_the_feed() {
    let mut fx = Fx::new().await;
    let cursor = Versionstamp::at(fx.clock.now()).unwrap();
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    let push = fx.state.config().push.webhook.clone();
    let pusher =
        crate::push::Pusher::new(push, "rex-agent".into(), crate::push::PUSH_TIMEOUT).unwrap();
    let mut notifier = super::Notifier::new(
        fx.state.clone(),
        Arc::new(pusher),
        fx.cursor_path(),
        super::Start::Cursor(cursor),
        Arc::new(schedule(1_000, &[1_000])),
    );
    for _ in 0..2 {
        fx.note("mac:orch", &task).await;
        notifier.read_page(fx.state.now()).await.unwrap();
    }
    assert_eq!(fx.inbox("mac:w1").await.len(), 2);
    let events = fx.mem.events(&task).await.unwrap();
    let first_note = events.iter().find(|e| e.verb == EventVerb::NoteAdded);
    let place = first_note.and_then(|e| e.task.as_ref()).map(|t| t.position);
    assert_eq!(
        *fx.store
            .shown_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        [None, place]
    );
}

/// The bound on the pages in memory is only as good as the estimate of what an event takes: it
/// counts the whole node of a map, a list's room and each short string's own allocation.
#[tokio::test]
async fn the_weight_of_an_event_counts_its_maps_lists_and_short_strings() {
    let mut fx = Fx::new().await;
    let task = fx.task().await;
    fx.note("mac:orch", &task).await;
    // A note: a map of two short strings.
    let mut event = fx.mem.events(&task).await.unwrap().pop().unwrap();
    assert_eq!(event.verb, EventVerb::NoteAdded);
    let note = super::weight(&event);
    assert!((950..1_300).contains(&note), "{note}");
    // A thousand short names: each its place in the list and an allocation of 32 bytes.
    let names: Vec<String> = (0..1_000).map(|n| format!("{n}.rs")).collect();
    event.after = Some(serde_json::json!({ "files": names }));
    let edit = super::weight(&event);
    assert!((64_000..66_000).contains(&edit), "{edit}");
}

/// Each term of the estimate is pinned to the byte, against what glibc takes (measured with a
/// counting allocator on `serde_json` 1's maps, read from text in key order): the event's four
/// short names, a key's own allocation, a map's node, and a map of more than 11 fields, which
/// has more than one leaf and an internal node, as a run's events have.
#[tokio::test]
async fn the_weight_of_an_event_counts_its_names_keys_and_large_maps_to_the_byte() {
    let mut fx = Fx::new().await;
    let task = fx.task().await;
    fx.note("mac:orch", &task).await;
    let mut event = fx.mem.events(&task).await.unwrap().pop().unwrap();
    event.before = None;
    event.after = None;
    // Itself and its four short names, 32 bytes each.
    let bare = size_of::<HistoryEntry>() + 4 * 32;
    assert_eq!(super::weight(&event), bare);
    // A map of `len` fields of numbers, read from text, its keys of 5 bytes.
    let map = |len: usize| {
        let fields: Vec<String> = (0..len).map(|n| format!("\"k{n:04}\":1")).collect();
        serde_json::from_str::<serde_json::Value>(&format!("{{{}}}", fields.join(","))).unwrap()
    };
    // (fields, what the map takes with its keys): a leaf of 640 bytes, an internal node of 736
    // and a key of 32; the leaves of an inserted map hold 6 fields each but the last.
    let maps = [
        (1, 640 + 32),
        (11, 640 + 11 * 32),
        (12, 2 * 640 + 736 + 12 * 32),
        (20, 3 * 640 + 736 + 20 * 32),
        (100, 14 * 640 + 3 * 736 + 100 * 32),
        (200, 28 * 640 + 5 * 736 + 200 * 32),
    ];
    for (len, bytes) in maps {
        event.after = Some(map(len));
        assert_eq!(super::weight(&event), bare + bytes, "{len} fields");
    }
    // Both sides of an event, and a map inside a map and a list.
    event.before = Some(map(20));
    event.after = Some(serde_json::json!({ "run": [map(12)] }));
    // The outer map: a leaf and the key "run"; the list of one: 48 bytes.
    let nested = 640 + 32 + 48 + 2 * 640 + 736 + 12 * 32;
    let before = 3 * 640 + 736 + 20 * 32;
    assert_eq!(super::weight(&event), bare + before + nested);
}

/// Through a backlog of several pages of the feed, what was read ahead of each history serves
/// the later pages, so each is read once; caught up, the pages are let go.
#[tokio::test]
async fn a_backlog_reads_each_history_once_and_lets_its_pages_go() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut fx = Fx::new().await;
    let cursor = Versionstamp::at(fx.clock.now()).unwrap();
    let mut claimed = Vec::new();
    for _ in 0..2 {
        let task = fx.task().await;
        let granted = fx.claim("mac:w1", &task).await;
        claimed.push((task, granted.token));
    }
    for _ in 0..super::PAGE.get() {
        for (task, _) in &claimed {
            fx.note("mac:orch", task).await;
        }
    }
    // Read ahead with the notes, and nothing the notifier asks the history about.
    for (task, token) in &claimed {
        let ctx = fx.ctx("mac:w1");
        let _ = fx.mem.release(&ctx, task, token, None, &rsp).await.unwrap();
    }
    let push = fx.state.config().push.webhook.clone();
    let pusher = crate::push::Pusher::new(push, "rex-agent".into(), crate::push::PUSH_TIMEOUT);
    let mut notifier = super::Notifier::new(
        fx.state.clone(),
        Arc::new(pusher.unwrap()),
        fx.cursor_path(),
        super::Start::Cursor(cursor),
        Arc::new(schedule(1_000, &[1_000])),
    );
    let mut pages = 0;
    loop {
        notifier.read_page(fx.state.now()).await.unwrap();
        pages += 1;
        if notifier.feed.catching_up().is_none() {
            break;
        }
    }
    assert!(pages > 2, "{pages}");
    assert_eq!(fx.store.shows.load(SeqCst), claimed.len());
    assert_eq!(notifier.histories.held(), 0);
}

/// How urgent an owed notice is comes from its source event. While that can't be read the push
/// waits, with no try counted: taken for normal, it would be filtered out and never go. `rex`
/// has no use for it, so nothing is read for one.
#[tokio::test]
async fn an_owed_push_waits_while_its_urgency_cant_be_read() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut fx = Fx::new().await;
    let task = fx.task().await;
    fx.seen("mac:w1").await;
    let hook: muster_core::WebhookName = "team".parse().unwrap();
    let hook = PushTarget::Webhook(hook);
    let ctx = fx.ctx("mac:w1");
    let _ = fx
        .mem
        .set_push(&ctx, Some(hook.clone()), &rsp)
        .await
        .unwrap();
    let ctx = fx.ctx("mac:orch");
    let request = BlockRequest {
        task: task.clone(),
        credential: Credential::NoToken,
        reason: "which?".into(),
        on: BlockedOn::Person,
    };
    let _ = fx.mem.block(&ctx, request, &rsp).await.unwrap();
    let blocked = fx.mem.events(&task).await.unwrap().pop().unwrap();
    assert_eq!(blocked.verb, EventVerb::Blocked);
    let notice = NewNotice {
        agent: agent("mac:w1"),
        kind: NoticeKind::Blocked,
        task: Some(task.clone()),
        event: Some(blocked.id.clone()),
        source: "ev-1".into(),
        created_at: fx.clock.now(),
        detail: None,
        health: None,
    };
    let notice = fx.mem.write_notices(vec![notice]).await.unwrap().remove(0);
    let number = notice.number.get();
    let mut config = config();
    // Nothing listens there: a push that isn't filtered out fails.
    let text = "bind = \"100.64.0.1:7070\"\nallowed_peers = [\"host-b\"]\n\
        machine_tokens = \"/tmp/m.toml\"\ndatabase_url = \"ws://127.0.0.1:8000\"\n\
        database_user = \"musterd\"\n[push.webhook.team]\nformat = \"ntfy\"\n\
        url = \"http://127.0.0.1:1/t\"\nmin_urgency = \"urgent\"\n";
    config.push = Config::parse(text, std::path::Path::new("musterd.toml"), None)
        .unwrap()
        .push;
    let pusher = crate::push::Pusher::new(
        config.push.webhook,
        "rex-agent".into(),
        crate::push::PUSH_TIMEOUT,
    );
    let pusher = Arc::new(pusher.unwrap());
    let push = async || {
        let batch = super::Load::Owed(vec![notice.clone()]);
        let (pusher, who, now) = (Arc::clone(&pusher), agent("mac:w1"), fx.clock.now());
        super::push_one(
            fx.state.clone(),
            pusher,
            who,
            batch,
            0,
            now,
            &schedule(1_000, &[1_000]),
        )
        .await
    };
    fx.store.failing_shows.store(true, SeqCst);
    assert!(!push().await);
    assert_eq!(fx.owed().await, [("mac:w1".to_owned(), number, 0)]);
    fx.store.failing_shows.store(false, SeqCst);
    assert!(!push().await);
    assert_eq!(
        fx.owed().await,
        [("mac:w1".to_owned(), number, 1)],
        "sent, as urgent"
    );

    let shows = fx.store.shows.load(SeqCst);
    let of = async |target: &PushTarget| {
        let twice = vec![notice.clone(), notice.clone()];
        let judged = super::judged(&*fx.store, target, twice).await.unwrap();
        judged.iter().map(|item| item.urgent).collect::<Vec<_>>()
    };
    assert_eq!(of(&PushTarget::Rex).await, [false, false]);
    assert_eq!(fx.store.shows.load(SeqCst), shows);
    assert_eq!(of(&hook).await, [true, true]);
    assert_eq!(fx.store.shows.load(SeqCst), shows + 1, "one read for both");
}

/// A read cut short isn't the feed's end: the notifier's next goes on past its last change
/// set. Taken for a short page it would read the overlap again, the same change sets at every
/// poll, and never get to the commits after them (GitHub #527).
#[tokio::test]
async fn the_notifier_goes_on_past_a_read_cut_short() {
    let mut fx = Fx::new().await;
    let start = Versionstamp::at(fx.clock.now()).unwrap();
    for _ in 0..3 {
        let _ = fx.task().await;
    }
    let newest = fx.mem.changes_since(start, super::PAGE).await.unwrap()[2].versionstamp;
    fx.store
        .cut_reads_at
        .store(1, std::sync::atomic::Ordering::SeqCst);
    let settings = fx.state.notices().settings();
    let pusher = crate::push::Pusher::new(
        std::collections::BTreeMap::new(),
        settings.rex_program,
        settings.push_timeout,
    )
    .unwrap();
    let mut notifier = super::Notifier::new(
        fx.state.clone(),
        Arc::new(pusher),
        fx.cursor_path(),
        super::Start::Cursor(start),
        Arc::new(crate::config::RetrySchedule::default()),
    );
    // The overlap before the cursor holds the two projects' commits too: one read each.
    for _ in 0..5 {
        notifier.read_page(fx.clock.now()).await.unwrap();
    }
    assert_eq!(notifier.feed.newest(), Some(newest));
}

// ---- What a change set costs (GitHub #260) --------------------------------------------

/// A notifier that starts at the fixture's clock and reads a page when a test says.
fn by_the_page(fx: &Fx) -> super::Notifier<Hooked> {
    let start = Versionstamp::at(fx.clock.now()).unwrap();
    let push = fx.state.config().push.webhook.clone();
    let pusher = crate::push::Pusher::new(push, "rex-agent".into(), crate::push::PUSH_TIMEOUT);
    super::Notifier::new(
        fx.state.clone(),
        Arc::new(pusher.unwrap()),
        fx.cursor_path(),
        super::Start::NoCursor {
            from: start,
            at: fx.clock.now(),
        },
        Arc::new(schedule(1_000, &[1_000])),
    )
}

/// Closes `task` with a report, which the commit keeps as a note too.
async fn close_with_report(fx: &mut Fx, who: &str, task: &TaskId, credential: Credential) {
    let ctx = fx.ctx(who);
    let request = CloseRequest {
        report: Some("merged".into()),
        ..Fx::close_request(task, credential)
    };
    let _ = fx.mem.close(&ctx, request, &rsp).await.unwrap();
}

/// A burst of creates and closes costs the store no read a change set when nobody would hear
/// what it says: not whether a task is ready, with no subscription to `ready` in its project,
/// nor who held a task closed with a report, which the close itself says. Read for each, a
/// seed of 185,000 writes left the last notice 25 minutes late.
#[tokio::test]
async fn a_burst_nobody_subscribes_to_reads_nothing_for_each_change_set() {
    let mut fx = Fx::new().await;
    fx.watch("mac:closed", None, &[NoticeKind::Closed]).await;
    fx.watch("mac:web", Some("web"), &[NoticeKind::Ready]).await;
    let mut notifier = by_the_page(&fx);
    for _ in 0..20 {
        let _ = fx.task().await;
    }
    notifier.read_page(fx.state.now()).await.unwrap();
    assert_eq!(fx.store.readiness().made, 0, "nobody hears `ready` in uwb");

    let mut fx = Fx::new().await;
    let mut notifier = by_the_page(&fx);
    for _ in 0..20 {
        let task = fx.task().await;
        close_with_report(&mut fx, "mac:orch", &task, Credential::Force).await;
    }
    notifier.read_page(fx.state.now()).await.unwrap();
    assert_eq!(fx.store.readiness().made, 0, "nobody hears `ready` at all");
    let shows = fx.store.shows.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(shows, 0, "the close says who held the task");
}

/// With a subscription to `ready`, a page's reads run [`super::READS`] change sets at once, and
/// its notices are still written in the feed's order, once each.
#[tokio::test]
async fn a_pages_readiness_is_read_together_and_told_in_order() {
    let mut fx = Fx::new().await;
    fx.watch("mac:orch", None, &[NoticeKind::Ready]).await;
    let mut notifier = by_the_page(&fx);
    let mut tasks = Vec::new();
    for _ in 0..30 {
        tasks.push(fx.task().await);
    }
    fx.store.readiness().delay = Duration::from_millis(20);
    notifier.read_page(fx.state.now()).await.unwrap();
    assert_eq!(fx.store.readiness().most_at_once, super::READS);
    let told = fx.inbox("mac:orch").await;
    let of: Vec<TaskId> = told.iter().filter_map(|n| n.task.clone()).collect();
    assert_eq!(of, tasks);
}

/// A read that fails stops the page at its change set, though others read with it answered:
/// those before it are told, those after it wait, and the next read tells them once, in order.
#[tokio::test]
async fn a_failed_read_of_readiness_stops_the_page_at_its_change_set() {
    let mut fx = Fx::new().await;
    fx.watch("mac:orch", None, &[NoticeKind::Ready]).await;
    let mut notifier = by_the_page(&fx);
    let mut tasks = Vec::new();
    for _ in 0..super::READS * 2 {
        tasks.push(fx.task().await);
    }
    let failing = super::READS + 3;
    fx.store.readiness().failing = Some(tasks[failing].clone());
    assert!(notifier.read_page(fx.state.now()).await.is_err());
    let of = async || -> Vec<TaskId> {
        let told = fx.inbox("mac:orch").await;
        told.into_iter().filter_map(|n| n.task).collect()
    };
    assert_eq!(of().await, tasks[..failing]);
    fx.store.readiness().failing = None;
    notifier.read_page(fx.state.now()).await.unwrap();
    assert_eq!(of().await, tasks);
}

/// The holder a commit's own events give a note is the one the task's whole history gives it,
/// whoever held the task and however it was closed.
#[tokio::test]
async fn a_notes_holder_from_its_commit_is_its_historys() {
    let mut fx = Fx::new().await;
    let start = Versionstamp::at(fx.clock.now()).unwrap();
    let unheld = fx.task().await;
    close_with_report(&mut fx, "mac:orch", &unheld, Credential::Force).await;
    let released = fx.task().await;
    let granted = fx.claim("mac:w1", &released).await;
    fx.note("mac:orch", &released).await;
    let ctx = fx.ctx("mac:w1");
    let _ = fx
        .mem
        .release(&ctx, &released, &granted.token, None, &rsp)
        .await
        .unwrap();
    fx.note("mac:orch", &released).await;
    close_with_report(&mut fx, "mac:orch", &released, Credential::Force).await;
    let forced = fx.task().await;
    let _ = fx.claim("mac:w2", &forced).await;
    close_with_report(&mut fx, "mac:orch", &forced, Credential::Force).await;
    let own = fx.task().await;
    let granted = fx.claim("mac:w3", &own).await;
    close_with_report(&mut fx, "mac:w3", &own, Credential::Token(granted.token)).await;

    let mut holders = Vec::new();
    for set in fx.mem.changes_since(start, super::PAGE).await.unwrap() {
        for entry in set
            .entries
            .iter()
            .filter(|e| e.verb == EventVerb::NoteAdded)
        {
            let about = entry.task.as_ref().unwrap();
            let mut read = super::Histories::default();
            let found = super::commit_holder(&*fx.mem, &mut read, &set, about)
                .await
                .unwrap();
            // The commit's own first event names the holder it found, else the history before.
            let mut before = muster_core::Past::default();
            for event in fx.mem.events(&about.id).await.unwrap() {
                if event.task.as_ref().unwrap().position.task_rev < about.position.task_rev {
                    before.then(&event);
                }
            }
            assert_eq!(found, before.holder, "{about:?}");
            holders.push(found.map(|agent| agent.to_string()));
        }
    }
    let of = |who: &str| Some(who.to_owned());
    assert_eq!(
        holders,
        [None, of("mac:w1"), None, None, of("mac:w2"), of("mac:w3")]
    );
}

/// Of a commit's events that set or end the claim, the last one before the note decides its
/// holder. One after the note says nothing of it, so the history is read. No commit writes
/// either order today: the change sets are made up.
#[tokio::test]
async fn a_notes_holder_is_from_the_last_event_before_it() {
    let mut fx = Fx::new().await;
    let start = Versionstamp::at(fx.clock.now()).unwrap();
    let task = fx.task().await;
    let _ = fx.claim("mac:w1", &task).await;
    fx.note("mac:orch", &task).await;
    let mut sets = fx.mem.changes_since(start, super::PAGE).await.unwrap();
    let noted = sets.pop().unwrap();
    let note = noted.entries[0].clone();
    assert_eq!(note.verb, EventVerb::NoteAdded);
    let at = |verb: EventVerb, seq: u16, after: serde_json::Value| {
        let mut entry = note.clone();
        entry.verb = verb;
        entry.before = None;
        entry.after = Some(after);
        entry.task.as_mut().unwrap().position.seq = seq;
        entry
    };
    let holder = async |entries: Vec<HistoryEntry>, seq: u16| {
        let set = ChangeSet {
            entries,
            ..noted.clone()
        };
        let mut about = note.task.clone().unwrap();
        about.position.seq = seq;
        let mut read = super::Histories::default();
        super::commit_holder(&*fx.mem, &mut read, &set, &about)
            .await
            .unwrap()
    };
    let by = |who: &str| serde_json::json!({"claim": {"agent": who}});
    let open = serde_json::json!({"status": "open"});
    let blocked = at(EventVerb::Blocked, 0, open.clone());
    let claimed = at(EventVerb::Claimed, 1, by("mac:w2"));
    let last = holder(
        vec![blocked, claimed, at(EventVerb::NoteAdded, 2, open.clone())],
        2,
    );
    assert_eq!(last.await, Some(agent("mac:w2")));
    let closed = at(EventVerb::Closed, 1, open);
    let history = holder(vec![note.clone(), closed], 0).await;
    assert_eq!(history, Some(agent("mac:w1")), "the history's");
}

/// A close in one project leaves a task of another project ready, and only a subscription
/// to that other project hears it, so the readiness is read for it.
#[tokio::test]
async fn a_close_tells_another_projects_subscriber() {
    let mut fx = Fx::new().await;
    fx.watch("mac:web", Some("web"), &[NoticeKind::Ready]).await;
    let mut notifier = by_the_page(&fx);
    let waiting = fx.task_in("web", TaskKind::Task, &[], None).await;
    let blocker = fx.task_in("uwb", TaskKind::Task, &[&waiting], None).await;
    notifier.read_page(fx.state.now()).await.unwrap();
    assert!(fx.inbox("mac:web").await.is_empty(), "blocked when read");
    fx.close("mac:orch", &blocker, Credential::Force).await;
    notifier.read_page(fx.state.now()).await.unwrap();
    let told = fx.inbox("mac:web").await;
    assert_eq!(kinds(&told), [(NoticeKind::Ready, waiting.to_string())]);
}

/// Whether a run's move left its task ready is read only for a subscription to `ready` in the
/// task's project: without one, the task itself is the only read of a task or its links.
#[tokio::test]
async fn a_runs_move_reads_readiness_only_for_who_hears_it() {
    for (project, reads) in [("web", 1), ("uwb", 3)] {
        let mut fx = Fx::new().await;
        fx.watch("mac:reader", Some(project), &[NoticeKind::Ready])
            .await;
        let _ = fx.task().await;
        let now = fx.clock.now();
        let subscriptions = fx.mem.subscriptions(now).await.unwrap();
        let sets = fx.mem.changes_since(Versionstamp::ZERO, super::PAGE).await;
        let mut set = sets.unwrap().pop().unwrap();
        let entry = &mut set.entries[0];
        entry.verb = EventVerb::StepPassed;
        entry.before = Some(serde_json::json!({"step": "build", "round": 1}));
        entry.after = Some(serde_json::json!({"step": "ci", "round": 1, "ended": null}));
        let mut read = super::Histories::default();
        let entry = &set.entries[0];
        let of_run =
            super::run_event_notices(&*fx.store, &mut read, &set, entry, &subscriptions, now);
        let _ = of_run.await.unwrap();
        assert_eq!(fx.store.readiness().made, reads, "subscribed in {project}");
    }
}
