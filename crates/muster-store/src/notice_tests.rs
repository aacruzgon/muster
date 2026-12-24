//! The plan of the write's look for repeats (GitHub #260).

use muster_testkit::surreal::{ScratchServer, Storage};

use super::*;
use crate::migrate;
use crate::surreal::Connection;
use crate::surreal::tests::{as_user, raw_conn};
use crate::test_runtime::run;

/// Each lookup of a request that looks for several repeats reads one entry of `notice_once`,
/// for a notice that names no task too. Asked in a closure over the notices, 4.0.1 scans the
/// table for each: 140 ms with 60,000 notices, where the notifier makes one write after another.
#[test]
fn each_repeat_is_looked_up_in_the_index() {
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
        let task: TaskId = "uwb-1".parse().unwrap();
        for task in [Some(task_record(&task)), None] {
            let row = WantedRow {
                agent: "mac:w1".into(),
                kind: "closed".into(),
                task,
                source: "ev1".into(),
            };
            let stmt = Stmt::for_each(REPEAT, 1).bind(WANTED, vec![row]);
            let plan = conn.explain(stmt).await;
            let scan = plan.lines().last().unwrap_or_default();
            assert!(scan.trim_start().starts_with("IndexScan"), "{plan}");
            assert!(scan.contains("notice_once"), "{plan}");
            assert!(!plan.contains("Filter"), "{plan}");
        }
    });
}
