//! `migrate`: from an empty database and an up-to-date one, refused while `musterd` runs,
//! and every way it fails (docs/versioning.md, "Schema migrations").

use std::path::PathBuf;

use muster_core::ExitCode;
use muster_testkit::surreal::{Provision, ScratchServer};
use serde_json::{Value, json};

use super::{Rig, chain, migrated, mode, project, rows, server, store, task, wait_until_silent};
use crate::admin::error::AdminError;
use crate::admin::socket::SocketError;
use crate::admin::{Admin, tests::new_task};

/// The migrations the database records; none when it has no `schema_migration` table.
async fn recorded(server: &ScratchServer) -> Value {
    let info = rows(server, "INFO FOR DB").await;
    if info["tables"].get("schema_migration").is_none() {
        return json!([]);
    }
    rows(server, "SELECT VALUE name FROM schema_migration").await
}

async fn empty() -> Option<(ScratchServer, Rig)> {
    let server = server(Provision::Muster).await?;
    let rig = Rig::of(&server);
    Some((server, rig))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_database_is_exported_then_migrated() {
    let Some((server, rig)) = empty().await else {
        return;
    };
    let out = rig.run(Admin::Migrate).await.ok();
    assert!(
        out.contains("applied 0001_init; the database is at schema 1"),
        "{out}"
    );
    assert_eq!(recorded(&server).await, json!(["0001_init"]));
    let exports = rig.exports();
    let [export] = exports.as_slice() else {
        panic!("{exports:?}");
    };
    assert!(out.contains(export.to_str().unwrap()), "{out}");
    let name = export.file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("pre-migrate-") && export.extension().is_some_and(|e| e == "surql"),
        "{name}"
    );
    assert_eq!(mode(export), 0o600);
    assert_eq!(mode(export.parent().unwrap()), 0o700);
    let text = std::fs::read_to_string(export).unwrap();
    assert!(text.contains("OPTION IMPORT"), "{text}");
    // Taken before the migration: it holds none of it.
    assert!(!text.contains("DEFINE TABLE task"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_up_to_date_database_is_exported_and_left_as_it_is() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let key = project(&store, "uwb").await;
    task(&store, new_task(&key, "kept in the export")).await;
    let before = rows(&server, "INFO FOR DB").await;

    let out = rig.run(Admin::Migrate).await.ok();
    assert!(
        out.contains("the database is up to date at schema 1"),
        "{out}"
    );
    assert_eq!(recorded(&server).await, json!(["0001_init"]));
    assert_eq!(rows(&server, "INFO FOR DB").await, before);
    let exports = rig.exports();
    assert_eq!(exports.len(), 2, "{exports:?}");
    // The newer export is of the database as it was, its data and schema in it.
    let text = std::fs::read_to_string(&exports[1]).unwrap();
    assert!(text.contains("kept in the export"), "{text}");
    assert!(text.contains("DEFINE TABLE task"), "{text}");
    // `--users false`: no user, and so no password hash, is in it.
    assert!(!text.contains("DEFINE USER"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn it_refuses_while_the_admin_socket_answers() {
    let Some((server, rig)) = empty().await else {
        return;
    };
    let listener = rig.fake_socket();
    let error = rig.run(Admin::Migrate).await.err();
    assert!(
        matches!(&error, AdminError::MusterdRunning { socket } if *socket == rig.socket()),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::BadInput);
    assert!(
        error.to_string().contains("stop `musterd` first"),
        "{error}"
    );
    // The refusal came before anything: no export, no migration.
    assert_eq!(rig.exports(), Vec::<PathBuf>::new());
    assert_eq!(recorded(&server).await, json!([]));

    // A socket file nothing listens on is a stopped `musterd`.
    drop(listener);
    wait_until_silent(&rig.socket()).await;
    assert!(rig.socket().exists());
    rig.run(Admin::Migrate).await.ok();
    assert_eq!(recorded(&server).await, json!(["0001_init"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn it_refuses_when_it_cant_tell_whether_musterd_runs() {
    let Some((server, mut rig)) = empty().await else {
        return;
    };
    rig.env.runtime_dir = None;
    let error = rig.run(Admin::Migrate).await.err();
    assert!(
        matches!(error, AdminError::Socket(SocketError::NoRuntimeDir)),
        "{error}"
    );
    assert_eq!(rig.exports(), Vec::<PathBuf>::new());
    assert_eq!(recorded(&server).await, json!([]));
}

/// 0001's `blocks_pair` is `UNIQUE`. Two edges with the same ends, in a table made before
/// the migration, make its build fail.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_unique_index_build_is_a_failed_migration() {
    let Some((server, rig)) = empty().await else {
        return;
    };
    server
        .sql(
            "DEFINE TABLE blocks TYPE RELATION SCHEMALESS; \
             INSERT RELATION INTO blocks [\
             { id: blocks:a, in: task:a, out: task:b }, \
             { id: blocks:b, in: task:a, out: task:b }]",
        )
        .await
        .unwrap();
    let error = rig.run(Admin::Migrate).await.err();
    let AdminError::Migrate { export, .. } = &error else {
        panic!("{error}");
    };
    assert!(export.exists(), "{}", export.display());
    assert_eq!(error.exit_code(), ExitCode::BadInput);
    let export = export.clone();
    let shown = chain(error);
    assert!(shown.contains("the migration failed"), "{shown}");
    assert!(shown.contains(export.to_str().unwrap()), "{shown}");
    assert!(shown.contains("blocks_pair"), "{shown}");
    assert_eq!(recorded(&server).await, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_export_migrates_nothing_and_leaves_no_file() {
    let Some((server, mut rig)) = empty().await else {
        return;
    };
    // A password the server refuses.
    let admin = std::fs::read(rig.dir.path().join("admin.pass")).unwrap();
    rig.password("admin.pass", "wrong");
    let error = rig.run(Admin::Migrate).await.err();
    let shown = chain(error);
    assert!(shown.contains("`surreal export` failed"), "{shown}");
    assert_eq!(rig.exports(), Vec::<PathBuf>::new());
    assert_eq!(recorded(&server).await, json!([]));

    // A binary that isn't there.
    std::fs::write(rig.dir.path().join("admin.pass"), admin).unwrap();
    rig.env.surreal_bin = Some(rig.dir.path().join("no-surreal"));
    let error = rig.run(Admin::Migrate).await.err();
    assert_eq!(error.exit_code(), ExitCode::BadInput);
    let shown = chain(error);
    assert!(shown.contains("no-surreal"), "{shown}");
    assert_eq!(rig.exports(), Vec::<PathBuf>::new());
    assert_eq!(recorded(&server).await, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_home_there_is_nowhere_to_export_to() {
    let Some((server, mut rig)) = empty().await else {
        return;
    };
    rig.env.home = None;
    let error = rig.run(Admin::Migrate).await.err();
    assert!(matches!(error, AdminError::NoHome), "{error}");
    assert_eq!(recorded(&server).await, json!([]));
}
