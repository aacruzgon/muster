//! `SurrealStore` through its public API, on an embedded `mem://` database: every `Store`
//! method reaches its task's module and, until that task lands, refuses with its typed
//! "not implemented" error, writing nothing. The reads (S2), the creates, edits and links (S3)
//! and search, the change feed, projects, subscriptions and agents (S6) have landed;
//! `tests/read.rs`, `tests/write.rs`, `tests/racing_links.rs`, `tests/search.rs`,
//! `tests/feed.rs`, `tests/feed_load.rs`, `tests/meta.rs` and `tests/meta_matches_mem.rs` test
//! them.

#[path = "support/runtime.rs"]
mod runtime;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    BlockedOn, ClaimToken, ClockCheck, Credential, ExitCode, IdempotencyKey, Lease, NoteKind,
    Outcome, TaskId,
};
use muster_store::PendingTask::{S4, S5};
use muster_store::migrate::{self, MigrationReport};
use muster_store::schema::{self, MIGRATIONS};
use muster_store::{
    BlockRequest, ClaimRequest, ClaimTarget, CloseRequest, ConnectOptions, Connection, Credentials,
    NotImplemented, RequestHash, SchemaVersion, Store, StoreError, StoredResponse, SurrealStore,
    WriteContext,
};
use runtime::run;

fn mem() -> ConnectOptions {
    ConnectOptions::new("mem://", "muster", "main", Credentials::Unauthenticated)
}

async fn store() -> SurrealStore {
    let options = mem();
    let conn = Connection::open(&options).await.unwrap();
    let report: MigrationReport = migrate::migrate(&conn).await.unwrap();
    assert_eq!(report.applied, [SchemaVersion(1)]);
    assert_eq!(report.after, schema::latest());
    SurrealStore::from_connection(conn, options).await.unwrap()
}

fn ctx() -> WriteContext {
    WriteContext {
        agent: "mac:w-build-3".parse().unwrap(),
        idempotency: IdempotencyKey::new("k-1").unwrap(),
        request_hash: RequestHash([3; 32]),
        now: Timestamp::now(),
    }
}

fn response<T>(_: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    }
}

/// The task and operation a stub's error names, or a panic saying what came instead.
fn pending<T: core::fmt::Debug>(result: Result<T, StoreError>) -> NotImplemented {
    let e = result.unwrap_err();
    assert_eq!(e.exit_code(), ExitCode::Unreachable, "{e:?}");
    let StoreError::Unavailable(source) = &e else {
        panic!("not a stub's error: {e:?}");
    };
    *source
        .downcast_ref::<NotImplemented>()
        .unwrap_or_else(|| panic!("not a stub's error: {source:?}"))
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one table of every Store method, so a missing one is plain to see"
)]
fn every_store_method_names_the_task_that_implements_it() {
    run(|| async {
        let s = store().await;
        let c = ctx();
        let id: TaskId = "uwb-17".parse().unwrap();
        let token = ClaimToken::from_hex("ab".repeat(32)).unwrap();
        let now = Timestamp::now();
        let lease = Lease::new(SignedDuration::from_mins(15)).unwrap();

        let got = [
            (
                pending(
                    s.claim(
                        &c,
                        ClaimRequest {
                            target: ClaimTarget::Task(id.clone()),
                            lease,
                        },
                        &response,
                    )
                    .await,
                ),
                S4,
                "claim",
            ),
            (
                pending(s.renew(&c, &id, &token, lease, &response).await),
                S4,
                "renew",
            ),
            (
                pending(s.release(&c, &id, &token, None, &response).await),
                S4,
                "release",
            ),
            (pending(s.expire_leases(now).await), S4, "expire_leases"),
            (pending(s.expire_all(now).await), S4, "expire_all"),
            (
                pending(
                    s.close(
                        &c,
                        CloseRequest {
                            task: id.clone(),
                            credential: Credential::Force,
                            outcome: Outcome::Done,
                            report: None,
                        },
                        &response,
                    )
                    .await,
                ),
                S5,
                "close",
            ),
            (
                pending(
                    s.block(
                        &c,
                        BlockRequest {
                            task: id.clone(),
                            credential: Credential::NoToken,
                            on: BlockedOn::Person,
                            reason: "why".to_owned(),
                        },
                        &response,
                    )
                    .await,
                ),
                S5,
                "block",
            ),
            (pending(s.unblock(&c, &id, &response).await), S5, "unblock"),
            (
                pending(s.reopen(&c, &id, "why".to_owned(), &response).await),
                S5,
                "reopen",
            ),
            (
                pending(s.defer(&c, &id, None, &response).await),
                S5,
                "defer",
            ),
            (
                pending(
                    s.add_note(&c, &id, NoteKind::Progress, "a note".to_owned(), &response)
                        .await,
                ),
                S5,
                "add_note",
            ),
        ];
        for (err, task, operation) in got {
            assert_eq!(err, NotImplemented { task, operation });
        }
        let e = NotImplemented {
            task: S4,
            operation: "claim",
        };
        assert_eq!(e.to_string(), "not implemented (S4): claim");

        // The keyed writes stored no idempotency record: nothing was written, so the same
        // key again is still refused as not implemented, not replayed.
        assert_eq!(
            pending(s.unblock(&c, &id, &response).await),
            NotImplemented {
                task: S5,
                operation: "unblock"
            }
        );
        // `purge_requests` is real: there is nothing to purge.
        assert_eq!(s.purge_requests(now).await.unwrap(), 0);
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
    assert_eq!(MIGRATIONS.len(), 1);
    assert_eq!(MIGRATIONS[0].name(), "0001_init");
    assert_eq!(schema::latest(), SchemaVersion(1));
}
