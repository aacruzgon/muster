//! `verify`: what a restored database must satisfy (docs/backup-and-recovery.md, "Restore",
//! step 6). An import runs under `OPTION IMPORT`, which skips field processing, so a damaged
//! export can store values of the wrong type, miss required fields and leave edges pointing
//! nowhere. `verify` checks what the schema would have:
//!
//! - the database records the schema version the manifest names;
//! - the task and event counts match the manifest;
//! - every field the schema defines fits its type and its `ASSERT`, and is present when it
//!   is required or has a `DEFAULT` or `VALUE`;
//! - every edge points from a task to a task, both of which exist;
//! - no archive marker records are committed;
//! - no task is `in_progress` without a claim;
//! - every task's `rev`, `status`, `claim_epoch`, parent and rank agree with its events', which a
//!   torn export's may not ([`history`]);
//! - every task's run is one the store can read, of a definition that exists ([`runs`]);
//! - every definition reads as one, every task a run spawned or awaits is there, and every run
//!   and every decision stands where its task's events say ([`standing`]);
//! - every roadmap's root is one of its project's epics, under nothing, and every task with a
//!   rank is under another ([`roadmap`]).
//!
//! The field checks are written from the definitions this binary's schema version expects
//! ([`muster_store::schema::EXPECTED`]), not from the database's own, which a damaged export
//! may have lost. So a new migration is checked without new code here, and a test fails if
//! it brings a definition `verify` can't express. A database at another schema version than
//! the binary's can't be checked. Older manifests return a distinct "not verified" skip
//! (exit 7); newer ones are bad input (exit 1).
//!
//! No check holds a table: SurrealDB counts and names what breaks a condition, and what is read
//! here is read a page at a time ([`pages`], which also says why that needs no snapshot).

mod checks;
mod history;
mod pages;
mod roadmap;
mod runs;
mod standing;

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use muster_core::ExitCode;
use muster_store::{SchemaVersion, schema};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::admin::define_users::MUSTER_ADMIN;
use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::socket;
use crate::admin::sql::{Sql, SqlError};
use crate::admin::{DATABASE, NAMESPACE, Setup, write_line};

pub(crate) use checks::{TableChecks, UnsupportedDefinition, table_checks};
pub(crate) use history::HistoryGap;
#[cfg(test)]
pub(crate) use history::{check as check_history, sought, status_verbs};
pub(crate) use roadmap::RoadmapGap;
#[cfg(test)]
pub(crate) use runs::{LARGEST_RUN, PAGE as RUN_PAGE};
pub(crate) use standing::ProcedureGap;

/// How many records that fail a check are named.
const SAMPLE: usize = 5;

/// What the manifest beside an export says that `verify` checks (docs/backup-and-recovery.md,
/// "How an export is made", step 4). It is a JSON object; its other keys, such as the time,
/// the SurrealDB version, the restore test's result and the SHA-256, are for others to read
/// and are ignored here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// The schema version of the exported database.
    pub schema_version: SchemaVersion,
    /// How many tasks it held.
    pub tasks: u64,
    /// How many events it held.
    pub events: u64,
}

/// Why a manifest can't be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum ManifestError {
    /// The file couldn't be read.
    #[error("can't read the manifest {}", .path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// The file isn't a manifest.
    #[error("{} isn't an export's manifest", .path.display())]
    Parse {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        #[source]
        source: serde_json::Error,
    },
}

impl Manifest {
    /// Refuses schema versions this binary can't verify before any database is contacted
    /// or a throwaway server started. An older export is a distinct skipped outcome.
    pub(crate) fn check_schema(&self) -> Result<(), VerifyError> {
        let binary = schema::latest();
        if self.schema_version < binary {
            return Err(VerifyError::OlderSchema {
                manifest: self.schema_version,
                binary,
            });
        }
        if self.schema_version != binary {
            return Err(VerifyError::OtherSchema {
                manifest: self.schema_version,
                binary,
            });
        }
        Ok(())
    }

    /// Reads the manifest at `path`.
    pub(crate) fn load(path: &Path) -> Result<Self, ManifestError> {
        let text = std::fs::read(path).map_err(|source| ManifestError::Read {
            path: path.to_owned(),
            source,
        })?;
        serde_json::from_slice(&text).map_err(|source| ManifestError::Parse {
            path: path.to_owned(),
            source,
        })
    }
}

/// Why `verify` couldn't check a database. A database that fails a check is a
/// [`Report`] with findings, not an error.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum VerifyError {
    /// The manifest can't be used.
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    /// An older export is skipped because this binary only has its own schema's checks.
    #[error(
        "not verified: skipped older schema {}; this binary checks schema {}",
        .manifest.0,
        .binary.0
    )]
    OlderSchema {
        /// The manifest's.
        manifest: SchemaVersion,
        /// This binary's.
        binary: SchemaVersion,
    },
    /// The export is of another schema version than this binary's definitions.
    #[error(
        "the manifest is of schema {}, and this binary checks schema {}",
        .manifest.0,
        .binary.0
    )]
    OtherSchema {
        /// The manifest's.
        manifest: SchemaVersion,
        /// This binary's.
        binary: SchemaVersion,
    },
    /// A definition of the binary's schema has a form `verify` can't check: a bug.
    #[error(transparent)]
    Definition(#[from] UnsupportedDefinition),
    /// A query failed.
    #[error(transparent)]
    Sql(#[from] SqlError),
    /// One record alone is longer than the longest answer read.
    #[error("{record} is too long to check")]
    TooLong {
        /// Its id, which names its table.
        record: String,
        /// The limit it passed.
        #[source]
        source: SqlError,
    },
    /// Reading every task a page at a time gave another number of them than counting did.
    #[error(
        "read {read} tasks where the database counts {counted}: verify needs a database that \
         nothing writes to"
    )]
    Changed {
        /// How many tasks `count()` gave.
        counted: u64,
        /// How many the pages held.
        read: u64,
    },
    /// A query answered in a shape it never should.
    #[error("unexpected answer to a verify query")]
    Answer,
}

impl VerifyError {
    /// The exit code an admin command ends in.
    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::Manifest(_) | Self::OtherSchema { .. } => ExitCode::BadInput,
            Self::OlderSchema { .. } => ExitCode::VersionMismatch,
            Self::Sql(error) | Self::TooLong { source: error, .. } => error.exit_code(),
            Self::Definition(_) | Self::Changed { .. } | Self::Answer => ExitCode::Internal,
        }
    }
}

/// The records that failed a check: how many, and the first few by id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failing {
    /// How many.
    pub(crate) count: u64,
    /// Up to five of their ids, in id order.
    pub(crate) sample: Vec<String>,
}

impl Failing {
    const fn none() -> Self {
        Self {
            count: 0,
            sample: Vec::new(),
        }
    }

    /// Counts one more, named by `sample` while there is room for it.
    fn add(&mut self, sample: impl FnOnce() -> String) {
        self.count += 1;
        if self.sample.len() < SAMPLE {
            self.sample.push(sample());
        }
    }
}

impl fmt::Display for Failing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} record(s): {}", self.count, self.sample.join(", "))?;
        if u64::try_from(self.sample.len()).is_ok_and(|shown| shown < self.count) {
            f.write_str(", ...")?;
        }
        Ok(())
    }
}

/// One thing wrong with a database.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Finding {
    /// A table the schema defines isn't there.
    MissingTable {
        /// The table.
        table: String,
    },
    /// The database records another schema version than the manifest's, or none.
    SchemaVersion {
        /// The newest migration the database records.
        recorded: Option<u64>,
        /// The manifest's.
        manifest: SchemaVersion,
    },
    /// A table holds another number of records than the manifest says.
    Count {
        /// The table.
        table: &'static str,
        /// The manifest's number.
        manifest: u64,
        /// The database's.
        found: u64,
    },
    /// Records whose field doesn't fit its definition, or lacks it.
    Field {
        /// The table.
        table: String,
        /// The field, such as `claim.token`.
        field: String,
        /// Its type, and its `ASSERT` if it has one.
        definition: String,
        /// The records.
        failing: Failing,
    },
    /// Edges that don't point from an existing task to an existing task.
    Edge {
        /// The edge's table.
        table: String,
        /// The edges.
        failing: Failing,
    },
    /// Archive marker records that were left committed.
    ArchiveMarker {
        /// The records.
        failing: Failing,
    },
    /// Tasks `in_progress` with no claim.
    Unclaimed {
        /// The tasks.
        failing: Failing,
    },
    /// Tasks whose run the store can't read: `ready` and a claim pass over them, so nothing
    /// else says so but the log.
    Run {
        /// The tasks.
        failing: Failing,
    },
    /// A definition, a run or a task's decisions that disagree with the rest.
    Procedure {
        /// How they disagree.
        gap: ProcedureGap,
        /// The definitions, or the tasks.
        failing: Failing,
    },
    /// A root or a rank that breaks a rule of the roadmap.
    Roadmap {
        /// Which.
        gap: RoadmapGap,
        /// The projects, or the tasks.
        failing: Failing,
    },
    /// Tasks whose `rev`, `status` or `claim_epoch` doesn't agree with their events'.
    History {
        /// How they disagree.
        gap: HistoryGap,
        /// The tasks, each with its `rev` and its newest event's where it has both.
        failing: Failing,
    },
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTable { table } => write!(f, "table {table} is missing"),
            Self::SchemaVersion {
                recorded: Some(recorded),
                manifest,
            } => write!(
                f,
                "the database records schema {recorded}, the manifest {}",
                manifest.0
            ),
            Self::SchemaVersion {
                recorded: None,
                manifest,
            } => write!(
                f,
                "the database records no schema migration, the manifest {}",
                manifest.0
            ),
            Self::Count {
                table,
                manifest,
                found,
            } => write!(
                f,
                "{table}: the manifest counts {manifest}, the database holds {found}"
            ),
            Self::Field {
                table,
                field,
                definition,
                failing,
            } => write!(f, "{table}.{field} doesn't fit `{definition}` in {failing}"),
            Self::Edge { table, failing } => write!(
                f,
                "{table}: edges that don't join two existing tasks, {failing}"
            ),
            Self::ArchiveMarker { failing } => write!(
                f,
                "event_archive: committed archive records may have left the append-only guard open, \
                 {failing} (see docs/backup-and-recovery.md, \"Event retention\")"
            ),
            Self::Unclaimed { failing } => {
                write!(f, "task: in_progress with no claim, {failing}")
            }
            Self::Run { failing } => write!(
                f,
                "task: a procedure run that doesn't read as one or whose definition is \
                 missing, or a live one whose definition doesn't read or lacks its step, {failing}"
            ),
            Self::Procedure { gap, failing } => write!(f, "{}, {failing}", gap.describe()),
            Self::Roadmap { gap, failing } => write!(f, "{}, {failing}", gap.describe()),
            Self::History { gap, failing } => write!(f, "task: {}, {failing}", gap.describe()),
        }
    }
}

/// What `verify` found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub(crate) struct Report {
    /// How many tasks the database holds.
    pub(crate) tasks: u64,
    /// How many events.
    pub(crate) events: u64,
    /// Everything wrong with it; empty when it passes.
    pub(crate) findings: Vec<Finding>,
}

impl Report {
    /// Prints the findings, or that there are none, and fails if there are any.
    pub(crate) fn conclude(&self, out: &mut impl Write) -> Result<(), AdminError> {
        for finding in &self.findings {
            write_line(out, format_args!("verify: {finding}"))?;
        }
        if self.findings.is_empty() {
            return write_line(
                out,
                format_args!(
                    "verify passed: {} tasks, {} events",
                    self.tasks, self.events
                ),
            );
        }
        Err(AdminError::ChecksFailed {
            findings: self.findings.len(),
        })
    }
}

/// `musterd admin verify`, as `muster_admin`. It holds the admin lock, so it refuses while
/// `musterd` runs, and a `musterd` started meanwhile in the same runtime directory waits: a write
/// between two pages could make a sound task look damaged ([`pages`]). `restore-test` calls
/// [`verify`] and takes no lock, since its server is its own.
pub(crate) async fn command(
    setup: &Setup,
    env: &Env,
    manifest: &Path,
    out: &mut impl Write,
) -> Result<(), AdminError> {
    let manifest = Manifest::load(manifest).map_err(VerifyError::from)?;
    manifest.check_schema()?;
    let _lock = socket::lock_for_admin(env).await?;
    let password = setup.password(MUSTER_ADMIN)?;
    let sql = Sql::database(
        &setup.endpoint()?,
        NAMESPACE,
        DATABASE,
        MUSTER_ADMIN.name,
        password.expose(),
    )
    .await?;
    verify(&sql, &manifest).await?.conclude(out)
}

/// Checks the database `sql` is on against `manifest` and the schema.
pub(crate) async fn verify(sql: &Sql, manifest: &Manifest) -> Result<Report, VerifyError> {
    manifest.check_schema()?;
    let checks = table_checks(schema::EXPECTED)?;
    let info = first(sql, "INFO FOR DB").await?;
    let present = info
        .get("tables")
        .and_then(Value::as_object)
        .ok_or(VerifyError::Answer)?;
    let (present, missing): (Vec<&TableChecks>, Vec<&TableChecks>) = checks
        .iter()
        .partition(|table| present.contains_key(&table.name));
    let mut findings: Vec<Finding> = missing
        .into_iter()
        .map(|table| Finding::MissingTable {
            table: table.name.clone(),
        })
        .collect();
    let has = |name: &str| present.iter().any(|table| table.name == name);

    if has("schema_migration") {
        let versions = first(sql, "SELECT VALUE record::id(id) FROM schema_migration").await?;
        let recorded = versions
            .as_array()
            .ok_or(VerifyError::Answer)?
            .iter()
            .filter_map(Value::as_u64)
            .max();
        if recorded != Some(u64::from(manifest.schema_version.0)) {
            findings.push(Finding::SchemaVersion {
                recorded,
                manifest: manifest.schema_version,
            });
        }
    }

    let mut counts = [0; 2];
    for (slot, (table, expected)) in counts
        .iter_mut()
        .zip([("task", manifest.tasks), ("event", manifest.events)])
    {
        if has(table) {
            *slot =
                count(&first(sql, &format!("SELECT count() AS n FROM {table} GROUP ALL")).await?)?;
        }
        if *slot != expected {
            findings.push(Finding::Count {
                table,
                manifest: expected,
                found: *slot,
            });
        }
    }

    for table in &present {
        for field in &table.fields {
            if let Some(failing) = failing(sql, &table.name, &field.fails).await? {
                findings.push(Finding::Field {
                    table: table.name.clone(),
                    field: field.name.clone(),
                    definition: field.definition.clone(),
                    failing,
                });
            }
        }
        if let Some(dangles) = &table.dangles
            && let Some(failing) = failing(sql, &table.name, dangles).await?
        {
            findings.push(Finding::Edge {
                table: table.name.clone(),
                failing,
            });
        }
    }

    if has("event_archive")
        && let Some(failing) = failing(sql, "event_archive", "true").await?
    {
        findings.push(Finding::ArchiveMarker { failing });
    }

    if has("task") {
        let unclaimed = "status = 'in_progress' AND !type::is_object(claim)";
        if let Some(failing) = failing(sql, "task", unclaimed).await? {
            findings.push(Finding::Unclaimed { failing });
        }
    }

    if runs::TABLES.into_iter().all(has) {
        findings.extend(runs::check(sql).await?);
    }

    if history::TABLES.into_iter().all(has) {
        findings.extend(history::check(sql, counts[0]).await?);
    }

    if standing::TABLES.into_iter().all(has) {
        findings.extend(standing::check(sql).await?);
    }

    if roadmap::TABLES.into_iter().all(has) {
        findings.extend(roadmap::check(sql).await?);
    }

    let [tasks, events] = counts;
    Ok(Report {
        tasks,
        events,
        findings,
    })
}

/// The first statement's result.
async fn first(sql: &Sql, query: &str) -> Result<Value, VerifyError> {
    sql.query(query)
        .await?
        .into_iter()
        .next()
        .ok_or(VerifyError::Answer)
}

/// The number in a `SELECT count() AS n ... GROUP ALL` answer, which has no row when it
/// counts nothing.
fn count(answer: &Value) -> Result<u64, VerifyError> {
    match answer.as_array().map(Vec::as_slice) {
        Some([]) => Ok(0),
        Some([row]) => row
            .get("n")
            .and_then(Value::as_u64)
            .ok_or(VerifyError::Answer),
        _ => Err(VerifyError::Answer),
    }
}

/// The records of `table` that meet `condition`, if any. They are named by a second query, only
/// when there are some: each reads the whole table.
async fn failing(sql: &Sql, table: &str, condition: &str) -> Result<Option<Failing>, VerifyError> {
    let query = format!("SELECT count() AS n FROM `{table}` WHERE {condition} GROUP ALL");
    let count = count(&first(sql, &query).await?)?;
    if count == 0 {
        return Ok(None);
    }
    let query =
        format!("SELECT VALUE id FROM `{table}` WHERE {condition} ORDER BY id LIMIT {SAMPLE}");
    let ids = first(sql, &query).await?;
    let sample = ids
        .as_array()
        .ok_or(VerifyError::Answer)?
        .iter()
        .map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_owned))
        .collect();
    Ok(Some(Failing { count, sample }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: &str) -> Result<Manifest, ManifestError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.json");
        std::fs::write(&path, text).unwrap();
        Manifest::load(&path)
    }

    #[test]
    fn a_manifest_gives_its_schema_and_counts_and_may_say_more() {
        let manifest = load(
            r#"{"time":"2026-11-25T10:00:00Z","surrealdb_version":"4.0.1",
                "schema_version":1,"tasks":40,"events":120,
                "restore_test":"passed","sha256":"abc"}"#,
        )
        .unwrap();
        assert_eq!(
            manifest,
            Manifest {
                schema_version: SchemaVersion(1),
                tasks: 40,
                events: 120,
            }
        );
    }

    #[test]
    fn a_manifest_without_a_count_or_not_json_is_refused() {
        for text in [
            r#"{"schema_version":1,"tasks":40}"#,
            r#"{"tasks":40,"events":1}"#,
            r#"{"schema_version":1,"tasks":-1,"events":1}"#,
            "tasks = 1",
            "",
        ] {
            let err = load(text).unwrap_err();
            assert!(matches!(err, ManifestError::Parse { .. }), "{text}: {err}");
        }
        let err = Manifest::load(Path::new("/nonexistent/m.json")).unwrap_err();
        assert!(matches!(err, ManifestError::Read { .. }), "{err}");
    }

    #[test]
    fn a_count_with_no_rows_is_zero_and_another_shape_is_refused() {
        assert_eq!(count(&serde_json::json!([])).unwrap(), 0);
        assert_eq!(count(&serde_json::json!([{"n": 7}])).unwrap(), 7);
        for answer in [serde_json::json!(7), serde_json::json!([{"m": 1}])] {
            assert!(matches!(count(&answer), Err(VerifyError::Answer)));
        }
    }

    #[test]
    fn a_report_prints_each_finding_and_fails_only_when_there_is_one() {
        let mut report = Report {
            tasks: 2,
            events: 3,
            findings: Vec::new(),
        };
        let mut out = Vec::new();
        report.conclude(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "verify passed: 2 tasks, 3 events\n"
        );
        report.findings.push(Finding::Unclaimed {
            failing: Failing {
                count: 7,
                sample: vec!["task:['uwb', 1]".to_owned()],
            },
        });
        let mut out = Vec::new();
        let err = report.conclude(&mut out).unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::Internal);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "verify: task: in_progress with no claim, 7 record(s): task:['uwb', 1], ...\n"
        );
    }
}
