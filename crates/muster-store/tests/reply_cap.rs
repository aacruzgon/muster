//! Reads whose replies could grow with the data stay under the SDK's limit on one WebSocket
//! message (GitHub #459), against a real `surreal start` (4.0.1). A reply past the limit resets
//! the connection and fails every call in flight on it, so these reads must never send one.
//!
//! The limit is [`ConnectOptions::max_reply`], 64 MiB in production; here it is 1 MiB, and the
//! tasks' bodies 60 KiB, production's sizes scaled down 64 times: twenty such tasks read whole
//! are past the limit, as hundreds of tasks with 1 MiB bodies are in production.
//!
//! Each test skips, with a message, when there is no `surreal` binary (`MUSTER_SURREAL_BIN`),
//! unless `MUSTER_REQUIRE_SURREAL=1`, which CI sets.

#[path = "support/runtime.rs"]
mod runtime;

use core::num::{NonZeroU32, NonZeroU64};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, Credential, IdempotencyKey, Lease, NoteKind, Priority, ProjectName, Revision, Status,
    Task, TaskId, TaskKind, Title, Versionstamp,
};
use muster_store::migrate;
use muster_store::{
    ClaimGranted, ClaimRequest, ClaimTarget, ConnectOptions, Connection, Credentials, FeedPaging,
    Missing, NewTask, Password, ProcedureStart, ReadyQuery, RequestHash, StepOutcome, StepRequest,
    Store, StoreError, StoredResponse, SurrealStore, TaskFilter, WriteContext, Written,
};
use muster_testkit::procedure::largest_run;
use muster_testkit::proxy::{FaultProxy, Request};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use runtime::run;
use serde_json::{Value, json};

/// The tests' limit on one reply.
const CAP: usize = 1 << 20;

/// How many large tasks each test writes: together, past [`CAP`].
const TASKS: u32 = 20;

fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    ))
}

/// A migrated server and a store on it whose connection takes replies up to [`CAP`].
async fn env() -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let mut options = as_user(&server, server.musterd().unwrap());
    options.max_reply = CAP;
    let store = SurrealStore::open(options).await.unwrap();
    Some((server, store))
}

fn t0() -> Timestamp {
    "2026-11-24T12:00:00Z".parse().unwrap()
}

fn at(who: &str, now: Timestamp) -> WriteContext {
    static KEYS: AtomicU32 = AtomicU32::new(0);
    let n = KEYS.fetch_add(1, Ordering::Relaxed);
    WriteContext {
        agent: who.parse::<AgentId>().unwrap(),
        idempotency: IdempotencyKey::new(format!("k-{n:06}")).unwrap(),
        request_hash: RequestHash([7; 32]),
        now,
    }
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    }
}

fn fresh<T: core::fmt::Debug>(written: Written<T>) -> T {
    match written {
        Written::Fresh(value) => value,
        Written::Replayed(r) => panic!("replayed, not written: {r:?}"),
    }
}

/// A body of 60 KiB in long words, which the full-text index takes quickly.
fn body() -> String {
    let word = format!("{} ", "m".repeat(511));
    word.repeat(120)
}

/// Project `uwb` and [`TASKS`] open tasks with large bodies in it, written through the store,
/// each its own commit; their ids in order.
async fn large_tasks(store: &SurrealStore) -> Vec<TaskId> {
    tasks_with(store, &body()).await
}

/// As [`large_tasks`], with no body.
async fn small_tasks(store: &SurrealStore) -> Vec<TaskId> {
    tasks_with(store, "").await
}

async fn tasks_with(store: &SurrealStore, body: &str) -> Vec<TaskId> {
    let _ = fresh(
        store
            .create_project(
                &at("mac:orch", t0()),
                "uwb".parse().unwrap(),
                ProjectName::new("uwb").unwrap(),
                &response,
            )
            .await
            .unwrap(),
    );
    let mut ids = Vec::new();
    for n in 0..TASKS {
        let task = NewTask {
            project: "uwb".parse().unwrap(),
            title: Title::new(format!("large {n}")).unwrap(),
            body: body.to_owned(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let created = fresh(
            store
                .create_task(&at("mac:orch", t0()), task, &response)
                .await
                .unwrap(),
        );
        ids.push(created.id);
    }
    ids
}

fn every_project() -> ReadyQuery {
    ReadyQuery {
        project: None,
        labels: BTreeSet::new(),
        limit: NonZeroU32::MAX,
    }
}

fn granted(g: &ClaimGranted) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: g.token.expose().as_bytes().to_vec(),
    }
}

fn claim_request(target: ClaimTarget) -> ClaimRequest {
    ClaimRequest {
        target,
        lease: Lease::new(SignedDuration::from_mins(15)).unwrap(),
    }
}

/// The notifier's scan at a start with no cursor lists every ready task with its revision,
/// though reading them all whole is a reply past the limit, which fails the call, and the
/// connection answers again after it.
#[test]
fn the_ready_scan_reads_no_task_whole() {
    run(|| async {
        let Some((_server, store)) = env().await else {
            return;
        };
        let ids = large_tasks(&store).await;
        let now = Timestamp::now();

        // What the scan read before: every ready task, whole.
        let whole = store.ready(&every_project(), now).await;
        assert!(whole.is_err(), "a reply past the cap: {whole:?}");

        let ready = store.ready_revisions(now).await.unwrap();
        let expected: Vec<(TaskId, Revision)> =
            ids.iter().map(|id| (id.clone(), Revision::FIRST)).collect();
        assert_eq!(ready, expected);
    });
}

/// `changes_since` returns every commit of large tasks, its pages sized to stay under the
/// limit: one page of 102 change sets, each holding a task whole, was past it.
#[test]
fn the_change_feed_pages_by_size() {
    run(|| async {
        let Some((_server, store)) = env().await else {
            return;
        };
        let ids = large_tasks(&store).await;
        let sets = store
            .changes_since(Versionstamp::ZERO, NonZeroU32::new(100).unwrap())
            .await
            .unwrap();
        let created: Vec<TaskId> = sets
            .iter()
            .flat_map(|set| &set.entries)
            .filter_map(|entry| entry.task.as_ref().map(|t| t.id.clone()))
            .collect();
        assert_eq!(created, ids);
        // And from the middle, as the notifier reads after its cursor.
        let middle = sets[sets.len() / 2].versionstamp;
        let rest = store
            .changes_since(middle, NonZeroU32::new(100).unwrap())
            .await
            .unwrap();
        assert_eq!(rest.first().map(|s| s.versionstamp), Some(middle));
        assert_eq!(rest.len(), sets.len() - sets.len() / 2);
    });
}

/// A claim of the next ready task judges its candidates without their text and hands out the
/// task it claimed whole: a page of 50 candidates read whole was past the limit.
#[test]
fn a_claim_of_the_next_ready_task_reads_its_candidates_without_their_text() {
    run(|| async {
        let Some((_server, store)) = env().await else {
            return;
        };
        let ids = large_tasks(&store).await;
        let request = claim_request(ClaimTarget::NextReady(ReadyQuery {
            project: None,
            labels: BTreeSet::new(),
            limit: NonZeroU32::MIN,
        }));
        let g = fresh(
            store
                .claim(&at("mac:w-1", Timestamp::now()), request, &granted)
                .await
                .unwrap(),
        );
        assert_eq!(g.task, ids[0]);
        let task = store.task(&g.task).await.unwrap();
        assert_eq!(task.status(), Status::InProgress);
        assert_eq!(task.body, body(), "the claimed task keeps its body");
        // And in one project, whose candidates are read by a query of their own.
        let request = claim_request(ClaimTarget::NextReady(ReadyQuery {
            project: Some("uwb".parse().unwrap()),
            labels: BTreeSet::new(),
            limit: NonZeroU32::MIN,
        }));
        let g = fresh(
            store
                .claim(&at("mac:w-1", Timestamp::now()), request, &granted)
                .await
                .unwrap(),
        );
        assert_eq!(g.task, ids[1]);
        assert_eq!(store.task(&g.task).await.unwrap().body, body());
    });
}

/// `expire_all` ends every held claim, reading the held tasks one at a time: all of them read
/// whole together were past the limit.
#[test]
fn expire_all_reads_the_held_tasks_one_at_a_time() {
    run(|| async {
        let Some((_server, store)) = env().await else {
            return;
        };
        let ids = large_tasks(&store).await;
        for id in &ids {
            let _ = fresh(
                store
                    .claim(
                        &at("mac:w-1", Timestamp::now()),
                        claim_request(ClaimTarget::Task(id.clone())),
                        &granted,
                    )
                    .await
                    .unwrap(),
            );
        }
        let ended = store.expire_all(Timestamp::now()).await.unwrap();
        assert_eq!(ended.len(), ids.len());
        for id in &ids {
            let task = store.task(id).await.unwrap();
            assert_eq!(task.status(), Status::Open, "{id}");
            assert_eq!(task.body, body(), "{id} keeps its body");
        }
    });
}

/// The change feed's pages are cut wherever their sizes fall, and a read gives the same commits
/// whatever they are: none skipped or repeated, from any starting point and for any limit, and
/// a reader that goes on after the last commit it read, as the notifier does, reads them all
/// once. Commits of both feeds (a task created), of `event`'s alone and of `task`'s alone, with
/// change sets from a few hundred bytes to 12 KiB, are read by a store whose pages come to
/// 16 KiB, so between one and seven change sets each, and by one with production's budget.
#[test]
fn feed_pages_of_any_size_read_the_same_commits() {
    run(|| async {
        let Some((server, _store)) = env().await else {
            return;
        };
        let reference = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.max_reply = 128 << 10;
        let small = SurrealStore::open(options).await.unwrap();
        let _ = fresh(
            reference
                .create_project(
                    &at("mac:orch", t0()),
                    "uwb".parse().unwrap(),
                    ProjectName::new("uwb").unwrap(),
                    &response,
                )
                .await
                .unwrap(),
        );
        let word = format!("{} ", "m".repeat(511));
        for n in 0..36_usize {
            match n % 3 {
                0 => {
                    let task = NewTask {
                        project: "uwb".parse().unwrap(),
                        title: Title::new(format!("task {n}")).unwrap(),
                        body: word.repeat((n * 7) % 25),
                        kind: TaskKind::Task,
                        priority: Priority::DEFAULT,
                        labels: BTreeSet::new(),
                        acceptance: Vec::new(),
                        files: Vec::new(),
                        blocks: Vec::new(),
                        parent: None,
                    };
                    let _ = fresh(
                        reference
                            .create_task(&at("mac:orch", t0()), task, &response)
                            .await
                            .unwrap(),
                    );
                }
                1 => {
                    server
                        .sql(
                            "CREATE event SET actor = 'admin', machine = 'musterd', \
                             verb = 'expired', at = time::now();",
                        )
                        .await
                        .unwrap();
                }
                _ => {
                    server
                        .sql(&format!("UPDATE task:['uwb', 1] SET priority = {};", n % 4))
                        .await
                        .unwrap();
                }
            }
        }
        let all = reference
            .changes_since(Versionstamp::ZERO, NonZeroU32::new(100).unwrap())
            .await
            .unwrap();
        assert_eq!(all.len(), 36, "every commit, once");
        let mut starts = vec![Versionstamp::ZERO];
        for set in &all {
            starts.push(set.versionstamp);
            starts.push(Versionstamp::from_raw(set.versionstamp.get() + 1));
        }
        for limit in [1, 2, 3, 5] {
            let limit = NonZeroU32::new(limit).unwrap();
            for &since in &starts {
                let want = reference.changes_since(since, limit).await.unwrap();
                let got = small.changes_since(since, limit).await.unwrap();
                assert_eq!(got, want, "since {since:?}, limit {limit}");
            }
            let mut read = Vec::new();
            let mut since = Versionstamp::ZERO;
            loop {
                let page = small.changes_since(since, limit).await.unwrap();
                let Some(last) = page.last() else { break };
                since = Versionstamp::from_raw(last.versionstamp.get() + 1);
                read.extend(page);
            }
            assert_eq!(read, all, "read on after the last commit, limit {limit}");
        }
    });
}

/// Each reader of the feed sizes its own pages: one that has read small commits, and so asks
/// for a thousand at a time, doesn't make another's read of large ones ask for as many. With
/// one paging for the store, the second read asked for 102 change sets of 60 KiB tasks, a reply
/// past the limit, which would fail every call in flight on the connection.
#[test]
fn each_reader_of_the_feed_sizes_its_own_pages() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        let ids = large_tasks(&store).await;
        let large = store
            .changes_since(Versionstamp::ZERO, NonZeroU32::new(100).unwrap())
            .await
            .unwrap();
        let after_large = large.last().unwrap().versionstamp.next().unwrap();
        for _ in 0..30 {
            server
                .sql(
                    "CREATE event SET actor = 'admin', machine = 'musterd', \
                     verb = 'expired', at = time::now();",
                )
                .await
                .unwrap();
        }
        let hundred = NonZeroU32::new(100).unwrap();
        // A reader that follows the small commits, as the notifier does at the head of the feed.
        let following = FeedPaging::new();
        let small = store
            .changes_since_paged(after_large, hundred, &following)
            .await
            .unwrap();
        assert_eq!(small.len(), 30);
        // And one that catches up from the start, as a stream with an old cursor does.
        let catching_up = FeedPaging::new();
        let all = store
            .changes_since_paged(Versionstamp::ZERO, hundred, &catching_up)
            .await
            .unwrap();
        let created: Vec<TaskId> = all
            .iter()
            .flat_map(|set| &set.entries)
            .filter_map(|entry| entry.task.as_ref().map(|t| t.id.clone()))
            .collect();
        assert_eq!(created, ids);
        assert_eq!(all.len(), large.len() + 30);
        // Each goes on with its own sizes.
        let again = store
            .changes_since_paged(after_large, hundred, &following)
            .await
            .unwrap();
        assert_eq!(again, small);
    });
}

/// Audit of PR #462 (round 2): a small commit right before a burst of large ones. A reader at
/// it (fresh, or after a failed page) asks for one change set, reads the small commit, and the
/// same call's next page asks for as many as fit the budget at the small commit's size: up to
/// 102 change sets of 60 KiB tasks, a reply past the limit. The call fails and drops the small
/// commit it had read, so the reader asks again from the same place, and fails the same way
/// for as long as the commits stay in the feed (30 days), resetting the feed's connection
/// at each try. Production's sizes: one small commit, then about 650 KiB a commit over the
/// next 101.
#[test]
fn audit_a_small_commit_before_a_burst_of_large_ones_does_not_wedge_the_reader() {
    run(|| async {
        let Some((_server, store)) = env().await else {
            return;
        };
        let _ = fresh(
            store
                .create_project(
                    &at("mac:orch", t0()),
                    "tiny".parse().unwrap(),
                    ProjectName::new("tiny").unwrap(),
                    &response,
                )
                .await
                .unwrap(),
        );
        let tiny = NewTask {
            project: "tiny".parse().unwrap(),
            title: Title::new("tiny").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let _ = fresh(
            store
                .create_task(&at("mac:orch", t0()), tiny, &response)
                .await
                .unwrap(),
        );
        let _ = large_tasks(&store).await;
        let hundred = NonZeroU32::new(100).unwrap();
        let paging = FeedPaging::new();
        let mut tries = Vec::new();
        for _ in 0..5 {
            let read = store
                .changes_since_paged(Versionstamp::ZERO, hundred, &paging)
                .await;
            let ok = read.is_ok();
            tries.push(read.map(|sets| sets.len()));
            if ok {
                break;
            }
        }
        assert!(
            tries.last().is_some_and(Result::is_ok),
            "the reader never got past the small commit: {tries:?}"
        );
    });
}

/// Audit of PR #462 (round 2): `expire_all` ends every held claim in one write, so its commit
/// is one change set of `task`'s feed holding every held task whole. Twenty held tasks of
/// 60 KiB (production: twenty of about 3.3 MiB, or 64 of 1 MiB) make it past the limit, and no
/// page, not even one of a single change set, can read past it: every reader of the feed stops
/// there for as long as the commit stays in the feed (30 days).
#[test]
fn audit_one_expire_all_of_large_held_tasks_is_a_change_set_the_feed_can_read() {
    run(|| async {
        let Some((_server, store)) = env().await else {
            return;
        };
        let ids = large_tasks(&store).await;
        for id in &ids {
            let _ = fresh(
                store
                    .claim(
                        &at("mac:w-1", Timestamp::now()),
                        claim_request(ClaimTarget::Task(id.clone())),
                        &granted,
                    )
                    .await
                    .unwrap(),
            );
        }
        let before = store
            .changes_since(Versionstamp::ZERO, NonZeroU32::new(100).unwrap())
            .await
            .unwrap();
        let after = before.last().unwrap().versionstamp.next().unwrap();
        let ended = store.expire_all(Timestamp::now()).await.unwrap();
        assert_eq!(ended.len(), ids.len());
        let read = store.changes_since(after, NonZeroU32::MIN).await;
        assert!(
            read.is_ok(),
            "the expire-all commit can't be read: {read:?}"
        );
    });
}

/// A small commit, written straight to the database: one tiny event.
const SMALL: &str = "CREATE event SET actor = 'admin', machine = 'musterd', \
    verb = 'expired', at = time::now();";

/// A deadline no read here comes near, even on a loaded machine.
const PATIENT: core::time::Duration = core::time::Duration::from_secs(60);

/// A store on `server` whose replies have the SDK's own limit, to read the whole feed in one
/// call as the reference a reader with [`CAP`] must match. Its deadline is [`PATIENT`]: a read
/// cut short at half of it would leave the reference short.
async fn reference(server: &ScratchServer) -> SurrealStore {
    let mut options = as_user(server, server.musterd().unwrap());
    options.transaction_timeout = PATIENT;
    SurrealStore::open(options).await.unwrap()
}

/// A reader at the head of the feed, its pages of both tables grown on small commits, meets a
/// burst of large ones: its first page passes the limit, and the read fails with nothing read. Its
/// next read, from the same place, reads the failed page's span one change set a page, and
/// gets every large commit: it never fails the same way again.
#[test]
fn a_read_after_a_failed_page_makes_progress() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        tiny_tasks_in(&store, "small", 60).await;
        let thousand = NonZeroU32::new(1000).unwrap();
        let paging = FeedPaging::new();
        let small = store
            .changes_since_paged(Versionstamp::ZERO, thousand, &paging)
            .await
            .unwrap();
        assert_eq!(small.len(), 60);
        let head = small.last().unwrap().versionstamp.next().unwrap();
        let ids = large_tasks(&store).await;
        let hundred = NonZeroU32::new(100).unwrap();
        let first = store.changes_since_paged(head, hundred, &paging).await;
        assert!(
            first.is_err(),
            "a page sized for the small commits: {first:?}"
        );
        let next = store
            .changes_since_paged(head, hundred, &paging)
            .await
            .unwrap();
        assert!(!paging.cut_short());
        let created: Vec<TaskId> = next
            .iter()
            .flat_map(|set| &set.entries)
            .filter_map(|entry| entry.task.as_ref().map(|t| t.id.clone()))
            .collect();
        assert_eq!(created, ids);
        let want = reference(&server)
            .await
            .changes_since(head, hundred)
            .await
            .unwrap();
        assert_eq!(next, want);
    });
}

/// Each table's pages are sized by its own commits (GitHub #835): a reader that has read many
/// small events and no commit of a task meets a burst of large tasks with short pages of
/// `task`, and none passes the limit. With one size for both tables, its first page did.
#[test]
fn small_events_dont_size_the_pages_of_a_burst_of_tasks() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        for _ in 0..60 {
            server.sql(SMALL).await.unwrap();
        }
        let hundred = NonZeroU32::new(100).unwrap();
        let paging = FeedPaging::new();
        let small = store
            .changes_since_paged(Versionstamp::ZERO, hundred, &paging)
            .await
            .unwrap();
        assert_eq!(small.len(), 60);
        let head = small.last().unwrap().versionstamp.next().unwrap();
        let ids = large_tasks(&store).await;
        let burst = store.changes_since_paged(head, hundred, &paging).await;
        assert_eq!(burst.unwrap().len(), ids.len());
        assert!(!paging.cut_short());
    });
}

/// Project `tiny` and `n` tasks in it with no body, each its own commit, a change set of
/// about a KiB in each table's feed.
async fn tiny_tasks(store: &SurrealStore, n: u32) {
    let _ = fresh(
        store
            .create_project(
                &at("mac:orch", t0()),
                "tiny".parse().unwrap(),
                ProjectName::new("tiny").unwrap(),
                &response,
            )
            .await
            .unwrap(),
    );
    for k in 0..n {
        let task = NewTask {
            project: "tiny".parse().unwrap(),
            title: Title::new(format!("tiny {k}")).unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let _ = fresh(
            store
                .create_task(&at("mac:orch", t0()), task, &response)
                .await
                .unwrap(),
        );
    }
}

/// How a reader of the feed fared while others read: its calls, and those that failed.
#[derive(Debug, Default, Clone, Copy)]
struct Fared {
    calls: u32,
    failed: u32,
}

/// Reads from `since` on `store` with paging of its own until `done`, a call every
/// millisecond, as the notifier at the head of the feed and the clock guard do.
fn reading_alongside(
    store: &SurrealStore,
    since: Versionstamp,
    done: &Arc<AtomicBool>,
) -> tokio::task::JoinHandle<Fared> {
    let store = store.clone();
    let done = Arc::clone(done);
    tokio::spawn(async move {
        let paging = FeedPaging::new();
        let mut fared = Fared::default();
        while !done.load(Ordering::Relaxed) {
            fared.calls += 1;
            if store
                .changes_since_paged(since, NonZeroU32::new(100).unwrap(), &paging)
                .await
                .is_err()
            {
                fared.failed += 1;
            }
            tokio::time::sleep(core::time::Duration::from_millis(1)).await;
        }
        fared
    })
}

/// A reader catching up whose pages grew through many small commits meets a burst of large
/// ones, which no page size can see coming: at most one page passes the limit. The read it
/// was on keeps the commits it had and says it was cut short, the reader goes on from there,
/// and it gets every commit once, in order. The other readers on the connection, one at the
/// head of the feed as the notifier is and one reading from the clock as the clock guard
/// does, each lose at most the one call the reset caught in flight: the connection is reset
/// once, not again at each read. (Before, the catcher read again from where it started at
/// each try, and each try passed the limit.)
#[test]
fn a_burst_of_large_commits_after_small_ones_resets_the_feed_once_at_most() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        tiny_tasks(&store, 100).await;
        let _ = large_tasks(&store).await;
        let thousand = NonZeroU32::new(1000).unwrap();
        let all = reference(&server)
            .await
            .changes_since(Versionstamp::ZERO, thousand)
            .await
            .unwrap();
        let head = all.last().unwrap().versionstamp.next().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let notifier = reading_alongside(&store, head, &done);
        let guard = reading_alongside(&store, Versionstamp::at(Timestamp::now()).unwrap(), &done);

        let hundred = NonZeroU32::new(100).unwrap();
        let paging = FeedPaging::new();
        let mut since = Versionstamp::ZERO;
        let mut read = Vec::new();
        let mut catcher = Fared::default();
        let mut cut_short = 0_u32;
        while catcher.calls < 50 {
            catcher.calls += 1;
            let Ok(sets) = store.changes_since_paged(since, hundred, &paging).await else {
                catcher.failed += 1;
                continue;
            };
            cut_short += u32::from(paging.cut_short());
            let more = paging.cut_short() || sets.len() == 100;
            if let Some(last) = sets.last() {
                since = last.versionstamp.next().unwrap();
            }
            read.extend(sets);
            if !more {
                break;
            }
        }
        done.store(true, Ordering::Relaxed);
        let notifier = notifier.await.unwrap();
        let guard = guard.await.unwrap();
        eprintln!(
            "catcher {catcher:?}, cut short {cut_short}; notifier {notifier:?}; guard {guard:?}"
        );
        assert_eq!(read, all, "every commit once, in order");
        assert_eq!(
            catcher.failed, 0,
            "the read that passed the limit kept what it had read"
        );
        assert!(
            cut_short <= 1,
            "one reply past the limit at most: cut short {cut_short} times"
        );
        assert!(
            notifier.failed <= 1 && guard.failed <= 1,
            "the others lost a call to one reset at most: {notifier:?} {guard:?}"
        );
    });
}

/// A reader's first page holds one change set, so commits as large as an import's, which can't
/// be split (about 16 MiB of a 64 MiB limit, a quarter), are read one at a time. Here each
/// commit writes 2,500 events in one transaction, about 400 KiB, and three of them on a first
/// page of four were a reply past the 1 MiB limit.
#[test]
fn commits_as_large_as_an_import_are_read_one_a_page() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        let import = "FOR $n IN 0..2500 { \
                CREATE event SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                at = time::now(), after = { text: string::repeat('m', 120), imported: true }; \
            };";
        for _ in 0..3 {
            server.sql(import).await.unwrap();
        }
        let hundred = NonZeroU32::new(100).unwrap();
        for paging in [None, Some(FeedPaging::new())] {
            let sets = match &paging {
                None => store.changes_since(Versionstamp::ZERO, hundred).await,
                Some(paging) => {
                    store
                        .changes_since_paged(Versionstamp::ZERO, hundred, paging)
                        .await
                }
            }
            .unwrap();
            let events: Vec<usize> = sets.iter().map(|set| set.entries.len()).collect();
            assert_eq!(events, [2500, 2500, 2500]);
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Re-audit of PR #462, round 3 (muster-267): variants of the burst.
// ---------------------------------------------------------------------------------------------

/// A store on `server` like [`env`]'s, with a call deadline of `timeout`.
async fn store_with_timeout(server: &ScratchServer, timeout: core::time::Duration) -> SurrealStore {
    let mut options = as_user(server, server.musterd().unwrap());
    options.max_reply = CAP;
    options.transaction_timeout = timeout;
    // Opening runs the clock guard's read within the deadline too: try a few times.
    let mut last = None;
    for _ in 0..20 {
        match SurrealStore::open(options.clone()).await {
            Ok(store) => return store,
            Err(e) => last = Some(e),
        }
    }
    panic!("no store with a deadline of {timeout:?}: {last:?}")
}

/// A short call deadline for a catch-up over the feed, sized by this machine as it is now:
/// `reads` times the fastest of three reads of the whole feed, and at least `least`. A fixed one
/// is too short on a loaded machine, where not even a store or a page of one change set fits
/// within it. A catch-up below reads its feed a few change sets a page, several times slower
/// than a whole read and more than `reads` times, so its reads are cut short all the same.
async fn short_deadline(
    server: &ScratchServer,
    reads: u32,
    least: core::time::Duration,
) -> core::time::Duration {
    let mut fastest = PATIENT;
    for _ in 0..3 {
        let started = std::time::Instant::now();
        let _ = whole_feed(server).await;
        fastest = fastest.min(started.elapsed());
    }
    let deadline = (fastest * reads).max(least);
    eprintln!("the whole feed read in {fastest:?}: a deadline of {deadline:?}");
    deadline
}

/// The calls that returned what they had read before the feed's end.
fn cut_short(log: &[Call]) -> usize {
    log.iter()
        .filter(|call| {
            matches!(
                call,
                Call::Read {
                    cut_short: true,
                    ..
                }
            )
        })
        .count()
}

/// The whole feed, read on a store with the SDK's own limit, a thousand commits a call.
async fn whole_feed(server: &ScratchServer) -> Vec<muster_store::ChangeSet> {
    let store = reference(server).await;
    let thousand = NonZeroU32::new(1000).unwrap();
    let mut since = Versionstamp::ZERO;
    let mut all = Vec::new();
    loop {
        let sets = store.changes_since(since, thousand).await.unwrap();
        let n = sets.len();
        if let Some(last) = sets.last() {
            since = last.versionstamp.next().unwrap();
        }
        all.extend(sets);
        if n < 1000 {
            return all;
        }
    }
}

/// `n` tasks in project `big`, each with a body of `kib` KiB, each its own commit.
async fn sized_tasks(store: &SurrealStore, project: &str, n: u32, kib: usize) {
    let _ = store
        .create_project(
            &at("mac:orch", t0()),
            project.parse().unwrap(),
            ProjectName::new(project).unwrap(),
            &response,
        )
        .await;
    let word = format!("{} ", "m".repeat(511));
    for k in 0..n {
        let task = NewTask {
            project: project.parse().unwrap(),
            title: Title::new(format!("{project} {k}")).unwrap(),
            body: word.repeat(kib * 2),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let _ = fresh(
            store
                .create_task(&at("mac:orch", t0()), task, &response)
                .await
                .unwrap(),
        );
    }
}

/// How one call of a catching-up reader ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Failed,
    Read { sets: usize, cut_short: bool },
}

/// Reads from `since` as a reader catching up does: on past a full or cut-short read, again
/// from the same place after a failed one, until a short read or `calls` calls.
async fn catch_up(
    store: &SurrealStore,
    paging: &FeedPaging,
    mut since: Versionstamp,
    limit: NonZeroU32,
    calls: usize,
) -> (Vec<muster_store::ChangeSet>, Vec<Call>) {
    let mut read = Vec::new();
    let mut log = Vec::new();
    for _ in 0..calls {
        let Ok(sets) = store.changes_since_paged(since, limit, paging).await else {
            log.push(Call::Failed);
            continue;
        };
        let cut_short = paging.cut_short();
        log.push(Call::Read {
            sets: sets.len(),
            cut_short,
        });
        let full = u32::try_from(sets.len()).is_ok_and(|n| n >= limit.get());
        if let Some(last) = sets.last() {
            since = last.versionstamp.next().unwrap();
        }
        read.extend(sets);
        if !cut_short && !full {
            break;
        }
    }
    (read, log)
}

/// No call fails twice in a row: each call after a failure makes progress.
fn no_two_failures_in_a_row(log: &[Call]) {
    assert!(
        !log.windows(2)
            .any(|w| w[0] == Call::Failed && w[1] == Call::Failed),
        "two failed calls in a row: {log:?}"
    );
    assert!(
        !log.contains(&Call::Read {
            sets: 0,
            cut_short: true
        }),
        "a cut-short read with nothing: {log:?}"
    );
}

/// Single change sets between a quarter of the limit and the limit (production: 16 to 64 MiB),
/// after runs of small commits, alternating: each read after a failure makes progress, every
/// commit is read once, and each large change set costs at most one reply past the limit.
#[test]
fn audit3_single_change_sets_near_the_limit_after_small_ones() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        for round in 0..3 {
            tiny_tasks_in(&store, &format!("tiny{round}"), 150).await;
            sized_tasks(&store, &format!("big{round}"), 3, 600).await;
        }
        let all = whole_feed(&server).await;
        let paging = FeedPaging::new();
        let hundred = NonZeroU32::new(100).unwrap();
        let (read, log) = catch_up(&store, &paging, Versionstamp::ZERO, hundred, 200).await;
        eprintln!("{log:?}");
        no_two_failures_in_a_row(&log);
        assert_eq!(read.len(), all.len());
        assert_eq!(read, all, "every commit once, in order");
        let failed = log.iter().filter(|c| **c == Call::Failed).count();
        let cut = log
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    Call::Read {
                        cut_short: true,
                        ..
                    }
                )
            })
            .count();
        assert!(
            failed + cut >= 1,
            "no page passed the limit: the test proves nothing"
        );
        assert!(failed + cut <= 3, "one reset a burst at most: {log:?}");
    });
}

/// [`tiny_tasks`] in a project of a given key.
async fn tiny_tasks_in(store: &SurrealStore, project: &str, n: u32) {
    sized_tasks(store, project, n, 0).await;
}

/// A short call deadline, so that reads stop at half of it: a reader catching up over many
/// small commits and a burst of large ones still gets every commit once, in order, and no
/// cut-short read returns nothing. A proxy delays each message instead of the machine setting
/// the pace: the burst alone takes ten pages of `task`, one after the other, which is longer than
/// half the deadline however fast the machine is, and one page is well within it.
#[test]
fn audit3_reads_near_their_deadline_keep_what_they_read() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        for _ in 0..1500 {
            server.sql(SMALL).await.unwrap();
        }
        sized_tasks(&store, "big", 20, 60).await;
        for _ in 0..500 {
            server.sql(SMALL).await.unwrap();
        }
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        options.max_reply = CAP;
        options.transaction_timeout = core::time::Duration::from_secs(2);
        let short = SurrealStore::open(options).await.unwrap();
        proxy.delay(core::time::Duration::from_millis(30));
        let thousand = NonZeroU32::new(1000).unwrap();
        let all = whole_feed(&server).await;
        let paging = FeedPaging::new();
        let (read, log) = catch_up(&short, &paging, Versionstamp::ZERO, thousand, 2000).await;
        let cut = cut_short(&log);
        eprintln!("{} calls, {cut} cut short: {log:?}", log.len());
        no_two_failures_in_a_row(&log);
        assert!(
            cut >= 1,
            "no read was cut short: the test proves nothing: {log:?}"
        );
        assert_eq!(read.len(), all.len());
        assert_eq!(read, all, "every commit once, in order");
    });
}

/// After a failed page, the next read starts well before it, as a reader reading its overlap
/// again does: it reads one change set a page from there (the careful pages don't only cover
/// the failed span), and with a short deadline its reads are cut short before they reach the
/// span; going on from each, it still gets past.
#[test]
fn audit3_a_reread_from_before_the_failed_span_gets_past_it() {
    run(|| async {
        // The deadline is sized by reads timed just before it is used. Should the load fall
        // in between, the reader can catch up with no read cut short, which proves nothing:
        // go again, on a new server, with the reads timed afresh.
        for _ in 0..3 {
            if reread_from_before_the_span().await != Some(0) {
                return;
            }
        }
        panic!("no read was cut short in three tries: the test proves nothing");
    });
}

/// One try of the test above, on a server of its own: how many of the reader's calls were cut
/// short, or `None` with no server to run on.
async fn reread_from_before_the_span() -> Option<usize> {
    let (server, store) = env().await?;
    tiny_tasks_in(&store, "small", 400).await;
    let thousand = NonZeroU32::new(1000).unwrap();
    let paging = FeedPaging::new();
    let small = store
        .changes_since_paged(Versionstamp::ZERO, thousand, &paging)
        .await
        .unwrap();
    let head = small.last().unwrap().versionstamp.next().unwrap();
    let _ = large_tasks(&store).await;
    let first = store.changes_since_paged(head, thousand, &paging).await;
    assert!(
        first.is_err(),
        "a page sized for the small commits: {first:?}"
    );
    let deadline = short_deadline(&server, 3, core::time::Duration::from_millis(100)).await;
    let short = store_with_timeout(&server, deadline).await;
    let all = whole_feed(&server).await;
    let (read, log) = catch_up(&short, &paging, Versionstamp::ZERO, thousand, 2000).await;
    eprintln!("{} calls: {log:?}", log.len());
    no_two_failures_in_a_row(&log);
    assert_eq!(read, all, "every commit once, in order");
    Some(cut_short(&log))
}

// ---------------------------------------------------------------------------------------------
// Audit of PR #665: a page that fails inside a failed page's span.
// ---------------------------------------------------------------------------------------------

/// How the page is lost that a reader asks for while it reads a failed span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    /// Held on the wire until the call's deadline drops it.
    Deadline,
    /// Its connection is cut, as another reader's reset cuts it.
    Cut,
}

/// A reader fails on a burst and begins its span one change set a page, and the first of those
/// pages is lost. It still reads the whole span one a page: no second reply passes the limit.
async fn span_survives(lost: Lost) {
    let Some((server, _)) = env().await else {
        return;
    };
    // A patient store, so that no write times out on a loaded machine, and only a reply
    // past the limit cuts a read short.
    let patient = store_with_timeout(&server, PATIENT).await;
    tiny_tasks_in(&patient, "small", 300).await;
    let thousand = NonZeroU32::new(1000).unwrap();
    let paging = FeedPaging::new();
    let small = patient
        .changes_since_paged(Versionstamp::ZERO, thousand, &paging)
        .await
        .unwrap();
    let start = small[small.len() - 40].versionstamp;
    let _ = large_tasks(&patient).await;
    let first = patient.changes_since_paged(start, thousand, &paging).await;
    assert!(first.is_err(), "the burst passes the limit: {first:?}");

    let needle = format!("SHOW CHANGES FOR TABLE event SINCE {} LIMIT", start.get());
    let (proxy, gate) = FaultProxy::start_gated(server.addr(), Request::surreal_query(&needle))
        .await
        .unwrap();
    let mut options = as_user(&server, server.musterd().unwrap());
    options.endpoint = format!("ws://{}", proxy.address());
    options.max_reply = CAP;
    options.transaction_timeout = core::time::Duration::from_secs(3);
    let through = SurrealStore::open(options).await.unwrap();
    let call = through.changes_since_paged(start, thousand, &paging);
    let cut = async {
        if lost == Lost::Cut {
            // Bounded, so that a call that never reaches its page fails instead of hanging.
            let held = async {
                while gate.arrived() == 0 {
                    tokio::time::sleep(core::time::Duration::from_millis(5)).await;
                }
            };
            let _ = tokio::time::timeout(core::time::Duration::from_secs(5), held).await;
            proxy.cut_all();
        }
    };
    let (stalled, ()) = tokio::join!(call, cut);
    assert!(stalled.is_err(), "{stalled:?}");
    assert!(gate.arrived() >= 1, "the call was lost in its page");

    let (read, log) = catch_up(&patient, &paging, start, thousand, 200).await;
    let mut all = whole_feed(&server).await;
    all.retain(|set| set.versionstamp >= start);
    assert_eq!(read, all, "every commit once, in order");
    assert!(
        !log.contains(&Call::Failed) && cut_short(&log) == 0,
        "a second reply past the limit for one burst: {log:?}"
    );
}

#[test]
fn audit665_the_span_survives_a_page_its_deadline_drops() {
    run(|| span_survives(Lost::Deadline));
}

#[test]
fn audit665_the_span_survives_a_page_a_cut_connection_takes() {
    run(|| span_survives(Lost::Cut));
}

/// The deadline drops a call part way through a failed span: the reader reads the pages it
/// lost again, and they don't count twice, so no second reply passes the limit.
#[test]
fn audit665b_the_span_survives_a_call_dropped_part_way() {
    run(|| async {
        let Some((server, _)) = env().await else {
            return;
        };
        let patient = store_with_timeout(&server, PATIENT).await;
        tiny_tasks_in(&patient, "small", 300).await;
        let thousand = NonZeroU32::new(1000).unwrap();
        let paging = FeedPaging::new();
        let small = patient
            .changes_since_paged(Versionstamp::ZERO, thousand, &paging)
            .await
            .unwrap();
        // The failed page asks for about 92. The call is lost after 60 of the 72 small commits.
        let start = small[small.len() - 72].versionstamp;
        let lost = small[small.len() - 13].versionstamp.next().unwrap();
        let _ = large_tasks(&patient).await;
        let first = patient.changes_since_paged(start, thousand, &paging).await;
        assert!(first.is_err(), "the burst passes the limit: {first:?}");

        let needle = format!("SHOW CHANGES FOR TABLE event SINCE {} LIMIT", lost.get());
        let (proxy, gate) = FaultProxy::start_gated(server.addr(), Request::surreal_query(&needle))
            .await
            .unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        options.max_reply = CAP;
        options.transaction_timeout = core::time::Duration::from_secs(5);
        let through = SurrealStore::open(options).await.unwrap();
        let stalled = through.changes_since_paged(start, thousand, &paging).await;
        assert!(stalled.is_err(), "{stalled:?}");
        assert!(gate.arrived() >= 1, "the call was lost part way");

        let (read, log) = catch_up(&patient, &paging, start, thousand, 200).await;
        let mut all = whole_feed(&server).await;
        all.retain(|set| set.versionstamp >= start);
        assert_eq!(read, all, "every commit once, in order");
        assert!(
            !log.contains(&Call::Failed) && cut_short(&log) == 0,
            "a second reply past the limit for one burst: {log:?}"
        );
    });
}

/// What a procedure can make large, each kind of text apart: with [`TASKS`] tasks that hold
/// 60 KiB of it (or read it through the run they serve), a read that takes it is past [`CAP`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LargeText {
    /// Nothing: the control.
    Nothing,
    /// The report of each task's own run.
    Report,
    /// The evidence of each task's own run, a step's and the start's.
    Evidence,
    /// Each task's decisions.
    Decisions,
    /// The body of the task a step of the definition spawns, for each task's own run.
    StepBody,
    /// The report and the evidence of the run each task serves, and its definition's step body.
    ServedRun,
}

/// Reads that judge a task judge it by its run, and by the run it serves, so they read those
/// beside it: `ready`, a claim of the next ready task, the notifier's ready scan and a page of
/// `list`. None sends a reply past the limit, however large the runs' reports and evidence,
/// the decisions and the definitions' step bodies are, in one project and in every one; and a
/// page of tasks counts a run's text, so it ends at its budget. (The audit of PR #595: each of
/// these reads reset the connection.)
#[test]
fn a_runs_text_never_makes_a_reply_past_the_limit() {
    run(|| async {
        for large in [
            LargeText::Nothing,
            LargeText::Report,
            LargeText::Evidence,
            LargeText::Decisions,
            LargeText::StepBody,
            LargeText::ServedRun,
        ] {
            let Some((server, store)) = env().await else {
                return;
            };
            let ids = small_tasks(&store).await;
            follow_runs(&server, large).await;
            reads_fit(&store, &ids, large).await;
        }
    });
}

/// The largest run a valid definition allows is read whole by every read, at a 64th of
/// production's limit; and a commit that writes it beside the most events one step request
/// makes, 17, each with the run before and after, is a change set the feed reads at half of
/// that limit (docs/concurrency.md). The run has no report, which is as large as a request and
/// is in one event only ([`a_runs_report_is_in_one_event_of_its_commit`]). (The re-audit of PR #595: with no limit on the
/// evidence fields one run could hold about 67 MiB, and each read of it reset the connection.)
#[test]
fn the_largest_run_and_its_commit_stay_under_the_limit() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        let ids = small_tasks(&store).await;
        let run = largest_run("\u{1f980}").to_string();
        assert!((470_000..500_000).contains(&run.len()), "{}", run.len());
        server
            .sql(&format!("UPDATE task:['uwb', 1] SET procedure = {run};"))
            .await
            .unwrap();
        reads_fit(&store, &ids, LargeText::Nothing).await;
        let task = store.task(&ids[0]).await.unwrap();
        assert_eq!(task.procedure.unwrap().evidence.len(), 16);

        let mut options = as_user(&server, server.musterd().unwrap());
        options.max_reply = 32 << 20;
        options.transaction_timeout = PATIENT;
        let half = SurrealStore::open(options).await.unwrap();
        let all = NonZeroU32::new(1000).unwrap();
        let sets = half.changes_since(Versionstamp::ZERO, all).await.unwrap();
        let after = sets.last().unwrap().versionstamp.next().unwrap();
        server
            .sql(&format!(
                "BEGIN; LET $run = {run}; \
                 LET $rev = (UPDATE ONLY task:['uwb', 1] SET procedure = $run, rev += 1).rev; \
                 FOR $n IN 0..17 {{ CREATE event SET task = task:['uwb', 1], task_rev = $rev, \
                    task_seq = $n, actor = 'mac:a', machine = 'mac', verb = 'step_passed', \
                    at = time::now(), before = {{ procedure: $run }}, \
                    after = {{ procedure: $run }} }}; COMMIT;"
            ))
            .await
            .unwrap();
        let read = half.changes_since(after, all).await.unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].entries.len(), 17);
    });
}

/// A `work` step's report is as large as a request, and its pass may take 14 `decision` steps
/// with it. The report is in one event of that commit, with the one it replaces, so each commit
/// of such a run is a change set the feed reads at half of production's limit: the first pass, a
/// second round's, and the end, which closes the task with the report.
#[test]
fn a_runs_report_is_in_one_event_of_its_commit() {
    run(|| async {
        let Some((server, store)) = env().await else {
            return;
        };
        let id = small_tasks(&store).await.remove(0);
        let mut steps = vec![json!({"name": "build", "kind": "work", "next": "d0"})];
        for n in 0..14 {
            let next = if n == 13 {
                "ci".to_owned()
            } else {
                format!("d{}", n + 1)
            };
            steps.push(json!({"name": format!("d{n}"), "kind": "decision", "next": next}));
        }
        steps.push(json!({"name": "ci", "kind": "check", "by": "anyone", "on_fail": "build"}));
        let definition = serde_json::from_value(json!({"name": "pr", "step": steps})).unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.max_reply = 32 << 20;
        options.transaction_timeout = PATIENT;
        let half = SurrealStore::open(options).await.unwrap();
        let uwb = "uwb".parse().unwrap();
        let _ = half
            .define_procedure(&at("mac:orch", t0()), &uwb, &definition, &response)
            .await
            .unwrap();
        let start = ProcedureStart {
            name: "pr".to_owned(),
            evidence: muster_core::Evidence::new(),
        };
        let _ = half
            .start_procedure(&at("mac:orch", t0()), &id, &start, &response)
            .await
            .unwrap();
        // As large as a request's body takes, with room for the rest of it.
        let text = |c: &str| c.repeat((4 << 20) - 1024);
        let send = async |step: &str, outcome: StepOutcome, report: Option<String>| {
            let forced = report.is_some();
            let request = StepRequest {
                task: id.clone(),
                step: step.to_owned(),
                outcome,
                evidence: muster_core::Evidence::new(),
                report,
                reason: (outcome == StepOutcome::Fail).then(|| "red".to_owned()),
                credential: if forced {
                    Credential::Force
                } else {
                    Credential::NoToken
                },
                launcher: None,
                lease: Lease::new(Lease::MIN).unwrap(),
            };
            fresh(
                half.report_step(&at("mac:orch", t0()), request, &response)
                    .await
                    .unwrap(),
            )
        };
        let all = NonZeroU32::new(1000).unwrap();
        let mut since = Versionstamp::ZERO;
        let mut reports = Vec::new();
        for (step, outcome, report, events) in [
            ("build", StepOutcome::Pass, Some(text("r")), 15),
            ("ci", StepOutcome::Fail, None, 1),
            ("build", StepOutcome::Pass, Some(text("s")), 15),
            ("ci", StepOutcome::Pass, None, 3),
        ] {
            // Everything before this commit has been read.
            for set in half.changes_since(since, all).await.unwrap() {
                since = set.versionstamp.next().unwrap();
            }
            let task = send(step, outcome, report).await;
            let sets = half.changes_since(since, all).await.unwrap();
            assert_eq!(sets.len(), 1, "{step}");
            assert_eq!(sets[0].entries.len(), events, "{step}");
            let holding = |side: fn(&muster_core::HistoryEntry) -> &Option<Value>| {
                let held = |e: &&muster_core::HistoryEntry| {
                    side(e).as_ref().is_some_and(|v| v["report"].is_string())
                };
                sets[0].entries.iter().filter(held).count()
            };
            reports.push((holding(|e| &e.before), holding(|e| &e.after)));
            let run = task.procedure.unwrap();
            assert!(run.report.is_some(), "a failure keeps the report");
        }
        // The last is the `closed` event's: the task's report, as any close records it.
        assert_eq!(reports, [(0, 1), (0, 0), (1, 1), (0, 1)]);
        let closed = half.task(&id).await.unwrap();
        assert_eq!(closed.state().closure().unwrap().report, Some(text("s")));
    });
}

/// Gives the tasks of [`small_tasks`] runs that hold `large`: each at its `work` step, or, for
/// the text of a run served, a run of the first task at its `audit` step, whose live round the
/// last task serves and whose earlier rounds the others do.
async fn follow_runs(server: &ScratchServer, large: LargeText) {
    const TEXT: &str = "string::repeat('m ', 30000)";
    let text = |on: &[LargeText]| if on.contains(&large) { TEXT } else { "'small'" };
    let run_text = |on| text(&[on, LargeText::ServedRun]);
    let serving = large == LargeText::ServedRun;
    server
        .sql(&format!(
            "CREATE procedure:['uwb', 'pr', 1] SET project = project:uwb, name = 'pr', \
                version = 1, defined_by = 'mac:a', defined_at = time::now(), definition = {{ step: [ \
                {{ name: 'build', kind: 'work' }}, \
                {{ name: 'audit', kind: 'task', task: {{ title: 'A', body: {body}, exclude: 'authors' }} }} ] }}; \
             UPDATE task SET procedure = {{ name: 'pr', version: 1, step: '{step}', \
                since: '2026-11-24T12:00:00Z', round: 1, rounds: {{ build: 1 }}, heads: [], \
                start: {{ text: {evidence} }}, evidence: {{ build: {{ fields: {{ text: {evidence} }}, \
                    by: 'mac:a', at: '2026-11-24T12:00:00Z', round: 1 }} }}, \
                authors: ['mac:a'], breaches: 0, report: {report}, awaits: {awaits} }} \
                WHERE {served_only}; \
             UPDATE task SET decisions = [{{ n: 1, question: {question}, options: [], to: 'person', \
                by: 'mac:a', at: time::now() }}];",
            body = run_text(LargeText::StepBody),
            evidence = run_text(LargeText::Evidence),
            report = run_text(LargeText::Report),
            question = text(&[LargeText::Decisions]),
            step = if serving { "audit" } else { "build" },
            awaits = if serving { "'uwb-20'" } else { "NONE" },
            served_only = if serving { "id = task:['uwb', 1]" } else { "true" },
        ))
        .await
        .unwrap();
    if serving {
        server
            .sql(
                "UPDATE task SET serves = { task: task:['uwb', 1], step: 'audit', round: 1 } \
                 WHERE id != task:['uwb', 1];",
            )
            .await
            .unwrap();
    }
}

/// Every read that judges tasks by their runs answers in full, on one connection.
async fn reads_fit(store: &SurrealStore, ids: &[TaskId], large: LargeText) {
    let now = Timestamp::now();
    let ready: Vec<TaskId> = if large == LargeText::ServedRun {
        // The first task waits at its own run's `audit`; the others' rounds are void but the
        // last's.
        vec![ids.last().unwrap().clone()]
    } else {
        ids.to_vec()
    };
    let scanned = store.ready_revisions(now).await.unwrap();
    let scanned: Vec<TaskId> = scanned.into_iter().map(|(id, _)| id).collect();
    assert_eq!(scanned, ready, "{large:?}");
    for project in [None, Some("uwb".parse().unwrap())] {
        let one = ReadyQuery {
            project,
            labels: BTreeSet::new(),
            limit: NonZeroU32::MIN,
        };
        let listed = store.ready(&one, now).await.unwrap();
        assert_eq!(listed[0].id, ready[0], "{large:?}");
        // The page is cut by what the listed tasks hold, a run's text included.
        let whole = ReadyQuery {
            limit: NonZeroU32::MAX,
            ..one.clone()
        };
        let budget = NonZeroU64::new(300 << 10).unwrap();
        let page = store.ready_within(&whole, now, budget).await.unwrap();
        let held: u64 = page.iter().map(Task::text_len).sum();
        assert!(
            !page.is_empty() && held < (300 + 130) << 10,
            "{large:?}: {held}"
        );
        // An author of the run served can't take the round, so the claim judges every
        // candidate and claims none; another agent claims it.
        let next = || claim_request(ClaimTarget::NextReady(one.clone()));
        if large == LargeText::ServedRun {
            let refused = store.claim(&at("mac:a", now), next(), &granted).await;
            assert!(
                matches!(refused, Err(StoreError::NotFound(Missing::ReadyTask))),
                "{refused:?}"
            );
        }
        let who = if large == LargeText::ServedRun {
            "mac:b"
        } else {
            "mac:a"
        };
        let claim = fresh(store.claim(&at(who, now), next(), &granted).await.unwrap());
        assert_eq!(claim.task, ready[0], "{large:?}");
        let _ = fresh(
            store
                .release(&at(who, now), &claim.task, &claim.token, None, &response)
                .await
                .unwrap(),
        );
    }
    let mut listed = Vec::new();
    loop {
        let filter = TaskFilter {
            after: listed.last().cloned(),
            limit: NonZeroU32::new(100),
            ..TaskFilter::default()
        };
        let budget = NonZeroU64::new(300 << 10).unwrap();
        let page = store.task_page(&filter, budget).await.unwrap();
        listed.extend(page.tasks.into_iter().map(|t| t.id));
        if !page.more {
            break;
        }
    }
    assert_eq!(listed, ids, "{large:?}");
}

// ---------------------------------------------------------------------------------------------
// Re-audit of PR #665 (F2, GitHub #693): many single-table commits before a burst.
// ---------------------------------------------------------------------------------------------

/// Many task-only commits (such as lease renewals) before a burst of large events: the failed
/// page of `event` spans past those renewals into the burst. Walking the span must not count
/// `task`'s change sets as `event`'s, so the burst still costs at most one reply
/// past the limit and every commit is read once, in order.
#[test]
fn many_task_only_commits_before_an_event_burst_cause_at_most_one_reset() {
    run(|| async {
        let Some((server, _)) = env().await else {
            return;
        };
        let patient = store_with_timeout(&server, PATIENT).await;
        tiny_tasks_in(&patient, "small", 300).await;
        let limit = NonZeroU32::new(100).unwrap();
        let paging = FeedPaging::new();
        let (small, _) = catch_up(&patient, &paging, Versionstamp::ZERO, limit, 100).await;
        let start = small.last().unwrap().versionstamp.next().unwrap();
        for _ in 0..600 {
            server
                .sql("UPDATE task:['small', 1] SET rev += 1 RETURN NONE")
                .await
                .unwrap();
        }
        for _ in 0..40 {
            server.sql(SMALL).await.unwrap();
        }
        for _ in 0..40 {
            server
                .sql(
                    "CREATE event SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                     at = time::now(), after = { text: string::repeat('m', 61440) } RETURN NONE",
                )
                .await
                .unwrap();
        }
        let (read, log) = catch_up(&patient, &paging, start, limit, 400).await;
        let mut all = whole_feed(&server).await;
        all.retain(|set| set.versionstamp >= start);
        assert_eq!(read, all, "every commit once, in order");
        let resets = log.iter().filter(|c| **c == Call::Failed).count() + cut_short(&log);
        eprintln!(
            "600 renewals before event burst: {resets} replies past the limit in {} calls: {log:?}",
            log.len()
        );
        no_two_failures_in_a_row(&log);
        assert_eq!(
            resets, 1,
            "one reply past the limit for one burst: {resets} ({log:?})"
        );
    });
}

/// Mirror of the renewals case: many event-only commits before a burst of large task-only
/// commits. `event`'s page succeeds and `task`'s fails; walking the span must not
/// count `event`'s change sets as `task`'s, so the burst still costs at most one reset.
#[test]
fn many_event_only_commits_before_a_task_burst_cause_at_most_one_reset() {
    run(|| async {
        let Some((server, _)) = env().await else {
            return;
        };
        let patient = store_with_timeout(&server, PATIENT).await;
        tiny_tasks_in(&patient, "small", 300).await;
        let limit = NonZeroU32::new(100).unwrap();
        let paging = FeedPaging::new();
        let (small, _) = catch_up(&patient, &paging, Versionstamp::ZERO, limit, 100).await;
        let start = small.last().unwrap().versionstamp.next().unwrap();
        for _ in 0..600 {
            server.sql(SMALL).await.unwrap();
        }
        for _ in 0..40 {
            server
                .sql("UPDATE task:['small', 1] SET rev += 1 RETURN NONE")
                .await
                .unwrap();
        }
        for _ in 0..40 {
            server
                .sql(
                    "UPDATE task:['small', 2] SET rev += 1, body = string::repeat('m', 61440) \
                     RETURN NONE",
                )
                .await
                .unwrap();
        }
        let (read, log) = catch_up(&patient, &paging, start, limit, 400).await;
        let mut all = whole_feed(&server).await;
        all.retain(|set| set.versionstamp >= start);
        assert_eq!(read, all, "every commit once, in order");
        let resets = log.iter().filter(|c| **c == Call::Failed).count() + cut_short(&log);
        eprintln!(
            "600 events before task burst: {resets} replies past the limit in {} calls: {log:?}",
            log.len()
        );
        no_two_failures_in_a_row(&log);
        assert_eq!(
            resets, 1,
            "one reply past the limit for one burst: {resets} ({log:?})"
        );
    });
}

// ---------------------------------------------------------------------------------------------
// Audit of PR #705 (S1): another reader's reset takes a page of one table, and the burst is the
// other table's.
// ---------------------------------------------------------------------------------------------

/// Another reader's reset takes this reader's page of `lost` table, at `start`, past which the
/// feed holds what `burst` writes: about a hundred change sets on, a burst. How the reader
/// catches up after it: no reply passes the limit, since the lost call's pages reached it.
async fn a_page_lost_before_a_burst(lost: &str, burst: impl AsyncFnOnce(&ScratchServer)) {
    let Some((server, _)) = env().await else {
        return;
    };
    let patient = store_with_timeout(&server, PATIENT).await;
    tiny_tasks_in(&patient, "small", 300).await;
    let limit = NonZeroU32::new(100).unwrap();
    let paging = FeedPaging::new();
    let (small, _) = catch_up(&patient, &paging, Versionstamp::ZERO, limit, 100).await;
    // Grown to pages of about a hundred, the lost one's size.
    for _ in 0..8 {
        let _ = patient
            .changes_since_paged(small[0].versionstamp, limit, &paging)
            .await
            .unwrap();
    }
    let start = small[small.len() - 5].versionstamp;
    burst(&server).await;

    let needle = format!("SHOW CHANGES FOR TABLE {lost} SINCE {} LIMIT", start.get());
    let (proxy, gate) = FaultProxy::start_gated(server.addr(), Request::surreal_query(&needle))
        .await
        .unwrap();
    let mut options = as_user(&server, server.musterd().unwrap());
    options.endpoint = format!("ws://{}", proxy.address());
    options.max_reply = CAP;
    options.transaction_timeout = PATIENT;
    let through = SurrealStore::open(options).await.unwrap();
    let call = through.changes_since_paged(start, limit, &paging);
    let cut = async {
        // Bounded, so that a call that never reaches its page fails instead of hanging.
        let held = async {
            while gate.arrived() == 0 {
                tokio::time::sleep(core::time::Duration::from_millis(5)).await;
            }
        };
        let _ = tokio::time::timeout(PATIENT / 2, held).await;
        proxy.cut_all();
    };
    let (stalled, ()) = tokio::join!(call, cut);
    assert!(stalled.is_err(), "{stalled:?}");
    assert!(gate.arrived() >= 1, "the call was lost in its page");

    let (read, log) = catch_up(&patient, &paging, start, limit, 400).await;
    let mut all = whole_feed(&server).await;
    all.retain(|set| set.versionstamp >= start);
    assert_eq!(read, all, "every commit once, in order");
    assert!(
        !log.contains(&Call::Failed) && cut_short(&log) == 0,
        "a reply past the limit for a burst that the lost page reached: {log:?}"
    );
}

/// The `event` page is lost before `task`'s is asked for, and the burst is of `task` alone, as
/// renewals of a task with a large body are.
#[test]
fn an_event_page_lost_to_anothers_reset_before_a_task_burst() {
    run(|| {
        a_page_lost_before_a_burst("event", async |server| {
            for _ in 0..70 {
                server
                    .sql("UPDATE task:['small', 1] SET rev += 1 RETURN NONE")
                    .await
                    .unwrap();
            }
            for _ in 0..40 {
                server
                    .sql(
                        "UPDATE task:['small', 2] SET rev += 1, \
                         body = string::repeat('m', 61440) RETURN NONE",
                    )
                    .await
                    .unwrap();
            }
        })
    });
}

/// The mirror: `event`'s page was read and held the first few of a burst of events, under the
/// limit, and then the call was lost with its `task` page, though `task`'s feed soon ends.
#[test]
fn a_task_page_lost_to_anothers_reset_before_an_event_burst() {
    run(|| {
        a_page_lost_before_a_burst("task", async |server| {
            for _ in 0..85 {
                server.sql(SMALL).await.unwrap();
            }
            for _ in 0..40 {
                server
                    .sql(
                        "CREATE event SET actor = 'admin', machine = 'musterd', \
                         verb = 'expired', at = time::now(), \
                         after = { text: string::repeat('m', 61440) } RETURN NONE",
                    )
                    .await
                    .unwrap();
            }
        })
    });
}

// ---------------------------------------------------------------------------------------------
// Follow-up to #705 (GitHub #720): skip re-reading rows already known to lie ahead during a
// careful walk.
// ---------------------------------------------------------------------------------------------

/// After a lost page, walking 800 commits of one table with 2 commits of the other table (pages
/// of 100) must not re-query the sparse table on every single commit: each call of 100 queries
/// the sparse table at most once while its next row lies ahead (plus once after consuming a row
/// of it), rather than 800+ times. Counts wire queries through [`FaultProxy`], not wall time,
/// so the test cannot flake under load.
#[test]
fn a_careful_walk_over_a_sparse_table_skips_rereading_rows_ahead() {
    run(|| async {
        for sparse_event in [true, false] {
            let Some((server, _)) = env().await else {
                return;
            };
            let patient = store_with_timeout(&server, PATIENT).await;
            tiny_tasks_in(&patient, "small", 300).await;
            let limit = NonZeroU32::new(100).unwrap();
            let paging = FeedPaging::new();
            let (small, _) = catch_up(&patient, &paging, Versionstamp::ZERO, limit, 100).await;
            for _ in 0..10 {
                let _ = patient
                    .changes_since_paged(small[0].versionstamp, limit, &paging)
                    .await
                    .unwrap();
            }
            let start = small.last().unwrap().versionstamp.next().unwrap();

            let (dense_sql, sparse_sql, sparse_table) = if sparse_event {
                (
                    "UPDATE task:['small', 1] SET rev += 1 RETURN NONE;",
                    SMALL,
                    "event",
                )
            } else {
                (
                    SMALL,
                    "UPDATE task:['small', 1] SET rev += 1 RETURN NONE;",
                    "task",
                )
            };
            for _ in 0..2 {
                for _ in 0..4 {
                    server.sql(&dense_sql.repeat(100)).await.unwrap();
                }
                server.sql(sparse_sql).await.unwrap();
            }

            // Lose the first page at `start` so `paging` enters the careful walk (size = 1).
            let lost_needle = format!(
                "SHOW CHANGES FOR TABLE {sparse_table} SINCE {} LIMIT",
                start.get()
            );
            let (cut_proxy, cut_gate) =
                FaultProxy::start_gated(server.addr(), Request::surreal_query(&lost_needle))
                    .await
                    .unwrap();
            let mut cut_options = as_user(&server, server.musterd().unwrap());
            cut_options.endpoint = format!("ws://{}", cut_proxy.address());
            cut_options.max_reply = CAP;
            cut_options.transaction_timeout = PATIENT;
            let through_cut = SurrealStore::open(cut_options).await.unwrap();
            let call = through_cut.changes_since_paged(start, limit, &paging);
            let cut = async {
                let held = async {
                    while cut_gate.arrived() == 0 {
                        tokio::time::sleep(core::time::Duration::from_millis(5)).await;
                    }
                };
                let _ = tokio::time::timeout(PATIENT / 2, held).await;
                cut_proxy.cut_all();
            };
            let (lost, ()) = tokio::join!(call, cut);
            assert!(lost.is_err(), "the page must be lost: {lost:?}");
            assert!(cut_gate.arrived() >= 1);

            // Walk all 802 commits through a counting proxy (every query passes immediately).
            let count_needle = format!("SHOW CHANGES FOR TABLE {sparse_table} ");
            let (proxy, gate) =
                FaultProxy::start_gated(server.addr(), Request::surreal_query(&count_needle))
                    .await
                    .unwrap();
            gate.release(100_000);
            let mut options = as_user(&server, server.musterd().unwrap());
            options.endpoint = format!("ws://{}", proxy.address());
            options.max_reply = CAP;
            options.transaction_timeout = PATIENT;
            let counted = SurrealStore::open(options).await.unwrap();
            let before_walk = gate.arrived();

            let (read, log) = catch_up(&counted, &paging, start, limit, 50).await;
            let sparse_queries = gate.arrived() - before_walk;
            let mut all = whole_feed(&server).await;
            all.retain(|set| set.versionstamp >= start);
            assert_eq!(
                read, all,
                "sparse={sparse_table}: every commit once, in order"
            );
            assert!(
                !log.contains(&Call::Failed) && cut_short(&log) == 0,
                "sparse={sparse_table}: unexpected failure/cut: {log:?}"
            );
            eprintln!(
                "sparse={sparse_table}: {} commits in {} calls, {sparse_queries} queries of {sparse_table}",
                read.len(),
                log.len(),
            );
            // 9 calls of limit 100 over 802 commits: 1 initial query per call + 1 after each of
            // the 2 sparse commits = ~11 queries. The old walk issued > 800 queries.
            assert!(
                sparse_queries <= 20,
                "sparse={sparse_table} re-queried too often: {sparse_queries} queries (expected <= 20)"
            );
        }
    });
}

/// The search index's text reads fetch the notes of a whole batch of tasks, and each task's cap
/// counts characters, so in four-byte text a batch can pass the reply limit that a task is far
/// under (GitHub #588): the notes' bodies are read in parts.
#[test]
fn texts_whose_notes_together_pass_the_reply_limit_are_read_in_parts() {
    run(|| async {
        let Some((_server, store)) = env().await else {
            return;
        };
        let ids = small_tasks(&store).await;
        let ids = &ids[..16];
        // 80 KB each, two a task: 2.5 MiB across the batch.
        let older = "\u{1F600}".repeat(20_000);
        let newer = "\u{1F680}".repeat(20_000);
        for id in ids {
            for note in [&older, &newer] {
                let _ = fresh(
                    store
                        .add_note(
                            &at("mac:w1", t0()),
                            id,
                            NoteKind::Progress,
                            note.clone(),
                            None,
                            &response,
                        )
                        .await
                        .unwrap(),
                );
            }
        }
        let want = format!("{newer}\n{older}\n");

        let texts = store.task_texts(ids).await.unwrap();
        assert_eq!(texts.len(), ids.len());
        for (text, id) in texts.iter().zip(ids) {
            assert_eq!(&text.task, id);
            assert!(text.notes() == want, "{id}: {} bytes", text.notes().len());
        }
        let page = store
            .index_texts(&"uwb".parse().unwrap(), None, NonZeroU64::MAX)
            .await
            .unwrap();
        assert_eq!(page.len(), usize::try_from(TASKS).unwrap());
        assert_eq!(page.iter().filter(|t| t.notes() == want).count(), ids.len());
    });
}

/// A part of the notes' bodies counts what a row takes beside its body, or many tiny notes
/// would make a part of one-character bodies whose reply is mostly rows (GitHub #588).
#[test]
fn tiny_notes_whose_rows_together_pass_the_reply_limit_are_read_in_parts() {
    run(|| async {
        let Some((server, _)) = env().await else {
            return;
        };
        let mut options = as_user(&server, server.musterd().unwrap());
        // Smaller than the rest of the file's, so that few notes are enough.
        options.max_reply = 256 << 10;
        let store = SurrealStore::open(options).await.unwrap();
        let ids = small_tasks(&store).await;
        let ids = &ids[..16];
        // 9,600 rows of note bodies are past the limit; each task's 600 listed are far under.
        let mut notes = String::new();
        for task in 1..=16 {
            write!(
                notes,
                "INSERT INTO note array::map(array::range(0, 600), |$n| {{ \
                 task: task:['uwb', {task}], author: 'mac:w1', kind: 'progress', \
                 body: 'x', created_at: time::now(), task_rev: $n + 2, task_seq: 0 }}) \
                 RETURN NONE; "
            )
            .unwrap();
        }
        server.sql(&notes).await.unwrap();

        let texts = store.task_texts(ids).await.unwrap();
        assert_eq!(texts.len(), ids.len());
        assert!(texts.iter().all(|t| t.notes() == "x\n".repeat(600)));
    });
}
