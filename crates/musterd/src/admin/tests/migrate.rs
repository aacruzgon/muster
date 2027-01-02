//! `migrate`: from an empty database and an up-to-date one, refused while `musterd` runs,
//! and every way it fails (docs/versioning.md, "Schema migrations").

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use muster_core::ExitCode;
use muster_testkit::surreal::{Provision, ScratchServer};
use serde_json::{Value, json};

use super::define_users::{DEFINE_USERS, bare};
use super::{Rig, chain, migrated, mode, project, rows, server, store, task};
use crate::admin::error::AdminError;
use crate::admin::socket::SocketError;
use crate::admin::sql::Endpoint;
use crate::admin::surreal_cli::{self, Login};
use crate::admin::{Admin, tests::new_task};

/// What every failed migration tells the operator to do with the export it names.
const COPY_IT: &str = "copy the export you would restore elsewhere before you run `migrate` again";

/// The migrations the database records; none when it has no `schema_migration` table.
async fn recorded(server: &ScratchServer) -> Value {
    let info = rows(server, "INFO FOR DB").await;
    if info["tables"].get("schema_migration").is_none() {
        return json!([]);
    }
    rows(
        server,
        "SELECT VALUE name FROM schema_migration ORDER BY id",
    )
    .await
}

async fn empty() -> Option<(ScratchServer, Rig)> {
    let server = server(Provision::Muster).await?;
    let rig = Rig::of(&server);
    Some((server, rig))
}

/// Four completed exports in the migration's home directory, before any new export.
fn old_exports(rig: &Rig) -> Vec<PathBuf> {
    let directory = rig
        .env
        .home
        .as_ref()
        .unwrap()
        .join(".local/share/muster/exports");
    std::fs::create_dir_all(&directory).unwrap();
    (1..=4)
        .map(|day| {
            let path = directory.join(format!("pre-migrate-202601{day:02}T120000.000Z.surql"));
            std::fs::write(&path, "old export").unwrap();
            path
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn migrate_keeps_two_old_exports_and_the_new_one() {
    let Some((_server, rig)) = empty().await else {
        return;
    };
    let old = old_exports(&rig);
    rig.run(Admin::Migrate).await.ok();
    let exports = rig.exports();
    assert_eq!(exports.len(), 3, "{exports:?}");
    assert_eq!(&exports[..2], &old[2..]);
    assert!(!old[0].exists());
    assert!(!old[1].exists());
    assert!(
        std::fs::read_to_string(&exports[2])
            .unwrap()
            .contains("OPTION IMPORT")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_prune_stops_migrate_before_exporting_or_applying_migrations() {
    let Some((server, rig)) = empty().await else {
        return;
    };
    let old = old_exports(&rig);
    let directory = old[0].parent().unwrap();
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o500)).unwrap();
    let ran = rig.run(Admin::Migrate).await;
    // Restore permissions before assertions, so the temporary directory can be removed.
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    let error = ran.err();
    assert!(
        matches!(&error, AdminError::PruneExports { path, source }
        if path == &old[1] && source.kind() == std::io::ErrorKind::PermissionDenied),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::BadInput);
    assert!(chain(error).contains("can't prune pre-migration exports"));
    assert_eq!(rig.exports(), old);
    assert_eq!(recorded(&server).await, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_database_is_exported_then_migrated() {
    let Some((server, rig)) = empty().await else {
        return;
    };
    let out = rig.run(Admin::Migrate).await.ok();
    assert!(
        out.contains(
            "applied 0001_init, 0002_task_status_first, 0003_event_archive, 0004_notices, \
             0005_agents, 0006_agy, 0007_machines, 0008_task_status_order, 0009_stopwords, \
             0010_search_long_text, \
             0011_background_change, 0012_procedures, 0013_task_serves, \
             0014_search_index_cap, 0015_notice_detail, 0016_claim_lease, \
             0017_background_by_time, 0018_task_created_by, 0019_agent_orchestrator, 0020_roadmap, \
             0021_event_archive_later, 0022_note_source, 0023_outside_withheld; the database is at schema 23"
        ),
        "{out}"
    );
    assert_eq!(
        recorded(&server).await,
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
        out.contains("the database is up to date at schema 23"),
        "{out}"
    );
    assert_eq!(
        recorded(&server).await,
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
async fn it_refuses_while_the_admin_socket_lock_is_held() {
    let Some((server, rig)) = empty().await else {
        return;
    };
    rig.stale_socket();
    let lock = rig.hold_socket_lock();
    let error = rig.run(Admin::Migrate).await.err();
    assert!(
        matches!(&error, AdminError::Socket(SocketError::LockHeld(socket)) if *socket == rig.socket()),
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

    // Once the lock is free, the same leftover socket doesn't prevent a migration.
    lock.unlock().unwrap();
    assert!(rig.socket().exists());
    rig.run(Admin::Migrate).await.ok();
    assert_eq!(
        recorded(&server).await,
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
    assert!(shown.contains(COPY_IT), "{shown}");
    assert_eq!(recorded(&server).await, json!([]));
}

/// The export to restore is the one from before the first attempt: a rerun exports what the
/// failed attempts left, so however often a stuck migration is run again, its reruns' exports
/// don't push that one out, nor does the next run after one that succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn reruns_of_a_stuck_migration_keep_the_export_from_before_the_first() {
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
    old_exports(&rig);
    let mut first = None;
    for attempt in 1..=5 {
        let error = rig.run(Admin::Migrate).await.err();
        let AdminError::Migrate {
            export, earlier, ..
        } = &error
        else {
            panic!("{error}");
        };
        let export = earlier.first.as_ref().unwrap_or(export);
        let exports = rig.exports();
        let first = first.get_or_insert_with(|| exports.last().unwrap().clone());
        assert!(
            exports.contains(first),
            "attempt {attempt}: {first:?} isn't in {exports:?}"
        );
        assert!(exports.len() <= 4, "attempt {attempt}: {exports:?}");
        assert_eq!(export, first, "attempt {attempt} names the one to restore");
    }
    let first = first.unwrap();
    let half_migrated = |path: &PathBuf| {
        std::fs::read_to_string(path)
            .unwrap()
            .contains("DEFINE TABLE task")
    };
    assert!(!half_migrated(&first));
    assert!(half_migrated(rig.exports().last().unwrap()));

    // The rows are fixed, the migration goes through, and the next run keeps it still.
    server
        .sql("REMOVE INDEX IF EXISTS blocks_pair ON blocks; DELETE blocks:b")
        .await
        .unwrap();
    let out = rig.run(Admin::Migrate).await.ok();
    assert!(
        out.contains(&format!(
            "an earlier run didn't finish; the export from before it is {}",
            first.display()
        )),
        "{out}"
    );
    let out = rig.run(Admin::Migrate).await.ok();
    assert!(!out.contains("an earlier run"), "{out}");
    assert!(rig.exports().contains(&first), "{:?}", rig.exports());
}

/// The recovery the docs give: a migration fails, its export is restored into an empty
/// database, and work goes on. When the next migration fails too, the export to go back to is
/// the first since the restore, which alone holds that work, and no rerun pushes it out.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_export_since_a_restore_is_named_and_kept() {
    let Some((server, rig)) = bare(["m", "a", "b"]).await else {
        return;
    };
    rig.run(DEFINE_USERS).await.ok();
    server
        .sql(
            "USE NS muster DB main; DEFINE TABLE blocks TYPE RELATION SCHEMALESS; \
             INSERT RELATION INTO blocks [\
             { id: blocks:a, in: task:a, out: task:b }, \
             { id: blocks:b, in: task:a, out: task:b }]",
        )
        .await
        .unwrap();
    rig.run(Admin::Migrate).await.err();
    let before = rig.exports().remove(0);

    // Restored into an empty server, as docs/backup-and-recovery.md has it.
    let Some(restored) = super::server(Provision::Bare).await else {
        return;
    };
    let config = std::fs::read_to_string(&rig.config).unwrap();
    std::fs::write(
        &rig.config,
        config.replace(&server.address(), &restored.address()),
    )
    .unwrap();
    rig.password("root.pass", &restored.root().password);
    surreal_cli::import(
        &surreal_cli::binary(&rig.env),
        &Endpoint::parse(&rig.loaded().database_url).unwrap(),
        Login::Root {
            password: &restored.root().password,
        },
        &before,
    )
    .await
    .unwrap();
    rig.run(DEFINE_USERS).await.ok();
    restored
        .sql(
            "USE NS muster DB main; \
             INSERT RELATION INTO blocks { id: blocks:since, in: task:a, out: task:c }",
        )
        .await
        .unwrap();

    let mut since = None;
    for attempt in 1..=5 {
        // As the install scripts do before each `migrate`.
        rig.run(DEFINE_USERS).await.ok();
        let error = rig.run(Admin::Migrate).await.err();
        assert!(matches!(&error, AdminError::Migrate { .. }), "{error}");
        let exports = rig.exports();
        let since = since.get_or_insert_with(|| exports.last().unwrap().clone());
        for export in [&before, since] {
            assert!(
                exports.contains(export),
                "attempt {attempt}: {export:?} isn't in {exports:?}"
            );
        }
        assert!(exports.len() <= 5, "attempt {attempt}: {exports:?}");
        let shown = chain(error);
        let restore = if attempt == 1 {
            format!("the export taken before it is at {}", since.display())
        } else {
            format!(
                "the one from before the first attempt is at {}: restore that one",
                since.display()
            )
        };
        assert!(shown.contains(&restore), "attempt {attempt}: {shown}");
        let older = format!(
            "from before the database was restored left {}, which holds nothing written since",
            before.display()
        );
        assert!(shown.contains(&older), "attempt {attempt}: {shown}");
        assert!(shown.contains(COPY_IT), "attempt {attempt}: {shown}");
    }
    let holds_the_work = |path: &PathBuf| {
        std::fs::read_to_string(path)
            .unwrap()
            .contains("blocks:since")
    };
    assert!(holds_the_work(&since.unwrap()));
    assert!(!holds_the_work(&before));
}

/// A version that can't be read is no empty database's, which every earlier run would seem to
/// have left unfinished: nothing is exported or changed, and no export is named.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_schema_version_stops_it_before_an_export() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let exports = rig.exports();
    server
        .sql("CREATE schema_migration:unreadable SET name = 'x', applied_at = time::now()")
        .await
        .unwrap();
    let error = rig.run(Admin::Migrate).await.err();
    assert!(matches!(&error, AdminError::SchemaVersion(_)), "{error}");
    assert_eq!(error.exit_code(), ExitCode::BadInput);
    let shown = chain(error);
    assert!(shown.contains("nothing was exported or changed"), "{shown}");
    assert_eq!(rig.exports(), exports);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_export_migrates_nothing_and_leaves_no_file() {
    let Some((server, mut rig)) = empty().await else {
        return;
    };
    // A password the server refuses: the sign-in fails before an export is begun, as it
    // does for every command that connects as `muster_admin`.
    let admin = std::fs::read(rig.dir.path().join("admin.pass")).unwrap();
    rig.password("admin.pass", "wrong");
    let error = rig.run(Admin::Migrate).await.err();
    assert_eq!(error.exit_code(), ExitCode::Unreachable, "{error}");
    assert_eq!(rig.exports(), Vec::<PathBuf>::new());
    assert_eq!(recorded(&server).await, json!([]));
    std::fs::write(rig.dir.path().join("admin.pass"), admin).unwrap();

    // An export that exits non-zero.
    let failing = rig.dir.path().join("failing-surreal");
    muster_testkit::script::write_executable(
        &failing,
        "#!/bin/sh\necho 'export refused' >&2\nexit 1\n",
    );
    rig.env.surreal_bin = Some(failing);
    let error = rig.run(Admin::Migrate).await.err();
    assert_eq!(error.exit_code(), ExitCode::BadInput);
    let shown = chain(error);
    assert!(shown.contains("`surreal export` failed"), "{shown}");
    assert!(shown.contains("export refused"), "{shown}");
    assert_eq!(rig.exports(), Vec::<PathBuf>::new());
    assert_eq!(recorded(&server).await, json!([]));

    // A binary that isn't there.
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

/// SurrealDB not answering is exit 6, as for every other admin command that connects to it,
/// and no export is begun.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_database_is_exit_6_and_leaves_no_export() {
    let rig = Rig::new("127.0.0.1:1");
    rig.password("admin.pass", "anything");
    let error = rig.run(Admin::Migrate).await.err();
    assert_eq!(error.exit_code(), ExitCode::Unreachable, "{error}");
    assert_eq!(rig.exports(), Vec::<PathBuf>::new());
}
