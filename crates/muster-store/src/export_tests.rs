//! The export's pages (GitHub #392): their plans, their order across pages, their bound and
//! an early stop.

use core::num::{NonZeroU32, NonZeroU64};
use core::time::Duration;
use std::collections::BTreeSet;

use jiff::Timestamp;
use muster_core::{Priority, ProjectName, TaskKind, Title};
use muster_testkit::surreal::{ScratchServer, Storage};
use serde_json::Value as Json;

use super::*;
use crate::surreal::Connection;
use crate::surreal::tests::{Raw, as_user, ctx, mem_store, raw_conn};
use crate::test_runtime::run;
use crate::{NewTask, Store, StoreError, StoredResponse, TaskPatch, migrate};

/// Three projects of 40 tasks; some tasks with two or three edges of a kind, some with three
/// notes, so a small page ends inside one task's rows.
const SEED: &str = "
    FOR $name IN ['a', 'b', 'c'] {
        LET $project = type::record('project', $name);
        CREATE $project SET name = $name;
        FOR $n IN 1..41 {
            CREATE type::record('task', [$name, $n]) SET project = $project, title = 'task',
                status = 'open', priority = 2, labels = [];
        };
        FOR $n IN 1..38 {
            LET $from = type::record('task', [$name, $n]);
            IF $n % 3 = 0 {
                RELATE $from->blocks->(type::record('task', [$name, $n + 2]));
                RELATE $from->blocks->(type::record('task', [$name, $n + 1]));
                RELATE $from->relates_to->(type::record('task', [$name, $n + 3]));
            };
            IF $n % 5 = 0 {
                RELATE $from->parent_of->(type::record('task', [$name, $n + 1]));
                RELATE $from->parent_of->(type::record('task', [$name, $n + 2]));
                RELATE $from->parent_of->(type::record('task', [$name, $n + 3]));
            };
            IF $n % 2 = 0 {
                FOR $rev IN [3, 1, 2] {
                    CREATE note SET task = $from, author = 'mac:w', kind = 'progress',
                        body = 'note', created_at = d'2026-12-13T00:00:00Z',
                        task_rev = $rev, task_seq = 0;
                };
            };
        };
    };
";

/// Each index page's statement, its index, and the reference read of its whole table in the
/// order the pages must give, its rows' task first.
const INDEX_PAGES: [(&str, &str, &str); 5] = [
    (
        BLOCKS_PAGE,
        "blocks_pair",
        "SELECT record::id(in) AS t, record::id(out) AS o FROM blocks ORDER BY in, out",
    ),
    (
        PARENT_OF_PAGE,
        "parent_pair",
        "SELECT record::id(in) AS t, record::id(out) AS o FROM parent_of ORDER BY in, out",
    ),
    (
        RELATES_TO_PAGE,
        "relates_to_pair",
        "SELECT record::id(in) AS t, record::id(out) AS o FROM relates_to ORDER BY in, out",
    ),
    (
        DUPLICATES_PAGE,
        "duplicates_pair",
        "SELECT record::id(in) AS t, record::id(out) AS o FROM duplicates ORDER BY in, out",
    ),
    (
        NOTE_PAGE,
        "note_task",
        "SELECT record::id(task) AS t, task_rev AS o FROM note ORDER BY task, task_rev",
    ),
];

fn page(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap()
}

/// A text budget no page reaches.
const ALL: NonZeroU64 = NonZeroU64::MAX;

/// The operators of a plan, top down, as `EXPLAIN` prints them.
fn operators(plan: &str) -> Vec<&str> {
    plan.lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect()
}

/// A page of rows `(task, other)`, as [`INDEX_PAGES`]' statements and references give them.
fn pairs(rows: &[Json], task: &str, other: &str) -> Vec<(TaskId, Json)> {
    rows.iter()
        .map(|row| {
            let key: (String, u32) = serde_json::from_value(row[task].clone()).unwrap();
            (task_id(key).unwrap(), row[other].clone())
        })
        .collect()
}

async fn rows(conn: &Raw, stmt: Stmt) -> Vec<Json> {
    conn.run(stmt).await.unwrap().take(0).unwrap()
}

/// Tasks: a paged range scan from the last task sent, across projects, for the sizes as for
/// the pages.
async fn task_pages_are_range_scans(conn: &Raw) {
    for (sql, (project, number)) in [TASK_PAGE, TASK_SIZES]
        .into_iter()
        .flat_map(|sql| [("", 0_i64), ("a", 17), ("b", 40)].map(|after| (sql, after)))
    {
        let stmt = Stmt::new(sql)
            .bind(AFTER_PROJECT, project.to_owned())
            .bind(AFTER_NUMBER, number)
            .bind(PAGE, 7_i64);
        let plan = conn.explain(stmt).await;
        let range = format!("[record_id: task:['{project}', {number}]>..]");
        assert_eq!(
            operators(&plan),
            ["SelectProject", "Limit", "RecordIdScan"],
            "{plan}"
        );
        assert!(plan.contains(&range), "{range}\n{plan}");
    }
    let want: Vec<Json> = rows(
        conn,
        Stmt::new("SELECT VALUE record::id(id) FROM task ORDER BY id"),
    )
    .await;
    for size in [1_i64, 7, 40, 1000] {
        let (mut got, mut after) = (Vec::new(), (String::new(), 0_i64));
        loop {
            let stmt = Stmt::new(TASK_PAGE)
                .bind(AFTER_PROJECT, after.0.clone())
                .bind(AFTER_NUMBER, after.1)
                .bind(PAGE, size);
            let keys: Vec<(String, i64)> = rows(conn, stmt)
                .await
                .iter()
                .map(|row| serde_json::from_value(row["key"].clone()).unwrap())
                .collect();
            let full = i64::try_from(keys.len()).unwrap() == size;
            if let Some(last) = keys.last() {
                after = last.clone();
            }
            got.extend(keys.into_iter().map(|k| serde_json::json!([k.0, k.1])));
            if !full {
                break;
            }
        }
        assert_eq!(got, want, "tasks, page {size}");
    }
}

#[test]
fn export_pages_are_ordered_index_and_range_scans() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        server.sql(SEED).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);

        task_pages_are_range_scans(&conn).await;

        // Edges and notes: an ordered index scan from the last task sent, with its rows
        // already sent skipped.
        for (sql, index) in INDEX_PAGES
            .map(|(sql, index, _)| (sql, index))
            .into_iter()
            .chain([(NOTE_SIZES, "note_task")])
        {
            let mut cursor = Cursor::start(None);
            cursor.after(&[&task_id(("a".to_owned(), 9)).unwrap()]);
            cursor.after(&[&task_id(("a".to_owned(), 9)).unwrap()]);
            assert_eq!(cursor.skip, 2);
            let plan = conn.explain(cursor.bind(Stmt::new(sql), page(5))).await;
            assert_eq!(operators(&plan), ["SelectProject", "IndexScan"], "{plan}");
            for part in [
                format!("index: {index}"),
                "access: >=task:['a', 9]".to_owned(),
                "direction: Forward".to_owned(),
                "limit: $page".to_owned(),
                "offset: $skip".to_owned(),
            ] {
                assert!(plan.contains(&part), "{part}\n{plan}");
            }
        }
        // One project's edges: the same scan in the same order, filtered.
        for ((_, everywhere, in_project), (sql, index, _)) in LINK_PAGES.iter().zip(INDEX_PAGES) {
            assert_eq!(*everywhere, sql);
            let stmt = Stmt::new(in_project).bind(PROJECT, "b".to_owned());
            let plan = conn.explain(Cursor::start(None).bind(stmt, page(5))).await;
            assert!(!operators(&plan).contains(&"Sort"), "{plan}");
            for part in [format!("index: {index}"), "direction: Forward".to_owned()] {
                assert!(plan.contains(&part), "{part}\n{plan}");
            }
        }
        for (sql, index, reference) in INDEX_PAGES {
            let want = pairs(&rows(&conn, Stmt::new(reference)).await, "t", "o");
            let (task, other) = if sql == NOTE_PAGE {
                ("task_key", "task_rev")
            } else {
                ("from_key", "to_key")
            };
            for size in [1, 2, 3, 1000] {
                let mut cursor = Cursor::start(None);
                let mut got = Vec::new();
                loop {
                    let found = rows(&conn, cursor.bind(Stmt::new(sql), page(size))).await;
                    let found = pairs(&found, task, other);
                    cursor.after(&found.iter().map(|(t, _)| t).collect::<Vec<_>>());
                    let full = more(found.len(), page(size));
                    got.extend(found);
                    if !full {
                        break;
                    }
                }
                assert_eq!(got, want, "{index}, page {size}");
            }
        }
    });
}

/// 4.0.1 reads these indexes in order with or without an `ORDER BY`, with one plan either way,
/// so neither the plan test nor the rows can see the clause go: the statements' text pins it
/// (GitHub #421).
#[test]
fn export_index_pages_name_their_order() {
    for sql in INDEX_PAGES
        .map(|(sql, _, _)| sql)
        .into_iter()
        .chain([NOTE_SIZES])
        .chain(LINK_PAGES.map(|(_, _, in_project)| in_project))
    {
        let order = if sql == NOTE_PAGE || sql == NOTE_SIZES {
            " ORDER BY task, task_rev, task_seq LIMIT "
        } else {
            " ORDER BY in, out LIMIT "
        };
        assert!(sql.contains(order), "{sql}");
    }
}

fn rsp<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: Vec::new(),
    }
}

/// A store with one project and five tasks: with a page of one, seven pages, more than the
/// reader's channel holds.
async fn five_tasks() -> SurrealStore {
    let store = mem_store().await;
    seed_five(&store).await;
    store
}

/// One project, `uwb`, and five tasks in it.
async fn seed_five(store: &SurrealStore) {
    let now: Timestamp = "2026-12-13T10:00:00Z".parse().unwrap();
    let _ = store
        .create_project(
            &ctx("mac:orch", "p", 1, now),
            "uwb".parse().unwrap(),
            ProjectName::new("UWB").unwrap(),
            &rsp,
        )
        .await
        .unwrap();
    for n in 0..5_u8 {
        let task = NewTask {
            project: "uwb".parse().unwrap(),
            title: Title::new("A task").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let _ = store
            .create_task(&ctx("mac:orch", &format!("t{n}"), n + 2, now), task, &rsp)
            .await
            .unwrap();
    }
}

fn uwb(n: u32) -> TaskId {
    task_id(("uwb".to_owned(), n)).unwrap()
}

/// Writes made while an export is held between its pages: a task created after the last, a
/// claim and a renewal of the last task, an edge and a note. None waits for the export, and
/// none is in it: the export is the snapshot of its `begin`, read before the writes, page
/// after page.
///
/// No clock times the writes, which on a loaded machine are slow for their own reasons
/// (GitHub #481). Nothing reads the export while they are made, so it can't end before its
/// minute's bound. A write that waited for it would miss its own deadline and
/// fail, or, waiting outside that deadline, get through only once the bound had ended the
/// export, whose remaining pages would then be an error.
async fn writes_between_pages_are_invisible(store: &SurrealStore) {
    seed_five(store).await;
    let before = export_within(store, page(1000), ALL, Duration::from_mins(1))
        .await
        .unwrap();
    assert_eq!(before.tasks.len(), 5);

    let (out, mut pages) = ExportPages::channel();
    let reading = tokio::spawn(read_into(
        store,
        ExportScope::WHOLE,
        page(1),
        ALL,
        Duration::from_mins(1),
        out,
    ));
    let mut got = Vec::new();
    for _ in 0..2 {
        got.push(pages.next().await.unwrap().unwrap());
    }
    assert!(matches!(got[1], ExportPage::Tasks(ref t) if t[0].id == uwb(1)));

    // The export is held: its reader has the projects and the first task, and the channel
    // takes two pages more. The fifth task, the edges and the notes are read after this.
    let now: Timestamp = "2026-12-13T10:01:00Z".parse().unwrap();
    let task = NewTask {
        project: "uwb".parse().unwrap(),
        title: Title::new("Written during the export").unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    };
    let _ = store
        .create_task(&ctx("mac:orch", "during-1", 40, now), task, &rsp)
        .await
        .unwrap();
    let crate::Written::Fresh(granted) = store
        .claim(
            &ctx("mac:w1", "during-2", 41, now),
            crate::ClaimRequest {
                target: crate::ClaimTarget::Task(uwb(5)),
                lease: "10m".parse().unwrap(),
            },
            &rsp,
        )
        .await
        .unwrap()
    else {
        panic!("a fresh claim");
    };
    let _ = store
        .renew(
            &ctx("mac:w1", "during-3", 42, now),
            &uwb(5),
            &granted.token,
            "20m".parse().unwrap(),
            &rsp,
        )
        .await
        .unwrap();
    let link = Link::new(LinkKind::Blocks, uwb(1), uwb(2)).unwrap();
    let _ = store
        .link(&ctx("mac:orch", "during-4", 43, now), link, &rsp)
        .await
        .unwrap();
    let _ = store
        .add_note(
            &ctx("mac:orch", "during-5", 44, now),
            &uwb(4),
            muster_core::NoteKind::Progress,
            "written during the export".to_owned(),
            None,
            &rsp,
        )
        .await
        .unwrap();

    while let Some(page) = pages.next().await {
        got.push(page.expect("the export outlives the writes: none waited for it to end"));
    }
    reading.await.unwrap();
    // The pages read after the writes: the fifth task's at least, so the race happened.
    assert!(got.len() >= 6, "{got:?}");
    let during = ExportPages::ready(got.into_iter().map(Ok).collect())
        .collect()
        .await
        .unwrap();
    assert_eq!(
        during, before,
        "an export sees no write made after its begin"
    );

    // A new export sees them all.
    let after = export_within(store, page(1), ALL, Duration::from_mins(1))
        .await
        .unwrap();
    assert_eq!(after.tasks.len(), 6);
    assert!(after.tasks[4].claim().is_some());
    assert_eq!(after.links.len(), 1);
    assert_eq!(after.notes.len(), 1);
}

/// Writes made after records were sized and before their pages are read (GitHub #444): with
/// a budget of one character every page holds one record, and the sizes run ahead of the
/// pages, since one statement sizes many. A task that grows and a note added among notes
/// already sized change neither the pages nor their records: the sizes and the records are
/// read in the export's one snapshot.
async fn writes_between_sizes_and_pages_are_invisible(store: &SurrealStore) {
    seed_five(store).await;
    let now: Timestamp = "2026-12-13T10:00:30Z".parse().unwrap();
    for (n, task) in [1, 1, 2, 2, 3, 3, 4, 4, 5, 5].into_iter().enumerate() {
        let key = format!("note-{n}");
        let _ = store
            .add_note(
                &ctx("mac:orch", &key, 10 + u8::try_from(n).unwrap(), now),
                &uwb(task),
                muster_core::NoteKind::Progress,
                format!("note {n}"),
                None,
                &rsp,
            )
            .await
            .unwrap();
    }
    let before = export_within(store, page(1000), ALL, Duration::from_mins(1))
        .await
        .unwrap();
    assert_eq!((before.tasks.len(), before.notes.len()), (5, 10));

    let (out, mut pages) = ExportPages::channel();
    let one = NonZeroU64::MIN;
    let reading = tokio::spawn(read_into(
        store,
        ExportScope::WHOLE,
        page(1000),
        one,
        Duration::from_mins(1),
        out,
    ));
    let mut got = Vec::new();
    for _ in 0..2 {
        got.push(pages.next().await.unwrap().unwrap());
    }
    assert!(matches!(got[1], ExportPage::Tasks(ref t) if t[0].id == uwb(1)));

    // Every task is sized; the channel holds two pages, so the fifth task's is read later.
    let now: Timestamp = "2026-12-13T10:01:00Z".parse().unwrap();
    let grown = TaskPatch {
        body: Some("grown ".repeat(1000)),
        ..TaskPatch::default()
    };
    let _ = store
        .edit_task(
            &ctx("mac:orch", "during-1", 40, now),
            &uwb(5),
            grown,
            muster_core::EditGuard::Force,
            &rsp,
        )
        .await
        .unwrap();
    loop {
        let next = pages.next().await.unwrap().unwrap();
        let notes = matches!(next, ExportPage::Notes(_));
        got.push(next);
        if notes {
            break;
        }
    }
    // Every note is sized; the fourth task's third note would come before the fifth task's.
    let _ = store
        .add_note(
            &ctx("mac:orch", "during-2", 41, now),
            &uwb(4),
            muster_core::NoteKind::Progress,
            "written during the export".to_owned(),
            None,
            &rsp,
        )
        .await
        .unwrap();
    while let Some(page) = pages.next().await {
        got.push(page.unwrap());
    }
    reading.await.unwrap();
    for page in &got {
        match page {
            ExportPage::Tasks(t) => assert_eq!(t.len(), 1, "{page:?}"),
            ExportPage::Notes(n) => assert_eq!(n.len(), 1, "{page:?}"),
            ExportPage::Projects(_) | ExportPage::Procedure(_) | ExportPage::Links(_) => {}
        }
    }
    let during = ExportPages::ready(got.into_iter().map(Ok).collect())
        .collect()
        .await
        .unwrap();
    assert_eq!(
        during, before,
        "an export sees no write made after its begin"
    );

    // A new export sees both.
    let after = export_within(store, page(1000), one, Duration::from_mins(1))
        .await
        .unwrap();
    assert_eq!(after.tasks[4].body.len(), 6000);
    assert_eq!(after.notes.len(), 11);
    assert_eq!(after.notes[8].body, "written during the export");
}

#[test]
fn writes_between_sizes_and_pages_are_invisible_on_mem() {
    run(|| async {
        writes_between_sizes_and_pages_are_invisible(&mem_store().await).await;
    });
}

#[test]
fn writes_between_pages_are_invisible_on_mem() {
    run(|| async {
        writes_between_pages_are_invisible(&mem_store().await).await;
    });
}

#[test]
fn writes_between_pages_are_invisible_on_a_server() {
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
        writes_between_pages_are_invisible(&store).await;
    });
}

#[test]
fn writes_between_sizes_and_pages_are_invisible_on_a_server() {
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
        writes_between_sizes_and_pages_are_invisible(&store).await;
    });
}

#[test]
fn an_export_held_past_its_bound_ends_unavailable() {
    run(|| async {
        let store = five_tasks().await;
        assert_eq!(
            export_within(&store, page(1), ALL, Duration::from_mins(1))
                .await
                .unwrap()
                .tasks
                .len(),
            5
        );

        // A reader that doesn't read holds the export at its third page, past its bound.
        let (out, pages) = ExportPages::channel();
        let reading = tokio::spawn(read_into(
            &store,
            ExportScope::WHOLE,
            page(1),
            ALL,
            Duration::from_millis(300),
            out,
        ));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let err = pages.collect().await.unwrap_err();
        assert!(matches!(err, StoreError::Unavailable(_)), "{err:?}");
        reading.await.unwrap();
    });
}

#[test]
fn a_dropped_export_stops_reading() {
    run(|| async {
        let store = five_tasks().await;
        let (out, mut pages) = ExportPages::channel();
        let reading = tokio::spawn(read_into(
            &store,
            ExportScope::WHOLE,
            page(1),
            ALL,
            Duration::from_mins(5),
            out,
        ));
        assert!(matches!(
            pages.next().await,
            Some(Ok(ExportPage::Projects(_)))
        ));
        drop(pages);
        tokio::time::timeout(Duration::from_secs(5), reading)
            .await
            .expect("the export stops once its reader has gone")
            .unwrap();
    });
}

/// A statement sizes few records at first and after large ones, more after small ones, and
/// never more than the page has room for; none once the page is full or the records end.
#[test]
fn a_size_read_takes_more_records_after_small_ones() {
    let limits = Limits {
        page: page(1000),
        bytes: NonZeroU64::new(10_000).unwrap(),
    };
    let mut sizes = Sizes::new(limits);
    let ask = |sizes: &Sizes| sizes.wants().map(NonZeroU32::get);
    let add = |sizes: &mut Sizes, records: u32, size: u64| {
        let asked = sizes.wants().unwrap();
        sizes.add((0..records).map(|_| size), asked);
    };
    assert_eq!(ask(&sizes), Some(SIZE_LARGE));
    add(&mut sizes, 100, 1);
    assert_eq!(ask(&sizes), Some(SIZE_SMALL));
    add(&mut sizes, 500, 1);
    // 600 held: the page has room for 400.
    assert_eq!(ask(&sizes), Some(400));
    add(&mut sizes, 400, 1);
    assert_eq!(ask(&sizes), None, "a page's count");
    assert_eq!(sizes.next_page().map(NonZeroU32::get), Some(1000));

    add(&mut sizes, 500, 100);
    assert_eq!(ask(&sizes), None, "a page's text");
    assert_eq!(sizes.next_page().map(NonZeroU32::get), Some(100));
    // The last read held five pages of text: the next one is small again.
    while sizes.next_page().is_some() {}
    assert_eq!(ask(&sizes), Some(SIZE_LARGE));
    add(&mut sizes, 99, 1);
    assert_eq!(ask(&sizes), None, "the last record");
}

/// A note's size as [`NOTE_SIZES`] reads it is [`Note::text_len`]: characters, not UTF-8 bytes
/// or UTF-16 units, for two-, three- and four-byte characters and combining marks alike
/// (GitHub #444). A page cut by one and checked by the other would be cut wrongly.
#[test]
fn a_notes_size_in_surrealql_is_its_text_len() {
    run(|| async {
        let store = mem_store().await;
        seed_five(&store).await;
        let bodies = [
            String::new(),
            "plain".to_owned(),
            "é ü ñ ß".to_owned(),
            "✓ → 日本語".to_owned(),
            "😀🎉 𝄞".to_owned(),
            "e\u{301}a\u{308}".to_owned(),
            "ü".repeat(5000),
        ];
        let now: Timestamp = "2026-12-13T10:00:30Z".parse().unwrap();
        for (n, body) in bodies.iter().enumerate() {
            let _ = store
                .add_note(
                    &ctx(
                        "mac:orch",
                        &format!("note-{n}"),
                        10 + u8::try_from(n).unwrap(),
                        now,
                    ),
                    &uwb(1),
                    muster_core::NoteKind::Progress,
                    body.clone(),
                    None,
                    &rsp,
                )
                .await
                .unwrap();
        }
        let notes = export_within(&store, page(1000), ALL, Duration::from_mins(1))
            .await
            .unwrap()
            .notes;
        let want: Vec<u64> = notes.iter().map(Note::text_len).collect();
        assert_eq!(want, [0, 5, 7, 7, 4, 4, 5000]);
        let got: Vec<u64> = rows(
            &crate::surreal::tests::raw(&store),
            Cursor::start(None).bind(Stmt::new(NOTE_SIZES), page(1000)),
        )
        .await
        .into_iter()
        .map(|row| serde_json::from_value(row["size"].clone()).unwrap())
        .collect();
        assert_eq!(got, want);
    });
}

/// At `musterd`'s budget of 4 MiB, a record of 4 MiB ends its page, with the records before
/// it, and the next page starts after it; a page never comes out empty (GitHub #444).
#[test]
fn a_record_of_the_whole_budget_ends_its_page() {
    run(|| async {
        let store = mem_store().await;
        seed_five(&store).await;
        let budget = NonZeroU64::new(4 << 20).unwrap();
        // Written as they are stored: a write through the store this large passes the
        // call's deadline in a debug build.
        let big = Param::new("big");
        let _ = crate::surreal::tests::raw(&store)
            .run(
                Stmt::new(
                    "UPDATE task:['uwb', 3] SET body = $big;
                    FOR $at IN [[1, 'a'], [2, $big], [3, 'b'], [4, 'c']] {
                        CREATE note SET task = task:['uwb', 1], author = 'mac:w',
                            kind = 'progress', body = $at[1],
                            created_at = d'2026-12-13T00:00:00Z', task_rev = $at[0],
                            task_seq = 0;
                    };",
                )
                .bind(big, "x".repeat(4 << 20)),
            )
            .await
            .unwrap()
            .check()
            .unwrap();
        let (out, mut pages) = ExportPages::channel();
        let reading = tokio::spawn(read_into(
            &store,
            ExportScope::WHOLE,
            page(1000),
            budget,
            Duration::from_mins(1),
            out,
        ));
        let (mut tasks, mut notes): (Vec<Vec<u32>>, Vec<Vec<u64>>) = (Vec::new(), Vec::new());
        while let Some(next) = pages.next().await {
            match next.unwrap() {
                ExportPage::Tasks(t) => tasks.push(t.iter().map(|t| t.id.number.get()).collect()),
                ExportPage::Notes(n) => notes.push(n.iter().map(Note::text_len).collect()),
                ExportPage::Projects(_) | ExportPage::Procedure(_) | ExportPage::Links(_) => {}
            }
        }
        reading.await.unwrap();
        assert_eq!(tasks, [vec![1, 2, 3], vec![4, 5]]);
        assert_eq!(notes, [vec![1, 4 << 20], vec![1, 1]]);
    });
}
