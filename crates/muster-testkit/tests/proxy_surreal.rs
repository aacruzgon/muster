//! The fault proxy between the `surrealdb` SDK and a real throwaway server: each fault does
//! what it says to a real client. Skips without a `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`.

use std::time::{Duration, Instant};

use muster_testkit::proxy::FaultProxy;
use muster_testkit::surreal::{DATABASE, NAMESPACE, ScratchServer, Storage};
use serde_json::json;
use surrealdb::Surreal;
use surrealdb::engine::remote::ws::{Client, Ws};
use surrealdb::opt::auth::Root;

async fn server_and_proxy() -> Option<(ScratchServer, FaultProxy)> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    server.sql("DEFINE TABLE probe SCHEMALESS").await.unwrap();
    let proxy = FaultProxy::start(server.addr()).await.unwrap();
    Some((server, proxy))
}

/// A root session through `address`, on the production namespace and database.
async fn connect(server: &ScratchServer, address: &str) -> Surreal<Client> {
    let db = Surreal::new::<Ws>(address).await.unwrap();
    db.signin(Root {
        username: server.root().username.clone(),
        password: server.root().password.clone(),
    })
    .await
    .unwrap();
    db.use_ns(NAMESPACE).use_db(DATABASE).await.unwrap();
    db
}

async fn count_rows(server: &ScratchServer, table: &str) -> usize {
    let rows = server.sql(&format!("SELECT * FROM {table}")).await.unwrap();
    rows[0].as_array().unwrap().len()
}

#[tokio::test]
async fn the_sdk_works_through_the_proxy() {
    let Some((server, proxy)) = server_and_proxy().await else {
        return;
    };
    let db = connect(&server, &proxy.address()).await;
    db.query("CREATE probe:1 SET n = 1")
        .await
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(
        server.sql("SELECT VALUE n FROM probe").await.unwrap(),
        vec![json!([1])]
    );
    assert!(proxy.bytes_from_client() > 0 && proxy.bytes_from_server() > 0);
    assert_eq!(proxy.cuts(), 0);
}

#[tokio::test]
async fn delay_slows_a_query() {
    let Some((server, proxy)) = server_and_proxy().await else {
        return;
    };
    let db = connect(&server, &proxy.address()).await;
    proxy.delay(Duration::from_millis(250));
    let started = Instant::now();
    db.query("RETURN 1").await.unwrap().check().unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(500),
        "took {:?}",
        started.elapsed()
    );
    proxy.delay(Duration::ZERO);
    let started = Instant::now();
    db.query("RETURN 1").await.unwrap().check().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn dropped_traffic_stalls_a_query_until_forwarding_resumes() {
    let Some((server, proxy)) = server_and_proxy().await else {
        return;
    };
    let db = connect(&server, &proxy.address()).await;
    let before = proxy.bytes_from_client();
    proxy.drop_traffic();

    let write = tokio::spawn({
        let db = db.clone();
        async move {
            db.query("CREATE probe:stalled SET n = 1")
                .await
                .unwrap()
                .check()
                .unwrap();
        }
    });
    // The request reached the proxy, and the write has not reached the server.
    for _ in 0..500 {
        if proxy.bytes_from_client() > before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        proxy.bytes_from_client() > before,
        "the request reached the proxy"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!write.is_finished(), "the client is still waiting");
    assert_eq!(
        count_rows(&server, "probe").await,
        0,
        "nothing reached the server"
    );

    proxy.forward();
    tokio::time::timeout(Duration::from_secs(10), write)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count_rows(&server, "probe").await, 1);
}

#[tokio::test]
async fn cut_all_ends_the_sdk_session_and_a_new_one_works() {
    let Some((server, proxy)) = server_and_proxy().await else {
        return;
    };
    let db = connect(&server, &proxy.address()).await;
    db.query("RETURN 1").await.unwrap().check().unwrap();

    proxy.cut_all();
    let after = tokio::time::timeout(Duration::from_secs(10), db.query("RETURN 2"))
        .await
        .unwrap();
    assert!(after.is_err(), "a query on a cut connection fails");
    assert!(proxy.cuts() >= 1);

    let fresh = connect(&server, &proxy.address()).await;
    fresh.query("RETURN 3").await.unwrap().check().unwrap();
}

/// The bytes the proxy reads from the client while `work` runs.
async fn client_bytes_during<F: std::future::Future>(
    proxy: &FaultProxy,
    work: F,
) -> (F::Output, u64) {
    let before = proxy.bytes_from_client();
    let out = work.await;
    (out, proxy.bytes_from_client() - before)
}

#[tokio::test]
async fn a_write_sent_in_full_commits_but_its_answer_is_lost() {
    let Some((server, proxy)) = server_and_proxy().await else {
        return;
    };
    let db = connect(&server, &proxy.address()).await;
    db.query("RETURN 0").await.unwrap().check().unwrap(); // warm up

    // Measure what one statement of this shape costs on the wire. The second statement
    // below has the same length, so the same number of bytes.
    let ((), size) = client_bytes_during(&proxy, async {
        db.query("CREATE probe:aaaa SET n = 1")
            .await
            .unwrap()
            .check()
            .unwrap();
    })
    .await;
    assert!(size > 0, "the first write crossed the proxy");

    let size = usize::try_from(size).unwrap();
    proxy.cut_next_after(size);
    let sent = proxy.bytes_from_client();
    let lost = tokio::time::timeout(
        Duration::from_secs(10),
        db.query("CREATE probe:bbbb SET n = 2"),
    )
    .await
    .unwrap();

    // The client got no answer, the proxy saw the whole request and cut once, and the write
    // is in the database anyway: the client can't tell, which is what an idempotency key is for.
    assert!(lost.is_err(), "the answer was lost");
    assert_eq!(proxy.cuts(), 1);
    assert!(!proxy.cut_is_armed());
    assert_eq!(
        proxy.bytes_from_client() - sent,
        u64::try_from(size).unwrap()
    );
    let mut committed = false;
    for _ in 0..100 {
        let lost_row = server.sql("SELECT VALUE n FROM probe:bbbb").await.unwrap();
        if lost_row == vec![json!([2])] {
            committed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        committed,
        "the write the client never heard about was committed"
    );
}

/// The cut keeps the server's side open for its grace, so a write that takes a while to run
/// still commits. SurrealDB cancels a request whose connection closes, so without the grace
/// this write would be lost, not committed (T1's audit: removing the grace failed no other
/// test).
#[tokio::test]
async fn a_slow_write_whose_answer_is_lost_still_commits_within_the_grace() {
    let Some((server, proxy)) = server_and_proxy().await else {
        return;
    };
    let db = connect(&server, &proxy.address()).await;
    db.query("RETURN 0").await.unwrap().check().unwrap();

    // 100 ms of work, well inside the 300 ms grace.
    let ((), size) = client_bytes_during(&proxy, async {
        db.query("SLEEP 100ms; CREATE probe:aaaa SET n = 1")
            .await
            .unwrap()
            .check()
            .unwrap();
    })
    .await;
    proxy.cut_next_after(usize::try_from(size).unwrap());
    let lost = tokio::time::timeout(
        Duration::from_secs(10),
        db.query("SLEEP 100ms; CREATE probe:bbbb SET n = 2"),
    )
    .await
    .unwrap();
    assert!(lost.is_err(), "the answer was lost");
    assert_eq!(proxy.cuts(), 1);

    let mut committed = false;
    for _ in 0..40 {
        if server.sql("SELECT VALUE n FROM probe:bbbb").await.unwrap() == vec![json!([2])] {
            committed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(committed, "the slow write committed within the grace");
}

#[tokio::test]
async fn a_write_cut_short_is_not_applied() {
    let Some((server, proxy)) = server_and_proxy().await else {
        return;
    };
    let db = connect(&server, &proxy.address()).await;
    db.query("RETURN 0").await.unwrap().check().unwrap();

    proxy.cut_next_after(8); // a few bytes of the frame, not all of it
    let lost = tokio::time::timeout(
        Duration::from_secs(10),
        db.query("CREATE probe:short SET n = 1"),
    )
    .await
    .unwrap();
    assert!(lost.is_err());
    assert_eq!(proxy.cuts(), 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        count_rows(&server, "probe").await,
        0,
        "half a request writes nothing"
    );
}
