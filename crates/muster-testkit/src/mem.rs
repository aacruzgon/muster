//! `MemStore`, an in-memory [`Store`] that follows the core's rules, idempotent replay
//! included, so the server and CLI lanes can start before the real store lands (roadmap
//! T0).
//!
//! # What it is, and isn't
//!
//! Every call is one atomic step behind one [`Mutex`]: a write works on a copy of the
//! state and replaces the state only when it succeeds, so a refused write leaves nothing
//! behind; `expire_all` ends every claim in one step, which the SurrealDB store does a task
//! at a time. Every state change goes through
//! `muster-core`'s decisions ([`decide_claim`], [`decide_renewal`],
//! [`decide_holder_action`], [`decide_edit`], [`decide_expiry`], [`decide_expire_all`],
//! [`assess`] and [`transition`]); the store holds no lifecycle rule of its own, so it
//! agrees with the SurrealDB store by construction.
//!
//! It proves nothing about atomicity under real concurrency: calls never overlap, so
//! there are no commit conflicts, no [`StoreError::Busy`] and no write skew to test
//! (docs/testing.md). That is T2's job, against SurrealDB.
//!
//! Its search approximates SurrealDB's `words` analyzer and its summed BM25 ranking, as
//! the trait allows ([`Store::search`]): a task is a hit when every word appears
//! somewhere in it (title, body or a note), as there, and hits are ranked by a score of
//! its own summed over the words. A test against it may rely on which tasks match and on
//! where each matched, never on the order of hits beyond ties by id, on scores or on
//! stems.
//!
//! # Time
//!
//! The store reads no clock for a task's facts: every call carries its own `now`
//! ([`WriteContext::now`], the reaper's `now`). The [`MemClock`] it is given supplies the
//! change feed's versionstamps (the wall clock, as in SurrealDB, kept strictly increasing)
//! and `retire_agents`' time, and tests share it with the code under test.
//!
//! # What the store records
//!
//! - A commit that records an event about a task writes the task and bumps its `rev`,
//!   once per commit, and each event stores that `rev` as `task_rev`, with `task_seq`
//!   counting the commit's events about the task from 0.
//! - A lease extended bumps `rev` and writes no event, as the docs say; a task whose
//!   dependants or children are bumped gets a new `rev` and no event.
//! - A link or unlink writes its event about each end.
//! - Events `musterd` makes itself (the reaper's expiry, `expire-all`) have the actor
//!   `reaper` or `admin` and the machine `musterd` ([`MemStore::event_machine`]); a
//!   takeover's `expired` event is the claimer's.
//! - A close with a report also keeps it as a `report` note, in the same commit, so it
//!   outlives a reopen (docs/lifecycle.md); `release`'s note has the kind its request
//!   names, and `reopen`'s reason is a `progress` note.
//! - No event carries a claim token, and no stored response does but a claim's: the
//!   claimer's answer holds its token, so a repeat of the claim gets it back
//!   (docs/data-model.md).

mod roadmap;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use core::num::{NonZeroU32, NonZeroU64};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Action, Actor, Agent, AgentId, Blocked, BlockedOn, Claim, ClaimDecision, ClaimEpoch, ClaimMode,
    ClaimToken, Closure, Credential, EventId, EventTask, EventVerb, ExpiryDecision, HistoryEntry,
    HistoryPosition, HolderAction, HolderDecision, IdError, IdempotencyKey, LastClaim, Lease,
    LeaseLost, LeasePolicy, Link, LinkKind, Machine, MachineReading, MachineSample, NewNotice,
    Note, NoteKind, NoteSource, Notice, NoticeKind, NoticeNumber, Outcome, ParentChange, PlanEvent,
    PlanHistory, Project, ProjectKey, ProjectName, PushTarget, Readiness, ReadinessFacts,
    RenewDecision, RenewMode, Repeat, RepoMatch, Revision, SearchField, SearchText, Status,
    Subscription, SystemActor, Task, TaskId, TaskKind, TaskParts, TaskRecord, TaskState,
    Versionstamp, assess, decide_claim, decide_edit, decide_expire_all, decide_expiry,
    decide_holder_action, decide_renewal, granted_lease, transition,
};
use muster_store::{
    AgentReport, AgentScope, ArchivableEvents, BlockRequest, ChangeSet, ClaimGranted, ClaimRequest,
    ClaimTarget, CloseRequest, DatabaseStatus, EditGuard, Existing, ExpiredLease, ExportPage,
    ExportPages, ExportScope, HistoryRequest, Inbox, InboxQuery, Missing, NewNote, NewTask, Owing,
    PendingPush, ProcedureKey, ProcedureVersion, PushBacklog, PushSettled, ReadyQuery, Renewed,
    Respond, SchemaVersion, SearchHit, ShowRequest, Store, StoreError, StoreResult, StoredResponse,
    TaskFilter, TaskPatch, TaskSnapshot, UNREAD_COUNTED, UnreadInbox, WriteContext, Written,
    event_archive_cutoff, history_cut, standing_events, within_bytes,
};
use serde_json::{Map, Value, json};

/// The most commits one [`Store::changes_since`] returns, as its documentation says.
const MAX_CHANGES: u32 = 1000;

/// A clock the tests control, shared by every clone. [`MemStore`] reads it for the
/// change feed's versionstamps; a test sets or advances it and passes its `now` to the
/// calls it makes, so expiry happens when the test says.
#[derive(Debug, Clone)]
pub struct MemClock(Arc<Mutex<Timestamp>>);

impl MemClock {
    /// A clock showing `start`.
    pub fn new(start: Timestamp) -> Self {
        Self(Arc::new(Mutex::new(start)))
    }

    /// The time it shows.
    pub fn now(&self) -> Timestamp {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Shows `to` from now on, earlier times included.
    pub fn set(&self, to: Timestamp) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = to;
    }

    /// Moves the clock by `by` and returns the new time.
    ///
    /// # Errors
    /// When the result is outside the range of [`Timestamp`]; the clock keeps its time.
    pub fn advance(&self, by: SignedDuration) -> Result<Timestamp, jiff::Error> {
        let mut now = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *now = now.checked_add(by)?;
        Ok(*now)
    }
}

/// What can't happen in a store this size, reported as the database failing rather than
/// papered over: a counter that ran out, or an id the store made and its own type refused.
#[derive(Debug, thiserror::Error)]
enum Internal {
    #[error("{0} ran out")]
    Exhausted(&'static str),
    #[error("a generated id was refused")]
    BadId(#[from] IdError),
    #[error("a stored record doesn't decode")]
    BadRecord(#[source] serde_json::Error),
    #[error("a planted record names no task id")]
    PlantedId,
    #[error("a planted record's {0} is one the schema would refuse")]
    PlantedField(&'static str),
}

impl From<Internal> for StoreError {
    fn from(e: Internal) -> Self {
        Self::Unavailable(Box::new(e))
    }
}

fn not_found_task(id: &TaskId) -> StoreError {
    StoreError::NotFound(Missing::Task(id.clone()))
}

/// What the policy a request's own lease makes: the lease asked for, the rest as
/// configured by default.
fn policy(lease: Lease) -> LeasePolicy {
    LeasePolicy {
        lease: lease.get(),
        ..LeasePolicy::default()
    }
}

/// An event with the machine whose token made it: [`HistoryEntry`] has no machine, the
/// `event` table does.
#[derive(Debug, Clone)]
struct StoredEvent {
    entry: HistoryEntry,
    machine: Machine,
}

/// The page `page` asks for of a task's `entries`, in commit order, cut as every store cuts it
/// ([`history_cut`]).
fn history_page<T>(
    mut entries: Vec<(HistoryPosition, T)>,
    page: HistoryRequest,
    bytes: NonZeroU64,
    size: fn(&T) -> u64,
) -> (Vec<T>, Option<HistoryPosition>) {
    entries.retain(|(at, _)| page.after.is_none_or(|after| *at > after));
    let sizes: Vec<_> = entries.iter().map(|(at, e)| (*at, size(e))).collect();
    let (keep, next) = history_cut(&sizes, page.limit, bytes);
    (
        entries.into_iter().take(keep).map(|(_, e)| e).collect(),
        next,
    )
}

/// A note with its `note_added` event's place in the task's history, and the order it
/// was written in, which stands in for SurrealDB's random note id as the last key.
#[derive(Debug, Clone)]
struct StoredNote {
    note: Note,
    place: HistoryPosition,
    seq: u64,
}

/// The error the SurrealDB store gives for a task record `muster-core` refuses: a row that
/// doesn't decode is [`StoreError::Unavailable`], one that breaks an invariant
/// [`StoreError::Invariant`].
fn fault(record: &Value) -> StoreError {
    match serde_json::from_value::<TaskRecord>(record.clone()) {
        Err(e) => Internal::BadRecord(e).into(),
        Ok(r) => match Task::try_from(r) {
            Err(v) => StoreError::Invariant(v),
            // `plant_record` stores a record that converts as the task it is.
            Ok(_) => Internal::Exhausted("planted faults").into(),
        },
    }
}

/// Whether a filter of `tasks` keeps a planted record, read from its stored fields as the
/// SurrealDB store's `WHERE` reads them, before the row is decoded.
fn raw_kept(filter: &TaskFilter, id: &TaskId, record: &Value) -> bool {
    let text = |v: &Value| v.as_str().map(str::to_owned);
    let status = text(&record["status"]);
    let labels: BTreeSet<String> = record["labels"]
        .as_array()
        .map(|a| a.iter().filter_map(text).collect())
        .unwrap_or_default();
    let holder = text(&record["claim"]["agent"]);
    filter.project.as_ref().is_none_or(|p| id.project == *p)
        && (filter.statuses.is_empty()
            || filter
                .statuses
                .iter()
                .any(|s| status.as_deref() == Some(&*s.to_string())))
        && filter.labels.is_subset(&labels)
        && filter
            .claimed_by
            .as_ref()
            .is_none_or(|a| holder.as_deref() == Some(&*a.to_string()))
}

/// The `request:[agent, key]` record.
#[derive(Debug, Clone)]
struct RequestRecord {
    hash: muster_store::RequestHash,
    response: StoredResponse,
    created_at: Timestamp,
}

#[derive(Debug, Clone)]
struct State {
    projects: BTreeMap<ProjectKey, Project>,
    /// The definitions an import brought: this store runs no procedures of its own.
    procedures: BTreeMap<ProcedureKey, ProcedureVersion>,
    tasks: BTreeMap<TaskId, Task>,
    /// Records `muster-core` refuses, stored over the task their id names
    /// ([`MemStore::plant_record`]).
    planted: BTreeMap<TaskId, Value>,
    links: Vec<Link>,
    notes: Vec<StoredNote>,
    events: Vec<StoredEvent>,
    feed: Vec<ChangeSet>,
    /// The latest [`Store::purge_feed_copies`]'s cut-off: this feed has no copies to delete.
    copies_purged_before: Option<Timestamp>,
    requests: BTreeMap<(AgentId, IdempotencyKey), RequestRecord>,
    subscriptions: BTreeMap<(AgentId, Option<ProjectKey>), Subscription>,
    agents: BTreeMap<AgentId, Agent>,
    /// The inboxes, `notice:[agent, number]`: one agent's is one key range, in number order.
    notices: BTreeMap<(AgentId, NoticeNumber), Notice>,
    /// `counter:notices`: the next notice's number.
    next_notice: NoticeNumber,
    /// Each agent's read position, `agent.inbox_read`; nothing read when absent.
    inbox_read: BTreeMap<AgentId, NoticeNumber>,
    /// Each agent's push target, `agent.push`; none when absent.
    push: BTreeMap<AgentId, PushTarget>,
    /// The notices owed a push, `notice.push_pending`, with their `push_tries`.
    push_owed: BTreeMap<(AgentId, NoticeNumber), u32>,
    /// The notices whose push was given up, `notice.push_gave_up`.
    push_gave_up: BTreeMap<(AgentId, NoticeNumber), Timestamp>,
    /// `machine_sample:[machine, at]`: one machine's samples are one key range, in time
    /// order.
    machine_samples: BTreeMap<(Machine, Timestamp), MachineReading>,
    next_event: u64,
    last_stamp: Option<Versionstamp>,
    rng: fastrand::Rng,
}

impl State {
    fn new(seed: u64) -> Self {
        Self {
            projects: BTreeMap::new(),
            procedures: BTreeMap::new(),
            tasks: BTreeMap::new(),
            planted: BTreeMap::new(),
            links: Vec::new(),
            notes: Vec::new(),
            events: Vec::new(),
            feed: Vec::new(),
            copies_purged_before: None,
            requests: BTreeMap::new(),
            subscriptions: BTreeMap::new(),
            agents: BTreeMap::new(),
            notices: BTreeMap::new(),
            next_notice: NoticeNumber::FIRST,
            inbox_read: BTreeMap::new(),
            push: BTreeMap::new(),
            push_owed: BTreeMap::new(),
            push_gave_up: BTreeMap::new(),
            machine_samples: BTreeMap::new(),
            next_event: 0,
            last_stamp: None,
            rng: fastrand::Rng::with_seed(seed),
        }
    }

    /// Refuses a project that doesn't exist, for a read that names one (the trait's
    /// "Reads of a project").
    fn known(&self, project: Option<&ProjectKey>) -> StoreResult<()> {
        match project {
            Some(p) if !self.projects.contains_key(p) => {
                Err(StoreError::NotFound(Missing::Project(p.clone())))
            }
            _ => Ok(()),
        }
    }

    /// The tasks that `from` has an edge of `kind` to.
    fn targets(&self, kind: LinkKind, from: &TaskId) -> Vec<TaskId> {
        self.links
            .iter()
            .filter(|l| l.kind() == kind && l.from() == from)
            .map(|l| l.to().clone())
            .collect()
    }

    /// The task's parent, if it has one.
    fn parent(&self, id: &TaskId) -> Option<&TaskId> {
        self.links
            .iter()
            .find(|l| l.kind() == LinkKind::ParentOf && l.to() == id)
            .map(Link::from)
    }

    /// Whether following edges of `kind` from `start` reaches `goal`.
    fn reaches(&self, kind: LinkKind, start: &TaskId, goal: &TaskId) -> bool {
        let mut seen = BTreeSet::new();
        let mut stack = vec![start.clone()];
        while let Some(at) = stack.pop() {
            if at == *goal {
                return true;
            }
            if seen.insert(at.clone()) {
                stack.extend(self.targets(kind, &at));
            }
        }
        false
    }

    /// The status of every task that blocks `id`.
    fn blocker_statuses(&self, id: &TaskId) -> Vec<Status> {
        self.links
            .iter()
            .filter(|l| l.kind() == LinkKind::Blocks && l.to() == id)
            .filter_map(|l| self.status_of(l.from()))
            .collect()
    }

    /// A task's status as stored, a planted record's included: `plant_record` refuses a
    /// status the schema wouldn't store, so it always decodes.
    fn status_of(&self, id: &TaskId) -> Option<Status> {
        match self.planted.get(id) {
            Some(record) => serde_json::from_value(record["status"].clone()).ok(),
            None => self.tasks.get(id).map(Task::status),
        }
    }

    /// The task, or the error its planted record reads as.
    fn read_task(&self, id: &TaskId) -> StoreResult<&Task> {
        if let Some(record) = self.planted.get(id) {
            return Err(fault(record));
        }
        self.tasks.get(id).ok_or_else(|| not_found_task(id))
    }

    /// The edges with an end within `depth` hops of `id`, each once, in order of kind, then
    /// `from`, then `to`.
    fn links_around(&self, id: &TaskId, depth: NonZeroU32) -> Vec<Link> {
        let mut seen = BTreeSet::from([id.clone()]);
        let mut frontier = vec![id.clone()];
        let mut found = BTreeMap::new();
        for _ in 0..depth.get() {
            let mut next = Vec::new();
            for link in &self.links {
                for end in [link.from(), link.to()] {
                    if frontier.contains(end) {
                        found.insert(
                            (link.kind(), link.from().clone(), link.to().clone()),
                            link.clone(),
                        );
                        for other in [link.from(), link.to()] {
                            if seen.insert(other.clone()) {
                                next.push(other.clone());
                            }
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        found.into_values().collect()
    }

    /// A task's notes in commit order: by their `note_added` event's place, then the order
    /// they were written in (SurrealDB's `ORDER BY task_rev, task_seq, id`).
    fn notes_of(&self, id: &TaskId) -> Vec<Note> {
        self.places_of(id)
            .into_iter()
            .map(|(_, note)| note)
            .collect()
    }

    /// [`State::notes_of`], each note with its place in the task's history.
    fn places_of(&self, id: &TaskId) -> Vec<(HistoryPosition, Note)> {
        let mut found: Vec<&StoredNote> =
            self.notes.iter().filter(|n| n.note.task == *id).collect();
        found.sort_by_key(|n| (n.place, n.seq));
        found
            .into_iter()
            .map(|n| (n.place, n.note.clone()))
            .collect()
    }

    /// A task's events in commit order.
    fn events_of(&self, id: &TaskId) -> Vec<HistoryEntry> {
        let mut found: Vec<HistoryEntry> = self
            .events
            .iter()
            .filter(|e| e.entry.task.as_ref().is_some_and(|t| t.id == *id))
            .map(|e| e.entry.clone())
            .collect();
        found.sort_by_key(|e| e.task.as_ref().map(|t| t.position));
        found
    }

    /// The deferral of `id`'s parent, if it has one.
    fn parent_defer_until(&self, id: &TaskId) -> Option<Timestamp> {
        self.parent(id)
            .and_then(|p| self.tasks.get(p))
            .and_then(|p| p.defer_until)
    }

    /// [`assess`] over the facts a store reads in one snapshot.
    fn readiness(&self, task: &Task, now: Timestamp) -> Readiness {
        assess(&self.facts(task, &self.blocker_statuses(&task.id), now))
    }

    fn facts<'a>(
        &self,
        task: &'a Task,
        blockers: &'a [Status],
        now: Timestamp,
    ) -> ReadinessFacts<'a> {
        ReadinessFacts {
            run_step: None,
            spawn_round: muster_core::SpawnRound::None,
            status: task.status(),
            kind: task.kind,
            claim: task.claim(),
            blocker_statuses: blockers,
            defer_until: task.defer_until,
            parent_defer_until: self.parent_defer_until(&task.id),
            now,
        }
    }

    /// The tasks a query's filters keep that can be claimed at `now`, by priority, then
    /// age (then id, so ties are stable).
    fn ready(&self, query: &ReadyQuery, now: Timestamp) -> Vec<&Task> {
        let mut found: Vec<&Task> = self
            .tasks
            .values()
            .filter(|t| query.project.as_ref().is_none_or(|p| t.id.project == *p))
            .filter(|t| query.labels.is_subset(&t.labels))
            // A planted record is never handed out (`NotReady::Inconsistent`); the rest of
            // the list stands, as the trait says.
            .filter(|t| !self.planted.contains_key(&t.id))
            .filter(|t| matches!(self.readiness(t, now), Readiness::Ready(_)))
            .collect();
        found.sort_by(|a, b| {
            (a.priority, a.created_at, &a.id).cmp(&(b.priority, b.created_at, &b.id))
        });
        found
    }
}

/// One end of a link.
type LinkEnd = fn(&Link) -> &TaskId;

/// The reads of [`muster_store::project_graph`] over one state, with display statuses at `now`.
struct ProjectReads<'a> {
    state: &'a State,
    project: &'a ProjectKey,
    now: Timestamp,
}

impl ProjectReads<'_> {
    /// The task as a graph says it, or the error its planted record reads as.
    fn judged(
        &self,
        id: &TaskId,
    ) -> StoreResult<(muster_store::DependencyTask, muster_core::DisplayStatus)> {
        let task = self.state.read_task(id)?;
        let blocked_on = task.state().blocked().map(|b| b.on);
        let blockers = self.state.blocker_statuses(id);
        let facts = self.state.facts(task, &blockers, self.now);
        let of = muster_store::DependencyTask {
            id: task.id.clone(),
            title: task.title.clone(),
            kind: task.kind,
            status: task.status(),
            claimed_by: task.claim().map(|c| c.agent.clone()),
            blocked_on,
        };
        Ok((of, muster_core::DisplayStatus::of(&facts, blocked_on)))
    }

    /// The links of one kind with the end `at` picks among `ids`, by from and to.
    fn at(&self, kind: LinkKind, ids: &BTreeSet<TaskId>, at: LinkEnd) -> Vec<Link> {
        let mut found: Vec<Link> = self
            .state
            .links
            .iter()
            .filter(|l| l.kind() == kind && ids.contains(at(l)))
            .cloned()
            .collect();
        found.sort_by(|a, b| (a.from(), a.to()).cmp(&(b.from(), b.to())));
        found
    }

    /// The `blocks` links of `ids`, each with the task at its other end.
    fn neighbours(
        &self,
        ids: &BTreeSet<TaskId>,
        direction: muster_store::Direction,
    ) -> StoreResult<Vec<(Link, &Task)>> {
        let (here, other): (LinkEnd, LinkEnd) = match direction {
            muster_store::Direction::Arriving => (Link::to, Link::from),
            muster_store::Direction::Leaving => (Link::from, Link::to),
        };
        let mut links = self.at(LinkKind::Blocks, ids, here);
        links.sort_by(|a, b| (here(a), other(a)).cmp(&(here(b), other(b))));
        links
            .into_iter()
            .map(|link| {
                let end = self.state.read_task(other(&link))?;
                Ok((link, end))
            })
            .collect()
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "a trait whose other implementation awaits its database"
)]
impl muster_store::ProjectGraphReads for ProjectReads<'_> {
    type Error = StoreError;

    async fn open_tasks(&self, limit: usize) -> StoreResult<muster_store::JudgedTasks> {
        let mut found: Vec<&Task> = self
            .state
            .tasks
            .values()
            .filter(|t| t.id.project == *self.project && t.status() != Status::Closed)
            .collect();
        let place = |status| match status {
            Status::InProgress => 0,
            Status::Blocked => 1,
            _ => 2,
        };
        found.sort_by_key(|t| (place(t.status()), t.priority, t.created_at, t.id.clone()));
        let tasks = found
            .into_iter()
            .take(limit)
            .map(|t| self.judged(&t.id))
            .collect::<StoreResult<_>>()?;
        Ok(muster_store::JudgedTasks { tasks, cut: false })
    }

    fn time_is_up(&self) -> bool {
        false
    }

    fn counting_time_is_up(&self) -> bool {
        false
    }

    /// Nothing here takes long enough to be read in parts, or not to be read.
    async fn link_counts(
        &self,
        _: &BTreeSet<TaskId>,
    ) -> StoreResult<BTreeMap<TaskId, muster_store::LinkCounts>> {
        Ok(BTreeMap::new())
    }

    async fn open_neighbours(
        &self,
        ids: &BTreeSet<TaskId>,
        direction: muster_store::Direction,
        limit: usize,
    ) -> StoreResult<Vec<Link>> {
        let mut found = Vec::new();
        for (link, end) in self.neighbours(ids, direction)? {
            if end.status() != Status::Closed {
                found.push(link);
            }
        }
        found.truncate(limit);
        Ok(found)
    }

    async fn closed_neighbours(
        &self,
        ids: &BTreeSet<TaskId>,
        direction: muster_store::Direction,
        limit: usize,
    ) -> StoreResult<Vec<(Link, Timestamp)>> {
        let mut found = Vec::new();
        for (link, end) in self.neighbours(ids, direction)? {
            if end.status() == Status::Closed {
                found.push((link, end.updated_at));
            }
        }
        found.truncate(limit);
        Ok(found)
    }

    async fn parents(&self, ids: &BTreeSet<TaskId>) -> StoreResult<Vec<Link>> {
        Ok(self.at(LinkKind::ParentOf, ids, Link::to))
    }

    async fn subtask_totals(&self, ids: &BTreeSet<TaskId>) -> StoreResult<Vec<(TaskId, usize)>> {
        let mut totals = BTreeMap::new();
        for link in self.at(LinkKind::ParentOf, ids, Link::from) {
            *totals.entry(link.from().clone()).or_default() += 1;
        }
        Ok(totals.into_iter().collect())
    }

    async fn subtasks(&self, ids: &BTreeSet<TaskId>) -> StoreResult<Vec<muster_store::Subtask>> {
        self.at(LinkKind::ParentOf, ids, Link::from)
            .iter()
            .map(|link| {
                let task = self.state.read_task(link.to())?;
                Ok(muster_store::Subtask {
                    parent: link.from().clone(),
                    task: task.id.clone(),
                    epic: task.kind == TaskKind::Epic,
                    closed: task.status() == Status::Closed,
                })
            })
            .collect()
    }

    async fn tasks(&self, ids: &BTreeSet<TaskId>) -> StoreResult<muster_store::JudgedTasks> {
        let tasks = ids
            .iter()
            .map(|id| self.judged(id))
            .collect::<StoreResult<_>>()?;
        Ok(muster_store::JudgedTasks { tasks, cut: false })
    }
}

/// An in-memory [`Store`]; see the [module documentation](self).
#[derive(Debug)]
pub struct MemStore {
    state: Mutex<State>,
    clock: MemClock,
}

impl MemStore {
    /// An empty store whose change feed follows `clock`.
    pub fn new(clock: MemClock) -> Self {
        Self::with_seed(clock, 0x4d55_5354_4552)
    }

    /// An empty store whose claim tokens come from `seed`, so a failing test replays.
    pub fn with_seed(clock: MemClock, seed: u64) -> Self {
        Self {
            state: Mutex::new(State::new(seed)),
            clock,
        }
    }

    /// The clock the store was given.
    pub const fn clock(&self) -> &MemClock {
        &self.clock
    }

    /// The machine that made an event: the agent's machine, or `musterd` for the
    /// reaper's and `expire-all`'s events. [`HistoryEntry`] doesn't carry it.
    pub fn event_machine(&self, id: &EventId) -> Option<Machine> {
        self.lock()
            .events
            .iter()
            .find(|e| e.entry.id == *id)
            .map(|e| e.machine.clone())
    }

    /// An agent as `touch_agent` recorded it.
    pub fn agent(&self, id: &AgentId) -> Option<Agent> {
        self.lock().agents.get(id).cloned()
    }

    /// Stores `record`, the flat JSON of a task ([`TaskRecord`]), over the task its `id`
    /// names, unchecked, as a bug or a hand edit could leave it in the database. A record
    /// that `muster-core` accepts simply replaces the task. One it refuses is read as the
    /// SurrealDB store reads it (the trait's "Records that break a rule"): `task`, `tasks`,
    /// `show` and any write that reads it fail, with [`StoreError::Unavailable`] for a
    /// record that doesn't decode and [`StoreError::Invariant`] for one that breaks an
    /// invariant; `ready` skips it; it blocks its dependants by its stored status; and a
    /// write that only bumps its `rev` bumps it where it lies.
    ///
    /// Only what the SurrealDB schema would store can be planted: `status` must be a status
    /// and `rev` a revision, since the schema's types refuse anything else there (and fill an
    /// absent status with `open`), so a test can't pass here on a record SurrealDB could
    /// never hold.
    ///
    /// # Errors
    /// [`StoreError::NotFound`] when the task doesn't exist, [`StoreError::Unavailable`]
    /// when the record has no task id, or a `status` or `rev` the schema would refuse.
    pub fn plant_record(&self, record: Value) -> StoreResult<()> {
        let id: TaskId = record["id"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or(Internal::PlantedId)?;
        let mut st = self.lock();
        if !st.tasks.contains_key(&id) {
            return Err(not_found_task(&id));
        }
        if serde_json::from_value::<Status>(record["status"].clone()).is_err() {
            return Err(Internal::PlantedField("status").into());
        }
        if serde_json::from_value::<Revision>(record["rev"].clone()).is_err() {
            return Err(Internal::PlantedField("rev").into());
        }
        match serde_json::from_value::<TaskRecord>(record.clone()).map(Task::try_from) {
            Ok(Ok(task)) => {
                st.planted.remove(&id);
                st.tasks.insert(id, task);
            }
            _ => {
                st.planted.insert(id, record);
            }
        }
        Ok(())
    }

    /// How many idempotency records are kept.
    pub fn request_count(&self) -> usize {
        self.lock().requests.len()
    }

    /// The cut-off the latest [`Store::purge_feed_copies`] was given; `None` before the first.
    pub fn copies_purged_before(&self) -> Option<Timestamp> {
        self.lock().copies_purged_before
    }

    /// Writes notices as the notifier's write does ([`Store::write_notices`]), for a test
    /// with no runtime of its own, such as the CLI's: `MemStore` answers at once.
    ///
    /// # Panics
    /// When the write is refused.
    pub fn deliver(&self, notices: Vec<NewNotice>) -> Vec<Notice> {
        let mut write = core::pin::pin!(self.write_notices(notices));
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        match core::future::Future::poll(write.as_mut(), &mut cx) {
            core::task::Poll::Ready(written) => written.expect("the notices are written"),
            core::task::Poll::Pending => unreachable!("MemStore answers at once"),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic inside a write leaves the state as it was: writes work on a copy.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One idempotent write (docs/concurrency.md, "Retries and timeouts"): a repeat of
    /// a stored key answers from its record, and a new one runs `op` on a copy of the
    /// state, stores the response beside the write, and keeps the copy only if `op`
    /// succeeded.
    fn write<T>(
        &self,
        ctx: &WriteContext,
        respond: Respond<'_, T>,
        op: impl FnOnce(&mut Tx<'_>) -> StoreResult<T>,
    ) -> StoreResult<Written<T>> {
        let mut guard = self.lock();
        let key = (ctx.agent.clone(), ctx.idempotency.clone());
        if let Some(record) = guard.requests.get(&key) {
            return if record.hash == ctx.request_hash {
                Ok(Written::Replayed(record.response.clone()))
            } else {
                Err(StoreError::KeyReused)
            };
        }
        let mut work = guard.clone();
        let mut tx = Tx::new(
            &mut work,
            ctx.now,
            Actor::Agent(ctx.agent.clone()),
            ctx.agent.machine().clone(),
            self.clock.now(),
        );
        let value = op(&mut tx)?;
        let response = respond(&value);
        tx.finish()?;
        work.requests.insert(
            key,
            RequestRecord {
                hash: ctx.request_hash,
                response,
                created_at: ctx.now,
            },
        );
        *guard = work;
        Ok(Written::Fresh(value))
    }

    /// One commit made by `musterd` itself (no request, no idempotency record).
    fn system<T>(
        &self,
        now: Timestamp,
        actor: SystemActor,
        op: impl FnOnce(&mut Tx<'_>) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let mut guard = self.lock();
        let mut work = guard.clone();
        let mut tx = Tx::new(
            &mut work,
            now,
            Actor::System(actor),
            Machine::new("musterd").map_err(Internal::from)?,
            self.clock.now(),
        );
        let value = op(&mut tx)?;
        tx.finish()?;
        *guard = work;
        Ok(value)
    }
}

/// One transaction's working state: the copy being changed, and what the commit has done
/// so far (which tasks it bumped, how many events it wrote about each).
struct Tx<'a> {
    st: &'a mut State,
    now: Timestamp,
    actor: Actor,
    machine: Machine,
    /// The change feed's clock, read when the transaction began.
    stamp_base: Timestamp,
    bumped: BTreeSet<TaskId>,
    seqs: BTreeMap<TaskId, u16>,
    importing: bool,
    wrote_task: bool,
    entries: Vec<HistoryEntry>,
}

impl<'a> Tx<'a> {
    fn new(
        st: &'a mut State,
        now: Timestamp,
        actor: Actor,
        machine: Machine,
        stamp_base: Timestamp,
    ) -> Self {
        Self {
            st,
            now,
            actor,
            machine,
            stamp_base,
            bumped: BTreeSet::new(),
            seqs: BTreeMap::new(),
            importing: false,
            wrote_task: false,
            entries: Vec::new(),
        }
    }

    fn task(&self, id: &TaskId) -> StoreResult<&Task> {
        self.st.read_task(id)
    }

    /// Refuses a task that doesn't exist, without reading it: a planted record exists.
    fn exists(&self, id: &TaskId) -> StoreResult<()> {
        if self.st.tasks.contains_key(id) {
            Ok(())
        } else {
            Err(not_found_task(id))
        }
    }

    /// A task's `rev` as stored, a planted record's included.
    fn rev_of(&self, id: &TaskId) -> StoreResult<Revision> {
        match self.st.planted.get(id) {
            Some(record) => {
                Ok(serde_json::from_value(record["rev"].clone()).map_err(Internal::BadRecord)?)
            }
            None => Ok(self.task(id)?.rev),
        }
    }

    /// Changes a task: `change` edits its parts, the first change in the commit bumps
    /// `rev`, and `updated_at` becomes `now`. A task that no longer satisfies the core's
    /// invariants is refused.
    fn modify(&mut self, id: &TaskId, change: impl FnOnce(&mut TaskParts)) -> StoreResult<()> {
        let mut parts = self.task(id)?.clone().into_parts();
        change(&mut parts);
        if self.bumped.insert(id.clone()) {
            parts.rev = parts.rev.next().ok_or(Internal::Exhausted("revisions"))?;
        }
        parts.updated_at = self.now;
        let task = Task::new(parts)?;
        self.st.tasks.insert(id.clone(), task);
        self.wrote_task = true;
        Ok(())
    }

    /// Writes a task only to bump its `rev`: a link's end, a dependant, a child.
    fn touch(&mut self, id: &TaskId) -> StoreResult<()> {
        // A planted record is bumped where it lies, unread, as `rev += 1` would bump it.
        if let Some(record) = self.st.planted.get_mut(id) {
            if self.bumped.insert(id.clone()) {
                let rev: Revision =
                    serde_json::from_value(record["rev"].clone()).map_err(Internal::BadRecord)?;
                let next = rev.next().ok_or(Internal::Exhausted("revisions"))?;
                record["rev"] = next.get().into();
            }
            self.wrote_task = true;
            return Ok(());
        }
        self.modify(id, |_| {})
    }

    fn insert_new(&mut self, task: Task) {
        self.bumped.insert(task.id.clone());
        self.st.tasks.insert(task.id.clone(), task);
        self.wrote_task = true;
    }

    /// Records an event about `id`, after writing the task, so the event carries the
    /// `rev` the commit gives it.
    fn event(
        &mut self,
        id: &TaskId,
        verb: EventVerb,
        before: Option<Value>,
        after: Option<Value>,
    ) -> StoreResult<()> {
        self.touch(id)?;
        let task_rev = self.rev_of(id)?;
        let seq = {
            let next = self.seqs.entry(id.clone()).or_insert(0);
            let this = *next;
            *next = this
                .checked_add(1)
                .ok_or(Internal::Exhausted("event places"))?;
            this
        };
        let number = self.st.next_event;
        self.st.next_event = number
            .checked_add(1)
            .ok_or(Internal::Exhausted("event ids"))?;
        let mut after = after;
        if self.importing
            && let Some(fields) = &mut after
        {
            fields["imported"] = true.into();
        }
        let entry = HistoryEntry {
            id: EventId::new(format!("e{number:016x}")).map_err(Internal::from)?,
            task: Some(EventTask {
                id: id.clone(),
                position: HistoryPosition { task_rev, seq },
            }),
            actor: self.actor.clone(),
            verb,
            before,
            after,
            at: self.now,
        };
        self.st.events.push(StoredEvent {
            entry: entry.clone(),
            machine: self.machine.clone(),
        });
        self.entries.push(entry);
        Ok(())
    }

    /// Records the commit in the change feed, if it wrote a task or an event, under a
    /// stamp above every earlier one.
    fn finish(self) -> StoreResult<()> {
        if !self.wrote_task && self.entries.is_empty() {
            return Ok(());
        }
        let base = Versionstamp::at(self.stamp_base).unwrap_or(Versionstamp::ZERO);
        let stamp = match self.st.last_stamp {
            Some(last) => base.max(last.next().ok_or(Internal::Exhausted("versionstamps"))?),
            None => base,
        };
        self.st.last_stamp = Some(stamp);
        self.st.feed.push(ChangeSet {
            versionstamp: stamp,
            entries: self.entries,
            projects: Vec::new(),
        });
        Ok(())
    }

    fn new_token(&mut self) -> StoreResult<ClaimToken> {
        let rng = &mut self.st.rng;
        let hex = format!(
            "{:016x}{:016x}{:016x}{:016x}",
            rng.u64(..),
            rng.u64(..),
            rng.u64(..),
            rng.u64(..)
        );
        Ok(ClaimToken::from_hex(hex).map_err(Internal::from)?)
    }

    fn plus(&self, lease: SignedDuration) -> StoreResult<Timestamp> {
        Ok(self
            .now
            .checked_add(lease)
            .map_err(|_| Internal::Exhausted("time"))?)
    }

    /// Adds an edge by the rules of [`Store::link`], and writes its events.
    fn add_link(&mut self, link: Link) -> StoreResult<()> {
        // Existence only, as the SurrealDB store checks it: an edge to a bad record is
        // written, and the record is bumped where it lies.
        self.exists(link.from())?;
        self.exists(link.to())?;
        if self.st.links.contains(&link) {
            return Err(StoreError::LinkExists);
        }
        // A roadmap's root has no parent (docs/living-roadmap.md, "Contract and schema").
        if link.kind() == LinkKind::ParentOf && self.st.is_root(link.to()) {
            return Err(muster_core::RoadmapError::IsRoot(link.to().clone()).into());
        }
        if link.kind() == LinkKind::ParentOf
            && self
                .st
                .links
                .iter()
                .any(|l| l.kind() == LinkKind::ParentOf && l.to() == link.to())
        {
            return Err(StoreError::SecondParent);
        }
        if link.kind().is_acyclic() && self.st.reaches(link.kind(), link.to(), link.from()) {
            return Err(StoreError::Cycle);
        }
        let (from, to) = (link.from().clone(), link.to().clone());
        self.touch(&from)?;
        self.touch(&to)?;
        let described = link_json(&link);
        self.st.links.push(link);
        // One event about each end: both `rev`s move, and `to`'s readiness changes.
        self.event(&from, EventVerb::Linked, None, Some(described.clone()))?;
        self.event(&to, EventVerb::Linked, None, Some(described))
    }

    /// Records what `create`, `link` or `unlink` did to a task's place.
    fn placed(&mut self, id: &TaskId, change: ParentChange<'_>) -> StoreResult<()> {
        let (before, after) = change.event();
        self.event(id, EventVerb::Placed, Some(before), Some(after))
    }

    /// Bumps `rev` on each direct dependant (`blocks` edges out of `id`).
    fn touch_dependants(&mut self, id: &TaskId) -> StoreResult<()> {
        for t in self.st.targets(LinkKind::Blocks, id) {
            self.touch(&t)?;
        }
        Ok(())
    }

    /// Bumps `rev` on each direct child (`parent_of` edges out of `id`).
    fn touch_children(&mut self, id: &TaskId) -> StoreResult<()> {
        for t in self.st.targets(LinkKind::ParentOf, id) {
            self.touch(&t)?;
        }
        Ok(())
    }

    /// Ends `id`'s claim as `decision` says, in the way the reaper's expiry and
    /// `expire-all` both write it.
    fn expire(
        &mut self,
        id: &TaskId,
        decision: ExpiryDecision,
    ) -> StoreResult<Option<ExpiredLease>> {
        let old = self.task(id)?.clone();
        let round = self.st.facts(&old, &[], self.now).spawn_round;
        let (holder, last_claim, state, verb) = match muster_core::expiry_for_round(decision, round)
        {
            ExpiryDecision::Keep => return Ok(None),
            ExpiryDecision::Expire {
                to,
                holder,
                last_claim,
            } => (holder, last_claim, open_state(to)?, EventVerb::Expired),
            ExpiryDecision::Supersede { holder, last_claim } => {
                self.touch_dependants(id)?;
                (
                    holder,
                    last_claim,
                    TaskState::Closed(Closure {
                        outcome: Outcome::Superseded,
                        report: None,
                    }),
                    EventVerb::Closed,
                )
            }
        };
        settle(self, id, state_json(&old), state, Some(last_claim), verb)?;
        Ok(Some(ExpiredLease {
            task: id.clone(),
            holder,
        }))
    }
}

/// The state a decision's `to` names, when it must be `open`.
fn open_state(to: Status) -> StoreResult<TaskState> {
    match to {
        Status::Open => Ok(TaskState::Open),
        _ => Err(StoreError::Invariant(
            muster_core::InvariantViolation::StatusAndClaim,
        )),
    }
}

/// A task's status and what the status carries, for an event: never a claim token.
fn state_json(task: &Task) -> Value {
    let mut m = Map::new();
    m.insert("status".into(), json!(task.status()));
    if let Some(c) = task.claim() {
        m.insert(
            "claim".into(),
            json!({"agent": c.agent, "epoch": c.epoch, "lease_until": c.lease_until}),
        );
    }
    if let Some(b) = task.state().blocked() {
        m.insert(
            "blocked".into(),
            json!({"reason": b.reason, "on": b.on, "since": b.since}),
        );
    }
    if let Some(c) = task.state().closure() {
        m.insert("outcome".into(), json!(c.outcome));
        if let Some(report) = &c.report {
            m.insert("report".into(), json!(report));
        }
    }
    Value::Object(m)
}

fn link_json(link: &Link) -> Value {
    json!({"kind": link.kind(), "from": link.from(), "to": link.to()})
}

/// What a holder's action does, apart from who may do it.
enum HolderOp<'a> {
    Release,
    Close(&'a CloseRequest),
    Block { on: BlockedOn, reason: String },
}

impl HolderOp<'_> {
    const fn action(&self) -> HolderAction {
        match self {
            Self::Release => HolderAction::Release,
            Self::Close(request) => HolderAction::Close(request.outcome),
            Self::Block { .. } => HolderAction::Block,
        }
    }

    const fn verb(&self) -> EventVerb {
        match self {
            Self::Release => EventVerb::Released,
            Self::Close(_) => EventVerb::Closed,
            Self::Block { .. } => EventVerb::Blocked,
        }
    }

    /// The task state the action leaves, once the decision says the task moves to `to`.
    fn state(&self, to: Status, now: Timestamp) -> StoreResult<TaskState> {
        match (self, to) {
            (Self::Release, Status::Open) => Ok(TaskState::Open),
            (Self::Close(request), Status::Closed) => Ok(TaskState::Closed(Closure {
                outcome: request.outcome,
                report: request.report.clone(),
            })),
            (Self::Block { on, reason }, Status::Blocked) => Ok(TaskState::Blocked(Blocked {
                reason: reason.clone(),
                on: *on,
                since: now,
            })),
            _ => Err(StoreError::Invariant(
                muster_core::InvariantViolation::StatusAndClaim,
            )),
        }
    }
}

/// Applies a decision of [`decide_holder_action`] to `id`: release, close or block.
fn holder_action(
    tx: &mut Tx<'_>,
    id: &TaskId,
    op: &HolderOp<'_>,
    credential: &Credential,
) -> StoreResult<Task> {
    let old = tx.task(id)?.clone();
    let readiness = tx.st.readiness(&old, tx.now);
    let decision = decide_holder_action(op.action(), credential, &old, readiness, tx.now)
        .map_err(StoreError::from)?;
    if let HolderOp::Close(request) = op {
        if let Some(link) = request.duplicate_link()? {
            let target = link.to();
            let kind = LinkKind::Duplicates;
            if tx.task(target)?.state().closure().map(|c| c.outcome) == Some(Outcome::Duplicate) {
                return Err(match tx.st.targets(kind, target).into_iter().min() {
                    Some(original) => StoreError::DuplicateTarget {
                        target: target.clone(),
                        original,
                    },
                    None => StoreError::DuplicateTargetWithoutEdge(target.clone()),
                });
            }
            if tx.st.reaches(kind, target, link.from()) {
                return Err(StoreError::DuplicateCycle);
            }
            if !tx.st.links.contains(&link) {
                tx.add_link(link)?;
            }
        } else if request.outcome == Outcome::Duplicate
            && !tx
                .st
                .links
                .iter()
                .any(|l| l.kind() == LinkKind::Duplicates && l.from() == id)
        {
            return Err(StoreError::DuplicateWithoutEdge);
        }
    }
    let verb = op.verb();
    match decision {
        HolderDecision::Apply { to, last_claim } => {
            let state = op.state(to, tx.now)?;
            settle(tx, id, state_json(&old), state, last_claim, verb)?;
        }
        HolderDecision::Force {
            to,
            last_claim,
            holder: _,
        } => {
            // The holder is named by `before`, which carries the claim being ended.
            let state = op.state(to, tx.now)?;
            settle(tx, id, state_json(&old), state, Some(last_claim), verb)?;
        }
        HolderDecision::Revive { to, last_claim } => {
            let revived = revive_in_passing(tx, id, &old)?;
            let state = op.state(to, tx.now)?;
            settle(tx, id, revived, state, last_claim, verb)?;
        }
        HolderDecision::Supersede { last_claim } => {
            let state = TaskState::Closed(muster_core::Closure {
                outcome: Outcome::Superseded,
                report: None,
            });
            settle(
                tx,
                id,
                state_json(&old),
                state,
                last_claim,
                EventVerb::Closed,
            )?;
            tx.touch_dependants(id)?;
            return Ok(tx.task(id)?.clone());
        }
        HolderDecision::ReleaseExpired { last_claim } => {
            let state = old.state().clone();
            settle(tx, id, state_json(&old), state, Some(last_claim), verb)?;
        }
    }
    match op {
        HolderOp::Release => {}
        HolderOp::Close(_) => tx.touch_dependants(id)?,
        HolderOp::Block { .. } => {
            tx.touch_dependants(id)?;
            tx.touch_children(id)?;
        }
    }
    Ok(tx.task(id)?.clone())
}

/// Writes `state` and `last_claim` to `id`, and the event `verb` that says what the
/// task, shown as `before`, became.
fn settle(
    tx: &mut Tx<'_>,
    id: &TaskId,
    before: Value,
    state: TaskState,
    last_claim: Option<LastClaim>,
    verb: EventVerb,
) -> StoreResult<()> {
    tx.modify(id, |p| {
        p.state = state;
        p.last_claim = last_claim;
    })?;
    let after = state_json(tx.task(id)?);
    tx.event(id, verb, Some(before), Some(after))
}

/// Writes the `revived` event of the expired last claim of `old`, which a close or block
/// revives and ends in the same commit ([`HolderDecision::Revive`]), and returns the task
/// as revived, for the action's `before`. The revived claim is never stored, and its
/// lease isn't known (`last_claim` doesn't keep it), so the event names its agent and
/// epoch and no `lease_until`.
fn revive_in_passing(tx: &mut Tx<'_>, id: &TaskId, old: &Task) -> StoreResult<Value> {
    let Some(last) = old.last_claim() else {
        return Err(StoreError::LeaseLost(LeaseLost::UnknownToken));
    };
    let revived = json!({
        "status": Status::InProgress,
        "claim": {"agent": last.agent, "epoch": last.epoch},
    });
    tx.event(
        id,
        EventVerb::Revived,
        Some(state_json(old)),
        Some(revived.clone()),
    )?;
    Ok(revived)
}

/// Claims `id` for the caller, deciding with [`decide_claim`].
fn claim_one(tx: &mut Tx<'_>, id: &TaskId, lease: Lease) -> StoreResult<ClaimGranted> {
    let Actor::Agent(claimant) = tx.actor.clone() else {
        return Err(StoreError::Invariant(
            muster_core::InvariantViolation::StatusAndClaim,
        ));
    };
    let old = tx.task(id)?.clone();
    let readiness = tx.st.readiness(&old, tx.now);
    let blockers = tx.st.blocker_statuses(id);
    let facts = tx.st.facts(&old, &blockers, tx.now);
    match decide_claim(&claimant, &facts, old.last_claim()) {
        ClaimDecision::Refuse(why) => Err(match (why, old.claim()) {
            (muster_core::NotReady::Claimed { .. }, Some(c)) => StoreError::AlreadyClaimed {
                holder: c.agent.clone(),
            },
            (why, _) => StoreError::NotReady(why),
        }),
        ClaimDecision::AlreadyYours => {
            let Some(claim) = old.claim().cloned() else {
                return Err(StoreError::NotReady(muster_core::NotReady::Inconsistent));
            };
            // The caller's own claim renews, as `renew` would, and keeps its token.
            let RenewDecision::Extend { until } =
                decide_renewal(&claim.token, &old, readiness, tx.now, &policy(lease))
            else {
                return Err(StoreError::NotReady(muster_core::NotReady::Inconsistent));
            };
            let granted = granted_lease(Some(&claim), tx.now, until, lease);
            tx.modify(id, |p| {
                p.state = TaskState::InProgress(Claim {
                    lease_until: until,
                    lease: Some(granted),
                    ..claim.clone()
                });
            })?;
            Ok(ClaimGranted {
                task: id.clone(),
                token: claim.token,
                epoch: claim.epoch,
                lease_until: until,
                lease: granted,
                mode: ClaimMode::Fresh,
                repeat: Repeat::AlreadyYours,
            })
        }
        ClaimDecision::Take { mode, last_claim } => {
            let epoch = old
                .claim_epoch()
                .next()
                .ok_or(Internal::Exhausted("claim epochs"))?;
            let token = tx.new_token()?;
            let lease_until = tx.plus(lease.get())?;
            let claim = Claim {
                agent: claimant,
                token: token.clone(),
                epoch,
                claimed_at: tx.now,
                lease_until,
                lease: Some(lease),
            };
            tx.modify(id, |p| {
                p.state = TaskState::InProgress(claim);
                p.last_claim = last_claim;
                p.claim_epoch = epoch;
            })?;
            let new = tx.task(id)?.clone();
            if mode == ClaimMode::TakeOverExpired {
                // The old claim ended first, by the claimer's request: its `before` is
                // the task with the old claim, its `after` the task with the new one,
                // since the task goes straight from one holder to the other.
                tx.event(
                    id,
                    EventVerb::Expired,
                    Some(state_json(&old)),
                    Some(state_json(&new)),
                )?;
            }
            tx.event(
                id,
                EventVerb::Claimed,
                Some(json!({"status": old.status()})),
                Some(state_json(&new)),
            )?;
            Ok(ClaimGranted {
                task: id.clone(),
                token,
                epoch,
                lease_until,
                lease,
                mode,
                repeat: Repeat::New,
            })
        }
    }
}

/// The words of `text`, lowercased, with a plural `s` dropped and stopwords left out
/// ([`muster_core::STOPWORDS`]): a stand-in for the SurrealDB analyzer (`fn::search_words`,
/// the `blank` and `class` tokenizers, `lowercase`, `snowball(english)`) that gets the common
/// cases right. A body and each note are read as far as the real one indexes them
/// ([`muster_core::indexed_part`]), by the caller.
fn terms(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !muster_core::is_stopword(w))
        .map(|w| {
            let w = w.to_lowercase();
            match w.strip_suffix('s') {
                Some(stem) if w.len() > 3 && !stem.ends_with('s') => stem.to_owned(),
                _ => w,
            }
        })
        .collect()
}

/// The scale of [`field_score`], so that integer division keeps its ordering.
const SCORE_SCALE: u64 = 1_000_000;

/// A count widened for a score; saturating, which only a text of more than 2^64 words
/// could reach.
fn widen(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// The query's words: split at whitespace, each into its terms, a repeated word once.
/// A word with no term in it (punctuation or a stopword alone) is dropped, which is the
/// store's rule; [`SearchText`] guarantees that some word is left.
fn words(text: &str) -> Vec<Vec<String>> {
    text.split_whitespace()
        .map(terms)
        .filter(|w| !w.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// How well one field, as its `terms`, matches one `word` (all of its terms, as one
/// word may be split by the analyzer): `None` when it doesn't. More occurrences rank
/// higher, and among equals the shorter field, as BM25 does; the score is above zero.
fn field_score(word: &[String], field: &[String]) -> Option<u64> {
    let occurrences = word
        .iter()
        .map(|t| field.iter().filter(|f| *f == t).count())
        .min()
        .filter(|n| *n > 0)?;
    Some(widen(occurrences).saturating_mul(SCORE_SCALE) / (widen(field.len()) + 4))
}

/// A task's search result: its score, summed over the words and fields, and the fields
/// in which any word matched; `None` unless every word matched somewhere.
fn task_search(
    words: &[Vec<String>],
    title: &[String],
    body: &[String],
    notes: &[Vec<String>],
) -> Option<(u64, BTreeSet<SearchField>)> {
    let mut total = 0_u64;
    let mut matched = BTreeSet::new();
    for word in words {
        let note = notes.iter().filter_map(|n| field_score(word, n)).max();
        let scores = [
            (SearchField::Title, field_score(word, title)),
            (SearchField::Body, field_score(word, body)),
            (SearchField::Notes, note),
        ];
        let mut found = false;
        for (field, score) in scores {
            if let Some(score) = score {
                found = true;
                matched.insert(field);
                total = total.saturating_add(score);
            }
        }
        if !found {
            return None;
        }
    }
    (!words.is_empty()).then_some((total, matched))
}

fn count(n: u32) -> StoreResult<usize> {
    usize::try_from(n).map_err(|_| Internal::Exhausted("a count").into())
}

/// Per task, the place of its newest event among those `counts` takes.
fn newest_positions(
    events: &[StoredEvent],
    counts: impl Fn(EventVerb) -> bool,
) -> BTreeMap<&TaskId, HistoryPosition> {
    let mut newest = BTreeMap::new();
    for task in events
        .iter()
        .filter(|e| counts(e.entry.verb))
        .filter_map(|e| e.entry.task.as_ref())
    {
        newest
            .entry(&task.id)
            .and_modify(|p: &mut HistoryPosition| *p = (*p).max(task.position))
            .or_insert(task.position);
    }
    newest
}

/// The events the archive keeps whatever their age: each task's newest, and its newest that
/// records its status, its run, its decisions and its place, as the SurrealDB store keeps them.
struct Anchors<'a>([BTreeMap<&'a TaskId, HistoryPosition>; 5]);

impl<'a> Anchors<'a> {
    fn of(events: &'a [StoredEvent]) -> Self {
        let sets: [fn(EventVerb) -> bool; 5] = [
            |_| true,
            EventVerb::records_status,
            EventVerb::records_run,
            EventVerb::records_decisions,
            EventVerb::records_place,
        ];
        Self(sets.map(|counts| newest_positions(events, counts)))
    }

    fn keeps(&self, entry: &HistoryEntry) -> bool {
        let kept = |t: &EventTask| {
            let mut sets = self.0.iter();
            sets.any(|newest| newest.get(&t.id) == Some(&t.position))
        };
        entry.task.as_ref().is_some_and(kept)
    }
}

/// An export's pages of `items`, as the SurrealDB store cuts them: runs of at most `page`
/// items, each ending with the item that takes its text to `bytes` or past it.
fn cut<T>(
    mut left: &[T],
    page: usize,
    bytes: NonZeroU64,
    len: fn(&T) -> u64,
) -> impl Iterator<Item = &[T]> {
    core::iter::from_fn(move || {
        if left.is_empty() {
            return None;
        }
        let run = within_bytes(left.iter().take(page).map(len), bytes);
        let (head, tail) = left.split_at(run);
        left = tail;
        Some(head)
    })
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "MemStore does no I/O: every method finishes at once, but the trait's methods are async (rust-style rule 15)"
)]
impl Store for MemStore {
    async fn ready(&self, query: &ReadyQuery, now: Timestamp) -> StoreResult<Vec<Task>> {
        let st = self.lock();
        st.known(query.project.as_ref())?;
        Ok(st
            .ready(query, now)
            .into_iter()
            .take(count(query.limit.get())?)
            .cloned()
            .collect())
    }

    async fn task(&self, id: &TaskId) -> StoreResult<Task> {
        self.lock().read_task(id).cloned()
    }

    async fn tasks(&self, filter: &TaskFilter) -> StoreResult<Vec<Task>> {
        let st = self.lock();
        st.known(filter.project.as_ref())?;
        // One planted record the filter keeps fails the whole list, as the trait says.
        if let Some((_, record)) = st
            .planted
            .iter()
            .find(|(id, record)| raw_kept(filter, id, record))
        {
            return Err(fault(record));
        }
        Ok(st
            .tasks
            .values()
            .filter(|t| filter.project.as_ref().is_none_or(|p| t.id.project == *p))
            .filter(|t| filter.statuses.is_empty() || filter.statuses.contains(&t.status()))
            .filter(|t| filter.labels.is_subset(&t.labels))
            .filter(|t| {
                filter
                    .claimed_by
                    .as_ref()
                    .is_none_or(|a| t.claim().is_some_and(|c| c.agent == *a))
            })
            .filter(|t| filter.after.as_ref().is_none_or(|a| t.id > *a))
            .take(filter.limit.map_or(usize::MAX, |n| n.get() as usize))
            .cloned()
            .collect())
    }

    async fn search(
        &self,
        project: Option<&ProjectKey>,
        text: &SearchText,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<SearchHit>> {
        let st = self.lock();
        st.known(project)?;
        let query = words(text.as_str());
        let mut hits = Vec::new();
        for task in st
            .tasks
            .values()
            .filter(|t| project.is_none_or(|p| t.id.project == *p))
        {
            let notes: Vec<Vec<String>> = st
                .notes
                .iter()
                .filter(|n| n.note.task == task.id)
                .map(|n| terms(muster_core::indexed_part(&n.note.body)))
                .collect();
            if let Some((score, matched)) = task_search(
                &query,
                &terms(task.title.as_str()),
                &terms(muster_core::indexed_part(&task.body)),
                &notes,
            ) {
                // Highest summed score first, then by id, as the trait promises.
                hits.push((core::cmp::Reverse(score), task.id.clone(), matched));
            }
        }
        hits.sort();
        Ok(hits
            .into_iter()
            .take(count(limit.get())?)
            .map(|(_, task, matched)| SearchHit { task, matched })
            .collect())
    }

    async fn links(&self, id: &TaskId, depth: NonZeroU32) -> StoreResult<Vec<Link>> {
        let st = self.lock();
        if !st.tasks.contains_key(id) {
            return Err(not_found_task(id));
        }
        Ok(st.links_around(id, depth))
    }

    async fn graph(
        &self,
        id: &TaskId,
        depth: NonZeroU32,
    ) -> StoreResult<muster_store::DependencyGraph> {
        let st = self.lock();
        if !st.tasks.contains_key(id) {
            return Err(not_found_task(id));
        }
        let mut walk = muster_store::GraphWalk::new(id);
        for _ in 0..depth.get() {
            for link in &st.links {
                walk.visit(link);
            }
            if !walk.advance() {
                break;
            }
        }
        let walked = walk.finish();
        let tasks = walked
            .tasks
            .iter()
            .filter_map(|id| st.tasks.get(id))
            .map(|task| muster_store::DependencyTask {
                id: task.id.clone(),
                title: task.title.clone(),
                kind: task.kind,
                status: task.status(),
                claimed_by: task.claim().map(|c| c.agent.clone()),
                blocked_on: task.state().blocked().map(|b| b.on),
            })
            .collect();
        Ok(muster_store::DependencyGraph {
            tasks,
            links: walked.links,
            truncated: walked.truncated,
        })
    }

    async fn project_graph(
        &self,
        query: &muster_store::ProjectGraphQuery,
        now: Timestamp,
    ) -> StoreResult<muster_store::ProjectGraph> {
        // A copy, so that the lock isn't held across the walk.
        let state = {
            let st = self.lock();
            st.known(Some(&query.project))?;
            st.clone()
        };
        let reads = ProjectReads {
            state: &state,
            project: &query.project,
            now,
        };
        muster_store::project_graph(&reads, query).await
    }

    async fn roadmap(
        &self,
        query: &muster_store::RoadmapQuery,
        now: Timestamp,
    ) -> StoreResult<muster_core::Roadmap> {
        let st = self.lock();
        let present = st.plan_facts(&query.project, now)?;
        let events = st.events.iter().map(|e| PlanEvent::of(&e.entry));
        let events = events
            .filter_map(Result::transpose)
            .collect::<Result<_, _>>();
        let history = PlanHistory {
            facts: present.clone(),
            events: events.map_err(|e| StoreError::Unavailable(Box::new(e)))?,
            unread: BTreeSet::new(),
        };
        let found = muster_core::dated_roadmap(&present, &history, &query.view, query.time, now);
        Ok(found?)
    }

    async fn change_roadmap(
        &self,
        ctx: &WriteContext,
        write: &muster_store::RoadmapWrite,
        respond: Respond<'_, muster_store::RoadmapChanged>,
    ) -> StoreResult<Written<muster_store::RoadmapChanged>> {
        if write.dry_run {
            let decision = self.lock().decide_roadmap(write, ctx.now)?;
            let write = write.clone();
            return Ok(Written::Fresh(muster_store::RoadmapChanged {
                write,
                decision,
            }));
        }
        self.write(ctx, respond, |tx| tx.change_roadmap(ctx, write))
    }

    async fn notes(&self, id: &TaskId) -> StoreResult<Vec<Note>> {
        let st = self.lock();
        if !st.tasks.contains_key(id) {
            return Err(not_found_task(id));
        }
        Ok(st.notes_of(id))
    }

    async fn events(&self, id: &TaskId) -> StoreResult<Vec<HistoryEntry>> {
        let st = self.lock();
        if !st.tasks.contains_key(id) {
            return Err(not_found_task(id));
        }
        Ok(st.events_of(id))
    }

    async fn show(&self, id: &TaskId, request: &ShowRequest) -> StoreResult<TaskSnapshot> {
        // One lock: the four parts are one snapshot.
        let st = self.lock();
        let task = st.read_task(id)?.clone();
        let (notes, notes_next) = request.notes.map_or_else(Default::default, |page| {
            history_page(st.places_of(id), page, request.bytes, Note::text_len)
        });
        let (events, events_next) = request.events.map_or_else(Default::default, |page| {
            let events = st
                .events_of(id)
                .into_iter()
                .filter_map(|e| Some((e.task.as_ref()?.position, e)))
                .collect();
            history_page(events, page, request.bytes, HistoryEntry::text_len)
        });
        Ok(TaskSnapshot {
            task,
            links: st.links_around(id, NonZeroU32::MIN),
            notes,
            notes_next,
            events,
            events_next,
            place: st.place_of(id)?,
        })
    }

    fn export_scoped(
        &self,
        scope: ExportScope,
        page: NonZeroU32,
        bytes: NonZeroU64,
    ) -> ExportPages {
        // One lock: every project, definition, task, edge and note in one snapshot, cut into
        // pages as the SurrealDB store's are. A bad record ends the export, as there.
        let st = self.lock();
        if let Err(e) = st.known(scope.project.as_ref()) {
            return ExportPages::ready(vec![Err(e)]);
        }
        let within = |key: &ProjectKey| scope.project.as_ref().is_none_or(|p| p == key);
        let size = usize::try_from(page.get()).unwrap_or(usize::MAX);
        let mut pages = vec![Ok(ExportPage::Projects(
            st.projects
                .values()
                .filter(|p| within(&p.key))
                .cloned()
                .collect(),
        ))];
        if scope.procedures {
            let held = st.procedures.values().filter(|p| within(&p.project));
            pages.extend(held.map(|p| Ok(ExportPage::Procedure(Box::new(p.clone())))));
        }
        let mut tasks = Vec::new();
        for id in st.tasks.keys().filter(|id| within(&id.project)) {
            match st.read_task(id) {
                Ok(task) => tasks.push(task.clone()),
                Err(e) => {
                    pages.extend(
                        cut(&tasks, size, bytes, Task::text_len)
                            .map(|c| Ok(ExportPage::Tasks(c.to_vec()))),
                    );
                    pages.push(Err(e));
                    return ExportPages::ready(pages);
                }
            }
        }
        pages.extend(
            cut(&tasks, size, bytes, Task::text_len).map(|c| Ok(ExportPage::Tasks(c.to_vec()))),
        );
        let mut links = st.links.clone();
        links.retain(|l| within(&l.from().project) || within(&l.to().project));
        links.sort_by(|a, b| (a.kind(), a.from(), a.to()).cmp(&(b.kind(), b.from(), b.to())));
        for kind in links.chunk_by(|a, b| a.kind() == b.kind()) {
            pages.extend(kind.chunks(size).map(|c| Ok(ExportPage::Links(c.to_vec()))));
        }
        let mut stored_notes: Vec<&StoredNote> = st
            .notes
            .iter()
            .filter(|n| within(&n.note.task.project))
            .collect();
        stored_notes
            .sort_by(|a, b| (&a.note.task, a.place, a.seq).cmp(&(&b.note.task, b.place, b.seq)));
        let notes: Vec<Note> = stored_notes.into_iter().map(|n| n.note.clone()).collect();
        pages.extend(
            cut(&notes, size, bytes, Note::text_len).map(|c| Ok(ExportPage::Notes(c.to_vec()))),
        );
        ExportPages::ready(pages)
    }

    async fn archivable_events(
        &self,
        now: Timestamp,
        from: Option<&TaskId>,
        limit: NonZeroU32,
    ) -> StoreResult<ArchivableEvents> {
        let cutoff = event_archive_cutoff(now);
        let st = self.lock();
        let anchors = Anchors::of(&st.events);
        let mut events: Vec<HistoryEntry> = st
            .events
            .iter()
            .map(|e| &e.entry)
            .filter(|e| e.task.as_ref().map(|t| &t.id) >= from)
            .filter(|e| e.at < cutoff && !anchors.keeps(e))
            .cloned()
            .collect();
        let by_age = |a: &HistoryEntry, b: &HistoryEntry| (a.at, &a.id).cmp(&(b.at, &b.id));
        let place = |e: &HistoryEntry| e.task.as_ref().map(|t| (t.id.clone(), t.position));
        // The events of no task first, by age, then each task's in its own order.
        events.sort_by(|a, b| place(a).cmp(&place(b)).then_with(|| by_age(a, b)));
        let wanted = count(limit.get())?;
        let left = events.get(wanted).map(|e| place(e).map(|(task, _)| task));
        events.truncate(wanted);
        events.sort_by(by_age);
        Ok(ArchivableEvents {
            cutoff,
            events,
            has_more: left.is_some(),
            next: left.flatten(),
        })
    }

    async fn delete_archived_events(&self, now: Timestamp, ids: &[EventId]) -> StoreResult<u64> {
        let cutoff = event_archive_cutoff(now);
        let targets: BTreeSet<&EventId> = ids.iter().collect();
        let mut st = self.lock();
        let anchors = Anchors::of(&st.events);
        if let Some(kept) = st
            .events
            .iter()
            .map(|e| &e.entry)
            .find(|e| targets.contains(&e.id) && (e.at >= cutoff || anchors.keeps(e)))
        {
            return Err(StoreError::Retained(kept.id.clone()));
        }
        let before = st.events.len();
        st.events.retain(|e| !targets.contains(&e.entry.id));
        u64::try_from(before - st.events.len()).map_err(|_| Internal::Exhausted("a count").into())
    }

    async fn import(
        &self,
        ctx: &WriteContext,
        file: &muster_store::ImportFile,
        respond: Respond<'_, muster_store::Imported>,
    ) -> StoreResult<Written<muster_store::Imported>> {
        use muster_store::ImportError;
        self.write(ctx, respond, |tx| {
            let existing = Existing {
                projects: tx.st.projects.values().cloned().collect(),
                tasks: file
                    .external()
                    .into_iter()
                    .filter(|id| tx.st.tasks.contains_key(*id))
                    .cloned()
                    .collect(),
                procedures: file
                    .definitions()
                    .into_iter()
                    .filter_map(|key| {
                        let held = tx.st.procedures.get(&key)?.definition.clone();
                        Some((key, held))
                    })
                    .collect(),
            };
            let mut plan = file.plan(&existing)?;
            tx.importing = true;
            for (_, p) in &file.projects {
                tx.st.projects.insert(
                    p.key.clone(),
                    Project {
                        created_at: tx.now,
                        ..p.clone()
                    },
                );
            }
            for procedure in &plan.procedures {
                let name = procedure.definition.name.clone();
                let key = (procedure.project.clone(), name, procedure.version);
                tx.st.procedures.insert(key, (*procedure).clone());
            }
            for (line, task) in &file.tasks {
                let task = plan.task(task);
                let mut t = task.clone();
                t.created_at = tx.now;
                t.updated_at = tx.now;
                if plan.bump.contains(&t.id) {
                    t.rev = t
                        .rev
                        .next()
                        .ok_or_else(|| ImportError::Exhausted(t.id.clone()).at(*line))?;
                }
                tx.insert_new(t);
                for (verb, after) in standing_events(task) {
                    tx.event(&task.id, verb, None, Some(after))?;
                }
            }
            for (_, note) in &file.notes {
                record_note(tx, note)?;
            }
            for (line, link) in plan.links.into_iter().chain(plan.crossing) {
                match tx.add_link(link.clone()) {
                    Ok(()) => {
                        plan.result.links += 1;
                        if link.kind() == LinkKind::ParentOf && plan.placed.contains(link.to()) {
                            tx.placed(link.to(), ParentChange::Linked(link.from()))?;
                        }
                    }
                    Err(e) if ImportError::is_graph(&e) => {
                        return Err(ImportError::Graph(Box::new(e)).at(line));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(plan.result)
        })
    }

    async fn create_task(
        &self,
        ctx: &WriteContext,
        task: NewTask,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.write(ctx, respond, |tx| {
            let project = tx
                .st
                .projects
                .get_mut(&task.project)
                .ok_or_else(|| StoreError::NotFound(Missing::Project(task.project.clone())))?;
            let number = project.next_number;
            project.next_number = number.next().ok_or(Internal::Exhausted("task numbers"))?;
            let id = TaskId {
                project: task.project.clone(),
                number,
            };
            let snapshot = json!({
                "status": Status::Open,
                "title": task.title,
                "kind": task.kind,
                "priority": task.priority,
                "labels": task.labels,
            });
            tx.insert_new(Task::new(TaskParts {
                procedure: None,
                serves: None,
                decisions: Vec::new(),
                id: id.clone(),
                title: task.title,
                body: task.body,
                kind: task.kind,
                priority: task.priority,
                state: TaskState::Open,
                labels: task.labels,
                acceptance: task.acceptance,
                files: task.files,
                last_claim: None,
                claim_epoch: ClaimEpoch::NEVER,
                defer_until: None,
                rank: None,
                rev: Revision::FIRST,
                created_by: Some(ctx.agent.clone()),
                created_at: tx.now,
                updated_at: tx.now,
            })?);
            tx.event(&id, EventVerb::Created, None, Some(snapshot))?;
            for to in task.blocks {
                tx.add_link(Link::new(LinkKind::Blocks, id.clone(), to)?)?;
            }
            if let Some(parent) = task.parent {
                tx.add_link(Link::new(LinkKind::ParentOf, parent.clone(), id.clone())?)?;
                tx.placed(&id, ParentChange::Created(&parent))?;
            }
            Ok(tx.task(&id)?.clone())
        })
    }

    async fn edit_task(
        &self,
        ctx: &WriteContext,
        id: &TaskId,
        patch: TaskPatch,
        guard: EditGuard,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.write(ctx, respond, |tx| {
            let old = tx.task(id)?.clone();
            decide_edit(&ctx.agent, guard, &old)?;
            let mut before = Map::new();
            let mut after = Map::new();
            let mut parts = old.clone().into_parts();
            if let Some(title) = patch.title {
                before.insert("title".into(), json!(parts.title));
                after.insert("title".into(), json!(title));
                parts.title = title;
            }
            if let Some(body) = patch.body {
                before.insert("body".into(), json!(parts.body));
                after.insert("body".into(), json!(body));
                parts.body = body;
            }
            if let Some(priority) = patch.priority {
                before.insert("priority".into(), json!(parts.priority));
                after.insert("priority".into(), json!(priority));
                parts.priority = priority;
            }
            if !patch.add_labels.is_empty() || !patch.remove_labels.is_empty() {
                before.insert("labels".into(), json!(parts.labels));
                parts.labels.extend(patch.add_labels);
                for gone in &patch.remove_labels {
                    parts.labels.remove(gone);
                }
                after.insert("labels".into(), json!(parts.labels));
            }
            if let Some(acceptance) = patch.acceptance {
                before.insert("acceptance".into(), json!(parts.acceptance));
                after.insert("acceptance".into(), json!(acceptance));
                parts.acceptance = acceptance;
            }
            if let Some(files) = patch.files {
                before.insert("files".into(), json!(parts.files));
                after.insert("files".into(), json!(files));
                parts.files = files;
            }
            tx.modify(id, |p| {
                p.title = parts.title;
                p.body = parts.body;
                p.priority = parts.priority;
                p.labels = parts.labels;
                p.acceptance = parts.acceptance;
                p.files = parts.files;
            })?;
            tx.event(
                id,
                EventVerb::Edited,
                Some(Value::Object(before)),
                Some(Value::Object(after)),
            )?;
            Ok(tx.task(id)?.clone())
        })
    }

    async fn link(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, Link>,
    ) -> StoreResult<Written<Link>> {
        self.write(ctx, respond, |tx| {
            tx.add_link(link.clone())?;
            if link.kind() == LinkKind::ParentOf {
                tx.placed(link.to(), ParentChange::Linked(link.from()))?;
            }
            Ok(link)
        })
    }

    async fn unlink(
        &self,
        ctx: &WriteContext,
        link: Link,
        respond: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        self.write(ctx, respond, |tx| {
            tx.task(link.from())?;
            tx.task(link.to())?;
            let Some(at) = tx.st.links.iter().position(|l| *l == link) else {
                return Err(StoreError::NotFound(Missing::Link(link)));
            };
            if link.kind() == LinkKind::Duplicates
                && tx.task(link.from())?.state().closure().map(|c| c.outcome)
                    == Some(Outcome::Duplicate)
            {
                return Err(StoreError::DuplicateEdgeKept);
            }
            tx.touch(link.from())?;
            let is_child = link.kind() == LinkKind::ParentOf;
            let rank = tx.task(link.to())?.rank.clone().filter(|_| is_child);
            if rank.is_some() {
                // A rank is a place under a parent, so it goes with it.
                tx.modify(link.to(), |p| p.rank = None)?;
            }
            tx.touch(link.to())?;
            tx.st.links.remove(at);
            // One event about each end, as for a link.
            let described = link_json(&link);
            tx.event(
                link.from(),
                EventVerb::Unlinked,
                Some(described.clone()),
                None,
            )?;
            tx.event(link.to(), EventVerb::Unlinked, Some(described), None)?;
            if is_child {
                let change = ParentChange::Unlinked(link.from(), rank.as_ref());
                tx.placed(link.to(), change)?;
            }
            Ok(())
        })
    }

    async fn claim(
        &self,
        ctx: &WriteContext,
        request: ClaimRequest,
        respond: Respond<'_, ClaimGranted>,
    ) -> StoreResult<Written<ClaimGranted>> {
        self.write(ctx, respond, |tx| match request.target {
            ClaimTarget::Task(id) => claim_one(tx, &id, request.lease),
            ClaimTarget::NextReady(query) => {
                tx.st.known(query.project.as_ref())?;
                // One atomic step, so no candidate is lost to a race: the first that can
                // be claimed is claimed.
                let candidates: Vec<TaskId> = tx
                    .st
                    .ready(&query, tx.now)
                    .iter()
                    .map(|t| t.id.clone())
                    .collect();
                match candidates.first() {
                    Some(id) => claim_one(tx, id, request.lease),
                    None => Err(StoreError::NotFound(Missing::ReadyTask)),
                }
            }
        })
    }

    async fn renew(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        lease: Lease,
        respond: Respond<'_, Renewed>,
    ) -> StoreResult<Written<Renewed>> {
        self.write(ctx, respond, |tx| {
            let old = tx.task(task)?.clone();
            let readiness = tx.st.readiness(&old, tx.now);
            match decide_renewal(token, &old, readiness, tx.now, &policy(lease)) {
                RenewDecision::Extend { until } => {
                    let Some(claim) = old.claim().cloned() else {
                        return Err(StoreError::LeaseLost(LeaseLost::UnknownToken));
                    };
                    let granted = granted_lease(Some(&claim), tx.now, until, lease);
                    tx.modify(task, |p| {
                        p.state = TaskState::InProgress(Claim {
                            lease_until: until,
                            lease: Some(granted),
                            ..claim
                        });
                    })?;
                    Ok(Renewed {
                        lease_until: until,
                        lease: granted,
                        mode: RenewMode::Extended,
                    })
                }
                RenewDecision::Revive { until, last_claim } => {
                    let Some(last) = old.last_claim().cloned() else {
                        return Err(StoreError::LeaseLost(LeaseLost::UnknownToken));
                    };
                    let claim = Claim {
                        agent: last.agent,
                        token: last.token,
                        epoch: last.epoch,
                        claimed_at: tx.now,
                        lease_until: until,
                        lease: Some(lease),
                    };
                    tx.modify(task, |p| {
                        p.state = TaskState::InProgress(claim);
                        p.last_claim = last_claim;
                    })?;
                    let new = tx.task(task)?.clone();
                    tx.event(
                        task,
                        EventVerb::Revived,
                        Some(state_json(&old)),
                        Some(state_json(&new)),
                    )?;
                    Ok(Renewed {
                        lease_until: until,
                        lease,
                        mode: RenewMode::Revived,
                    })
                }
                RenewDecision::Lost(why) => Err(StoreError::LeaseLost(why)),
            }
        })
    }

    async fn release(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        token: &ClaimToken,
        note: Option<NewNote>,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.write(ctx, respond, |tx| {
            holder_action(
                tx,
                task,
                &HolderOp::Release,
                &Credential::Token(token.clone()),
            )?;
            if let Some(NewNote { kind, body }) = note {
                add_note(tx, task, kind, body)?;
            }
            Ok(tx.task(task)?.clone())
        })
    }

    async fn close(
        &self,
        ctx: &WriteContext,
        request: CloseRequest,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.write(ctx, respond, |tx| {
            holder_action(
                tx,
                &request.task,
                &HolderOp::Close(&request),
                &request.credential,
            )?;
            // The report is kept as a `report` note too, so it outlives a reopen, which
            // clears it from the task (docs/lifecycle.md, "Reopening").
            if let Some(report) = request.report {
                add_note(tx, &request.task, NoteKind::Report, report)?;
            }
            Ok(tx.task(&request.task)?.clone())
        })
    }

    async fn block(
        &self,
        ctx: &WriteContext,
        request: BlockRequest,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.write(ctx, respond, |tx| {
            holder_action(
                tx,
                &request.task,
                &HolderOp::Block {
                    on: request.on,
                    reason: request.reason,
                },
                &request.credential,
            )
        })
    }

    async fn unblock(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.write(ctx, respond, |tx| {
            let old = tx.task(task)?.clone();
            let to = transition(old.status(), Action::Unblock)?;
            settle(
                tx,
                task,
                state_json(&old),
                open_state(to)?,
                old.last_claim().cloned(),
                EventVerb::Unblocked,
            )?;
            Ok(tx.task(task)?.clone())
        })
    }

    async fn reopen(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        why: String,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.write(ctx, respond, |tx| {
            let old = tx.task(task)?.clone();
            let to = transition(old.status(), Action::Reopen)?;
            settle(
                tx,
                task,
                state_json(&old),
                open_state(to)?,
                old.last_claim().cloned(),
                EventVerb::Reopened,
            )?;
            add_note(tx, task, NoteKind::Progress, why)?;
            tx.touch_dependants(task)?;
            tx.touch_children(task)?;
            Ok(tx.task(task)?.clone())
        })
    }

    async fn defer(
        &self,
        ctx: &WriteContext,
        task: &TaskId,
        until: Option<Timestamp>,
        respond: Respond<'_, Task>,
    ) -> StoreResult<Written<Task>> {
        self.write(ctx, respond, |tx| {
            let old = tx.task(task)?.clone();
            transition(old.status(), Action::Defer)?;
            tx.modify(task, |p| p.defer_until = until)?;
            tx.event(
                task,
                EventVerb::Deferred,
                Some(json!({"defer_until": old.defer_until})),
                Some(json!({"defer_until": until})),
            )?;
            tx.touch_children(task)?;
            Ok(tx.task(task)?.clone())
        })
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
        self.write(ctx, respond, |tx| {
            tx.task(task)?;
            // A source is written once: the first note of it is the answer.
            let made_from = |n: &&StoredNote| n.note.task == *task && n.note.source == source;
            if source.is_some()
                && let Some(first) = tx.st.notes.iter().find(made_from)
            {
                return Ok(first.note.clone());
            }
            add_sourced_note(tx, task, kind, body, source)
        })
    }

    async fn expire_leases(&self, now: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        // One transaction per task, as the trait says: each reads the task again.
        let held: Vec<TaskId> = self
            .lock()
            .tasks
            .values()
            .filter(|t| t.claim().is_some())
            .map(|t| t.id.clone())
            .collect();
        let mut ended = Vec::new();
        for id in held {
            let one = self.system(now, SystemActor::Reaper, |tx| {
                let decision = decide_expiry(tx.task(&id)?, now);
                tx.expire(&id, decision)
            })?;
            ended.extend(one);
        }
        Ok(ended)
    }

    async fn expire_all(&self, now: Timestamp) -> StoreResult<Vec<ExpiredLease>> {
        self.system(now, SystemActor::Admin, |tx| {
            let held: Vec<TaskId> = tx
                .st
                .tasks
                .values()
                .filter(|t| t.status() == Status::InProgress)
                .map(|t| t.id.clone())
                .collect();
            let mut ended = Vec::new();
            for id in held {
                let decision = decide_expire_all(tx.task(&id)?);
                ended.extend(tx.expire(&id, decision)?);
            }
            Ok(ended)
        })
    }

    async fn changes_since(
        &self,
        since: Versionstamp,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<ChangeSet>> {
        Ok(self
            .lock()
            .feed
            .iter()
            .filter(|c| c.versionstamp >= since)
            .take(count(limit.get().min(MAX_CHANGES))?)
            .cloned()
            .collect())
    }

    async fn deferrals_ended(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> StoreResult<Vec<TaskId>> {
        let st = self.lock();
        let ended = |t: Option<Timestamp>| t.is_some_and(|t| t > after && t <= until);
        Ok(st
            .tasks
            .values()
            .filter(|t| t.status() == Status::Open)
            .filter(|t| ended(t.defer_until) || ended(st.parent_defer_until(&t.id)))
            .map(|t| t.id.clone())
            .collect())
    }

    async fn status(&self) -> StoreResult<DatabaseStatus> {
        Ok(DatabaseStatus {
            surrealdb_version: "memstore".into(),
            schema_version: SchemaVersion(1),
        })
    }

    async fn projects(&self) -> StoreResult<Vec<Project>> {
        Ok(self.lock().projects.values().cloned().collect())
    }

    async fn project(&self, key: &ProjectKey) -> StoreResult<Project> {
        self.lock()
            .projects
            .get(key)
            .cloned()
            .ok_or_else(|| StoreError::NotFound(Missing::Project(key.clone())))
    }

    async fn project_for_repo(&self, repo: &RepoMatch) -> StoreResult<Project> {
        self.lock()
            .projects
            .values()
            .find(|p| p.repos.contains(repo))
            .cloned()
            .ok_or(StoreError::NotFound(Missing::RepoProject))
    }

    async fn create_project(
        &self,
        ctx: &WriteContext,
        key: ProjectKey,
        name: ProjectName,
        respond: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        self.write(ctx, respond, |tx| {
            if tx.st.projects.contains_key(&key) {
                return Err(StoreError::ProjectExists(key));
            }
            let project = Project {
                key: key.clone(),
                name,
                repos: Vec::new(),
                next_number: muster_core::TaskNumber::FIRST,
                roadmap: None,
                created_at: tx.now,
            };
            tx.st.projects.insert(key, project.clone());
            Ok(project)
        })
    }

    async fn map_repo(
        &self,
        ctx: &WriteContext,
        key: &ProjectKey,
        repo: RepoMatch,
        respond: Respond<'_, Project>,
    ) -> StoreResult<Written<Project>> {
        self.write(ctx, respond, |tx| {
            if !tx.st.projects.contains_key(key) {
                return Err(StoreError::NotFound(Missing::Project(key.clone())));
            }
            // A remote maps to one project, and a path on one machine to one.
            if let Some(holder) = tx
                .st
                .projects
                .values()
                .find(|p| p.key != *key && p.repos.contains(&repo))
            {
                return Err(StoreError::RepoMapped(holder.key.clone()));
            }
            let project = tx
                .st
                .projects
                .get_mut(key)
                .ok_or_else(|| StoreError::NotFound(Missing::Project(key.clone())))?;
            if !project.repos.contains(&repo) {
                project.repos.push(repo);
            }
            Ok(project.clone())
        })
    }

    async fn subscribe(
        &self,
        ctx: &WriteContext,
        subscription: Subscription,
        respond: Respond<'_, Subscription>,
    ) -> StoreResult<Written<Subscription>> {
        self.write(ctx, respond, |tx| {
            if let Some(project) = &subscription.project
                && !tx.st.projects.contains_key(project)
            {
                return Err(StoreError::NotFound(Missing::Project(project.clone())));
            }
            tx.st.subscriptions.insert(
                (subscription.agent.clone(), subscription.project.clone()),
                subscription.clone(),
            );
            Ok(subscription)
        })
    }

    async fn extend_subscription(
        &self,
        ctx: &WriteContext,
        project: Option<&ProjectKey>,
        notices: BTreeSet<NoticeKind>,
        respond: Respond<'_, Subscription>,
    ) -> StoreResult<Written<Subscription>> {
        self.write(ctx, respond, |tx| {
            if let Some(project) = project
                && !tx.st.projects.contains_key(project)
            {
                return Err(StoreError::NotFound(Missing::Project(project.clone())));
            }
            let key = (ctx.agent.clone(), project.cloned());
            let current = tx.st.subscriptions.get(&key).cloned();
            let whole = Subscription {
                agent: ctx.agent.clone(),
                project: project.cloned(),
                notices,
                expires_at: None,
            }
            .added_to(current, ctx.now);
            tx.st.subscriptions.insert(key, whole.clone());
            Ok(whole)
        })
    }

    async fn unsubscribe(
        &self,
        ctx: &WriteContext,
        agent: &AgentId,
        project: Option<&ProjectKey>,
        respond: Respond<'_, ()>,
    ) -> StoreResult<Written<()>> {
        self.write(ctx, respond, |tx| {
            tx.st
                .subscriptions
                .remove(&(agent.clone(), project.cloned()));
            Ok(())
        })
    }

    async fn subscriptions(&self, now: Timestamp) -> StoreResult<Vec<Subscription>> {
        Ok(self
            .lock()
            .subscriptions
            .values()
            .filter(|s| s.expires_at.is_none_or(|e| e > now))
            .cloned()
            .collect())
    }

    async fn write_notices(&self, notices: Vec<NewNotice>) -> StoreResult<Vec<Notice>> {
        for notice in &notices {
            notice.check()?;
        }
        let mut st = self.lock();
        let mut next = st.next_notice;
        let mut written: Vec<Notice> = Vec::new();
        for notice in notices {
            // Written once: recipient, kind, task (none for `health`) and source.
            let repeat = st.notices.values().chain(&written).any(|n| {
                n.agent == notice.agent
                    && n.kind == notice.kind
                    && n.task == notice.task
                    && n.source == notice.source
            });
            if repeat {
                continue;
            }
            written.push(notice.numbered(next));
            next = next.next().ok_or(Internal::Exhausted("notice numbers"))?;
        }
        for notice in &written {
            let key = (notice.agent.clone(), notice.number);
            if st.push.contains_key(&notice.agent) {
                st.push_owed.insert(key.clone(), 0);
            }
            st.notices.insert(key, notice.clone());
        }
        st.next_notice = next;
        Ok(written)
    }

    async fn raise_notice_counter(&self, next: NoticeNumber) -> StoreResult<()> {
        let mut st = self.lock();
        st.next_notice = st.next_notice.max(next);
        Ok(())
    }

    async fn notice_counter(&self) -> StoreResult<NoticeNumber> {
        Ok(self.lock().next_notice.max(NoticeNumber::FIRST))
    }

    async fn inbox(&self, query: &InboxQuery) -> StoreResult<Inbox> {
        let st = self.lock();
        let read = st
            .inbox_read
            .get(&query.agent)
            .copied()
            .unwrap_or(NoticeNumber::NONE);
        let after = query.after.unwrap_or(read);
        let limit = count(query.limit.get())?;
        let mut notices: Vec<Notice> = st
            .notices
            .iter()
            .filter(|((agent, number), _)| *agent == query.agent && *number > after)
            .take(limit.saturating_add(1))
            .map(|(_, n)| n.clone())
            .collect();
        let more = notices.len() > limit;
        notices.truncate(limit);
        Ok(Inbox {
            notices,
            read,
            more,
        })
    }

    async fn mark_inbox_read(
        &self,
        ctx: &WriteContext,
        through: NoticeNumber,
        respond: Respond<'_, NoticeNumber>,
    ) -> StoreResult<Written<NoticeNumber>> {
        self.write(ctx, respond, |tx| {
            if through >= tx.st.next_notice {
                return Err(StoreError::NoticeUnwritten(through));
            }
            let read = tx.st.inbox_read.entry(ctx.agent.clone()).or_default();
            *read = (*read).max(through);
            Ok(*read)
        })
    }

    async fn set_push(
        &self,
        ctx: &WriteContext,
        target: Option<PushTarget>,
        respond: Respond<'_, Option<PushTarget>>,
    ) -> StoreResult<Written<Option<PushTarget>>> {
        self.write(ctx, respond, |tx| {
            match &target {
                Some(t) => tx.st.push.insert(ctx.agent.clone(), t.clone()),
                None => tx.st.push.remove(&ctx.agent),
            };
            Ok(target)
        })
    }

    async fn set_push_if_unset(
        &self,
        ctx: &WriteContext,
        target: PushTarget,
        respond: Respond<'_, Option<PushTarget>>,
    ) -> StoreResult<Written<Option<PushTarget>>> {
        self.write(ctx, respond, |tx| {
            Ok(Some(
                tx.st
                    .push
                    .entry(ctx.agent.clone())
                    .or_insert(target)
                    .clone(),
            ))
        })
    }

    async fn push_target(&self, agent: &AgentId) -> StoreResult<Option<PushTarget>> {
        Ok(self.lock().push.get(agent).cloned())
    }

    async fn purge_requests(&self, before: Timestamp) -> StoreResult<u64> {
        let mut st = self.lock();
        let kept = st.requests.len();
        st.requests.retain(|_, r| r.created_at >= before);
        u64::try_from(kept - st.requests.len()).map_err(|_| Internal::Exhausted("a count").into())
    }

    async fn purge_notices(&self, before: Timestamp) -> StoreResult<u64> {
        let mut st = self.lock();
        let kept = st.notices.len();
        st.notices.retain(|_, n| n.created_at >= before);
        let State {
            notices,
            push_owed,
            push_gave_up,
            ..
        } = &mut *st;
        push_owed.retain(|key, _| notices.contains_key(key));
        push_gave_up.retain(|key, _| notices.contains_key(key));
        u64::try_from(kept - st.notices.len()).map_err(|_| Internal::Exhausted("a count").into())
    }

    async fn owing_recipients(&self) -> StoreResult<Vec<Owing>> {
        let st = self.lock();
        let mut owing: Vec<Owing> = Vec::new();
        // In key order, so each agent's first key is its first owed notice.
        for key @ (agent, number) in st.push_owed.keys() {
            let created_at = st.notices[key].created_at;
            if let Some(last) = owing.last_mut().filter(|last| last.agent == *agent) {
                last.oldest = last.oldest.min(created_at);
            } else {
                owing.push(Owing {
                    agent: agent.clone(),
                    first: *number,
                    oldest: created_at,
                });
            }
        }
        Ok(owing)
    }

    async fn pending_pushes(
        &self,
        agent: &AgentId,
        after: NoticeNumber,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<PendingPush>> {
        let st = self.lock();
        let limit = count(limit.get())?;
        Ok(st
            .push_owed
            .range((Bound::Excluded((agent.clone(), after)), Bound::Unbounded))
            .take_while(|((owner, _), _)| owner == agent)
            .filter_map(|(key, tries)| {
                st.notices.get(key).map(|notice| PendingPush {
                    notice: notice.clone(),
                    tries: *tries,
                })
            })
            .take(limit)
            .collect())
    }

    async fn settle_pushes(
        &self,
        agent: &AgentId,
        numbers: &[NoticeNumber],
        settled: PushSettled,
    ) -> StoreResult<()> {
        let mut st = self.lock();
        for number in numbers {
            let key = (agent.clone(), *number);
            match settled {
                PushSettled::Done => {
                    st.push_owed.remove(&key);
                }
                PushSettled::Failed => {
                    if let Some(tries) = st.push_owed.get_mut(&key) {
                        *tries = tries.saturating_add(1);
                    }
                }
                PushSettled::GaveUp(at) => {
                    if st.push_owed.remove(&key).is_some() {
                        st.push_gave_up.insert(key, at);
                    }
                }
            }
        }
        Ok(())
    }

    async fn push_backlog(&self, since: Timestamp) -> StoreResult<PushBacklog> {
        let st = self.lock();
        let pending = st.push_owed.len();
        let mut gave_up: Vec<muster_store::GivenUpPushes> = Vec::new();
        // Like the owed pushes, these are in recipient order.
        for ((agent, _), &at) in &st.push_gave_up {
            if at < since {
                continue;
            }
            if let Some(last) = gave_up.last_mut().filter(|last| last.agent == *agent) {
                last.count += 1;
                last.latest = last.latest.max(at);
            } else {
                gave_up.push(muster_store::GivenUpPushes {
                    agent: agent.clone(),
                    count: 1,
                    latest: at,
                });
            }
        }
        Ok(PushBacklog {
            pending: u64::try_from(pending).map_err(|_| Internal::Exhausted("a count"))?,
            gave_up,
        })
    }

    async fn unread_inboxes(&self) -> StoreResult<Option<Vec<UnreadInbox>>> {
        let st = self.lock();
        let mut unread = Vec::new();
        for (id, agent) in &st.agents {
            if agent.retired_at.is_some() {
                continue;
            }
            let read = st.inbox_read.get(id).copied().unwrap_or(NoticeNumber::NONE);
            let unread_here = st
                .notices
                .keys()
                .filter(|(to, number)| to == id && *number > read)
                .take(count(UNREAD_COUNTED)?)
                .count();
            if unread_here > 0 {
                unread.push(UnreadInbox {
                    agent: id.clone(),
                    unread: u64::try_from(unread_here)
                        .map_err(|_| Internal::Exhausted("a count"))?,
                    push: st.push.get(id).cloned(),
                    last_seen: agent.last_seen,
                });
            }
        }
        Ok(Some(unread))
    }

    /// Its feed has no copies of events: it only keeps the cut-off
    /// ([`MemStore::copies_purged_before`]).
    async fn purge_feed_copies(&self, before: Timestamp) -> StoreResult<u64> {
        self.lock().copies_purged_before = Some(before);
        Ok(0)
    }

    async fn retire_agents(&self, before: Timestamp) -> StoreResult<Vec<AgentId>> {
        let now = self.clock.now();
        let mut st = self.lock();
        let mut retired = Vec::new();
        for (id, agent) in &mut st.agents {
            if agent.retired_at.is_none() && agent.last_seen < before {
                agent.retired_at = Some(now);
                retired.push(id.clone());
            }
        }
        Ok(retired)
    }

    async fn agents(&self, scope: AgentScope) -> StoreResult<Vec<Agent>> {
        Ok(self
            .lock()
            .agents
            .values()
            .filter(|a| scope == AgentScope::WithRetired || a.retired_at.is_none())
            .cloned()
            .collect())
    }

    async fn touch_agent(&self, report: AgentReport<'_>, now: Timestamp) -> StoreResult<()> {
        let mut st = self.lock();
        match st.agents.get_mut(report.agent) {
            None => {
                st.agents.insert(
                    report.agent.clone(),
                    Agent {
                        id: report.agent.clone(),
                        kind: report.kind,
                        model: report.model.map(str::to_owned),
                        launcher: report.launcher.map(str::to_owned),
                        run: report.run.map(str::to_owned),
                        orchestrator: report.orchestrator.cloned(),
                        first_seen: now,
                        last_seen: now,
                        retired_at: None,
                    },
                );
            }
            Some(agent) if now.duration_since(agent.last_seen) >= Agent::LAST_SEEN_EVERY => {
                agent.last_seen = now;
                agent.kind = report.kind;
                agent.model = report.model.map(str::to_owned);
                agent.launcher = report.launcher.map(str::to_owned);
                agent.run = report.run.map(str::to_owned);
                agent.orchestrator = report.orchestrator.cloned();
                agent.retired_at = None;
            }
            Some(_) => {}
        }
        Ok(())
    }

    async fn record_machine_sample(
        &self,
        ctx: &WriteContext,
        reading: MachineReading,
        respond: Respond<'_, MachineSample>,
    ) -> StoreResult<Written<MachineSample>> {
        self.write(ctx, respond, |tx| {
            let sample = MachineSample {
                machine: ctx.agent.machine().clone(),
                at: ctx.now,
                reading,
            };
            tx.st
                .machine_samples
                .insert((sample.machine.clone(), sample.at), sample.reading.clone());
            Ok(sample)
        })
    }

    async fn machine_samples(&self, since: Timestamp) -> StoreResult<Vec<MachineSample>> {
        Ok(self
            .lock()
            .machine_samples
            .iter()
            .filter(|((_, at), _)| *at >= since)
            .map(|((machine, at), reading)| MachineSample {
                machine: machine.clone(),
                at: *at,
                reading: reading.clone(),
            })
            .collect())
    }

    async fn purge_machine_samples(&self, before: Timestamp) -> StoreResult<u64> {
        let mut st = self.lock();
        let kept = st.machine_samples.len();
        st.machine_samples.retain(|(_, at), _| *at >= before);
        u64::try_from(kept - st.machine_samples.len())
            .map_err(|_| Internal::Exhausted("a count").into())
    }
}

/// [`add_sourced_note`], with no source.
fn add_note(tx: &mut Tx<'_>, task: &TaskId, kind: NoteKind, body: String) -> StoreResult<Note> {
    add_sourced_note(tx, task, kind, body, None)
}

/// Attaches a note by the transaction's actor, with its `note_added` event.
fn add_sourced_note(
    tx: &mut Tx<'_>,
    task: &TaskId,
    kind: NoteKind,
    body: String,
    source: Option<NoteSource>,
) -> StoreResult<Note> {
    let Actor::Agent(author) = tx.actor.clone() else {
        return Err(StoreError::Invariant(
            muster_core::InvariantViolation::StatusAndClaim,
        ));
    };
    let note = Note {
        task: task.clone(),
        author,
        kind,
        body,
        created_at: tx.now,
        source,
    };
    record_note(tx, &note)?;
    Ok(note)
}

fn record_note(tx: &mut Tx<'_>, note: &Note) -> StoreResult<()> {
    tx.event(
        &note.task,
        EventVerb::NoteAdded,
        None,
        Some(json!({"kind": note.kind, "author": note.author})),
    )?;
    // The note takes its `note_added` event's place, so notes read back in commit order
    // whatever the clock did (docs/data-model.md).
    let place = tx
        .entries
        .last()
        .and_then(|e| e.task.as_ref())
        .map(|t| t.position)
        .ok_or(Internal::Exhausted("event places"))?;
    let seq = u64::try_from(tx.st.notes.len()).map_err(|_| Internal::Exhausted("note ids"))?;
    tx.st.notes.push(StoredNote {
        note: note.clone(),
        place,
        seq,
    });
    Ok(())
}
