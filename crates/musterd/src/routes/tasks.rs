//! Tasks: the lists and searches, one task with its history, and creating and editing one.

use core::num::NonZeroU32;
use core::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use muster_api::{
    CreateTaskBody, EditTaskBody, HistoryView, LinkView, ListParams, NoteView, ReadyParams,
    SearchHitView, SearchParams, SearchResults, ShowParams, TaskDetail, TaskList, TaskView,
};
use muster_core::{ExitCode, Task};
use muster_store::{EditGuard, NewTask, ReadyQuery, Store, TaskFilter, TaskPatch};
use tokio::sync::{Semaphore, SemaphorePermit};

use super::support::{Query, Seen, TaskPath, Write, json, reply, stored, task_view};
use crate::AppState;
use crate::error::{ApiError, ApiResult};

/// How many tasks `ready` and `search` list when the request names no limit.
const DEFAULT_LIMIT: NonZeroU32 = NonZeroU32::new(20).unwrap();
/// How many tasks `list` gives a page when the request names no limit, and the most a request
/// may ask for: a larger `limit` is refused, never cut down.
const LIST_DEFAULT: NonZeroU32 = NonZeroU32::new(100).unwrap();
const LIST_MAX: NonZeroU32 = NonZeroU32::new(500).unwrap();

/// How many searches across every project `musterd` runs at once: one. At N4's scale each holds
/// over 100 MiB until its deadline, and none answers within it (S7's), so a second would only
/// double what `musterd` needs.
const ACROSS_AT_ONCE: usize = 1;
/// How long a search across every project waits for its turn before it is answered busy. With
/// the store's 2 s for the search itself that is 2.4 s, which leaves 100 ms of the 2.5 s the CLI
/// gives an attempt for the network and the answer. After a longer wait, an answer can come once
/// the CLI has stopped listening.
const ACROSS_WAIT: Duration = Duration::from_millis(400);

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
        match tokio::time::timeout(self.wait, self.across.acquire()).await {
            Ok(Ok(turn)) => Ok(turn),
            // The semaphore is never closed, so only the wait can run out.
            Ok(Err(_)) | Err(_) => Err(ApiError::new(
                ExitCode::Busy,
                "too many searches across every project at once: try again, or name a project",
            )),
        }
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
    };
    q.finish()?;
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
    if params.limit.is_some_and(|limit| limit > LIST_MAX) {
        return Err(super::support::bad_input(format!(
            "limit is at most {LIST_MAX}"
        )));
    }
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
    };
    q.finish()?;
    Ok(params)
}

fn show_params(mut q: Query) -> ApiResult<ShowParams> {
    let params = ShowParams {
        events: q.flag("events")?,
        notes: q.flag("notes")?,
    };
    q.finish()?;
    Ok(params)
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
    let tasks = state.store().ready(&query, state.now()).await?;
    json(&TaskList {
        tasks: views(&tasks),
        next: None,
    })
}

/// `GET /v1/tasks`: one page in id order, with `next` when more follow.
///
/// The store is asked for one task more than the page, to know whether one follows.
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
        limit: NonZeroU32::new(page.get() + 1),
    };
    let mut tasks = state.store().tasks(&filter).await?;
    let more = tasks.len() > page.get() as usize;
    tasks.truncate(page.get() as usize);
    let next = more.then(|| tasks.last().map(|t| t.id.clone())).flatten();
    json(&TaskList {
        tasks: views(&tasks),
        next,
    })
}

/// `GET /v1/search`: one hit per task, as the store ranks them. A search across every project
/// runs in a turn of [`SearchGate`]'s, held until its answer is made.
pub(super) async fn search<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    query: Query,
) -> ApiResult<Response> {
    let params = search_params(query)?;
    let answer = search_answer(&state, &params);
    match params.project {
        Some(_) => answer.await,
        None => state.searches().run(answer).await,
    }
}

/// The search itself and each hit's task, as [`search`] answers them.
async fn search_answer<S: Store + 'static>(
    state: &AppState<S>,
    params: &SearchParams,
) -> ApiResult<Response> {
    let found = state
        .store()
        .search(
            params.project.as_ref(),
            &params.q,
            params.limit.unwrap_or(DEFAULT_LIMIT),
        )
        .await?;
    let mut hits = Vec::with_capacity(found.len());
    for hit in found {
        let task = state.store().task(&hit.task).await?;
        hits.push(SearchHitView {
            task: TaskView::from(&task),
            matched: hit.matched.into_iter().map(Into::into).collect(),
        });
    }
    json(&SearchResults { hits })
}

/// `GET /v1/tasks/{id}`: the task, its edges in both directions, and its notes and events
/// when asked for, all from one read ([`Store::show`]).
pub(super) async fn show<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    TaskPath(id): TaskPath,
    query: Query,
) -> ApiResult<Response> {
    let params = show_params(query)?;
    // One read, one snapshot: the task, its edges, notes and events can't disagree.
    let detail = state.store().show(&id).await?;
    let notes = params
        .notes
        .then(|| detail.notes.iter().map(NoteView::from).collect());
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
    })
}

/// `POST /v1/tasks`.
pub(super) async fn create<S: Store + 'static>(
    State(state): State<AppState<S>>,
    _: Seen,
    Write { ctx, body }: Write<CreateTaskBody>,
) -> ApiResult<Response> {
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
    let respond = stored(StatusCode::CREATED, task_view);
    let written = state.store().create_task(&ctx, new, &respond).await?;
    Ok(reply(written, &respond))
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
