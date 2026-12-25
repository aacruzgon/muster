//! What a write of notices costs: its requests, and the plan of its look for repeats (GitHub
//! #260).

use muster_testkit::proxy::{FaultProxy, Request};
use muster_testkit::surreal::{ScratchServer, Storage};

use super::*;
use crate::Store as _;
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

/// A write is three requests up to [`REPEATS`] notices and one more for each further
/// [`REPEATS`], and two when every notice was written before. Sent one by one, a change set
/// told to eight subscribers took 26.
#[test]
fn a_write_is_a_fixed_number_of_requests() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let (proxy, queries) =
            FaultProxy::start_gated(server.addr(), Request::surreal_rpc("query"))
                .await
                .unwrap();
        // Every query goes through at once: the gate only counts them.
        queries.release(10_000);
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        let store = SurrealStore::open(options).await.unwrap();
        let told = |source: &str, count: usize| -> Vec<NewNotice> {
            let one = |n: usize| NewNotice {
                agent: format!("mac:w{n}").parse().unwrap(),
                kind: NoticeKind::Closed,
                task: Some("uwb-1".parse().unwrap()),
                event: None,
                source: source.into(),
                created_at: "2026-11-24T00:00:00Z".parse().unwrap(),
                health: None,
                detail: None,
            };
            (0..count).map(one).collect()
        };
        for (source, count, new, requests) in [
            ("ev1", 8, 8, 3),
            ("ev1", 8, 0, 2),
            ("ev2", REPEATS, REPEATS, 3),
            ("ev3", REPEATS + 1, REPEATS + 1, 4),
        ] {
            let before = queries.arrived();
            let written = store.write_notices(told(source, count)).await.unwrap();
            assert_eq!(written.len(), new, "{source}");
            assert_eq!(queries.arrived() - before, requests, "{count} of {source}");
        }
    });
}

/// The unread inboxes are one request however many agents there are (GitHub #921), and a read
/// position out of range is an error even where the inbox is empty.
#[test]
fn unread_inboxes_are_one_request_and_refuse_a_bad_read_position() {
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let (proxy, queries) =
            FaultProxy::start_gated(server.addr(), Request::surreal_rpc("query"))
                .await
                .unwrap();
        queries.release(10_000);
        let mut options = as_user(&server, server.musterd().unwrap());
        options.endpoint = format!("ws://{}", proxy.address());
        let store = SurrealStore::open(options).await.unwrap();
        let editor = Connection::open(&as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let conn = raw_conn(&editor);
        let seed = "FOR $i IN 0..20 { CREATE agent:['mac', <string> $i] SET kind = 'claude', \
            first_seen = time::now(), last_seen = time::now() }";
        let _ = conn.run(Stmt::new(seed)).await.unwrap().check().unwrap();

        let before = queries.arrived();
        assert_eq!(store.unread_inboxes().await.unwrap().unwrap(), []);
        assert_eq!(queries.arrived() - before, 1);

        let spoil = "UPDATE agent:['mac', '7'] SET inbox_read = -1";
        let _ = conn.run(Stmt::new(spoil)).await.unwrap().check().unwrap();
        let Err(StoreError::Unavailable(source)) = store.unread_inboxes().await else {
            panic!("a negative read position was accepted");
        };
        assert!(
            matches!(source.downcast_ref::<BadNotice>(), Some(BadNotice::Number)),
            "{source}"
        );
    });
}
