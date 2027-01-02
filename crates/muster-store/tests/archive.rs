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
use std::ops::Range;
use std::path::Path;
use std::slice;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    Credential, EventId, EventVerb, ExitCode, HistoryEntry, IdempotencyKey, Lease, Link, LinkKind,
    Outcome, Priority, Project, ProjectKey, ProjectName, TaskId, TaskKind, TaskNumber, Title,
};
use muster_store::{
    ArchivableEvents, CloseRequest, ConnectOptions, Connection, Credentials, DecisionAnswer,
    DecisionQuestion, EVENT_RETENTION, ImportFile, MAX_REPLY, NewTask, Password, ProcedureStart,
    ProcedureVersion, RequestHash, StepOutcome, StepRequest, Store, StoreError, StoredResponse,
    SurrealStore, TaskPatch, TransactionTimedOut, WriteContext, Written, event_archive_cutoff,
    migrate, schema::MIGRATIONS,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::proxy::{FaultProxy, Request};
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
    let options = muster_testkit::surreal::patient(ConnectOptions::new(
        "mem://",
        "muster",
        "main",
        Credentials::Unauthenticated,
    ));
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

async fn close_at<S: Store>(store: &S, w: &mut Writer, tid: &TaskId, at: Timestamp) {
    fresh(
        store
            .close(
                &w.at("mac:orch", at),
                CloseRequest {
                    task: tid.clone(),
                    credential: Credential::Force,
                    outcome: Outcome::Wontfix,
                    duplicate_of: None,
                    report: None,
                },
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

    // t5: exact 1 ms boundary around `cutoff = now - 365d`, plus a young close, so the old
    // creation isn't the newest record of its status.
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
    close_at(
        store,
        w,
        &t5,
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
    close_at(store, w, &t6, now.checked_sub(d(400)).unwrap()).await;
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
        "old edits",
        now.checked_sub(d(400)).unwrap(),
    )
    .await;
    for (body, age) in [("updated", 380), ("updated again", 379)] {
        edit_body_at(store, &mut w, &t2, body, now.checked_sub(d(age)).unwrap()).await;
    }

    let t3 = create_at(
        store,
        &mut w,
        &p,
        "old then young",
        now.checked_sub(d(400)).unwrap(),
    )
    .await;
    close_at(store, &mut w, &t3, now.checked_sub(d(10)).unwrap()).await;

    let t4 = create_at(
        store,
        &mut w,
        &p,
        "multi seq commit",
        now.checked_sub(d(400)).unwrap(),
    )
    .await;
    close_at(store, &mut w, &t4, now.checked_sub(d(390)).unwrap()).await;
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
    let all = store
        .archivable_events(now, None, limit(1000))
        .await
        .unwrap();
    assert!(!all.has_more);
    all
}

/// Each task keeps an event, its newest one at the task's `rev`, and its newest record of
/// its status, which says the status it has: `verify`'s checks.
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
        let status = events
            .iter()
            .rev()
            .find(|e| e.verb.records_status())
            .unwrap_or_else(|| panic!("{id} lost every record of its status"));
        assert_eq!(
            status.after.as_ref().unwrap()["status"],
            json!(task.status()),
            "{id}"
        );
    }
}

/// The archive's delete by the clock as it is now, as `musterd` calls it. The guard takes a
/// cut-off for a minute only, and on a loaded machine a test's setup alone can outlast that:
/// a delete by the test's first `now` is then refused (GitHub #867).
async fn delete_now<S: Store>(store: &S, ids: &[EventId]) -> u64 {
    store
        .delete_archived_events(Timestamp::now(), ids)
        .await
        .unwrap()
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
        // The real time: the guard refuses a cut-off a minute older than its retention.
        let now = Timestamp::now();
        let cutoff = event_archive_cutoff(now);
        assert_eq!(now.duration_until(cutoff), -EVENT_RETENTION);

        let mem = MemStore::new(MemClock::new(now));
        let surreal = embedded_store().await;
        let tasks = seed_archive_fixture(&mem, now).await;
        assert_eq!(seed_archive_fixture(&surreal, now).await, tasks);
        let [_, t2, t3, t4, t5, t6] = tasks.clone();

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
        // t1's one event is its newest. t2's creation stays as the only record of its
        // status, and its last edit as its newest. t3's young close keeps its old creation
        // archivable. t4's reopen stays as the newest record of its status, with the note
        // after it. t5's at the cut-off and 1 ms inside it stay. t6's rev 2 is older by `at`
        // than its rev 1 (the clock stepped back), and stays as the newest by place.
        assert_eq!(
            places,
            BTreeSet::from([
                (t2.clone(), 2, 0),
                (t3.clone(), 1, 0),
                (t4.clone(), 1, 0),
                (t4.clone(), 2, 0),
                (t5.clone(), 1, 0),
                (t6.clone(), 1, 0),
            ])
        );

        mem.check_refusals(now, &tasks).await;
        surreal.check_refusals(now, &tasks).await;

        // Page by page, as the job does, and again after a crash: nothing is deleted twice.
        assert_eq!(mem.drain(now).await, 6);
        assert_eq!(surreal.drain(now).await, 6);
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
            let [t1, t2, _, t4, t5, t6] = tasks else {
                unreachable!()
            };
            let old = all_archivable(self, now).await.events[0].id.clone();
            // A task's only event, old as it is, is its newest.
            let t1_only = self.events(t1).await.unwrap()[0].id.clone();
            assert_retained(self, now, &[old.clone(), t1_only.clone()], &t1_only).await;
            // The newest record of a task's status, with later events after it: t2's
            // creation, before two edits, and t4's reopen, before its note.
            for (task, at) in [(t2, 0), (t4, 2)] {
                let record = self.events(task).await.unwrap()[at].id.clone();
                assert_retained(self, now, &[old.clone(), record.clone()], &record).await;
            }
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
            let mut from = None;
            loop {
                let page = self.archivable_events(now, from.as_ref(), limit(3));
                let page = page.await.unwrap();
                if page.events.is_empty() {
                    assert!(!page.has_more);
                    return total;
                }
                assert!(page.events.len() <= 3);
                let page_ids = ids(&page.events);
                let deleted = delete_now(self, &page_ids).await;
                assert_eq!(deleted, u64::try_from(page_ids.len()).unwrap());
                // The job's recovery repeats the delete: it deletes nothing more.
                assert_eq!(delete_now(self, &page_ids).await, 0);
                total += deleted;
                // After the last page it starts over, and finds nothing left.
                from = page.next;
            }
        })
    }
}

/// Beside a task's newest event and newest record of its status, the archive keeps its newest
/// record of its run and of its decisions, however old and whatever came after: `verify`
/// compares the task with them (docs/procedures.md, "Export, import and restore").
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one history, from the definition to the archive's delete"
)]
fn the_archive_keeps_a_tasks_newest_run_and_decision_events() {
    run(|| async {
        let now = Timestamp::now();
        let ago = |days: i64| now - SignedDuration::from_hours(days * 24);
        let store = embedded_store().await;
        let mut w = Writer::new();
        let p = key("uwb");
        let name = ProjectName::new("UWB").unwrap();
        let ctx = w.at("mac:orch", ago(500));
        fresh(
            store
                .create_project(&ctx, p.clone(), name, &rsp)
                .await
                .unwrap(),
        );
        let definition = serde_json::from_value(json!({
            "name": "pr", "head": "head", "on_new_head": "ci", "step": [
                {"name": "build", "kind": "work", "evidence": {"head": "sha"}, "next": "ci"},
                {"name": "ci", "kind": "check", "by": "anyone"}
            ]
        }))
        .unwrap();
        let ctx = w.at("mac:orch", ago(500));
        fresh(
            store
                .define_procedure(&ctx, &p, &definition, &rsp)
                .await
                .unwrap(),
        );

        let id = create_at(&store, &mut w, &p, "asked while it ran", ago(400)).await;
        let start = ProcedureStart {
            name: "pr".to_owned(),
            evidence: muster_core::Evidence::new(),
        };
        let ctx = w.at("mac:orch", ago(399));
        fresh(
            store
                .start_procedure(&ctx, &id, &start, &rsp)
                .await
                .unwrap(),
        );
        let question = DecisionQuestion {
            question: "Which?".to_owned(),
            options: Vec::new(),
            to: muster_core::DecisionAddressee::Person,
        };
        let ctx = w.at("mac:orch", ago(398));
        fresh(
            store
                .raise_decision(&ctx, &id, &question, &rsp)
                .await
                .unwrap(),
        );
        let request = StepRequest {
            task: id.clone(),
            step: "build".to_owned(),
            outcome: StepOutcome::Head,
            evidence: serde_json::from_value(json!({"head": "a".repeat(40)})).unwrap(),
            report: None,
            reason: None,
            credential: Credential::NoToken,
            launcher: None,
            lease: Lease::new(Lease::MIN).unwrap(),
        };
        let ctx = w.at("mac:orch", ago(397));
        fresh(store.report_step(&ctx, request, &rsp).await.unwrap());
        let answer = DecisionAnswer {
            number: 1,
            answer: "this".to_owned(),
            send_back: false,
            launcher: None,
        };
        let ctx = w.at("mac:human", ago(396));
        fresh(
            store
                .answer_decision(&ctx, &id, &answer, &rsp)
                .await
                .unwrap(),
        );
        for (body, days) in [("edited", 395), ("edited again", 394)] {
            edit_body_at(&store, &mut w, &id, body, ago(days)).await;
        }

        let verbs = async || -> Vec<EventVerb> {
            let events = store.events(&id).await.unwrap();
            events.into_iter().map(|e| e.verb).collect()
        };
        let kept = [
            EventVerb::Created,
            EventVerb::StepReported,
            EventVerb::DecisionAnswered,
            EventVerb::Edited,
        ];
        let events = store.events(&id).await.unwrap();
        for verb in kept {
            let newest = events.iter().rfind(|e| e.verb == verb).unwrap();
            assert_retained(&store, now, slice::from_ref(&newest.id), &newest.id).await;
        }
        let old = all_archivable(&store, now).await;
        let taken: Vec<EventVerb> = old.events.iter().map(|e| e.verb).collect();
        assert_eq!(
            taken,
            [
                EventVerb::ProcedureStarted,
                EventVerb::DecisionRaised,
                EventVerb::Edited
            ]
        );
        let ids = ids(&old.events);
        assert_eq!(delete_now(&store, &ids).await, 3);
        assert_eq!(verbs().await, kept);
    });
}

/// A file of project `uwb`, whose task 1 follows a run and has a decision. `MemStore` writes the
/// events of either only from an import.
fn file_with_a_run(at: Timestamp) -> ImportFile {
    let definition = serde_json::from_value(json!({
        "name": "pr", "step": [{"name": "build", "kind": "work"}]
    }))
    .unwrap();
    let task = serde_json::from_value(json!({
        "id": "uwb-1", "title": "asked while it ran", "status": "open", "claim_epoch": 0,
        "rev": 1, "created_at": at, "updated_at": at,
        "procedure": {
            "name": "pr", "version": 1, "step": "build", "since": at, "round": 1,
            "rounds": {"build": 1}, "heads": [], "start": {}, "evidence": {}, "authors": [],
            "breaches": 0
        },
        "decisions": [{
            "n": 1, "question": "Which?", "options": [], "to": "person", "by": "mac:orch", "at": at
        }]
    }))
    .unwrap();
    let project = Project {
        key: key("uwb"),
        name: ProjectName::new("UWB").unwrap(),
        repos: Vec::new(),
        next_number: TaskNumber::new(NonZeroU32::new(2).unwrap()),
        roadmap: None,
        created_at: at,
    };
    let definition = ProcedureVersion {
        project: key("uwb"),
        version: 1,
        definition,
        defined_by: "mac:orch".parse().unwrap(),
        defined_at: at,
    };
    ImportFile {
        projects: vec![(1, project)],
        procedures: vec![(2, definition)],
        tasks: vec![(3, task)],
        ..ImportFile::default()
    }
}

/// The verbs of `id`'s events that the archive leaves, once it has taken all it may.
async fn left_after_the_archive<S: Store>(
    store: &S,
    now: Timestamp,
    id: &TaskId,
) -> Vec<EventVerb> {
    let taken = ids(&all_archivable(store, now).await.events);
    let deleted = delete_now(store, &taken).await;
    assert_eq!(deleted, u64::try_from(taken.len()).unwrap());
    let left = store.events(id).await.unwrap();
    left.iter().map(|e| e.verb).collect()
}

/// An imported task's events say how its status, its run and its decisions stand, and both
/// stores keep all three through the edits after them.
#[test]
fn both_stores_keep_an_imported_tasks_run_and_decision_events() {
    async fn check<S: Store>(store: &S) {
        let now = Timestamp::now();
        let ago = |days: i64| now - SignedDuration::from_hours(days * 24);
        let mut w = Writer::new();
        let id: TaskId = "uwb-1".parse().unwrap();
        let ctx = w.at("mac:orch", ago(400));
        let file = file_with_a_run(ago(400));
        fresh(store.import(&ctx, &file, &rsp).await.unwrap());
        for (body, days) in [("edited", 395), ("edited again", 394)] {
            edit_body_at(store, &mut w, &id, body, ago(days)).await;
        }
        for event in &store.events(&id).await.unwrap()[1..3] {
            assert_retained(store, now, slice::from_ref(&event.id), &event.id).await;
        }
        assert_eq!(
            left_after_the_archive(store, now, &id).await,
            [
                EventVerb::Created,
                EventVerb::ProcedureStarted,
                EventVerb::DecisionRaised,
                EventVerb::Edited
            ]
        );
    }
    run(|| async {
        check(&MemStore::new(MemClock::new(Timestamp::now()))).await;
        check(&embedded_store().await).await;
    });
}

/// A task linked under another and unlinked again, `linked` and `unlinked` days ago, then
/// edited lately. Gives its id and its two `placed` events, in the task's order.
async fn moved<S: Store>(
    store: &S,
    w: &mut Writer,
    now: Timestamp,
    [linked, unlinked]: [i64; 2],
) -> (TaskId, [HistoryEntry; 2]) {
    let ago = |days: i64| now - SignedDuration::from_hours(days * 24);
    let p = key("uwb");
    let over = create_at(store, w, &p, "over", ago(400)).await;
    let id = create_at(store, w, &p, "moved", ago(400)).await;
    let link = Link::new(LinkKind::ParentOf, over, id.clone()).unwrap();
    let ctx = w.at("mac:orch", ago(linked));
    fresh(store.link(&ctx, link.clone(), &rsp).await.unwrap());
    let ctx = w.at("mac:orch", ago(unlinked));
    fresh(store.unlink(&ctx, link, &rsp).await.unwrap());
    edit_body_at(store, w, &id, "edited", ago(10)).await;
    let mut events = store.events(&id).await.unwrap();
    events.retain(|e| e.verb == EventVerb::Placed);
    let placed: [HistoryEntry; 2] = events.try_into().unwrap();
    assert_eq!([placed[0].at, placed[1].at], [ago(linked), ago(unlinked)]);
    (id, placed)
}

/// A task's newest `placed` event stays, newest by its place in the task's history. Of two moves
/// that overlap, or with a clock stepped back between them, the later may have the older time,
/// and would go first: `verify` would then hold the task to the move before it, and name a sound
/// task (docs/backup-and-recovery.md, "Event retention").
async fn keeps_the_newest_placed_event<S: Store>(store: &S) {
    let now = Timestamp::now();
    let mut w = Writer::new();
    let ctx = w.at("mac:orch", now - SignedDuration::from_hours(500 * 24));
    let name = ProjectName::new("UWB").unwrap();
    fresh(
        store
            .create_project(&ctx, key("uwb"), name, &rsp)
            .await
            .unwrap(),
    );
    // The cut-off is between the two moves of the first, and after both of the second.
    let split = moved(store, &mut w, now, [360, 370]).await;
    let both_old = moved(store, &mut w, now, [370, 380]).await;

    for (_, [_, newest]) in [&split, &both_old] {
        assert_retained(store, now, slice::from_ref(&newest.id), &newest.id).await;
    }
    let taken = all_archivable(store, now).await.events;
    let placed: Vec<&EventId> = taken
        .iter()
        .filter(|e| e.verb == EventVerb::Placed)
        .map(|e| &e.id)
        .collect();
    assert_eq!(placed, [&both_old.1[0].id]);
    let _ = delete_now(store, &ids(&taken)).await;
    for (id, [_, newest]) in [&split, &both_old] {
        let left = store.events(id).await.unwrap();
        let last = left.iter().rfind(|e| e.verb == EventVerb::Placed);
        assert_eq!(last, Some(newest), "{id}");
        assert_eq!(newest.after.as_ref().unwrap()["parent"], json!(null));
    }
}

#[test]
fn the_archive_keeps_a_tasks_newest_placed_event_though_an_older_one_has_a_later_time() {
    run(|| async { keeps_the_newest_placed_event(&embedded_store().await).await });
}

#[test]
fn memstores_archive_keeps_a_tasks_newest_placed_event_too() {
    run(|| async {
        let store = MemStore::new(MemClock::new(Timestamp::now()));
        keeps_the_newest_placed_event(&store).await;
    });
}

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

/// Reply limit used by the large-event archive tests, matching `reply_cap.rs`: 1 MiB instead
/// of the 64 MiB default (64x smaller), so the archive's 1/8 page budget (128 KiB) and 15/16
/// single-event cap (960 KiB) are exercised without writing tens of megabytes to SurrealDB.
const LARGE_EVENT_CAP: usize = 1 << 20;

/// A scratch server at the current schema and a store on it, reached through a proxy that
/// counts the bytes SurrealDB answers with; `None` without a `surreal` binary. The large
/// events' tests aren't about speed, so their calls get longer than the store's 2 seconds.
async fn proxied_store() -> Option<(ScratchServer, FaultProxy, SurrealStore)> {
    proxied_store_with_cap(MAX_REPLY).await
}

async fn proxied_store_with_cap(
    max_reply: usize,
) -> Option<(ScratchServer, FaultProxy, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let proxy = FaultProxy::start(server.addr()).await.unwrap();
    let mut options = as_user(&server, server.musterd().unwrap());
    options.endpoint = format!("ws://{}", proxy.address());
    options.transaction_timeout = Duration::from_secs(20);
    options.max_reply = max_reply;
    let store = SurrealStore::open(options).await.unwrap();
    Some((server, proxy, store))
}

/// Seeds the task-less event `id`, `second` seconds into 2020, whose `after` body is
/// `bytes` bytes long, written directly in SQL so it isn't bounded by the HTTP API's
/// request cap. `string::repeat` caps one call at 1 MiB, so larger bodies join chunks.
async fn seed_event_of_bytes(server: &ScratchServer, id: &str, second: u32, bytes: usize) {
    const MAX_REPEAT: usize = 1_000_000;
    let body: Vec<String> = (0..bytes)
        .step_by(MAX_REPEAT)
        .map(|at| format!("string::repeat('x', {})", MAX_REPEAT.min(bytes - at)))
        .collect();
    let body = body.join(" + ");
    let sql = format!(
        "CREATE event:{id} SET actor = 'admin', machine = 'musterd', verb = 'expired', \
         at = d'2020-01-01T00:00:{second:02}Z', after = {{ body: {body} }} \
         RETURN NONE;"
    );
    server.sql(&sql).await.unwrap();
}

fn body_len(event: &HistoryEntry) -> usize {
    event.after.as_ref().unwrap()["body"]
        .as_str()
        .unwrap()
        .len()
}

/// An event over the batch's 1/8 reply budget goes alone, up to what one reply can carry
/// (15/16 of `max_reply`): the archive takes each and moves on, and never answers an empty
/// batch with more left.
#[test]
fn a_large_event_is_archived_in_a_batch_of_its_own() {
    run(|| async {
        let Some((server, proxy, store)) = proxied_store_with_cap(LARGE_EVENT_CAP).await else {
            return;
        };
        // Scaled down 64x with `LARGE_EVENT_CAP` (1 MiB -> 128 KiB page, 960 KiB single-event):
        // each exceeds the page budget and fits inside the single-event budget and WS cap.
        let sizes = [280_000, 640_000, 920_000];
        for (second, bytes) in (0..).zip(sizes) {
            seed_event_of_bytes(&server, &format!("big{bytes}"), second, bytes).await;
        }
        seed_event_of_bytes(&server, "small", 3, 16_000).await;

        let now = Timestamp::now();
        let connections = proxy.connections();
        for bytes in sizes {
            let page = store
                .archivable_events(now, None, limit(1000))
                .await
                .unwrap();
            let got: Vec<&str> = page.events.iter().map(|e| e.id.as_str()).collect();
            assert_eq!(got, [format!("big{bytes}")]);
            assert!(page.has_more, "{bytes}");
            assert_eq!(body_len(&page.events[0]), bytes);
            assert_eq!(delete_now(&store, &ids(&page.events)).await, 1);
        }
        let last = all_archivable(&store, now).await;
        assert_eq!(ids(&last.events), [EventId::new("small").unwrap()]);
        assert_eq!(proxy.connections(), connections);
    });
}

/// Each of the selection's statements has a deadline of its own, longer than a store call's: a
/// run of large events makes the candidates' scan and the sizing slow, and together they
/// passed the call's 2 seconds, which stopped the archive for good (GitHub #530). The sizing is
/// held here for longer than the store's whole deadline. The run is archived one event a batch.
#[test]
fn a_run_of_large_events_is_archived_past_the_stores_deadline() {
    const DEADLINE: Duration = Duration::from_secs(2);
    run(|| async {
        let Some((server, _proxy, _store)) = proxied_store_with_cap(LARGE_EVENT_CAP).await else {
            return;
        };
        for n in 0..16 {
            seed_event_of_bytes(&server, &format!("big{n:02}"), n, 900_000).await;
        }
        let (proxy, sizing) =
            FaultProxy::start_gated(server.addr(), Request::surreal_query("bytes::len"))
                .await
                .unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        options.transaction_timeout = DEADLINE;
        options.max_reply = LARGE_EVENT_CAP;
        let store = SurrealStore::open(options).await.unwrap();

        let now = Timestamp::now();
        let slow = async {
            tokio::time::sleep(DEADLINE + Duration::from_millis(500)).await;
            sizing.release(1 << 20);
        };
        let (first, ()) = tokio::join!(store.archivable_events(now, None, limit(1000)), slow);
        let mut page = first.expect("a slow statement isn't the call's deadline");
        for n in 0..16 {
            assert_eq!(
                ids(&page.events),
                [EventId::new(format!("big{n:02}")).unwrap()]
            );
            assert_eq!(page.has_more, n < 15);
            assert_eq!(delete_now(&store, &ids(&page.events)).await, 1);
            page = store
                .archivable_events(now, None, limit(1000))
                .await
                .unwrap();
        }
        assert_eq!(page.events, []);
        assert_eq!(sizing.arrived(), 16, "one event sized for each batch");
    });
}

/// Each transaction of the delete has a deadline of its own, longer than a store call's: both
/// its check and its delete read the events whole, and a stall took the delete of a 58 MB one
/// past the call's 2 seconds. Each is held here for longer than the store's whole deadline.
#[test]
fn a_slow_delete_finishes_past_the_stores_deadline() {
    const DEADLINE: Duration = Duration::from_secs(2);
    run(|| async {
        let Some((server, _proxy, _store)) = proxied_store().await else {
            return;
        };
        // The check of every id, then the delete itself.
        for (second, needle) in (0..).zip(["FROM $ids", "CREATE event_archive:run"]) {
            let id = format!("old{second}");
            seed_event_of_bytes(&server, &id, second, 1_000).await;
            let (proxy, held) =
                FaultProxy::start_gated(server.addr(), Request::surreal_query(needle))
                    .await
                    .unwrap();
            let mut options = as_user(&server, server.musterd().unwrap());
            options.endpoint = format!("ws://{}", proxy.address());
            options.transaction_timeout = DEADLINE;
            let store = SurrealStore::open(options).await.unwrap();
            let slow = async {
                tokio::time::sleep(DEADLINE + Duration::from_millis(500)).await;
                held.release(1 << 20);
            };
            let list = [EventId::new(id).unwrap()];
            let (deleted, ()) =
                tokio::join!(store.delete_archived_events(Timestamp::now(), &list), slow);
            assert_eq!(deleted.expect(needle), 1);
            assert!(held.arrived() > 0, "{needle}: held");
        }
    });
}

/// An event no reply can carry is refused by name, after the events before it are taken; the
/// operator reads it over SurrealDB's HTTP API and deletes it by its id.
#[test]
fn an_event_too_large_to_read_is_refused_by_name() {
    // Exceeds both the 960 KiB single-event budget and the 1 MiB WebSocket message cap,
    // so removing the refusal actually trips the SDK's reply limit.
    const HUGE_BYTES: usize = 1_100_000;
    run(|| async {
        let Some((server, proxy, store)) = proxied_store_with_cap(LARGE_EVENT_CAP).await else {
            return;
        };
        seed_event_of_bytes(&server, "first", 0, 16_000).await;
        seed_event_of_bytes(&server, "huge", 1, HUGE_BYTES).await;
        seed_event_of_bytes(&server, "last", 2, 16_000).await;

        let now = Timestamp::now();
        let page = store
            .archivable_events(now, None, limit(1000))
            .await
            .unwrap();
        assert_eq!(ids(&page.events), [EventId::new("first").unwrap()]);
        assert!(page.has_more);
        let _ = store
            .delete_archived_events(now, &ids(&page.events))
            .await
            .unwrap();

        let connections = proxy.connections();
        let huge = EventId::new("huge").unwrap();
        let err = store
            .archivable_events(now, None, limit(1000))
            .await
            .unwrap_err();
        match &err {
            StoreError::EventTooLarge { id, bytes } => {
                assert_eq!(id, &huge);
                assert!(*bytes > u64::try_from(HUGE_BYTES).unwrap(), "{bytes}");
            }
            other => panic!("not too large: {other:?}"),
        }
        assert_eq!(err.exit_code(), ExitCode::Internal);
        assert!(err.to_string().contains("event huge "), "{err}");
        assert_eq!(proxy.connections(), connections);

        let read = server.sql("SELECT * FROM event:huge").await.unwrap();
        assert_eq!(
            read[0][0]["after"]["body"].as_str().unwrap().len(),
            HUGE_BYTES
        );
        assert_eq!(delete_now(&store, slice::from_ref(&huge)).await, 1);
        let left = all_archivable(&store, now).await;
        assert_eq!(ids(&left.events), [EventId::new("last").unwrap()]);
    });
}

/// A limit above the batch's 1000 events is capped there.
#[test]
fn the_archive_takes_at_most_1000_events_in_a_batch() {
    run(|| async {
        let Some((server, _proxy, store)) = proxied_store().await else {
            return;
        };
        server
            .sql(
                "FOR $n IN 0..1001 { CREATE event SET actor = 'admin', machine = 'musterd', \
                 verb = 'expired', at = d'2020-01-01T00:00:00Z' RETURN NONE; };",
            )
            .await
            .unwrap();

        let page = store
            .archivable_events(Timestamp::now(), None, limit(5000))
            .await
            .unwrap();
        assert_eq!(page.events.len(), 1000);
        assert!(page.has_more);
    });
}

/// A delete of more tasks' events than one statement seeks still names each task's later events:
/// it takes them all, and refuses them all if the last task's holds one that stays.
#[test]
fn a_delete_covers_the_events_of_many_tasks() {
    run(|| async {
        let Some((server, _proxy, store)) = proxied_store().await else {
            return;
        };
        let seed = "FOR $task IN 1..=70 { FOR $rev IN 1..=2 { \
                    CREATE type::record('event', 't' + <string>$task + 'r' + <string>$rev) \
                    SET task = type::record('task', ['uwb', $task]), task_rev = $rev, \
                    task_seq = 0, actor = 'mac:a', machine = 'mac', verb = 'edited', \
                    at = time::now() - 400d RETURN NONE; }; };";
        server.sql(seed).await.unwrap();
        let now = Timestamp::now();
        let old = ids(&all_archivable(&store, now).await.events);
        assert_eq!(old.len(), 70);
        let newest = EventId::new("t70r2").unwrap();
        let with_newest = [old.as_slice(), slice::from_ref(&newest)].concat();
        assert_retained(&store, now, &with_newest, &newest).await;
        assert_eq!(delete_now(&store, &old).await, 70);
        assert_eq!(all_archivable(&store, now).await.events, []);
    });
}

/// The delete answers no whole events: a list of ids written by hand, unlike a selected
/// batch, can name more than one reply holds.
#[test]
fn the_archives_delete_answers_no_whole_events() {
    run(|| async {
        let Some((server, proxy, store)) = proxied_store().await else {
            return;
        };
        let mut list = Vec::new();
        for n in 0..16 {
            seed_event_of_bytes(&server, &format!("e{n}"), n, 1_000_000).await;
            list.push(EventId::new(format!("e{n}")).unwrap());
        }

        let now = Timestamp::now();
        let received = proxy.bytes_from_server();
        let deleted = store.delete_archived_events(now, &list).await.unwrap();
        let received = proxy.bytes_from_server() - received;
        assert_eq!(deleted, 16);
        assert!(received < 1 << 20, "received {received} bytes");
        assert_eq!(store.delete_archived_events(now, &list).await.unwrap(), 0);
    });
}

/// The compact feed's copy of an event goes with it: archiving an event deletes its mirror in
/// `background_change`, in the same transaction, and leaves the others' (migration 0011). So
/// does one made before migration 0017, whose id has no time.
#[test]
fn archiving_an_event_deletes_its_compact_feed_copy() {
    run(|| async {
        let Some((server, _proxy, store)) = proxied_store().await else {
            return;
        };
        seed_event_of_bytes(&server, "gone", 0, 1_000_000).await;
        seed_event_of_bytes(&server, "kept", 1, 1_000_000).await;
        server
            .sql(
                "FOR $id IN ['gone', 'kept'] { \
                 CREATE type::record('background_change', ['event', $id]) \
                 SET entry = type::record('event', $id).* RETURN NONE; };",
            )
            .await
            .unwrap();
        let mirrors = || async {
            let rows = server
                .sql(
                    "SELECT VALUE entry.id FROM background_change WHERE entry != NONE \
                     ORDER BY entry.at",
                )
                .await
                .unwrap();
            serde_json::to_string(&rows[0]).unwrap()
        };
        let before = mirrors().await;
        assert_eq!(before.matches("gone").count(), 2, "{before}");
        assert_eq!(before.matches("kept").count(), 2, "{before}");

        let now = Timestamp::now();
        let gone = EventId::new("gone").unwrap();
        let deleted = store
            .delete_archived_events(now, core::slice::from_ref(&gone))
            .await
            .unwrap();
        assert_eq!(deleted, 1);
        let after = mirrors().await;
        assert!(!after.contains("gone"), "{after}");
        assert_eq!(after.matches("kept").count(), 2, "{after}");
    });
}

/// The purge of the compact feed's copies deletes a large one in a transaction of its own, and
/// a transaction that reads their ages ends with the first large one: SurrealDB holds whole each
/// copy a transaction ages or deletes, and 500 at once had no bound in bytes (GitHub #620). Small
/// ones share their transactions. It reads no young one: it seeks the old by the time in their
/// ids (GitHub #983).
#[test]
fn the_purge_of_feed_copies_takes_large_ones_one_at_a_time() {
    run(|| async {
        let Some((server, _proxy, _store)) = proxied_store_with_cap(LARGE_EVENT_CAP).await else {
            return;
        };
        let seed = async |run: &str, large: Range<u32>| {
            for n in 0..37 {
                // A large one is past the budget of 128 KiB.
                let bytes = if large.contains(&n) { 200_000 } else { 10 };
                seed_event_of_bytes(&server, &format!("{run}{n}"), n, bytes).await;
            }
        };
        let purge = async |needle: &str, before: Timestamp| {
            let (proxy, asked) =
                FaultProxy::start_gated(server.addr(), Request::surreal_query(needle))
                    .await
                    .unwrap();
            asked.release(1 << 20);
            let mut options = as_user(&server, server.musterd().unwrap());
            options.endpoint = format!("ws://{}", proxy.address());
            options.transaction_timeout = Duration::from_secs(20);
            options.max_reply = LARGE_EVENT_CAP;
            let store = SurrealStore::open(options).await.unwrap();
            let deleted = store.purge_feed_copies(before).await.unwrap();
            (deleted, asked.arrived())
        };
        seed("a", 0..6).await;
        // None is old, and none is read.
        assert_eq!(purge("cbor::encode", Timestamp::UNIX_EPOCH).await, (0, 0));
        // All are: 6 large read alone, then the 26 small that end the first page of 32 ids, and
        // the 5 of the second.
        assert_eq!(purge("cbor::encode", Timestamp::now()).await, (37, 8));
        // Nothing tells that a copy is large before it is read, so small ones before it don't
        // let the next read take several: 26 small and a large, 5 large alone, then 5 small
        // (GitHub #992).
        seed("d", 26..32).await;
        assert_eq!(purge("cbor::encode", Timestamp::now()).await, (37, 7));
        // 6 large deleted alone, then the small together.
        seed("b", 0..6).await;
        assert_eq!(purge("DELETE $copies", Timestamp::now()).await, (37, 7));
        // No page of ids is larger than 32: SurrealDB reads each of its copies from disk,
        // whole, so a page of 500 large ones passed any deadline (GitHub #987).
        seed("c", 0..6).await;
        let pages = "SELECT VALUE id FROM background_change";
        assert_eq!(purge(pages, Timestamp::now()).await, (37, 2));
    });
}

/// Each transaction of the purge has a deadline of its own, longer than a store call's: its page
/// of ids, its read of their ages and its delete all read copies whole, and 100 of 40 MB took one
/// past the call's 2 seconds, at every pass (GitHub #987). Each is held here for longer than the
/// store's whole deadline.
#[test]
fn a_slow_purge_finishes_past_the_stores_deadline() {
    const DEADLINE: Duration = Duration::from_secs(2);
    run(|| async {
        let Some((server, _proxy, _store)) = proxied_store().await else {
            return;
        };
        let needles = [
            "SELECT VALUE id FROM background_change",
            "cbor::encode",
            "DELETE $copies",
        ];
        for (second, needle) in (0..).zip(needles) {
            seed_event_of_bytes(&server, &format!("old{second}"), second, 1_000).await;
            let (proxy, held) =
                FaultProxy::start_gated(server.addr(), Request::surreal_query(needle))
                    .await
                    .unwrap();
            let mut options = as_user(&server, server.musterd().unwrap());
            options.endpoint = format!("ws://{}", proxy.address());
            options.transaction_timeout = DEADLINE;
            let store = SurrealStore::open(options).await.unwrap();
            let slow = async {
                tokio::time::sleep(DEADLINE + Duration::from_millis(500)).await;
                held.release(1 << 20);
            };
            let (purged, ()) = tokio::join!(store.purge_feed_copies(Timestamp::now()), slow);
            assert_eq!(purged.expect(needle), 1);
            assert!(held.arrived() > 0, "{needle}: held");
        }
    });
}

/// A purge whose read of ages times out still deletes the old copies it had found, here a page
/// of 32, so the next one goes on after them. It forgot them, so each pass did the same work
/// again up to the same place (GitHub #992).
#[test]
fn a_purge_that_times_out_keeps_its_progress() {
    // Each of the purge's transactions has 8 seconds (`PURGE_TIMEOUT`).
    const PAST_THE_DEADLINE: Duration = Duration::from_millis(8_500);
    run(|| async {
        let Some((server, _proxy, _store)) = proxied_store().await else {
            return;
        };
        for n in 0..33 {
            seed_event_of_bytes(&server, &format!("old{n}"), n, 10).await;
        }
        let (proxy, ages) =
            FaultProxy::start_gated(server.addr(), Request::surreal_query("cbor::encode"))
                .await
                .unwrap();
        // The first page's ages are read, and the second's held until its deadline has passed.
        ages.release(1);
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        let store = SurrealStore::open(options).await.unwrap();
        let slow = async {
            while ages.arrived() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(PAST_THE_DEADLINE).await;
            ages.release(1 << 20);
        };
        let (purged, ()) = tokio::join!(store.purge_feed_copies(Timestamp::now()), slow);
        let error = purged.expect_err("the second read of ages timed out");
        let StoreError::Unavailable(source) = &error else {
            panic!("{error:?}");
        };
        assert!(source.is::<TransactionTimedOut>(), "{error:?}");
        let left = "RETURN count((SELECT VALUE id FROM background_change WHERE entry != NONE))";
        assert_eq!(server.sql(left).await.unwrap()[0], json!(1));
        assert_eq!(store.purge_feed_copies(Timestamp::now()).await.unwrap(), 1);
    });
}

/// A copy the archive deletes, with its event, between the purge's page of ids and the read of
/// its age is passed over, and the rest are purged.
#[test]
fn the_purge_passes_over_a_copy_that_is_gone() {
    run(|| async {
        let Some((server, _proxy, _store)) = proxied_store().await else {
            return;
        };
        for n in 0..3 {
            seed_event_of_bytes(&server, &format!("old{n}"), n, 10).await;
        }
        let (proxy, ages) =
            FaultProxy::start_gated(server.addr(), Request::surreal_query("cbor::encode"))
                .await
                .unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        options.transaction_timeout = Duration::from_secs(20);
        let store = SurrealStore::open(options).await.unwrap();
        let archive = async {
            while ages.arrived() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            for gone in 0..2 {
                let sql = format!(
                    "DELETE background_change:['event', d'2020-01-01T00:00:0{gone}Z', 'old{gone}'] \
                     RETURN NONE"
                );
                server.sql(&sql).await.unwrap();
            }
            ages.release(1 << 20);
        };
        let (purged, ()) = tokio::join!(store.purge_feed_copies(Timestamp::now()), archive);
        assert_eq!(purged.unwrap(), 1);
    });
}

/// A copy the archive deletes before the read of the ages has begun has no age and no size. It
/// is passed over, and the budget still ends the read after each large copy that follows.
#[test]
fn the_purges_budget_holds_past_a_copy_that_is_gone() {
    const OPENS: u64 = 1;
    run(|| async {
        let Some((server, _proxy, _store)) = proxied_store_with_cap(LARGE_EVENT_CAP).await else {
            return;
        };
        for n in 0..4 {
            // A large one is past the budget of 128 KiB.
            let bytes = if n == 0 { 10 } else { 200_000 };
            seed_event_of_bytes(&server, &format!("old{n}"), n, bytes).await;
        }
        let (proxy, begun) = FaultProxy::start_gated(server.addr(), Request::surreal_rpc("begin"))
            .await
            .unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        options.max_reply = LARGE_EVENT_CAP;
        // Opening the store begins `OPENS` transactions. Then the page of ids is read, and the
        // first read of ages held before its snapshot.
        begun.release(2);
        let store = SurrealStore::open(options).await.unwrap();
        assert_eq!(begun.arrived(), OPENS);
        let archive = async {
            while begun.arrived() < OPENS + 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let gone = "DELETE background_change:['event', d'2020-01-01T00:00:00Z', 'old0']";
            server.sql(gone).await.unwrap();
            begun.release(1 << 20);
        };
        let (purged, ()) = tokio::join!(store.purge_feed_copies(Timestamp::now()), archive);
        assert_eq!(purged.unwrap(), 3);
        // The page, the gone copy's age with the first large one's, the other two alone, and
        // three deletes.
        assert_eq!(begun.arrived(), OPENS + 7);
    });
}

/// Use a 12 MiB cap on the observed WebSocket traffic, well below the SDK's 64 MiB cap.
/// Ten events with two 900 kB snapshots each would exceed it in one reply.
#[test]
fn the_archive_reads_only_the_oldest_events_that_fit_the_reply() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        let store = SurrealStore::open(options).await.unwrap();

        let mut seed = "LET $snapshot = { body: string::repeat('x', 900000) };".to_owned();
        for n in 0..10 {
            write!(
                seed,
                "CREATE event:e{n} SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                 at = d'2020-01-01T00:00:00Z', before = $snapshot, after = $snapshot RETURN NONE;"
            )
            .unwrap();
        }
        server.sql(&seed).await.unwrap();

        let now = Timestamp::now();
        let connections = proxy.connections();
        let received = proxy.bytes_from_server();
        let page = store
            .archivable_events(now, None, limit(1000))
            .await
            .unwrap();
        let received = proxy.bytes_from_server() - received;
        assert!(received < 12 << 20, "received {received} bytes");
        assert!(page.has_more);
        let count = page.events.len();
        assert_eq!(count, 4, "four events fit the 8 MiB page budget");
        for (n, event) in page.events.iter().enumerate() {
            assert_eq!(event.id.as_str(), format!("e{n}"));
            for snapshot in [&event.before, &event.after] {
                assert_eq!(
                    snapshot.as_ref().unwrap()["body"].as_str().unwrap().len(),
                    900_000
                );
            }
        }

        assert_eq!(
            store
                .delete_archived_events(now, &ids(&page.events))
                .await
                .unwrap(),
            u64::try_from(count).unwrap()
        );
        let next = store.archivable_events(now, None, limit(1)).await.unwrap();
        assert_eq!(next.events[0].id.as_str(), format!("e{count}"));
        assert_eq!(next.has_more, count + 1 < 10);
        assert_eq!(proxy.connections(), connections);
    });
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
/// The guard is told of every event of each task that `ids` are about, which is more than the
/// archive names, so what it refuses here it refuses by its own rule.
fn archive_steps(cutoff: &str, ids: &str) -> String {
    archive_steps_naming(cutoff, ids, "SELECT VALUE id FROM event WHERE task = $task")
}

/// [`archive_steps`] with `later`, of `$task`, as the events the guard is told of.
fn archive_steps_naming(cutoff: &str, ids: &str, later: &str) -> String {
    format!(
        "CREATE event_archive:run SET cutoff = {cutoff} RETURN NONE; \
         FOR $task IN array::distinct((SELECT VALUE task FROM [{ids}] WHERE task != NONE)) {{ \
         CREATE type::record('event_archive', record::id($task)) SET cutoff = {cutoff}, \
         later = ({later}) RETURN NONE; }}; \
         DELETE [{ids}] RETURN VALUE record::id($before.id); DELETE event_archive RETURN NONE;"
    )
}

/// A cut-off the guard takes: past the retention, by well under its minute.
const RECENT: &str = "time::now() - 365d - 1s";

/// `edge` is exactly at the instant returned, just past the retention, `young` inside it by
/// any clock, `old` and `old2` well past it. Task uwb-1 has an old event at rev 10 and its
/// newest, just as old, at rev 11.
async fn guard_fixture(server: &ScratchServer, musterd: &Login) -> String {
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
    let edge = format!(
        "d'{}'",
        event_archive_cutoff(now)
            .checked_sub(SignedDuration::from_secs(1))
            .unwrap()
    );
    let task = ", task = task:['uwb', 1], task_seq = 0, task_rev =";
    let mut setup = String::new();
    for (id, at, place) in [
        ("old", "time::now() - 400d", String::new()),
        ("old2", "time::now() - 400d", String::new()),
        ("edge", edge.as_str(), String::new()),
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
    edge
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

        let edge = guard_fixture(&server, &musterd).await;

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
        refused(sql(archive_steps(&format!("{edge} - 1ms"), "event:edge")).await);
        refused(sql(archive_steps(&edge, "event:edge")).await);
        // A cut-off from a clock ahead of the database's isn't past its retention: refused.
        refused(sql(archive_steps("time::now() - 364d", "event:old")).await);
        // Nor is one a minute or more past it: the clocks are a minute apart, or the marker
        // is stale.
        for stale in ["time::now() - 365d - 1m", "time::now() - 366d"] {
            refused(sql(archive_steps(stale, "event:old")).await);
        }
        // A young event refuses the whole delete, with the old event beside it.
        refused(sql(archive_steps(RECENT, "event:old, event:young")).await);
        // A task's newest event is refused, and so is the delete that holds it.
        refused(sql(archive_steps(RECENT, "event:rev10, event:rev11")).await);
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
        sql(archive_delete(&format!("{edge} + 1ms"), "event:edge"))
            .await
            .unwrap();
        // 50 s past the retention is inside the guard's minute.
        sql(archive_delete(
            "time::now() - 365d - 50s",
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
        let err = sql(archive_delete(RECENT, "event:old2")).await.unwrap_err();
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

        let now = Timestamp::now();
        let tasks = seed_archive_fixture(&store, now).await;
        server
            .sql_as(
                &musterd,
                "CREATE event:orphan SET actor = 'admin', machine = 'musterd', \
                 verb = 'expired', at = time::now() - 700d;",
            )
            .await
            .unwrap();

        store.check_refusals(now, &tasks).await;
        let all = all_archivable(&store, now).await;
        assert!(all.events.iter().any(|e| e.id.as_str() == "orphan"));
        assert_eq!(store.drain(now).await, 7);
        assert_newest_kept(&store, &tasks).await;
        let marker = server.sql("SELECT * FROM event_archive").await.unwrap();
        assert_eq!(marker[0], json!([]));
    });
}

/// Whether the archive keeps a task's newest event of `verb`'s kind, whatever came after it.
fn records(verb: EventVerb) -> bool {
    verb.records_status() || verb.records_run() || verb.records_decisions() || verb.records_place()
}

/// The newest event of each verb that records something whole is kept though a later event is
/// about its task; any other verb's is archived. The guard and the store's selection agree, verb
/// by verb.
#[test]
fn the_archive_keeps_each_tasks_newest_event_of_each_kind() {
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

        // One task per verb: an old event of that verb, `e0` on, then an old edit.
        let old_event = |id: &str, verb: &str, task: usize, rev: u32| {
            format!(
                "CREATE event:{id} SET actor = 'admin', machine = 'musterd', verb = '{verb}', \
                 at = time::now() - 400d, task = task:['uwb', {task}], task_seq = 0, \
                 task_rev = {rev};"
            )
        };
        let mut setup = String::new();
        for (n, verb) in EventVerb::ALL.into_iter().enumerate() {
            setup.push_str(&old_event(&format!("e{n}"), verb.as_str(), n + 1, 1));
            setup.push_str(&old_event(&format!("later{n}"), "edited", n + 1, 2));
        }
        server.sql_as(&musterd, &setup).await.unwrap();
        let kept = EventVerb::ALL.into_iter().filter(|verb| records(*verb));
        assert_eq!(kept.count(), 20);

        let now = Timestamp::now();
        let selected = all_archivable(&store, now).await.events;
        let selected: BTreeSet<&str> = selected.iter().map(|e| e.id.as_str()).collect();
        let names: Vec<String> = (0..EventVerb::ALL.len()).map(|n| format!("e{n}")).collect();
        let free = EventVerb::ALL.into_iter().zip(&names);
        let free = free.filter(|(verb, _)| !records(*verb));
        assert_eq!(selected, free.map(|(_, name)| name.as_str()).collect());
        for (verb, name) in EventVerb::ALL.into_iter().zip(&names) {
            let record = format!("event:{name}");
            if records(verb) {
                let id = EventId::new(name.as_str()).unwrap();
                assert_retained(&store, now, slice::from_ref(&id), &id).await;
                let delete = archive_steps(RECENT, &record);
                refused(server.sql_as(&musterd, &delete).await);
            } else {
                let delete = archive_delete(RECENT, &record);
                server.sql_as(&musterd, &delete).await.unwrap();
            }
        }

        // Once a later event records the same, the older record is archived.
        let status = old_event("reclosed", "closed", 1, 3);
        server.sql_as(&musterd, &status).await.unwrap();
        let ids = ["e0", "later0"].map(|id| EventId::new(id).unwrap());
        assert_eq!(delete_now(&store, &ids).await, 2);
    });
}

/// The guard keeps a task's newest `placed` event, as the store does, and lets an older one go: in
/// a database made at this schema, and in one that migrates to it with its events there. Before
/// the migration the guard let the newest go as well.
#[test]
fn the_guard_keeps_a_tasks_newest_placed_event_also_in_a_migrated_database() {
    run(|| async {
        for from in [None, Some(20)] {
            let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
                return;
            };
            let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
                .await
                .unwrap();
            let musterd = server.musterd().unwrap().clone();
            let sql = async |q: String| server.sql_as(&musterd, &q).await;
            let upto = from.unwrap_or(MIGRATIONS.len());
            let quick = migrate::MigrateOptions::default();
            let _ = migrate::migrate_with(&admin, &MIGRATIONS[..upto], quick)
                .await
                .unwrap();

            // Of each task: two moves and an edit, all old.
            let mut setup = String::new();
            for task in 1..=3 {
                for (rev, verb) in [(1, "placed"), (2, "placed"), (3, "edited")] {
                    write!(
                        setup,
                        "CREATE event:t{task}r{rev} SET actor = 'mac:a', machine = 'mac', \
                         verb = '{verb}', at = time::now() - 400d, task = task:['uwb', {task}], \
                         task_seq = 0, task_rev = {rev};"
                    )
                    .unwrap();
                }
            }
            sql(setup).await.unwrap();
            if from.is_some() {
                // The marker alone, as the archive wrote it then.
                sql(format!(
                    "BEGIN; CREATE event_archive:run SET cutoff = {RECENT}; DELETE event:t3r2; \
                     DELETE event_archive:run; COMMIT;"
                ))
                .await
                .unwrap();
                let report = migrate::migrate(&admin).await.unwrap();
                assert_eq!(
                    report.applied,
                    [21, 22, 23].map(muster_store::SchemaVersion)
                );
            }

            refused(sql(archive_steps(RECENT, "event:t1r2")).await);
            refused(sql(archive_steps(RECENT, "event:t1r1, event:t1r2")).await);
            sql(archive_delete(RECENT, "event:t1r1")).await.unwrap();
            let store = SurrealStore::open(as_user(&server, &musterd))
                .await
                .unwrap();
            let now = Timestamp::now();
            let newest = EventId::new("t2r2").unwrap();
            assert_retained(&store, now, slice::from_ref(&newest), &newest).await;
            assert_eq!(
                delete_now(&store, &[EventId::new("t2r1").unwrap()]).await,
                1
            );
            let left = server
                .sql(
                    "SELECT VALUE record::id(id) FROM event WHERE task != task:['uwb', 3] \
                     ORDER BY id; SELECT * FROM event_archive",
                )
                .await
                .unwrap();
            assert_eq!(left[0], json!(["t1r2", "t1r3", "t2r2", "t2r3"]));
            assert_eq!(left[1], json!([]));
        }
    });
}

/// The guard believes nothing it is told of a task's later events: an event counts only if it is
/// there, is about the task, comes later in its history and is of the kind that must stay.
#[test]
fn the_guard_checks_the_events_it_is_told_of() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let musterd = server.musterd().unwrap().clone();
        let mut setup = String::new();
        // Two moves of uwb-1 in one commit, after one and before an edit; and a move of uwb-2.
        for (id, task, rev, seq, verb) in [
            ("first", 1, 1, 0, "placed"),
            ("second", 1, 2, 0, "placed"),
            ("third", 1, 2, 1, "placed"),
            ("edit", 1, 3, 0, "edited"),
            ("other", 2, 9, 0, "placed"),
        ] {
            write!(
                setup,
                "CREATE event:{id} SET actor = 'mac:a', machine = 'mac', verb = '{verb}', \
                 at = time::now() - 400d, task = task:['uwb', {task}], task_seq = {seq}, \
                 task_rev = {rev};"
            )
            .unwrap();
        }
        server.sql_as(&musterd, &setup).await.unwrap();
        let delete = async |later: &str| {
            let steps = archive_steps_naming(RECENT, "event:second", later);
            server.sql_as(&musterd, &steps).await
        };
        for told in [
            "NONE",
            "[]",
            // Not there, of another task, earlier, itself, and of another kind.
            "[event:gone, event:edit]",
            "[event:other, event:edit]",
            "[event:first, event:edit]",
            "[event:second, event:edit]",
            "[event:edit]",
        ] {
            refused(delete(told).await);
        }
        // Later in the same commit.
        delete("[event:third]").await.unwrap();
        let left = "SELECT VALUE record::id(id) FROM event ORDER BY id";
        let left = server.sql(left).await.unwrap();
        assert_eq!(left[0], json!(["edit", "first", "other", "third"]));
    });
}

/// The store's delete refuses, as errors that ask for a person (exit 9), a clock of
/// `musterd`'s that is ahead of SurrealDB's or a minute or more behind it.
#[test]
fn the_stores_delete_refuses_clocks_that_disagree() {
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
        let old = [EventId::new("old").unwrap()];
        let skewed = |secs: i64| {
            Timestamp::now()
                .checked_add(SignedDuration::from_secs(secs))
                .unwrap()
        };

        for secs in [3600, 5, -61, -3600] {
            let err = store
                .delete_archived_events(skewed(secs), &old)
                .await
                .unwrap_err();
            assert!(matches!(err, StoreError::ArchiveClock), "{secs}: {err:?}");
            assert_eq!(err.exit_code(), ExitCode::Internal);
        }
        // 50 s behind is inside the allowance, and nothing above deleted the event.
        assert_eq!(
            store
                .delete_archived_events(skewed(-50), &old)
                .await
                .unwrap(),
            1
        );
    });
}

/// The store's own delete fails on a marker some other write left committed, deleting
/// nothing and leaving the marker for someone to look at (exit 9): it creates the marker, so
/// it never reuses one.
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
        assert!(matches!(err, StoreError::ArchiveMarkerLeft), "{err:?}");
        assert_eq!(err.exit_code(), ExitCode::Internal);
        let left = server
            .sql(
                "SELECT VALUE record::id(id) FROM event:old; \
                 SELECT VALUE record::id(id) FROM event_archive",
            )
            .await
            .unwrap();
        assert_eq!(left[0], json!(["old"]));
        assert_eq!(left[1], json!(["run"]));

        // Nor does it reuse a record that names a task's later events.
        let other = "DELETE event_archive:run; \
                     CREATE event_archive:['uwb', 1] SET cutoff = time::now(), later = [];";
        server.sql_as(&musterd, other).await.unwrap();
        let old = EventId::new("old").unwrap();
        let err = store
            .delete_archived_events(Timestamp::now(), &[old])
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::ArchiveMarkerLeft), "{err:?}");
    });
}

/// A marker some other write left committed opens plain deletes only while its cut-off is
/// within the minute the guard allows past the retention.
#[test]
fn a_stale_committed_marker_opens_no_delete() {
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
        let sql = async |q: &str| server.sql_as(&musterd, q).await;

        for stale in [
            "time::now() - 365d - 1m",
            "time::now() - 365d - 2m",
            "time::now() - 399d",
        ] {
            sql(&format!("UPSERT event_archive:run SET cutoff = {stale}"))
                .await
                .unwrap();
            refused(sql("DELETE event:old").await);
        }
        let left = server
            .sql("SELECT VALUE record::id(id) FROM event:old")
            .await
            .unwrap();
        assert_eq!(left[0], json!(["old"]));

        // Inside the minute the same delete goes through: what the allowance costs.
        sql("UPSERT event_archive:run SET cutoff = time::now() - 365d - 50s")
            .await
            .unwrap();
        sql("DELETE event:old").await.unwrap();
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

/// How many tasks the measured database has: N4's.
const N4_TASKS: u32 = 500_000;

/// The events of N4's tasks, made by the server, 10,000 tasks at a time. Nine tasks in ten are
/// 400 to 1,100 days old and the rest under a year. Each was created, claimed, closed and placed,
/// and if the database is `drained` the first two of the old ones' are gone, as the archive
/// leaves them. Their ids are no more in the order of the tasks than random ones.
async fn seed_n4(server: &ScratchServer, drained: bool) {
    for (rev, verb) in (1..).zip(["created", "claimed", "closed", "placed"]) {
        for first in (0..N4_TASKS).step_by(10_000) {
            let old = first < N4_TASKS / 10 * 9;
            if old && drained && rev < 3 {
                continue;
            }
            let (least, span) = if old { (400, 700) } else { (1, 300) };
            let sql = format!(
                "OPTION IMPORT; INSERT INTO event array::map(<array>{first}..{}, |$t| {{ \
                 id: type::record('event', crypto::md5(<string>$t + 'x{rev}')), \
                 task: type::record('task', ['lt' + <string>($t % 50), $t + 1]), \
                 task_rev: {rev}u32, task_seq: 0u16, actor: 'mac:a', machine: 'mac', \
                 verb: '{verb}', after: {{ status: 'closed', report: string::repeat('x', 200) }}, \
                 at: time::now() - {least}d - type::duration(<string>(($t * 7919) % {span}) + 'd') \
                 + {rev}s }}) RETURN NONE",
                first + 10_000
            );
            server.sql(&sql).await.unwrap();
        }
    }
}

/// The archive on a database of N4's size, as its job calls it: one that was never archived, for
/// its first batches, and one that holds only what an archive leaves, to its end. A measurement,
/// not a check: run it by hand on Linux, in an optimised build, once.
#[test]
#[ignore = "a measurement at N4's scale, run by hand"]
fn measure_the_archive_at_n4s_scale() {
    run(|| async {
        for drained in [false, true] {
            let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
                return;
            };
            let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
                .await
                .unwrap();
            let _ = migrate::migrate(&admin).await.unwrap();
            seed_n4(&server, drained).await;
            let count = "SELECT VALUE count() FROM event GROUP ALL";
            let events = server.sql(count).await.unwrap()[0].clone();
            eprintln!("drained: {drained}, {events} events");
            let mut options = as_user(&server, server.musterd().unwrap());
            options.transaction_timeout = Duration::from_secs(2);
            let store = SurrealStore::open(options).await.unwrap();
            let (mut from, mut selects) = (None, Vec::new());
            // About as many ids as one request of the job's over the admin socket holds, and a
            // whole batch, as `--direct` deletes it.
            let sizes = [110, 1000];
            let mut deletes = [Vec::new(), Vec::new()];
            let mut taken = 0;
            let begun = Instant::now();
            loop {
                let asked = Instant::now();
                let page = store.archivable_events(Timestamp::now(), from.as_ref(), limit(1000));
                let page = page.await.unwrap();
                selects.push(asked.elapsed());
                let size = selects.len() % 2;
                for ids in ids(&page.events).chunks(sizes[size]) {
                    let asked = Instant::now();
                    taken += delete_now(&store, ids).await;
                    deletes[size].push(asked.elapsed());
                }
                from = page.next;
                if !page.has_more || selects.len() == 30 {
                    break;
                }
            }
            let [few, whole] = deletes;
            for (what, mut took) in [
                ("select", selects),
                ("delete 110", few),
                ("delete 1000", whole),
            ] {
                took.sort();
                let middle = took.get(took.len() / 2);
                let longest = took.last();
                let calls = took.len();
                eprintln!("{what}: {calls} calls, median {middle:?}, longest {longest:?}");
            }
            eprintln!("{taken} events archived in {:?}", begun.elapsed());
        }
    });
}
