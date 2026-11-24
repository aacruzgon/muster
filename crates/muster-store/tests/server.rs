//! The schema and the migration runner against a real `surreal start` (4.0.1), signed in as
//! the database users docs/security.md defines: `muster_admin` (owner) migrates, `musterd`
//! (editor) serves. Root, on its own connection, checks what landed.
//!
//! `#[ignore]`d because CI's runners have no SurrealDB binary; run them with
//! `cargo test -p muster-store --all-features -- --ignored`.

#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/server.rs"]
mod server;

use muster_core::ClockCheck;
use muster_store::migrate::{self, MigrateError};
use muster_store::schema::MIGRATIONS;
use muster_store::{
    ConnectOptions, Connection, Credentials, Password, SchemaVersion, StoreError, SurrealStore,
};
use runtime::run;
use server::{Server, User};

const NS: &str = "muster_test";
const DB: &str = "main";

async fn users(server: &Server) {
    server
        .define_users(
            NS,
            DB,
            &[
                User {
                    name: "muster_admin",
                    password: "admin-pass",
                    role: "OWNER",
                    token: "1h",
                },
                User {
                    name: "musterd",
                    password: "musterd-pass",
                    role: "EDITOR",
                    token: "1h",
                },
            ],
        )
        .await;
}

fn as_user(server: &Server, name: &str, password: &str) -> ConnectOptions {
    ConnectOptions::new(
        server.endpoint(),
        NS,
        DB,
        Credentials::Database {
            username: name.to_owned(),
            password: Password::new(password),
        },
    )
}

#[test]
#[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
fn the_admin_migrates_and_the_schema_applies_twice_cleanly() {
    run(|| async {
        let server = Server::start();
        users(&server).await;
        let admin = Connection::open(&as_user(&server, "muster_admin", "admin-pass"))
            .await
            .unwrap();
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.applied, [SchemaVersion(1)]);
        let report = migrate::migrate(&admin).await.unwrap();
        assert_eq!(report.applied, []);
        assert_eq!(report.before, Some(SchemaVersion(1)));

        // The file itself, a second time, through root: every statement succeeds.
        let root = server.root(NS, DB).await;
        let results = root.query(MIGRATIONS[0].text()).await.unwrap();
        assert_eq!(results.num_statements(), 98);
        results.check().unwrap();

        let mut res = root
            .query("INFO FOR DB; SELECT VALUE name FROM schema_migration ORDER BY id;")
            .await
            .unwrap();
        let info: surrealdb::types::Value = res.take(0).unwrap();
        let info = info.into_json_value();
        let tables = info["tables"].as_object().unwrap();
        assert_eq!(tables.len(), 13);
        assert!(
            tables
                .values()
                .all(|d| d.as_str().unwrap().contains(" SCHEMAFULL ")),
            "{tables:?}"
        );
        let names: Vec<String> = res.take(1).unwrap();
        assert_eq!(names, ["0001_init"]);

        // The editor serves on it; its clock guard reads the feed.
        let store = SurrealStore::open(as_user(&server, "musterd", "musterd-pass"))
            .await
            .unwrap();
        assert_eq!(store.clock().check, ClockCheck::Ahead);
    });
}

#[test]
#[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
fn a_database_migrated_by_a_newer_musterd_is_refused() {
    run(|| async {
        let server = Server::start();
        users(&server).await;
        let admin = Connection::open(&as_user(&server, "muster_admin", "admin-pass"))
            .await
            .unwrap();
        let _ = migrate::migrate(&admin).await.unwrap();
        // A newer binary's migration, recorded.
        let root = server.root(NS, DB).await;
        root.query("CREATE schema_migration:2 SET name = '0002_future', applied_at = time::now();")
            .await
            .and_then(surrealdb::IndexedResults::check)
            .unwrap();
        let e = migrate::migrate(&admin).await.unwrap_err();
        assert!(
            matches!(
                e,
                MigrateError::DatabaseNewer {
                    database: SchemaVersion(2),
                    binary: SchemaVersion(1),
                }
            ),
            "{e:?}"
        );
    });
}

#[test]
#[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
fn a_wrong_password_is_refused() {
    run(|| async {
        let server = Server::start();
        users(&server).await;
        let e = Connection::open(&as_user(&server, "musterd", "wrong-pass"))
            .await
            .unwrap_err();
        assert!(matches!(e, StoreError::Unavailable(_)), "{e:?}");
    });
}

/// A named `ALTER FIELD ... MIGRATE` on a table with rows returns while the server is still
/// rewriting them. The runner waits for that before the next request (docs/versioning.md,
/// "the runner waits before it anyway"), so a later request never starts on half-rewritten
/// rows: here the second request throws if the rewrite is still listed as unfinished.
#[test]
#[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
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
        let server = Server::start();
        users(&server).await;
        let admin = Connection::open(&as_user(&server, "muster_admin", "admin-pass"))
            .await
            .unwrap();
        let options = MigrateOptions {
            settle_timeout: core::time::Duration::from_secs(120),
            poll_every: core::time::Duration::from_millis(20),
        };
        let _ = migrate::migrate_with(&admin, &MIGRATIONS[..1], options)
            .await
            .unwrap();
        // Enough rows that the rewrite outlasts the request that started it.
        let root = server.root(NS, DB).await;
        root.query(
            "DEFINE TABLE big SCHEMAFULL; DEFINE FIELD n ON big TYPE int; \
             FOR $i IN 0..30000 { CREATE big SET n = $i; };",
        )
        .await
        .and_then(surrealdb::IndexedResults::check)
        .unwrap();
        let report = migrate::migrate_with(&admin, &[MIGRATIONS[0], REWRITE], options)
            .await
            .unwrap_or_else(|e| panic!("{e:?}: {:?}", core::error::Error::source(&e)));
        assert_eq!(report.applied, [SchemaVersion(2)]);
        let mut res = root
            .query("SELECT count() FROM big WHERE type::is_string(n) GROUP ALL")
            .await
            .unwrap();
        let n: Option<i64> = res.take("count").unwrap();
        assert_eq!(n, Some(30000));
    });
}

/// A migration that fails part-way, on the real server as `muster_admin`: its first request
/// lands, its second fails, it isn't recorded, and the fixed binary's run resumes and
/// records it.
#[test]
#[ignore = "needs SurrealDB 4.0.1 (MUSTER_SURREAL or ~/.local/opt/surreal-4.0.1/surreal)"]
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
        let server = Server::start();
        users(&server).await;
        let admin = Connection::open(&as_user(&server, "muster_admin", "admin-pass"))
            .await
            .unwrap();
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
        let root = server.root(NS, DB).await;
        let mut res = root.query("INFO FOR TABLE extra").await.unwrap();
        let info: surrealdb::types::Value = res.take(0).unwrap();
        let info = info.into_json_value();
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
