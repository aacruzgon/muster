//! `musterd admin migrate`: `musterd`'s side of the migration runner
//! (`muster_store::migrate`; docs/versioning.md, "Schema migrations"). It takes the
//! exclusive admin lock, connects as `muster_admin`, takes an export and applies the
//! missing migrations before releasing the lock. A migration only goes forward, so the
//! export, taken just before, is what undoes one.
//!
//! The export is plaintext, mode 600, in `~/.local/share/muster/exports/`
//! (docs/operations.md), as `pre-migrate-<time>-<from>-to-<to>.surql`, with the schema version
//! it was taken at and the one the run is to reach. It is taken even when nothing is missing,
//! so every run leaves one. Before it is written, only the newest two existing
//! `pre-migrate-*.surql` files are kept, leaving three after a successful export, or four with
//! the one from before the first attempt of a migration that was run again ([`prune_exports`]).

use std::collections::BTreeSet;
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
    // A read that fails here fails the run's own, which reports it, so no version is taken as
    // the empty database's: that can only keep an export too many.
    let from = migrate::applied(&connection)
        .await
        .ok()
        .and_then(|applied| applied.last().map(|m| m.version.0))
        .unwrap_or(0);
    let (export, first) = take_export(setup, env, &password, from).await?;
    write_line(
        out,
        format_args!("exported the database to {}", export.display()),
    )?;
    if let Some(first) = &first {
        write_line(
            out,
            format_args!(
                "an earlier run didn't finish; the export from before it is {}",
                first.display()
            ),
        )?;
    }
    // The one to restore is from before the first attempt.
    let export = first.unwrap_or(export);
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
/// appears under its name only when the export succeeded. Returns it, and, if the run is a
/// rerun, the export from before the first attempt ([`prune_exports`]).
async fn take_export(
    setup: &Setup,
    env: &Env,
    password: &Secret,
    from: u32,
) -> Result<(PathBuf, Option<PathBuf>), AdminError> {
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
    let first = prune_exports(&directory, from)?;
    let name = format!(
        "pre-migrate-{}-{from}-to-{}.surql",
        Timestamp::now().strftime("%Y%m%dT%H%M%S%.3fZ"),
        schema::latest().0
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
    Ok((export, first))
}

/// A completed pre-migration export, as its name tells it.
struct Kept {
    path: PathBuf,
    /// The schema version it was taken at and the one its run was to reach; `None` for a name
    /// without them, as `migrate` gave before it kept the first attempt's export.
    versions: Option<(u32, u32)>,
}

impl Kept {
    /// The export at `path`, if its name is one `migrate` gives a completed export.
    fn of(path: PathBuf) -> Option<Self> {
        let name = path
            .file_name()?
            .to_str()?
            .strip_prefix("pre-migrate-")?
            .strip_suffix(".surql")?;
        if name.is_empty() {
            return None;
        }
        let versions = name.split_once("Z-").and_then(|(_, versions)| {
            let (from, to) = versions.split_once("-to-")?;
            Some((from.parse().ok()?, to.parse().ok()?))
        });
        Some(Self { path, versions })
    }
}

/// The first attempt of the run that followed `earlier` (oldest first) at schema `from`: how
/// many of `earlier` came before it. A run finds the database short of the schema the run
/// before it was to reach only if that one didn't finish, so then it is a rerun of it.
fn first_attempt(earlier: &[Kept], mut from: u32) -> usize {
    let mut first = earlier.len();
    while let Some((before, to)) = first.checked_sub(1).and_then(|i| earlier[i].versions)
        && to > from
    {
        first -= 1;
        from = before;
    }
    first
}

/// Makes room for the export of a run at schema `from`: keeps the newest two completed
/// pre-migration exports, and, where one of them or the coming run is a rerun of a migration
/// that didn't finish, the export from before its first attempt, since a rerun's own export is
/// of what the failed attempts left. Returns that first export, if the coming run is a rerun.
///
/// The names' UTC timestamps sort chronologically; modification times can change when files are
/// copied or restored. Directories, symlinks, partial exports and every other name are left
/// alone.
fn prune_exports(directory: &Path, from: u32) -> Result<Option<PathBuf>, AdminError> {
    let at = |path: &Path| {
        let path = path.to_owned();
        move |source| AdminError::PruneExports { path, source }
    };
    let mut exports = Vec::new();
    for entry in fs::read_dir(directory).map_err(at(directory))? {
        let entry = entry.map_err(at(directory))?;
        let Some(export) = Kept::of(entry.path()) else {
            continue;
        };
        if entry.file_type().map_err(at(&export.path))?.is_file() {
            exports.push(export);
        }
    }
    exports.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let rerun_of = first_attempt(&exports, from);
    let newest = exports.len().saturating_sub(2);
    let mut keep = BTreeSet::from([rerun_of]);
    for (i, export) in exports.iter().enumerate().skip(newest) {
        keep.insert(i);
        if let Some((from, _)) = export.versions {
            keep.insert(first_attempt(&exports[..i], from));
        }
    }
    for (i, export) in exports.iter().enumerate().rev() {
        if !keep.contains(&i) {
            fs::remove_file(&export.path).map_err(at(&export.path))?;
        }
    }
    Ok(exports.into_iter().nth(rerun_of).map(|export| export.path))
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

        assert_eq!(prune_exports(dir.path(), 0).unwrap(), None);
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
            assert_eq!(prune_exports(dir.path(), 0).unwrap(), None);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), count);
        }
    }

    /// The exports there, by day, schema and target; the schema the run finds; the ones left;
    /// and the first attempt it reruns.
    type PruneCase = (
        &'static [&'static str],
        u32,
        &'static [&'static str],
        Option<&'static str>,
    );

    #[test]
    fn the_export_from_before_a_first_attempt_outlives_its_reruns() {
        let cases: [PruneCase; 9] = [
            // Every run finished: the newest two.
            (
                &["1Z-14-to-15", "2Z-15-to-16", "3Z-16-to-16"],
                16,
                &["2Z-15-to-16", "3Z-16-to-16"],
                None,
            ),
            // The fourth attempt, with the second's and third's exports as the newest two.
            (
                &["1Z-15-to-16", "2Z-16-to-17", "3Z-16-to-17", "4Z-16-to-17"],
                16,
                &["2Z-16-to-17", "3Z-16-to-17", "4Z-16-to-17"],
                Some("2Z-16-to-17"),
            ),
            // The fifth, once the second's was pruned.
            (
                &["2Z-16-to-17", "3Z-16-to-17", "4Z-16-to-17", "5Z-16-to-17"],
                16,
                &["2Z-16-to-17", "4Z-16-to-17", "5Z-16-to-17"],
                Some("2Z-16-to-17"),
            ),
            // An attempt that recorded some of its migrations, then one of a newer binary's.
            (
                &["1Z-10-to-16", "2Z-12-to-16", "3Z-12-to-17"],
                13,
                &["1Z-10-to-16", "2Z-12-to-16", "3Z-12-to-17"],
                Some("1Z-10-to-16"),
            ),
            // It went through at last: the reruns' first attempt stays while one of them does.
            (
                &["2Z-16-to-17", "4Z-16-to-17", "5Z-16-to-17"],
                17,
                &["2Z-16-to-17", "4Z-16-to-17", "5Z-16-to-17"],
                None,
            ),
            (
                &["2Z-16-to-17", "5Z-16-to-17", "6Z-17-to-17", "7Z-17-to-17"],
                17,
                &["6Z-17-to-17", "7Z-17-to-17"],
                None,
            ),
            // A migration after one that finished is no rerun of it.
            (
                &["1Z-15-to-16", "2Z-16-to-16", "3Z-16-to-16"],
                16,
                &["2Z-16-to-16", "3Z-16-to-16"],
                None,
            ),
            // The older names say no schema, so the first attempt is the first that does.
            (
                &["1Z", "2Z", "3Z-16-to-17"],
                16,
                &["2Z", "3Z-16-to-17"],
                Some("3Z-16-to-17"),
            ),
            (&["1Z", "2Z", "3Z"], 16, &["2Z", "3Z"], None),
        ];
        for (there, from, left, rerun_of) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = |name: &str| dir.path().join(format!("pre-migrate-{name}.surql"));
            for name in there {
                fs::write(path(name), "export").unwrap();
            }
            let first = prune_exports(dir.path(), from).unwrap();
            assert_eq!(first, rerun_of.map(path), "{there:?} at {from}");
            let mut found: Vec<PathBuf> = fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            found.sort();
            let left: Vec<PathBuf> = left.iter().map(|name| path(name)).collect();
            assert_eq!(found, left, "{there:?} at {from}");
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
