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
// What each status page of the everywhere queries seeks.
const OPEN_PREFIX: &[&str] = &["index: task_status_first, access: ['open']"];
const HELD_PREFIX: &[&str] = &["index: task_status_first, access: ['in_progress']"];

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

/// The status pages the everywhere queries merge, taken from the store's own queries, each
/// with the access it must seek.
fn live_pages() -> Vec<(&'static str, &'static str, &'static [&'static str])> {
    let mut pages = Vec::new();
    for (name, sql) in [
        ("ready everywhere", READY_EVERYWHERE),
        ("claim everywhere", CANDIDATES_EVERYWHERE),
    ] {
        let [open, held] = subqueries(sql)[..] else {
            panic!("{name}: {sql}");
        };
        assert!(open.contains("WHERE status = 'open' "), "{open}");
        assert!(held.contains("WHERE status = 'in_progress' "), "{held}");
        pages.push((name, open, OPEN_PREFIX));
        pages.push((name, held, HELD_PREFIX));
    }
    pages
}

struct Case {
    name: &'static str,
    stmt: Stmt,
    rows: usize,
    // Empty where this test doesn't check the plan: the queries that read every status (and so
    // the whole table), and the everywhere queries, whose plan shows their merge and not the
    // status pages inside it (`live_pages` are cases of their own).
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
        .bind(UPTO, start + 3)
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
            ("ready everywhere", READY_EVERYWHERE, &[]),
            ("claim in project", CANDIDATES_IN_PROJECT, PROJECT_LIVE),
            ("claim everywhere", CANDIDATES_EVERYWHERE, &[]),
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
        for (name, sql, index_accesses) in live_pages() {
            cases.push(Case {
                name,
                stmt: candidate_page(sql, &project, now, &labels, 0),
                rows: 3,
                index_accesses,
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
        assert_eq!(report.after, SchemaVersion(14));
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
                        let actual = select_rows(&conn, page(sql)).await;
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
/// live task answered, at every offset, with each label filter: the merge of each status's
/// first `$upto` loses no row and keeps the order (GitHub #102). The sorted read computes each
/// row's graph fields itself, so this also checks that the outer `SELECT`'s are the same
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
        assert_eq!(report.after, SchemaVersion(14));
        server.sql(SEED_CANDIDATES).await.unwrap();
        server.sql(CLOSE_OLD_TASKS).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
        let project = RecordId::new("project", "first");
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
                let mut seen = 0;
                let mut rows: Vec<Json> = Vec::new();
                // A page of three at every offset to past the end.
                for start in 0..=live {
                    let page = |sql| candidate_page(sql, &project, now, &labels, start);
                    let actual = select_rows(&conn, page(sql)).await;
                    let expected = select_rows(&conn, page(old_sql)).await;
                    assert_eq!(actual, expected, "{name}, labels {labels:?}, START {start}");
                    if start % 3 == 0 {
                        seen += expected.len();
                        rows.extend(expected);
                    }
                }
                // Three projects of twenty live tasks, less each one's epic, and for `ready`
                // less the one deferred past now too.
                if labels.is_empty() {
                    assert_eq!(i64::try_from(seen).unwrap(), live - 3, "{name}");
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
                    assert!(seen > 0, "{name}, labels {labels:?}");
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
        assert_eq!(report.after, SchemaVersion(14));
        server.sql(SEED_CANDIDATES).await.unwrap();
        server.sql(CLOSE_OLD_TASKS).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
        let project = RecordId::new("project", "first");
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
            for start in (0..live).step_by(3) {
                let page = |sql| candidate_page(sql, &project, now, &[], start);
                // The order doesn't depend on links, so the keys read here are the page's.
                let keys: Vec<Json> = select_rows(&conn, page(old_sql))
                    .await
                    .into_iter()
                    .map(|row| row["key"].clone())
                    .collect();
                let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
                    continue;
                };
                server
                    .sql(&format!(
                        "DELETE blocks; DELETE parent_of; \
                         RELATE task:['first', 1]->blocks->task:{first}; \
                         RELATE task:['first', 37]->parent_of->task:{last};"
                    ))
                    .await
                    .unwrap();
                let actual = select_rows(&conn, page(sql)).await;
                let expected = select_rows(&conn, page(old_sql)).await;
                assert_eq!(actual, expected, "{name}, START {start}");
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
                    assert_eq!(row["blocker_statuses"], blockers, "{name}, START {start}");
                    assert_eq!(row["parent_defer"], parents, "{name}, START {start}");
                }
                linked += 1;
            }
            assert_eq!(linked, (live - 3 + 2) / 3, "{name}");
        }
    });
}

/// Each status page of the everywhere queries reads `task_status_first`'s prefix for its status
/// in the index's order and stops at `$upto`: a `Limit` over a `Filter` over the `IndexScan`,
/// with no `Sort`, which would read and sort every live task of the status first (GitHub #102).
/// The graph fields are projected once, above the merge's `LIMIT $page START $start`, so they are
/// read for the page's rows and not for each status page's `$upto` (GitHub #345).
#[test]
fn everywhere_status_pages_are_read_in_index_order() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.after, SchemaVersion(14));
        server.sql(SEED_CANDIDATES).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
        let project = RecordId::new("project", "first");
        for (name, sql, access) in live_pages() {
            let plan = conn
                .explain(candidate_page(sql, &project, now, &["x".to_owned()], 6))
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
            assert!(scan.contains(access[0]), "{name}:\n{plan}");
        }
        for (name, sql) in [
            ("ready everywhere", READY_EVERYWHERE),
            ("claim everywhere", CANDIDATES_EVERYWHERE),
        ] {
            let plan = conn
                .explain(candidate_page(sql, &project, now, &["x".to_owned()], 6))
                .await;
            let mut lines = plan.lines();
            let top = lines.next().unwrap_or_default();
            let under = lines.next().unwrap_or_default().trim_start();
            assert!(
                top.starts_with("SelectProject ") && top.contains("blocker_statuses, parent_defer"),
                "{name}:\n{plan}"
            );
            assert!(
                under.starts_with("Limit ") && under.contains("offset: $start"),
                "{name}:\n{plan}"
            );
            assert_eq!(
                plan.matches("blocker_statuses").count(),
                1,
                "{name}:\n{plan}"
            );
            assert_eq!(plan.matches("parent_defer").count(), 1, "{name}:\n{plan}");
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

/// Across every project, a page deep enough that its two status pages hold more than about
/// 18,700 rows between them answers as the sorted read of every live task does. SurrealDB 4.0.1
/// refuses an array function's output that it counts at over 1 MiB (56 bytes an element), so
/// the status pages are the query's two `FROM` targets, not `array::concat`'s arguments, whose
/// merge failed here from `START 18,707`. Ties in priority and `created_at` are broken by the
/// id, in the index as in the sort, within a project and across projects.
#[test]
fn everywhere_pages_read_past_the_array_function_cap() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.after, SchemaVersion(14));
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
        let project = RecordId::new("project", "deep");
        // 18,815 live: the first pages, the held tasks among the open at 9,400 to 9,414, and the
        // last pages, past the cap.
        let starts = [0_i64, 3]
            .into_iter()
            .chain((9_397..=9_418).step_by(3))
            .chain([18_706, 18_707, 18_780, 18_810, 18_813, 18_816]);
        for start in starts {
            for (name, sql, old_sql) in [
                ("ready", READY_EVERYWHERE, READY_EVERYWHERE_WITH_IN),
                (
                    "claim",
                    CANDIDATES_EVERYWHERE,
                    CANDIDATES_EVERYWHERE_WITH_IN,
                ),
            ] {
                let page = |sql| candidate_page(sql, &project, now, &[], start);
                let expected = select_rows(&conn, page(old_sql)).await;
                let actual = conn
                    .run(page(sql))
                    .await
                    .unwrap_or_else(|e| panic!("{name}, START {start}: {e}"))
                    .take::<Vec<Json>>(0)
                    .unwrap_or_else(|e| panic!("{name}, START {start}: {e}"));
                assert_eq!(actual, expected, "{name}, START {start}");
                let rows = usize::try_from((18_815 - start).clamp(0, 3)).unwrap();
                assert_eq!(expected.len(), rows, "{name}, START {start}");
            }
        }
    });
}

async fn select_rows(conn: &Raw, stmt: Stmt) -> Vec<Json> {
    conn.run(stmt).await.unwrap().take(0).unwrap()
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
