//! `restore-test` on a real export, taken as the hourly job takes it, and on broken ones
//! (docs/backup-and-recovery.md, "How an export is made").

use std::path::{Path, PathBuf};
use std::time::Duration;

use muster_core::ExitCode;
use muster_testkit::surreal::ScratchServer;

use super::verify::{counts, everything};
use super::{Rig, chain, migrated, new_task, project, store, task};
use crate::admin::error::AdminError;
use crate::admin::sql::Endpoint;
use crate::admin::surreal_cli::{self, Login, SERVER_PORTS, SurrealCliError, ThrowawayServer};
use crate::admin::verify::{ManifestError, VerifyError};
use crate::admin::{Admin, ROOT_USER, sql::Sql};

/// A seeded database's export as `muster_backup`, with its manifest.
async fn exported() -> Option<(ScratchServer, Rig, PathBuf, PathBuf)> {
    let (server, rig) = migrated().await?;
    everything(&store(&rig, &server).await).await;
    let (export, manifest) = export_of(&server, &rig).await;
    Some((server, rig, export, manifest))
}

/// The database as it is, exported as `muster_backup`, and its manifest.
async fn export_of(server: &ScratchServer, rig: &Rig) -> (PathBuf, PathBuf) {
    let export = rig.dir.path().join("export.surql");
    let backup = server.muster_backup().unwrap();
    surreal_cli::export(
        &surreal_cli::binary(&rig.env),
        &Endpoint::parse(&rig.loaded().database_url).unwrap(),
        Login::Database {
            user: &backup.username,
            password: &backup.password,
        },
        &export,
    )
    .await
    .unwrap();
    let (tasks, events) = counts(server).await;
    let manifest = rig.manifest(tasks, events);
    (export, manifest)
}

fn restore_test(export: &Path, manifest: &Path) -> Admin {
    Admin::RestoreTest {
        file: export.to_owned(),
        manifest: manifest.to_owned(),
    }
}

#[tokio::test]
async fn an_older_manifest_is_skipped_before_starting_or_importing() {
    let mut rig = Rig::new("127.0.0.1:1");
    rig.config = rig.dir.path().join("no-config.toml");
    rig.env.surreal_bin = Some(rig.dir.path().join("no-surreal"));
    let manifest = rig.dir.path().join("older.json");
    std::fs::write(&manifest, r#"{"schema_version":0,"tasks":0,"events":0}"#).unwrap();
    let export = rig.dir.path().join("absent.surql");
    let ran = rig.run(restore_test(&export, &manifest)).await;
    assert!(
        ran.out.is_empty(),
        "a skipped export must never say verify passed"
    );
    let error = ran.err();
    assert!(
        matches!(error, AdminError::Verify(VerifyError::OlderSchema { .. })),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::VersionMismatch);
    assert!(chain(error).contains("not verified: skipped older schema 0"));
}

/// A copy of `export` with `extra` after it.
fn appended(rig: &Rig, export: &Path, name: &str, extra: &str) -> PathBuf {
    let path = rig.dir.path().join(name);
    let mut text = std::fs::read_to_string(export).unwrap();
    text.push_str(extra);
    std::fs::write(&path, text).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn a_faithful_export_passes_without_a_configuration() {
    let Some((_server, mut rig, export, manifest)) = exported().await else {
        return;
    };
    // The weekly drill runs on the Mac, which has no `musterd.toml`.
    rig.config = rig.dir.path().join("absent.toml");
    let out = rig.run(restore_test(&export, &manifest)).await.ok();
    assert!(out.starts_with("verify passed: "), "{out}");
}

/// The `procedure` table's guard and the task table's round event let an import create their
/// records: a database with a definition, a live run, the task it spawned and decisions is
/// restored (docs/procedures.md, "Export, import and restore"). Written as the schema takes
/// them, since the store's procedure transactions are muster-288's.
#[tokio::test(flavor = "multi_thread")]
async fn an_export_with_definitions_runs_and_decisions_passes() {
    let Some((server, rig)) = migrated().await else {
        return;
    };
    let store = store(&rig, &server).await;
    let uwb = project(&store, "uwb").await;
    let parent = task(&store, new_task(&uwb, "Build")).await;
    let child = task(&store, new_task(&uwb, "Audit")).await;
    assert_eq!([parent.to_string(), child.to_string()], ["uwb-1", "uwb-2"]);
    server
        .sql(
            "CREATE procedure:['uwb', 'pr', 1] SET project = project:uwb, name = 'pr', version = 1, \
               defined_by = 'mac:orch', defined_at = time::now(), definition = { name: 'pr', \
               step: [{ name: 'audit', kind: 'task', task: { title: 'Audit', body: '' } }] }; \
             UPDATE task:['uwb', 1] SET decisions = [{ n: 1, question: 'why?', options: ['a'], \
               to: 'person', by: 'mac:a', at: time::now() }], procedure = { name: 'pr', \
               version: 1, step: 'audit', since: '2026-12-12T00:00:00Z', round: 1, \
               rounds: { audit: 1 }, heads: [], start: { issue: 303 }, evidence: {}, \
               authors: ['mac:a'], awaits: 'uwb-2', breaches: 0 }; \
             UPDATE task:['uwb', 2] SET serves = { task: task:['uwb', 1], step: 'audit', round: 1 };",
        )
        .await
        .unwrap();
    let (export, manifest) = export_of(&server, &rig).await;
    let text = std::fs::read_to_string(&export).unwrap();
    for held in ["procedure:['uwb', 'pr', 1]", "awaits: 'uwb-2'", "why?"] {
        assert!(text.contains(held), "the export lacks {held}");
    }
    let out = rig.run(restore_test(&export, &manifest)).await.ok();
    assert!(out.starts_with("verify passed: "), "{out}");

    // An import applies no field types, so `verify` finds a record that doesn't fit them.
    let restored = async |whole: &str, broken: &str| {
        assert!(text.contains(whole), "the export lacks {whole}");
        let bad = rig.dir.path().join("bad.surql");
        std::fs::write(&bad, text.replace(whole, broken)).unwrap();
        let ran = rig.run(restore_test(&bad, &manifest)).await;
        (ran.out.clone(), ran.err())
    };
    for (field, whole, broken) in [
        ("decisions", "n: 1, options", "n: 'one', options"),
        ("serves", "{ round: 1, step", "{ step"),
    ] {
        let (out, error) = restored(whole, broken).await;
        assert!(
            out.contains(&format!("verify: task.{field} doesn't fit"))
                && matches!(error, AdminError::ChecksFailed { .. }),
            "{broken}: {out}{}",
            chain(error)
        );
    }
    // A key the type doesn't have is refused by the import itself, as an undeclared field is.
    let asked = "question: 'why?'";
    let (out, error) = restored(asked, &format!("{asked}, surprise: true")).await;
    assert!(
        matches!(error, AdminError::Surreal(SurrealCliError::Failed { .. })),
        "{out}{}",
        chain(error)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_that_exits_non_zero_fails_whatever_it_imported() {
    let Some((_server, rig, export, manifest)) = exported().await else {
        return;
    };
    // Every statement of the export applies, and one more fails: the data is complete, and
    // the import still failed.
    let partly = appended(&rig, &export, "partly.surql", "\nTHROW 'broken';\n");
    let unreadable = appended(&rig, &export, "unreadable.surql", "\nINSERT [ {{{\n");
    let truncated = rig.dir.path().join("truncated.surql");
    let text = std::fs::read(&export).unwrap();
    std::fs::write(&truncated, &text[..text.len() - 40]).unwrap();
    for file in [partly, unreadable, truncated] {
        let ran = rig.run(restore_test(&file, &manifest)).await;
        assert_eq!(ran.out, "", "verify ran after a failed import");
        let error = ran.err();
        assert!(
            matches!(
                error,
                AdminError::Surreal(SurrealCliError::Failed {
                    command: "import",
                    ..
                })
            ),
            "{error}"
        );
        assert_eq!(error.exit_code(), ExitCode::BadInput);
        // The claim tokens the export holds aren't printed with the error.
        let shown = chain(error);
        let longest = shown
            .split(|c: char| !c.is_ascii_hexdigit())
            .map(str::len)
            .max()
            .unwrap_or(0);
        assert!(longest < 64, "{shown}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_record_that_imports_fails_verify() {
    let Some((_server, rig, export, manifest)) = exported().await else {
        return;
    };
    let bad = appended(
        &rig,
        &export,
        "bad.surql",
        "\nINSERT RELATION [ { id: blocks:dangling, in: task:['uwb', 1], out: task:['uwb', 999] } ];\n",
    );
    let ran = rig.run(restore_test(&bad, &manifest)).await;
    assert_eq!(
        ran.out,
        "verify: blocks: edges that don't join two existing tasks, 1 record(s): blocks:dangling\n"
    );
    let error = ran.err();
    assert!(
        matches!(error, AdminError::ChecksFailed { findings: 1 }),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::Internal);
}

/// The tear #113's audit built: the export holds an event, but its task from before the
/// write that recorded it. Every count matches.
#[tokio::test(flavor = "multi_thread")]
async fn a_torn_export_with_a_task_behind_its_newest_event_fails() {
    let Some((_server, rig, export, manifest)) = exported().await else {
        return;
    };
    rig.run(restore_test(&export, &manifest)).await.ok();
    let torn = appended(
        &rig,
        &export,
        "torn.surql",
        "\nUPDATE task:['uwb', 3] SET rev -= 1;\n",
    );
    let ran = rig.run(restore_test(&torn, &manifest)).await;
    assert_eq!(
        ran.out,
        "verify: task: rev behind the newest event's task_rev, as in a torn export, \
         1 record(s): task:['uwb', 3] (rev 3, newest event 4)\n"
    );
    let error = ran.err();
    assert!(
        matches!(error, AdminError::ChecksFailed { findings: 1 }),
        "{error}"
    );
    assert_eq!(error.exit_code(), ExitCode::Internal);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_short_of_the_manifest_fails() {
    let Some((server, rig, export, _)) = exported().await else {
        return;
    };
    let (tasks, events) = counts(&server).await;
    let ran = rig
        .run(restore_test(&export, &rig.manifest(tasks, events + 1)))
        .await;
    assert!(
        ran.out.starts_with("verify: event: the manifest counts "),
        "{}",
        ran.out
    );
    assert!(ran.result.is_err());
}

#[tokio::test]
async fn the_manifest_and_the_export_are_looked_at_before_a_server_starts() {
    let mut rig = Rig::new("127.0.0.1:1");
    // No binary could start: an error about it would mean the files came second.
    rig.env.surreal_bin = Some(rig.dir.path().join("no-surreal"));
    let manifest = rig.manifest(0, 0);
    let absent = rig.dir.path().join("absent.surql");
    let error = rig.run(restore_test(&absent, &manifest)).await.err();
    assert!(
        matches!(&error, AdminError::Export { path, .. } if *path == absent),
        "{error}"
    );
    std::fs::write(&absent, "OPTION IMPORT;").unwrap();
    let error = rig
        .run(restore_test(&absent, &rig.dir.path().join("no.json")))
        .await
        .err();
    assert!(
        matches!(
            error,
            AdminError::Verify(VerifyError::Manifest(ManifestError::Read { .. }))
        ),
        "{error}"
    );
    // With both there, the binary is what fails.
    let error = rig.run(restore_test(&absent, &manifest)).await.err();
    assert!(
        matches!(error, AdminError::Surreal(SurrealCliError::Run { .. })),
        "{error}"
    );
}

/// Whether the process `pid` is gone, or a zombie waiting to be reaped.
fn gone(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn the_throwaway_server_is_on_musters_ports_and_dies_with_its_owner() {
    let Ok(binary) = muster_testkit::surreal::Locator::from_env().resolve() else {
        assert!(
            std::env::var(muster_testkit::surreal::REQUIRE_ENV).as_deref() != Ok("1"),
            "MUSTER_REQUIRE_SURREAL=1 and there is no surreal binary"
        );
        return;
    };
    let server = ThrowawayServer::start(&binary).await.unwrap();
    assert!(SERVER_PORTS.contains(&server.port()), "{}", server.port());
    // Only its own root password signs in.
    let endpoint = server.endpoint();
    assert!(
        Sql::root(&endpoint, ROOT_USER, server.root_password())
            .await
            .is_ok()
    );
    assert!(Sql::root(&endpoint, ROOT_USER, "root").await.is_err());
    assert!(!format!("{server:?}").contains(server.root_password()));
    let stopped = server.pid().unwrap();
    server.stop().await;
    assert!(gone(stopped), "{stopped}");

    // Dropped without being stopped, as when a command is cancelled.
    let server = ThrowawayServer::start(&binary).await.unwrap();
    let dropped = server.pid().unwrap();
    drop(server);
    for _ in 0..200 {
        if gone(dropped) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the dropped server {dropped} still runs");
}

#[tokio::test]
async fn a_server_that_exits_is_reported_as_not_starting() {
    let error = ThrowawayServer::start(Path::new("false"))
        .await
        .unwrap_err();
    assert!(matches!(error, SurrealCliError::NotReady { .. }), "{error}");
}
