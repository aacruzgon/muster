//! `SurrealStore` through its public API, on an embedded `mem://` database. Every `Store`
//! method has landed: the reads (S2), the creates, edits and links (S3), the claims (S4), the
//! lifecycle and notes (S5), and search, the change feed, projects, subscriptions and agents
//! (S6); `tests/read.rs`, `tests/write.rs`, `tests/racing_links.rs`, `tests/claim.rs`,
//! `tests/claim_matches_mem.rs`, `tests/lifecycle.rs`, `tests/lifecycle_matches_mem.rs`,
//! `tests/search.rs`, `tests/feed.rs`, `tests/feed_load.rs`, `tests/meta.rs` and
//! `tests/meta_matches_mem.rs` test them.

#[path = "support/runtime.rs"]
mod runtime;

use jiff::Timestamp;
use muster_core::ClockCheck;
use muster_store::migrate::{self, MigrationReport};
use muster_store::schema::{self, MIGRATIONS};
use muster_store::{ConnectOptions, Connection, Credentials, SchemaVersion, Store, SurrealStore};
use runtime::run;

fn mem() -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        "mem://",
        "muster",
        "main",
        Credentials::Unauthenticated,
    ))
}

async fn store() -> SurrealStore {
    let options = mem();
    let conn = Connection::open(&options).await.unwrap();
    let report: MigrationReport = migrate::migrate(&conn).await.unwrap();
    assert_eq!(
        report.applied,
        [
            SchemaVersion(1),
            SchemaVersion(2),
            SchemaVersion(3),
            SchemaVersion(4),
            SchemaVersion(5),
            SchemaVersion(6),
            SchemaVersion(7),
            SchemaVersion(8),
            SchemaVersion(9),
            SchemaVersion(10),
            SchemaVersion(11),
            SchemaVersion(12),
            SchemaVersion(13),
            SchemaVersion(14),
            SchemaVersion(15),
            SchemaVersion(16),
            SchemaVersion(17),
            SchemaVersion(18)
        ]
    );
    assert_eq!(report.after, schema::latest());
    SurrealStore::from_connection(conn, options).await.unwrap()
}

/// `purge_requests` on a new store: there is nothing to purge.
#[test]
fn a_new_store_has_no_requests_to_purge() {
    run(|| async {
        let s = store().await;
        assert_eq!(s.purge_requests(Timestamp::now()).await.unwrap(), 0);
    });
}

#[test]
fn a_new_store_reads_the_clock_guard() {
    run(|| async {
        let s = store().await;
        let reading = s.clock();
        assert_eq!(reading.generation, 1);
        assert_eq!(reading.check, ClockCheck::Ahead);
        assert_eq!(s.check_clock().await.unwrap().check, ClockCheck::Ahead);
        assert_eq!(s.generation(), 1);
    });
}

#[test]
fn the_binary_carries_the_migrations_in_order() {
    assert_eq!(MIGRATIONS.len(), 18);
    assert_eq!(MIGRATIONS[0].name(), "0001_init");
    assert_eq!(MIGRATIONS[1].name(), "0002_task_status_first");
    assert_eq!(MIGRATIONS[2].name(), "0003_event_archive");
    assert_eq!(MIGRATIONS[3].name(), "0004_notices");
    assert_eq!(MIGRATIONS[4].name(), "0005_agents");
    assert_eq!(MIGRATIONS[5].name(), "0006_agy");
    assert_eq!(MIGRATIONS[6].name(), "0007_machines");
    assert_eq!(MIGRATIONS[7].name(), "0008_task_status_order");
    assert_eq!(MIGRATIONS[8].name(), "0009_stopwords");
    assert_eq!(MIGRATIONS[9].name(), "0010_search_long_text");
    assert_eq!(MIGRATIONS[10].name(), "0011_background_change");
    assert_eq!(MIGRATIONS[11].name(), "0012_procedures");
    assert_eq!(MIGRATIONS[12].name(), "0013_task_serves");
    assert_eq!(MIGRATIONS[13].name(), "0014_search_index_cap");
    assert_eq!(MIGRATIONS[14].name(), "0015_notice_detail");
    assert_eq!(MIGRATIONS[15].name(), "0016_claim_lease");
    assert_eq!(MIGRATIONS[16].name(), "0017_background_by_time");
    assert_eq!(MIGRATIONS[17].name(), "0018_task_created_by");
    assert_eq!(schema::latest(), SchemaVersion(18));
}
