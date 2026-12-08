//! `musterd admin migrate`: `musterd`'s side of the migration runner
//! (`muster_store::migrate`; docs/versioning.md, "Schema migrations"). It refuses while
//! `musterd` runs, connects as `muster_admin`, takes an export and applies the missing
//! migrations. A migration only goes forward, so the export, taken just before, is what
//! undoes one.
//!
//! The export is plaintext, mode 600, in `~/.local/share/muster/exports/`
//! (docs/operations.md), as `pre-migrate-<time>.surql`. It is taken even when nothing is
//! missing, so every run leaves one.

use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use muster_store::migrate::{self, MigrationReport};
use muster_store::{Connection, schema};

use crate::admin::define_users::{MUSTER_ADMIN, Secret};
use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::surreal_cli::{self, Login};
use crate::admin::{Setup, require_stopped, write_line};

/// Where the export goes, under the home directory.
const EXPORT_DIRECTORY: &str = ".local/share/muster/exports";

/// Runs `migrate`.
pub(crate) async fn run(setup: &Setup, env: &Env, out: &mut impl Write) -> Result<(), AdminError> {
    require_stopped(env).await?;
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

#[cfg(test)]
mod tests {
    use muster_store::SchemaVersion;

    use super::*;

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
