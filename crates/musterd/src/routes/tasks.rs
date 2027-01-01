//! Tasks: the lists and searches, one task with its history, and creating and editing one.

use core::num::{NonZeroU32, NonZeroU64};
use core::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use futures_util::stream::{self, StreamExt as _, TryStreamExt as _};
use muster_api::{
    CreateTaskBody, CreatedTaskView, EditTaskBody, Graph, GraphParams, GraphTask, HistoryView,
    LinkView, ListParams, NoteView, PlaceView, ReadyParams, SearchHitView, SearchParams,
    SearchResults, ShowParams, TaskDetail, TaskList, TaskView,
};
use muster_core::{ExitCode, Note, Task, TaskId, is_person};
use muster_store::{
    EditGuard, HistoryRequest, Missing, NewTask, ProcedureStart, ReadyQuery, SearchHit,
    ShowRequest, Store, StoreError, StoreResult, TaskFilter, TaskPatch, TransactionTimedOut,
    Written,
};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::Instant;

use super::similar;
use super::support::{
    Launcher, Query, Seen, TaskPath, Write, bad_input, json, reply, stored, task_view,
};
use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::metrics::Metrics;
use crate::search_index::{IndexState, NotReady};

/// How many tasks `ready` and `search` list when the request names no limit.
const DEFAULT_LIMIT: NonZeroU32 = NonZeroU32::new(20).unwrap();
/// How many tasks `list` gives a page when the request names no limit.
const LIST_DEFAULT: NonZeroU32 = NonZeroU32::new(100).unwrap();
/// How much task text (`Task::text_len`, in characters) one page of `list`, `ready` or
/// `search` holds: the page ends with the task that takes it to 4 MiB or past it, so it is
/// shorter than its limit when its tasks are large, and holds one task however large. A page
/// of `show`'s notes, and one of its events, is cut the same way by its own text.
/// Counted by count alone, 8 clients reading pages of 25 tasks with 1 MiB bodies took
/// `musterd` to its 368M limit (GitHub #393).
pub(crate) const PAGE_BYTES: NonZeroU64 = NonZeroU64::new(4 << 20).unwrap();

/// How many searches across every project `musterd` runs at once: one. At N4's scale each holds
/// over 100 MiB until its deadline, and none answers within it (S7's), so a second would only
/// double what `musterd` needs.
const ACROSS_AT_ONCE: usize = 1;
/// How long a search across every project waits for its turn before it is answered busy. With
/// the store's 2 s for the search itself that is 2.4 s, which leaves 100 ms of the 2.5 s the CLI
/// gives an attempt for the network and the answer. After a longer wait, an answer can come once
/// the CLI has stopped listening. The margin needs the store's timeout at 2.1 s or less: revisit
/// this wait if that timeout ever becomes configurable.
const ACROSS_WAIT: Duration = Duration::from_millis(400);
/// How many pages of tasks and of task histories `musterd` reads and encodes at once, in all.
/// With notes near the 4 MiB body cap, 4 peaked at 302 MiB of the 368M limit, and 6 or 8
/// reached it (docs/operations.md, "SurrealDB at N4's scale").
pub(super) const PAGES_AT_ONCE: usize = 4;
/// How long such a page waits for its turn before it is answered busy. Longer than a search's:
/// a page is usually read in far less than the store's 2 s, the CLI doesn't send a busy read
/// again, and at 400 ms 10 to 23 of 32 `muster` reads started at once were busy. It leaves
/// 1.5 s of the CLI's 2.5 s attempt; a read that takes longer is sent again by the CLI.
const PAGE_WAIT: Duration = Duration::from_secs(1);
/// How many of a search's hits have their task read at once. One at a time, 500 hits' reads
/// took about 0.5 s at 100,000 tasks and 0.5 to 2 s at N4; 8 at a time, 0.1 to 0.2 s
/// (GitHub #402).
const HIT_READS_AT_ONCE: usize = 8;

/// The cap on searches across every project at once (GitHub #151).
///
/// Such a search holds what the store has sent of every project's hits until it answers or its
/// deadline drops it, which at N4's scale is over 100 MiB each: 8 at once took `musterd` to
/// 580 MiB (docs/operations.md, "SurrealDB at N4's scale"). So at most
/// [`ACROSS_AT_ONCE`] runs, and another waits for a turn up to [`ACROSS_WAIT`], then is answered
/// busy (503, exit 5, with `Retry-After`). A search in one project is never held here: it costs
/// `musterd` little.
#[derive(Debug)]
pub(crate) struct SearchGate {
    across: Semaphore,
    wait: Duration,
}

impl Default for SearchGate {
    fn default() -> Self {
        Self::new(ACROSS_AT_ONCE, ACROSS_WAIT)
    }
}

impl SearchGate {
    /// A gate that lets `at_once` searches across every project run, and has another wait up to
    /// `wait` for its turn.
    pub(crate) fn new(at_once: usize, wait: Duration) -> Self {
        Self {
            across: Semaphore::new(at_once),
            wait,
        }
    }

    /// Runs `search`, one across every project, in a turn held until it is done. When none
    /// comes free within the wait, the answer is busy and `search` never starts.
    pub(crate) async fn run<T>(&self, search: impl Future<Output = ApiResult<T>>) -> ApiResult<T> {
        let _turn = self.across().await?;
        search.await
    }

    /// A turn for a search across every project, held until the permit is dropped; busy if none
    /// comes free within the wait.
    pub(crate) async fn across(&self) -> ApiResult<SemaphorePermit<'_>> {
        turn(
            &self.across,
            self.wait,
            "too many searches across every project at once: try again, or name a project",
        )
        .await
    }
}

/// One pool for `list`, `show` with notes or events, and a project's graph. At 32 clients these
/// pages can take `musterd` to its 368M limit even with the 4 MiB cut (GitHub #464). The store
/// measures a page inside the snapshot that reads it, so the route treats any such page as
/// potentially large, even with a limit of one. A plain `show` reads no page and takes no turn.
#[derive(Debug)]
pub(crate) struct PageGate(Semaphore);

impl Default for PageGate {
    fn default() -> Self {
        Self(Semaphore::new(PAGES_AT_ONCE))
    }
}

impl PageGate {
    /// Take a turn before the store read and keep it through JSON serialization.
    pub(super) async fn page(&self) -> ApiResult<SemaphorePermit<'_>> {
        turn(
            &self.0,
            PAGE_WAIT,
            "too many task lists or histories at once: try again",
        )
        .await
    }

    /// The same turn, for a project's graph.
    pub(super) async fn graph(&self) -> ApiResult<SemaphorePermit<'_>> {
        turn(
            &self.0,
            PAGE_WAIT,
            "too many project graphs, task lists or histories at once: try again",
        )
        .await
    }

    /// The same turn, for a search from the index: it holds its hits' tasks as a page does.
    pub(super) async fn search(&self) -> ApiResult<SemaphorePermit<'_>> {
        turn(
            &self.0,
            PAGE_WAIT,
            "too many searches, task lists or histories at once: try again",
        )
        .await
    }
}

/// A turn at `gate`, held until the permit is dropped; `busy` if none comes free in `wait`.
pub(super) async fn turn<'a>(
    gate: &'a Semaphore,
    wait: Duration,
    busy: &'static str,
) -> ApiResult<SemaphorePermit<'a>> {
    match tokio::time::timeout(wait, gate.acquire()).await {
        Ok(Ok(turn)) => Ok(turn),
        // The semaphore is never closed, so only the wait can run out.
        Ok(Err(_)) | Err(_) => Err(ApiError::new(ExitCode::Busy, busy)),
    }
}

fn views(tasks: &[Task]) -> Vec<TaskView> {
    tasks.iter().map(TaskView::from).collect()
}

fn ready_params(mut q: Query) -> ApiResult<ReadyParams> {
    let params = ReadyParams {
        project: q.one("project")?,
        label: q.all("label")?,
        limit: q.count("limit")?,
        by: q.one("by")?,
    };
    q.finish()?;
    super::later::by_roadmap(params.by)?;
    Ok(params)
}

fn list_params(mut q: Query) -> ApiResult<ListParams> {
    let params = ListParams {
        project: q.one("project")?,
        status: q.all("status")?.into_iter().collect(),
        label: q.all("label")?,
        claimed_by: q.one("claimed_by")?,
        limit: q.count("limit")?,
        after: q.one("after")?,
    };
    q.finish()?;
    muster_api::check_task_limit(params.limit).map_err(|e| bad_input(e.to_string()))?;
    Ok(params)
}

fn search_params(mut q: Query) -> ApiResult<SearchParams> {
    let text = q.one("q")?;
    let params = SearchParams {
        q: text.ok_or_else(|| {
            crate::error::ApiError::new(muster_core::ExitCode::BadInput, "q: search text is needed")
        })?,
        project: q.one("project")?,
        limit: q.count("limit")?,
        similar: q.flag("similar")?,
    };
    q.finish()?;
    if params.similar && params.project.is_none() {
        return Err(bad_input("similar needs a project"));
    }
    Ok(params)
}

fn show_params(mut q: Query) -> ApiResult<ShowParams> {
    let params = ShowParams {
        events: q.flag("events")?,
        notes: q.flag("notes")?,
        events_limit: q.count("events_limit")?,
        events_after: q.values_of("events_after")?,
        notes_limit: q.count("notes_limit")?,
        notes_after: q.values_of("notes_after")?,
        outside: q.flag("outside")?,
    };
    q.finish()?;
    if params.outside && !params.notes {
        return Err(bad_input("outside needs notes=true"));
    }
    Ok(params)
}

/// The page of `list` (`notes` or `events`) that a show asks for: none unless the list is
/// `included`, which its limit and cursor need.
fn history_request(
    list: &str,
    included: bool,
    limit: Option<NonZeroU32>,
    after: Option<&str>,
) -> ApiResult<Option<HistoryRequest>> {
    if !included {
        if limit.is_some() || after.is_some() {
            return Err(bad_input(format!(
                "{list}_limit and {list}_after need {list}=true"
            )));
        }
        return Ok(None);
    }
    let limit = limit.unwrap_or(muster_api::MAX_HISTORY);
    if limit > muster_api::MAX_HISTORY {
        return Err(bad_input(format!(
            "{list}_limit is at most {}",
            muster_api::MAX_HISTORY
        )));
    }
    let after = after
        .map(str::parse)
        .transpose()
        .map_err(|e| bad_input(format!("{list}_after: {e}")))?;
    Ok(Some(HistoryRequest { after, limit }))
}

/// `GET /v1/ready`.
pub(super) async fn ready<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    query: Query,
) -> ApiResult<Response> {
    let params = ready_params(query)?;
    let query = ReadyQuery {
        project: params.project,
        labels: params.label.into_iter().collect(),
        limit: params.limit.unwrap_or(DEFAULT_LIMIT),
    };
    let tasks = state
        .store()
        .ready_within(&query, state.now(), PAGE_BYTES)
        .await?;
    json(&TaskList {
        tasks: views(&tasks),
        next: None,
    })
}

/// `GET /v1/tasks`: one page in id order, with `next` when more follow. The page is cut at
/// [`PAGE_BYTES`] as well as at its limit, and `next` is then its last task too.
pub(super) async fn list<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    query: Query,
) -> ApiResult<Response> {
    let params = list_params(query)?;
    let page = params.limit.unwrap_or(LIST_DEFAULT);
    let filter = TaskFilter {
        project: params.project,
        statuses: params.status,
        labels: params.label.into_iter().collect(),
        claimed_by: params.claimed_by,
        after: params.after,
        limit: Some(page),
    };
    let _turn = state.pages().page().await?;
    let page = state.store().task_page(&filter, PAGE_BYTES).await?;
    let next = page
        .more
        .then(|| page.tasks.last().map(|t| t.id.clone()))
        .flatten();
    json(&TaskList {
        tasks: views(&page.tasks),
        next,
    })
}

/// `GET /v1/search`: one hit per task, ranked by the search index `musterd` keeps
/// (docs/search-index.md), each with its task as the store has it now. A search takes a turn of
/// [`PageGate`]'s, as a page of tasks does: what it holds is its hits' tasks, up to
/// [`PAGE_BYTES`] of them. With no index kept (no `search_index`), the store searches, as before
/// the index, a search across every project in a turn of [`SearchGate`]'s; but a search for
/// similar titles ([`similar`]) needs the index.
pub(super) async fn search<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    query: Query,
) -> ApiResult<Response> {
    let params = search_params(query)?;
    if matches!(state.search().state(), IndexState::Off) && !params.similar {
        let answer = store_search_answer(&state, &params);
        return match params.project {
            Some(_) => answer.await,
            None => state.searches().run(answer).await,
        };
    }
    let _turn = state.pages().search().await?;
    index_search_answer(&state, &params).await
}

/// How long a search waits for the index to take in every write handed over before it
/// ([`crate::search_index::Indexer::fresh`]) before it is answered busy: half the store's 2 s
/// for the whole search, which leaves the other half for the search and its hits' reads.
const FRESH_WAIT: Duration = Duration::from_secs(1);

/// The index's search and each hit's task, all within the store's deadline for a search
/// ([`Store::transaction_timeout`] from its start), as the store's search was.
async fn index_search_answer<S: Store + 'static>(
    state: &AppState<S>,
    params: &SearchParams,
) -> ApiResult<Response> {
    let store = state.store();
    let until = Instant::now() + store.transaction_timeout();
    // An unknown project is 404, as the store's search answered: the index has no hit in it,
    // which can't be told from a project with no match.
    if let Some(project) = &params.project {
        tokio::time::timeout_at(until, store.project(project))
            .await
            .map_err(|_| search_timeout())?
            .map_err(search_error)?;
    }
    let wait = until.min(Instant::now() + FRESH_WAIT);
    let index = match tokio::time::timeout_at(wait, state.search().fresh()).await {
        Ok(Ok(index)) => index,
        Ok(Err(not_ready)) => return Err(not_ready_error(&not_ready)),
        Err(_) => return Err(not_ready_error(&NotReady::Behind)),
    };
    let project = params.project.clone();
    let text = params.q.clone();
    let limit = params
        .limit
        .unwrap_or(DEFAULT_LIMIT)
        .min(muster_api::MAX_TASKS);
    let titles = params.similar;
    let search = async move {
        if let Some(project) = project.clone().filter(|_| titles) {
            let found = similar::similar_tasks(store, index, project, text).await?;
            let most = usize::try_from(limit.get()).unwrap_or(usize::MAX);
            return Ok(similar::hits(found, most));
        }
        let found = similar::in_index(move || index.search(project.as_ref(), &text, limit)).await?;
        Ok::<_, ApiError>(
            found
                .into_iter()
                .map(|hit| SearchHit {
                    task: hit.task,
                    matched: hit.matched,
                })
                .collect(),
        )
    };
    let hits = searched(
        search,
        until.saturating_duration_since(Instant::now()),
        state.metrics(),
        |ids| async move { store.text_lens(&ids).await },
        |id| async move { store.task(&id).await },
    )
    .await?;
    json(&SearchResults { hits })
}

/// Why a search can't use the index, as an answer: while it builds, 503 (exit 6) with a
/// message that says so, which the CLI's retries cover; while it can't yet take in the writes
/// handed over before the search, busy (exit 5), never an answer without them.
fn not_ready_error(not_ready: &NotReady) -> ApiError {
    match not_ready {
        NotReady::Building => ApiError::new(
            ExitCode::Unreachable,
            "the search index is building: try again in a minute",
        ),
        NotReady::Behind => ApiError::new(
            ExitCode::Busy,
            "the search index is still taking in recent writes: try again",
        ),
        // Only a search for similar titles gets here: the store answers any other.
        NotReady::Off => ApiError::new(
            ExitCode::Unreachable,
            "a search for similar titles needs the search index, and this musterd keeps none: set \
             `search_index` in its musterd.toml to a directory it can write, and restart it",
        ),
        other => ApiError::new(ExitCode::Unreachable, other.to_string()),
    }
}

/// The store's own full-text search and each hit's task, as [`search`] answers them with no
/// index, all within the store's deadline for the search ([`Store::transaction_timeout`] from
/// its start, GitHub #402).
async fn store_search_answer<S: Store + 'static>(
    state: &AppState<S>,
    params: &SearchParams,
) -> ApiResult<Response> {
    let store = state.store();
    let search = store.search(
        params.project.as_ref(),
        &params.q,
        params
            .limit
            .unwrap_or(DEFAULT_LIMIT)
            .min(muster_api::MAX_TASKS),
    );
    let hits = searched(
        search,
        store.transaction_timeout(),
        state.metrics(),
        |ids| async move { store.text_lens(&ids).await },
        |id| async move { store.task(&id).await },
    )
    .await?;
    json(&SearchResults { hits })
}

fn search_timeout() -> ApiError {
    ApiError::new(
        ExitCode::Unreachable,
        "search timed out. Try fewer or rarer words or specify --project",
    )
}

/// Store telemetry already counts a call that reached its own deadline.
pub(super) fn search_error(error: StoreError) -> ApiError {
    match error {
        StoreError::Unavailable(source) if source.is::<TransactionTimedOut>() => search_timeout(),
        other => other.into(),
    }
}

/// A search's error as its answer: the store's as [`search_error`] maps it, the index's as it is.
trait SearchFailure {
    fn answer(self) -> ApiError;
}

impl SearchFailure for StoreError {
    fn answer(self) -> ApiError {
        search_error(self)
    }
}

impl SearchFailure for ApiError {
    fn answer(self) -> ApiError {
        self
    }
}

/// `search`, then the hits that fit in [`PAGE_BYTES`] by their tasks' sizes (`sizes`, one
/// read), then their tasks ([`hit_views`]), all done within `budget` counted from the
/// search's start, not from its end.
async fn searched<E, Z, ZFut, F, Fut>(
    search: impl Future<Output = Result<Vec<SearchHit>, E>>,
    budget: Duration,
    metrics: &Metrics,
    sizes: Z,
    read: F,
) -> ApiResult<Vec<SearchHitView>>
where
    E: SearchFailure,
    Z: FnOnce(Vec<TaskId>) -> ZFut,
    ZFut: Future<Output = StoreResult<Vec<u64>>>,
    F: Fn(TaskId) -> Fut,
    Fut: Future<Output = StoreResult<Task>>,
{
    let until = Instant::now() + budget;
    let fitting = async {
        let mut found = search.await.map_err(SearchFailure::answer)?;
        let lens = sizes(found.iter().map(|hit| hit.task.clone()).collect())
            .await
            .map_err(search_error)?;
        found.truncate(muster_store::within_bytes(lens, PAGE_BYTES));
        hit_views(found, read).await
    };
    tokio::time::timeout_at(until, fitting).await.map_err(|_| {
        metrics.search_reads_timed_out();
        search_timeout()
    })?
}

/// The hits with their tasks, in the search's order, [`HIT_READS_AT_ONCE`] tasks read at a
/// time. A hit whose task the store doesn't have is left out: the index may name one the
/// database no longer holds until it is built again.
///
/// Read one by one after the search, each with a deadline of its own, a large `limit` had no
/// bound: at N4 a search in one project for 500 hits took up to 2.8 s, past the CLI's 2.5 s
/// attempt.
async fn hit_views<F, Fut>(found: Vec<SearchHit>, read: F) -> ApiResult<Vec<SearchHitView>>
where
    F: Fn(TaskId) -> Fut,
    Fut: Future<Output = StoreResult<Task>>,
{
    let views: Vec<Option<SearchHitView>> = stream::iter(found)
        .map(|hit| {
            let task = read(hit.task);
            async move {
                let task = match task.await {
                    Ok(task) => task,
                    Err(StoreError::NotFound(Missing::Task(_))) => return Ok(None),
                    Err(e) => return Err(search_error(e)),
                };
                Ok::<_, ApiError>(Some(SearchHitView {
                    task: TaskView::from(&task),
                    matched: hit.matched.into_iter().map(Into::into).collect(),
                }))
            }
        })
        .buffered(HIT_READS_AT_ONCE)
        .try_collect()
        .await?;
    Ok(views.into_iter().flatten().collect())
}

/// `GET /v1/tasks/{id}`: the task, its edges in both directions, and a page each of its notes
/// and events when asked for, all from one read ([`Store::show`]). A page is cut at
/// [`PAGE_BYTES`] as well as at its limit; unpaged, `muster show` of a task with 25 MiB of
/// notes took `musterd` to its 368M limit (GitHub #443).
///
/// The text of a note from outside is withheld, and given only with `outside=true`, which only a
/// person may ask: the rule that decisions have ([`is_person`], docs/security.md).
pub(super) async fn show<S: Store + 'static>(
    State(state): State<AppState<S>>,
    Seen(agent): Seen,
    Launcher(launcher): Launcher,
    TaskPath(id): TaskPath,
    query: Query,
) -> ApiResult<Response> {
    let params = show_params(query)?;
    // Before the read: who asks decides it, whatever the task has.
    if params.outside && !is_person(&agent, launcher.as_deref()) && id.number.get() == 0 {
        return Err(bad_input(
            "only a person may read what was written outside (outside=true): an agent named \
             `human` that names no launcher",
        ));
    }
    let view = |n: &Note| {
        if params.outside {
            NoteView::whole(n)
        } else {
            NoteView::from(n)
        }
    };
    let request = ShowRequest {
        notes: history_request(
            "notes",
            params.notes,
            params.notes_limit,
            params.notes_after.as_deref(),
        )?,
        events: history_request(
            "events",
            params.events,
            params.events_limit,
            params.events_after.as_deref(),
        )?,
        bytes: PAGE_BYTES,
    };
    let _turn = if params.notes || params.events {
        Some(state.pages().page().await?)
    } else {
        None
    };
    // One read, one snapshot: the task, its edges, notes and events can't disagree.
    let detail = state.store().show(&id, &request).await?;
    let notes = params
        .notes
        .then(|| detail.notes.iter().map(view).collect());
    let events = if params.events {
        Some(
            detail
                .events
                .iter()
                .map(HistoryView::try_from)
                .collect::<Result<_, _>>()
                .map_err(|e| ApiError::internal(e.to_string()))?,
        )
    } else {
        None
    };
    json(&TaskDetail {
        task: TaskView::from(&detail.task),
        links: detail.links.iter().map(LinkView::from).collect(),
        notes,
        events,
        notes_next: detail.notes_next.map(|at| at.to_string()),
        events_next: detail.events_next.map(|at| at.to_string()),
        place: detail
            .place
            .as_ref()
            .map(PlaceView::try_from)
            .transpose()
            .map_err(|e| ApiError::internal(e.to_string()))?,
    })
}

/// The hops of a graph whose request names none.
const GRAPH_DEPTH: NonZeroU32 = NonZeroU32::new(3).unwrap();

/// `GET /v1/tasks/{id}/graph`: what blocks a task and what it blocks, bounded.
pub(super) async fn graph<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(root): TaskPath,
    mut query: Query,
) -> ApiResult<Response> {
    let params = GraphParams {
        depth: query.count("depth")?,
    };
    query.finish()?;
    let depth = params.depth.unwrap_or(GRAPH_DEPTH);
    let graph = state.store().graph(&root, depth).await?;
    let tasks = graph
        .tasks
        .into_iter()
        .map(|t| GraphTask {
            id: t.id,
            title: t.title,
            kind: t.kind.into(),
            status: t.status.into(),
            claimed_by: t.claimed_by,
            blocked_on: t.blocked_on.map(Into::into),
        })
        .collect();
    json(&Graph {
        root,
        tasks,
        links: graph.links.iter().map(LinkView::from).collect(),
        truncated: graph.truncated,
    })
}

/// `POST /v1/tasks`: the task, and up to three it looks like ([`similar::at_create`]).
pub(super) async fn create<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<CreateTaskBody>,
) -> ApiResult<Response> {
    let start = match body.procedure {
        Some(name) => Some(ProcedureStart {
            name,
            evidence: body.evidence,
        }),
        None if body.evidence.is_empty() => None,
        None => return Err(bad_input("evidence is for a procedure, and none is named")),
    };
    let new = NewTask {
        project: body.project,
        title: body.title,
        body: body.body,
        kind: body.kind,
        priority: body.priority,
        labels: body.labels,
        acceptance: body.acceptance,
        files: body.files,
        blocks: body.blocks,
        parent: body.parent,
    };
    // Before the commit, so that the answer stored with the write, which a retry gets, has them.
    let similar = similar::at_create(&state, &new).await;
    let respond = stored(StatusCode::CREATED, |task: &Task| CreatedTaskView {
        task: task_view(task),
        similar: similar.clone(),
    });
    let store = state.store();
    let written = match &start {
        Some(start) => store.create_task_with_run(&ctx, new, start, &respond).await,
        None => store.create_task(&ctx, new, &respond).await,
    }?;
    // The search index reads the task again once the database has committed it. A replay
    // hands over the first request's task too: answered before that request handed it over,
    // a search right after the replay would otherwise miss it.
    match &written {
        Written::Fresh(task) => {
            state.search().changed(&task.id);
            // A procedure that starts at a `task` step has spawned its task too.
            if let Some(spawned) = task.procedure.as_deref().and_then(|r| r.awaits.as_ref()) {
                state.search().changed(spawned);
            }
        }
        Written::Replayed(first) => {
            if let Some(id) = created_task(first) {
                state.search().changed(&id);
            }
        }
    }
    Ok(reply(written, &respond))
}

/// The task a stored answer of `create` names: its body is the task's view.
fn created_task(first: &muster_store::StoredResponse) -> Option<TaskId> {
    #[derive(serde::Deserialize)]
    struct Created {
        id: TaskId,
    }
    serde_json::from_slice::<Created>(&first.body)
        .ok()
        .map(|c| c.id)
}

/// `PATCH /v1/tasks/{id}`: refused while another agent holds the claim, unless `force`.
pub(super) async fn edit<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    Write { ctx, body }: Write<EditTaskBody>,
) -> ApiResult<Response> {
    let guard = if body.force {
        EditGuard::Force
    } else {
        EditGuard::RespectClaim
    };
    let patch = TaskPatch {
        title: body.title,
        body: body.body,
        priority: body.priority,
        add_labels: body.add_labels,
        remove_labels: body.remove_labels,
        acceptance: body.acceptance,
        files: body.files,
    };
    let respond = stored(StatusCode::OK, task_view);
    let written = state
        .store()
        .edit_task(&ctx, &id, patch, guard, &respond)
        .await?;
    state.search().changed(&id);
    Ok(reply(written, &respond))
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    const SHORT: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn the_turn_is_held_for_as_long_as_its_search_runs() {
        let gate = SearchGate::new(1, SHORT);
        let free = gate
            .run(async { Ok(gate.across.available_permits()) })
            .await
            .unwrap();
        assert_eq!(free, 0, "the search holds the turn");
        assert_eq!(gate.across.available_permits(), 1);
        // With the turn taken, a search is busy and never starts.
        let _running = gate.across().await.unwrap();
        let refused = gate
            .run::<()>(async { panic!("a search that ran without a turn") })
            .await
            .unwrap_err();
        assert_eq!(refused.problem().code(), ExitCode::Busy);
    }

    #[test]
    fn the_wait_and_the_search_leave_room_in_the_clis_attempt() {
        // 2.5 s: docs/concurrency.md, "Retries and timeouts". The margin is for the network and
        // the answer.
        let longest = SearchGate::default().wait + muster_store::TRANSACTION_TIMEOUT;
        let margin = Duration::from_millis(100);
        assert!(
            longest + margin <= Duration::from_millis(2500),
            "{longest:?}"
        );
    }

    #[tokio::test]
    async fn a_search_past_the_cap_waits_for_a_turn_then_is_busy() {
        let gate = SearchGate::new(2, SHORT);
        let first = gate.across().await.unwrap();
        let _second = gate.across().await.unwrap();
        let started = std::time::Instant::now();
        let refused = gate.across().await.unwrap_err();
        assert_eq!(refused.problem().code(), ExitCode::Busy);
        assert!(started.elapsed() >= SHORT, "it waited for a turn first");
        // A turn given back lets the next one in.
        drop(first);
        drop(gate.across().await.unwrap());
    }

    #[tokio::test]
    async fn a_waiting_search_runs_when_a_turn_comes_free_within_the_wait() {
        let gate = SearchGate::new(1, Duration::from_secs(5));
        let first = gate.across().await.unwrap();
        let (turn, ()) = tokio::join!(gate.across(), async {
            tokio::time::sleep(SHORT).await;
            drop(first);
        });
        drop(turn.unwrap());
    }

    /// A gate shared with spawned searches, as `AppState` shares it with the requests.
    fn shared(at_once: usize, wait: Duration) -> std::sync::Arc<SearchGate> {
        std::sync::Arc::new(SearchGate::new(at_once, wait))
    }

    #[tokio::test]
    async fn waiting_searches_get_their_turns_in_the_order_they_asked() {
        let gate = shared(1, Duration::from_secs(5));
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let running = gate.across().await.unwrap();
        let mut waiting = Vec::new();
        for n in 0..4 {
            let (gate, order) = (gate.clone(), order.clone());
            waiting.push(tokio::spawn(async move {
                let _turn = gate.across().await.unwrap();
                order.lock().unwrap().push(n);
                // Held a moment, so a search that jumped the queue would find it taken.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }));
            // Each is queued before the next asks.
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(running);
        for search in waiting {
            search.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3]);
    }

    #[tokio::test]
    async fn a_waiting_search_whose_client_went_away_gives_up_its_place() {
        let gate = shared(1, Duration::from_secs(5));
        let running = gate.across().await.unwrap();
        let gone = tokio::spawn({
            let gate = gate.clone();
            async move { drop(gate.across().await) }
        });
        tokio::time::sleep(SHORT).await;
        // axum drops a request's future when its client goes away.
        gone.abort();
        assert!(gone.await.unwrap_err().is_cancelled());
        let next = tokio::spawn({
            let gate = gate.clone();
            async move { gate.across().await.is_ok() }
        });
        tokio::time::sleep(SHORT).await;
        drop(running);
        assert!(next.await.unwrap(), "the next search got the turn");
        assert_eq!(gate.across.available_permits(), 1, "no turn was lost");
    }

    #[tokio::test]
    async fn a_turn_is_given_back_when_its_search_fails_or_panics() {
        let gate = shared(1, SHORT);
        let failed = gate
            .run::<()>(async { Err(ApiError::new(ExitCode::Busy, "the store's deadline")) })
            .await;
        assert!(failed.is_err());
        let panicked = tokio::spawn({
            let gate = gate.clone();
            async move {
                gate.run::<()>(async { panic!("a search that panics while it holds its turn") })
                    .await
            }
        });
        assert!(panicked.await.unwrap_err().is_panic());
        assert_eq!(gate.across.available_permits(), 1);
        drop(gate.across().await.unwrap());
    }

    #[tokio::test]
    async fn waiters_that_time_out_leave_the_queue_to_those_behind_them() {
        // Many searches queued at once: those past the wait are busy, and none keeps a turn.
        let gate = shared(1, SHORT);
        let running = gate.across().await.unwrap();
        let mut queued = Vec::new();
        for _ in 0..16 {
            let gate = gate.clone();
            queued.push(tokio::spawn(async move {
                gate.across().await.map(drop).is_err()
            }));
        }
        for search in queued {
            assert!(search.await.unwrap(), "busy once the wait ran out");
        }
        drop(running);
        assert_eq!(gate.across.available_permits(), 1);
        drop(gate.across().await.unwrap());
    }
}

#[cfg(test)]
mod hit_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use muster_core::SearchField;
    use muster_store::Missing;

    use super::*;
    use crate::metrics::Counter;

    fn hit(n: u32) -> SearchHit {
        SearchHit {
            task: format!("uwb-{n}").parse().unwrap(),
            matched: [SearchField::Title].into(),
        }
    }

    fn task(id: &TaskId) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": id.to_string(),
            "title": "Calibrate the antenna",
            "status": "open",
            "claim_epoch": 0,
            "rev": 1,
            "created_at": "2026-12-13T00:00:00Z",
            "updated_at": "2026-12-13T00:00:00Z",
        }))
        .unwrap()
    }

    /// Every task's size as none, so no hit is cut for its size.
    async fn small(ids: Vec<TaskId>) -> StoreResult<Vec<u64>> {
        Ok(vec![0; ids.len()])
    }

    fn ids(views: &[SearchHitView]) -> Vec<String> {
        views.iter().map(|v| v.task.id.to_string()).collect()
    }

    #[tokio::test]
    async fn hits_keep_the_stores_order_with_a_few_tasks_read_at_once() {
        let found: Vec<SearchHit> = (1..=20).map(hit).collect();
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let views = hit_views(found, |id| {
            let (now, most) = (&now, &most);
            async move {
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                // The earlier hits take longest, so their reads end last.
                let n: u64 = id.to_string()["uwb-".len()..].parse().unwrap();
                tokio::time::sleep(Duration::from_millis(5 * (21 - n))).await;
                now.fetch_sub(1, Ordering::SeqCst);
                Ok(task(&id))
            }
        })
        .await
        .unwrap();
        let want: Vec<String> = (1..=20).map(|n| format!("uwb-{n}")).collect();
        assert_eq!(ids(&views), want);
        assert_eq!(most.load(Ordering::SeqCst), HIT_READS_AT_ONCE);
        assert_eq!(views[0].matched, [SearchField::Title.into()].into());
    }

    #[tokio::test]
    async fn reads_past_the_search_deadline_count_once_and_suggest_a_narrower_search() {
        let metrics = Metrics::new();
        let budget = Duration::from_millis(100);
        let reads = AtomicUsize::new(0);
        let read = |_| {
            reads.fetch_add(1, Ordering::SeqCst);
            std::future::pending::<StoreResult<Task>>()
        };
        let found = async { StoreResult::Ok((1..=3).map(hit).collect()) };
        // Bounded here, so that reads without the deadline fail the test rather than hang it.
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            searched(found, budget, &metrics, small, read),
        )
        .await
        .expect("it ended at the deadline")
        .unwrap_err();
        assert_eq!(reads.load(Ordering::SeqCst), 3);
        assert_eq!(metrics.count(Counter::Deadline("search")), 1);
        assert_eq!(metrics.count(Counter::Deadline("task")), 0);
        assert_eq!(err.problem().code(), ExitCode::Unreachable);
        assert_eq!(err.problem().status(), 503);
        assert_eq!(
            err.problem().detail(),
            "search timed out. Try fewer or rarer words or specify --project"
        );
    }

    #[tokio::test]
    async fn a_store_timeout_during_search_or_a_read_gets_the_hint_without_counting_twice() {
        let metrics = Metrics::new();
        let budget = Duration::from_secs(1);
        let timeout = || StoreError::Unavailable(Box::new(TransactionTimedOut { after: budget }));
        let search = searched(
            async { Err(timeout()) },
            budget,
            &metrics,
            small,
            |id| async move { StoreResult::Ok(task(&id)) },
        )
        .await
        .unwrap_err();
        let read = searched(
            async { StoreResult::Ok(vec![hit(1)]) },
            budget,
            &metrics,
            small,
            |_| async { Err(timeout()) },
        )
        .await
        .unwrap_err();
        assert_eq!(search, search_timeout());
        assert_eq!(read, search);
        // Only the store's own telemetry should count these.
        assert_eq!(metrics.count(Counter::Deadline("search")), 0);
        assert_eq!(metrics.count(Counter::Deadline("task")), 0);
    }

    /// A search that takes `search` and finds 20 hits, whose tasks take `read` each.
    async fn slow_search(
        search: Duration,
        budget: Duration,
        read: Duration,
    ) -> ApiResult<Vec<SearchHitView>> {
        let found = async move {
            tokio::time::sleep(search).await;
            StoreResult::Ok((1..=20).map(hit).collect())
        };
        searched(found, budget, &Metrics::new(), small, |id| async move {
            tokio::time::sleep(read).await;
            Ok(task(&id))
        })
        .await
    }

    #[tokio::test]
    async fn the_reads_share_the_searchs_deadline_counted_from_its_start() {
        let (budget, read) = (Duration::from_millis(400), Duration::from_millis(50));
        // 300 ms of search and three rounds of 8 reads end at 450 ms: past a budget counted
        // from the search's start, though inside one counted from its end.
        let late = tokio::time::timeout(
            Duration::from_secs(5),
            slow_search(Duration::from_millis(300), budget, read),
        )
        .await
        .expect("it ended at the deadline")
        .unwrap_err();
        assert_eq!(late.problem().code(), ExitCode::Unreachable);
        // With the search quicker, the same reads fit.
        let views = slow_search(Duration::from_millis(10), budget, read)
            .await
            .unwrap();
        assert_eq!(views.len(), 20);
    }

    #[tokio::test]
    async fn a_failed_search_is_the_answer_and_reads_nothing() {
        let reads = AtomicUsize::new(0);
        let err = searched(
            async { Err(StoreError::Unavailable("connection refused".into())) },
            Duration::from_secs(30),
            &Metrics::new(),
            small,
            |id| {
                reads.fetch_add(1, Ordering::SeqCst);
                async move { StoreResult::Ok(task(&id)) }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.problem().code(), ExitCode::Unreachable);
        assert_eq!(err.problem().detail(), "database unavailable");
        assert_eq!(reads.load(Ordering::SeqCst), 0);
    }

    /// The read of the hits' sizes is inside the search's one deadline (GitHub #393): a size
    /// read that doesn't end answers "search timed out" at the deadline, and reads no task.
    #[tokio::test]
    async fn the_size_read_shares_the_searchs_deadline() {
        let metrics = Metrics::new();
        let reads = AtomicUsize::new(0);
        let err = tokio::time::timeout(
            Duration::from_secs(2),
            searched(
                async { StoreResult::Ok((1..=3).map(hit).collect()) },
                Duration::from_millis(100),
                &metrics,
                |_| std::future::pending::<StoreResult<Vec<u64>>>(),
                |id| {
                    reads.fetch_add(1, Ordering::SeqCst);
                    async move { StoreResult::Ok(task(&id)) }
                },
            ),
        )
        .await
        .expect("it ended at the deadline")
        .unwrap_err();
        assert_eq!(err, search_timeout());
        assert_eq!(metrics.count(Counter::Deadline("search")), 1);
        assert_eq!(reads.load(Ordering::SeqCst), 0);
    }

    /// The hits are cut where their sizes reach [`PAGE_BYTES`], in the store's order, and only
    /// the hits kept have their task read; a failed size read is the answer.
    #[tokio::test]
    async fn hits_end_with_the_one_that_reaches_the_page_bytes() {
        let reads = AtomicUsize::new(0);
        let third = PAGE_BYTES.get() / 3;
        let views = searched(
            async { StoreResult::Ok((1..=5).map(hit).collect()) },
            Duration::from_secs(30),
            &Metrics::new(),
            |ids: Vec<TaskId>| async move {
                assert_eq!(ids.len(), 5, "every hit's size, in one read");
                Ok(vec![third, third, third, 2, 1])
            },
            |id| {
                reads.fetch_add(1, Ordering::SeqCst);
                async move { StoreResult::Ok(task(&id)) }
            },
        )
        .await
        .unwrap();
        // 3 × ⌊B/3⌋ is under B, so the fourth hit is the one that reaches it.
        assert_eq!(ids(&views), ["uwb-1", "uwb-2", "uwb-3", "uwb-4"]);
        assert_eq!(reads.load(Ordering::SeqCst), 4);
        let err = searched(
            async { StoreResult::Ok(vec![hit(1)]) },
            Duration::from_secs(30),
            &Metrics::new(),
            |_| async { Err(StoreError::Unavailable("connection refused".into())) },
            |id| async move { StoreResult::Ok(task(&id)) },
        )
        .await
        .unwrap_err();
        assert_eq!(err.problem().detail(), "database unavailable");
    }

    #[tokio::test]
    async fn a_failed_read_is_the_answer_and_a_task_gone_is_left_out() {
        let err = hit_views((1..=3).map(hit).collect(), |id| async move {
            if id.to_string() == "uwb-2" {
                Err(StoreError::Unavailable("connection refused".into()))
            } else {
                Ok(task(&id))
            }
        })
        .await
        .unwrap_err();
        assert_eq!(err.problem().code(), ExitCode::Unreachable);
        // A hit the index still names and the database no longer holds.
        let views = hit_views((1..=3).map(hit).collect(), |id| async move {
            if id.to_string() == "uwb-2" {
                Err(StoreError::NotFound(Missing::Task(id)))
            } else {
                Ok(task(&id))
            }
        })
        .await
        .unwrap();
        assert_eq!(ids(&views), ["uwb-1", "uwb-3"]);
    }
}
