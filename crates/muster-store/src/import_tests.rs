//! Round trips through a migrated 4.0.1 server as the database editor.

use core::num::{NonZeroU32, NonZeroU64};
use core::time::Duration;
use std::sync::Arc;

use jiff::Timestamp;
use muster_core::{ProjectName, Rank, TaskNumber, Versionstamp};
use muster_testkit::proxy::{FaultProxy, Request, RequestGate};
use muster_testkit::surreal::{ScratchServer, Storage};

use super::*;
use crate::surreal::tests::{as_user, ctx, mem_store};
use crate::test_runtime::run;
use crate::{
    ChangeSet, ConnectOptions, Connection, Store, StoredResponse, SurrealStore, Written, migrate,
};

fn file(key: &str, count: u32) -> ImportFile {
    let now = Timestamp::now();
    let project = Project {
        key: key.parse().unwrap(),
        name: ProjectName::new("Example").unwrap(),
        repos: vec![],
        next_number: TaskNumber::new((count + 1).try_into().unwrap()),
        roadmap: None,
        created_at: now,
    };
    let mut file = ImportFile::default();
    file.projects.push((1, project));
    for i in 1..=count {
        let task = serde_json::from_value(json!({
            "id":format!("{key}-{i}"), "title":format!("Task {i}"), "status":"open",
            "claim_epoch":2, "rev":4, "created_at":now, "updated_at":now,
            "body":"Check the next task.", "labels":["build"], "defer_until":now
        }))
        .unwrap();
        file.tasks.push((file.tasks.len() + 2, task));
    }
    file
}

fn respond(_: &Imported) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".into(),
        body: b"{}".to_vec(),
    }
}

fn link(kind: LinkKind, from: &str, to: &str) -> Link {
    Link::new(kind, from.parse().unwrap(), to.parse().unwrap()).unwrap()
}

/// A file's root is one of its project's epics, under nothing, and a rank goes with the link to
/// the parent it is under.
#[test]
fn a_plan_checks_the_root_and_drops_a_rank_with_no_parent() {
    let with_root = |root: &str| {
        let mut file = file("a", 3);
        for (_, task) in &mut file.tasks {
            let mut parts = task.clone().into_parts();
            parts.rank = (parts.id.number.get() > 1).then(|| Rank::new("i").unwrap());
            if parts.id.number.get() == 1 {
                parts.kind = TaskKind::Epic;
            }
            *task = Task::new(parts).unwrap();
        }
        file.projects[0].1.roadmap = Some(root.parse().unwrap());
        file.links.push((5, link(LinkKind::ParentOf, "a-1", "a-2")));
        // Its parent is in a project that isn't there, so the link is left out.
        file.links.push((6, link(LinkKind::ParentOf, "b-1", "a-3")));
        file
    };
    let sound = with_root("a-1");
    let plan = sound.plan(&Existing::default()).unwrap();
    let ranks: Vec<bool> = sound
        .tasks
        .iter()
        .map(|(_, task)| plan.task(task).rank.is_some())
        .collect();
    assert_eq!(ranks, [false, true, false]);
    assert_eq!(plan.result.skipped_links.len(), 1);
    assert_eq!(plan.result.skipped_ranks, ["a-3".parse().unwrap()]);

    for root in ["a-2", "a-9", "b-1"] {
        let file = with_root(root);
        let refused = file.plan(&Existing::default()).unwrap_err();
        assert!(
            matches!(&refused, StoreError::Import { line: 1, source: ImportError::Root(id) }
                if id.to_string() == root),
            "{root}: {refused:?}"
        );
    }
    let mut under = with_root("a-1");
    let outside = "c-1".parse().unwrap();
    under
        .links
        .push((7, link(LinkKind::ParentOf, "c-1", "a-1")));
    let existing = Existing {
        tasks: BTreeSet::from([outside]),
        ..Existing::default()
    };
    let refused = under.plan(&existing).unwrap_err();
    assert!(
        matches!(
            &refused,
            StoreError::Import {
                line: 7,
                source: ImportError::Graph(_)
            }
        ),
        "{refused:?}"
    );
}

/// Two notes of one source on a task are refused at the second's line. The same source on another
/// task, and notes with none, are not.
#[test]
fn a_repeated_source_is_refused_at_its_line() {
    let note = |task: &str, source: Option<&str>| muster_core::Note {
        task: task.parse().unwrap(),
        author: "mac:a".parse().unwrap(),
        kind: muster_core::NoteKind::Comment,
        body: "text".into(),
        created_at: Timestamp::now(),
        source: source.map(|s| s.parse().unwrap()),
    };
    let mut file = file("a", 2);
    file.notes.push((4, note("a-1", Some("s"))));
    file.notes.push((5, note("a-2", Some("s"))));
    file.notes.push((6, note("a-1", None)));
    file.notes.push((7, note("a-1", None)));
    assert!(file.plan(&Existing::default()).is_ok());
    file.notes.push((8, note("a-1", Some("s"))));
    let refused = file.plan(&Existing::default()).unwrap_err();
    assert!(
        matches!(
            &refused,
            StoreError::Import { line: 8, source: ImportError::RepeatedSource(id) }
                if id.to_string() == "a-1"
        ),
        "{refused:?}"
    );
}

/// The rows of a batch take several times its tasks' memory, so a batch ends at about a
/// mebibyte. One task always fits, and none is lost.
#[test]
fn a_batch_of_tasks_is_bounded_by_its_memory() {
    let sizes = |file: &ImportFile| -> Vec<usize> {
        let split: Vec<_> = batches(&file.tasks).collect();
        let joined: Vec<_> = split.concat();
        assert_eq!(joined, file.tasks);
        split.iter().map(|batch| batch.len()).collect()
    };
    assert_eq!(sizes(&file("a", 0)), [0; 0]);
    assert_eq!(sizes(&file("a", 600)), [256, 256, 88]);

    // Whatever of a task holds it: text of `size` bytes, or as many entries as take that.
    let at = Timestamp::now();
    let many = |size: usize| (0..size / ENTRY).map(|n| n.to_string());
    let numbers = |size: usize| -> serde_json::Map<_, _> {
        many(size).map(|name| (name, json!(1))).collect()
    };
    let run = |field: &str, value: serde_json::Value| {
        let mut run = json!({"name": "p", "version": 1, "step": "p", "since": at, "round": 1,
            "rounds": {}, "heads": [], "start": {}, "evidence": {}, "authors": [],
            "breaches": 0});
        run[field] = value;
        json!({"procedure": run})
    };
    let step = |fields| json!({"fields": fields, "by": "mac:a", "at": at, "round": 1});
    let decision = |field: &str, value: serde_json::Value| {
        let mut decision = json!({"n": 1, "question": "?", "options": [], "to": "person",
            "by": "mac:a", "at": at});
        decision[field] = value;
        json!({"decisions": [decision]})
    };
    let holders: [(&str, &dyn Fn(usize) -> serde_json::Value); 17] = [
        ("body", &|size| json!({"body": "x".repeat(size)})),
        (
            "labels",
            &|size| json!({"labels": many(size).collect::<Vec<_>>()}),
        ),
        (
            "criteria",
            &|size| json!({"acceptance": vec!["a"; size / ENTRY]}),
        ),
        ("files", &|size| json!({"files": vec!["a"; size / ENTRY]})),
        ("reason", &|size| {
            let blocked = json!({"reason": "x".repeat(size), "on": "person", "since": at});
            json!({"status": "blocked", "blocked": blocked})
        }),
        (
            "report",
            &|size| json!({"status": "closed", "outcome": "done", "report": "x".repeat(size)}),
        ),
        ("question", &|size| {
            decision("question", json!("x".repeat(size)))
        }),
        ("options", &|size| {
            decision("options", json!(vec!["a"; size / ENTRY]))
        }),
        ("answer", &|size| {
            decision("answer", json!("x".repeat(size)))
        }),
        ("rounds", &|size| run("rounds", numbers(size).into())),
        ("heads", &|size| run("heads", many(size).collect())),
        ("authors", &|size| {
            run("authors", many(size).map(|n| format!("mac:a{n}")).collect())
        }),
        ("start", &|size| run("start", numbers(size).into())),
        ("run's report", &|size| {
            run("report", json!("x".repeat(size)))
        }),
        ("steps", &|size| {
            let steps = many(size).map(|name| (name, step(json!({}))));
            let steps: serde_json::Map<_, _> = steps.collect();
            run("evidence", steps.into())
        }),
        ("evidence", &|size| {
            run("evidence", json!({"p": step(numbers(size).into())}))
        }),
        ("evidence's text", &|size| {
            run(
                "evidence",
                json!({"p": step(json!({"a": "x".repeat(size)}))}),
            )
        }),
    ];
    for (name, holder) in holders {
        let mut heavy = file("a", 5);
        for (n, (_, task)) in heavy.tasks.iter_mut().enumerate() {
            let mut record = json!({"id": task.id, "title": "A", "status": "open", "rev": 1,
                "claim_epoch": 0, "created_at": at, "updated_at": at});
            let size = if n == 2 { 3 << 20 } else { 400 << 10 };
            let serde_json::Value::Object(held) = holder(size) else {
                panic!("{name} isn't fields of a task");
            };
            record.as_object_mut().unwrap().extend(held);
            *task = serde_json::from_value(record).unwrap();
        }
        assert_eq!(sizes(&heavy), [2, 1, 2], "{name}");
    }
}

/// Hold commit requests from this store until the test releases them. Its ordinary calls'
/// deadline is far under an import's 60 seconds, which a test's own equals: an import bounded
/// by the ordinary one must not pass for one with its own.
async fn gated_store(server: &ScratchServer) -> (FaultProxy, Arc<RequestGate>, SurrealStore) {
    let (proxy, gate) = FaultProxy::start_gated(server.addr(), Request::surreal_rpc("commit"))
        .await
        .unwrap();
    let mut options = as_user(server, server.musterd().unwrap());
    options.endpoint = format!("ws://{}", proxy.address());
    options.transaction_timeout = Duration::from_secs(10);
    let store = SurrealStore::open(options).await.unwrap();
    (proxy, gate, store)
}

async fn delayed_import(
    store: &SurrealStore,
    gate: &RequestGate,
    project: &str,
    delay: Duration,
) -> StoreResult<Written<Imported>> {
    let arrived = gate.arrived();
    let release_commit = async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while gate.arrived() == arrived {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("import reached commit");
        tokio::time::pause();
        // Wait on a timer so the runtime also drives the import's earlier deadline, if any.
        tokio::time::sleep(delay).await;
        tokio::time::resume();
        gate.release(1);
    };
    let source = file(project, 1);
    let ctx = ctx("mac:x", project, 1, Timestamp::now());
    let (result, ()) = tokio::join!(store.import(&ctx, &source, &respond), release_commit);
    result
}

#[test]
fn import_can_take_past_thirty_seconds_but_times_out_after_sixty() {
    crate::surreal::tests::run_on_one_thread(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let (_proxy, gate, store) = gated_store(&server).await;

        let imported = delayed_import(&store, &gate, "within", Duration::from_secs(45))
            .await
            .unwrap();
        assert!(matches!(imported, Written::Fresh(_)));

        let error = delayed_import(&store, &gate, "late", Duration::from_secs(61))
            .await
            .unwrap_err();
        let StoreError::Unavailable(source) = error else {
            panic!("expected an unavailable database, got {error}");
        };
        let timeout = source.downcast_ref::<crate::TransactionTimedOut>().unwrap();
        assert_eq!(timeout.after, Duration::from_secs(60));
    });
}

/// A background read must not decode an import's history, including repeated overlap reads.
/// The stream still gets that history, and adjacent normal commits keep their stamps/events.
#[test]
fn background_import_reads_only_projects_and_keeps_adjacent_events() {
    run(|| async {
        let store = mem_store().await;
        let now = Timestamp::now();
        let source = file("compact", 2);
        let _ = store
            .import(&ctx("mac:x", "import", 1, now), &source, &respond)
            .await
            .unwrap();
        let id = &source.tasks[0].1.id;
        let _ = store
            .add_note(
                &ctx("mac:x", "note", 2, now),
                id,
                muster_core::NoteKind::Finding,
                "ordinary".into(),
                None,
                &|_| respond(&Imported::default()),
            )
            .await
            .unwrap();
        let limit = NonZeroU32::new(100).unwrap();
        let full = store
            .changes_since(Versionstamp::ZERO, limit)
            .await
            .unwrap();
        assert_eq!(full.len(), 2);
        assert_eq!(full[0].entries.len(), 2, "import history is still public");
        let paging = crate::FeedPaging::background();
        for _ in 0..3 {
            let compact = store
                .changes_since_paged(Versionstamp::ZERO, limit, &paging)
                .await
                .unwrap();
            assert_eq!(compact.len(), 2);
            assert_eq!(compact[0].versionstamp, full[0].versionstamp);
            assert!(
                compact[0].entries.is_empty(),
                "quiet history must never be fetched"
            );
            assert_eq!(compact[0].projects, vec![source.projects[0].1.key.clone()]);
            assert_eq!(
                compact[1].entries, full[1].entries,
                "the normal commit is intact"
            );
        }
    });
}

/// The reply limit is deliberately below one imported task, not just below a whole import.
/// Repeated idle overlap reads must fit it without asking for either original table's feed.
#[test]
fn background_import_and_idle_rereads_fit_a_tiny_reply_limit() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let options = as_user(&server, server.musterd().unwrap());
        let writer = SurrealStore::open(options.clone()).await.unwrap();
        let mut source = file("tiny", 2);
        for (_, task) in &mut source.tasks {
            task.body = "x".repeat(16_000);
        }
        let _ = writer
            .import(
                &ctx("mac:x", "import", 1, Timestamp::now()),
                &source,
                &respond,
            )
            .await
            .unwrap();
        let limit = NonZeroU32::new(100).unwrap();
        let full = writer
            .changes_since(Versionstamp::ZERO, limit)
            .await
            .unwrap();
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].entries.len(), 2);
        let tiny = SurrealStore::open(ConnectOptions {
            max_reply: 4096,
            ..options
        })
        .await
        .unwrap();
        let paging = crate::FeedPaging::background();
        for _ in 0..3 {
            let sets = tiny
                .changes_since_paged(Versionstamp::ZERO, limit, &paging)
                .await
                .unwrap();
            assert_eq!(sets.len(), 1);
            assert_eq!(sets[0].versionstamp, full[0].versionstamp);
            assert_eq!(sets[0].entries, []);
            assert_eq!(sets[0].projects, vec!["tiny".parse().unwrap()]);
            assert!(!paging.cut_short());
        }
        // Task-only commits, such as renewals, must still advance the cursor and settle
        // the notifier's lag accounting, without bringing a whole task record along.
        server
            .sql("UPDATE task:['tiny', 1] SET rev += 1")
            .await
            .unwrap();
        let since = full[0].versionstamp.next().unwrap();
        let ordinary = writer.changes_since(since, limit).await.unwrap();
        assert_eq!(ordinary.len(), 1);
        assert_eq!(ordinary[0].entries, []);
        let compact = tiny
            .changes_since_paged(since, limit, &paging)
            .await
            .unwrap();
        assert_eq!(compact, ordinary);
    });
}

/// A task from before migration 0018 has no creator, reads and changes as before, and none is
/// made up from its `created` event.
#[test]
fn a_task_from_before_creators_were_recorded_has_none() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let before = crate::schema::MIGRATIONS
            .iter()
            .position(|m| m.name() == "0018_task_created_by")
            .unwrap();
        let _ = migrate::migrate_with(
            &admin,
            &crate::schema::MIGRATIONS[..before],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        server
            .sql(
                "CREATE project:old SET name = 'Old', next_number = 2; \
                 CREATE task:['old', 1] SET project = project:old, title = 'Legacy'; \
                 CREATE event SET task = task:['old', 1], task_rev = 1, task_seq = 0, \
                   actor = 'mac:a', machine = 'mac', verb = 'created', at = time::now(), \
                   after = { status: 'open' };",
            )
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let id: TaskId = "old-1".parse().unwrap();
        assert_eq!(store.task(&id).await.unwrap().created_by, None);
        server
            .sql("UPDATE task:['old', 1] SET priority = 1, rev += 1")
            .await
            .unwrap();
        let task = store.task(&id).await.unwrap();
        assert_eq!((task.priority.get(), task.created_by), (1, None));
    });
}

/// An upgrade must preserve old event ids/stamps and compact old imports too. The offline
/// migration may read the old import once; the server's reader must fit a 4 KiB reply limit.
#[test]
fn background_upgrade_preserves_the_prefix_without_reading_old_imports() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate_with(
            &admin,
            &crate::schema::MIGRATIONS[..10],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        server.sql("CREATE project:old SET name = 'Old'; \
            CREATE event:earlier SET actor = 'admin', machine = 'musterd', verb = 'edited', at = time::now(); \
            BEGIN; \
            CREATE task:['old', 1] SET project = project:old, title = 'Legacy', body = string::repeat('x', 16000); \
            CREATE event:imported SET task = task:['old', 1], task_rev = 1, task_seq = 0, \
              actor = 'admin', machine = 'musterd', verb = 'created', at = time::now(), \
              after = { imported: true, status: 'open', body: string::repeat('x', 16000) }; \
            COMMIT; \
            CREATE event:later SET actor = 'admin', machine = 'musterd', verb = 'edited', at = time::now();").await.unwrap();
        let _ = migrate::migrate_with(
            &admin,
            &crate::schema::MIGRATIONS[..11],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        // Resume the same migration after its data writes but before its version record.
        server.sql("DELETE schema_migration:11").await.unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let options = as_user(&server, server.musterd().unwrap());
        let full = SurrealStore::open(options.clone())
            .await
            .unwrap()
            .changes_since(Versionstamp::ZERO, NonZeroU32::new(100).unwrap())
            .await
            .unwrap();
        assert_eq!(full.len(), 3);
        let tiny = SurrealStore::open(ConnectOptions {
            max_reply: 4096,
            ..options
        })
        .await
        .unwrap();
        let paging = crate::FeedPaging::background();
        let mut since = Versionstamp::ZERO;
        let mut compact = Vec::new();
        loop {
            let sets = tiny
                .changes_since_paged(since, NonZeroU32::new(100).unwrap(), &paging)
                .await
                .unwrap();
            let Some(last) = sets.last() else { break };
            since = last.versionstamp.next().unwrap();
            compact.extend(sets);
            if !paging.cut_short() {
                break;
            }
        }
        // The migration's marker is a boundary of its own, stamped past the prefix, so a
        // reader on an idle upgraded server leaves the old feed: a follower reading again from
        // before its cursor would otherwise read the prefix again at every poll.
        let prefix_end = server
            .sql("RETURN background_change:legacy.prefix_end")
            .await
            .unwrap()[0]
            .as_u64()
            .unwrap();
        assert!(
            compact
                .iter()
                .any(|set| set.versionstamp.get() >= prefix_end),
            "the reader is told of the migration's boundary"
        );
        compact.retain(|set| !set.entries.is_empty() || !set.projects.is_empty());
        assert_eq!(
            compact.len(),
            3,
            "each original commit once after a resumed migration"
        );
        assert_eq!(compact[0], full[0]);
        assert_eq!(compact[1].versionstamp, full[1].versionstamp);
        assert_eq!(compact[1].entries, []);
        assert_eq!(compact[1].projects, vec!["old".parse().unwrap()]);
        assert_eq!(compact[2], full[2]);
        for _ in 0..3 {
            assert_eq!(
                tiny.changes_since_paged(since, NonZeroU32::new(100).unwrap(), &paging)
                    .await
                    .unwrap(),
                []
            );
        }
        the_prefix_keeps_the_feeds_30_days(&server, &tiny, compact.first()).await;
    });
}

/// The prefix keeps the old feed's 30 days: a copied commit older than that isn't read,
/// however old the cursor. `first` is the oldest set a read from the start brings.
async fn the_prefix_keeps_the_feeds_30_days(
    server: &ScratchServer,
    store: &SurrealStore,
    first: Option<&ChangeSet>,
) {
    server
        .sql(
            "CREATE background_legacy SET stamp = time::millis(time::now() - 40d) * 65536, \
             changes = [], projects = ['stale'] RETURN NONE",
        )
        .await
        .unwrap();
    let again = store
        .changes_since_paged(
            Versionstamp::ZERO,
            NonZeroU32::new(100).unwrap(),
            &crate::FeedPaging::background(),
        )
        .await
        .unwrap();
    assert!(
        again
            .iter()
            .all(|set| set.projects != vec!["stale".parse().unwrap()]),
        "{again:?}"
    );
    assert_eq!(again.first(), first);
}

#[test]
fn import_through_the_editor_rolls_back_late_failures_and_round_trips_an_export() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let mut source = file("one", 2);
        source.projects[0].1.repos.push(
            serde_json::from_value(json!({"by":"path","machine":"mac","path":"/example"})).unwrap(),
        );
        source
            .links
            .push((4, link(LinkKind::Blocks, "one-1", "one-2")));
        let now = Timestamp::now();
        for (line, body) in [(5, "first"), (6, "second")] {
            source.notes.push((
                line,
                Note {
                    task: "one-2".parse().unwrap(),
                    author: "mac:another".parse().unwrap(),
                    kind: muster_core::NoteKind::Finding,
                    body: body.into(),
                    created_at: now,
                    source: (line == 6).then(|| "s".parse().unwrap()),
                },
            ));
        }
        let origin = mem_store().await;
        let request = ctx("mac:agent", "file", 1, now);
        let _ = origin.import(&request, &source, &respond).await.unwrap();
        let page = NonZeroU32::MIN;
        let mut exported = origin
            .export(page, NonZeroU64::MAX)
            .collect()
            .await
            .unwrap();
        source.projects[0].1 = exported.projects[0].clone();
        source.tasks = exported
            .tasks
            .iter()
            .cloned()
            .enumerate()
            .map(|(n, t)| (n + 2, t))
            .collect();
        source.links[0].1 = exported.links[0].clone();
        source.notes = exported
            .notes
            .iter()
            .cloned()
            .enumerate()
            .map(|(n, t)| (n + 5, t))
            .collect();

        source
            .links
            .push((7, link(LinkKind::Blocks, "one-2", "one-1")));
        let error = store.import(&request, &source, &respond).await.unwrap_err();
        assert!(
            matches!(error, StoreError::Import { line: 7, .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("cycle"));
        assert_eq!(store.projects().await.unwrap(), []);
        source.links.pop();
        let written = store.import(&request, &source, &respond).await.unwrap();
        assert!(matches!(written, Written::Fresh(Imported { links: 1, .. })));
        assert!(matches!(
            store.import(&request, &source, &respond).await.unwrap(),
            Written::Replayed(_)
        ));
        let copy = store.export(page, NonZeroU64::MAX).collect().await.unwrap();
        exported.projects[0].created_at = copy.projects[0].created_at;
        for (old, new) in exported.tasks.iter_mut().zip(&copy.tasks) {
            old.created_at = new.created_at;
            old.updated_at = new.updated_at;
            let events = store.events(&old.id).await.unwrap();
            assert_eq!(events[0].after.as_ref().unwrap()["claim_epoch"], 2);
            assert!(
                events
                    .iter()
                    .all(|e| e.after.as_ref().unwrap()["imported"] == true
                        && e.task.as_ref().unwrap().position.task_rev == old.rev)
            );
        }
        assert_eq!(copy, exported);
        assert_eq!(copy.notes.len(), 2);
        assert_eq!(copy.notes[1].source, Some("s".parse().unwrap()));
        let again = ctx("mac:agent", "again", 2, now);
        let refused = store.import(&again, &source, &respond).await.unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("line 1: project one already exists")
        );
    });
}

#[test]
fn import_crossing_links_bump_both_ends_once_and_refuse_a_second_parent() {
    run(|| async {
        let store = mem_store().await;
        let mut a = file("a", 2);
        let mut b = file("b", 2);
        let crossing = link(LinkKind::ParentOf, "b-1", "a-1");
        a.links.push((4, crossing.clone()));
        b.links.push((3, crossing.clone()));
        b.links.push((4, crossing.clone()));
        let now = Timestamp::now();
        let Written::Fresh(first) = store
            .import(&ctx("mac:x", "a", 1, now), &a, &respond)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(first.skipped_links, [crossing]);
        b.links.push((5, link(LinkKind::ParentOf, "b-2", "a-1")));
        let request = ctx("mac:x", "b", 2, now);
        let bad = store.import(&request, &b, &respond).await.unwrap_err();
        assert!(
            bad.to_string()
                .contains("line 5: task already has a parent"),
            "{bad:?}"
        );
        assert_eq!(
            store.task(&"a-1".parse().unwrap()).await.unwrap().rev.get(),
            4
        );
        b.links.pop();
        let Written::Fresh(second) = store.import(&request, &b, &respond).await.unwrap() else {
            panic!()
        };
        assert_eq!(second.links, 1);
        assert_eq!(second.skipped_links, []);
        for id in ["a-1", "b-1"] {
            let id = id.parse().unwrap();
            assert_eq!(store.task(&id).await.unwrap().rev.get(), 5);
            let events = store.events(&id).await.unwrap();
            let mut last = events.iter().rev();
            // The one that was here before the file has a new place, and says so. The file's own
            // tasks have no such event: the file says where they are, not how they got there.
            if id.project.as_str() == "a" {
                let placed = last.next().unwrap();
                assert_eq!(placed.verb, EventVerb::Placed);
                let nowhere = json!({"parent": null, "rank": null});
                assert_eq!(placed.before, Some(nowhere));
                let after = json!({"parent": "b-1", "rank": null,
                    "reason": "linked under b-1", "imported": true});
                assert_eq!(placed.after, Some(after));
            }
            let linked = last.next().unwrap();
            assert_eq!(linked.verb, EventVerb::Linked);
            assert_eq!(linked.after.as_ref().unwrap()["imported"], true);
            let placed = events.iter().filter(|e| e.verb == EventVerb::Placed);
            assert_eq!(placed.count(), usize::from(id.project.as_str() == "a"));
        }
    });
}

/// A refusal that comes only after every page of the file is written (the last crossing
/// link, checked by `link`'s rules in the transaction) leaves the database as it was: no
/// project, task, note, edge or event of the file, and the other project's task untouched.
#[test]
fn import_refused_after_its_writes_leaves_nothing() {
    run(|| async {
        let store = mem_store().await;
        let now = Timestamp::now();
        let mut a = file("a", 2);
        a.links.push((4, link(LinkKind::ParentOf, "a-2", "a-1")));
        let _ = store
            .import(&ctx("mac:x", "a", 1, now), &a, &respond)
            .await
            .unwrap();
        let page = NonZeroU32::new(1000).unwrap();
        let before = store.export(page, NonZeroU64::MAX).collect().await.unwrap();
        let events_before = store.events(&"a-1".parse().unwrap()).await.unwrap();

        let mut b = file("b", 300);
        for n in 2..=300 {
            b.links
                .push((400 + n, link(LinkKind::Blocks, "b-1", &format!("b-{n}"))));
        }
        b.notes.push((
            800,
            Note {
                task: "b-1".parse().unwrap(),
                author: "mac:another".parse().unwrap(),
                kind: muster_core::NoteKind::Finding,
                body: "written, then rolled back".into(),
                created_at: now,
                source: None,
            },
        ));
        // `a-1` has a parent already: only the crossing link's own check, after the pages
        // of tasks, notes and edges, refuses the file.
        b.links.push((900, link(LinkKind::ParentOf, "b-1", "a-1")));
        let refused = store
            .import(&ctx("mac:x", "b", 2, now), &b, &respond)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, StoreError::Import { line: 900, .. }),
            "{refused:?}"
        );
        let after = store.export(page, NonZeroU64::MAX).collect().await.unwrap();
        assert_eq!(after, before);
        assert_eq!(
            store.events(&"a-1".parse().unwrap()).await.unwrap(),
            events_before
        );
        assert!(matches!(
            store.task(&"b-1".parse().unwrap()).await,
            Err(StoreError::NotFound(_))
        ));
        assert_eq!(
            store
                .events(&"b-1".parse().unwrap())
                .await
                .unwrap_or_default(),
            []
        );
    });
}

/// Edges between the file's own tasks go in by pages with no `link` check of their own, so
/// the plan's check is what refuses a second parent, as bad input naming its line, before
/// the schema's `one_parent` index would fail the page.
#[test]
fn import_refuses_a_second_parent_among_its_own_tasks_at_its_line() {
    run(|| async {
        let store = mem_store().await;
        let mut a = file("a", 3);
        a.links.push((5, link(LinkKind::ParentOf, "a-1", "a-3")));
        a.links.push((6, link(LinkKind::ParentOf, "a-2", "a-3")));
        let refused = store
            .import(&ctx("mac:x", "a", 1, Timestamp::now()), &a, &respond)
            .await
            .unwrap_err();
        assert!(
            matches!(refused, StoreError::Import { line: 6, .. }),
            "{refused:?}"
        );
        assert_eq!(refused.exit_code(), muster_core::ExitCode::BadInput);
        assert_eq!(store.projects().await.unwrap(), []);
    });
}

#[test]
fn import_overlapping_files_cannot_both_skip_the_crossing_link() {
    use core::time::Duration;

    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let direct = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let (_proxy, gate, held) = gated_store(&server).await;
        let mut a = file("a", 1);
        let mut b = file("b", 1);
        let edge = link(LinkKind::Blocks, "a-1", "b-1");
        a.links.push((3, edge.clone()));
        b.links.push((3, edge.clone()));
        let now = Timestamp::now();
        let in_flight = tokio::spawn(async move {
            held.import(&ctx("mac:x", "a", 1, now), &a, &respond)
                .await
                .unwrap()
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while gate.arrived() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("first file reached commit");
        let Written::Fresh(first) = direct
            .import(&ctx("mac:x", "b", 2, now), &b, &respond)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(first.skipped_links.as_slice(), std::slice::from_ref(&edge));
        assert_eq!(gate.forwarded(), 0);
        gate.release(4);
        let Written::Fresh(second) = in_flight.await.unwrap() else {
            panic!()
        };
        assert_eq!(gate.arrived(), 2, "first transaction retried");
        assert_eq!(second.links, 1);
        assert_eq!(second.skipped_links, []);
        assert_eq!(
            direct.links(edge.from(), NonZeroU32::MIN).await.unwrap(),
            [edge]
        );
    });
}

/// An import and a link that close a cycle together, and share no task: the file's `n-1` blocks
/// `x-2` and is blocked by `x-1`, the link is `x-3->x-4`, and `x-2->x-3` and `x-4->x-1` exist.
/// The import, held at its commit while the link commits, conflicts: its walk reached `x-3`,
/// which the link wrote. Its retry finds the cycle.
#[test]
fn import_and_a_link_cannot_close_a_cycle_together() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let direct = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let now = Timestamp::now();
        let mut x = file("x", 4);
        x.links.push((6, link(LinkKind::Blocks, "x-2", "x-3")));
        x.links.push((7, link(LinkKind::Blocks, "x-4", "x-1")));
        let _ = direct
            .import(&ctx("mac:x", "x", 1, now), &x, &respond)
            .await
            .unwrap();
        let (_proxy, gate, held) = gated_store(&server).await;
        let mut n = file("n", 1);
        n.links.push((3, link(LinkKind::Blocks, "x-1", "n-1")));
        n.links.push((4, link(LinkKind::Blocks, "n-1", "x-2")));
        let in_flight =
            tokio::spawn(
                async move { held.import(&ctx("mac:x", "n", 2, now), &n, &respond).await },
            );
        tokio::time::timeout(Duration::from_secs(10), async {
            while gate.arrived() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the import reached its commit");
        let closing = link(LinkKind::Blocks, "x-3", "x-4");
        let linked = direct
            .link(&ctx("mac:x", "link", 3, now), closing, &|_| {
                respond(&Imported::default())
            })
            .await
            .unwrap();
        assert!(matches!(linked, Written::Fresh(_)));
        assert_eq!(gate.forwarded(), 0);
        gate.release(4);
        let refused = in_flight.await.unwrap().unwrap_err();
        let StoreError::Import { line: 4, .. } = refused else {
            panic!("{refused:?}");
        };
        assert!(refused.to_string().contains("cycle"), "{refused}");
    });
}

#[test]
fn import_writes_the_links_between_its_own_tasks_in_pages() {
    run(|| async {
        let store = mem_store().await;
        let mut a = file("a", 600);
        // More than a page of one kind, and another kind beside it.
        for n in 2..=600 {
            let child = format!("a-{n}");
            a.links
                .push((601 + n, link(LinkKind::ParentOf, "a-1", &child)));
        }
        a.links
            .push((1300, link(LinkKind::RelatesTo, "a-2", "a-3")));
        let now = Timestamp::now();
        let Written::Fresh(imported) = store
            .import(&ctx("mac:x", "a", 1, now), &a, &respond)
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(imported.links, 600);
        let pages = store
            .export(NonZeroU32::new(1000).unwrap(), NonZeroU64::MAX)
            .collect()
            .await
            .unwrap();
        assert_eq!(pages.links.len(), 600);
        let root: TaskId = "a-1".parse().unwrap();
        let events = store.events(&root).await.unwrap();
        assert_eq!(events.len(), 600, "its creation and one for each child");
        assert_eq!(store.task(&root).await.unwrap().rev.get(), 4);
    });
}

/// An import is one commit that the change feed can't split: its tasks, whole, are one change
/// set of `task`'s feed, and its events one of `event`'s. A reply past the SDK's limit would
/// stop every reader of the feed at that commit, so the largest file must read back.
#[test]
fn import_at_its_limits_reads_back_from_the_feed() {
    const TASKS: u32 = 10_000;
    const NOTES: u32 = 50_000;
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let options = as_user(&server, server.musterd().unwrap());
        let store = SurrealStore::open(options.clone()).await.unwrap();

        // musterd's limits: 10,000 tasks, 60,000 history entries and 16 MiB a file.
        let mut big = file("big", TASKS);
        for (_, task) in &mut big.tasks {
            task.body = "t".repeat(100);
        }
        let now = Timestamp::now();
        for i in 0..NOTES {
            big.notes.push((
                usize::try_from(TASKS + i + 2).unwrap(),
                Note {
                    task: format!("big-{}", i % TASKS + 1).parse().unwrap(),
                    author: "mac:another".parse().unwrap(),
                    kind: muster_core::NoteKind::Finding,
                    body: "n".repeat(135),
                    created_at: now,
                    source: None,
                },
            ));
        }
        let text: usize = big
            .tasks
            .iter()
            .map(|(_, t)| serde_json::to_vec(t).unwrap().len())
            .chain(
                big.notes
                    .iter()
                    .map(|(_, n)| serde_json::to_vec(n).unwrap().len()),
            )
            .sum();
        assert!((15 << 20..16 << 20).contains(&text), "{text} bytes");
        // What this checks is the read, so a loaded test machine's slow commit mustn't fail it.
        let _ = store
            .import_within(
                &ctx("mac:x", "big", 1, now),
                &big,
                &respond,
                Duration::from_mins(2),
            )
            .await
            .unwrap();

        // Half the SDK's limit, so this leaves room. The long deadline keeps a slow test
        // machine from deciding what a size should.
        let reader = SurrealStore::open(ConnectOptions {
            max_reply: 32 << 20,
            transaction_timeout: Duration::from_secs(60),
            ..options
        })
        .await
        .unwrap();
        let paging = crate::FeedPaging::new();
        let changes = reader
            .changes_since_paged(Versionstamp::ZERO, NonZeroU32::new(1000).unwrap(), &paging)
            .await
            .unwrap();
        let sizes: Vec<usize> = changes.iter().map(|c| c.entries.len()).collect();
        assert_eq!(sizes.iter().max(), Some(&60_000), "{sizes:?}");
    });
}

/// The same for a file of nothing but runs, each with as many evidence fields as a definition
/// allows and each field as short as one can be: the most values a file of 16 MiB can hold,
/// and what the SDK writes for a value doesn't shrink with it.
#[test]
fn an_import_of_the_densest_runs_reads_back_from_the_feed() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let options = as_user(&server, server.musterd().unwrap());
        let store = SurrealStore::open(options.clone()).await.unwrap();

        let names: Vec<char> = ('a'..='z').chain('0'..='5').collect();
        let rules: serde_json::Map<_, _> = names
            .iter()
            .map(|n| (n.to_string(), json!("int")))
            .collect();
        let fields: serde_json::Map<_, _> =
            names.iter().map(|n| (n.to_string(), json!(0))).collect();
        let steps: Vec<_> = names[..16]
            .iter()
            .enumerate()
            .map(|(n, name)| {
                let next = names[..16].get(n + 1);
                json!({"name": name, "kind": "work", "evidence": rules, "next": next})
            })
            .collect();
        let at = "2026-12-13T00:00:00Z";
        let evidence: serde_json::Map<_, _> = names[..16]
            .iter()
            .map(|name| {
                let given = json!({"fields": fields, "by": "m:a", "at": at, "round": 1});
                (name.to_string(), given)
            })
            .collect();
        let rounds: serde_json::Map<_, _> = names[..16]
            .iter()
            .map(|name| (name.to_string(), json!(1)))
            .collect();
        let run = json!({"name": "p", "version": 1, "step": "p", "since": at, "round": 1,
            "rounds": rounds, "heads": [], "start": fields, "evidence": evidence,
            "authors": [], "breaches": 0});
        let size = run.to_string().len() + 300;
        let tasks = u32::try_from((16 << 20) / size).unwrap();
        let mut big = file("big", tasks);
        big.procedures.push((
            2,
            ProcedureVersion {
                project: "big".parse().unwrap(),
                version: 1,
                definition: serde_json::from_value(
                    json!({"name": "p", "start": {"evidence": rules}, "step": steps}),
                )
                .unwrap(),
                defined_by: "mac:x".parse().unwrap(),
                defined_at: Timestamp::now(),
            },
        ));
        for (_, task) in &mut big.tasks {
            task.procedure = Some(Box::new(serde_json::from_value(run.clone()).unwrap()));
        }
        let _ = store
            .import_within(
                &ctx("mac:x", "big", 1, Timestamp::now()),
                &big,
                &respond,
                Duration::from_mins(2),
            )
            .await
            .unwrap();
        let reader = SurrealStore::open(ConnectOptions {
            transaction_timeout: Duration::from_secs(60),
            ..options
        })
        .await
        .unwrap();
        let paging = crate::FeedPaging::new();
        let changes = reader
            .changes_since_paged(Versionstamp::ZERO, NonZeroU32::new(1000).unwrap(), &paging)
            .await
            .unwrap();
        let entries: usize = changes.iter().map(|c| c.entries.len()).sum();
        assert_eq!(entries, 2 * usize::try_from(tasks).unwrap());
    });
}

/// Audit of #570: the feed's contract (`BadFeed`: "except in the change feed, which skips
/// and logs it") holds for the compact feed too. One undecodable event mustn't stop the
/// notifier and keeper at its commit for the feed's 30 days.
#[test]
fn background_feed_skips_an_undecodable_event_as_the_public_feed_does() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        // An event whose id isn't a string: the public feed logs and skips it.
        server
            .sql("CREATE event:1 SET actor = 'admin', machine = 'musterd', verb = 'edited', at = time::now(); \
                  CREATE event:fine SET actor = 'admin', machine = 'musterd', verb = 'edited', at = time::now();")
            .await
            .unwrap();
        let limit = NonZeroU32::new(100).unwrap();
        let public = store
            .changes_since(Versionstamp::ZERO, limit)
            .await
            .unwrap();
        let public: Vec<_> = public
            .into_iter()
            .filter(|s| !s.entries.is_empty())
            .collect();
        assert_eq!(public.len(), 1, "{public:?}");
        let compact = store
            .changes_since_paged(Versionstamp::ZERO, limit, &crate::FeedPaging::background())
            .await;
        let compact: Vec<_> = compact
            .expect("the compact feed skips an undecodable event too")
            .into_iter()
            .filter(|s| !s.entries.is_empty())
            .collect();
        assert_eq!(compact, public);
    });
}

/// Re-audit of #570: a skipped change costs only itself. An undecodable event in the same
/// commit as a good one leaves the good one in the compact feed, as in the public feed.
#[test]
fn audit_background_feed_keeps_a_good_event_beside_a_bad_one_in_one_commit() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        server
            .sql("BEGIN; \
                  CREATE event:1 SET actor = 'admin', machine = 'musterd', verb = 'edited', at = time::now(); \
                  CREATE event:fine SET actor = 'admin', machine = 'musterd', verb = 'edited', at = time::now(); \
                  COMMIT;")
            .await
            .unwrap();
        let limit = NonZeroU32::new(100).unwrap();
        let public: Vec<_> = store
            .changes_since(Versionstamp::ZERO, limit)
            .await
            .unwrap()
            .into_iter()
            .filter(|s| !s.entries.is_empty())
            .collect();
        assert_eq!(public.len(), 1, "{public:?}");
        assert_eq!(public[0].entries.len(), 1, "{public:?}");
        let compact: Vec<_> = store
            .changes_since_paged(Versionstamp::ZERO, limit, &crate::FeedPaging::background())
            .await
            .unwrap()
            .into_iter()
            .filter(|s| !s.entries.is_empty())
            .collect();
        assert_eq!(compact, public);
    });
}

/// Re-audit of #570: the migrated prefix skips a project key that doesn't decode and keeps
/// the read and the commit's other keys, those after it too, as the compact feed does.
#[test]
fn audit_legacy_prefix_skips_an_undecodable_project_key() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate_with(
            &admin,
            &crate::schema::MIGRATIONS[..10],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        server
            .sql("CREATE event:earlier SET actor = 'admin', machine = 'musterd', verb = 'edited', at = time::now();")
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        server
            .sql(
                "CREATE background_legacy SET stamp = background_change:legacy.prefix_end - 2, \
                 changes = [], projects = ['good', 'NOT A KEY', 'also'] RETURN NONE",
            )
            .await
            .unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let sets = store
            .changes_since_paged(
                Versionstamp::ZERO,
                NonZeroU32::new(100).unwrap(),
                &crate::FeedPaging::background(),
            )
            .await
            .expect("a bad key in the prefix doesn't stop the read");
        assert!(
            sets.iter()
                .any(|set| set.projects == ["good".parse().unwrap(), "also".parse().unwrap()]),
            "{sets:?}"
        );
    });
}

/// Re-audit of #570: a commit whose only change doesn't decode still moves a follower's
/// cursor past it, so the reader doesn't read it (and log it) again at every poll.
#[test]
fn audit_background_feed_moves_past_a_commit_with_only_a_bad_change() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        server
            .sql("CREATE event:1 SET actor = 'admin', machine = 'musterd', verb = 'edited', at = time::now();")
            .await
            .unwrap();
        let limit = NonZeroU32::new(100).unwrap();
        let public = store
            .changes_since(Versionstamp::ZERO, limit)
            .await
            .unwrap();
        let bad = public
            .last()
            .expect("the public feed has the bad commit")
            .versionstamp;
        let paging = crate::FeedPaging::background();
        let compact = store
            .changes_since_paged(Versionstamp::ZERO, limit, &paging)
            .await
            .unwrap();
        assert_eq!(
            compact.last().map(|set| set.versionstamp),
            Some(bad),
            "{compact:?}"
        );
        assert_eq!(compact.last().unwrap().entries, []);
    });
}

/// Re-audit of #570: an import marker's key that doesn't decode costs only itself. The keys
/// after it stay in the commit's set, as in the migrated prefix.
#[test]
fn a_bad_key_in_an_import_marker_skips_only_itself() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        server
            .sql(
                "CREATE background_change SET projects = ['good', 'NOT A KEY', 'also'] RETURN NONE",
            )
            .await
            .unwrap();
        let sets = store
            .changes_since_paged(
                Versionstamp::ZERO,
                NonZeroU32::new(100).unwrap(),
                &crate::FeedPaging::background(),
            )
            .await
            .unwrap();
        let marked: Vec<_> = sets.iter().filter(|set| !set.projects.is_empty()).collect();
        assert_eq!(marked.len(), 1, "{sets:?}");
        assert_eq!(
            marked[0].projects,
            ["good".parse().unwrap(), "also".parse().unwrap()]
        );
    });
}

/// Re-audit of #665 (F1, GitHub #693): once the migrated prefix has expired, its empty page
/// is not the end of the feed, because the compact feed follows it. A failed compact-feed
/// span must survive the empty prefix page on the next call, so the reader reads the large
/// commits one at a time instead of failing on every retry.
#[test]
fn an_expired_migrated_prefix_keeps_a_failed_span() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate_with(
            &admin,
            &crate::schema::MIGRATIONS[..10],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        for _ in 0..3 {
            server
                .sql("CREATE event SET actor = 'admin', machine = 'musterd', verb = 'edited', at = time::now();")
                .await
                .unwrap();
        }
        let _ = migrate::migrate(&admin).await.unwrap();
        // Stands for 30 days gone by: the compact feed's own first change sets have expired, so
        // the first it still holds are stamped past the boundary.
        server
            .sql("UPDATE background_change:legacy SET prefix_end = (time::millis(time::now()) + 1500) * 65536 RETURN NONE")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1800)).await;
        let options = as_user(&server, server.musterd().unwrap());
        let store = SurrealStore::open(ConnectOptions {
            max_reply: 1 << 20,
            // Patient, so that on a loaded machine only a reply past the limit fails a call.
            transaction_timeout: Duration::from_secs(60),
            ..options
        })
        .await
        .unwrap();
        let limit = NonZeroU32::new(100).unwrap();
        let paging = crate::FeedPaging::background();
        let first = store
            .changes_since_paged(Versionstamp::ZERO, limit, &paging)
            .await
            .unwrap();
        let since = first[0].versionstamp;
        server
            .sql("DELETE background_legacy RETURN NONE")
            .await
            .unwrap();
        for _ in 0..2 {
            server
                .sql(
                    "CREATE event SET actor = 'admin', machine = 'musterd', verb = 'edited', \
                     at = time::now(), after = { text: string::repeat('m', 614400) } RETURN NONE",
                )
                .await
                .unwrap();
        }
        let mut log = Vec::new();
        for _ in 0..8 {
            let read = store.changes_since_paged(since, limit, &paging).await;
            let done = read.is_ok();
            log.push(read.map(|sets| sets.len()).map_err(|_| "failed"));
            if done {
                break;
            }
        }
        assert_eq!(
            log,
            [Err("failed"), Ok(2)],
            "first call passes the limit, retry reads both one at a time: {log:?}"
        );
        assert!(!paging.cut_short());
    });
}

/// Seeds 2,107 events whose copies are in the compact feed, 1,103 of them before migration 0017,
/// which this applies, and two records that are no event's copy. Answers the cut-off, half a
/// second past a whole one: 1,053 copies are older.
async fn seed_copies_of_both_kinds(server: &ScratchServer, admin: &Connection) -> Timestamp {
    let by_id = crate::schema::MIGRATIONS
        .iter()
        .position(|m| m.name() == "0017_background_by_time")
        .unwrap();
    let _ = migrate::migrate_with(
        admin,
        &crate::schema::MIGRATIONS[..by_id],
        migrate::MigrateOptions::default(),
    )
    .await
    .unwrap();
    let now = Timestamp::now();
    let half_second = jiff::SignedDuration::from_millis(500);
    let whole = Timestamp::from_second(
        now.checked_sub(crate::FEED_COPY_RETENTION)
            .unwrap()
            .as_second(),
    )
    .unwrap();
    let before = whole + half_second;
    let millisecond = jiff::SignedDuration::from_millis(1);
    let event = |id: &str, at: Timestamp| {
        format!(
            "CREATE event:{id} SET actor = 'admin', machine = 'musterd', verb = 'expired', \
             at = d'{at}' RETURN NONE;"
        )
    };
    let many = |from: u32, to: u32| {
        format!(
            "FOR $n IN {from}..{to} {{ CREATE type::record('event', string::concat('m', $n)) \
             SET actor = 'admin', machine = 'musterd', verb = 'expired', \
             at = d'{now}' - IF $n % 2 = 0 {{ 400d }} ELSE {{ 1d }} RETURN NONE; }};"
        )
    };
    let copies = |n: u32| {
        let [old, edge, young] = ["old", "edge", "young"].map(|id| format!("{id}{n}"));
        [
            event(&old, before - millisecond),
            event(&edge, before),
            event(&young, now),
        ]
        .concat()
    };
    server
        .sql(&format!(
            "{} {} CREATE background_change SET projects = ['one'] RETURN NONE; \
             CREATE background_change:['task', ['one', 1]] SET revision = 1 RETURN NONE;",
            copies(16),
            many(0, 1100),
        ))
        .await
        .unwrap();
    let _ = migrate::migrate(admin).await.unwrap();
    server
        .sql(&format!(
            "{} {} {}",
            copies(17),
            many(1100, 2100),
            event("whole", whole)
        ))
        .await
        .unwrap();
    before
}

/// GitHub #620: the compact feed's copy of an event older than 30 days goes, and one at the
/// cut-off or newer stays, with the event itself and every record that is no event's copy (a
/// task's pointer, an import's marker, the migration's boundary). A reader loses nothing: it
/// reads the change feed, which still holds every event it held, the old one too. An event
/// whose copy is gone is still archived. More copies than two pages, so the purge goes on past
/// a full page, and each batch it deletes is one commit with no entry to a reader.
///
/// Some copies were made before migration 0017, which put the time in a copy's id (GitHub
/// #983). The purge takes both kinds, and its pages end among each. A time in an id doesn't
/// always sort within its second, as `whole`'s doesn't against the cut-off, half a second later.
#[test]
fn the_compact_feeds_old_copies_are_purged_and_its_readers_lose_nothing() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let before = seed_copies_of_both_kinds(&server, &admin).await;
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let count = |what: &'static str| {
            let server = &server;
            async move {
                let sql = format!("RETURN count((SELECT VALUE id FROM {what}))");
                server.sql(&sql).await.unwrap()[0].as_u64().unwrap()
            }
        };
        let others = "background_change WHERE entry = NONE";
        let kept = count(others).await;
        assert!(kept >= 2, "{kept}");
        let read = || async {
            let limit = NonZeroU32::new(1000).unwrap();
            let paging = crate::FeedPaging::background();
            let mut all: Vec<ChangeSet> = Vec::new();
            loop {
                let since = all
                    .last()
                    .map_or(Versionstamp::ZERO, |set| set.versionstamp.next().unwrap());
                let sets = store.changes_since_paged(since, limit, &paging).await;
                let sets = sets.unwrap();
                if sets.is_empty() {
                    return all;
                }
                all.extend(sets);
            }
        };
        let held = read().await;
        assert_eq!(
            held.iter().map(|set| set.entries.len()).sum::<usize>(),
            2107
        );

        assert_eq!(store.purge_feed_copies(before).await.unwrap(), 1053);
        assert_eq!(count("background_change WHERE entry != NONE").await, 1054);
        let left = server
            .sql(
                "SELECT VALUE record::id(entry.id) FROM background_change \
                 WHERE entry != NONE AND !string::starts_with(record::id(entry.id), 'm'); \
                 RETURN [record::exists(background_change:['event', 'edge16']), \
                 record::exists(background_change:['event', 'edge17']), \
                 count((SELECT VALUE id FROM background_change:['event', d'0001-01-01T00:00:00Z']..['event', ..]))]",
            )
            .await
            .unwrap();
        // By id, then by time: those made before the migration keep their ids.
        assert_eq!(left[0], json!(["edge16", "young16", "edge17", "young17"]));
        assert_eq!(left[1], json!([true, false, 502]));
        assert_eq!(count(others).await, kept, "only events' copies go");
        assert_eq!(count("event").await, 2107, "every event stays");
        let after = read().await;
        assert_eq!(after[..held.len()], held, "no reader loses a commit");
        let purges = &after[held.len()..];
        assert_eq!(purges.len(), 3, "500 deleted twice, then 53: {purges:?}");
        assert!(purges.iter().all(|set| set.entries.is_empty()));
        assert_eq!(store.purge_feed_copies(before).await.unwrap(), 0);

        let old: muster_core::EventId = "m0".parse().unwrap();
        let now = Timestamp::now();
        assert_eq!(store.delete_archived_events(now, &[old]).await.unwrap(), 1);
    });
}
