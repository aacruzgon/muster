//! `musterd admin migrate`: `musterd`'s side of the migration runner
//! (`muster_store::migrate`; docs/versioning.md, "Schema migrations"). It takes the
//! exclusive admin lock, connects as `muster_admin`, takes an export and applies the
//! missing migrations before releasing the lock. A migration only goes forward, so the
//! export, taken just before, is what undoes one.
//!
//! The export is plaintext, mode 600, in `~/.local/share/muster/exports/`
//! (docs/operations.md), as `pre-migrate-<time>.surql`. It is taken even when nothing is
//! missing, so every run leaves one. Before it is written, only the newest two existing
//! `pre-migrate-*.surql` files are kept, leaving three after a successful export.

use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use muster_store::migrate::{self, MigrationReport};
use muster_store::{Connection, schema};

use crate::Secret;
use crate::admin::define_users::MUSTER_ADMIN;
use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::socket::lock_for_admin;
use crate::admin::surreal_cli::{self, Login};
use crate::admin::{Setup, write_line};

/// Where the export goes, under the home directory.
const EXPORT_DIRECTORY: &str = ".local/share/muster/exports";

/// Runs `migrate`.
pub(crate) async fn run(setup: &Setup, env: &Env, out: &mut impl Write) -> Result<(), AdminError> {
    let _lock = lock_for_admin(env).await?;
    let password = setup.password(MUSTER_ADMIN)?;
    // Signed in first, so a database that doesn't answer, or refuses the password, is exit
    // 6 as for the other commands that connect to it, and no export is begun.
    let options = setup.connect_options(MUSTER_ADMIN, &password);
    let connection = Connection::open(&options).await?;
    let export = take_export(setup, env, &password).await?;
    write_line(
        out,
        format_args!("exported the database to {}", export.display()),
    )?;
    let report = migrate::migrate(&connection)
        .await
        .map_err(|source| AdminError::Migrate { export, source })?;
    write_line(out, format_args!("{}", describe(&report)))
}

/// What a run did, in a line.
fn describe(report: &MigrationReport) -> String {
    if report.applied.is_empty() {
        return format!("the database is up to date at schema {}", report.after.0);
    }
    let names: Vec<&str> = schema::MIGRATIONS
        .iter()
        .filter(|migration| report.applied.contains(&migration.version()))
        .map(schema::Migration::name)
        .collect();
    format!(
        "applied {}; the database is at schema {}",
        names.join(", "),
        report.after.0
    )
}

/// `surreal export` as `muster_admin` into a new file under [`EXPORT_DIRECTORY`]. A file
/// appears under its name only when the export succeeded.
async fn take_export(setup: &Setup, env: &Env, password: &Secret) -> Result<PathBuf, AdminError> {
    let home = env.home.as_deref().ok_or(AdminError::NoHome)?;
    let directory = home.join(EXPORT_DIRECTORY);
    let at = |path: &Path| {
        let path = path.to_owned();
        move |source| AdminError::ExportFile { path, source }
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)
        .map_err(at(&directory))?;
    prune_exports(&directory)?;
    let name = format!(
        "pre-migrate-{}.surql",
        Timestamp::now().strftime("%Y%m%dT%H%M%S%.3fZ")
    );
    let export = directory.join(&name);
    let partial = directory.join(format!("{name}.partial"));
    // Made here, so it holds claim tokens at mode 600 from its first byte; the command
    // writes into it.
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)
        .and_then(|file| file.set_permissions(Permissions::from_mode(0o600)))
        .map_err(at(&partial))?;
    let login = Login::Database {
        user: MUSTER_ADMIN.name,
        password: password.expose(),
    };
    let exported = surreal_cli::export(
        &surreal_cli::binary(env),
        &setup.endpoint()?,
        login,
        &partial,
    )
    .await
    .map_err(AdminError::from)
    .and_then(|()| {
        fs::set_permissions(&partial, Permissions::from_mode(0o600))
            .and_then(|()| fs::rename(&partial, &export))
            .map_err(at(&export))
    });
    if let Err(error) = exported {
        fs::remove_file(&partial).ok();
        return Err(error);
    }
    Ok(export)
}

/// Keeps the newest two completed pre-migration exports. Their UTC timestamp names sort
/// chronologically; modification times can change when files are copied or restored.
/// Directories, symlinks, partial exports and every other name are left alone.
fn prune_exports(directory: &Path) -> Result<(), AdminError> {
    let at = |path: &Path| {
        let path = path.to_owned();
        move |source| AdminError::PruneExports { path, source }
    };
    let mut exports = Vec::new();
    for entry in fs::read_dir(directory).map_err(at(directory))? {
        let entry = entry.map_err(at(directory))?;
        let name = entry.file_name();
        let Some(suffix) = name
            .to_str()
            .and_then(|name| name.strip_prefix("pre-migrate-"))
        else {
            continue;
        };
        if suffix.strip_suffix(".surql").is_none_or(str::is_empty) {
            continue;
        }
        if entry.file_type().map_err(at(&entry.path()))?.is_file() {
            exports.push(entry.path());
        }
    }
    exports.sort_unstable_by(|a, b| b.cmp(a));
    for export in exports.into_iter().skip(2) {
        fs::remove_file(&export).map_err(at(&export))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use muster_store::SchemaVersion;

    use super::*;

    #[test]
    fn four_old_exports_leave_two_and_other_entries_are_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let names = [
            "pre-migrate-20261201T120000.000Z.surql",
            "pre-migrate-20261202T120000.000Z.surql",
            "pre-migrate-20261203T120000.000Z.surql",
            "pre-migrate-20261204T120000.000Z.surql",
        ];
        // Write in reverse chronological order: the names, not write order, decide age.
        for name in names.iter().rev() {
            fs::write(dir.path().join(name), name).unwrap();
        }
        let others = [
            "hourly.surql",
            "pre-migrate-20261101T120000.000Z.surql.partial",
            "pre-migrate-.surql",
            "pre-migrate-20261101T120000.000Z.json",
            "other-pre-migrate-20261101T120000.000Z.surql",
        ];
        for name in others {
            fs::write(dir.path().join(name), "untouched").unwrap();
        }
        let directory = dir.path().join("pre-migrate-directory.surql");
        fs::create_dir(&directory).unwrap();
        let link = dir.path().join("pre-migrate-link.surql");
        std::os::unix::fs::symlink(dir.path().join(others[0]), &link).unwrap();

        prune_exports(dir.path()).unwrap();
        for (index, name) in names.iter().enumerate() {
            assert_eq!(dir.path().join(name).exists(), index >= 2, "{name}");
        }
        for name in others {
            assert_eq!(
                fs::read_to_string(dir.path().join(name)).unwrap(),
                "untouched"
            );
        }
        assert!(directory.is_dir());
        assert!(link.is_symlink());
    }

    #[test]
    fn up_to_two_exports_need_no_pruning() {
        let dir = tempfile::tempdir().unwrap();
        for count in 0..=2 {
            if count > 0 {
                fs::write(
                    dir.path().join(format!("pre-migrate-{count}.surql")),
                    "kept",
                )
                .unwrap();
            }
            prune_exports(dir.path()).unwrap();
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), count);
        }
    }

    #[test]
    fn a_run_says_what_it_applied() {
        let up_to_date = MigrationReport {
            before: Some(SchemaVersion(1)),
            applied: Vec::new(),
            after: SchemaVersion(1),
        };
        assert_eq!(
            describe(&up_to_date),
            "the database is up to date at schema 1"
        );
        let first = MigrationReport {
            before: None,
            applied: vec![SchemaVersion(1)],
            after: SchemaVersion(1),
        };
        assert_eq!(
            describe(&first),
            "applied 0001_init; the database is at schema 1"
        );
    }
}
