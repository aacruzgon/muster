//! `musterd admin migrate`: `musterd`'s side of the migration runner
//! (`muster_store::migrate`; docs/versioning.md, "Schema migrations"). It takes the
//! exclusive admin lock, connects as `muster_admin`, takes an export and applies the
//! missing migrations before releasing the lock. A migration only goes forward, so the
//! export, taken just before, is what undoes one.
//!
//! The export is plaintext, mode 600, in `~/.local/share/muster/exports/`
//! (docs/operations.md), as `pre-migrate-<time>-<from>-to-<to>-db-<first defined>.surql`, with
//! the schema version it was taken at, the one the run is to reach and when the database's users
//! were first defined ([`Run`]). It is taken even when nothing is missing, so every run leaves
//! one. Before it is written, only the newest two existing `pre-migrate-*.surql` files are kept,
//! leaving three after a successful export, and with them the ones from before the first
//! attempt of a migration that was run again ([`prune_exports`]).

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use muster_store::migrate::{self, MigrationReport};
use muster_store::{Connection, schema};

use crate::Secret;
use crate::admin::define_users::{MUSTER_ADMIN, READ_USERS, first_defined};
use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::socket::lock_for_admin;
use crate::admin::sql::{Sql, SqlError};
use crate::admin::surreal_cli::{self, Login};
use crate::admin::{DATABASE, NAMESPACE, Setup, write_line};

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
    let from = migrate::applied(&connection)
        .await
        .map_err(AdminError::SchemaVersion)?
        .last()
        .map_or(0, |m| m.version.0);
    let run = Run {
        from,
        to: schema::latest().0,
        database: database(setup, &password).await?,
    };
    let (export, earlier) = take_export(setup, env, &password, &run).await?;
    write_line(
        out,
        format_args!("exported the database to {}", export.display()),
    )?;
    if let Some(first) = &earlier.first {
        write_line(
            out,
            format_args!(
                "an earlier run didn't finish; the export from before it is {}",
                first.display()
            ),
        )?;
    }
    if let Some(before) = &earlier.before_restore {
        write_line(
            out,
            format_args!(
                "a run before the database was restored didn't finish; the export from before it is {}",
                before.display()
            ),
        )?;
    }
    let report = migrate::migrate(&connection)
        .await
        .map_err(|source| AdminError::Migrate {
            export,
            earlier: Box::new(earlier),
            source,
        })?;
    write_line(out, format_args!("{}", describe(&report)))
}

/// When the users of the database were first defined, which a restore changes
/// ([`first_defined`]).
async fn database(setup: &Setup, password: &Secret) -> Result<Option<String>, AdminError> {
    let sql = Sql::database(
        &setup.endpoint()?,
        NAMESPACE,
        DATABASE,
        MUSTER_ADMIN.name,
        password.expose(),
    )
    .await?;
    let users = sql.query(READ_USERS).await?;
    let users = users.last().ok_or(SqlError::Unexpected)?;
    Ok(first_defined(users).map(str::to_owned))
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
/// appears under its name only when the export succeeded. Returns it, and the earlier ones to go
/// back to if `run` is a rerun ([`prune_exports`]).
async fn take_export(
    setup: &Setup,
    env: &Env,
    password: &Secret,
    run: &Run,
) -> Result<(PathBuf, Earlier), AdminError> {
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
    let earlier = prune_exports(&directory, run)?;
    let name = run.export_name(Timestamp::now());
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
    Ok((export, earlier))
}

/// What an export's name says of the run that took it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Run {
    /// The schema version the run found.
    from: u32,
    /// The one it was to reach.
    to: u32,
    /// When the database's users were first defined ([`first_defined`]): a database restored
    /// from an export has another time. `None` if a `musterd` from before that defined them.
    database: Option<String>,
}

impl Run {
    /// The name of its export, taken at `at`.
    fn export_name(&self, at: Timestamp) -> String {
        let at = at.strftime("%Y%m%dT%H%M%S%.3fZ");
        let Self { from, to, database } = self;
        match database {
            Some(database) => format!("pre-migrate-{at}-{from}-to-{to}-db-{database}.surql"),
            None => format!("pre-migrate-{at}-{from}-to-{to}.surql"),
        }
    }
}

/// A completed pre-migration export.
struct Kept {
    path: PathBuf,
    /// Its run; `None` for a name that doesn't say, as `migrate` gave before it kept the first
    /// attempt's export.
    run: Option<Run>,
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
        let run = name.split_once("Z-").and_then(|(_, run)| {
            let (versions, database) = match run.split_once("-db-") {
                Some((versions, database)) => (versions, Some(database.to_owned())),
                None => (run, None),
            };
            let (from, to) = versions.split_once("-to-")?;
            Some(Run {
                from: from.parse().ok()?,
                to: to.parse().ok()?,
                database,
            })
        });
        Some(Self { path, run })
    }
}

/// The first attempt of the run that found the schema at `from`, among the `earlier` exports
/// (oldest first) whose run is one of `these`. A database short of the schema an earlier run
/// was to reach means that one didn't finish, whatever ran in between: a binary of an older
/// schema finds nothing to do and exports the same part-migrated database.
fn first_attempt(earlier: &[Kept], mut from: u32, these: impl Fn(&Run) -> bool) -> Option<usize> {
    let mut first = None;
    while let Some((i, run)) = earlier[..first.unwrap_or(earlier.len())]
        .iter()
        .enumerate()
        .find_map(|(i, kept)| {
            let run = kept.run.as_ref()?;
            (run.to > from && these(run)).then_some((i, run))
        })
    {
        first = Some(i);
        from = run.from;
    }
    first
}

/// The exports to go back to if a run fails, besides its own.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Earlier {
    /// If the run is a rerun, the export from before its first attempt on this database.
    pub(crate) first: Option<PathBuf>,
    /// The export from before the first attempt on the database a restore has replaced since.
    pub(crate) before_restore: Option<PathBuf>,
}

/// Makes room for the export of `run`: keeps the newest two completed pre-migration exports,
/// and, where one of them or `run` is a rerun of a migration that didn't finish, the export
/// from before its first attempt, since a rerun's own is of what the failed attempts left. If
/// the database was restored between the attempts, that is two exports: the first ever, and the
/// first since the restore, which alone holds what was written since. Returns those of `run`.
///
/// The names' UTC timestamps sort chronologically; modification times can change when files are
/// copied or restored. Directories, symlinks, partial exports and every other name are left
/// alone.
fn prune_exports(directory: &Path, run: &Run) -> Result<Earlier, AdminError> {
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
    // The first attempt of `run` on its own database, and on any.
    let firsts = |earlier: &[Kept], run: &Run| {
        [
            first_attempt(earlier, run.from, |r| r.database == run.database),
            first_attempt(earlier, run.from, |_| true),
        ]
    };
    let [first, first_ever] = firsts(&exports, run);
    let mut keep: BTreeSet<usize> = [first, first_ever].into_iter().flatten().collect();
    for i in exports.len().saturating_sub(2)..exports.len() {
        keep.insert(i);
        if let Some(run) = &exports[i].run {
            keep.extend(firsts(&exports[..i], run).into_iter().flatten());
        }
    }
    for (i, export) in exports.iter().enumerate().rev() {
        if !keep.contains(&i) {
            fs::remove_file(&export.path).map_err(at(&export.path))?;
        }
    }
    let path = |i: usize| exports[i].path.clone();
    let replaced = |i: &usize| {
        exports[*i]
            .run
            .as_ref()
            .is_some_and(|earlier| earlier.database != run.database)
    };
    Ok(Earlier {
        first: first.map(path),
        before_restore: first_ever.filter(replaced).map(path),
    })
}

#[cfg(test)]
mod tests {
    use muster_store::SchemaVersion;

    use super::*;

    /// A run at schema `from`, of a database whose users say nothing.
    fn run_at(from: u32) -> Run {
        Run {
            from,
            to: 17,
            database: None,
        }
    }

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

        assert_eq!(
            prune_exports(dir.path(), &run_at(0)).unwrap(),
            Earlier::default()
        );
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
            assert_eq!(
                prune_exports(dir.path(), &run_at(0)).unwrap(),
                Earlier::default()
            );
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
        let cases: [PruneCase; 11] = [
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
            // An older binary's run in between found nothing to do, and hides no attempt.
            (
                &["2Z-16-to-17", "3Z-16-to-16"],
                16,
                &["2Z-16-to-17", "3Z-16-to-16"],
                Some("2Z-16-to-17"),
            ),
            (
                &["2Z-16-to-17", "3Z-16-to-16", "4Z-16-to-17", "5Z-16-to-17"],
                16,
                &["2Z-16-to-17", "4Z-16-to-17", "5Z-16-to-17"],
                Some("2Z-16-to-17"),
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
            let earlier = prune_exports(dir.path(), &run_at(from)).unwrap();
            assert_eq!(earlier.first, rerun_of.map(path), "{there:?} at {from}");
            assert_eq!(earlier.before_restore, None, "{there:?} at {from}");
            let mut found: Vec<PathBuf> = fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            found.sort();
            let left: Vec<PathBuf> = left.iter().map(|name| path(name)).collect();
            assert_eq!(found, left, "{there:?} at {from}");
        }
    }

    /// Two attempts, a restore, and reruns on the restored database, whose first export alone
    /// holds what was written since the restore: it stays, and so does the one from before.
    #[test]
    fn the_first_export_since_a_restore_outlives_its_reruns_too() {
        let dir = tempfile::tempdir().unwrap();
        let of = |database: &str| Run {
            database: Some(database.to_owned()),
            ..run_at(16)
        };
        let (old, restored) = (of("20261201T000000.000Z"), of("20261210T000000.000Z"));
        let mut paths = Vec::new();
        for (day, run) in [&old, &old, &restored, &restored, &restored, &restored]
            .into_iter()
            .enumerate()
        {
            let earlier = prune_exports(dir.path(), run).unwrap();
            let expected = match day {
                0 => Earlier::default(),
                1 => Earlier {
                    first: Some(PathBuf::clone(&paths[0])),
                    before_restore: None,
                },
                _ => Earlier {
                    first: paths.get(2).cloned(),
                    before_restore: Some(paths[0].clone()),
                },
            };
            assert_eq!(earlier, expected, "run {day}");
            let at = Timestamp::from_second(1_800_000_000 + i64::try_from(day).unwrap()).unwrap();
            let path = dir.path().join(run.export_name(at));
            fs::write(&path, "export").unwrap();
            assert_eq!(Kept::of(path.clone()).unwrap().run.as_ref(), Some(run));
            paths.push(path);
        }
        let left: Vec<bool> = paths.iter().map(|path| path.exists()).collect();
        assert_eq!(left, [true, false, true, true, true, true]);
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
