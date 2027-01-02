//! The schema, its guards, the schema check and the migration runner against a real
//! `surreal start` (4.0.1), T1's `ScratchServer`, provisioned as production is: `muster`/`main`
//! defined `STRICT`, and the database users docs/security.md defines, `muster_admin` (owner)
//! to migrate and `musterd` (editor) to serve. Root, through `ScratchServer::sql`, checks what
//! landed.
//!
//! Each test skips, with a message, when there is no `surreal` binary (`MUSTER_SURREAL_BIN`,
//! then `PATH`), unless `MUSTER_REQUIRE_SURREAL=1`, which CI sets, and then it fails.

#[path = "support/runtime.rs"]
mod runtime;

use jiff::Timestamp;
use muster_core::{AgentKind, ClockCheck, IdempotencyKey, Project, ProjectName};
use muster_store::migrate::{self, MigrateError, WrongSchemaVersion};
use muster_store::schema::{Change, DefinitionKind, MIGRATIONS};
use muster_store::{
    AgentReport, AgentScope, ConnectOptions, Connection, Credentials, Password, RequestHash,
    RoadmapQuery, SchemaVersion, Store, StoreError, StoredResponse, SurrealStore, WriteContext,
    Written,
};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage, SurrealError};
use runtime::run;
use serde_json::json;

fn as_user(server: &ScratchServer, login: &Login) -> ConnectOptions {
    muster_testkit::surreal::patient(ConnectOptions::new(
        format!("ws://{}", server.address()),
        NAMESPACE,
        DATABASE,
        Credentials::Database {
            username: login.username.clone(),
            password: Password::new(login.password.clone()),
        },
    ))
}

/// A server, and `muster_admin`'s connection to it; `None` to skip.
async fn server() -> Option<(ScratchServer, Connection)> {
    let server = ScratchServer::start_or_skip(Storage::Memory).await?;
    let admin = Connection::open(&as_user(&server, server.muster_admin().unwrap()))
        .await
        .unwrap();
    Some((server, admin))
}

/// Creates project `key` through the store, as `musterd`.
async fn create_project(server: &ScratchServer, key: &str) {
    let store = SurrealStore::open(as_user(server, server.musterd().unwrap()))
        .await
        .unwrap();
    let ctx = WriteContext {
        agent: "mac:orch".parse().unwrap(),
        idempotency: IdempotencyKey::new(format!("project-{key}")).unwrap(),
        request_hash: RequestHash([3; 32]),
        now: Timestamp::now(),
    };
    let response = |_: &Project| StoredResponse {
        status: 201,
        content_type: "application/json".to_owned(),
        body: b"{}".to_vec(),
    };
    let created = store
        .create_project(
            &ctx,
            key.parse().unwrap(),
            ProjectName::new(key).unwrap(),
            &response,
        )
        .await
        .unwrap();
    assert!(matches!(created, Written::Fresh(_)), "{created:?}");
}

/// A server migrated by `muster_admin`, and `musterd`'s login.
async fn migrated() -> Option<(ScratchServer, Connection, Login)> {
    let (server, admin) = server().await?;
    let _ = migrate::migrate(&admin).await.unwrap();
    let musterd = server.musterd().unwrap().clone();
    Some((server, admin, musterd))
}

#[test]
fn the_admin_migrates_and_the_schema_applies_twice_cleanly() {
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(
            report.applied,
            (1..=23).map(SchemaVersion).collect::<Vec<_>>()
        );
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.applied, []);
        assert_eq!(report.before, Some(SchemaVersion(23)));

        // The files themselves, a second time, through root, into the STRICT database.
        let initial = server.sql(MIGRATIONS[0].text()).await.unwrap();
        assert_eq!(initial.len(), 102);
        let status_index = server.sql(MIGRATIONS[1].text()).await.unwrap();
        assert_eq!(status_index.len(), 1);
        let event_archive = server.sql(MIGRATIONS[2].text()).await.unwrap();
        assert_eq!(event_archive.len(), 3);
        // 0001's `address` and `rex_agent_run` come back with it, and 0004 and 0005 remove
        // them again: the files run in order leave what one run left. Each goes request by
        // request, as the runner sends it.
        for migration in &MIGRATIONS[3..] {
            for text in migration.requests() {
                server.sql(text).await.unwrap();
            }
        }

        let res = server
            .sql("INFO FOR DB; SELECT VALUE name FROM schema_migration ORDER BY id;")
            .await
            .unwrap();
        let info = &res[0];
        let tables = info["tables"].as_object().unwrap();
        assert_eq!(tables.len(), 19);
        assert!(
            tables
                .values()
                .all(|d| d.as_str().unwrap().contains(" SCHEMAFULL ")),
            "{tables:?}"
        );
        assert_eq!(
            res[1],
            json!([
                "0001_init",
                "0002_task_status_first",
                "0003_event_archive",
                "0004_notices",
                "0005_agents",
                "0006_agy",
                "0007_machines",
                "0008_task_status_order",
                "0009_stopwords",
                "0010_search_long_text",
                "0011_background_change",
                "0012_procedures",
                "0013_task_serves",
                "0014_search_index_cap",
                "0015_notice_detail",
                "0016_claim_lease",
                "0017_background_by_time",
                "0018_task_created_by",
                "0019_agent_orchestrator",
                "0020_roadmap",
                "0021_event_archive_later",
                "0022_note_source",
                "0023_outside_withheld"
            ])
        );

        // The editor serves on it; its clock guard reads the feed, and the schema is the one
        // this binary expects.
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        assert_eq!(store.clock().check, ClockCheck::Ahead);
        // The drift check compares with the golden compiled in, which is stale while the
        // writer below rewrites it; the next run, compiled with the new golden, checks it.
        if std::env::var_os("MUSTER_UPDATE_GOLDENS").is_none() {
            assert_eq!(store.schema_drift().await.unwrap(), []);
        }
        // The golden of the definitions the binary expects, `schema/expected.json`, is what
        // the migrations leave on a real server. This is its one writer:
        // `MUSTER_UPDATE_GOLDENS=1 cargo test -p muster-store --all-features --test server`
        // rewrites it (docs/development/rust-style.md, rule 19). The embedded engine reads it
        // back the same way (`migrate`'s unit tests).
        let found = migrate::read_schema(&admin).await.unwrap();
        if std::env::var_os("MUSTER_UPDATE_GOLDENS").is_some() {
            let text = serde_json::to_string_pretty(&found).unwrap() + "\n";
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../schema/expected.json");
            std::fs::write(path, text).unwrap();
        } else {
            assert_eq!(
                &found,
                muster_store::schema::SchemaSnapshot::expected(),
                "schema/expected.json is stale: rewrite it with MUSTER_UPDATE_GOLDENS=1 \
                 cargo test -p muster-store --all-features --test server"
            );
        }
    });
}

#[test]
fn a_database_migrated_by_a_newer_musterd_is_refused() {
    run(|| async {
        let Some((server, admin, musterd)) = migrated().await else {
            return;
        };
        // A newer binary's migration, recorded.
        server
            .sql("CREATE schema_migration:24 SET name = '0024_future', applied_at = time::now();")
            .await
            .unwrap();
        let e = migrate::migrate(&admin).await.unwrap_err();
        assert!(
            matches!(
                e,
                MigrateError::DatabaseNewer {
                    database: SchemaVersion(24),
                    binary: SchemaVersion(23),
                }
            ),
            "{e:?}"
        );
        // And `musterd` refuses to serve on it (exit 6), naming why.
        let e = SurrealStore::open(as_user(&server, &musterd))
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), muster_core::ExitCode::Unreachable);
        let StoreError::Unavailable(source) = &e else {
            panic!("{e:?}");
        };
        assert!(
            matches!(
                source.downcast_ref::<WrongSchemaVersion>(),
                Some(WrongSchemaVersion::Newer {
                    database: SchemaVersion(24),
                    binary: SchemaVersion(23)
                })
            ),
            "{source:?}"
        );
    });
}

/// `musterd` refuses a database no migration ran on: setup defined it, `migrate` didn't run.
#[test]
fn an_unmigrated_database_is_refused() {
    run(|| async {
        let Some((server, _admin)) = server().await else {
            return;
        };
        let e = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap_err();
        let StoreError::Unavailable(source) = &e else {
            panic!("{e:?}");
        };
        assert!(
            matches!(
                source.downcast_ref::<WrongSchemaVersion>(),
                Some(WrongSchemaVersion::NotMigrated {
                    binary: SchemaVersion(23)
                })
            ),
            "{source:?}"
        );
    });
}

#[test]
fn a_wrong_password_is_refused() {
    run(|| async {
        let Some((server, _admin)) = server().await else {
            return;
        };
        let wrong = Login {
            username: "musterd".to_owned(),
            password: "wrong-pass".to_owned(),
        };
        let e = Connection::open(&as_user(&server, &wrong))
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
    });
}

/// D3's split between a wrong schema version, which is fatal (exit 78, stays down), and a
/// failure that is transient (retried with backoff): `open` reports both as `Unavailable`, and
/// `WrongSchemaVersion::of` and `check_version` tell them apart.
#[test]
fn a_wrong_schema_version_is_told_from_a_transient_failure() {
    run(|| async {
        let Some((mut server, admin)) = server().await else {
            return;
        };
        let musterd = server.musterd().unwrap().clone();
        let wrong_version = |e: &StoreError| WrongSchemaVersion::of(e).is_some();

        // Unmigrated: wrong, from `open`, and from `check_version` on a connection.
        let e = SurrealStore::open(as_user(&server, &musterd))
            .await
            .unwrap_err();
        assert!(
            matches!(
                WrongSchemaVersion::of(&e),
                Some(WrongSchemaVersion::NotMigrated { .. })
            ),
            "{e:?}"
        );
        let conn = Connection::open(&as_user(&server, &musterd)).await.unwrap();
        assert!(matches!(
            migrate::check_version(&conn).await,
            Ok(Err(WrongSchemaVersion::NotMigrated { .. }))
        ));

        // Newer: wrong too.
        let _ = migrate::migrate(&admin).await.unwrap();
        assert!(matches!(migrate::check_version(&conn).await, Ok(Ok(()))));
        server
            .sql("CREATE schema_migration:24 SET name = '0024_future', applied_at = time::now();")
            .await
            .unwrap();
        let e = SurrealStore::open(as_user(&server, &musterd))
            .await
            .unwrap_err();
        assert!(wrong_version(&e), "{e:?}");

        // A wrong password is `Unavailable` too, and not a wrong version.
        let wrong = Login {
            username: "musterd".to_owned(),
            password: "wrong-pass".to_owned(),
        };
        let e = SurrealStore::open(as_user(&server, &wrong))
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
        assert!(!wrong_version(&e), "{e:?}");

        // A server that is gone is transient: `open` is `Unavailable` with no wrong version.
        // (`check_version` has no bound of its own, so on a connection that has lost its
        // server it waits for the SDK's reconnect: a caller bounds it, as `open` does.)
        server.kill().unwrap();
        let e = SurrealStore::open(as_user(&server, &musterd))
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
        assert!(!wrong_version(&e), "{e:?}");
    });
}

/// A named `ALTER FIELD ... MIGRATE` on a table with rows returns while the server is still
/// rewriting them. The runner waits for that before the next request (docs/versioning.md,
/// "the runner waits before it anyway"), so a later request never starts on half-rewritten
/// rows: here the second request throws if the rewrite is still listed as unfinished.
#[test]
fn the_next_request_of_a_migration_waits_for_the_rewrite() {
    use muster_store::migrate::MigrateOptions;
    use muster_store::schema::Migration;

    const REWRITE: Migration = Migration::new(
        SchemaVersion(2),
        "0002_big_text",
        "ALTER FIELD n ON big TYPE string MIGRATE EXISTING ROWS AS n_text \
         USING <string> $value FALLBACK '';\n\
         -- muster: next request\n\
         LET $unfinished = (INFO FOR TABLE big).migrations.verification ?? [];\n\
         IF array::len($unfinished) > 0 { THROW 'the rewrite is still running' };\n",
    );
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let options = MigrateOptions {
            settle_timeout: core::time::Duration::from_secs(120),
            poll_every: core::time::Duration::from_millis(20),
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..1], options)
            .await
            .unwrap();
        // Enough rows that the rewrite outlasts the request that started it.
        server
            .sql(
                "DEFINE TABLE big SCHEMAFULL; DEFINE FIELD n ON big TYPE int; \
                 FOR $i IN 0..30000 { CREATE big SET n = $i; };",
            )
            .await
            .unwrap();
        let report = migrate::migrate_with(&admin, &[MIGRATIONS[0], REWRITE], options)
            .await
            .unwrap_or_else(|e| panic!("{e:?}: {:?}", core::error::Error::source(&e)));
        assert_eq!(report.applied, [SchemaVersion(2)]);
        let res = server
            .sql("SELECT VALUE count() FROM big WHERE type::is_string(n) GROUP ALL")
            .await
            .unwrap();
        assert_eq!(res[0], json!([30000]));
    });
}

/// R4's `0004_notices.surql` over a database with rows, as the PC's may hold: `musterd` has
/// served `subscribe` since D2, into the first schema's `address`. Each subscription keeps its
/// id and its `address` becomes its `agent`, with no `address` left in any row; each agent
/// has read nothing and has no push target; the wider kinds and the notice table are taken;
/// and the file runs again cleanly.
#[test]
fn the_notices_migration_keeps_subscriptions_and_agents() {
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..3], migrate::MigrateOptions::default())
            .await
            .unwrap();
        server
            .sql(
                "CREATE agent:['mac', 'orch'] SET kind = 'claude', first_seen = time::now(), \
                   last_seen = time::now(); \
                 CREATE agent:['debian', 'w1'] SET kind = 'codex', first_seen = time::now(), \
                   last_seen = time::now(); \
                 CREATE project:uwb SET name = 'UWB'; \
                 UPSERT subscription:['mac:orch', project:uwb] SET address = 'mac:orch', \
                   project = project:uwb, notices = ['ready', 'blocked']; \
                 UPSERT subscription:['debian:w1', NONE] SET address = 'debian:w1', \
                   notices = ['ready', 'closed', 'expired', 'blocked'];",
            )
            .await
            .unwrap();
        let report =
            migrate::migrate_with(&admin, &MIGRATIONS[..4], migrate::MigrateOptions::default())
                .await
                .unwrap();
        assert_eq!(report.applied, [SchemaVersion(4)]);
        let res = server
            .sql(
                "SELECT record::id(id) AS id, agent, notices FROM subscription ORDER BY id; \
                 SELECT VALUE id FROM subscription WHERE address != NONE; \
                 SELECT record::id(id) AS id, inbox_read FROM agent WHERE push = NONE ORDER BY id;",
            )
            .await
            .unwrap();
        assert_eq!(
            res[0],
            json!([
                {"id": ["debian:w1", null], "agent": "debian:w1",
                 "notices": ["blocked", "closed", "expired", "ready"]},
                {"id": ["mac:orch", "project:uwb"], "agent": "mac:orch",
                 "notices": ["blocked", "ready"]},
            ])
        );
        assert_eq!(res[1], json!([]));
        assert_eq!(
            res[2],
            json!([
                {"id": ["debian", "w1"], "inbox_read": 0},
                {"id": ["mac", "orch"], "inbox_read": 0},
            ])
        );
        // The new kinds and the notice table are taken.
        server
            .sql(
                "UPDATE subscription:['mac:orch', project:uwb] SET \
                   notices = ['claimed', 'health']; \
                 CREATE notice:['mac:orch', 1] SET agent = 'mac:orch', kind = 'ready', \
                   task = task:['uwb', 1], source = 'ev1', created_at = time::now();",
            )
            .await
            .unwrap();
        // A notice owes no push until written so, and a push target is `rex` or a webhook.
        let owed = server
            .sql("SELECT push_pending, push_tries, push_gave_up FROM ONLY notice:['mac:orch', 1]")
            .await
            .unwrap();
        assert_eq!(
            owed[0],
            json!({"push_pending": false, "push_tries": 0, "push_gave_up": null})
        );
        server
            .sql("UPDATE agent:['mac', 'orch'] SET push = 'webhook:ops'")
            .await
            .unwrap();
        server
            .sql("UPDATE agent:['mac', 'orch'] SET push = 'rex'")
            .await
            .unwrap();
        assert!(
            server
                .sql("UPDATE agent:['mac', 'orch'] SET push = 'email:ops'")
                .await
                .is_err(),
            "a push target that isn't one is refused"
        );
        // The file runs again cleanly, request by request.
        for text in MIGRATIONS[3].requests() {
            server.sql(text).await.unwrap();
        }
        let again = server
            .sql("SELECT VALUE agent FROM subscription ORDER BY id")
            .await
            .unwrap();
        assert_eq!(again[0], json!(["debian:w1", "mac:orch"]));
    });
}

/// K12's `0005_agents.surql` over agents as the PC holds them: workers `rex-agent` spawned with
/// their run in `rex_agent_run`, an orchestrator with none, the human and `muster-ui` recorded
/// as `human`. Each worker's run is kept with `rex-agent` as its launcher, every other field
/// stays, no row or definition keeps `rex_agent_run`, `other` is a kind, and the file runs
/// again cleanly.
#[test]
fn the_agents_migration_keeps_each_run_with_its_launcher() {
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..4], migrate::MigrateOptions::default())
            .await
            .unwrap();
        server
            .sql(
                "CREATE agent:['mac', 'orch'] SET kind = 'claude', model = 'opus', \
                   push = 'rex', inbox_read = 7, first_seen = time::now(), last_seen = time::now(); \
                 CREATE agent:['mac', 'w-k12'] SET kind = 'claude', rex_agent_run = 'w-k12', \
                   first_seen = time::now(), last_seen = time::now(); \
                 CREATE agent:['debian', 'c1'] SET kind = 'codex', model = 'gpt', \
                   rex_agent_run = 'c1-run', first_seen = time::now(), last_seen = time::now(); \
                 CREATE agent:['mac', 'human'] SET kind = 'human', first_seen = time::now(), \
                   last_seen = time::now(); \
                 CREATE agent:['mac', 'muster-ui'] SET kind = 'human', first_seen = time::now(), \
                   last_seen = time::now(), retired_at = time::now();",
            )
            .await
            .unwrap();
        let rows = "SELECT record::id(id) AS id, kind, model, launcher, run, push, inbox_read, \
                    retired_at != NONE AS retired FROM agent ORDER BY id";
        let report =
            migrate::migrate_with(&admin, &MIGRATIONS[..5], migrate::MigrateOptions::default())
                .await
                .unwrap();
        assert_eq!(report.applied, [SchemaVersion(5)]);
        let res = server
            .sql(&format!(
                "{rows}; SELECT VALUE id FROM agent WHERE rex_agent_run != NONE; \
                 INFO FOR TABLE agent;"
            ))
            .await
            .unwrap();
        let row = |id: [&str; 2], kind: &str, model: Option<&str>, run: Option<&str>| {
            json!({"id": id, "kind": kind, "model": model,
                   "launcher": run.map(|_| "rex-agent"), "run": run,
                   "push": null, "inbox_read": 0, "retired": false})
        };
        let mut orch = row(["mac", "orch"], "claude", Some("opus"), None);
        orch["push"] = json!("rex");
        orch["inbox_read"] = json!(7);
        let mut ui = row(["mac", "muster-ui"], "human", None, None);
        ui["retired"] = json!(true);
        let migrated = json!([
            row(["debian", "c1"], "codex", Some("gpt"), Some("c1-run")),
            row(["mac", "human"], "human", None, None),
            ui,
            orch,
            row(["mac", "w-k12"], "claude", None, Some("w-k12")),
        ]);
        assert_eq!(res[0], migrated);
        assert_eq!(res[1], json!([]));
        let info = &res[2];
        assert!(info["fields"].get("rex_agent_run").is_none(), "{info}");
        assert_eq!(
            info["fields"]["kind"],
            "DEFINE FIELD kind ON agent TYPE 'claude' | 'codex' | 'human' | 'other' \
             PERMISSIONS FULL"
        );
        // Widening the kind is no named migration: its check of the stored kinds passed.
        assert!(
            info["migrations"]["guaranteed"]
                .as_array()
                .unwrap()
                .contains(&json!("kind")),
            "{info}"
        );
        // `other` is a kind; a kind that isn't one is still refused.
        server
            .sql(
                "CREATE agent:['mac', 'bot'] SET kind = 'other', launcher = 'cron', \
                   first_seen = time::now(), last_seen = time::now()",
            )
            .await
            .unwrap();
        assert!(
            server
                .sql("UPDATE agent:['mac', 'bot'] SET kind = 'robot'")
                .await
                .is_err(),
            "a kind that isn't one is refused"
        );
        server.sql("DELETE agent:['mac', 'bot']").await.unwrap();
        // The file runs again cleanly, request by request, and changes nothing.
        for text in MIGRATIONS[4].requests() {
            server.sql(text).await.unwrap();
        }
        assert_eq!(server.sql(rows).await.unwrap()[0], migrated);
    });
}

/// `0019_agent_orchestrator.surql` over an agent recorded before it: its row is unchanged and
/// names no orchestrator, the file runs again cleanly, and the agent's next recorded request
/// writes the one it reports.
#[test]
fn an_agent_from_before_orchestrators_were_recorded_has_none_until_it_reports_one() {
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let _ = migrate::migrate_with(
            &admin,
            &MIGRATIONS[..18],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        server
            .sql(
                "CREATE agent:['mac', 'w'] SET kind = 'claude', launcher = 'rex-agent', \
                   run = 'w', first_seen = d'2026-12-01T00:00:00Z', \
                   last_seen = d'2026-12-01T00:00:00Z';",
            )
            .await
            .unwrap();
        let rows = "SELECT * FROM agent";
        let before = server.sql(rows).await.unwrap()[0].clone();
        let report = migrate::migrate_with(
            &admin,
            &MIGRATIONS[..19],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.applied, [SchemaVersion(19)]);
        for text in MIGRATIONS[18].requests() {
            server.sql(text).await.unwrap();
        }
        assert_eq!(server.sql(rows).await.unwrap()[0], before);

        // The store opens only on the newest schema.
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let recorded = || async {
            let agents = store.agents(AgentScope::NotRetired).await.unwrap();
            agents[0].orchestrator.as_ref().map(ToString::to_string)
        };
        assert_eq!(recorded().await, None);
        let (id, orchestrator) = ("mac:w".parse().unwrap(), "debian:orch".parse().unwrap());
        let report = AgentReport {
            agent: &id,
            kind: AgentKind::Claude,
            model: None,
            launcher: Some("rex-agent"),
            run: Some("w"),
            orchestrator: Some(&orchestrator),
        };
        store
            .touch_agent(report, "2026-12-02T00:00:00Z".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(recorded().await.as_deref(), Some("debian:orch"));
    });
}

/// `0020_roadmap.surql` over rows of every table it touches: each is unchanged, with no roadmap
/// and no rank; the store reads both fields once they are there; `placed` and `plan` are taken,
/// and what isn't in a set or isn't a rank's length is still refused; and the file runs again
/// cleanly.
#[test]
fn the_roadmap_migration_adds_two_fields_widens_three_sets_and_keeps_every_row() {
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let _ = migrate::migrate_with(
            &admin,
            &MIGRATIONS[..19],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        server
            .sql(
                "CREATE project:app SET name = 'App', next_number = 3; \
                 CREATE task:['app', 1] SET project = project:app, title = 'Plan', kind = 'epic'; \
                 CREATE task:['app', 2] SET project = project:app, title = 'Work'; \
                 CREATE event:old SET task = task:['app', 2], task_rev = 1, task_seq = 0, \
                   actor = 'mac:a', machine = 'mac', verb = 'created', at = time::now(), \
                   after = { status: 'open' }; \
                 CREATE subscription:['mac:a', NONE] SET agent = 'mac:a', notices = {'step',}; \
                 CREATE notice:['mac:a', 1] SET agent = 'mac:a', kind = 'step', \
                   task = task:['app', 2], source = 'old', detail = 'pr: build', \
                   created_at = time::now();",
            )
            .await
            .unwrap();
        let widened = [
            "CREATE event SET task = task:['app', 2], task_rev = 2, task_seq = 0, \
               actor = 'mac:a', machine = 'mac', verb = 'placed', at = time::now(), \
               after = { parent: NULL }",
            "UPDATE subscription:['mac:a', NONE] SET notices = {'step', 'plan'}",
            "CREATE notice:['mac:a', 2] SET agent = 'mac:a', kind = 'plan', \
               task = task:['app', 1], source = 'new', detail = '6 changes', \
               created_at = time::now()",
        ];
        for sql in widened {
            assert!(server.sql(sql).await.is_err(), "before it: {sql}");
        }
        let rows = "SELECT * FROM project, task, event, subscription, notice";
        let before = server.sql(rows).await.unwrap()[0].clone();
        assert_eq!(before.as_array().unwrap().len(), 6);

        let report = migrate::migrate_with(
            &admin,
            &MIGRATIONS[..20],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.applied, [SchemaVersion(20)]);
        assert_eq!(server.sql(rows).await.unwrap()[0], before);
        for text in MIGRATIONS[19].requests() {
            server.sql(text).await.unwrap();
        }
        assert_eq!(server.sql(rows).await.unwrap()[0], before);

        // The store opens only on the newest schema.
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let (app, work) = ("app".parse().unwrap(), "app-2".parse().unwrap());
        assert_eq!(store.project(&app).await.unwrap().roadmap, None);
        assert_eq!(store.task(&work).await.unwrap().rank, None);
        for sql in widened {
            server.sql(sql).await.unwrap();
        }
        let longest = "z".repeat(128);
        server
            .sql(&format!(
                "UPDATE project:app SET roadmap = task:['app', 1]; \
                 UPDATE task:['app', 2] SET rank = '{longest}'"
            ))
            .await
            .unwrap();
        for refused in [
            "UPDATE project:app SET roadmap = 'app-1'".to_owned(),
            "UPDATE task:['app', 2] SET rank = ''".to_owned(),
            format!("UPDATE task:['app', 2] SET rank = '{longest}z'"),
            "UPDATE subscription:['mac:a', NONE] SET notices = {'plans',}".to_owned(),
            "UPDATE notice:['mac:a', 2] SET kind = 'plans'".to_owned(),
        ] {
            assert!(server.sql(&refused).await.is_err(), "{refused}");
        }
        let root = Some("app-1".parse().unwrap());
        assert_eq!(store.project(&app).await.unwrap().roadmap, root);
        assert_eq!(store.projects().await.unwrap()[0].roadmap, root);
        let rank = store.task(&work).await.unwrap().rank.unwrap();
        assert_eq!(rank.as_str(), longest);
        let newest = store.events(&work).await.unwrap().pop().unwrap();
        assert_eq!(newest.verb, muster_core::EventVerb::Placed);
        // The store reads the plan that these are.
        let query = RoadmapQuery {
            project: app,
            view: muster_core::PlanView::Summary,
            time: muster_core::PlanTime::Now,
        };
        let read = store.roadmap(&query, "2026-12-30T00:00:00Z".parse().unwrap());
        let plan = read.await.unwrap();
        assert_eq!((plan.root.map(|r| r.id), plan.open), (root, 1));
    });
}

/// Rows of every table that `0022_note_source.surql` touches, as schema 21 holds them.
const NOTES_BEFORE_SOURCES: &str = "CREATE project:app SET name = 'App', next_number = 3; \
     CREATE task:['app', 1] SET project = project:app, title = 'Work'; \
     CREATE task:['app', 2] SET project = project:app, title = 'More'; \
     CREATE note:a SET task = task:['app', 1], author = 'mac:a', kind = 'finding', \
      body = 'one', created_at = time::now(), task_rev = 2, task_seq = 0; \
     CREATE note:b SET task = task:['app', 1], author = 'mac:a', kind = 'report', \
      body = 'two', created_at = time::now(), task_rev = 3, task_seq = 0; \
     CREATE subscription:['mac:a', NONE] SET agent = 'mac:a', notices = {'step',}; \
     CREATE notice:['mac:a', 1] SET agent = 'mac:a', kind = 'step', \
      task = task:['app', 1], source = 'old', detail = 'pr: build', \
      created_at = time::now();";

/// `0022_note_source.surql` over rows of every table it touches, two notes of one task among
/// them: each is unchanged, with no source; the two note kinds, the notice kind and a
/// subscription to it are taken, which the schema before refuses; what isn't in a set, a source
/// that is too long and a second note of one source are still refused; and the file runs again
/// cleanly.
#[test]
fn the_note_source_migration_widens_three_sets_and_keeps_every_row() {
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let _ = migrate::migrate_with(
            &admin,
            &MIGRATIONS[..21],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        server.sql(NOTES_BEFORE_SOURCES).await.unwrap();
        let note = |id: &str, task: u32, rev: u32, kind: &str, source: &str| {
            format!(
                "CREATE note:{id} SET task = task:['app', {task}], author = 'mac:a', \
                   kind = '{kind}', body = 'new', created_at = time::now(), task_rev = {rev}, \
                   task_seq = 0, source = {source}"
            )
        };
        let widened = [
            note("c", 1, 4, "comment", "NONE"),
            note("d", 1, 5, "outside", "NONE"),
            "UPDATE subscription:['mac:a', NONE] SET notices = {'step', 'comment'}".to_owned(),
            "CREATE notice:['mac:a', 2] SET agent = 'mac:a', kind = 'comment', \
               task = task:['app', 1], source = 'new', created_at = time::now()"
                .to_owned(),
        ];
        for sql in &widened {
            assert!(server.sql(sql).await.is_err(), "before it: {sql}");
        }
        let rows = "SELECT * FROM project, task, note, subscription, notice";
        let before = server.sql(rows).await.unwrap()[0].clone();
        assert_eq!(before.as_array().unwrap().len(), 7);

        let report = migrate::migrate_with(
            &admin,
            &MIGRATIONS[..22],
            migrate::MigrateOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.applied, [SchemaVersion(22)]);
        assert_eq!(server.sql(rows).await.unwrap()[0], before);
        for text in MIGRATIONS[21].requests() {
            server.sql(text).await.unwrap();
        }
        assert_eq!(server.sql(rows).await.unwrap()[0], before);

        // The store opens only on the newest schema.
        let _ = migrate::migrate(&admin).await.unwrap();
        let store = SurrealStore::open(as_user(&server, server.musterd().unwrap()))
            .await
            .unwrap();
        let work = "app-1".parse().unwrap();
        let old = store.notes(&work).await.unwrap();
        assert_eq!(old.len(), 2);
        assert!(old.iter().all(|n| n.source.is_none()), "{old:?}");
        for sql in &widened {
            server.sql(sql).await.unwrap();
        }
        let longest = format!("'{}'", "s".repeat(300));
        for taken in [
            note("e", 1, 6, "comment", &longest),
            note("f", 2, 2, "comment", &longest),
        ] {
            server.sql(&taken).await.unwrap();
        }
        for refused in [
            note("g", 1, 7, "comment", &longest),
            note("g", 1, 7, "comment", "''"),
            note("g", 1, 7, "comment", &format!("'{}'", "s".repeat(301))),
            note("g", 1, 7, "comments", "NONE"),
            "UPDATE subscription:['mac:a', NONE] SET notices = {'comments',}".to_owned(),
            "UPDATE notice:['mac:a', 2] SET kind = 'comments'".to_owned(),
        ] {
            assert!(server.sql(&refused).await.is_err(), "{refused}");
        }
        let notes = store.notes(&work).await.unwrap();
        let kinds: Vec<_> = notes.iter().map(|n| n.kind).collect();
        assert_eq!(
            kinds,
            [
                muster_core::NoteKind::Finding,
                muster_core::NoteKind::Report,
                muster_core::NoteKind::Comment,
                muster_core::NoteKind::Outside,
                muster_core::NoteKind::Comment,
            ]
        );
        assert_eq!(notes[4].source.as_ref().unwrap().as_str().len(), 300);
    });
}

/// `0023_outside_withheld.surql` over rows of schema 22, a note from outside among them: it sends
/// nothing, and every row and every definition is as it was. Once it is recorded, a binary that
/// carries only the migrations before it is refused the database: that one would show the note's
/// text to every agent.
#[test]
fn the_outside_text_migration_changes_nothing_and_refuses_the_binary_before_it() {
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let options = migrate::MigrateOptions::default();
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..22], options)
            .await
            .unwrap();
        server.sql(NOTES_BEFORE_SOURCES).await.unwrap();
        server
            .sql(
                "CREATE note:o SET task = task:['app', 1], author = 'pc:ci-reporter', \
                   kind = 'outside', body = 'from a stranger', created_at = time::now(), \
                   task_rev = 4, task_seq = 0, source = 'a link'",
            )
            .await
            .unwrap();
        let rows = "SELECT * FROM project, task, note, subscription, notice";
        let before = server.sql(rows).await.unwrap()[0].clone();
        assert_eq!(before.as_array().unwrap().len(), 8);
        let schema = migrate::read_schema(&admin).await.unwrap();

        assert_eq!(MIGRATIONS[22].requests(), [""; 0]);
        let report = migrate::migrate_with(&admin, &MIGRATIONS[..23], options)
            .await
            .unwrap();
        assert_eq!(report.applied, [SchemaVersion(23)]);
        assert_eq!(server.sql(rows).await.unwrap()[0], before);
        assert_eq!(migrate::read_schema(&admin).await.unwrap(), schema);

        let e = migrate::migrate_with(&admin, &MIGRATIONS[..22], options)
            .await
            .unwrap_err();
        assert!(
            matches!(
                e,
                MigrateError::DatabaseNewer {
                    database: SchemaVersion(23),
                    binary: SchemaVersion(22),
                }
            ),
            "{e:?}"
        );
    });
}

/// `0006_agy.surql` over agents of every kind 0005 knew: every row keeps its kind, `agy`
/// becomes a kind with no named migration (the widened kind's check passes and it is
/// guaranteed), a kind that isn't one is still refused, and the file runs again cleanly.
#[test]
fn the_agy_migration_widens_the_kind_and_keeps_every_row() {
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..5], migrate::MigrateOptions::default())
            .await
            .unwrap();
        server
            .sql(
                "CREATE agent:['mac', 'c'] SET kind = 'claude', launcher = 'rex-agent', \
                   run = 'c', first_seen = time::now(), last_seen = time::now(); \
                 CREATE agent:['mac', 'x'] SET kind = 'codex', first_seen = time::now(), \
                   last_seen = time::now(); \
                 CREATE agent:['mac', 'human'] SET kind = 'human', push = 'rex', \
                   first_seen = time::now(), last_seen = time::now(); \
                 CREATE agent:['mac', 'a1'] SET kind = 'other', launcher = 'rex-agent', \
                   run = 'a1', first_seen = time::now(), last_seen = time::now();",
            )
            .await
            .unwrap();
        // Before it, `agy` isn't a kind.
        assert!(
            server
                .sql("UPDATE agent:['mac', 'a1'] SET kind = 'agy'")
                .await
                .is_err(),
            "agy is refused before 0006"
        );
        let rows = "SELECT record::id(id) AS id, kind, launcher, run, push FROM agent ORDER BY id";
        let before = server.sql(rows).await.unwrap()[0].clone();
        let report =
            migrate::migrate_with(&admin, &MIGRATIONS[..6], migrate::MigrateOptions::default())
                .await
                .unwrap();
        assert_eq!(report.applied, [SchemaVersion(6)]);
        let res = server
            .sql(&format!("{rows}; INFO FOR TABLE agent;"))
            .await
            .unwrap();
        assert_eq!(res[0], before);
        let info = &res[1];
        assert_eq!(
            info["fields"]["kind"],
            "DEFINE FIELD kind ON agent TYPE 'claude' | 'codex' | 'agy' | 'human' | 'other' \
             PERMISSIONS FULL"
        );
        assert!(
            info["migrations"]["guaranteed"]
                .as_array()
                .unwrap()
                .contains(&json!("kind")),
            "{info}"
        );
        // `agy` is a kind now; a kind that isn't one is still refused.
        server
            .sql("UPDATE agent:['mac', 'a1'] SET kind = 'agy'")
            .await
            .unwrap();
        assert!(
            server
                .sql("UPDATE agent:['mac', 'a1'] SET kind = 'antigravity'")
                .await
                .is_err(),
            "a kind that isn't one is refused"
        );
        let after = server.sql(rows).await.unwrap()[0].clone();
        // The file runs again cleanly, request by request, and changes nothing.
        for text in MIGRATIONS[5].requests() {
            server.sql(text).await.unwrap();
        }
        assert_eq!(server.sql(rows).await.unwrap()[0], after);
    });
}

/// A migration that fails part-way, on the real server as `muster_admin`: its first request
/// lands, its second fails, it isn't recorded, and the fixed binary's run resumes and
/// records it.
#[test]
fn a_migration_that_fails_part_way_resumes_on_the_server() {
    use muster_store::migrate::MigrateOptions;
    use muster_store::schema::Migration;

    const FIRST: &str = "DEFINE TABLE IF NOT EXISTS extra SCHEMAFULL;\n\
                         DEFINE FIELD IF NOT EXISTS n ON extra TYPE int;\n\
                         -- muster: next request\n";
    const BROKEN: Migration = Migration::new(
        SchemaVersion(2),
        "0002_extra",
        concat!(
            "DEFINE TABLE IF NOT EXISTS extra SCHEMAFULL;\n",
            "DEFINE FIELD IF NOT EXISTS n ON extra TYPE int;\n",
            "-- muster: next request\n",
            "DEFINE INDEX IF NOT EXISTS extra_n ON extra FIELDS n; THROW 'broken';\n"
        ),
    );
    const FIXED: Migration = Migration::new(
        SchemaVersion(2),
        "0002_extra",
        concat!(
            "DEFINE TABLE IF NOT EXISTS extra SCHEMAFULL;\n",
            "DEFINE FIELD IF NOT EXISTS n ON extra TYPE int;\n",
            "-- muster: next request\n",
            "DEFINE INDEX IF NOT EXISTS extra_n ON extra FIELDS n;\n"
        ),
    );
    assert!(BROKEN.text().starts_with(FIRST));
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let options = MigrateOptions::default();
        let e = migrate::migrate_with(&admin, &[MIGRATIONS[0], BROKEN], options)
            .await
            .unwrap_err();
        assert!(
            matches!(
                e,
                MigrateError::Statement {
                    version: SchemaVersion(2),
                    request: 1,
                    ..
                }
            ),
            "{e:?}"
        );
        // 0001 is recorded and 0002 isn't, though its first request and the DEFINE INDEX
        // before the THROW landed: a request outside a transaction keeps what succeeded.
        let recorded: Vec<_> = migrate::applied(&admin)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.version)
            .collect();
        assert_eq!(recorded, [SchemaVersion(1)]);
        let info = &server.sql("INFO FOR TABLE extra").await.unwrap()[0];
        assert!(info["fields"]["n"].is_string(), "{info}");

        // The fixed binary resumes: everything runs again, IF NOT EXISTS, and is recorded.
        let report = migrate::migrate_with(&admin, &[MIGRATIONS[0], FIXED], options)
            .await
            .unwrap();
        assert_eq!(report.before, Some(SchemaVersion(1)));
        assert_eq!(report.applied, [SchemaVersion(2)]);
        let names: Vec<_> = migrate::applied(&admin)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, ["0001_init", "0002_extra"]);
    });
}

/// A migration whose rewrite fails on rows that don't fit, then the rows fixed and `migrate`
/// run again (docs/versioning.md: "running `migrate` again after the cause is fixed resumes
/// it"). 4.0.1 keeps listing the failed check after the rows are fixed and the same
/// `DEFINE FIELD OVERWRITE` is run again, and the runner scans every table, so it used to fail
/// again, and block every migration after it (S1b's audit). It judges only what a request
/// changed, so the rerun resumes.
#[test]
fn a_rewrite_that_failed_on_rows_resumes_once_they_are_fixed() {
    use muster_store::migrate::MigrateOptions;
    use muster_store::schema::Migration;

    const TIGHTEN: Migration = Migration::new(
        SchemaVersion(2),
        "0002_tighten",
        "DEFINE FIELD OVERWRITE n ON tight TYPE int ASSERT $value > 5;\n",
    );
    const LATER: Migration = Migration::new(
        SchemaVersion(3),
        "0003_later",
        "DEFINE TABLE IF NOT EXISTS later SCHEMAFULL;\n\
         DEFINE FIELD IF NOT EXISTS m ON later TYPE int;\n",
    );
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        let options = MigrateOptions {
            settle_timeout: core::time::Duration::from_secs(30),
            poll_every: core::time::Duration::from_millis(20),
        };
        let all = [MIGRATIONS[0], TIGHTEN, LATER];
        let _ = migrate::migrate_with(&admin, &all[..1], options)
            .await
            .unwrap();
        // One row holds 1, which `> 5` refuses.
        server
            .sql(
                "DEFINE TABLE tight SCHEMAFULL; DEFINE FIELD n ON tight TYPE int; \
                 CREATE tight:a SET n = 1; CREATE tight:b SET n = 22;",
            )
            .await
            .unwrap();

        // The first run fails on the row, naming the field, and records neither migration.
        let e = migrate::migrate_with(&admin, &all, options)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &e,
                MigrateError::RowsDoNotFit { version: SchemaVersion(2), table, field: Some(f), failures: 1 }
                    if table == "tight" && f == "n"
            ),
            "{e:?}"
        );
        assert_eq!(migrate::applied(&admin).await.unwrap().len(), 1);

        // The row fixed. The server still lists the failed check, which is what blocked the
        // rerun, so the scenario is the real one.
        server.sql("UPDATE tight:a SET n = 10;").await.unwrap();
        let info = &server.sql("INFO FOR TABLE tight").await.unwrap()[0];
        let listed = &info["migrations"]["verification"];
        assert_eq!(listed[0]["failures"], 1, "{info}");

        // Running `migrate` again resumes: 0002 is recorded, and 0003, which a stale entry
        // used to block, is applied after it.
        let report = migrate::migrate_with(&admin, &all, options)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(report.before, Some(SchemaVersion(1)));
        assert_eq!(report.applied, [SchemaVersion(2), SchemaVersion(3)]);
        let defined = &server.sql("INFO FOR TABLE tight").await.unwrap()[0];
        assert!(
            defined["fields"]["n"]
                .as_str()
                .unwrap()
                .contains("$value > 5"),
            "{defined}"
        );
        let again = migrate::migrate_with(&admin, &all, options).await.unwrap();
        assert_eq!(again.applied, []);
    });
}

/// A failing check of the rerun test below.
struct RerunCase {
    /// What makes the rows that don't fit, as root.
    setup: &'static str,
    /// The migration whose check fails on them.
    migration: muster_store::schema::Migration,
    /// The field the failure names, or `None` for keys no definition declares.
    field: Option<&'static str>,
    /// How many rows don't fit.
    failures: u64,
    /// What fixes them, as root.
    fix: &'static str,
}

/// The checks 4.0.1 lists as failed, each with rows that don't fit and how to fix them.
fn rerun_cases() -> [RerunCase; 4] {
    use muster_store::schema::Migration;

    [
        // A field's `ASSERT` tightened.
        RerunCase {
            setup: "DEFINE TABLE tight SCHEMAFULL; DEFINE FIELD n ON tight TYPE int; \
                    CREATE tight:a SET n = 1; CREATE tight:b SET n = 22;",
            migration: Migration::new(
                SchemaVersion(2),
                "0002_tighten",
                "DEFINE FIELD OVERWRITE n ON tight TYPE int ASSERT $value > 5;\n",
            ),
            field: Some("n"),
            failures: 1,
            fix: "UPDATE tight:a SET n = 10;",
        },
        // Values of the wrong type. A narrower type on a `SCHEMAFULL` table with rows needs
        // `MIGRATE EXISTING ROWS`, whose `FALLBACK` fits every row, but a `SCHEMALESS` table
        // doesn't enforce its fields' types on rows written before them, and making it
        // `SCHEMAFULL` verifies every field.
        RerunCase {
            setup: "DEFINE TABLE typed SCHEMALESS; CREATE typed:a SET s = 1; \
                    CREATE typed:b SET s = 2; CREATE typed:c SET s = 'x'; \
                    DEFINE FIELD s ON typed TYPE string;",
            migration: Migration::new(
                SchemaVersion(2),
                "0002_strings",
                "DEFINE TABLE OVERWRITE typed SCHEMAFULL;\n",
            ),
            field: Some("s"),
            failures: 2,
            fix: "UPDATE typed:a SET s = '1'; UPDATE typed:b SET s = '2';",
        },
        // An object field that isn't `FLEXIBLE`, with no definitions beneath it, on a table
        // made `SCHEMAFULL`: such a table admits no key in it, so `{a: 1}` doesn't fit.
        RerunCase {
            setup: "DEFINE TABLE shaped SCHEMALESS; CREATE shaped:a SET o = {a: 1}; \
                    CREATE shaped:b SET o = {}; CREATE shaped:c; \
                    DEFINE FIELD o ON shaped TYPE option<object>;",
            migration: Migration::new(
                SchemaVersion(2),
                "0002_shaped",
                "DEFINE TABLE OVERWRITE shaped SCHEMAFULL;\n",
            ),
            field: Some("o"),
            failures: 1,
            fix: "UPDATE shaped:a SET o = {};",
        },
        // A table made `SCHEMAFULL` over a row with a key no definition declares.
        RerunCase {
            setup: "DEFINE TABLE loose SCHEMALESS; DEFINE FIELD a ON loose TYPE int; \
                    CREATE loose:a SET a = 1, extra = 2; CREATE loose:b SET a = 3;",
            migration: Migration::new(
                SchemaVersion(2),
                "0002_strict",
                "DEFINE TABLE OVERWRITE loose SCHEMAFULL;\n",
            ),
            field: None,
            failures: 1,
            fix: "UPDATE loose:a UNSET extra;",
        },
    ]
}

/// A migration that failed on rows that don't fit, then run again over the same rows,
/// unfixed: the rerun fails too and records nothing, for each kind of check 4.0.1 lists.
/// 4.0.1 keeps the first run's failure listed, and the rerun's `DEFINE ... OVERWRITE` leaves
/// the definition as it was, so the server checks nothing again; were the runner to skip
/// that failure as from before, it would record a schema version over rows that break it.
/// Each case also fixes the rows and checks that the next run resumes.
#[test]
fn a_rerun_over_rows_that_still_dont_fit_records_nothing() {
    use muster_store::migrate::MigrateOptions;

    let cases = rerun_cases();
    run(|| async {
        for case in cases {
            let Some((server, admin)) = server().await else {
                return;
            };
            let options = MigrateOptions {
                settle_timeout: core::time::Duration::from_secs(30),
                poll_every: core::time::Duration::from_millis(20),
            };
            let all = [MIGRATIONS[0], case.migration];
            let _ = migrate::migrate_with(&admin, &all[..1], options)
                .await
                .unwrap();
            server.sql(case.setup).await.unwrap();
            let refused = |e: &MigrateError| {
                matches!(
                    e,
                    MigrateError::RowsDoNotFit { version: SchemaVersion(2), field, failures, .. }
                        if field.as_deref() == case.field && *failures == case.failures
                )
            };

            // The first run fails on the rows, and so does a second over the same rows. Each
            // leaves the definitions as the migration wrote them: checking again changes none.
            let mut drift = None;
            for run in ["first", "rerun"] {
                let name = case.migration.name();
                let e = match migrate::migrate_with(&admin, &all, options).await {
                    Ok(report) => panic!("{name}: {run} recorded it: {report:?}"),
                    Err(e) => e,
                };
                assert!(refused(&e), "{name}: {run}: {e:?}");
                assert_eq!(
                    migrate::applied(&admin).await.unwrap().len(),
                    1,
                    "{}: {run} recorded the migration over rows that break it",
                    case.migration.name()
                );
                let now = migrate::schema_drift(&admin).await.unwrap();
                assert_eq!(drift.get_or_insert_with(|| now.clone()), &now, "{run}");
            }

            // Fixed, the next run resumes and records it, and the definitions are the same.
            server.sql(case.fix).await.unwrap();
            let report = migrate::migrate_with(&admin, &all, options)
                .await
                .unwrap_or_else(|e| panic!("{}: {e:?}", case.migration.name()));
            assert_eq!(report.applied, [SchemaVersion(2)]);
            assert_eq!(Some(migrate::schema_drift(&admin).await.unwrap()), drift);
        }
    });
}

/// The ways 4.0.1 refuses a statement, as `ScratchServer::sql_as` reports them.
fn refused(result: Result<Vec<serde_json::Value>, SurrealError>, why: &str) {
    match result {
        Err(SurrealError::Query { reported, .. }) => {
            assert!(reported.contains(why), "{reported}");
        }
        other => panic!("not refused with {why:?}: {other:?}"),
    }
}

/// The schema's guards hold against `musterd` itself, as the editor role signs in
/// (docs/data-model.md, "Database guards"; review Q3).
#[test]
fn the_guards_refuse_musterd_a_task_delete_and_an_event_update_or_delete() {
    run(|| async {
        let Some((server, _admin, musterd)) = migrated().await else {
            return;
        };
        let as_musterd = |q: &'static str| server.sql_as(&musterd, q);
        create_project(&server, "uwb").await;
        as_musterd("CREATE task:['uwb', 1] SET project = project:uwb, title = 'kept';")
            .await
            .unwrap();
        let event = |id: &str, at: &str| {
            format!(
                "CREATE event:{id} SET actor = 'admin', machine = 'musterd', verb = 'expired', \
                 at = {at};"
            )
        };
        let mut setup = String::new();
        for (id, at) in [
            ("now", "time::now()"),
            ("young", "time::now() - 364d"),
            ("future", "time::now() + 1d"),
            ("old", "time::now() - 366d"),
            ("old2", "time::now() - 400d"),
        ] {
            setup.push_str(&event(id, at));
        }
        server.sql_as(&musterd, &setup).await.unwrap();

        // No task is deleted, on its own or inside a transaction.
        refused(
            as_musterd("DELETE task:['uwb', 1]").await,
            "tasks are never deleted",
        );
        refused(
            as_musterd("BEGIN; DELETE task:['uwb', 1]; COMMIT;").await,
            "tasks are never deleted",
        );
        // No event is updated, however the update is spelled, and whatever its age.
        for update in [
            "UPDATE event:now SET verb = 'closed'",
            "UPDATE event:old SET verb = 'closed'",
            "UPSERT event:now SET verb = 'closed'",
            "UPDATE event:now MERGE { verb: 'closed' }",
            "INSERT INTO event { id: 'now', actor: 'admin', machine: 'musterd', verb: 'closed', \
             at: time::now() } ON DUPLICATE KEY UPDATE verb = 'closed'",
        ] {
            refused(
                server.sql_as(&musterd, update).await,
                "events are append-only",
            );
        }
        // A young event's delete is refused, and so is a delete that takes young and old.
        for delete in [
            "DELETE event:now",
            "DELETE event:young",
            "DELETE event:future",
            "DELETE event",
        ] {
            refused(
                server.sql_as(&musterd, delete).await,
                "events are append-only",
            );
        }
        // Everything is still there.
        let left = server
            .sql("SELECT VALUE id FROM event; SELECT VALUE title FROM task")
            .await
            .unwrap();
        assert_eq!(left[0].as_array().unwrap().len(), 5, "{left:?}");
        assert_eq!(left[1], json!(["kept"]));
        let verbs = server.sql("SELECT VALUE verb FROM event").await.unwrap();
        assert!(verbs[0].as_array().unwrap().iter().all(|v| v == "expired"));

        // An event past the retention isn't deleted either, alone or all together: only the
        // archive's delete is allowed, which tests/archive.rs runs.
        for delete in [
            "DELETE event:old",
            "DELETE event WHERE at < time::now() - 365d",
        ] {
            refused(
                server.sql_as(&musterd, delete).await,
                "events are append-only",
            );
        }
        let left = server
            .sql("SELECT VALUE record::id(id) FROM event ORDER BY id")
            .await
            .unwrap();
        assert_eq!(left[0], json!(["future", "now", "old", "old2", "young"]));
    });
}

/// The database is `STRICT`, as setup defines production's: the schema file loads into it,
/// and a write, an index or an edge on a misspelled table is refused, not a new schemaless
/// table (review Q2).
#[test]
fn a_strict_database_takes_the_schema_and_refuses_a_misspelled_table() {
    run(|| async {
        let Some((server, _admin, musterd)) = migrated().await else {
            return;
        };
        let ns = &server.sql("INFO FOR NS").await.unwrap()[0];
        assert!(
            ns["databases"][DATABASE]
                .as_str()
                .unwrap()
                .contains(" STRICT"),
            "{ns}"
        );
        server
            .sql_as(
                &musterd,
                "CREATE project:uwb SET name = 'uwb'; \
                 CREATE task:['uwb', 1] SET project = project:uwb, title = 'a'; \
                 CREATE task:['uwb', 2] SET project = project:uwb, title = 'b';",
            )
            .await
            .unwrap();
        for misspelled in [
            "CREATE tsak:1 SET x = 1",
            "DEFINE INDEX ghost_idx ON ghost FIELDS body",
            "RELATE task:['uwb', 1]->blcoks->task:['uwb', 2]",
            "SELECT * FROM nosuch",
        ] {
            refused(server.sql_as(&musterd, misspelled).await, "does not exist");
        }
        let tables = &server.sql("INFO FOR DB").await.unwrap()[0]["tables"];
        assert_eq!(tables.as_object().unwrap().len(), 19, "{tables}");
        // The correctly spelled edge works.
        server
            .sql_as(&musterd, "RELATE task:['uwb', 1]->blocks->task:['uwb', 2]")
            .await
            .unwrap();
    });
}

/// Each change the editor role can make, run as `musterd`, with the statement that undoes it,
/// and the difference the schema check must report: its kind, table, name and change.
type DriftCase<'a> = (
    &'static str,
    &'a str,
    DefinitionKind,
    Option<&'static str>,
    &'static str,
    &'static str,
);

fn drift_cases(append_only: &str) -> Vec<DriftCase<'_>> {
    vec![
        (
            "DEFINE FIELD sneaky ON task TYPE option<string>",
            "REMOVE FIELD sneaky ON task",
            DefinitionKind::Field,
            Some("task"),
            "sneaky",
            "extra",
        ),
        (
            "REMOVE INDEX task_status ON task",
            "DEFINE INDEX task_status ON task FIELDS project, status, priority",
            DefinitionKind::Index,
            Some("task"),
            "task_status",
            "missing",
        ),
        (
            "REMOVE EVENT append_only ON event",
            append_only,
            DefinitionKind::Event,
            Some("event"),
            "append_only",
            "missing",
        ),
        (
            "DEFINE TABLE OVERWRITE task SCHEMALESS CHANGEFEED 30d",
            "DEFINE TABLE OVERWRITE task SCHEMAFULL CHANGEFEED 30d",
            DefinitionKind::Table,
            None,
            "task",
            "changed",
        ),
        (
            "DEFINE TABLE editor_made SCHEMALESS",
            "REMOVE TABLE editor_made",
            DefinitionKind::Table,
            None,
            "editor_made",
            "extra",
        ),
        (
            "ALTER FIELD title ON task DROP ASSERT",
            "DEFINE FIELD OVERWRITE title ON task TYPE string \
             ASSERT string::len($value) >= 1 AND string::len($value) <= 200",
            DefinitionKind::Field,
            Some("task"),
            "title",
            "changed",
        ),
        (
            "DEFINE FUNCTION fn::sneaky() { RETURN 1 }",
            "REMOVE FUNCTION fn::sneaky",
            DefinitionKind::Function,
            None,
            "sneaky",
            "extra",
        ),
        (
            "DEFINE PARAM $sneaky VALUE 1",
            "REMOVE PARAM $sneaky",
            DefinitionKind::Param,
            None,
            "sneaky",
            "extra",
        ),
        (
            "DEFINE ANALYZER sneaky TOKENIZERS blank",
            "REMOVE ANALYZER sneaky",
            DefinitionKind::Analyzer,
            None,
            "sneaky",
            "extra",
        ),
        // The index stays listed, and plain `INFO FOR TABLE` reads it back unchanged, but
        // it is no longer maintained: `one_parent` would let a task take a second parent.
        (
            "ALTER INDEX one_parent ON parent_of PREPARE REMOVE",
            "REMOVE INDEX one_parent ON parent_of; \
             DEFINE INDEX one_parent ON parent_of FIELDS out UNIQUE",
            DefinitionKind::Index,
            Some("parent_of"),
            "one_parent",
            "changed",
        ),
    ]
}

/// The startup schema check, on the real server: clean after the migration, and each change
/// the editor role can make, run as `musterd`, is reported (docs/testing.md).
#[test]
fn the_schema_check_sees_what_musterd_changed() {
    run(|| async {
        let Some((server, _admin, musterd)) = migrated().await else {
            return;
        };
        let store = SurrealStore::open(as_user(&server, &musterd))
            .await
            .unwrap();
        assert_eq!(store.schema_drift().await.unwrap(), [], "clean");
        let info = server.sql("INFO FOR TABLE event").await.unwrap();
        let append_only = info[0]["events"]["append_only"].as_str().unwrap();
        for (statement, undo, kind, table, name, change) in drift_cases(append_only) {
            server.sql_as(&musterd, statement).await.unwrap();
            let drift = store.schema_drift().await.unwrap();
            assert_eq!(drift.len(), 1, "{statement}: {drift:#?}");
            let d = &drift[0];
            assert_eq!(
                (&d.kind, d.table.as_deref(), d.name.as_str()),
                (&kind, table, name)
            );
            let got = match d.change {
                Change::Missing { .. } => "missing",
                Change::Extra { .. } => "extra",
                Change::Changed { .. } => "changed",
                _ => "another change",
            };
            assert_eq!(got, change, "{statement}: {d}");
            server.sql_as(&musterd, undo).await.unwrap();
            assert_eq!(store.schema_drift().await.unwrap(), [], "undone: {undo}");
        }
    });
}

/// Upgrade with existing rows, then exercise the field and event guards as a writer.
#[test]
fn procedures_migrate_existing_rows_and_protect_the_latest_run_and_decision() {
    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        // The schema before `0012_procedures`, found by its name: the test passes from the ones
        // after it too, so it can't tell a slice that drifted (GitHub #783).
        let procedures = MIGRATIONS
            .iter()
            .position(|m| m.name() == "0012_procedures")
            .unwrap();
        let previous = &MIGRATIONS[..procedures];
        let _ = migrate::migrate_with(&admin, previous, migrate::MigrateOptions::default())
            .await
            .unwrap();
        server.sql("CREATE project:p SET name = 'Project'; CREATE task:['p', 1] SET project = project:p, title = 'kept';").await.unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        let result = server.sql("UPDATE task:['p', 1] SET decisions = [{n:1, question:'why?', options:[], to:'person', by:'mac:a', at:time::now()}], procedure = {name:'pr', step:'ci', evidence:{x:{y:1}}}; SELECT VALUE procedure.evidence.x.y FROM task;").await.unwrap();
        assert_eq!(result[1], json!([1]));
        for sql in [
            "UPDATE task:['p', 1] SET decisions[0].extra = true",
            "UPDATE task:['p', 1] SET serves = {task:task:['p', 1],step:'ci'}",
            "UPDATE task:['p', 1] SET decisions = array::repeat(decisions[0],21)",
        ] {
            assert!(server.sql(sql).await.is_err(), "{sql}");
        }
        server.sql("CREATE procedure:['p','pr',1] SET project=project:p,name='pr',version=1, definition={step:[]},defined_by='mac:a',defined_at=time::now();").await.unwrap();
        assert!(
            server
                .sql("UPDATE procedure SET name='edited'")
                .await
                .is_err()
        );
        assert!(server.sql("DELETE procedure").await.is_err());
        for (seq, verb) in [
            "procedure_started",
            "decision_raised",
            "step_passed",
            "decision_answered",
            "edited",
        ]
        .iter()
        .enumerate()
        {
            server.sql(&format!("CREATE event:e{seq} SET task=task:['p', 1],task_rev=1,task_seq={seq},actor='mac:a',machine='mac',verb='{verb}',at=time::now()-366d")).await.unwrap();
        }
        // The guard is told of every event of the task, and still keeps those that must stay.
        server
            .sql(
                "UPSERT event_archive:run SET cutoff = time::now() - 365d; \
                 UPSERT event_archive:['p', 1] SET cutoff = time::now() - 365d, \
                 later = (SELECT VALUE id FROM event WHERE task = task:['p', 1])",
            )
            .await
            .unwrap();
        server
            .sql("DELETE event:e0; DELETE event:e1;")
            .await
            .unwrap();
        for id in ["e2", "e3", "e4"] {
            assert!(
                server.sql(&format!("DELETE event:{id}")).await.is_err(),
                "{id}"
            );
        }
    });
}

/// A real `aborted` index build (GitHub #851): `REBUILD INDEX ... CONCURRENTLY` in a transaction
/// that is cancelled, which 4.0.1 withdraws and nothing resumes. `migrate` neither waits for it
/// nor takes it for built: every run of a migration that leaves the index alone stops on it until
/// the index is rebuilt, and one whose first request removes it, or defines it again with
/// `OVERWRITE`, goes on (docs/versioning.md).
#[test]
fn an_aborted_index_build_stops_every_run_until_the_index_is_mended() {
    use muster_store::migrate::MigrateOptions;
    use muster_store::schema::Migration;

    const INDEXED: Migration = Migration::new(
        SchemaVersion(2),
        "0002_indexed",
        "DEFINE TABLE IF NOT EXISTS built SCHEMAFULL;\n\
         DEFINE FIELD IF NOT EXISTS n ON built TYPE int;\n\
         DEFINE INDEX IF NOT EXISTS built_n ON built FIELDS n;\n\
         UPSERT built:a SET n = 1; UPSERT built:b SET n = 2;\n",
    );
    const ELSEWHERE: Migration = Migration::new(
        SchemaVersion(3),
        "0003_elsewhere",
        "DEFINE TABLE IF NOT EXISTS elsewhere SCHEMAFULL;\n",
    );
    const AGAIN: Migration = Migration::new(
        SchemaVersion(4),
        "0004_again",
        "REMOVE INDEX IF EXISTS built_n ON built;\n\
         -- muster: next request\n\
         DEFINE INDEX IF NOT EXISTS built_n ON built FIELDS n;\n",
    );
    const OVERWRITTEN: Migration = Migration::new(
        SchemaVersion(5),
        "0005_overwritten",
        "DEFINE INDEX OVERWRITE built_n ON built FIELDS n;\n",
    );

    async fn abort_a_rebuild(server: &ScratchServer) {
        // `CANCEL` answers every statement with an error.
        let _ = server
            .sql("BEGIN; REBUILD INDEX built_n ON built CONCURRENTLY; CANCEL;")
            .await;
        let info = &server.sql("INFO FOR INDEX built_n ON built").await.unwrap()[0];
        assert_eq!(info["building"]["status"], "aborted", "{info}");
    }

    run(|| async {
        let Some((server, admin)) = server().await else {
            return;
        };
        // A build taken for one still running is waited for this long, and then `Unfinished`.
        let options = MigrateOptions {
            settle_timeout: core::time::Duration::from_secs(10),
            poll_every: core::time::Duration::from_millis(20),
        };
        let all = [MIGRATIONS[0], INDEXED, ELSEWHERE, AGAIN, OVERWRITTEN];
        let _ = migrate::migrate_with(&admin, &all[..2], options)
            .await
            .unwrap();
        abort_a_rebuild(&server).await;

        for run in 1..=2 {
            let e = migrate::migrate_with(&admin, &all[..3], options)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &e,
                    MigrateError::IndexBuildFailed { version: SchemaVersion(3), table, index }
                        if table == "built" && index == "built_n"
                ),
                "run {run}: {e:?}"
            );
            assert_eq!(migrate::applied(&admin).await.unwrap().len(), 2);
        }

        server.sql("REBUILD INDEX built_n ON built").await.unwrap();
        let report = migrate::migrate_with(&admin, &all[..3], options)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(report.applied, [SchemaVersion(3)]);

        abort_a_rebuild(&server).await;
        let report = migrate::migrate_with(&admin, &all[..4], options)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(report.applied, [SchemaVersion(4)]);

        // So does one whose first request defines it again with `OVERWRITE`, though the
        // definition is the one it has.
        abort_a_rebuild(&server).await;
        let report = migrate::migrate_with(&admin, &all, options)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(report.applied, [SchemaVersion(5)]);
    });
}
