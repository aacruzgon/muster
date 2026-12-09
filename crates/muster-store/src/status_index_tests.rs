//! Exercise the store's own query literals and bindings on both sides of migration 0002.

use muster_testkit::surreal::{ScratchServer, Storage};
use serde_json::Value as Json;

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

struct Case {
    name: &'static str,
    stmt: Stmt,
    rows: usize,
    // Empty for tasks, whose optional-status OR prevents a status lookup in 4.0.1.
    index_statuses: &'static [&'static str],
}

fn cases() -> Vec<Case> {
    const READY_STATUSES: &[&str] = &["open", "in_progress"];
    let project = RecordId::new("project", "first");
    let now = to_datetime("2026-12-09T00:15:00Z".parse().unwrap()).unwrap();
    let mut cases = Vec::new();
    for (labels, all, ready) in [(vec![], 32, 16), (vec!["x".to_owned()], 22, 12)] {
        for (name, sql) in [
            ("ready in project", READY_IN_PROJECT),
            ("ready everywhere", READY_EVERYWHERE),
            ("claim in project", CANDIDATES_IN_PROJECT),
            ("claim everywhere", CANDIDATES_EVERYWHERE),
        ] {
            for start in [0_i64, 3, 6, 100] {
                cases.push(Case {
                    name,
                    stmt: Stmt::new(sql)
                        .bind(PROJECT, project.clone())
                        .bind(NOW, now)
                        .bind(LABELS, labels.clone())
                        .bind(PAGE, 3_i64)
                        .bind(START, start),
                    rows: if start == 100 { 0 } else { 3 },
                    index_statuses: READY_STATUSES,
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
            for (name, sql, projects) in [
                ("tasks in project", TASKS_IN_PROJECT, 1),
                ("tasks everywhere", TASKS_EVERYWHERE, 2),
            ] {
                cases.push(Case {
                    name,
                    stmt: Stmt::new(sql)
                        .bind(PROJECT, project.clone())
                        .bind(STATUSES, statuses.clone())
                        .bind(LABELS, labels.clone())
                        .bind(CLAIMED_BY, Option::<String>::None),
                    rows: count * projects,
                    index_statuses: &[],
                });
            }
        }
    }
    cases.extend([
        Case {
            name: "claims due",
            stmt: Stmt::new(DUE).bind(NOW, now),
            rows: 8,
            index_statuses: &["in_progress"],
        },
        Case {
            name: "claims held",
            stmt: Stmt::new(HELD),
            rows: 16,
            index_statuses: &["in_progress"],
        },
    ]);
    cases
}

async fn query(conn: &Raw, case: &Case) -> Vec<Json> {
    let rows: Vec<Json> = conn.run(case.stmt.clone()).await.unwrap().take(0).unwrap();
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

            if !case.index_statuses.is_empty() {
                let plan = conn.explain(case.stmt.clone()).await;
                assert!(!plan.contains("TableScan"), "{}:\n{plan}", case.name);
                for status in case.index_statuses {
                    let access = format!("index: task_status_first, access: ['{status}'");
                    assert!(
                        plan.lines()
                            .any(|line| line.contains("IndexScan ") && line.contains(&access)),
                        "{} lacks an index scan for {status}:\n{plan}",
                        case.name
                    );
                }
            }
        }
    });
}
