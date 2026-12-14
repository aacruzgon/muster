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

use core::num::NonZeroU32;
use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, IdempotencyKey, Lease, Priority, ProjectName, Revision, Status, TaskId, TaskKind,
    Title, Versionstamp,
};
use muster_store::migrate;
use muster_store::{
    ClaimGranted, ClaimRequest, ClaimTarget, ConnectOptions, Connection, Credentials, FeedPaging,
    NewTask, Password, ReadyQuery, RequestHash, Store, StoredResponse, SurrealStore, WriteContext,
    Written,
};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use runtime::run;

/// The tests' limit on one reply.
const CAP: usize = 1 << 20;

/// How many large tasks each test writes: together, past [`CAP`].
const TASKS: u32 = 20;

fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
    ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    )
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
            body: body(),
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
