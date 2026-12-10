//! The event archive's selection and delete, and the `append_only` guard that allows only
//! that delete (roadmap B3; docs/backup-and-recovery.md, "Event retention"; docs/data-model.md,
//! "Database guards").
//!
//! The store's tests run on `MemStore` and the embedded engine side by side, with `musterd`'s
//! clock set by the test. The guard's run against a scratch SurrealDB 4.0.1 as `musterd`, the
//! editor role, and skip without a `surreal` binary unless `MUSTER_REQUIRE_SURREAL=1`
//! (docs/testing.md).

#[path = "support/runtime.rs"]
mod runtime;

use core::num::NonZeroU32;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Credential, EventId, HistoryEntry, IdempotencyKey, Outcome, Priority, ProjectKey, ProjectName,
    TaskId, TaskKind, Title,
};
use muster_store::{
    ArchivableEvents, CloseRequest, ConnectOptions, Connection, Credentials, EVENT_RETENTION,
    NewTask, Password, RequestHash, Store, StoreError, StoredResponse, SurrealStore, TaskPatch,
    WriteContext, Written, event_archive_cutoff, migrate,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage, SurrealError};
use runtime::run;
use serde_json::json;

fn key(s: &str) -> ProjectKey {
    s.parse().unwrap()
}

fn rsp<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: Vec::new(),
    }
}

fn fresh<T>(w: Written<T>) -> T {
    match w {
        Written::Fresh(v) => v,
        Written::Replayed(r) => panic!("replayed: {r:?}"),
    }
}

fn new_task(project: &ProjectKey, title: &str) -> NewTask {
    NewTask {
        project: project.clone(),
        title: Title::new(title).unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::default(),
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    }
}

struct Writer {
    seq: u32,
}

impl Writer {
    fn new() -> Self {
        Self { seq: 0 }
    }

    fn at(&mut self, who: &str, now: Timestamp) -> WriteContext {
        self.seq += 1;
        WriteContext {
            agent: who.parse().unwrap(),
            idempotency: IdempotencyKey::new(format!("arch-{}", self.seq)).unwrap(),
            request_hash: RequestHash([u8::try_from(self.seq % 251).unwrap(); 32]),
            now,
        }
    }
}

async fn embedded_store() -> SurrealStore {
    let options = ConnectOptions::new("mem://", "muster", "main", Credentials::Unauthenticated);
    let conn = Connection::open(&options).await.unwrap();
    let _ = migrate::migrate(&conn).await.unwrap();
    SurrealStore::from_connection(conn, options).await.unwrap()
}

async fn create_at<S: Store>(
    store: &S,
    w: &mut Writer,
    p: &ProjectKey,
    title: &str,
    at: Timestamp,
) -> TaskId {
    fresh(
        store
            .create_task(&w.at("mac:orch", at), new_task(p, title), &rsp)
            .await
            .unwrap(),
    )
    .id
}

async fn edit_body_at<S: Store>(
    store: &S,
    w: &mut Writer,
    tid: &TaskId,
    body: &str,
    at: Timestamp,
) {
    fresh(
        store
            .edit_task(
                &w.at("mac:orch", at),
                tid,
                TaskPatch {
                    body: Some(body.to_owned()),
                    ..TaskPatch::default()
                },
                muster_core::EditGuard::RespectClaim,
                &rsp,
            )
            .await
            .unwrap(),
    );
}

async fn seed_boundary_and_clock_step_tasks<S: Store>(
    store: &S,
    w: &mut Writer,
    p: &ProjectKey,
    now: Timestamp,
) -> (TaskId, TaskId) {
    let cutoff = event_archive_cutoff(now);
    let d = |days: i64| SignedDuration::from_hours(days * 24);
    let ms = SignedDuration::from_millis;

    // t5: exact 1 ms boundary around `cutoff = now - 365d`, plus a young final event.
    let t5 = create_at(
        store,
        w,
        p,
        "boundary task",
        cutoff.checked_sub(ms(1)).unwrap(),
    )
    .await;
    edit_body_at(store, w, &t5, "at cutoff", cutoff).await;
    edit_body_at(
        store,
        w,
        &t5,
        "1ms inside",
        cutoff.checked_add(ms(1)).unwrap(),
    )
    .await;
    edit_body_at(
        store,
        w,
        &t5,
        "newest",
        now.checked_sub(SignedDuration::from_hours(1)).unwrap(),
    )
    .await;

    // t6: clock step-back: rev 1 (370d ago) has a newer `at` than rev 2 (400d ago).
    // Highest `(task_rev, task_seq)` is rev 2, so rev 1 is archived and rev 2 stays.
    let t6 = create_at(
        store,
        w,
        p,
        "clock step back",
        now.checked_sub(d(370)).unwrap(),
    )
    .await;
    edit_body_at(
        store,
        w,
        &t6,
        "higher rev older timestamp",
        now.checked_sub(d(400)).unwrap(),
    )
    .await;
    (t5, t6)
}

/// Seeds a rich set of old, boundary, multi-event, single-event, and clock-step-back tasks
/// against any `Store` and returns the six task ids.
async fn seed_archive_fixture<S: Store>(store: &S, now: Timestamp) -> [TaskId; 6] {
    let d = |days: i64| SignedDuration::from_hours(days * 24);
    let mut w = Writer::new();
    let p = key("uwb");
    fresh(
        store
            .create_project(
                &w.at("mac:orch", now.checked_sub(d(500)).unwrap()),
                p.clone(),
                ProjectName::new("UWB").unwrap(),
                &rsp,
            )
            .await
            .unwrap(),
    );

    let t1 = create_at(
        store,
        &mut w,
        &p,
        "single old event",
        now.checked_sub(d(400)).unwrap(),
    )
    .await;
    let t2 = create_at(
        store,
        &mut w,
        &p,
        "two old events",
        now.checked_sub(d(400)).unwrap(),
    )
    .await;
    edit_body_at(
        store,
        &mut w,
        &t2,
        "updated",
        now.checked_sub(d(380)).unwrap(),
    )
    .await;

    let t3 = create_at(
        store,
        &mut w,
        &p,
        "old then young",
        now.checked_sub(d(400)).unwrap(),
    )
    .await;
    edit_body_at(
        store,
        &mut w,
        &t3,
        "recent",
        now.checked_sub(d(10)).unwrap(),
    )
    .await;

    let t4 = create_at(
        store,
        &mut w,
        &p,
        "multi seq commit",
        now.checked_sub(d(400)).unwrap(),
    )
    .await;
    fresh(
        store
            .close(
                &w.at("mac:orch", now.checked_sub(d(390)).unwrap()),
                CloseRequest {
                    task: t4.clone(),
                    credential: Credential::Force,
                    outcome: Outcome::Wontfix,
                    report: None,
                },
                &rsp,
            )
            .await
            .unwrap(),
    );
    fresh(
        store
            .reopen(
                &w.at("mac:orch", now.checked_sub(d(380)).unwrap()),
                &t4,
                "needs another pass".to_owned(),
                &rsp,
            )
            .await
            .unwrap(),
    );

    let (t5, t6) = seed_boundary_and_clock_step_tasks(store, &mut w, &p, now).await;
    [t1, t2, t3, t4, t5, t6]
}

type EventShape = (Option<TaskId>, Option<(u32, u16)>, Timestamp);

/// Strips store-generated random event ids for cross-store comparison.
fn shape(entries: &[HistoryEntry]) -> Vec<EventShape> {
    entries
        .iter()
        .map(|e| {
            (
                e.task.as_ref().map(|t| t.id.clone()),
                e.task
                    .as_ref()
                    .map(|t| (t.position.task_rev.get(), t.position.seq)),
                e.at,
            )
        })
        .collect()
}

fn limit(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap()
}

fn ids(events: &[HistoryEntry]) -> Vec<EventId> {
    events.iter().map(|e| e.id.clone()).collect()
}

/// Every archivable event, in one call.
async fn all_archivable<S: Store>(store: &S, now: Timestamp) -> ArchivableEvents {
    let all = store.archivable_events(now, limit(1000)).await.unwrap();
    assert!(!all.has_more);
    all
}

/// Each task keeps an event, and its newest one is at the task's `rev`: `verify`'s check.
async fn assert_newest_kept<S: Store>(store: &S, tasks: &[TaskId]) {
    for id in tasks {
        let task = store.task(id).await.unwrap();
        let events = store.events(id).await.unwrap();
        let newest = events
            .last()
            .unwrap_or_else(|| panic!("{id} lost every event"));
        assert_eq!(
            newest.task.as_ref().unwrap().position.task_rev,
            task.rev,
            "{id}"
        );
    }
}

/// `delete_archived_events` refuses `ids` with [`StoreError::Retained`] naming `kept`, and
/// deletes nothing.
async fn assert_retained<S: Store>(store: &S, now: Timestamp, ids: &[EventId], kept: &EventId) {
    let before = all_archivable(store, now).await;
    match store.delete_archived_events(now, ids).await {
        Err(StoreError::Retained(id)) => assert_eq!(&id, kept),
        other => panic!("not refused for {kept}: {other:?}"),
    }
    assert_eq!(
        all_archivable(store, now).await,
        before,
        "something was deleted"
    );
}

/// Both stores select the same events, refuse the same deletes and leave the same history.
#[test]
fn the_archive_takes_only_old_events_and_never_a_tasks_newest() {
    run(|| async {
        let now: Timestamp = "2025-06-01T12:00:00Z".parse().unwrap();
        let cutoff = event_archive_cutoff(now);
        assert_eq!(now.duration_until(cutoff), -EVENT_RETENTION);

        let mem = MemStore::new(MemClock::new(now));
        let surreal = embedded_store().await;
        let tasks = seed_archive_fixture(&mem, now).await;
        assert_eq!(seed_archive_fixture(&surreal, now).await, tasks);
        let [t1, t2, t3, t4, t5, t6] = tasks.clone();

        let (m, s) = (
            all_archivable(&mem, now).await,
            all_archivable(&surreal, now).await,
        );
        assert_eq!((m.cutoff, s.cutoff), (cutoff, cutoff));
        let sorted = |events: &[HistoryEntry]| {
            let mut shapes = shape(events);
            shapes.sort();
            shapes
        };
        assert_eq!(sorted(&m.events), sorted(&s.events));
        for events in [&m.events, &s.events] {
            assert!(
                events
                    .windows(2)
                    .all(|p| (p[0].at, &p[0].id) < (p[1].at, &p[1].id))
            );
        }
        let places: BTreeSet<(TaskId, u32, u16)> = s
            .events
            .iter()
            .map(|e| {
                let t = e.task.as_ref().unwrap();
                (t.id.clone(), t.position.task_rev.get(), t.position.seq)
            })
            .collect();
        // t1's one event is its newest; t3's young edit keeps its old creation archivable;
        // t5's at the cut-off and 1 ms inside it stay; t6's rev 2 is older by `at` than its
        // rev 1 (the clock stepped back), and stays as the newest by place.
        assert_eq!(
            places,
            BTreeSet::from([
                (t2.clone(), 1, 0),
                (t3.clone(), 1, 0),
                (t4.clone(), 1, 0),
                (t4.clone(), 2, 0),
                (t4.clone(), 3, 0),
                (t5.clone(), 1, 0),
                (t6.clone(), 1, 0),
            ])
        );

        let refusals = [t1.clone(), t5.clone(), t6.clone()];
        mem.check_refusals(now, &refusals).await;
        surreal.check_refusals(now, &refusals).await;

        // Page by page, as the job does, and again after a crash: nothing is deleted twice.
        assert_eq!(mem.drain(now).await, 7);
        assert_eq!(surreal.drain(now).await, 7);
        assert_newest_kept(&mem, &tasks).await;
        assert_newest_kept(&surreal, &tasks).await;
        for id in &tasks {
            assert_eq!(
                shape(&mem.events(id).await.unwrap()),
                shape(&surreal.events(id).await.unwrap()),
                "{id}"
            );
        }
        assert_eq!(surreal.events(&t5).await.unwrap().len(), 3);
        let t6_left = surreal.events(&t6).await.unwrap();
        assert_eq!(shape(&t6_left)[0].1, Some((2, 0)));
    });
}

/// The same checks on either store, through the trait's futures.
trait Probe {
    fn check_refusals<'a>(
        &'a self,
        now: Timestamp,
        tasks: &'a [TaskId],
    ) -> core::pin::Pin<Box<dyn core::future::Future<Output = ()> + 'a>>;
    fn drain<'a>(
        &'a self,
        now: Timestamp,
    ) -> core::pin::Pin<Box<dyn core::future::Future<Output = u64> + 'a>>;
}

impl<S: Store> Probe for S {
    fn check_refusals<'a>(
        &'a self,
        now: Timestamp,
        tasks: &'a [TaskId],
    ) -> core::pin::Pin<Box<dyn core::future::Future<Output = ()> + 'a>> {
        Box::pin(async move {
            let [t1, t5, t6] = tasks else { unreachable!() };
            let old = all_archivable(self, now).await.events[0].id.clone();
            // A task's only event, old as it is, is its newest.
            let t1_only = self.events(t1).await.unwrap()[0].id.clone();
            assert_retained(self, now, &[old.clone(), t1_only.clone()], &t1_only).await;
            // At the cut-off, and 1 ms inside the retention.
            let t5_events = self.events(t5).await.unwrap();
            for young in &t5_events[1..3] {
                assert_retained(self, now, &[old.clone(), young.id.clone()], &young.id).await;
            }
            // The newest by place, though older by `at` than the event before it.
            let t6_newest = self.events(t6).await.unwrap()[1].id.clone();
            assert_retained(self, now, core::slice::from_ref(&t6_newest), &t6_newest).await;
        })
    }

    fn drain<'a>(
        &'a self,
        now: Timestamp,
    ) -> core::pin::Pin<Box<dyn core::future::Future<Output = u64> + 'a>> {
        Box::pin(async move {
            let mut total = 0;
            loop {
                let page = self.archivable_events(now, limit(3)).await.unwrap();
                if page.events.is_empty() {
                    assert!(!page.has_more);
                    return total;
                }
                assert!(page.events.len() <= 3);
                let page_ids = ids(&page.events);
                let deleted = self.delete_archived_events(now, &page_ids).await.unwrap();
                assert_eq!(deleted, u64::try_from(page_ids.len()).unwrap());
                // The job's recovery repeats the delete: it deletes nothing more.
                assert_eq!(
                    self.delete_archived_events(now, &page_ids).await.unwrap(),
                    0
                );
                total += deleted;
            }
        })
    }
}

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

fn refused(result: Result<Vec<serde_json::Value>, SurrealError>) {
    match result {
        Err(SurrealError::Query { reported, .. }) => {
            assert!(reported.contains("events are append-only"), "{reported}");
        }
        other => panic!("not refused by the guard: {other:?}"),
    }
}

/// The archive's own transaction, as `archive.rs` sends it, with the cut-off given as text.
fn archive_delete(cutoff: &str, ids: &str) -> String {
    format!("BEGIN; {} COMMIT;", archive_steps(cutoff, ids))
}

/// The archive's statements one at a time: the server then reports the guard's own refusal
/// of the `DELETE`, not the failed transaction's, and the last statement removes the marker.
fn archive_steps(cutoff: &str, ids: &str) -> String {
    format!(
        "CREATE event_archive:run SET cutoff = {cutoff} RETURN NONE; \
         DELETE [{ids}] RETURN BEFORE; DELETE event_archive:run RETURN NONE;"
    )
}

/// `edge` is exactly at a fixed instant, `young` inside the retention by any clock, `old`
/// and `old2` past it. Task uwb-1 has an old event at rev 10 and its newest, just as old, at
/// rev 11.
async fn guard_fixture(server: &ScratchServer, musterd: &Login) {
    let store = SurrealStore::open(as_user(server, musterd)).await.unwrap();
    let mut w = Writer::new();
    let p = key("uwb");
    let now = Timestamp::now();
    fresh(
        store
            .create_project(
                &w.at("mac:orch", now),
                p.clone(),
                ProjectName::new("UWB").unwrap(),
                &rsp,
            )
            .await
            .unwrap(),
    );
    create_at(&store, &mut w, &p, "kept", now).await;
    let task = ", task = task:['uwb', 1], task_seq = 0, task_rev =";
    let mut setup = String::new();
    for (id, at, place) in [
        ("old", "time::now() - 400d", String::new()),
        ("old2", "time::now() - 400d", String::new()),
        ("edge", "d'2020-06-01T00:00:00Z'", String::new()),
        ("young", "time::now() - 364d", String::new()),
        ("rev10", "time::now() - 400d", format!("{task} 10")),
        ("rev11", "time::now() - 400d", format!("{task} 11")),
    ] {
        write!(
            setup,
            "CREATE event:{id} SET actor = 'admin', machine = 'musterd', verb = 'expired', \
             at = {at}{place};"
        )
        .unwrap();
    }
    server.sql_as(musterd, &setup).await.unwrap();
}

/// The guard allows the archive's delete and nothing else, against a real server, as
/// `musterd` signs in.
#[test]
fn the_guard_allows_only_the_archives_delete() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let musterd = server.musterd().unwrap().clone();
        let sql = async |q: String| server.sql_as(&musterd, &q).await;

        guard_fixture(&server, &musterd).await;

        // Any other delete of an event is refused, old as it is.
        for delete in [
            "DELETE event:old",
            "DELETE event WHERE at < time::now() - 365d",
            "DELETE [event:old, event:rev10]",
        ] {
            refused(sql(delete.to_owned()).await);
        }
        // ... and every update, as before.
        refused(sql("UPDATE event:old SET verb = 'closed'".to_owned()).await);

        // The archive's delete of an event 1 ms inside its cut-off, or at it, is refused.
        refused(sql(archive_steps("d'2020-06-01T00:00:00Z' - 1ms", "event:edge")).await);
        refused(sql(archive_steps("d'2020-06-01T00:00:00Z'", "event:edge")).await);
        // A cut-off from a clock ahead of the database's isn't past its retention: refused.
        refused(sql(archive_steps("time::now() - 364d", "event:old")).await);
        // A young event refuses the whole delete, with the old event beside it.
        refused(
            sql(archive_steps(
                "time::now() - 399d",
                "event:old, event:young",
            ))
            .await,
        );
        // A task's newest event is refused, and so is the delete that holds it.
        refused(
            sql(archive_steps(
                "time::now() - 366d",
                "event:rev10, event:rev11",
            ))
            .await,
        );
        let left = server
            .sql(
                "SELECT VALUE record::id(id) FROM event WHERE task_rev != 1 ORDER BY id; \
                  SELECT * FROM event_archive",
            )
            .await
            .unwrap();
        assert_eq!(
            left[0],
            json!(["edge", "old", "old2", "rev10", "rev11", "young"])
        );
        assert_eq!(left[1], json!([]));

        // The archive's delete, 1 ms past the edge, takes old events that aren't a task's
        // newest, and leaves no marker.
        sql(archive_delete(
            "d'2020-06-01T00:00:00Z' + 1ms",
            "event:edge",
        ))
        .await
        .unwrap();
        sql(archive_delete(
            "time::now() - 366d",
            "event:old, event:rev10",
        ))
        .await
        .unwrap();
        let left = server
            .sql(
                "SELECT VALUE record::id(id) FROM event WHERE task_rev != 1 ORDER BY id; \
                  SELECT * FROM event_archive",
            )
            .await
            .unwrap();
        assert_eq!(left[0], json!(["old2", "rev11", "young"]));
        assert_eq!(left[1], json!([]));

        // A marker left committed fails the archive's next delete instead of being reused.
        sql("CREATE event_archive:run SET cutoff = time::now() - 400d".to_owned())
            .await
            .unwrap();
        let err = sql(archive_delete("time::now() - 366d", "event:old2"))
            .await
            .unwrap_err();
        let SurrealError::Query { reported, .. } = err else {
            panic!("{err:?}");
        };
        assert!(
            reported.contains("`event_archive:run` already exists"),
            "{reported}"
        );
    });
}

/// The store's archive against a real server as `musterd`: it selects and deletes what the
/// embedded engine does, refuses with a typed error what the guard would, and leaves no
/// marker.
#[test]
fn the_store_archives_through_the_guard_on_a_server() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let musterd = server.musterd().unwrap().clone();
        let store = SurrealStore::open(as_user(&server, &musterd))
            .await
            .unwrap();

        let now: Timestamp = "2025-06-01T12:00:00Z".parse().unwrap();
        let tasks = seed_archive_fixture(&store, now).await;
        server
            .sql_as(
                &musterd,
                "CREATE event:orphan SET actor = 'admin', machine = 'musterd', \
                 verb = 'expired', at = d'2024-01-01T00:00:00Z';",
            )
            .await
            .unwrap();

        store
            .check_refusals(now, &[tasks[0].clone(), tasks[4].clone(), tasks[5].clone()])
            .await;
        let all = all_archivable(&store, now).await;
        assert!(all.events.iter().any(|e| e.id.as_str() == "orphan"));
        assert_eq!(store.drain(now).await, 8);
        assert_newest_kept(&store, &tasks).await;
        let marker = server.sql("SELECT * FROM event_archive").await.unwrap();
        assert_eq!(marker[0], json!([]));
    });
}

/// The store's own delete fails on a marker some other write left committed, deleting
/// nothing and leaving the marker for someone to look at: it creates the marker, so it never
/// reuses one.
#[test]
fn the_stores_delete_fails_on_a_committed_marker() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let musterd = server.musterd().unwrap().clone();
        guard_fixture(&server, &musterd).await;
        let store = SurrealStore::open(as_user(&server, &musterd))
            .await
            .unwrap();
        server
            .sql_as(
                &musterd,
                "CREATE event_archive:run SET cutoff = time::now() - 400d",
            )
            .await
            .unwrap();

        let old = EventId::new("old").unwrap();
        let err = store
            .delete_archived_events(Timestamp::now(), &[old])
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("already exists"), "{err:?}");
        let left = server
            .sql(
                "SELECT VALUE record::id(id) FROM event:old; \
                 SELECT VALUE record::id(id) FROM event_archive",
            )
            .await
            .unwrap();
        assert_eq!(left[0], json!(["old"]));
        assert_eq!(left[1], json!(["run"]));
    });
}

/// Only the archive writes the marker the guard reads, so it is the only delete of an event.
#[test]
fn only_the_archive_names_the_marker() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut naming = Vec::new();
    for entry in std::fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if text.contains("event_archive:") {
            naming.push(path.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    assert_eq!(naming, ["archive.rs"]);
}
