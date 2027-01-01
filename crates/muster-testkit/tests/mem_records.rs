//! `MemStore` against the contract K8 settled: `show` as one read, notes in commit order, and
//! records that break a rule (`MemStore::plant_record`), answered as the `Store` trait's
//! "Records that break a rule" says. The same behaviours are tested against SurrealDB in
//! `muster-store/tests/read.rs` and `write.rs`.

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    EditGuard, EventVerb, ExitCode, IdempotencyKey, InvariantViolation, Link, LinkKind, NoteKind,
    Priority, ProjectKey, Status, Task, TaskId, TaskKind, Title,
};
use muster_store::{
    Missing, NewTask, ReadyQuery, RequestHash, ShowRequest, Store, StoreError, StoredResponse,
    TaskFilter, TaskPatch, WriteContext, Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use serde_json::{Value, json};

fn t0() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

fn id(s: &str) -> TaskId {
    s.parse().unwrap()
}

fn key(s: &str) -> ProjectKey {
    s.parse().unwrap()
}

fn rsp<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".into(),
        body: Vec::new(),
    }
}

fn fresh<T>(w: Written<T>) -> T {
    match w {
        Written::Fresh(v) => v,
        Written::Replayed(r) => panic!("replayed, not fresh: {r:?}"),
    }
}

fn all() -> ReadyQuery {
    ReadyQuery {
        project: None,
        labels: BTreeSet::new(),
        limit: NonZeroU32::new(100).unwrap(),
    }
}

/// A store with project `pj`, and requests at an instant the test picks.
struct Fx {
    store: MemStore,
    n: AtomicU64,
}

impl Fx {
    async fn new() -> Self {
        let fx = Self {
            store: MemStore::new(MemClock::new(t0())),
            n: AtomicU64::new(0),
        };
        let name = "Project".parse().unwrap();
        let _ = fresh(
            fx.store
                .create_project(&fx.at(t0()), key("pj"), name, &rsp)
                .await
                .unwrap(),
        );
        fx
    }

    /// A request by `mac:w1` at `now`, under a key of its own.
    fn at(&self, now: Timestamp) -> WriteContext {
        let n = self.n.fetch_add(1, Ordering::Relaxed);
        WriteContext {
            agent: "mac:w1".parse().unwrap(),
            idempotency: IdempotencyKey::new(format!("k-{n}")).unwrap(),
            request_hash: RequestHash([1; 32]),
            now,
        }
    }

    async fn create(&self, title: &str, priority: Priority) -> Task {
        let new = NewTask {
            project: key("pj"),
            title: Title::new(title).unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        fresh(
            self.store
                .create_task(&self.at(t0()), new, &rsp)
                .await
                .unwrap(),
        )
    }

    async fn note(&self, task: &str, body: &str, now: Timestamp) {
        let _ = fresh(
            self.store
                .add_note(
                    &self.at(now),
                    &id(task),
                    NoteKind::Progress,
                    body.to_owned(),
                    None,
                    &rsp,
                )
                .await
                .unwrap(),
        );
    }

    async fn link(&self, kind: LinkKind, from: &str, to: &str) {
        let link = Link::new(kind, id(from), id(to)).unwrap();
        let _ = fresh(self.store.link(&self.at(t0()), link, &rsp).await.unwrap());
    }

    /// Plants `t`'s record with `change` made to its JSON.
    fn plant(&self, t: &Task, change: impl FnOnce(&mut Value)) {
        let mut record = serde_json::to_value(t).unwrap();
        change(&mut record);
        self.store.plant_record(record).unwrap();
    }
}

fn ids(tasks: &[Task]) -> Vec<String> {
    tasks.iter().map(|t| t.id.to_string()).collect()
}

// ---------------------------------------------------------------------------------------------
// show
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn show_answers_the_task_its_links_notes_and_events_as_the_four_reads_do() {
    let fx = Fx::new().await;
    for n in 1..=4 {
        let _ = fx.create(&format!("task {n}"), Priority::DEFAULT).await;
    }
    fx.link(LinkKind::Blocks, "pj-2", "pj-1").await;
    fx.link(LinkKind::RelatesTo, "pj-1", "pj-3").await;
    // Two hops out: not in `show`'s links.
    fx.link(LinkKind::Blocks, "pj-4", "pj-2").await;
    fx.note("pj-1", "found it", t0()).await;
    let one = id("pj-1");
    let detail = fx.store.show(&one, &ShowRequest::WHOLE).await.unwrap();
    assert_eq!(detail.task, fx.store.task(&one).await.unwrap());
    assert_eq!(
        detail.links,
        fx.store.links(&one, NonZeroU32::MIN).await.unwrap()
    );
    assert_eq!(detail.links.len(), 2);
    assert_eq!(detail.notes, fx.store.notes(&one).await.unwrap());
    assert_eq!(detail.notes.len(), 1);
    assert_eq!(detail.events, fx.store.events(&one).await.unwrap());
    let verbs: Vec<EventVerb> = detail.events.iter().map(|e| e.verb).collect();
    assert_eq!(
        verbs,
        [
            EventVerb::Created,
            EventVerb::Linked,
            EventVerb::Linked,
            EventVerb::NoteAdded
        ]
    );
    // The events end at the task's own rev: one snapshot.
    let last = detail
        .events
        .last()
        .unwrap()
        .task
        .as_ref()
        .unwrap()
        .position;
    assert_eq!(last.task_rev, detail.task.rev);

    let e = fx
        .store
        .show(&id("pj-9"), &ShowRequest::WHOLE)
        .await
        .unwrap_err();
    assert!(
        matches!(&e, StoreError::NotFound(Missing::Task(t)) if t.to_string() == "pj-9"),
        "{e:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Notes in commit order
// ---------------------------------------------------------------------------------------------

/// Notes come back in the order their commits ran, under a stopped clock and one that steps
/// back, each with its `note_added` event's place; the times alone would put `c` first.
#[tokio::test]
async fn notes_come_back_in_commit_order_whatever_the_clock_did() {
    let fx = Fx::new().await;
    let _ = fx.create("noted", Priority::DEFAULT).await;
    fx.note("pj-1", "a", t0()).await;
    fx.note("pj-1", "b", t0()).await;
    fx.note("pj-1", "c", t0() - SignedDuration::from_mins(1))
        .await;
    fx.note("pj-1", "d", t0()).await;
    let notes = fx.store.notes(&id("pj-1")).await.unwrap();
    let bodies: Vec<&str> = notes.iter().map(|n| n.body.as_str()).collect();
    assert_eq!(bodies, ["a", "b", "c", "d"]);
    let times: Vec<Timestamp> = notes.iter().map(|n| n.created_at).collect();
    assert!(!times.is_sorted(), "the clock stepped back: {times:?}");
    assert_eq!(
        fx.store
            .show(&id("pj-1"), &ShowRequest::WHOLE)
            .await
            .unwrap()
            .notes,
        notes
    );
    // Each `note_added` event has its own place, so each note does.
    let places: Vec<_> = fx
        .store
        .events(&id("pj-1"))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.verb == EventVerb::NoteAdded)
        .map(|e| e.task.unwrap().position)
        .collect();
    assert_eq!(places.len(), 4);
    assert!(places.is_sorted() && places.windows(2).all(|w| w[0] != w[1]));
}

// ---------------------------------------------------------------------------------------------
// Records that break a rule
// ---------------------------------------------------------------------------------------------

/// A record that breaks an invariant: exit 9 from `task`, `show`, `tasks` and a write that
/// reads it; `ready` skips it and lists the rest, and it still blocks by its stored status.
#[tokio::test]
async fn a_record_that_breaks_an_invariant_is_exit_9_from_a_read_and_a_write() {
    let fx = Fx::new().await;
    let bad = fx.create("urgent and bad", Priority::URGENT).await;
    let _ = fx.create("blocked by it", Priority::DEFAULT).await;
    let _ = fx.create("healthy", Priority::LOWEST).await;
    fx.link(LinkKind::Blocks, "pj-1", "pj-2").await;
    assert_eq!(
        ids(&fx.store.ready(&all(), t0()).await.unwrap()),
        ["pj-1", "pj-3"]
    );
    // `in_progress` with no claim.
    fx.plant(&bad, |r| r["status"] = json!("in_progress"));

    let reads = [
        fx.store.task(&bad.id).await.map(drop).unwrap_err(),
        fx.store
            .show(&bad.id, &ShowRequest::WHOLE)
            .await
            .map(drop)
            .unwrap_err(),
        fx.store
            .tasks(&TaskFilter::default())
            .await
            .map(drop)
            .unwrap_err(),
    ];
    let patch = TaskPatch {
        body: Some("edited".to_owned()),
        ..TaskPatch::default()
    };
    let write = fx
        .store
        .edit_task(&fx.at(t0()), &bad.id, patch, EditGuard::Force, &rsp)
        .await
        .map(drop)
        .unwrap_err();
    for e in reads.iter().chain([&write]) {
        assert!(
            matches!(e, StoreError::Invariant(InvariantViolation::StatusAndClaim)),
            "{e:?}"
        );
        assert_eq!(e.exit_code(), ExitCode::Internal);
    }
    // Never listed, never counted against the limit; its dependant waits on its stored
    // status; the healthy task is listed.
    assert_eq!(ids(&fx.store.ready(&all(), t0()).await.unwrap()), ["pj-3"]);
    let one = ReadyQuery {
        limit: NonZeroU32::MIN,
        ..all()
    };
    assert_eq!(ids(&fx.store.ready(&one, t0()).await.unwrap()), ["pj-3"]);
    // A filter that leaves it out reads fine.
    let closed = TaskFilter {
        statuses: [Status::Closed].into(),
        ..TaskFilter::default()
    };
    assert_eq!(fx.store.tasks(&closed).await.unwrap(), []);
    // Its edges, notes and events are read without reading the record.
    assert_eq!(
        fx.store
            .links(&bad.id, NonZeroU32::MIN)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(fx.store.events(&bad.id).await.unwrap().len(), 2);
}

/// A row that doesn't decode (a title of only spaces): `Unavailable` from `task`, `show`,
/// `tasks` and a write, and skipped by `ready`.
#[tokio::test]
async fn a_row_that_doesnt_decode_is_skipped_by_ready_and_refused_by_task() {
    let fx = Fx::new().await;
    let bad = fx.create("will not decode", Priority::URGENT).await;
    let _ = fx.create("healthy", Priority::DEFAULT).await;
    fx.plant(&bad, |r| r["title"] = json!("   "));
    assert_eq!(ids(&fx.store.ready(&all(), t0()).await.unwrap()), ["pj-2"]);
    let patch = TaskPatch {
        body: Some("edited".to_owned()),
        ..TaskPatch::default()
    };
    for e in [
        fx.store.task(&bad.id).await.map(drop).unwrap_err(),
        fx.store
            .show(&bad.id, &ShowRequest::WHOLE)
            .await
            .map(drop)
            .unwrap_err(),
        fx.store
            .tasks(&TaskFilter::default())
            .await
            .map(drop)
            .unwrap_err(),
        fx.store
            .edit_task(&fx.at(t0()), &bad.id, patch, EditGuard::Force, &rsp)
            .await
            .map(drop)
            .unwrap_err(),
    ] {
        assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
        assert_eq!(e.exit_code(), ExitCode::Unreachable);
    }
}

/// A planted record `muster-core` accepts is just the task, as stored.
#[tokio::test]
async fn a_planted_record_that_is_sound_replaces_the_task() {
    let fx = Fx::new().await;
    let t = fx.create("before", Priority::DEFAULT).await;
    fx.plant(&t, |r| r["title"] = json!("after"));
    assert_eq!(fx.store.task(&t.id).await.unwrap().title.as_str(), "after");
    assert!(matches!(
        fx.store.plant_record(json!({"id": "pj-9"})),
        Err(StoreError::NotFound(Missing::Task(_)))
    ));
}

/// `plant_record` plants only what the SurrealDB schema would store: a record with no status,
/// a status that isn't one, or a `rev` that isn't a revision is refused, since the schema
/// refuses or fills those fields, so no test can pass on `MemStore` with a record SurrealDB
/// could never hold.
#[tokio::test]
async fn a_planted_record_the_schema_would_refuse_is_refused() {
    let fx = Fx::new().await;
    let t = fx.create("planted", Priority::DEFAULT).await;
    let sound = serde_json::to_value(&t).unwrap();
    let changes: [(&str, Value); 4] = [
        ("status", json!("bogus")),
        ("status", Value::Null),
        ("rev", json!("one")),
        ("rev", json!(-1)),
    ];
    for (field, value) in changes {
        let mut record = sound.clone();
        record[field] = value.clone();
        let e = fx.store.plant_record(record).unwrap_err();
        assert!(
            matches!(e, StoreError::Unavailable(_)),
            "{field} = {value}: {e:?}"
        );
    }
    // Nothing was planted: the task reads as it was.
    assert_eq!(fx.store.task(&t.id).await.unwrap(), t);
}
