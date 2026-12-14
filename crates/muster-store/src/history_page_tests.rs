//! The plans of a page of a task's history (GitHub #443): each of `show`'s four statements
//! reads its index's range from the cursor, not the task's whole history through a filter.

use muster_testkit::surreal::{ScratchServer, Storage};

use super::*;
use crate::migrate;
use crate::surreal::Connection;
use crate::surreal::tests::{as_user, raw_conn};
use crate::test_runtime::run;

/// Each statement, its index, the bounds its scan must name (the cursor's revision, and for a
/// page's whole rows its last entry's too), and whether it sorts: the notes do, since their
/// order ends in `id` as every note read's does (docs/testing.md, "Id order is asked for"),
/// and the events come in the index's order.
const PAGES: [(&str, &str, &str, &[&str], bool); 4] = [
    (
        "notes sized",
        NOTES_SIZED,
        "note_task",
        &["MoreThanEqual 3"],
        true,
    ),
    (
        "notes in page",
        NOTES_IN_PAGE,
        "note_task",
        &["MoreThanEqual 3", "LessThanEqual 6"],
        true,
    ),
    (
        "events sized",
        EVENTS_SIZED,
        "event_task",
        &["MoreThanEqual 3"],
        false,
    ),
    (
        "events in page",
        EVENTS_IN_PAGE,
        "event_task",
        &["MoreThanEqual 3", "LessThanEqual 6"],
        false,
    ),
];

/// A page of a task's notes or events is a scan of the task's range of its index from the
/// cursor (and, for the page's whole rows, to its last entry). With the cursor matched by a
/// filter alone, 4.0.1 scans from the task's first entry, so following every page of a long
/// history reads it, bodies and all, once a page; for the notes it also sorts it.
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
        for (name, sql, index, bounds, sorted) in PAGES {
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
            assert_eq!(ops.contains(&"Sort"), sorted, "{name}:\n{plan}");
            assert_eq!(ops.last(), Some(&"IndexScan"), "{name}:\n{plan}");
            let scan = plan.lines().last().unwrap_or_default();
            assert!(scan.contains(index), "{name}:\n{plan}");
            for bound in bounds {
                assert!(scan.contains(bound), "{name}: {bound}\n{plan}");
            }
        }
    });
}
