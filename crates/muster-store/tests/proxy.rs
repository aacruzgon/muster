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
use muster_testkit::proxy::FaultProxy;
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

/// A migrated server, a proxy in front of it, and a store signed in as `musterd` through the
/// proxy; `None` to skip.
async fn proxied() -> Option<(ScratchServer, FaultProxy, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&options(&server.address(), server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let proxy = FaultProxy::start(server.addr()).await.unwrap();
    let store = SurrealStore::open(options(&proxy.address(), server.musterd().unwrap()))
        .await
        .unwrap();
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

/// The bytes the proxy reads from the client while `work` runs.
async fn client_bytes_during<F: Future>(proxy: &FaultProxy, work: F) -> (F::Output, u64) {
    let before = proxy.bytes_from_client();
    let out = work.await;
    (out, proxy.bytes_from_client() - before)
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
        let Some((_server, proxy, store)) = proxied().await else {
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
        proxy.delay(Duration::ZERO);
        let started = Instant::now();
        store.check_clock().await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "took {:?}",
            started.elapsed()
        );
    });
}

/// A server that stops answering (traffic stopped before the call's first byte): the call
/// ends at the deadline with `Unavailable`, and its write isn't committed, then or after.
#[test]
fn a_stalled_server_ends_a_write_at_the_deadline_uncommitted() {
    run(|| async {
        let Some((server, proxy, store)) = proxied().await else {
            return;
        };
        old_request(&server, "aaaa").await;
        proxy.drop_traffic();
        let before = proxy.bytes_from_client();
        let started = Instant::now();
        // Bounded from outside too, so a store without its deadline fails here, not hangs.
        let e = tokio::time::timeout(TRANSACTION_TIMEOUT * 5, store.purge_requests(cutoff()))
            .await
            .expect("the store gave up by itself")
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= TRANSACTION_TIMEOUT
                && elapsed < TRANSACTION_TIMEOUT + Duration::from_secs(1),
            "gave up after {elapsed:?}"
        );
        assert_eq!(e.exit_code(), muster_core::ExitCode::Unreachable);
        let StoreError::Unavailable(source) = &e else {
            panic!("{e:?}");
        };
        assert_eq!(
            source.downcast_ref::<TransactionTimedOut>(),
            Some(&TransactionTimedOut {
                after: TRANSACTION_TIMEOUT
            })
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
        let next = tokio::time::timeout(TRANSACTION_TIMEOUT * 2, store.check_clock())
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
/// idempotency record is for (X1).
#[test]
fn a_write_sent_in_full_commits_but_its_answer_is_lost() {
    run(|| async {
        let Some((server, proxy, store)) = proxied().await else {
            return;
        };
        store.check_clock().await.unwrap(); // warm up

        // What one purge of one record costs on the wire; the second purge has the same
        // cutoff, so the same bytes.
        old_request(&server, "aaaa").await;
        let (n, size) = client_bytes_during(&proxy, store.purge_requests(cutoff())).await;
        assert_eq!(n.unwrap(), 1);
        assert!(size > 0, "the first purge crossed the proxy");

        old_request(&server, "bbbb").await;
        proxy.cut_next_after(usize::try_from(size).unwrap());
        let sent = proxy.bytes_from_client();
        let lost = store.purge_requests(cutoff()).await;
        assert!(lost.is_err(), "the answer was lost: {lost:?}");
        assert_eq!(proxy.cuts(), 1);
        assert!(!proxy.cut_is_armed());
        // The whole transaction crossed before the cut; after it the SDK reconnects and
        // replays its session (sign-in, namespace), which the proxy counts too.
        assert!(proxy.bytes_from_client() - sent >= size);
        let mut committed = false;
        for _ in 0..100 {
            if requests(&server).await == 0 {
                committed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            committed,
            "the write the store never heard about was committed"
        );
    });
}

/// The cut keeps the server's side open for its grace, so a request that takes a while still
/// commits. SurrealDB cancels a request whose connection closes, so without the grace this one
/// would be lost (T1's audit). The request is a migration's: the runner sends it outside any
/// transaction, as one request.
#[test]
fn a_slow_request_whose_answer_is_lost_still_commits_within_the_grace() {
    // Two requests of the same length: one that fails, to measure the bytes up to and
    // including it, and one that sleeps 100 ms, well inside the 300 ms grace, then writes.
    const FAILS: Migration = Migration::new(
        SchemaVersion(2),
        "0002_slow",
        "SLEEP 100ms; THROW 'measuring the request';\n",
    );
    const SLOW: Migration = Migration::new(
        SchemaVersion(2),
        "0002_slow",
        "SLEEP 100ms; CREATE probe:slow SET n = 222;\n",
    );
    assert_eq!(FAILS.text().len(), SLOW.text().len());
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

        // The runner reads the records, then sends the request; the failing one stops there.
        let (failed, size) = client_bytes_during(
            &proxy,
            migrate::migrate_with(&admin, &[MIGRATIONS[0], FAILS], quick),
        )
        .await;
        assert!(
            matches!(
                failed,
                Err(migrate::MigrateError::Statement { request: 0, .. })
            ),
            "{failed:?}"
        );
        proxy.cut_next_after(usize::try_from(size).unwrap());
        let lost = migrate::migrate_with(&admin, &[MIGRATIONS[0], SLOW], quick).await;
        assert_eq!(proxy.cuts(), 1, "the cut fired: {lost:?}");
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
fn a_write_cut_short_is_not_applied() {
    run(|| async {
        let Some((server, proxy, store)) = proxied().await else {
            return;
        };
        store.check_clock().await.unwrap();
        old_request(&server, "aaaa").await;
        proxy.cut_next_after(8); // a few bytes of the first frame, not all of it
        let lost = store.purge_requests(cutoff()).await;
        assert!(lost.is_err());
        assert_eq!(proxy.cuts(), 1);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(requests(&server).await, 1, "half a request writes nothing");
    });
}
