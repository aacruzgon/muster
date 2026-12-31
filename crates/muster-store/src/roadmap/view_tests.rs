//! That a plan's one read of a whole project's history is a range of an index.

use muster_testkit::surreal::{ScratchServer, Storage};

use super::*;
use crate::migrate;
use crate::surreal::Connection;
use crate::surreal::tests::{as_user, raw_conn};
use crate::test_runtime::run;

/// Two projects of 30 tasks, each third one made for the one before it.
const SEED: &str = "
    FOR $name IN ['a', 'b'] {
        LET $project = type::record('project', $name);
        CREATE $project SET name = $name;
        FOR $n IN 1..31 {
            CREATE type::record('task', [$name, $n]) SET project = $project, title = 'task',
                serves = IF $n % 3 = 0 { { task: type::record('task', [$name, $n - 1]),
                    step: 'audit', round: 1 } } ELSE { NONE };
        };
    };
";

/// The tasks that runs made are read from `task_serves`, with the bounds bound: read from the
/// table, they would cost a plan the project's whole history.
#[test]
fn what_runs_made_is_read_from_its_index_and_of_one_project() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::SurrealKv).await else {
            return;
        };
        let admin = as_user(&server, server.muster_admin().unwrap());
        let admin = Connection::open(&admin).await.unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        server.sql(SEED).await.unwrap();
        let editor = as_user(&server, server.musterd().unwrap());
        let conn = raw_conn(&Connection::open(&editor).await.unwrap());
        let project: ProjectKey = "a".parse().unwrap();

        let plan = conn.explain(serving_in(&project)).await;
        let scans: Vec<&str> = plan.lines().filter(|l| l.contains("Scan")).collect();
        assert!(
            matches!(scans[..], [scan] if scan.contains("IndexScan") && scan.contains("task_serves")),
            "{plan}"
        );
        let mut found = conn.run(serving_in(&project)).await.unwrap();
        let found = crate::read::rows(&mut found, 0).unwrap().into_iter();
        let found = found.map(|row| decode::<Serving>(row).unwrap().ids().unwrap());
        let found: BTreeSet<(TaskId, TaskId)> = found.collect();
        let id = |n: u32| -> TaskId { format!("a-{n}").parse().unwrap() };
        let made = (1..=10).map(|n| (id(3 * n), id(3 * n - 1)));
        assert_eq!(found, made.collect());
    });
}
