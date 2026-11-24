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
