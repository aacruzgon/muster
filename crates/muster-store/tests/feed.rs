//! S6's change feed (`changes_since`) and the notifier's `deferrals_ended` scan against a real
//! `surreal start` (4.0.1) on `surrealkv:`, as `musterd`: every documented behaviour, the
//! entries as the writes recorded them and as `MemStore` would, paging across the two tables'
//! feeds with a fixed-seed property test, and `deferrals_ended` against `MemStore`. The load
//! test is in `tests/feed_load.rs`.
//!
//! The store writes the tasks and links; root writes what no store method does yet (claims,
//! closures and deferrals, and commits that break the usual shape).
//!
//! Each test skips, with a message, when there is no `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/s6.rs"]
mod s6;

use core::fmt::Write as _;
use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Actor, EditGuard, HistoryEntry, Link, LinkKind, Priority, ProjectKey, ProjectName, SystemActor,
    TaskId, TaskKind, Title, Versionstamp,
};
use muster_store::{ChangeSet, NewTask, Store, TaskPatch};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::ScratchServer;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngSeed, TestRunner};
use runtime::run;
use s6::{ctx, fresh, response, setup};

async fn project<S: Store>(store: &S, key: &str) -> ProjectKey {
    let key: ProjectKey = key.parse().unwrap();
    let name = ProjectName::new(key.as_str()).unwrap();
    let _ = fresh(
        store
            .create_project(&ctx(), key.clone(), name, &response)
            .await
            .unwrap(),
    );
    key
}

fn new_task(project: &ProjectKey, title: &str) -> NewTask {
    NewTask {
        project: project.clone(),
        title: Title::new(title).unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    }
}

async fn create<S: Store>(store: &S, new: NewTask) -> TaskId {
    fresh(store.create_task(&ctx(), new, &response).await.unwrap()).id
}

fn limit(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap()
}

/// The whole feed, a page at a time.
async fn whole<S: Store>(store: &S, page: u32) -> Vec<ChangeSet> {
    let mut all: Vec<ChangeSet> = Vec::new();
    let mut since = Versionstamp::ZERO;
    loop {
        let found = store.changes_since(since, limit(page)).await.unwrap();
        let full = found.len() == usize::try_from(page.min(1000)).unwrap();
        let Some(last) = found.last() else { break };
        since = last.versionstamp.next().unwrap();
        all.extend(found);
        if !full {
            break;
        }
    }
    all
}

fn rid(id: &TaskId) -> String {
    format!("task:['{}', {}]", id.project, id.number)
}

// ---------------------------------------------------------------------------------------------
// What the feed holds
// ---------------------------------------------------------------------------------------------

#[test]
fn a_database_whose_tables_were_only_defined_has_an_empty_feed() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        for n in [1, 2, 1000, u32::MAX] {
            assert_eq!(
                store
                    .changes_since(Versionstamp::ZERO, limit(n))
                    .await
                    .unwrap(),
                [],
                "limit {n}"
            );
        }
        // A project has no change feed.
        project(&store, "uwb").await;
        assert_eq!(whole(&store, 1000).await, []);
        assert_eq!(
            store
                .changes_since(Versionstamp::from_raw(u64::MAX), limit(1))
                .await
                .unwrap(),
            []
        );
    });
}

/// The feed starts with the tables' definitions, before the first commit, and stays where it
/// starts as commits follow; a database made later starts later, as a restored one does, its
/// tables defined by the import (`musterd`'s search index tells the two apart by it).
#[test]
fn the_feed_starts_when_the_database_s_tables_were_defined() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let start = store.feed_start().await.unwrap().expect("the definitions");
        let uwb = project(&store, "uwb").await;
        let _ = create(&store, new_task(&uwb, "a")).await;
        let first = whole(&store, 1000).await[0].versionstamp;
        assert!(start < first, "{start:?} {first:?}");
        let _ = create(&store, new_task(&uwb, "b")).await;
        assert_eq!(store.feed_start().await.unwrap(), Some(start));

        let Some((_later, restored)) = setup().await else {
            return;
        };
        let later = restored
            .feed_start()
            .await
            .unwrap()
            .expect("the definitions");
        assert!(later > first, "{later:?} {first:?}");
    });
}

/// The same writes on a store: two tasks, then one that blocks the first under the second, an
/// edit, a link and an unlink.
async fn writes<S: Store>(store: &S) -> Vec<TaskId> {
    let uwb = project(store, "uwb").await;
    let a = create(store, new_task(&uwb, "a")).await;
    let b = create(store, new_task(&uwb, "b")).await;
    let mut c = new_task(&uwb, "c");
    c.blocks = vec![a.clone()];
    c.parent = Some(b.clone());
    let c = create(store, c).await;
    let patch = TaskPatch {
        title: Some(Title::new("edited").unwrap()),
        ..TaskPatch::default()
    };
    let _ = fresh(
        store
            .edit_task(&ctx(), &a, patch, EditGuard::RespectClaim, &response)
            .await
            .unwrap(),
    );
    let link = Link::new(LinkKind::RelatesTo, b.clone(), a.clone()).unwrap();
    let _ = fresh(store.link(&ctx(), link.clone(), &response).await.unwrap());
    fresh(store.unlink(&ctx(), link, &response).await.unwrap());
    vec![a, b, c]
}

/// What an entry says, apart from its id and time, which each store makes.
fn described(entry: &HistoryEntry) -> String {
    format!(
        "{:?} {:?} {:?} {:?} {:?}",
        entry.verb, entry.task, entry.actor, entry.before, entry.after
    )
}

#[test]
fn each_commit_is_one_change_set_with_its_events_in_the_order_written() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let tasks = writes(&store).await;
        let feed = whole(&store, 1000).await;
        assert_eq!(feed.len(), 6, "{feed:#?}");
        assert!(
            feed.windows(2)
                .all(|w| w[0].versionstamp < w[1].versionstamp),
            "{feed:#?}"
        );
        // As the in-memory store records the same writes: the same commits, the same events in
        // the same order.
        let mem = MemStore::new(MemClock::new(Timestamp::now()));
        writes(&mem).await;
        let shapes = |feed: &[ChangeSet]| -> Vec<Vec<String>> {
            feed.iter()
                .map(|c| c.entries.iter().map(described).collect())
                .collect()
        };
        assert_eq!(shapes(&feed), shapes(&whole(&mem, 1000).await));
        // The create with two links wrote five events about three tasks in one commit.
        assert_eq!(feed[2].entries.len(), 5, "{:#?}", feed[2]);

        // Each entry is the record `events` reads, id, time and all.
        let mut history = BTreeMap::new();
        for task in &tasks {
            for entry in store.events(task).await.unwrap() {
                history.insert(entry.id.clone(), entry);
            }
        }
        let entries: Vec<&HistoryEntry> = feed.iter().flat_map(|c| &c.entries).collect();
        assert_eq!(entries.len(), history.len());
        for entry in entries {
            assert_eq!(Some(entry), history.get(&entry.id));
        }

        // `since` includes its start; one past it leaves it out.
        for (i, set) in feed.iter().enumerate() {
            let from = store
                .changes_since(set.versionstamp, limit(1000))
                .await
                .unwrap();
            assert_eq!(from, feed[i..]);
            let after = store
                .changes_since(set.versionstamp.next().unwrap(), limit(1000))
                .await
                .unwrap();
            assert_eq!(after, feed[i + 1..]);
        }
        // The limit counts commits, not events.
        let one = store
            .changes_since(feed[2].versionstamp, limit(1))
            .await
            .unwrap();
        assert_eq!(one, feed[2..3]);
    });
}

#[test]
fn commits_without_events_and_events_without_tasks_are_fed_as_they_are() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = project(&store, "uwb").await;
        let task = create(&store, new_task(&uwb, "a")).await;
        let created = whole(&store, 1000).await;
        // A write of a task alone, as a lease extended is.
        server
            .sql(&format!("UPDATE {} SET rev += 1;", rid(&task)))
            .await
            .unwrap();
        // The reaper's event, one with no task, and an old one, then deleted as the archive
        // deletes it, in one transaction under its marker.
        server
            .sql(
                "CREATE event:a1 SET actor = 'reaper', machine = 'musterd', verb = 'expired', \
                 before = { status: 'in_progress', n: NULL }, at = time::now();",
            )
            .await
            .unwrap();
        server
            .sql(
                "CREATE event:old SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                 at = time::now() - 400d;",
            )
            .await
            .unwrap();
        server
            .sql(
                "BEGIN; CREATE event_archive:run SET cutoff = time::now() - 365d - 1s; \
                 DELETE event:old; DELETE event_archive:run; COMMIT;",
            )
            .await
            .unwrap();

        let feed = whole(&store, 1000).await;
        assert_eq!(feed.len(), 5, "{feed:#?}");
        assert_eq!(feed[0], created[0]);
        assert_eq!(feed[1].entries, [], "the task write");
        let reaped = &feed[2].entries[0];
        assert_eq!(reaped.id.as_str(), "a1");
        assert_eq!(reaped.task, None);
        assert_eq!(reaped.actor, Actor::System(SystemActor::Reaper));
        assert_eq!(
            reaped.before,
            Some(serde_json::json!({"status": "in_progress", "n": null}))
        );
        assert_eq!(reaped.after, None);
        assert_eq!(feed[3].entries[0].actor, Actor::System(SystemActor::Admin));
        assert_eq!(feed[4].entries, [], "the delete wrote no event");
    });
}

#[test]
fn the_clock_guards_read_is_empty_once_the_clock_passes_the_feed() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let uwb = project(&store, "uwb").await;
        let before = Timestamp::now();
        tokio::time::sleep(core::time::Duration::from_millis(5)).await;
        create(&store, new_task(&uwb, "a")).await;
        let behind = Versionstamp::at(before).unwrap();
        assert_eq!(
            store.changes_since(behind, limit(1)).await.unwrap().len(),
            1
        );
        tokio::time::sleep(core::time::Duration::from_millis(5)).await;
        let ahead = Versionstamp::at(Timestamp::now()).unwrap();
        assert_eq!(store.changes_since(ahead, limit(1)).await.unwrap(), []);
    });
}

/// One event that doesn't decode is skipped and logged, never a failed read: the notifier would
/// stall on it while it stays in the read window. The rest of its commit, and every commit after
/// it, are delivered.
#[test]
fn an_event_that_doesnt_decode_is_skipped_and_the_feed_goes_on() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        server
            .sql(
                "BEGIN; \
                 CREATE event:a1 SET actor = 'nobody', machine = 'musterd', verb = 'expired', \
                 at = time::now(); \
                 CREATE event:a2 SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                 at = time::now(); \
                 COMMIT;",
            )
            .await
            .unwrap();
        let key = project(&store, "after").await;
        let later = create(&store, new_task(&key, "after the bad event")).await;
        let feed = store
            .changes_since(Versionstamp::ZERO, limit(10))
            .await
            .unwrap();
        assert_eq!(feed.len(), 2, "{feed:#?}");
        let ids: Vec<String> = feed[0].entries.iter().map(|e| e.id.to_string()).collect();
        assert_eq!(ids, ["a2"], "the good event of the bad one's commit");
        assert_eq!(feed[0].entries[0].actor, Actor::System(SystemActor::Admin));
        let task = feed[1].entries[0].task.as_ref().unwrap();
        assert_eq!(task.id, later);
    });
}

#[test]
fn a_page_holds_at_most_a_thousand_commits() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        // 1,500 commits, one a statement, sent 100 at a time so that no one request outlasts
        // root's 30-second bound on a loaded machine.
        let create = "CREATE event SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                      at = time::now();";
        for _ in 0..15 {
            server.sql(&create.repeat(100)).await.unwrap();
        }
        for n in [1000, 1001, u32::MAX] {
            let page = store
                .changes_since(Versionstamp::ZERO, limit(n))
                .await
                .unwrap();
            assert_eq!(page.len(), 1000, "limit {n}");
            let rest = store
                .changes_since(page[999].versionstamp.next().unwrap(), limit(n))
                .await
                .unwrap();
            assert_eq!(rest.len(), 500, "limit {n}");
        }
        assert_eq!(whole(&store, 1000).await.len(), 1500);
    });
}

/// The feed's truth as root reads it: each commit once, by its stamp, with how many events it
/// wrote, the tables' definitions left out and counted. Fewer than 1,000 commits of each table.
async fn truth(server: &ScratchServer) -> (BTreeMap<u64, usize>, usize) {
    let mut found = BTreeMap::new();
    let mut definitions = 0;
    for table in ["task", "event"] {
        let rows = server
            .sql(&format!(
                "SHOW CHANGES FOR TABLE {table} SINCE 0 LIMIT 1000;"
            ))
            .await
            .unwrap()
            .swap_remove(0);
        let rows = rows.as_array().unwrap();
        assert!(rows.len() < 1000);
        for row in rows {
            let changes = row["changes"].as_array().unwrap();
            if changes.iter().all(|c| c.get("define_table").is_some()) {
                definitions += 1;
                continue;
            }
            let events = if table == "event" {
                changes.iter().filter(|c| c.get("update").is_some()).count()
            } else {
                0
            };
            *found
                .entry(row["versionstamp"].as_u64().unwrap())
                .or_insert(0) += events;
        }
    }
    (found, definitions)
}

/// What one commit of the random history writes.
#[derive(Debug, Clone, Copy)]
enum Commit {
    /// A task and no event.
    Task,
    /// Events and no task.
    Events(u8),
    /// A task and its events, in one transaction.
    Both(u8),
    /// A table defined again, in the middle of the history.
    Define,
}

/// Over a random history (fixed seed) of commits to the task feed, the event feed, both and
/// neither, in long runs so the two tables' pages end far apart, every page size and every
/// start reads the same commits as root's own read of both feeds, each once, in order.
#[test]
fn every_page_size_reads_every_commit_once_across_both_feeds() {
    run(|| async {
        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x5_6006),
            ..Config::default()
        });
        let commit = prop_oneof![
            3 => Just(Commit::Task),
            3 => (1u8..4).prop_map(Commit::Events),
            2 => (1u8..4).prop_map(Commit::Both),
            1 => Just(Commit::Define),
        ];
        // Runs of one kind of commit, some longer than the small pages.
        let history = prop::collection::vec((commit, 1usize..9), 12..30);
        let history = history.new_tree(&mut runner).unwrap().current();
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = project(&store, "uwb").await;
        let task = create(&store, new_task(&uwb, "a")).await;
        let event = "CREATE event SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                     at = time::now()";
        let write = format!("UPDATE {} SET rev += 1", rid(&task));
        let mut sql = String::new();
        for (commit, times) in &history {
            for _ in 0..*times {
                match commit {
                    Commit::Task => write!(sql, "{write};").unwrap(),
                    Commit::Events(n) | Commit::Both(n) => {
                        sql.push_str("BEGIN;");
                        if matches!(commit, Commit::Both(_)) {
                            write!(sql, "{write};").unwrap();
                        }
                        for _ in 0..*n {
                            write!(sql, "{event};").unwrap();
                        }
                        sql.push_str("COMMIT;");
                    }
                    Commit::Define => sql.push_str(
                        "DEFINE TABLE OVERWRITE task SCHEMAFULL CHANGEFEED 30d;\
                         DEFINE TABLE OVERWRITE event SCHEMAFULL CHANGEFEED 30d;",
                    ),
                }
            }
        }
        server.sql(&sql).await.unwrap();
        let (truth, definitions) = truth(&server).await;
        assert!(truth.len() > 40, "{}", truth.len());
        assert!(
            definitions > 2,
            "tables defined again mid-history: {definitions}"
        );
        let want: Vec<(u64, usize)> = truth.into_iter().collect();
        let shape = |sets: &[ChangeSet]| -> Vec<(u64, usize)> {
            sets.iter()
                .map(|s| (s.versionstamp.get(), s.entries.len()))
                .collect()
        };
        let everything = whole(&store, 1000).await;
        assert_eq!(shape(&everything), want);
        for page in [1, 2, 3, 5, 8, 13, 100] {
            assert_eq!(whole(&store, page).await, everything, "pages of {page}");
        }
        // From any start, a page is the next commits, as many as asked or as are left.
        let starts = (0..want.len(), 1u32..12);
        let starts = prop::collection::vec(starts, 60)
            .new_tree(&mut runner)
            .unwrap()
            .current();
        for (at, n) in starts {
            let from = everything[at].versionstamp;
            let end = everything.len().min(at + usize::try_from(n).unwrap());
            let got = store.changes_since(from, limit(n)).await.unwrap();
            assert_eq!(got, everything[at..end], "from {from}, {n}");
        }
    });
}

// ---------------------------------------------------------------------------------------------
// Deferrals
// ---------------------------------------------------------------------------------------------

/// Root sets `id`'s deferral and status, as S5's writes will.
async fn seed_state(server: &ScratchServer, id: &TaskId, defer: Option<Timestamp>, status: &str) {
    let defer = defer.map_or_else(|| "NONE".to_owned(), |t| format!("d'{t}'"));
    let extra = match status {
        "in_progress" => format!(
            ", claim = {{ agent: 'mac:w-1', token: '{}', epoch: 1, \
             claimed_at: time::now(), lease_until: time::now() }}, claim_epoch = 1",
            "ab".repeat(32)
        ),
        "blocked" => ", blocked = { reason: 'why', on: 'person', since: time::now() }".to_owned(),
        "closed" => ", outcome = 'done'".to_owned(),
        _ => String::new(),
    };
    server
        .sql(&format!(
            "UPDATE {} SET defer_until = {defer}, status = '{status}'{extra};",
            rid(id)
        ))
        .await
        .unwrap();
}

#[test]
fn deferrals_ended_lists_the_open_tasks_whose_own_or_parents_deferral_ended() {
    run(|| async {
        let Some((server, store)) = setup().await else {
            return;
        };
        let uwb = project(&store, "uwb").await;
        let web = project(&store, "uwb1").await;
        let after: Timestamp = "2026-11-24T10:00:00.000000007Z".parse().unwrap();
        let until: Timestamp = "2026-11-24T11:00:00.000000007Z".parse().unwrap();
        let nano = SignedDuration::from_nanos(1);
        let mut ids = Vec::new();
        for n in 1..=14 {
            ids.push(create(&store, new_task(&uwb, &format!("t{n}"))).await);
        }
        let other = create(&store, new_task(&web, "other project")).await;
        let task = |n: usize| ids[n - 1].clone();
        // The edges of the window: `after` is out, `until` is in.
        seed_state(&server, &task(1), Some(after), "open").await;
        seed_state(&server, &task(2), Some(after + nano), "open").await;
        seed_state(&server, &task(3), Some(until), "open").await;
        seed_state(&server, &task(4), Some(until + nano), "open").await;
        // Not open: left out.
        seed_state(&server, &task(5), Some(until), "in_progress").await;
        seed_state(&server, &task(6), Some(until), "blocked").await;
        seed_state(&server, &task(7), Some(until), "closed").await;
        // A parent's deferral, whatever the parent's status, counts for its open children.
        let parent_of =
            |parent: TaskId, child: TaskId| Link::new(LinkKind::ParentOf, parent, child).unwrap();
        for (parent, child) in [(7, 8), (7, 9), (3, 10), (5, 11), (1, 12), (4, 13)] {
            let link = parent_of(task(parent), task(child));
            let _ = fresh(store.link(&ctx(), link, &response).await.unwrap());
        }
        seed_state(&server, &task(9), None, "closed").await;
        // Both its own and its parent's ended: listed once.
        let link = parent_of(task(2), other.clone());
        let _ = fresh(store.link(&ctx(), link, &response).await.unwrap());
        seed_state(&server, &other, Some(until), "open").await;

        let got = store.deferrals_ended(after, until).await.unwrap();
        let mut want = vec![task(2), task(3), task(8), task(10), task(11), other.clone()];
        want.sort();
        assert_eq!(got, want);
        assert_eq!(got[3], task(10), "numbers in number order");
        // An empty or backwards window.
        assert_eq!(store.deferrals_ended(until, until).await.unwrap(), []);
        assert_eq!(store.deferrals_ended(until, after).await.unwrap(), []);
        assert_eq!(
            store
                .deferrals_ended(until + nano, until + SignedDuration::from_hours(1))
                .await
                .unwrap(),
            []
        );
    });
}

/// One random task: its deferral (in half-hours from a start), status, and parent.
#[derive(Debug, Clone)]
struct Deferred {
    defer: Option<i64>,
    closed: bool,
    parent: Option<usize>,
}

/// Over random tasks, parents, deferrals and closures (fixed seed), `deferrals_ended` answers
/// every window as `MemStore` does.
#[test]
fn random_deferrals_end_as_in_the_in_memory_store() {
    run(|| async {
        let mut runner = TestRunner::new(Config {
            rng_seed: RngSeed::Fixed(0x5_6007),
            ..Config::default()
        });
        let one = (
            proptest::option::of(0i64..8),
            any::<bool>(),
            proptest::option::of(0usize..14),
        )
            .prop_map(|(defer, closed, parent)| Deferred {
                defer,
                closed,
                parent,
            });
        let strategy = prop::collection::vec(one, 6..14);
        let start: Timestamp = "2026-11-24T08:00:00Z".parse().unwrap();
        let at = |halves: i64| start + SignedDuration::from_mins(30 * halves);
        let mut found = 0;
        for case in 0..5 {
            let tasks = strategy.new_tree(&mut runner).unwrap().current();
            let Some((server, store)) = setup().await else {
                return;
            };
            let mem = MemStore::new(MemClock::new(start));
            let uwb = project(&store, "uwb").await;
            project(&mem, "uwb").await;
            let mut ids = Vec::new();
            for n in 0..tasks.len() {
                let id = create(&store, new_task(&uwb, &format!("t{n}"))).await;
                assert_eq!(create(&mem, new_task(&uwb, &format!("t{n}"))).await, id);
                ids.push(id);
            }
            for (n, task) in tasks.iter().enumerate() {
                // A parent before its child, so no cycle.
                if let Some(parent) = task.parent.filter(|p| *p < n) {
                    let link =
                        Link::new(LinkKind::ParentOf, ids[parent].clone(), ids[n].clone()).unwrap();
                    let _ = fresh(store.link(&ctx(), link.clone(), &response).await.unwrap());
                    let _ = fresh(mem.link(&ctx(), link, &response).await.unwrap());
                }
            }
            for (n, task) in tasks.iter().enumerate() {
                let defer = task.defer.map(at);
                if defer.is_some() {
                    let _ = fresh(mem.defer(&ctx(), &ids[n], defer, &response).await.unwrap());
                }
                if task.closed {
                    let close = muster_store::CloseRequest {
                        task: ids[n].clone(),
                        credential: muster_core::Credential::Force,
                        outcome: muster_core::Outcome::Wontfix,
                        duplicate_of: None,
                        report: None,
                    };
                    let _ = fresh(mem.close(&ctx(), close, &response).await.unwrap());
                }
                // The task as `MemStore` holds it now, written as it is.
                let held = mem.task(&ids[n]).await.unwrap();
                let status = held.status().to_string();
                seed_state(&server, &ids[n], held.defer_until, &status).await;
            }
            for after in -1..8 {
                for until in after..9 {
                    let want = mem.deferrals_ended(at(after), at(until)).await.unwrap();
                    let got = store.deferrals_ended(at(after), at(until)).await.unwrap();
                    assert_eq!(got, want, "case {case}, ({after}, {until}]: {tasks:#?}");
                    found += got.len();
                }
            }
        }
        assert!(found > 100, "{found}");
    });
}
