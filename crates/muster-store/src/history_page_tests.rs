//! The plans of a page of a task's history (GitHub #443): each of `show`'s four statements
//! reads its index's range from the cursor, not the task's whole history through a filter.

use muster_testkit::surreal::{ScratchServer, Storage};

use super::*;
use crate::migrate;
use crate::surreal::Connection;
use crate::surreal::tests::{as_user, raw_conn};
use crate::test_runtime::run;

/// Each statement, its index, and the bounds its scan must name: the cursor's revision, and
/// for a page's whole rows its last entry's too.
const PAGES: [(&str, &str, &str, &[&str]); 4] = [
    (
        "notes sized",
        NOTES_SIZED,
        "note_task",
        &["MoreThanEqual 3"],
    ),
    (
        "notes in page",
        NOTES_IN_PAGE,
        "note_task",
        &["MoreThanEqual 3", "LessThanEqual 6"],
    ),
    (
        "events sized",
        EVENTS_SIZED,
        "event_task",
        &["MoreThanEqual 3"],
    ),
    (
        "events in page",
        EVENTS_IN_PAGE,
        "event_task",
        &["MoreThanEqual 3", "LessThanEqual 6"],
    ),
];

/// A page of a task's notes or events is a scan of the task's range of its index from the
/// cursor (and, for the page's whole rows, to its last entry), in the index's order. With the
/// cursor matched by a filter alone, 4.0.1 scans from the task's first entry, so following
/// every page of a long history reads it, bodies and all, once a page. With `id` at the end of
/// the notes' order it also sorts what it read, for every page (GitHub #463).
#[test]
fn history_pages_are_index_range_scans_from_the_cursor() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let id: TaskId = "uwb-1".parse().unwrap();
        for (name, sql, index, bounds) in PAGES {
            let stmt = Stmt::new(sql)
                .bind(ID, task_record(&id))
                .bind(REV, 3_i64)
                .bind(SEQ, 1_i64)
                .bind(PAGE, 501_i64)
                .bind(TO_REV, 6_i64)
                .bind(TO_SEQ, 0_i64);
            let plan = conn.explain(stmt).await;
            let ops: Vec<&str> = plan
                .lines()
                .filter_map(|line| line.split_whitespace().next())
                .collect();
            assert!(!ops.contains(&"Sort"), "{name}:\n{plan}");
            assert_eq!(ops.last(), Some(&"IndexScan"), "{name}:\n{plan}");
            let scan = plan.lines().last().unwrap_or_default();
            assert!(scan.contains(index), "{name}:\n{plan}");
            for bound in bounds {
                assert!(scan.contains(bound), "{name}: {bound}\n{plan}");
            }
        }
    });
}

/// The look for a note of one source seeks `note_source` by both of its fields, so it reads one
/// entry however many tasks have a note of that source, and a task's notes are read from
/// `note_task`, never from the other.
#[test]
fn a_notes_source_is_sought_in_its_own_index() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let id: TaskId = "uwb-1".parse().unwrap();
        for (sql, seek) in [
            (
                NOTE_OF_SOURCE,
                "index: note_source, access: ['s', task:['uwb', 1]]",
            ),
            (NOTES, "index: note_task,"),
        ] {
            let stmt = Stmt::new(sql)
                .bind(ID, task_record(&id))
                .bind(SOURCE, "s".to_owned());
            let plan = conn.explain(stmt).await;
            let scan = plan.lines().last().unwrap_or_default();
            assert!(
                scan.contains("IndexScan") && scan.contains(seek),
                "{sql}:\n{plan}"
            );
        }
    });
}
