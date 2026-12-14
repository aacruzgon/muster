//! Round trips through a migrated 4.0.1 server as the database editor.

use core::num::{NonZeroU32, NonZeroU64};
use core::time::Duration;

use jiff::Timestamp;
use muster_core::{ProjectName, TaskNumber, Versionstamp};
use muster_testkit::surreal::{ScratchServer, Storage};

use super::*;
use crate::surreal::tests::{as_user, ctx, mem_store};
use crate::test_runtime::run;
use crate::{ConnectOptions, Connection, Store, StoredResponse, SurrealStore, Written, migrate};

fn file(key: &str, count: u32) -> ImportFile {
    let now = Timestamp::now();
    let project = Project {
        key: key.parse().unwrap(),
        name: ProjectName::new("Example").unwrap(),
        repos: vec![],
        next_number: TaskNumber::new((count + 1).try_into().unwrap()),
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
            let last = events.last().unwrap();
            assert_eq!(last.verb, EventVerb::Linked);
            assert_eq!(last.after.as_ref().unwrap()["imported"], true);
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
    use muster_testkit::proxy::{FaultProxy, Request};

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
        let (proxy, gate) = FaultProxy::start_gated(server.addr(), Request::surreal_rpc("commit"))
            .await
            .unwrap();
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        let held = SurrealStore::open(options).await.unwrap();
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
    const NOTES: u32 = 20_000;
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

        // musterd's limits: 10,000 tasks, 30,000 history entries and 16 MiB a file.
        let mut big = file("big", TASKS);
        for (_, task) in &mut big.tasks {
            task.body = "t".repeat(800);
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
        let _ = store
            .import(&ctx("mac:x", "big", 1, now), &big, &respond)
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
        assert_eq!(sizes.iter().max(), Some(&30_000), "{sizes:?}");
    });
}
