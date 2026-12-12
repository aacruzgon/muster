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

const READY_WITH_IN: &str = "SELECT *, record::id(id) AS key, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    FROM task WHERE project = $project AND status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    AND (defer_until = NONE OR defer_until <= $now) \
    ORDER BY priority, created_at, id LIMIT $page START $start";
const CANDIDATES_WITH_IN: &str = "SELECT *, record::id(id) AS key, \
    <-blocks<-task.status AS blocker_statuses, <-parent_of<-task.defer_until AS parent_defer \
    FROM task WHERE project = $project AND status IN ['open', 'in_progress'] \
    AND kind != 'epic' AND labels CONTAINSALL $labels \
    ORDER BY priority, created_at, id LIMIT $page START $start";

struct Case {
    name: &'static str,
    stmt: Stmt,
    rows: usize,
    // Empty for the queries that read every status (and so the whole table).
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

/// What `tasks` reads across projects: every status in one query, then one query per status.
fn everywhere_cases(labels: &[String], all: usize) -> Vec<Case> {
    let bind = |stmt: Stmt| {
        stmt.bind(LABELS, labels.to_vec())
            .bind(CLAIMED_BY, Option::<String>::None)
            .bind(AFTER, Option::<RecordId>::None)
            .bind(PAGE, i64::from(u32::MAX))
    };
    let mut cases = vec![Case {
        name: "tasks everywhere",
        stmt: bind(everywhere_stmts(&[]).remove(0)),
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
            stmt: bind(everywhere_stmts(&[status.to_owned()]).remove(0)),
            rows: per_project * 2,
            index_accesses: access,
        });
        // A page from a cursor still seeks the status's prefix: from `first-16`, `first`
        // has at least three tasks of each status left, with `x` or without it.
        cases.push(Case {
            name: "tasks everywhere with a status, a cursor and a limit",
            stmt: everywhere_stmts(&[status.to_owned()])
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
    const ALL_LIVE: &[&str] = &[
        "index: task_status_first, access: ['open']",
        "index: task_status_first, access: ['in_progress']",
    ];
    const ALL_HELD: &[&str] = &["index: task_status_first, access: ['in_progress']"];
    let project = RecordId::new("project", "first");
    let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
    let mut cases = Vec::new();
    for (labels, all, ready) in [(vec![], 32, 16), (vec!["x".to_owned()], 22, 12)] {
        for (name, sql, index_accesses) in [
            ("ready in project", READY_IN_PROJECT, PROJECT_LIVE),
            ("ready everywhere", READY_EVERYWHERE, ALL_LIVE),
            ("claim in project", CANDIDATES_IN_PROJECT, PROJECT_LIVE),
            ("claim everywhere", CANDIDATES_EVERYWHERE, ALL_LIVE),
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
        for (statuses, count) in [
            (vec![], all),
            (
                READY_STATUSES.iter().map(ToString::to_string).collect(),
                ready,
            ),
        ] {
            cases.push(Case {
                name: "tasks in project",
                stmt: Stmt::new(TASKS_IN_PROJECT)
                    .bind(PROJECT, project.clone())
                    .bind(STATUSES, statuses.clone())
                    .bind(LABELS, labels.clone())
                    .bind(CLAIMED_BY, Option::<String>::None)
                    .bind(AFTER, Option::<RecordId>::None)
                    .bind(PAGE, i64::from(u32::MAX)),
                rows: count,
                index_accesses: &[],
            });
        }
        cases.extend(everywhere_cases(&labels, all));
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
        assert_eq!(report.after, SchemaVersion(6));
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
