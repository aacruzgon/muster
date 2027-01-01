//! T1's fault proxy between the store's own connection and a real throwaway server: each fault
//! does to `muster-store` what it says (docs/testing.md, "Fault injection"). These were
//! `muster-testkit`'s SDK-level proxy tests; they live here so that only `muster-store` names
//! the `surrealdb` crate (docs/development/rust-style.md, rule 1), and go through the store's
//! connection, as X1 will.
//!
//! The writes are `purge_requests`, a real store transaction, over `request` records root
//! writes; the migration runner's requests stand in for a statement that takes a while. Each
//! test skips without a `surreal` binary, unless `MUSTER_REQUIRE_SURREAL=1`.

#[path = "support/runtime.rs"]
mod runtime;

use std::time::{Duration, Instant};

use jiff::Timestamp;
use muster_store::migrate::{self, MigrateOptions};
use muster_store::schema::{MIGRATIONS, Migration};
use muster_store::{
    ConnectOptions, Connection, Credentials, Password, SchemaVersion, Store, StoreError,
    SurrealStore, TRANSACTION_TIMEOUT, TransactionTimedOut,
};
use muster_testkit::proxy::{FaultProxy, Request};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use runtime::run;
use serde_json::json;

fn options(address: &str, login: &Login) -> ConnectOptions {
    ConnectOptions::new(
        format!("ws://{address}"),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    )
}

/// The deadline of a store whose calls are to be answered: long, since a loaded machine's
/// answers come late, and still the end of a call whose answer never comes.
const PATIENT: Duration = Duration::from_secs(20);

/// A migrated server, a proxy in front of it, and a store signed in as `musterd` through the
/// proxy; `None` to skip.
async fn proxied() -> Option<(ScratchServer, FaultProxy, SurrealStore)> {
    proxied_within(PATIENT).await
}

/// [`proxied`], with this deadline for each of the store's calls.
async fn proxied_within(deadline: Duration) -> Option<(ScratchServer, FaultProxy, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&options(&server.address(), server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let proxy = FaultProxy::start(server.addr()).await.unwrap();
    let mut options = options(&proxy.address(), server.musterd().unwrap());
    options.transaction_timeout = deadline;
    let store = SurrealStore::open(options).await.unwrap();
    Some((server, proxy, store))
}

/// The cutoff every purge uses: the same value each time, so two purges send the same bytes.
fn cutoff() -> Timestamp {
    "2025-01-01T00:00:00Z".parse().unwrap()
}

/// Root writes an old `request` record, `request:['mac:w1', key]`, which a purge deletes.
async fn old_request(server: &ScratchServer, key: &str) {
    server
        .sql(&format!(
            "CREATE request:['mac:w1', '{key}'] SET hash = '{}', \
             response = {{ status: 201, content_type: 'application/json', body: <bytes> '{{}}' }}, \
             created_at = d'2020-01-01T00:00:00Z';",
            "a".repeat(64)
        ))
        .await
        .unwrap();
}

async fn requests(server: &ScratchServer) -> usize {
    server.sql("SELECT * FROM request").await.unwrap()[0]
        .as_array()
        .unwrap()
        .len()
}

#[test]
fn the_store_works_through_the_proxy() {
    run(|| async {
        let Some((server, proxy, store)) = proxied().await else {
            return;
        };
        old_request(&server, "aaaa").await;
        old_request(&server, "bbbb").await;
        assert_eq!(store.purge_requests(cutoff()).await.unwrap(), 2);
        assert_eq!(requests(&server).await, 0);
        assert_eq!(store.schema_drift().await.unwrap(), []);
        store.check_clock().await.unwrap();
        assert!(proxy.bytes_from_client() > 0 && proxy.bytes_from_server() > 0);
        assert_eq!(proxy.cuts(), 0);
    });
}

#[test]
fn delay_slows_a_store_call() {
    run(|| async {
        let deadline = Duration::from_secs(60);
        let Some((_server, proxy, store)) = proxied_within(deadline).await else {
            return;
        };
        proxy.delay(Duration::from_millis(100));
        let started = Instant::now();
        store.check_clock().await.unwrap();
        // At least the `begin`'s round trip, delayed each way.
        assert!(
            started.elapsed() >= Duration::from_millis(200),
            "took {:?}",
            started.elapsed()
        );
        // A delay past the call's deadline, removed once a request waits in it. Which one doesn't
        // matter: the SDK sends some of its own, a `detach` after each call and a ping every 5
        // seconds, and what waits holds up all that comes after it.
        //
        // The first call's `detach` may have been read before `before` is, and wait already: then
        // no more bytes are read until the delay goes, so the wait for them ends by itself.
        proxy.delay(deadline * 10);
        let before = proxy.bytes_from_client();
        let (called, ()) = tokio::join!(store.check_clock(), async {
            let more = async {
                while proxy.bytes_from_client() == before {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(1), more)
                .await
                .ok();
            proxy.delay(Duration::ZERO);
        });
        called.unwrap();
    });
}

/// A server that stops answering (traffic stopped before the call's first byte): the call
/// ends at the deadline with `Unavailable`, and its write isn't committed, then or after.
#[test]
fn a_stalled_server_ends_a_write_at_the_deadline_uncommitted() {
    // Longer than the default, which a loaded machine can take only to open the store.
    const DEADLINE: Duration = TRANSACTION_TIMEOUT.saturating_mul(3);
    run(|| async {
        let Some((server, proxy, store)) = proxied_within(DEADLINE).await else {
            return;
        };
        old_request(&server, "aaaa").await;
        proxy.drop_traffic();
        let before = proxy.bytes_from_client();
        let started = Instant::now();
        // Bounded from outside too, so a store without its deadline fails here, not hangs.
        let e = tokio::time::timeout(Duration::from_secs(60), store.purge_requests(cutoff()))
            .await
            .expect("the store gave up by itself")
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(elapsed >= DEADLINE, "gave up after {elapsed:?}");
        assert_eq!(e.exit_code(), muster_core::ExitCode::Unreachable);
        let StoreError::Unavailable(source) = &e else {
            panic!("{e:?}");
        };
        assert_eq!(
            source.downcast_ref::<TransactionTimedOut>(),
            Some(&TransactionTimedOut { after: DEADLINE })
        );
        // The request reached the proxy and was held there.
        assert!(
            proxy.bytes_from_client() > before,
            "the call reached the proxy"
        );
        assert_eq!(requests(&server).await, 1, "nothing was deleted");
        proxy.forward();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(requests(&server).await, 1, "nothing was deleted after");
        // The store works again once the server answers.
        assert_eq!(store.purge_requests(cutoff()).await.unwrap(), 1);
    });
}

/// Every connection cut: the store's next call never hangs. It fails with `Unavailable`, or,
/// if the SDK has already reconnected (it does so on its own, and replays the session's
/// sign-in and namespace), it succeeds. Either way the same store works again without being
/// reopened, and so does a new one.
#[test]
fn cut_all_never_hangs_a_store_call_and_the_store_recovers() {
    run(|| async {
        let Some((server, proxy, store)) = proxied().await else {
            return;
        };
        store.check_clock().await.unwrap();
        let connections = proxy.connections();
        proxy.cut_all();
        let next = tokio::time::timeout(Duration::from_secs(60), store.check_clock())
            .await
            .expect("the call never hangs");
        if let Err(e) = &next {
            assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
        }
        assert!(proxy.cuts() >= 1);
        let mut recovered = false;
        for _ in 0..50 {
            if store.check_clock().await.is_ok() {
                recovered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(recovered, "the same store works again");
        assert!(proxy.connections() > connections, "over a new connection");
        let fresh = SurrealStore::open(options(&proxy.address(), server.musterd().unwrap()))
            .await
            .unwrap();
        fresh.check_clock().await.unwrap();
    });
}

/// The whole transaction reached the server, its commit included, and the answer to the
/// commit was lost: the write committed and the store reports a failure. This is what the
/// idempotency record is for (X1). The proxy cuts the connection when the commit's answer
/// arrives, before any of it is forwarded, so the commit was made before the cut, whatever else
/// the connection sent.
#[test]
fn a_write_sent_in_full_commits_but_its_answer_is_lost() {
    run(|| async {
        let Some((server, proxy, store)) = proxied().await else {
            return;
        };
        store.check_clock().await.unwrap(); // warm up
        old_request(&server, "aaaa").await;
        proxy.lose_answer(Request::surreal_rpc("commit"));
        let lost = store.purge_requests(cutoff()).await;
        assert!(lost.is_err(), "the answer was lost: {lost:?}");
        assert_eq!(proxy.cuts(), 1);
        assert_eq!(proxy.lost_answers().len(), 1, "the commit's answer");
        assert!(!proxy.cut_is_armed());
        assert_eq!(
            requests(&server).await,
            0,
            "the write the store never heard about was committed"
        );
    });
}

/// The cut keeps the server's side open for its grace, so a request that takes a while still
/// commits. SurrealDB cancels a request whose connection closes, so without the grace this one
/// would be lost (T1's audit). The request is a migration's: the runner sends it outside any
/// transaction, as one request.
///
/// The cut is keyed on the request itself ([`FaultProxy::cut_after`]), so another request on
/// the connection can't move it: a read beside it, as the SDK's own ping might be, is sent
/// inside the cut's window on purpose. With the byte count this test used before, measured
/// from an earlier request, that read made the cut land inside the slow request every time,
/// and the request never ran.
#[test]
fn a_slow_request_whose_answer_is_lost_still_commits_within_the_grace() {
    // It sleeps for longer than the proxy's usual grace of 300 ms, then writes: it commits only
    // under the grace set here. The `sleep` function, not the `SLEEP` statement, which needs a
    // root user: refused to this one, it leaves the statements after it to run at once. So the
    // record also says whether the request waited.
    const SLOW: Migration = Migration::new(
        SchemaVersion(2),
        "0002_slow",
        "LET $from = time::now(); sleep(1s); \
         CREATE probe:slow SET n = 222, waited = time::now() - $from >= 500ms;\n",
    );
    // Far more than a loaded machine needs, since the server cancels the request when it ends.
    const GRACE: Duration = Duration::from_mins(10);
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let admin = Connection::open(&options(&proxy.address(), server.muster_admin().unwrap()))
            .await
            .unwrap();
        let quick = MigrateOptions {
            settle_timeout: Duration::from_secs(30),
            poll_every: Duration::from_millis(20),
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..1], quick)
            .await
            .unwrap();
        server.sql("DEFINE TABLE probe SCHEMALESS").await.unwrap();

        // The runner reads the records, then sends the request; the cut comes as soon as the
        // request has gone, so the store gets no answer, and the read beside it may get none.
        proxy.cut_grace(GRACE);
        proxy.cut_after(Request::surreal_query("CREATE probe:slow"));
        let slow = [MIGRATIONS[0], SLOW];
        let (lost, _) = tokio::join!(
            migrate::migrate_with(&admin, &slow, quick),
            migrate::applied(&admin),
        );
        assert_eq!(proxy.cuts(), 1, "the cut fired: {lost:?}");
        assert!(!proxy.cut_is_armed());
        assert!(lost.is_err(), "the answer was lost: {lost:?}");

        let committed = async {
            loop {
                let read = server.sql("SELECT VALUE [n, waited] FROM probe:slow");
                let records = read.await.unwrap();
                if records != vec![json!([])] {
                    break records;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        // The limit only ends the wait for a request that was cancelled.
        let records = tokio::time::timeout(Duration::from_secs(60), committed)
            .await
            .expect("the slow request committed within the grace");
        assert_eq!(records, vec![json!([[222, true]])], "after its wait");
    });
}

#[test]
fn temporary_old_test_on_a_stalled_runner() {
    // It sleeps 100 ms, well inside the 300 ms grace, then writes.
    const SLOW: Migration = Migration::new(
        SchemaVersion(2),
        "0002_slow",
        "sleep(2s); SLEEP 100ms; CREATE probe:slow SET n = 222;\n",
    );
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let admin = Connection::open(&options(&proxy.address(), server.muster_admin().unwrap()))
            .await
            .unwrap();
        let quick = MigrateOptions {
            settle_timeout: Duration::from_secs(30),
            poll_every: Duration::from_millis(20),
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..1], quick)
            .await
            .unwrap();
        server.sql("DEFINE TABLE probe SCHEMALESS").await.unwrap();

        // The runner reads the records, then sends the request; the cut comes as soon as the
        // request has gone, so the store gets no answer, and the read beside it may get none.
        proxy.cut_after(Request::surreal_query("CREATE probe:slow"));
        let slow = [MIGRATIONS[0], SLOW];
        let (lost, _) = tokio::join!(
            migrate::migrate_with(&admin, &slow, quick),
            migrate::applied(&admin),
        );
        assert_eq!(proxy.cuts(), 1, "the cut fired: {lost:?}");
        assert!(!proxy.cut_is_armed());
        assert!(lost.is_err(), "the answer was lost: {lost:?}");

        let mut committed = false;
        for _ in 0..40 {
            if server.sql("SELECT VALUE n FROM probe:slow").await.unwrap() == vec![json!([222])] {
                committed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(committed, "the slow request committed within the grace");
    });
}

#[test]
fn temporary_old_test_with_no_grace() {
    // It sleeps 100 ms, well inside the 300 ms grace, then writes.
    const SLOW: Migration = Migration::new(
        SchemaVersion(2),
        "0002_slow",
        "SLEEP 100ms; CREATE probe:slow SET n = 222;\n",
    );
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let admin = Connection::open(&options(&proxy.address(), server.muster_admin().unwrap()))
            .await
            .unwrap();
        let quick = MigrateOptions {
            settle_timeout: Duration::from_secs(30),
            poll_every: Duration::from_millis(20),
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..1], quick)
            .await
            .unwrap();
        server.sql("DEFINE TABLE probe SCHEMALESS").await.unwrap();

        // The runner reads the records, then sends the request; the cut comes as soon as the
        // request has gone, so the store gets no answer, and the read beside it may get none.
        proxy.temporary_mistake(Duration::ZERO);
        proxy.cut_after(Request::surreal_query("CREATE probe:slow"));
        let slow = [MIGRATIONS[0], SLOW];
        let (lost, _) = tokio::join!(
            migrate::migrate_with(&admin, &slow, quick),
            migrate::applied(&admin),
        );
        assert_eq!(proxy.cuts(), 1, "the cut fired: {lost:?}");
        assert!(!proxy.cut_is_armed());
        assert!(lost.is_err(), "the answer was lost: {lost:?}");

        let mut committed = false;
        for _ in 0..40 {
            if server.sql("SELECT VALUE n FROM probe:slow").await.unwrap() == vec![json!([222])] {
                committed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(committed, "the slow request committed within the grace");
    });
}

#[test]
fn temporary_new_test_on_a_stalled_runner() {
    // It sleeps for longer than the proxy's usual grace of 300 ms, then writes: it commits only
    // under the grace set here. The `sleep` function, not the `SLEEP` statement, which needs a
    // root user: refused to this one, it leaves the statements after it to run at once. So the
    // record also says whether the request waited.
    const SLOW: Migration = Migration::new(
        SchemaVersion(2),
        "0002_slow",
        "LET $from = time::now(); sleep(2s); sleep(1s); \
         CREATE probe:slow SET n = 222, waited = time::now() - $from >= 500ms;\n",
    );
    // Far more than a loaded machine needs, since the server cancels the request when it ends.
    const GRACE: Duration = Duration::from_mins(10);
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let admin = Connection::open(&options(&proxy.address(), server.muster_admin().unwrap()))
            .await
            .unwrap();
        let quick = MigrateOptions {
            settle_timeout: Duration::from_secs(30),
            poll_every: Duration::from_millis(20),
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..1], quick)
            .await
            .unwrap();
        server.sql("DEFINE TABLE probe SCHEMALESS").await.unwrap();

        // The runner reads the records, then sends the request; the cut comes as soon as the
        // request has gone, so the store gets no answer, and the read beside it may get none.
        proxy.cut_grace(GRACE);
        proxy.cut_after(Request::surreal_query("CREATE probe:slow"));
        let slow = [MIGRATIONS[0], SLOW];
        let (lost, _) = tokio::join!(
            migrate::migrate_with(&admin, &slow, quick),
            migrate::applied(&admin),
        );
        assert_eq!(proxy.cuts(), 1, "the cut fired: {lost:?}");
        assert!(!proxy.cut_is_armed());
        assert!(lost.is_err(), "the answer was lost: {lost:?}");

        let committed = async {
            loop {
                let read = server.sql("SELECT VALUE [n, waited] FROM probe:slow");
                let records = read.await.unwrap();
                if records != vec![json!([])] {
                    break records;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        // The limit only ends the wait for a request that was cancelled.
        let records = tokio::time::timeout(Duration::from_secs(60), committed)
            .await
            .expect("the slow request committed within the grace");
        assert_eq!(records, vec![json!([[222, true]])], "after its wait");
    });
}

#[test]
fn temporary_new_test_with_the_set_grace_ignored() {
    // It sleeps for longer than the proxy's usual grace of 300 ms, then writes: it commits only
    // under the grace set here. The `sleep` function, not the `SLEEP` statement, which needs a
    // root user: refused to this one, it leaves the statements after it to run at once. So the
    // record also says whether the request waited.
    const SLOW: Migration = Migration::new(
        SchemaVersion(2),
        "0002_slow",
        "LET $from = time::now(); sleep(1s); \
         CREATE probe:slow SET n = 222, waited = time::now() - $from >= 500ms;\n",
    );
    // Far more than a loaded machine needs, since the server cancels the request when it ends.
    const GRACE: Duration = Duration::from_mins(10);
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let admin = Connection::open(&options(&proxy.address(), server.muster_admin().unwrap()))
            .await
            .unwrap();
        let quick = MigrateOptions {
            settle_timeout: Duration::from_secs(30),
            poll_every: Duration::from_millis(20),
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..1], quick)
            .await
            .unwrap();
        server.sql("DEFINE TABLE probe SCHEMALESS").await.unwrap();

        // The runner reads the records, then sends the request; the cut comes as soon as the
        // request has gone, so the store gets no answer, and the read beside it may get none.
        proxy.cut_grace(GRACE);
        proxy.temporary_mistake(Duration::from_millis(300));
        proxy.cut_after(Request::surreal_query("CREATE probe:slow"));
        let slow = [MIGRATIONS[0], SLOW];
        let (lost, _) = tokio::join!(
            migrate::migrate_with(&admin, &slow, quick),
            migrate::applied(&admin),
        );
        assert_eq!(proxy.cuts(), 1, "the cut fired: {lost:?}");
        assert!(!proxy.cut_is_armed());
        assert!(lost.is_err(), "the answer was lost: {lost:?}");

        let committed = async {
            loop {
                let read = server.sql("SELECT VALUE [n, waited] FROM probe:slow");
                let records = read.await.unwrap();
                if records != vec![json!([])] {
                    break records;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        // The limit only ends the wait for a request that was cancelled.
        let records = tokio::time::timeout(Duration::from_secs(60), committed)
            .await
            .expect("the slow request committed within the grace");
        assert_eq!(records, vec![json!([[222, true]])], "after its wait");
    });
}

#[test]
fn temporary_new_test_with_no_grace() {
    // It sleeps for longer than the proxy's usual grace of 300 ms, then writes: it commits only
    // under the grace set here. The `sleep` function, not the `SLEEP` statement, which needs a
    // root user: refused to this one, it leaves the statements after it to run at once. So the
    // record also says whether the request waited.
    const SLOW: Migration = Migration::new(
        SchemaVersion(2),
        "0002_slow",
        "LET $from = time::now(); sleep(1s); \
         CREATE probe:slow SET n = 222, waited = time::now() - $from >= 500ms;\n",
    );
    // Far more than a loaded machine needs, since the server cancels the request when it ends.
    const GRACE: Duration = Duration::from_mins(10);
    run(|| async {
        let Some(server) = ScratchServer::start_or_skip(Storage::Memory).await else {
            return;
        };
        let proxy = FaultProxy::start(server.addr()).await.unwrap();
        let admin = Connection::open(&options(&proxy.address(), server.muster_admin().unwrap()))
            .await
            .unwrap();
        let quick = MigrateOptions {
            settle_timeout: Duration::from_secs(30),
            poll_every: Duration::from_millis(20),
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..1], quick)
            .await
            .unwrap();
        server.sql("DEFINE TABLE probe SCHEMALESS").await.unwrap();

        // The runner reads the records, then sends the request; the cut comes as soon as the
        // request has gone, so the store gets no answer, and the read beside it may get none.
        proxy.cut_grace(GRACE);
        proxy.temporary_mistake(Duration::ZERO);
        proxy.cut_after(Request::surreal_query("CREATE probe:slow"));
        let slow = [MIGRATIONS[0], SLOW];
        let (lost, _) = tokio::join!(
            migrate::migrate_with(&admin, &slow, quick),
            migrate::applied(&admin),
        );
        assert_eq!(proxy.cuts(), 1, "the cut fired: {lost:?}");
        assert!(!proxy.cut_is_armed());
        assert!(lost.is_err(), "the answer was lost: {lost:?}");

        let committed = async {
            loop {
                let read = server.sql("SELECT VALUE [n, waited] FROM probe:slow");
                let records = read.await.unwrap();
                if records != vec![json!([])] {
                    break records;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        // The limit only ends the wait for a request that was cancelled.
        let records = tokio::time::timeout(Duration::from_secs(60), committed)
            .await
            .expect("the slow request committed within the grace");
        assert_eq!(records, vec![json!([[222, true]])], "after its wait");
    });
}

/// The cut is keyed on the commit: a count of bytes would cut whatever the connection sent next,
/// and a ping of the SDK's could take the cut and leave the write to go through on a new
/// connection.
#[test]
fn a_write_cut_short_is_not_applied() {
    run(|| async {
        let Some((server, proxy, store)) = proxied().await else {
            return;
        };
        store.check_clock().await.unwrap();
        old_request(&server, "aaaa").await;
        proxy.cut_short(Request::surreal_rpc("commit"));
        let lost = store.purge_requests(cutoff()).await;
        assert!(lost.is_err(), "the commit never arrived whole: {lost:?}");
        assert_eq!(proxy.cuts(), 1);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(requests(&server).await, 1, "half a request writes nothing");
    });
}

/// The notifier's ready scan reads every candidate, so its pages have a call's time each and not
/// together: with each page's query held on its way, the pages take longer together than the
/// store's deadline, and the scan still lists every task (GitHub #353). Control: `ready` of the
/// same tasks, one call, runs past its deadline. The hold is a tenth of the deadline, so a page
/// on a starved machine still has the rest.
#[test]
fn the_ready_scan_outlasts_a_calls_deadline() {
    const TASKS: usize = 2000;
    const DEADLINE: Duration = Duration::from_secs(8);
    /// Ten full pages and an empty one.
    const PAGES: u32 = 11;
    const HOLD: Duration = Duration::from_millis(800);
    const { assert!(HOLD.as_millis() * PAGES as u128 > DEADLINE.as_millis()) };
    run(|| async {
        let Some((server, _, _)) = proxied().await else {
            return;
        };
        server
            .sql(&format!(
                "CREATE project:scan SET name = 'scan'; \
                 INSERT INTO task array::map(array::range(1, {}), |$n| {{ \
                   id: type::record('task', ['scan', $n]), project: project:scan, \
                   title: 'ready', priority: $n % 5 }}) RETURN NONE;",
                TASKS + 1
            ))
            .await
            .unwrap();
        // A page's query of ids, which every page sends: an empty page sends no other.
        let page = Request::surreal_query("SELECT VALUE id FROM (SELECT id, priority");
        let (proxy, gate) = FaultProxy::start_gated(server.addr(), page).await.unwrap();
        let mut slow = options(&proxy.address(), server.musterd().unwrap());
        slow.transaction_timeout = DEADLINE;
        let store = SurrealStore::open(slow).await.unwrap();
        let held = std::sync::Arc::clone(&gate);
        let holding = tokio::spawn(async move {
            let mut released = 0;
            loop {
                while held.arrived() <= released {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(HOLD).await;
                held.release(1);
                released += 1;
            }
        });

        let started = Instant::now();
        let scanned = store.ready_revisions(Timestamp::now()).await.unwrap();
        assert_eq!(gate.arrived(), u64::from(PAGES), "every page was held");
        assert!(started.elapsed() > DEADLINE);
        assert_eq!(scanned.len(), TASKS);
        assert!(
            scanned.is_sorted_by(|a, b| a.0 < b.0),
            "in id order, once each"
        );

        let all = muster_store::ReadyQuery {
            project: None,
            labels: std::collections::BTreeSet::new(),
            limit: core::num::NonZeroU32::MAX,
        };
        let refused = store.ready(&all, Timestamp::now()).await.unwrap_err();
        assert!(
            matches!(&refused, StoreError::Unavailable(e) if e.is::<TransactionTimedOut>()),
            "{refused:?}"
        );
        holding.abort();
    });
}
