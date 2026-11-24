//! `SurrealStore` through its public API, on an embedded `mem://` database: every `Store`
//! method reaches its task's module and, until that task lands, refuses with its typed
//! "not implemented" error, writing nothing.

#[path = "support/runtime.rs"]
mod runtime;

use core::num::NonZeroU32;
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, AgentKind, BlockedOn, ClaimToken, ClockCheck, Credential, ExitCode, IdempotencyKey,
    Lease, Link, LinkKind, NoteKind, NoticeKind, Outcome, Priority, ProjectKey, ProjectName,
    RepoMatch, SearchText, Subscription, TaskId, TaskKind, Title, Versionstamp,
};
use muster_store::PendingTask::{S2, S3, S4, S5, S6};
use muster_store::migrate::{self, MigrationReport};
use muster_store::schema::{self, MIGRATIONS};
use muster_store::{
    AgentReport, BlockRequest, ClaimRequest, ClaimTarget, CloseRequest, ConnectOptions, Connection,
    Credentials, EditGuard, NewTask, NotImplemented, ReadyQuery, RequestHash, SchemaVersion, Store,
    StoreError, StoredResponse, SurrealStore, TaskFilter, TaskPatch, WriteContext,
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
        let other: TaskId = "uwb-18".parse().unwrap();
        let key: ProjectKey = "uwb".parse().unwrap();
        let agent: AgentId = "mac:w-build-3".parse().unwrap();
        let token = ClaimToken::from_hex("ab".repeat(32)).unwrap();
        let one = NonZeroU32::MIN;
        let now = Timestamp::now();
        let link = Link::new(LinkKind::Blocks, id.clone(), other.clone()).unwrap();
        let ready = ReadyQuery {
            project: Some(key.clone()),
            labels: BTreeSet::new(),
            limit: one,
        };
        let new_task = NewTask {
            project: key.clone(),
            title: Title::new("a task").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let subscription = Subscription {
            address: "mac:alancruz-ad".parse().unwrap(),
            project: None,
            notices: BTreeSet::from([NoticeKind::Ready]),
            expires_at: None,
        };
        let repo = RepoMatch::Remote {
            url: "git@github.com:aacruzgon/muster.git".parse().unwrap(),
        };
        let report = AgentReport {
            agent: &agent,
            kind: AgentKind::Claude,
            model: None,
            run: None,
        };
        let text = SearchText::new("relay").unwrap();
        let lease = Lease::new(SignedDuration::from_mins(15)).unwrap();

        let got = [
            (pending(s.ready(&ready, now).await), S2, "ready"),
            (pending(s.task(&id).await), S2, "task"),
            (pending(s.tasks(&TaskFilter::default()).await), S2, "tasks"),
            (pending(s.links(&id, one).await), S2, "links"),
            (pending(s.notes(&id).await), S2, "notes"),
            (pending(s.events(&id).await), S2, "events"),
            (pending(s.status().await), S2, "status"),
            (
                pending(s.create_task(&c, new_task, &response).await),
                S3,
                "create_task",
            ),
            (
                pending(
                    s.edit_task(
                        &c,
                        &id,
                        TaskPatch::default(),
                        EditGuard::RespectClaim,
                        &response,
                    )
                    .await,
                ),
                S3,
                "edit_task",
            ),
            (
                pending(s.link(&c, link.clone(), &response).await),
                S3,
                "link",
            ),
            (pending(s.unlink(&c, link, &response).await), S3, "unlink"),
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
            (pending(s.search(None, &text, one).await), S6, "search"),
            (
                pending(s.changes_since(Versionstamp::ZERO, one).await),
                S6,
                "changes_since",
            ),
            (
                pending(s.deferrals_ended(now, now).await),
                S6,
                "deferrals_ended",
            ),
            (pending(s.projects().await), S6, "projects"),
            (pending(s.project(&key).await), S6, "project"),
            (
                pending(s.project_for_repo(&repo).await),
                S6,
                "project_for_repo",
            ),
            (
                pending(
                    s.create_project(&c, key.clone(), ProjectName::new("uwb").unwrap(), &response)
                        .await,
                ),
                S6,
                "create_project",
            ),
            (
                pending(s.map_repo(&c, &key, repo.clone(), &response).await),
                S6,
                "map_repo",
            ),
            (
                pending(s.subscribe(&c, subscription, &response).await),
                S6,
                "subscribe",
            ),
            (
                pending(s.unsubscribe(&c, &agent, None, &response).await),
                S6,
                "unsubscribe",
            ),
            (pending(s.subscriptions(now).await), S6, "subscriptions"),
            (pending(s.retire_agents(now).await), S6, "retire_agents"),
            (pending(s.touch_agent(report, now).await), S6, "touch_agent"),
        ];
        // Every method but `purge_requests`, which S1 implements.
        assert_eq!(got.len(), 35);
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
