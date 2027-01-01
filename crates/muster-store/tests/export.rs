//! `Store::export` (roadmap **B1**): every project, task, edge and note in one read-only
//! snapshot, ordered deterministically, matching `MemStore` and running against a real
//! seeded SurrealDB server, the same whatever the page size (GitHub #392).

#[path = "support/runtime.rs"]
mod runtime;
#[expect(dead_code, reason = "only a subset of seed helpers is used here")]
#[path = "support/seed.rs"]
mod seed;

use core::num::{NonZeroU32, NonZeroU64};
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    BlockedOn, Credential, ExitCode, IdempotencyKey, Lease, Link, LinkKind, Note, NoteKind,
    Outcome, Priority, Project, ProjectKey, ProjectName, RepoMatch, Task, TaskId, TaskKind,
    TaskRecord, Title,
};
use muster_store::{
    BlockRequest, ClaimRequest, ClaimTarget, CloseRequest, ConnectOptions, Connection, Credentials,
    ExportPage, ExportSnapshot, NewTask, RequestHash, Store, StoreError, StoredResponse,
    SurrealStore, WriteContext, Written, migrate,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::Storage;
use runtime::run;

/// The page sizes every export test reads at: one record a page, so every cursor moves past
/// a task with two edges or two notes; two and three, so pages end inside and between them;
/// and one page for everything.
const PAGES: [u32; 4] = [1, 2, 3, 1000];

fn page(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap()
}

async fn export<S: Store>(store: &S, n: u32) -> Result<ExportSnapshot, StoreError> {
    store.export(page(n), NonZeroU64::MAX).collect().await
}

fn key(s: &str) -> ProjectKey {
    s.parse().unwrap()
}

fn tid(s: &str) -> TaskId {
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

async fn embedded_store(endpoint: &str) -> SurrealStore {
    let options = muster_testkit::surreal::patient(ConnectOptions::new(
        endpoint,
        "muster",
        "main",
        Credentials::Unauthenticated,
    ));
    let conn = Connection::open(&options).await.unwrap();
    let _ = migrate::migrate(&conn).await.unwrap();
    SurrealStore::from_connection(conn, options).await.unwrap()
}

struct SeedClock {
    now: Timestamp,
    seq: u8,
}

impl SeedClock {
    fn new() -> Self {
        Self {
            now: "2026-12-01T10:00:00Z".parse().unwrap(),
            seq: 0,
        }
    }

    fn next(&mut self, who: &str) -> WriteContext {
        self.seq += 1;
        self.now = self.now.checked_add(SignedDuration::from_secs(5)).unwrap();
        WriteContext {
            agent: who.parse().unwrap(),
            idempotency: IdempotencyKey::new(format!("exp-{}", self.seq)).unwrap(),
            request_hash: RequestHash([self.seq; 32]),
            now: self.now,
        }
    }
}

async fn seed_projects<S: Store>(store: &S, clock: &mut SeedClock) {
    // Create projects in reverse alphabetical order so key order is proved.
    for (k, name) in [("web", "Web frontend"), ("aaa", "Alpha core")] {
        let c = clock.next("mac:orch");
        fresh(
            store
                .create_project(&c, key(k), ProjectName::new(name).unwrap(), &rsp)
                .await
                .unwrap(),
        );
    }
    let c = clock.next("mac:orch");
    fresh(
        store
            .map_repo(
                &c,
                &key("aaa"),
                RepoMatch::Remote {
                    url: "git@github.com:aacruzgon/alpha.git".parse().unwrap(),
                },
                &rsp,
            )
            .await
            .unwrap(),
    );
    let c = clock.next("mac:orch");
    fresh(
        store
            .map_repo(
                &c,
                &key("web"),
                RepoMatch::Path {
                    machine: "mac".parse().unwrap(),
                    path: "/Users/me/web".to_owned(),
                },
                &rsp,
            )
            .await
            .unwrap(),
    );
}

async fn seed_tasks<S: Store>(store: &S, clock: &mut SeedClock) {
    // 11 tasks in `aaa` (crosses the 9 -> 10 digit boundary) and 2 in `web`.
    let make = |project: &str, title: &str, kind: TaskKind, priority: u8| NewTask {
        project: key(project),
        title: Title::new(title).unwrap(),
        body: format!("brief for {title}"),
        kind,
        priority: Priority::try_from(priority).unwrap(),
        labels: BTreeSet::from(["l1".to_owned()]),
        acceptance: vec!["passes".to_owned()],
        files: vec!["src/lib.rs".to_owned()],
        blocks: Vec::new(),
        parent: None,
    };

    let c = clock.next("mac:orch");
    fresh(
        store
            .create_task(&c, make("aaa", "Epic root", TaskKind::Epic, 1), &rsp)
            .await
            .unwrap(),
    );
    for n in 2..=11 {
        let c = clock.next("mac:orch");
        fresh(
            store
                .create_task(
                    &c,
                    make("aaa", &format!("Alpha task {n}"), TaskKind::Task, 2),
                    &rsp,
                )
                .await
                .unwrap(),
        );
    }
    for n in 1..=2 {
        let c = clock.next("mac:orch");
        fresh(
            store
                .create_task(
                    &c,
                    make("web", &format!("Web task {n}"), TaskKind::Bug, 0),
                    &rsp,
                )
                .await
                .unwrap(),
        );
    }
}

async fn seed_transitions<S: Store>(store: &S, clock: &mut SeedClock) {
    // Exercise every task state: claimed, blocked, closed (with report note), deferred.
    let c = clock.next("mac:w1");
    let claim = fresh(
        store
            .claim(
                &c,
                ClaimRequest {
                    target: ClaimTarget::Task(tid("aaa-2")),
                    lease: Lease::new(SignedDuration::from_mins(15)).unwrap(),
                },
                &rsp,
            )
            .await
            .unwrap(),
    );
    let _ = claim.token;

    let c = clock.next("mac:orch");
    fresh(
        store
            .block(
                &c,
                BlockRequest {
                    task: tid("aaa-3"),
                    credential: Credential::NoToken,
                    on: BlockedOn::External,
                    reason: "waiting on vendor".to_owned(),
                },
                &rsp,
            )
            .await
            .unwrap(),
    );

    let c = clock.next("mac:orch");
    fresh(
        store
            .close(
                &c,
                CloseRequest {
                    task: tid("aaa-4"),
                    credential: Credential::Force,
                    outcome: Outcome::Wontfix,
                    duplicate_of: None,
                    report: Some("not needed".to_owned()),
                },
                &rsp,
            )
            .await
            .unwrap(),
    );

    let c = clock.next("mac:orch");
    let until: Timestamp = "2027-01-01T00:00:00Z".parse().unwrap();
    fresh(
        store
            .defer(&c, &tid("aaa-5"), Some(until), &rsp)
            .await
            .unwrap(),
    );
}

async fn seed_links_and_notes<S: Store>(store: &S, clock: &mut SeedClock) {
    // All four link kinds, added out of enum order to prove deterministic sorting.
    for (kind, from, to) in [
        (LinkKind::Duplicates, "aaa-6", "aaa-7"),
        (LinkKind::RelatesTo, "web-1", "aaa-2"),
        (LinkKind::ParentOf, "aaa-1", "aaa-2"),
        (LinkKind::Blocks, "aaa-2", "aaa-10"),
        (LinkKind::Blocks, "aaa-2", "aaa-9"),
    ] {
        let c = clock.next("mac:orch");
        fresh(
            store
                .link(&c, Link::new(kind, tid(from), tid(to)).unwrap(), &rsp)
                .await
                .unwrap(),
        );
    }

    // Notes across tasks, in shuffled task order, with multiple notes on one task.
    for (task, kind, body, source) in [
        ("web-1", NoteKind::Finding, "web finding", None),
        ("aaa-10", NoteKind::Comment, "tenth task note", Some("s")),
        ("aaa-9", NoteKind::Outside, "ninth task first", Some("s")),
        ("aaa-9", NoteKind::Report, "ninth task second", None),
    ] {
        let c = clock.next("mac:w1");
        fresh(
            store
                .add_note(
                    &c,
                    &tid(task),
                    kind,
                    body.to_owned(),
                    source.map(|s: &str| s.parse().unwrap()),
                    &rsp,
                )
                .await
                .unwrap(),
        );
    }
}

/// Seeds a store through `Store` writes with two projects (including remote and path
/// mappings), tasks across every state and across digit boundaries (`9`, `10`, `11`), all
/// four link kinds, and notes across multiple tasks.
async fn seed_store<S: Store>(store: &S) -> Timestamp {
    let mut clock = SeedClock::new();
    seed_projects(store, &mut clock).await;
    seed_tasks(store, &mut clock).await;
    seed_transitions(store, &mut clock).await;
    seed_links_and_notes(store, &mut clock).await;
    clock.now
}

fn timeless_project(p: &Project) -> Project {
    let mut p = p.clone();
    p.created_at = "2026-01-01T00:00:00Z".parse().unwrap();
    p
}

fn timeless_task(t: &Task) -> Task {
    let mut p = t.clone().into_parts();
    let epoch: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    p.created_at = epoch;
    p.updated_at = epoch;
    // Claim tokens are random per store; compare everything else.
    if let muster_core::TaskState::InProgress(ref mut c) = p.state {
        c.token = muster_core::ClaimToken::from_hex("0".repeat(64)).unwrap();
    }
    Task::new(p).unwrap()
}

fn normalize(snap: &ExportSnapshot) -> ExportSnapshot {
    ExportSnapshot {
        projects: snap.projects.iter().map(timeless_project).collect(),
        procedures: snap.procedures.clone(),
        tasks: snap.tasks.iter().map(timeless_task).collect(),
        links: snap.links.clone(),
        notes: snap.notes.clone(),
    }
}

#[test]
fn empty_database_exports_empty_snapshot() {
    run(|| async {
        let store = embedded_store("mem://").await;
        for n in PAGES {
            let snap = export(&store, n).await.unwrap();
            assert_eq!(
                snap,
                ExportSnapshot {
                    projects: Vec::new(),
                    procedures: Vec::new(),
                    tasks: Vec::new(),
                    links: Vec::new(),
                    notes: Vec::new(),
                }
            );
        }
    });
}

#[test]
fn export_matches_memstore_on_mem_and_surrealkv() {
    let dir = tempfile::tempdir().unwrap();
    let on_disk = format!("surrealkv://{}", dir.path().join("db").display());
    for endpoint in ["mem://".to_owned(), on_disk] {
        run(move || async move {
            let mem = MemStore::new(MemClock::new("2026-12-01T10:00:00Z".parse().unwrap()));
            seed_store(&mem).await;
            let mem_snap = export(&mem, 1000).await.unwrap();

            let store = embedded_store(&endpoint).await;
            seed_store(&store).await;
            let db_snap = export(&store, 1000).await.unwrap();

            assert_eq!(normalize(&db_snap), normalize(&mem_snap));
            for n in PAGES {
                assert_eq!(export(&store, n).await.unwrap(), db_snap, "page {n}");
                assert_eq!(
                    export(&mem, n).await.unwrap(),
                    mem_snap,
                    "MemStore page {n}"
                );
            }

            // Prove numeric task-id order across digit boundaries (9 < 10 < 11).
            let ids: Vec<String> = db_snap.tasks.iter().map(|t| t.id.to_string()).collect();
            assert_eq!(
                ids,
                [
                    "aaa-1", "aaa-2", "aaa-3", "aaa-4", "aaa-5", "aaa-6", "aaa-7", "aaa-8",
                    "aaa-9", "aaa-10", "aaa-11", "web-1", "web-2",
                ]
            );
            // Prove project key order.
            let pkeys: Vec<String> = db_snap.projects.iter().map(|p| p.key.to_string()).collect();
            assert_eq!(pkeys, ["aaa", "web"]);
            // Prove notes order: task id (aaa-4 report, aaa-9 x2 in commit order, aaa-10, web-1).
            let note_keys: Vec<(String, &str)> = db_snap
                .notes
                .iter()
                .map(|n| (n.task.to_string(), n.body.as_str()))
                .collect();
            assert_eq!(
                note_keys,
                [
                    ("aaa-4".to_owned(), "not needed"),
                    ("aaa-9".to_owned(), "ninth task first"),
                    ("aaa-9".to_owned(), "ninth task second"),
                    ("aaa-10".to_owned(), "tenth task note"),
                    ("web-1".to_owned(), "web finding"),
                ]
            );
            let sources: Vec<Option<&str>> = db_snap
                .notes
                .iter()
                .map(|n| n.source.as_ref().map(muster_core::NoteSource::as_str))
                .collect();
            assert_eq!(sources, [None, Some("s"), None, Some("s"), None]);
        });
    }
}

#[test]
fn export_fails_loudly_on_corrupt_task_record() {
    run(|| async {
        let Some((server, store)) = seed::env().await else {
            return;
        };
        seed::project(&server, "uwb").await;
        server
            .sql(
                "CREATE task:['uwb', 1] SET project = project:uwb, title = 'Broken', \
                 status = 'in_progress', rev = 1;",
            )
            .await
            .unwrap();
        let err = export(&store, 1000).await.unwrap_err();
        assert!(
            matches!(err, StoreError::Invariant(_)),
            "expected invariant violation, got: {err:?}"
        );
        assert_eq!(err.exit_code(), ExitCode::Internal);

        // MemStore refuses a planted broken record the same way.
        let now: Timestamp = "2026-12-01T10:00:00Z".parse().unwrap();
        let mem = MemStore::new(MemClock::new(now));
        let ctx = WriteContext {
            agent: "mac:orch".parse().unwrap(),
            idempotency: IdempotencyKey::new("k1").unwrap(),
            request_hash: RequestHash([1; 32]),
            now,
        };
        fresh(
            mem.create_project(&ctx, key("uwb"), ProjectName::new("UWB").unwrap(), &rsp)
                .await
                .unwrap(),
        );
        let ctx2 = WriteContext {
            idempotency: IdempotencyKey::new("k2").unwrap(),
            request_hash: RequestHash([2; 32]),
            ..ctx
        };
        let created = fresh(
            mem.create_task(
                &ctx2,
                NewTask {
                    project: key("uwb"),
                    title: Title::new("Ok").unwrap(),
                    body: String::new(),
                    kind: TaskKind::Task,
                    priority: Priority::DEFAULT,
                    labels: BTreeSet::new(),
                    acceptance: Vec::new(),
                    files: Vec::new(),
                    blocks: Vec::new(),
                    parent: None,
                },
                &rsp,
            )
            .await
            .unwrap(),
        );
        let mut raw = serde_json::to_value(TaskRecord::from(created)).unwrap();
        raw["status"] = serde_json::json!("in_progress");
        mem.plant_record(raw).unwrap();
        let mem_err = export(&mem, 1000).await.unwrap_err();
        assert!(
            matches!(mem_err, StoreError::Invariant(_)),
            "expected MemStore invariant violation, got: {mem_err:?}"
        );
    });
}

#[test]
fn export_against_a_seeded_scratch_server() {
    run(|| async {
        let Some((_server, store)) = seed::env_on(Storage::SurrealKv).await else {
            return;
        };
        let mem = MemStore::new(MemClock::new("2026-12-01T10:00:00Z".parse().unwrap()));
        seed_store(&mem).await;
        seed_store(&store).await;

        let got = export(&store, 1000).await.unwrap();
        let want = export(&mem, 1000).await.unwrap();
        assert_eq!(normalize(&got), normalize(&want));
        for n in PAGES {
            assert_eq!(export(&store, n).await.unwrap(), got, "page {n}");
        }
        assert_eq!(got.projects.len(), 2);
        assert_eq!(got.tasks.len(), 13);
        assert_eq!(got.links.len(), 5);
        assert_eq!(got.notes.len(), 5);
    });
}

/// The budget the cut's test reads with, in characters.
const BYTES: u64 = 100;

/// Tasks and notes of uneven sizes: small ones, ones about half of [`BYTES`], one far past
/// it, non-ASCII text (sizes count characters) and several large notes on one task.
async fn seed_large<S: Store>(store: &S) {
    let mut clock = SeedClock::new();
    seed_projects(store, &mut clock).await;
    for (n, body) in [0, 60, 60, 500, 0, 0, 0, 45, 45, 45, 45, 0]
        .into_iter()
        .enumerate()
    {
        let c = clock.next("mac:orch");
        let task = NewTask {
            project: key("aaa"),
            title: Title::new("t").unwrap(),
            body: "é".repeat(body),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::from([format!("l{n}")]),
            acceptance: vec!["ok".to_owned()],
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        fresh(store.create_task(&c, task, &rsp).await.unwrap());
    }
    for (task, len) in [
        ("aaa-1", 70),
        ("aaa-2", 70),
        ("aaa-2", 70),
        ("aaa-2", 70),
        ("aaa-2", 3),
        ("aaa-2", 300),
        ("aaa-3", 1),
        ("aaa-3", 1),
        ("aaa-4", 99),
    ] {
        let c = clock.next("mac:w1");
        let body = "ü".repeat(len);
        fresh(
            store
                .add_note(&c, &tid(task), NoteKind::Progress, body, None, &rsp)
                .await
                .unwrap(),
        );
    }
}

/// The sizes of each page's tasks or notes, in page order.
async fn page_sizes<S: Store>(store: &S, n: u32) -> (Vec<Vec<u64>>, Vec<Vec<u64>>) {
    let mut pages = store.export(page(n), NonZeroU64::new(BYTES).unwrap());
    let (mut tasks, mut notes) = (Vec::new(), Vec::new());
    while let Some(next) = pages.next().await {
        match next.unwrap() {
            ExportPage::Tasks(t) => tasks.push(t.iter().map(Task::text_len).collect()),
            ExportPage::Notes(n) => notes.push(n.iter().map(Note::text_len).collect()),
            ExportPage::Projects(_) | ExportPage::Procedure(_) | ExportPage::Links(_) => {}
        }
    }
    (tasks, notes)
}

/// Each page holds at most `page` records and ends with the record that takes its text to the
/// budget or past it; the records and their order are the uncut export's.
async fn pages_are_cut_by_their_text<S: Store>(store: &S) -> Vec<(Vec<Vec<u64>>, Vec<Vec<u64>>)> {
    seed_large(store).await;
    let whole = export(store, 1000).await.unwrap();
    let mut shapes = Vec::new();
    for n in PAGES {
        let cut = store
            .export(page(n), NonZeroU64::new(BYTES).unwrap())
            .collect()
            .await
            .unwrap();
        assert_eq!(cut, whole, "page {n}");
        let (tasks, notes) = page_sizes(store, n).await;
        for sizes in tasks.iter().chain(&notes) {
            assert!(sizes.len() <= n as usize, "page {n}: {sizes:?}");
            let before_last: u64 = sizes[..sizes.len() - 1].iter().sum();
            assert!(before_last < BYTES, "page {n}: {sizes:?}");
        }
        // With room for every record in one page's count, only the text ends a page.
        if n == 1000 {
            for kind in [&tasks, &notes] {
                assert!(kind.len() > 2, "{kind:?}");
                for sizes in &kind[..kind.len() - 1] {
                    assert!(sizes.iter().sum::<u64>() >= BYTES, "{kind:?}");
                }
            }
        }
        shapes.push((tasks, notes));
    }
    shapes
}

#[test]
fn a_page_of_large_records_is_cut_by_their_text() {
    run(|| async {
        let mem = MemStore::new(MemClock::new("2026-12-01T10:00:00Z".parse().unwrap()));
        let want = pages_are_cut_by_their_text(&mem).await;
        let store = embedded_store("mem://").await;
        assert_eq!(pages_are_cut_by_their_text(&store).await, want);
        let Some((_server, store)) = seed::env_on(Storage::SurrealKv).await else {
            return;
        };
        assert_eq!(pages_are_cut_by_their_text(&store).await, want);
    });
}

/// One statement sizes 100 records at most: a page of more small ones is still one page,
/// and the note cursor goes on inside one task's notes between those statements.
#[test]
fn a_page_of_small_records_spans_the_size_reads() {
    run(|| async {
        let store = embedded_store("mem://").await;
        let mut clock = SeedClock::new();
        seed_projects(&store, &mut clock).await;
        seed_tasks(&store, &mut clock).await;
        for n in 0..230 {
            clock.seq = 0;
            let mut c = clock.next("mac:w1");
            c.idempotency = IdempotencyKey::new(format!("small-{n}")).unwrap();
            let task = if n < 150 { "aaa-1" } else { "aaa-2" };
            fresh(
                store
                    .add_note(
                        &c,
                        &tid(task),
                        NoteKind::Progress,
                        format!("n{n}"),
                        None,
                        &rsp,
                    )
                    .await
                    .unwrap(),
            );
        }
        for (size, want) in [
            (1000, vec![230]),
            (101, vec![101, 101, 28]),
            (7, {
                let mut runs = vec![7; 32];
                runs.push(6);
                runs
            }),
        ] {
            let mut pages = store.export(page(size), NonZeroU64::MAX);
            let (mut runs, mut bodies) = (Vec::new(), Vec::new());
            while let Some(next) = pages.next().await {
                if let ExportPage::Notes(notes) = next.unwrap() {
                    runs.push(notes.len());
                    bodies.extend(notes.into_iter().map(|n| n.body));
                }
            }
            assert_eq!(runs, want, "page {size}");
            let all: Vec<String> = (0..230).map(|n| format!("n{n}")).collect();
            assert_eq!(bodies, all, "page {size}");
        }
    });
}
