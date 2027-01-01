//! Exercise the store's own query literals and bindings on both sides of migration 0002.

use muster_testkit::surreal::{ScratchServer, Storage};
use serde_json::Value as Json;
use surrealdb::types::Datetime;

use super::*;
use crate::claim::{CANDIDATES_EVERYWHERE, CANDIDATES_IN_PROJECT, DUE, HELD};
use crate::migrate::{self, MigrateOptions};
use crate::schema::MIGRATIONS;
use crate::surreal::Connection;
use crate::surreal::tests::{Raw, as_user, raw_conn};
use crate::test_runtime::run;

const SEED: &str = "
    FOR $name IN ['first', 'second'] {
        LET $project = type::record('project', $name);
        CREATE $project SET name = $name;
        FOR $n IN 1..33 {
            LET $id = type::record('task', [$name, $n]);
            LET $status = IF $n % 4 = 0 { 'open' }
                ELSE IF $n % 4 = 1 { 'in_progress' }
                ELSE IF $n % 4 = 2 { 'blocked' }
                ELSE { 'closed' };
            LET $claim = IF $status = 'in_progress' {
                {
                    agent: 'mac:worker',
                    token: string::repeat('a', 64),
                    epoch: 1,
                    claimed_at: d'2026-12-09T00:00:00Z',
                    lease_until: IF $n % 8 = 1 { d'2026-12-09T00:15:00Z' }
                        ELSE { d'2026-12-09T00:30:00Z' }
                }
            } ELSE { NONE };
            CREATE $id SET project = $project, title = 'test task', status = $status,
                priority = $n % 5, labels = IF $n % 3 = 0 { [] } ELSE { ['x'] },
                claim = $claim;
        };
    };
";

const SEED_CANDIDATES: &str = "
    FOR $name IN ['first', 'second', 'third'] {
        LET $project = type::record('project', $name);
        CREATE $project SET name = $name;
        FOR $n IN 1..57 {
            LET $id = type::record('task', [$name, $n]);
            LET $claim = IF $n > 36 AND $n % 4 = 0 {
                {
                    agent: 'mac:worker', token: string::repeat('a', 64), epoch: 1,
                    claimed_at: d'2026-12-09T00:00:00Z', lease_until: d'2026-12-09T00:30:00Z'
                }
            } ELSE { NONE };
            CREATE $id SET project = $project, title = 'test task', priority = $n % 3,
                status = IF $claim = NONE { 'open' } ELSE { 'in_progress' }, claim = $claim,
                claim_epoch = IF $claim = NONE { 0 } ELSE { 1 },
                kind = IF $n = 37 { 'epic' } ELSE { 'task' },
                labels = IF $n % 4 = 0 { ['x', 'y'] } ELSE IF $n % 4 = 1 { ['x'] }
                    ELSE IF $n % 4 = 2 { ['y'] } ELSE { [] },
                defer_until = IF $n IN [37, 38] { d'2026-12-10T00:00:00Z' }
                    ELSE IF $n = 39 { d'2026-12-08T00:00:00Z' } ELSE { NONE };
        };
        LET $epic = type::record('task', [$name, 37]);
        LET $parented = type::record('task', [$name, 40]);
        LET $blocker = type::record('task', [$name, 41]);
        LET $blocked = type::record('task', [$name, 44]);
        LET $closed_blocker = type::record('task', [$name, 1]);
        RELATE $epic->parent_of->$parented;
        RELATE $blocker->blocks->$blocked;
        RELATE $closed_blocker->blocks->$blocked;
        -- An open task with both, so each status's page has graph fields to read.
        LET $open_child = type::record('task', [$name, 45]);
        RELATE $epic->parent_of->$open_child;
        RELATE $blocker->blocks->$open_child;
    };
";

// Commit these updates separately so the closed tasks were previously visible as open.
const CLOSE_OLD_TASKS: &str = "
    FOR $name IN ['first', 'second', 'third'] {
        FOR $n IN 1..37 {
            LET $id = type::record('task', [$name, $n]);
            UPDATE ONLY $id SET status = 'closed', outcome = 'done', report = 'done', rev = 2;
        };
    };
";

const READY_WITH_IN: &str = concat!(
    "SELECT *, ",
    crate::procedure::procedure_fields!(),
    "record::id(id) AS key, ",
    text_len!(),
    " AS size, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    OMIT ",
    crate::procedure::large_fields!(),
    " FROM task WHERE project = $project AND status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    AND (defer_until = NONE OR defer_until <= $now) \
    ORDER BY priority, created_at, id LIMIT $page START $start"
);
const CANDIDATES_WITH_IN: &str = concat!(
    "SELECT *, ",
    crate::procedure::procedure_fields!(),
    "record::id(id) AS key, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    OMIT ",
    crate::procedure::large_fields!(),
    " FROM task WHERE project = $project AND status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    ORDER BY priority, created_at, id LIMIT $page START $start"
);
// The everywhere queries before GitHub #102: every live task of every project, sorted.
const READY_EVERYWHERE_WITH_IN: &str = concat!(
    "SELECT *, ",
    crate::procedure::procedure_fields!(),
    "record::id(id) AS key, ",
    text_len!(),
    " AS size, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    OMIT ",
    crate::procedure::large_fields!(),
    " FROM task WHERE status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    AND (defer_until = NONE OR defer_until <= $now) \
    ORDER BY priority, created_at, id LIMIT $page START $start"
);
const CANDIDATES_EVERYWHERE_WITH_IN: &str = concat!(
    "SELECT *, ",
    crate::procedure::procedure_fields!(),
    "record::id(id) AS key, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    OMIT ",
    crate::procedure::large_fields!(),
    " FROM task WHERE status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    ORDER BY priority, created_at, id LIMIT $page START $start"
);
// What each range of the everywhere queries seeks from [`mid_cursor`], in the queries' order.
const RANGES: [&[&str]; 4] = [
    &["index: task_status_first, access: ['open', 2] MoreThanEqual d'1970-01-01T00:00:00Z'"],
    &["index: task_status_first, access: ['open'] MoreThan 2,"],
    &["index: task_status_first, access: ['in_progress', 2] MoreThanEqual d'1970-01-01T00:00:00Z'"],
    &["index: task_status_first, access: ['in_progress'] MoreThan 2,"],
];

/// Before every candidate of priority 2, after every one above it.
fn mid_cursor() -> LiveCursor {
    LiveCursor {
        priority: 2,
        ..LiveCursor::start().unwrap()
    }
}

/// The `(SELECT ...)` subqueries of `sql`, in order, found by matching parentheses.
fn subqueries(sql: &'static str) -> Vec<&'static str> {
    sql.match_indices("(SELECT ")
        .map(|(at, _)| {
            let mut depth = 0_usize;
            for (i, c) in sql[at..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            return &sql[at + 1..at + i];
                        }
                    }
                    _ => {}
                }
            }
            panic!("unbalanced: {sql}")
        })
        .collect()
}

/// The ranges the everywhere queries merge, taken from the store's own queries, each with its
/// place in [`RANGES`].
fn live_ranges() -> Vec<(&'static str, &'static str, usize)> {
    let mut ranges = Vec::new();
    for (name, sql) in [
        ("ready everywhere", READY_EVERYWHERE),
        ("claim everywhere", CANDIDATES_EVERYWHERE),
    ] {
        let found = subqueries(sql);
        assert_eq!(found.len(), RANGES.len(), "{name}: {sql}");
        ranges.extend(found.into_iter().enumerate().map(|(n, sql)| (name, sql, n)));
    }
    ranges
}

struct Case {
    name: &'static str,
    stmt: Stmt,
    rows: usize,
    // Empty where this test doesn't check the plan: the queries that read every status (and so
    // the whole table), and the everywhere queries, whose plan shows their merge and not the
    // ranges inside it (`live_ranges` are cases of their own).
    index_accesses: &'static [&'static str],
}

fn candidate_page(
    sql: &'static str,
    project: &RecordId,
    now: Datetime,
    labels: &[String],
    start: i64,
) -> Stmt {
    Stmt::new(sql)
        .bind(PROJECT, project.clone())
        .bind(NOW, now)
        .bind(LABELS, labels.to_vec())
        .bind(PAGE, 3_i64)
        .bind(START, start)
}

/// The page of three after `cursor`, of an everywhere query or of one of its ranges.
fn everywhere_page(
    sql: &'static str,
    cursor: &LiveCursor,
    now: Datetime,
    labels: &[String],
) -> Stmt {
    cursor
        .bind(Stmt::new(sql))
        .bind(NOW, now)
        .bind(LABELS, labels.to_vec())
        .bind(PAGE, 3_i64)
}

/// Every candidate in order, by a sorted read of every live task: what the everywhere queries'
/// pages must add up to.
async fn sorted_candidates(
    conn: &Raw,
    old_sql: &'static str,
    now: Datetime,
    labels: &[String],
) -> Vec<Json> {
    let stmt = Stmt::new(old_sql)
        .bind(NOW, now)
        .bind(LABELS, labels.to_vec())
        .bind(PAGE, 100_000_i64)
        .bind(START, 0_i64);
    select_rows(conn, stmt).await
}

/// The cursor of the page that starts at `sorted[start]`.
fn cursor_at(sorted: &[Json], start: usize) -> LiveCursor {
    match start.checked_sub(1) {
        Some(before) => LiveCursor::after(&sorted[before]).unwrap(),
        None => LiveCursor::start().unwrap(),
    }
}

/// The three rows of `sorted` from `start` on, or as many as are left.
fn three(sorted: &[Json], start: usize) -> &[Json] {
    &sorted[start..sorted.len().min(start + 3)]
}

/// What `tasks` reads across projects: every status in one query, then one query per status.
/// The cases of the `tasks` queries across projects, in the projection `rows`: both read the
/// same rows by the same plan.
fn everywhere_cases(labels: &[String], all: usize, rows: Rows) -> Vec<Case> {
    let bind = |stmt: Stmt| {
        stmt.bind(LABELS, labels.to_vec())
            .bind(CLAIMED_BY, Option::<String>::None)
            .bind(AFTER, Option::<RecordId>::None)
            .bind(PAGE, i64::from(u32::MAX))
    };
    let mut cases = vec![Case {
        name: "tasks everywhere",
        stmt: bind(everywhere_stmts(&[], rows).remove(0)),
        rows: all * 2,
        index_accesses: &[],
    }];
    // The seed's status is `n % 4`: 0 open, 1 in_progress, 2 blocked, 3 closed; `x` is on
    // every task but the multiples of 3.
    for (status, remainder, access) in [
        ("open", 0, &["index: task_status_first, access: ['open']"]),
        (
            "in_progress",
            1,
            &["index: task_status_first, access: ['in_progress']"],
        ),
        (
            "blocked",
            2,
            &["index: task_status_first, access: ['blocked']"],
        ),
        (
            "closed",
            3,
            &["index: task_status_first, access: ['closed']"],
        ),
    ] {
        let per_project = (1..=32)
            .filter(|n| n % 4 == remainder && (labels.is_empty() || n % 3 != 0))
            .count();
        cases.push(Case {
            name: "tasks everywhere with a status",
            stmt: bind(everywhere_stmts(&[status.to_owned()], rows).remove(0)),
            rows: per_project * 2,
            index_accesses: access,
        });
        // A page from a cursor still seeks the status's prefix: from `first-16`, `first`
        // has at least three tasks of each status left, with `x` or without it.
        cases.push(Case {
            name: "tasks everywhere with a status, a cursor and a limit",
            stmt: everywhere_stmts(&[status.to_owned()], rows)
                .remove(0)
                .bind(LABELS, labels.to_vec())
                .bind(CLAIMED_BY, Option::<String>::None)
                .bind(AFTER, Some(task_record(&"first-16".parse().unwrap())))
                .bind(PAGE, 3_i64),
            rows: 3,
            index_accesses: access,
        });
    }
    cases
}

fn cases() -> Vec<Case> {
    const READY_STATUSES: &[&str] = &["open", "in_progress"];
    const PROJECT_LIVE: &[&str] = &[
        "index: task_status, access: [project:first, 'open']",
        "index: task_status, access: [project:first, 'in_progress']",
    ];
    const ALL_HELD: &[&str] = &["index: task_status_first, access: ['in_progress']"];
    let project = RecordId::new("project", "first");
    let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
    let mut cases = Vec::new();
    for (labels, all, ready) in [(vec![], 32, 16), (vec!["x".to_owned()], 22, 12)] {
        for (name, sql, index_accesses) in [
            ("ready in project", READY_IN_PROJECT, PROJECT_LIVE),
            ("claim in project", CANDIDATES_IN_PROJECT, PROJECT_LIVE),
        ] {
            for start in [0_i64, 3, 6, 100] {
                cases.push(Case {
                    name,
                    stmt: candidate_page(sql, &project, now, &labels, start),
                    rows: if start == 100 { 0 } else { 3 },
                    index_accesses,
                });
            }
        }
        for (name, sql) in [
            ("ready everywhere", READY_EVERYWHERE),
            ("claim everywhere", CANDIDATES_EVERYWHERE),
        ] {
            for cursor in [LiveCursor::start().unwrap(), mid_cursor()] {
                cases.push(Case {
                    name,
                    stmt: everywhere_page(sql, &cursor, now, &labels),
                    rows: 3,
                    index_accesses: &[],
                });
            }
        }
        // Of priority 2, each project has open tasks 12 and 32 and held task 17, and `x` is on
        // all but 12; each has more than three of each status after it.
        let in_range = [if labels.is_empty() { 3 } else { 2 }, 3, 2, 3];
        for (name, sql, range) in live_ranges() {
            cases.push(Case {
                name,
                stmt: everywhere_page(sql, &mid_cursor(), now, &labels),
                rows: in_range[range],
                index_accesses: RANGES[range],
            });
        }
        for (statuses, count) in [
            (vec![], all),
            (
                READY_STATUSES.iter().map(ToString::to_string).collect(),
                ready,
            ),
        ] {
            // A record range, no index: `tasks_in_project_is_a_paged_range_scan` checks its plan.
            for rows in [Rows::Whole, Rows::Sized] {
                cases.push(Case {
                    name: "tasks in project",
                    stmt: in_project_stmt(&key("first"), 0, &statuses, rows)
                        .bind(LABELS, labels.clone())
                        .bind(CLAIMED_BY, Option::<String>::None)
                        .bind(PAGE, i64::from(u32::MAX)),
                    rows: count,
                    index_accesses: &[],
                });
            }
        }
        for rows in [Rows::Whole, Rows::Sized] {
            cases.extend(everywhere_cases(&labels, all, rows));
        }
    }
    cases.extend([
        Case {
            name: "claims due",
            stmt: Stmt::new(DUE).bind(NOW, now),
            rows: 8,
            index_accesses: ALL_HELD,
        },
        Case {
            name: "claims held",
            stmt: Stmt::new(HELD),
            rows: 16,
            index_accesses: ALL_HELD,
        },
    ]);
    cases
}

#[test]
fn project_candidate_pages_match_the_status_in_queries() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.after, SchemaVersion(21));
        server.sql(SEED_CANDIDATES).await.unwrap();
        server.sql(CLOSE_OLD_TASKS).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
        for (name, sql, old_sql) in [
            ("ready", READY_IN_PROJECT, READY_WITH_IN),
            ("claim", CANDIDATES_IN_PROJECT, CANDIDATES_WITH_IN),
        ] {
            for project in ["first", "second", "third"] {
                let project = RecordId::new("project", project);
                for labels in [&[][..], &["x"], &["y"], &["x", "y"]] {
                    let labels: Vec<_> = labels.iter().map(ToString::to_string).collect();
                    for start in [0, 3, 6, 16, 100] {
                        let page = |sql| candidate_page(sql, &project, now, &labels, start);
                        let actual = page_rows(&conn, name, page(sql)).await;
                        let expected = select_rows(&conn, page(old_sql)).await;
                        let context =
                            format!("{name}, {project:?}, labels {labels:?}, START {start}");
                        assert_eq!(actual, expected, "{context}");
                        if start == 0 {
                            assert_eq!(expected.len(), 3, "{context}");
                        }
                    }
                }
            }
        }
    });
}

/// Across every project, `ready` and `claim --next` answer the pages the sorted read of every
/// live task answered, after every candidate, with each label filter: the merge of each range's
/// first `$page` loses no row and keeps the order (GitHub #102, #353). The sorted read computes
/// each row's graph fields itself, so this also checks that the outer `SELECT`'s are the same
/// (GitHub #345).
#[test]
fn everywhere_candidate_pages_match_the_sorted_read() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.after, SchemaVersion(21));
        server.sql(SEED_CANDIDATES).await.unwrap();
        server.sql(CLOSE_OLD_TASKS).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
        for (name, sql, old_sql, live) in [
            ("ready", READY_EVERYWHERE, READY_EVERYWHERE_WITH_IN, 57),
            (
                "claim",
                CANDIDATES_EVERYWHERE,
                CANDIDATES_EVERYWHERE_WITH_IN,
                60,
            ),
        ] {
            for labels in [&[][..], &["x"], &["y"], &["x", "y"]] {
                let labels: Vec<_> = labels.iter().map(ToString::to_string).collect();
                let rows = sorted_candidates(&conn, old_sql, now, &labels).await;
                let seen = rows.len();
                // A page of three from every candidate, to past the end.
                for start in 0..=seen {
                    let page = everywhere_page(sql, &cursor_at(&rows, start), now, &labels);
                    let actual = page_rows(&conn, name, page).await;
                    assert_eq!(
                        actual,
                        three(&rows, start),
                        "{name}, labels {labels:?}, from {start}"
                    );
                }
                // Three projects of twenty live tasks, less each one's epic, and for `ready`
                // less the one deferred past now too.
                if labels.is_empty() {
                    assert_eq!(seen, live - 3, "{name}");
                    // The graph fields compared are not all empty, in either status.
                    for status in ["open", "in_progress"] {
                        for field in ["blocker_statuses", "parent_defer"] {
                            assert!(
                                rows.iter().any(|row| row["status"] == status
                                    && row[field].as_array().is_some_and(|a| !a.is_empty())),
                                "{name}: no {status} row with {field}"
                            );
                        }
                    }
                } else {
                    assert!(seen > 3, "{name}, labels {labels:?}");
                }
            }
        }
    });
}

/// Across every project, a page's graph fields are its rows' links when the page is read, not
/// when an earlier page was: before each page every `blocks` and `parent_of` edge is deleted,
/// and a closed blocker and the deferred epic are linked to the page's first and last rows. Each
/// page answers what the sorted read answers, with those two rows' links and no other's
/// (GitHub #345).
#[test]
fn everywhere_graph_fields_follow_links_changed_between_pages() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.after, SchemaVersion(21));
        server.sql(SEED_CANDIDATES).await.unwrap();
        server.sql(CLOSE_OLD_TASKS).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
        let epic_defer = Json::from(["2026-12-10T00:00:00Z"]);
        for (name, sql, old_sql, live) in [
            ("ready", READY_EVERYWHERE, READY_EVERYWHERE_WITH_IN, 57),
            (
                "claim",
                CANDIDATES_EVERYWHERE,
                CANDIDATES_EVERYWHERE_WITH_IN,
                60,
            ),
        ] {
            let mut linked = 0;
            // The order doesn't depend on links, so the rows read here are the pages'.
            let rows = sorted_candidates(&conn, old_sql, now, &[]).await;
            assert_eq!(rows.len(), live - 3, "{name}");
            for start in (0..rows.len()).step_by(3) {
                let page = three(&rows, start);
                let (first, last) = (&page[0]["key"], &page[page.len() - 1]["key"]);
                server
                    .sql(&format!(
                        "DELETE blocks; DELETE parent_of; \
                         RELATE task:['first', 1]->blocks->task:{first}; \
                         RELATE task:['first', 37]->parent_of->task:{last};"
                    ))
                    .await
                    .unwrap();
                let page = everywhere_page(sql, &cursor_at(&rows, start), now, &[]);
                let actual = page_rows(&conn, name, page).await;
                let expected = sorted_candidates(&conn, old_sql, now, &[]).await;
                assert_eq!(actual, three(&expected, start), "{name}, from {start}");
                for row in &actual {
                    let blockers = if row["key"] == *first {
                        Json::from(["closed"])
                    } else {
                        Json::from(Vec::<Json>::new())
                    };
                    let parents = if row["key"] == *last {
                        epic_defer.clone()
                    } else {
                        Json::from(Vec::<Json>::new())
                    };
                    assert_eq!(row["blocker_statuses"], blockers, "{name}, from {start}");
                    assert_eq!(row["parent_defer"], parents, "{name}, from {start}");
                }
                linked += 1;
            }
            assert_eq!(linked, rows.len().div_ceil(3), "{name}");
        }
    });
}

/// Each range of the everywhere queries is sought in `task_status_first` from the cursor, read in
/// the index's order and stopped at `$page`: a `Limit` over a `Filter` over the `IndexScan`, with
/// no `Sort`, which would read and sort every live task of the status first (GitHub #102), and
/// no `START`, which would read every candidate before the page (GitHub #353). The graph fields
/// are read for the page's rows and not for each range's (GitHub #345): a claim projects them
/// once, above the merge's `LIMIT $page`, and `ready`'s query of ids doesn't read them, its
/// second query does, from the ids, with no scan of a table or an index.
#[test]
fn everywhere_ranges_are_read_in_index_order_from_the_cursor() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.after, SchemaVersion(21));
        server.sql(SEED_CANDIDATES).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
        for (name, sql, range) in live_ranges() {
            let plan = conn
                .explain(everywhere_page(sql, &mid_cursor(), now, &["x".to_owned()]))
                .await;
            let ops: Vec<&str> = plan
                .lines()
                .filter_map(|line| line.split_whitespace().next())
                .collect();
            assert_eq!(
                ops,
                ["SelectProject", "Limit", "Filter", "IndexScan"],
                "{name}:\n{plan}"
            );
            let scan = plan.lines().last().unwrap_or_default();
            assert!(scan.contains(RANGES[range][0]), "{name}:\n{plan}");
        }
        for (name, sql, graph) in [
            ("ready everywhere", READY_EVERYWHERE, 0),
            ("claim everywhere", CANDIDATES_EVERYWHERE, 1),
        ] {
            let plan = conn
                .explain(everywhere_page(sql, &mid_cursor(), now, &["x".to_owned()]))
                .await;
            let mut lines = plan.lines();
            let top = lines.next().unwrap_or_default();
            let under = lines.next().unwrap_or_default().trim_start();
            assert!(
                under.starts_with("Limit ") && !under.contains("offset"),
                "{name}:\n{plan}"
            );
            assert_eq!(
                top.contains("blocker_statuses, parent_defer"),
                graph == 1,
                "{name}:\n{plan}"
            );
            for field in ["blocker_statuses", "parent_defer"] {
                assert_eq!(plan.matches(field).count(), graph, "{name}:\n{plan}");
            }
        }
        let ids = vec![task_record(&"first-45".parse().unwrap())];
        let plan = conn.explain(Stmt::new(READY_BY_ID).bind(IDS, ids)).await;
        for scan in ["TableScan", "IndexScan"] {
            assert!(!plan.contains(scan), "ready by id:\n{plan}");
        }
    });
}

// 18,800 open tasks in two statements of 9,400, each statement's tasks created at one instant, at
// two priorities, so within a priority the id decides, by number (`9` before `10`, as the index
// holds it too); then 15 tasks in progress, all at one instant and priority, in projects whose
// keys share a prefix, so the id decides across projects.
const SEED_DEEP: &str = "
    CREATE project:deep SET name = 'deep';
    INSERT INTO task array::map(array::range(1, 9401), |$n| {
        id: type::record('task', ['deep', $n]), project: project:deep, title: 'deep task',
        priority: $n % 2
    }) RETURN NONE;
    INSERT INTO task array::map(array::range(9401, 18801), |$n| {
        id: type::record('task', ['deep', $n]), project: project:deep, title: 'deep task',
        priority: $n % 2
    }) RETURN NONE;
    FOR $name IN ['a', 'a-b', 'a_b', 'ab', 'b'] {
        CREATE type::record('project', $name) SET name = $name;
    };
    INSERT INTO task array::flatten(array::map(['a', 'a-b', 'a_b', 'ab', 'b'], |$name|
        array::map([9, 10, 100], |$n| {
            id: type::record('task', [$name, $n]), project: type::record('project', $name),
            title: 'held task', priority: 0, status: 'in_progress', claim_epoch: 1,
            claim: {
                agent: 'mac:worker', token: string::repeat('a', 64), epoch: 1,
                claimed_at: d'2026-12-09T00:00:00Z', lease_until: d'2026-12-09T00:30:00Z'
            }
        })
    )) RETURN NONE;
";

/// Across every project, a page after a cursor among thousands of tasks created at one instant
/// answers as the sorted read of every live task does, however deep. Ties in priority and
/// `created_at` are broken by the id, in the index as in the sort, within a project and across
/// projects.
#[test]
fn everywhere_pages_break_ties_by_id_however_deep() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.after, SchemaVersion(21));
        server.sql(SEED_DEEP).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        // The ties are there: two instants for the open tasks, one for the held ones.
        for (status, instants) in [("open", 2), ("in_progress", 1)] {
            let found: Vec<Json> = conn
                .run(
                    Stmt::new(
                        "RETURN array::len(array::distinct((SELECT VALUE created_at FROM task \
                         WHERE status = $status)))",
                    )
                    .bind(Param::new("status"), status.to_owned()),
                )
                .await
                .unwrap()
                .take(0)
                .unwrap();
            assert_eq!(found, [Json::from(instants)], "{status}");
        }
        let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
        // 18,815 live: the first pages, the held tasks among the open at 9,400 to 9,414, and the
        // last pages.
        for (name, sql, old_sql) in [
            ("ready", READY_EVERYWHERE, READY_EVERYWHERE_WITH_IN),
            (
                "claim",
                CANDIDATES_EVERYWHERE,
                CANDIDATES_EVERYWHERE_WITH_IN,
            ),
        ] {
            let rows = sorted_candidates(&conn, old_sql, now, &[]).await;
            assert_eq!(rows.len(), 18_815, "{name}");
            let starts = [0, 3]
                .into_iter()
                .chain((9_397..=9_418).step_by(3))
                .chain([18_706, 18_780, 18_810, 18_813, 18_815]);
            for start in starts {
                let page = everywhere_page(sql, &cursor_at(&rows, start), now, &[]);
                let actual = page_rows(&conn, name, page).await;
                assert_eq!(actual, three(&rows, start), "{name}, from {start}");
            }
        }
    });
}

/// `ready`'s second query has no `ORDER BY` to order its rows, so the store puts them back in the
/// order of the ids it asked for. SurrealDB 4.0.1 returns them in that order, so it is made to
/// return them in another by asking for the ids reversed: the rows come back reversed, and are
/// put in the ids' order again. A row whose id is none of them goes last and isn't dropped.
#[test]
fn ready_rows_are_put_back_in_the_order_of_their_ids() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        server.sql(SEED_CANDIDATES).await.unwrap();
        server.sql(CLOSE_OLD_TASKS).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
        let sorted = sorted_candidates(&conn, READY_EVERYWHERE_WITH_IN, now, &[]).await;
        let page = everywhere_page(READY_EVERYWHERE, &LiveCursor::start().unwrap(), now, &[]);
        let ids: Vec<RecordId> = conn.run(page).await.unwrap().take(0).unwrap();
        assert_eq!(ids.len(), 3);

        let reversed: Vec<RecordId> = ids.iter().rev().cloned().collect();
        let mut rows = select_rows(&conn, Stmt::new(READY_BY_ID).bind(IDS, reversed)).await;
        let back: Vec<Json> = sorted[..3].iter().rev().cloned().collect();
        assert_eq!(
            rows, back,
            "the rows come in the order asked for, the wrong one here"
        );
        let stray = serde_json::json!({ "id": "task:odd" });
        rows.insert(0, stray.clone());

        let ordered = in_order_of(&ids, rows);
        assert_eq!(ordered[..3], sorted[..3]);
        assert_eq!(ordered[3..], [stray]);
    });
}

/// 4.0.1 answers `FROM $ids` in the ids' order, so no answer of `ready` shows whether
/// `ready_listed` puts the rows back in it (the test above shows that `in_order_of` does): the
/// call is checked in the source.
#[test]
fn ready_listed_puts_its_rows_back_in_the_order_of_their_ids() {
    let source = include_str!("read.rs");
    let (_, listed) = source.split_once("\nasync fn ready_listed(").unwrap();
    let (body, _) = listed.split_once("\n}").unwrap();
    assert!(
        body.contains("Ok(in_order_of(&ids, rows(&mut tx.run(by_id).await?, 0)?))"),
        "{body}"
    );
}

// Tasks of every shape the `IF` blocks of `text_len!` and `procedure_fields!` told apart: no run
// and no decisions, empty and answered decisions, runs that are running, ended, without their
// large fields or with odd ones, pinned to a version with steps, with none (`pr` 2), without the
// field, or to no record, and tasks that serve each kind of run.
const SEED_RUNS: &str = "
    CREATE project:aa SET name = 'aa';
    CREATE procedure:['aa', 'pr', 1] SET project = project:aa, name = 'pr', version = 1,
        defined_by = 'mac:a', defined_at = time::now(), definition = { step: [
            { name: 'build', kind: 'work' },
            { name: 'audit', kind: 'audit', task: { exclude: 'authors' } } ] };
    CREATE procedure:['aa', 'pr', 2] SET project = project:aa, name = 'pr', version = 2,
        defined_by = 'mac:a', defined_at = time::now(), definition = { step: [] };
    CREATE procedure:['aa', 'pr', 3] SET project = project:aa, name = 'pr', version = 3,
        defined_by = 'mac:a', defined_at = time::now(), definition = {};
    LET $run = { name: 'pr', version: 1, step: 'build', since: d'2026-11-24T00:00:00Z', round: 1,
        rounds: { build: 1 }, heads: [], authors: ['mac:a'], breaches: 0 };
    LET $full = object::extend($run, { report: 'ran ü 😀', start: { n: [1] },
        evidence: { build: { fields: { head: 'abc', pr: '1' } }, ci: {} } });
    LET $asked = { n: 1, at: d'2026-11-24T00:00:00Z', by: 'mac:a', to: 'person' };
    FOR $task IN [
        [1, {}],
        [2, { decisions: [] }],
        [3, { decisions: [object::extend($asked, { question: 'why ü 😀', options: [] })] }],
        [4, { decisions: [
            object::extend($asked, { question: 'q', options: ['a', 'bb'], answer: 'bb' }),
            object::extend($asked, { n: 2, question: '', options: ['', 'c'] }) ] }],
        [5, { procedure: $full }],
        [6, { procedure: object::extend($full, { ended: { at: d'2026-11-24T00:00:00Z' } }) }],
        [7, { procedure: object::extend($run, { report: '', start: {}, evidence: {} }) }],
        [8, { procedure: object::extend($run, { report: 5, start: {}, evidence: 'none' }) }],
        [9, { procedure: $run }],
        [10, { procedure: object::extend($run, { version: 2 }) }],
        [11, { procedure: object::extend($run, { version: 3 }) }],
        [12, { procedure: object::extend($run, { name: 'gone' }) }],
        [13, { procedure: {} }],
        [14, { procedure: object::extend($run, { ended: NULL }) }],
        [15, { procedure: object::extend($run, { evidence: { a: 1 } }) }],
        [16, { procedure: $full, decisions: [] }],
        [17, { labels: ['l1', 'ü'], acceptance: ['', 'ok'], files: ['a/b'], body: 'bödy' }],
        [30, { status: 'blocked',
            blocked: { reason: 'ü why', on: 'person', since: d'2026-11-24T00:00:00Z' } }],
        [31, { status: 'closed', outcome: 'done', report: 'ü done 😀' }],
    ] {
        CREATE type::record('task', ['aa', $task[0]]) CONTENT object::extend(
            { project: project:aa, title: 'edge ü', rev: 1 }, $task[1]);
    };
    FOR $pair IN [[21, 5], [22, 6], [23, 1], [24, 99999], [25, 10], [26, 12]] {
        CREATE type::record('task', ['aa', $pair[0]]) SET project = project:aa, title = 'serving',
            rev = 1, serves = { task: type::record('task', ['aa', $pair[1]]), step: 'audit', round: 1 };
    };
    CREATE task:['aa', 27] SET project = project:aa, title = 'both', rev = 1, procedure = $full,
        serves = { task: task:['aa', 5], step: 'audit', round: 1 };
";

// `procedure_fields!` and `text_len!` as they were written with `IF` blocks, which SurrealDB
// 4.0.1 never keeps compiled (muster-871): what the forms without them must still read.
const FIELDS_WITH_IF: &str = "SELECT record::id(id) AS key, \
    serves.task.procedure.{ name, version, step, since, round, awaits, ended, authors } \
        AS parent_run, \
    IF procedure != NONE AND procedure.ended = NONE { \
        type::record('procedure', [record::id(project), procedure.name, procedure.version]).definition.step \
            .{ name, kind, exclude: task.exclude } \
    } AS run_steps, \
    IF serves.task.procedure != NONE AND serves.task.procedure.ended = NONE { \
        type::record('procedure', [record::id(serves.task.project), serves.task.procedure.name, serves.task.procedure.version]).definition.step \
            .{ name, kind, exclude: task.exclude } \
    } AS parent_steps, \
    string::len(title) + string::len(body) + string::len(array::join(<array> labels, '')) \
    + string::len(array::join(acceptance, '')) + string::len(array::join(files, '')) \
    + string::len(blocked.reason ?? '') + string::len(report ?? '') \
    + (IF procedure = NONE AND decisions = NONE { 0 } ELSE { \
        (IF procedure = NONE { 0 } ELSE { string::len(encoding::json::encode( \
            [procedure.report, procedure.start, IF type::is_object(procedure.evidence) { \
                object::values(procedure.evidence).fields } ELSE { [] }])) }) \
        + (IF decisions = NONE { 0 } ELSE { \
            string::len(array::join(decisions.question, '')) \
            + string::len(array::join(array::flatten(decisions.options), '')) \
            + string::len(array::join(decisions[WHERE answer != NONE].answer, '')) }) }) AS size \
    FROM task ORDER BY id";
const FIELDS_WITHOUT_IF: &str = concat!(
    "SELECT record::id(id) AS key, ",
    crate::procedure::procedure_fields!(),
    text_len!(),
    " AS size FROM task ORDER BY id"
);
// The obvious form without an `IF`, which is wrong where the steps are there and empty.
const STEPS_OR_NONE: &str = "SELECT record::id(id) AS key, \
    ((procedure != NONE AND procedure.ended = NONE) \
        AND type::record('procedure', [record::id(project), procedure.name, procedure.version]).definition.step \
            .{ name, kind, exclude: task.exclude }) || NONE AS run_steps \
    FROM task ORDER BY id";

/// The steps and the size read without an `IF` block are those the `IF` blocks read, for every
/// shape of task. A run pinned to a version with an empty step list reads `[]`, not `NONE`: the
/// reason the condition is on the record id and not `(condition AND steps) || NONE`.
#[test]
fn the_fields_without_an_if_block_read_what_the_if_blocks_read() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        server.sql(SEED_RUNS).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let with = select_rows(&conn, Stmt::new(FIELDS_WITH_IF)).await;
        let without = select_rows(&conn, Stmt::new(FIELDS_WITHOUT_IF)).await;
        assert_eq!(with.len(), 26);
        for (with, without) in with.iter().zip(&without) {
            assert_eq!(without, with);
        }
        assert_eq!(without.len(), with.len());

        let row = |rows: &[Json], n: u32| {
            rows.iter()
                .find(|row| row["key"][1] == n)
                .cloned()
                .unwrap_or_else(|| panic!("no task {n}"))
        };
        let none = Json::Array(Vec::new());
        assert_eq!(row(&without, 10)["run_steps"], none);
        assert_eq!(row(&without, 25)["parent_steps"], none);
        // The rows reach what the conditions guard.
        for (n, field) in [(5, "run_steps"), (21, "parent_steps"), (21, "parent_run")] {
            let got = &row(&without, n)[field];
            assert!(!got.is_null() && *got != none, "{n} {field}: {got}");
        }
        let naive = select_rows(&conn, Stmt::new(STEPS_OR_NONE)).await;
        assert!(
            row(&naive, 10)["run_steps"].is_null(),
            "{}",
            row(&naive, 10)
        );
    });
}

/// SurrealDB 4.0.1 keeps a compiled statement only if, among other things, it has no filter,
/// order, split or index hint, no subquery and no `IF` block, and its variables are its source
/// (muster-871); any other is compiled on every call, which is what `ready`'s two queries are for.
/// Nothing answers differently when it is, so the text is checked.
#[test]
fn readys_fields_statement_has_nothing_that_stops_it_being_kept() {
    for stops in ["IF ", "(SELECT ", "search::"] {
        assert!(!READY_BY_ID.contains(stops), "{stops}: {READY_BY_ID}");
    }
    // Nothing after the source: no filter, order, split, group or index hint.
    assert!(READY_BY_ID.ends_with(" FROM $ids"), "{READY_BY_ID}");
    // And no variable but the source.
    assert_eq!(READY_BY_ID.matches('$').count(), 1, "{READY_BY_ID}");
}

async fn select_rows(conn: &Raw, stmt: Stmt) -> Vec<Json> {
    conn.run(stmt).await.unwrap().take(0).unwrap()
}

/// The rows of the page `stmt` asks for, as `ready` (`name`) or a claim of the next ready task
/// reads them: a claim's query answers them itself, while `ready`'s answers their ids, whose
/// rows its second query reads.
async fn page_rows(conn: &Raw, name: &str, stmt: Stmt) -> Vec<Json> {
    if name != "ready" {
        return select_rows(conn, stmt).await;
    }
    let ids: Vec<RecordId> = conn.run(stmt).await.unwrap().take(0).unwrap();
    let rows = select_rows(conn, Stmt::new(READY_BY_ID).bind(IDS, ids.clone())).await;
    in_order_of(&ids, rows)
}

async fn query(conn: &Raw, case: &Case) -> Vec<Json> {
    let rows = select_rows(conn, case.stmt.clone()).await;
    assert_eq!(rows.len(), case.rows, "{}: {:?}", case.name, case.stmt);
    rows
}

#[test]
fn a_status_index_limits_scans_and_preserves_results_on_an_existing_database() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let baseline = migrate::migrate_with(&admin, &MIGRATIONS[..1], MigrateOptions::default())
            .await
            .unwrap();
        assert_eq!(baseline.after, SchemaVersion(1));
        server.sql(SEED).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let cases = cases();
        let mut before = Vec::new();
        for case in &cases {
            before.push(query(&conn, case).await);
        }

        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.applied.first(), Some(&SchemaVersion(2)));
        for (case, expected) in cases.iter().zip(before) {
            assert_eq!(
                query(&conn, case).await,
                expected,
                "{}: {:?}",
                case.name,
                case.stmt
            );

            if !case.index_accesses.is_empty() {
                let plan = conn.explain(case.stmt.clone()).await;
                assert!(!plan.contains("TableScan"), "{}:\n{plan}", case.name);
                let scans: Vec<_> = plan
                    .lines()
                    .filter(|line| line.contains("IndexScan ") && line.contains("access: "))
                    .collect();
                for access in case.index_accesses {
                    assert!(
                        scans.iter().any(|line| line.contains(access)),
                        "{} lacks index access {access}:\n{plan}",
                        case.name
                    );
                }
                assert_eq!(
                    scans.len(),
                    case.index_accesses.len(),
                    "{}:\n{plan}",
                    case.name
                );
            }
        }
    });
}

/// Tasks in each project of [`the_run_index_seeks_live_runs_on_an_existing_database`].
const RUN_TASKS: usize = 40;

/// `task_run` is built over rows written before it, and the board's reads seek it, by project,
/// procedure and step or without the step. A run that moves takes its entry with it, and a
/// task with no run matches nothing (docs/procedures.md, "Contract and schema").
#[test]
fn the_run_index_seeks_live_runs_on_an_existing_database() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..11], MigrateOptions::default())
            .await
            .unwrap();
        for name in ["first", "second"] {
            server
                .sql(&format!(
                    "CREATE project:{name} SET name = '{name}'; \
                     FOR $n IN 1..{} {{ CREATE type::record('task', ['{name}', $n]) \
                       SET project = project:{name}, title = 'test task' RETURN NONE; }};",
                    RUN_TASKS + 1
                ))
                .await
                .unwrap();
        }
        let _ = migrate::migrate(&admin).await.unwrap();
        // One task in ten follows a run, at `ci` or `audit` by turns.
        server
            .sql(
                "FOR $id IN (SELECT VALUE id FROM task WHERE record::id(id)[1] % 10 = 0) { \
                   LET $step = IF record::id($id)[1] % 20 = 0 { 'ci' } ELSE { 'audit' }; \
                   UPDATE $id SET procedure = { name: 'pr', version: 1, step: $step } RETURN NONE; };",
            )
            .await
            .unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let project = RecordId::new("project", "first");
        let by_step = |step: &str| {
            Stmt::new(
                "SELECT VALUE record::id(id)[1] FROM task WHERE project = $project \
                 AND procedure.name = 'pr' AND procedure.step = $statuses",
            )
            .bind(PROJECT, project.clone())
            .bind(STATUSES, step.to_owned())
        };
        let by_name = Stmt::new(
            "SELECT VALUE record::id(id)[1] FROM task WHERE project = $project \
             AND procedure.name = 'pr'",
        )
        .bind(PROJECT, project.clone());
        for (stmt, access, count) in [
            (
                by_step("ci"),
                "access: [project:first, 'pr', 'ci']",
                RUN_TASKS / 20,
            ),
            (
                by_name.clone(),
                "access: [project:first, 'pr']",
                RUN_TASKS / 10,
            ),
        ] {
            let plan = conn.explain(stmt.clone()).await;
            assert!(plan.contains("index: task_run"), "{access}:\n{plan}");
            assert!(plan.contains(access), "{access}:\n{plan}");
            assert!(!plan.contains("TableScan"), "{access}:\n{plan}");
            assert_eq!(select_rows(&conn, stmt).await.len(), count, "{access}");
        }

        server
            .sql(
                "UPDATE task:['first', 20] SET procedure.step = 'merge'; \
                 UPDATE task:['first', 40] SET procedure = NONE;",
            )
            .await
            .unwrap();
        assert_eq!(select_rows(&conn, by_step("merge")).await, [Json::from(20)]);
        assert_eq!(
            select_rows(&conn, by_step("ci")).await.len(),
            RUN_TASKS / 20 - 2
        );
        assert_eq!(select_rows(&conn, by_name).await.len(), RUN_TASKS / 10 - 1);
    });
}

/// The board reads the tasks that aren't closed, through the status indexes, in one project and
/// in every one; and a spawned task is sought by the task it serves, whatever its round
/// (`task_serves`, 0013). None scans the table.
#[test]
fn the_board_and_a_spawned_tasks_token_are_sought() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        // 0013 builds its index over rows written before it.
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..12], MigrateOptions::default())
            .await
            .unwrap();
        server
            .sql(
                "CREATE project:first SET name = 'first'; \
                 FOR $n IN 1..41 { CREATE type::record('task', ['first', $n]) SET \
                   project = project:first, title = 'test task', \
                   status = IF $n % 4 = 0 { 'closed' } ELSE { 'open' }, \
                   outcome = IF $n % 4 = 0 { 'done' } ELSE { NONE }, \
                   serves = IF $n > 20 { { task: task:['first', 1], step: 'audit', round: $n } } \
                     ELSE { NONE }, \
                   last_claim = IF $n = 30 { { agent: 'mac:a', token: string::repeat('a', 64), \
                     epoch: 1, ended: 'released' } } ELSE { NONE }, \
                   claim_epoch = IF $n = 30 { 1 } ELSE { 0 }, \
                   procedure = IF $n % 5 = 0 { { name: 'pr', step: 'ci', round: 1, \
                     since: '2026-12-12T00:00:00Z', ended: IF $n = 5 { 'detached' } ELSE { NONE } \
                   } } ELSE { NONE } RETURN NONE; };",
            )
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let project = RecordId::new("project", "first");
        let (name, step) = (Param::new("name"), Param::new("step"));
        let every = |sql| {
            Stmt::new(sql)
                .bind(name, Option::<String>::None)
                .bind(step, Some("ci".to_owned()))
        };
        let token = Stmt::new(crate::run::SPAWNED_BY_TOKEN)
            .bind(Param::new("task"), task_record(&"first-1".parse().unwrap()))
            .bind(Param::new("claim_token"), "a".repeat(64));
        for (stmt, access, count) in [
            (
                every(crate::run::RUNS_EVERYWHERE),
                "index: task_status_first, access: ['open']",
                5,
            ),
            (
                every(crate::run::RUNS_IN_PROJECT).bind(PROJECT, project),
                "index: task_status, access: [project:first, 'open']",
                5,
            ),
            (token, "index: task_serves", 1),
        ] {
            let plan = conn.explain(stmt.clone()).await;
            assert!(plan.contains(access), "{access}:\n{plan}");
            assert!(!plan.contains("TableScan"), "{access}:\n{plan}");
            assert_eq!(select_rows(&conn, stmt).await.len(), count, "{access}");
        }
    });
}

fn key(s: &str) -> ProjectKey {
    s.parse().unwrap()
}

/// What is wrong with `plan` as the plan of a project's page: anything but `SelectProject`,
/// then `Limit`, then an optional `Filter`, then a `RecordIdScan` of `range`, one operator per
/// line. The `Limit` is what gives the order: 4.0.1 never cuts a paged read of a record range
/// into morsels, so it reads the range serially, in key order, and an unpaged one it may cut and
/// merge as the morsels finish (`surrealdb-core` 4.0.1, `paging_replayable` in
/// `exec/ir/phys/facts.rs`, `judge` and `merge_order` in `exec/planner/placement.rs`). The
/// plan doesn't show that placement, so a change to it passes this check:
/// `only_a_paged_range_keeps_its_order` in `tests/read.rs` is the check of it. A `Sort` means the
/// read sorts the rest of the project for every page again; a `TableScan` or an `IndexScan`
/// that it no longer reads its range, in whose key order the rows come.
fn paged_range_scan(plan: &str, range: &str) -> Result<(), String> {
    let ops: Vec<&str> = plan
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    let shape: Vec<&str> = ops.iter().copied().filter(|op| *op != "Filter").collect();
    if shape != ["SelectProject", "Limit", "RecordIdScan"] || ops.len() > 4 {
        return Err(format!("operators {ops:?}"));
    }
    let scan = plan.lines().last().unwrap_or_default();
    if !scan.contains(&format!("[record_id: {range}]")) {
        return Err(format!("scan {scan}"));
    }
    Ok(())
}

/// What `TASKS_IN_PROJECT` answers in `first` after `from`, as numbers: the same filter over
/// the table, read as root with `ORDER BY id`, as the query read before it was a range.
async fn ordered_reference(
    server: &ScratchServer,
    from: i64,
    statuses: &[String],
    labels: &[String],
    claimed_by: Option<&str>,
    page: i64,
) -> Vec<i64> {
    let claimer = claimed_by.map_or("NONE OR true".to_owned(), |a| format!("'{a}'"));
    let mut want: Vec<i64> = server
        .sql(&format!(
            "SELECT VALUE record::id(id)[1] FROM task \
             WHERE project = project:first AND record::id(id)[1] > {from} \
             AND ({} OR status IN {statuses:?}) AND labels CONTAINSALL {labels:?} \
             AND (claim.agent = {claimer}) ORDER BY id",
            statuses.is_empty(),
        ))
        .await
        .unwrap()[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_i64().unwrap())
        .collect();
    want.truncate(usize::try_from(page).unwrap());
    want
}

/// A project's page of `tasks` is the one task query without `ORDER BY id` (docs/testing.md,
/// "A project's page is read in key order"), so its plan is pinned: for every binding `tasks`
/// gives it (a cursor at the start, inside the project and past its end; statuses, labels and a
/// claimer or none; a page or no limit, `u32::MAX`), it is a paged scan of the project's record
/// range, from the cursor, with no sort, and it answers the same rows, in id order, as the
/// `ORDER BY id` read of the whole table did. The controls: the same text without its `LIMIT`,
/// or with `ORDER BY id`, fails the check.
#[test]
fn tasks_in_project_is_a_paged_range_scan() {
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
        let project = key("first");
        let mut checked = 0;
        for from in [0_i64, 1, 16, 32, 100] {
            let range = format!("task:['first', {from}]>..['first', ..]");
            for statuses in [&[][..], &["open"], &["open", "in_progress"]] {
                let statuses: Vec<String> = statuses.iter().map(ToString::to_string).collect();
                for labels in [&[][..], &["x"]] {
                    let labels: Vec<String> = labels.iter().map(ToString::to_string).collect();
                    for claimed_by in [None, Some("mac:worker")] {
                        for (page, rows) in [3_i64, i64::from(u32::MAX)]
                            .into_iter()
                            .flat_map(|page| [(page, Rows::Whole), (page, Rows::Sized)])
                        {
                            let stmt = in_project_stmt(&project, from, &statuses, rows)
                                .bind(LABELS, labels.clone())
                                .bind(CLAIMED_BY, claimed_by.map(ToOwned::to_owned))
                                .bind(PAGE, page);
                            let context = format!(
                                "from {from}, {statuses:?}, {labels:?}, {claimed_by:?}, {page}, {rows:?}"
                            );
                            let plan = conn.explain(stmt.clone()).await;
                            paged_range_scan(&plan, &range)
                                .unwrap_or_else(|e| panic!("{context}: {e}\n{plan}"));

                            let got: Vec<i64> = select_rows(&conn, stmt)
                                .await
                                .iter()
                                .map(|row| row["key"][1].as_i64().unwrap())
                                .collect();
                            let want = ordered_reference(
                                &server, from, &statuses, &labels, claimed_by, page,
                            )
                            .await;
                            assert_eq!(got, want, "{context}");
                            checked += usize::from(!got.is_empty());
                        }
                    }
                }
            }
        }
        // The bindings reached rows: most of them answer some.
        assert!(checked > 50, "{checked}");

        // The controls: a plan the check must refuse.
        let stmt = |sql: String| {
            // A test's own text, leaked: `Stmt` takes its text as a literal.
            Stmt::new(Box::leak(sql.into_boxed_str()))
                .bind(PROJECT_KEY, "first".to_owned())
                .bind(FROM_NUMBER, 0_i64)
                .bind(STATUSES, Vec::<String>::new())
                .bind(LABELS, Vec::<String>::new())
                .bind(CLAIMED_BY, Option::<String>::None)
                .bind(PAGE, 3_i64)
        };
        let range = "task:['first', 0]>..['first', ..]";
        for (control, sql) in [
            ("no LIMIT", TASKS_IN_PROJECT.replace(" LIMIT $page", "")),
            (
                "ORDER BY id",
                TASKS_IN_PROJECT.replace(" LIMIT $page", " ORDER BY id LIMIT $page"),
            ),
            (
                "the table, not the range",
                TASKS_IN_PROJECT.replace(
                    "task:[$project_key, $from_number]>..[$project_key, ..]",
                    "task",
                ),
            ),
        ] {
            assert_ne!(sql, TASKS_IN_PROJECT, "{control}");
            let plan = conn.explain(stmt(sql)).await;
            assert!(
                paged_range_scan(&plan, range).is_err(),
                "{control}:\n{plan}"
            );
        }
    });
}

/// Each `SIZED_` query is its whole-row twin but for the projection, so `task_page` chooses its
/// page from the rows `tasks` would read (GitHub #393).
#[test]
fn sized_queries_are_twins() {
    let whole = "SELECT *, record::id(id) AS key ";
    let sized = concat!("SELECT record::id(id) AS key, ", text_len!(), " AS size ");
    for (rows, sizes) in [
        (TASKS_IN_PROJECT, SIZED_IN_PROJECT),
        (TASKS_EVERYWHERE, SIZED_EVERYWHERE),
        (TASKS_EVERYWHERE_WITH_STATUS, SIZED_EVERYWHERE_WITH_STATUS),
        (TASKS_BY_ID, SIZED_BY_ID),
    ] {
        let rest = rows.strip_prefix(whole).expect(rows);
        assert_eq!(sizes.strip_prefix(sized), Some(rest), "{sizes}");
    }
}
