//! The migration runner, store side (docs/versioning.md, "Schema migrations"). `musterd admin
//! migrate` (roadmap D5) connects as `muster_admin`, takes its export, and calls [`migrate`].
//!
//! - It applies the migrations the database lacks, in order, and records each in
//!   `schema_migration` (`schema_migration:<n>`, with its name and when it was applied).
//! - It refuses a database newer than the binary: one that records a migration this binary
//!   doesn't carry. It refuses a record that names a migration differently from the binary,
//!   and a record set with a gap, since either means the database and the binary disagree on
//!   what the schema is.
//! - Every statement is checked, and the first error stops the run before that migration is
//!   recorded. Every migration is safe to run twice, so running `migrate` again after the
//!   cause is fixed resumes it.
//! - Each request of a file goes alone, outside any client-side transaction: 4.0.1 refuses a
//!   `DEFINE INDEX` in the transaction that runs a named `ALTER FIELD ... MIGRATE`.
//! - After each request of a migration it waits until the database has finished it: until no
//!   table lists an unfinished `verification` (a named `ALTER FIELD ... MIGRATE` still
//!   rewriting rows, which reads can't show) and every index is `ready`. So the next request
//!   starts on finished rows, and the migration is recorded only once its last one is done.

use core::time::Duration;
use std::collections::BTreeSet;

use jiff::Timestamp;
use surrealdb::types::{RecordId, SurrealValue, Value};

use crate::SchemaVersion;
use crate::schema::{self, Migration};
use crate::surreal::{Connection, Param, Stmt, from_datetime, to_datetime};

const ID: Param = Param::new("id");
const NAME: Param = Param::new("name");
const APPLIED_AT: Param = Param::new("applied_at");

/// Why a migration run stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MigrateError {
    /// The database records a migration newer than any this binary carries: a newer
    /// `musterd` migrated it.
    #[error("the database is at schema {database:?}, newer than this binary's {binary:?}")]
    DatabaseNewer {
        /// The newest migration the database records.
        database: SchemaVersion,
        /// The newest this binary carries.
        binary: SchemaVersion,
    },
    /// The database records migrations with a gap: this one is missing below a newer one.
    #[error("the database records later migrations but not {missing:?}")]
    Gap {
        /// The first number missing.
        missing: SchemaVersion,
    },
    /// A recorded migration's name isn't the one this binary carries under that number.
    #[error("migration {version:?} is recorded as {recorded:?}, not {expected:?}")]
    NameMismatch {
        /// The migration's number.
        version: SchemaVersion,
        /// The name the database records.
        recorded: String,
        /// The name this binary carries.
        expected: &'static str,
    },
    /// A `schema_migration` record whose id isn't a number from 1 to `u32::MAX`.
    #[error("a schema_migration record has an id that isn't a migration number")]
    BadRecord,
    /// The migrations given aren't numbered 1, 2, 3, … in order with distinct names.
    #[error("migration list entry {index} is out of order or repeats a name")]
    BadList {
        /// The first entry, from 0, that breaks the order.
        index: usize,
    },
    /// A statement of a migration failed; the migration isn't recorded.
    #[error("migration {version:?}, request {request}, failed")]
    Statement {
        /// The migration.
        version: SchemaVersion,
        /// Which of its requests, from 0 ([`Migration::requests`]).
        request: usize,
        /// What the database said.
        #[source]
        source: Box<dyn core::error::Error + Send + Sync>,
    },
    /// The database was still finishing a migration when the wait ran out; it isn't recorded,
    /// and running `migrate` again waits again.
    #[error("migration {version:?} was still running on table {table} after the wait")]
    Unfinished {
        /// The migration.
        version: SchemaVersion,
        /// A table still rewriting rows or building an index.
        table: String,
    },
    /// `INFO FOR DB` or `INFO FOR TABLE` named a table or index that isn't a plain
    /// identifier, which no migration of Muster's defines.
    #[error("the database has a table or index named {name:?}")]
    UnexpectedName {
        /// The name.
        name: String,
    },
    /// The database couldn't be reached or failed outside a migration's statements.
    #[error("database unavailable")]
    Unavailable(#[source] Box<dyn core::error::Error + Send + Sync>),
}

impl From<surrealdb::Error> for MigrateError {
    fn from(e: surrealdb::Error) -> Self {
        Self::Unavailable(Box::new(e))
    }
}

/// How long the runner waits for the database to finish a migration in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrateOptions {
    /// The longest wait after one migration.
    pub settle_timeout: Duration,
    /// How often it looks.
    pub poll_every: Duration,
}

impl Default for MigrateOptions {
    fn default() -> Self {
        Self {
            settle_timeout: Duration::from_mins(15),
            poll_every: Duration::from_millis(250),
        }
    }
}

/// A migration the database records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedMigration {
    /// Its number.
    pub version: SchemaVersion,
    /// Its name.
    pub name: String,
    /// When it was applied, by the clock of the `musterd` that applied it.
    pub applied_at: Timestamp,
}

/// What a run did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct MigrationReport {
    /// The schema version before the run: `None` for a database with no migration.
    pub before: Option<SchemaVersion>,
    /// The migrations applied now, in order; empty when the database was up to date.
    pub applied: Vec<SchemaVersion>,
    /// The schema version after the run.
    pub after: SchemaVersion,
}

/// Applies every migration this binary carries ([`schema::MIGRATIONS`]) that the database
/// lacks, with the default waits. The connection has the namespace and database selected
/// and signs in as a user that may define tables (`muster_admin`, owner).
///
/// # Errors
///
/// See [`MigrateError`]; a run that fails leaves every migration before the failing one
/// applied and recorded.
pub async fn migrate(conn: &Connection) -> Result<MigrationReport, MigrateError> {
    migrate_with(conn, schema::MIGRATIONS, MigrateOptions::default()).await
}

/// [`migrate`] with a given list of migrations, numbered from 1 with no gap, and given
/// waits.
///
/// # Errors
///
/// See [`MigrateError`].
pub async fn migrate_with(
    conn: &Connection,
    migrations: &[Migration],
    options: MigrateOptions,
) -> Result<MigrationReport, MigrateError> {
    check_list(migrations)?;
    let binary = migrations.last().map(Migration::version);
    let recorded = applied(conn).await?;
    let before = recorded.last().map(|m| m.version);
    for (i, m) in recorded.iter().enumerate() {
        let want = version_at(i)?;
        if m.version != want {
            return Err(MigrateError::Gap { missing: want });
        }
        let Some(ours) = migrations.get(i) else {
            return Err(MigrateError::DatabaseNewer {
                database: before.unwrap_or(m.version),
                binary: binary.unwrap_or(SchemaVersion(0)),
            });
        };
        if m.name != ours.name() {
            return Err(MigrateError::NameMismatch {
                version: m.version,
                recorded: m.name.clone(),
                expected: ours.name(),
            });
        }
    }
    let mut report = MigrationReport {
        before,
        applied: Vec::new(),
        after: before.unwrap_or(SchemaVersion(0)),
    };
    for m in &migrations[recorded.len()..] {
        apply(conn, m, options).await?;
        report.applied.push(m.version());
        report.after = m.version();
    }
    Ok(report)
}

/// The migrations the database records, in order. Empty for a database with no
/// `schema_migration` table yet.
///
/// # Errors
///
/// [`MigrateError::BadRecord`] for a record whose id isn't a migration number;
/// [`MigrateError::Unavailable`] when the read fails.
pub async fn applied(conn: &Connection) -> Result<Vec<AppliedMigration>, MigrateError> {
    #[derive(Debug, SurrealValue)]
    struct Row {
        version: Value,
        name: String,
        applied_at: surrealdb::types::Datetime,
    }
    // A read of a table that was never defined is an error, not an empty answer (P0.5, SDK
    // 3), and on a fresh database `schema_migration` doesn't exist yet.
    if !tables(conn).await?.contains("schema_migration") {
        return Ok(Vec::new());
    }
    let mut res = conn
        .run(Stmt::new(
            "SELECT record::id(id) AS version, name, applied_at FROM schema_migration \
             ORDER BY id",
        ))
        .await?;
    let rows: Vec<Row> = res.take(0)?;
    rows.into_iter()
        .map(|r| {
            let Value::Number(n) = r.version else {
                return Err(MigrateError::BadRecord);
            };
            let n = n.to_int().ok_or(MigrateError::BadRecord)?;
            let n = u32::try_from(n).map_err(|_| MigrateError::BadRecord)?;
            if n == 0 {
                return Err(MigrateError::BadRecord);
            }
            Ok(AppliedMigration {
                version: SchemaVersion(n),
                name: r.name,
                applied_at: from_datetime(&r.applied_at).ok_or(MigrateError::BadRecord)?,
            })
        })
        .collect()
}

/// The number the `i`th migration (from 0) must have.
fn version_at(i: usize) -> Result<SchemaVersion, MigrateError> {
    u32::try_from(i)
        .ok()
        .and_then(|i| i.checked_add(1))
        .map(SchemaVersion)
        .ok_or(MigrateError::BadList { index: i })
}

fn check_list(migrations: &[Migration]) -> Result<(), MigrateError> {
    let mut names = BTreeSet::new();
    for (i, m) in migrations.iter().enumerate() {
        if m.version() != version_at(i)? || m.name().is_empty() || !names.insert(m.name()) {
            return Err(MigrateError::BadList { index: i });
        }
    }
    Ok(())
}

/// Runs one migration's requests, waiting for the database to finish each, and records it.
async fn apply(
    conn: &Connection,
    m: &Migration,
    options: MigrateOptions,
) -> Result<(), MigrateError> {
    tracing::info!(
        version = m.version().0,
        name = m.name(),
        "applying migration"
    );
    for (request, text) in m.requests().into_iter().enumerate() {
        conn.run_text(text)
            .await
            .map_err(|e| MigrateError::Statement {
                version: m.version(),
                request,
                source: Box::new(e),
            })?;
        // A named `ALTER FIELD ... MIGRATE` returns while the server is still rewriting rows
        // in the background, so the next request, typically the `DEFINE INDEX` again, waits
        // until it has finished (docs/versioning.md: "the runner waits before it anyway").
        // After the last request this is the wait before the record.
        settle(conn, m.version(), options).await?;
    }
    let id = RecordId::new("schema_migration", i64::from(m.version().0));
    conn.run(
        Stmt::new("CREATE $id SET name = $name, applied_at = $applied_at RETURN NONE")
            .bind(ID, id)
            .bind(NAME, m.name().to_owned())
            .bind(
                APPLIED_AT,
                to_datetime(Timestamp::now())
                    .map_err(|e| MigrateError::Unavailable(Box::new(e)))?,
            ),
    )
    .await?;
    Ok(())
}

/// The names of the database's tables (`INFO FOR DB`).
async fn tables(conn: &Connection) -> Result<BTreeSet<String>, MigrateError> {
    let mut res = conn.run(Stmt::new("INFO FOR DB")).await?;
    let info: Value = res.take(0)?;
    Ok(object_keys(&info, "tables"))
}

/// The keys of the object `info[field]`, or none.
fn object_keys(info: &Value, field: &str) -> BTreeSet<String> {
    match info {
        Value::Object(o) => match o.get(field) {
            Some(Value::Object(inner)) => inner.iter().map(|(k, _)| k.clone()).collect(),
            _ => BTreeSet::new(),
        },
        _ => BTreeSet::new(),
    }
}

/// Waits until no table is still rewriting rows for a named migration and every index is
/// `ready`, or the wait runs out.
async fn settle(
    conn: &Connection,
    version: SchemaVersion,
    options: MigrateOptions,
) -> Result<(), MigrateError> {
    let deadline = tokio::time::Instant::now() + options.settle_timeout;
    loop {
        let Some(table) = busy_table(conn).await? else {
            return Ok(());
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(MigrateError::Unfinished { version, table });
        }
        tokio::time::sleep(options.poll_every).await;
    }
}

/// `name` as a SurrealQL identifier, if it is a plain one (letters, digits and `_`). `INFO
/// FOR TABLE` and `INFO FOR INDEX` take no parameter for the name, so the runner writes the
/// names it read from `INFO FOR DB` into the statement, and only names that need no quoting.
fn ident(name: &str) -> Result<&str, MigrateError> {
    let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain {
        Ok(name)
    } else {
        Err(MigrateError::UnexpectedName {
            name: name.to_owned(),
        })
    }
}

/// A table still finishing a migration, if any.
async fn busy_table(conn: &Connection) -> Result<Option<String>, MigrateError> {
    for table in tables(conn).await? {
        let mut res = conn
            .run_text(&format!("INFO FOR TABLE {}", ident(&table)?))
            .await?;
        let info: Value = res.take(0)?;
        if verifying(&info) {
            return Ok(Some(table));
        }
        for index in object_keys(&info, "indexes") {
            let mut res = conn
                .run_text(&format!(
                    "INFO FOR INDEX {} ON {}",
                    ident(&index)?,
                    ident(&table)?
                ))
                .await?;
            let info: Value = res.take(0)?;
            if !index_ready(&info) {
                return Ok(Some(table));
            }
        }
    }
    Ok(None)
}

/// Whether `INFO FOR TABLE` shows a named migration still running: its `migrations` object
/// lists a `verification` entry, or a migrated field that isn't yet in `guaranteed`
/// (docs/spikes/p0-6.md: `{"guaranteed": [], "migrations": [{"field": "report", ...}],
/// "verification": [{"field": "report", "finished": false, ...}]}` until it completes).
fn verifying(info: &Value) -> bool {
    let Value::Object(table) = info else {
        return false;
    };
    let Some(Value::Object(migrations)) = table.get("migrations") else {
        return false;
    };
    match migrations.get("verification") {
        Some(Value::Array(entries)) if !entries.is_empty() => return true,
        Some(Value::Array(_) | Value::None | Value::Null) | None => {}
        // A shape this runner doesn't know: wait rather than record too early.
        Some(_) => return true,
    }
    let guaranteed: BTreeSet<&str> = match migrations.get("guaranteed") {
        Some(Value::Array(fields)) => fields
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.as_str()),
                _ => None,
            })
            .collect(),
        _ => BTreeSet::new(),
    };
    match migrations.get("migrations") {
        Some(Value::Array(entries)) => entries.iter().any(|entry| match entry {
            Value::Object(entry) => match entry.get("field") {
                Some(Value::String(field)) => !guaranteed.contains(field.as_str()),
                _ => false,
            },
            _ => false,
        }),
        _ => false,
    }
}

/// Whether `INFO FOR INDEX` says the index is `ready`.
fn index_ready(info: &Value) -> bool {
    match info {
        Value::Object(o) => match o.get("building") {
            Some(Value::Object(b)) => {
                matches!(b.get("status"), Some(Value::String(s)) if s == "ready")
            }
            _ => true,
        },
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surreal::tests::mem_options;
    use crate::test_runtime::run;

    const INIT: Migration = schema::MIGRATIONS[0];

    const EXTRA: Migration = Migration::new(
        SchemaVersion(2),
        "0002_extra",
        "DEFINE TABLE IF NOT EXISTS extra SCHEMAFULL;\n\
         DEFINE FIELD IF NOT EXISTS n ON extra TYPE int;\n\
         DEFINE INDEX IF NOT EXISTS extra_n ON extra FIELDS n;\n\
         UPSERT extra:a SET n = 1; UPSERT extra:b SET n = 22;\n",
    );

    /// A named type change on an indexed field, as docs/versioning.md writes one: the index
    /// removed in one request, the `ALTER` in the next, the index defined again in a later
    /// one, since 4.0.1 refuses a `DEFINE INDEX` in the request that runs the migration.
    const TO_TEXT: Migration = Migration::new(
        SchemaVersion(3),
        "0003_extra_text",
        "REMOVE INDEX IF EXISTS extra_n ON extra;\n\
         -- muster: next request\n\
         ALTER FIELD n ON extra TYPE string MIGRATE EXISTING ROWS AS n_text \
         USING <string> $value FALLBACK '';\n\
         -- muster: next request\n\
         DEFINE INDEX IF NOT EXISTS extra_n ON extra FIELDS n;\n",
    );

    async fn conn() -> Connection {
        Connection::open(&mem_options()).await.unwrap()
    }

    fn quick() -> MigrateOptions {
        MigrateOptions {
            settle_timeout: Duration::from_secs(30),
            poll_every: Duration::from_millis(20),
        }
    }

    async fn info_for_db(conn: &Connection) -> serde_json::Value {
        let mut res = conn.run(Stmt::new("INFO FOR DB")).await.unwrap();
        let v: Value = res.take(0).unwrap();
        v.into_json_value()
    }

    #[test]
    fn the_schema_applies_twice_cleanly() {
        run(|| async {
            let conn = conn().await;
            for _ in 0..2 {
                conn.run_text(INIT.text()).await.unwrap();
            }
            let info = info_for_db(&conn).await;
            let tables = info["tables"].as_object().unwrap();
            let mut names: Vec<&str> = tables.keys().map(String::as_str).collect();
            names.sort_unstable();
            assert_eq!(
                names,
                [
                    "agent",
                    "blocks",
                    "counter",
                    "duplicates",
                    "event",
                    "note",
                    "parent_of",
                    "project",
                    "relates_to",
                    "request",
                    "schema_migration",
                    "subscription",
                    "task"
                ]
            );
            for (name, def) in tables {
                let def = def.as_str().unwrap();
                assert!(def.contains(" SCHEMAFULL "), "{name}: {def}");
                let feed = def.contains("CHANGEFEED");
                assert_eq!(feed, name == "task" || name == "event", "{name}: {def}");
            }
            // The runner applies it over a database that already has it, and records it.
            let report = migrate(&conn).await.unwrap();
            assert_eq!(report.before, None);
            assert_eq!(report.applied, [SchemaVersion(1)]);
        });
    }

    #[test]
    fn migrations_apply_in_order_and_each_is_recorded() {
        run(|| async {
            let conn = conn().await;
            let before = Timestamp::now();
            let report = migrate_with(&conn, &[INIT, EXTRA], quick()).await.unwrap();
            assert_eq!(report.before, None);
            assert_eq!(report.applied, [SchemaVersion(1), SchemaVersion(2)]);
            assert_eq!(report.after, SchemaVersion(2));

            // A later binary applies only what is missing.
            let report = migrate_with(&conn, &[INIT, EXTRA, TO_TEXT], quick())
                .await
                .unwrap();
            assert_eq!(report.before, Some(SchemaVersion(2)));
            assert_eq!(report.applied, [SchemaVersion(3)]);

            let recorded = applied(&conn).await.unwrap();
            let versions: Vec<_> = recorded.iter().map(|m| m.version).collect();
            assert_eq!(
                versions,
                [SchemaVersion(1), SchemaVersion(2), SchemaVersion(3)]
            );
            let names: Vec<_> = recorded.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, ["0001_init", "0002_extra", "0003_extra_text"]);
            assert!(
                recorded
                    .windows(2)
                    .all(|w| w[0].applied_at <= w[1].applied_at)
            );
            assert!(recorded.iter().all(|m| m.applied_at >= before));

            // Up to date: nothing to do.
            let report = migrate_with(&conn, &[INIT, EXTRA, TO_TEXT], quick())
                .await
                .unwrap();
            assert_eq!(report.applied, []);
            assert_eq!(report.after, SchemaVersion(3));
        });
    }

    #[test]
    fn a_named_migration_has_finished_when_it_is_recorded() {
        run(|| async {
            let conn = conn().await;
            let _ = migrate_with(&conn, &[INIT, EXTRA, TO_TEXT], quick())
                .await
                .unwrap();
            // The rows hold the new type, the field is guaranteed, and the index is back.
            let mut res = conn
                .run(Stmt::new(
                    "SELECT VALUE n FROM extra ORDER BY id; INFO FOR TABLE extra;",
                ))
                .await
                .unwrap();
            let values: Vec<String> = res.take(0).unwrap();
            assert_eq!(values, ["1", "22"]);
            let info: Value = res.take(1).unwrap();
            assert!(!verifying(&info));
            let info = info.into_json_value();
            assert_eq!(info["migrations"]["guaranteed"], serde_json::json!(["n"]));
            assert!(info["indexes"]["extra_n"].is_string(), "{info}");
            // The file runs twice: the named migration does nothing the second time.
            for text in TO_TEXT.requests() {
                conn.run_text(text).await.unwrap();
            }
        });
    }

    #[test]
    fn a_database_newer_than_the_binary_is_refused() {
        run(|| async {
            let conn = conn().await;
            let _ = migrate_with(&conn, &[INIT, EXTRA, TO_TEXT], quick())
                .await
                .unwrap();
            let e = migrate(&conn).await.unwrap_err();
            assert!(
                matches!(
                    e,
                    MigrateError::DatabaseNewer {
                        database: SchemaVersion(3),
                        binary: SchemaVersion(1),
                    }
                ),
                "{e:?}"
            );
            // Nothing was applied or recorded on the way.
            assert_eq!(applied(&conn).await.unwrap().len(), 3);
        });
    }

    #[test]
    fn a_renamed_migration_is_refused() {
        run(|| async {
            let conn = conn().await;
            let _ = migrate_with(&conn, &[INIT, EXTRA], quick()).await.unwrap();
            let renamed = Migration::new(SchemaVersion(2), "0002_other", EXTRA.text());
            let e = migrate_with(&conn, &[INIT, renamed], quick())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &e,
                    MigrateError::NameMismatch { version: SchemaVersion(2), recorded, expected: "0002_other" }
                        if recorded == "0002_extra"
                ),
                "{e:?}"
            );
        });
    }

    #[test]
    fn a_gap_in_the_records_is_refused() {
        run(|| async {
            let conn = conn().await;
            let drop_two = Migration::new(
                SchemaVersion(3),
                "0003_drop_two",
                "DELETE schema_migration:2;",
            );
            let _ = migrate_with(&conn, &[INIT, EXTRA, drop_two], quick())
                .await
                .unwrap();
            let e = migrate_with(&conn, &[INIT, EXTRA, drop_two], quick())
                .await
                .unwrap_err();
            assert!(
                matches!(
                    e,
                    MigrateError::Gap {
                        missing: SchemaVersion(2)
                    }
                ),
                "{e:?}"
            );
        });
    }

    #[test]
    fn a_failing_statement_stops_the_run_before_its_record() {
        run(|| async {
            let conn = conn().await;
            let broken = Migration::new(
                SchemaVersion(2),
                "0002_extra",
                "DEFINE TABLE IF NOT EXISTS extra SCHEMAFULL;\n\
                 -- muster: next request\n\
                 DEFINE FIELD IF NOT EXISTS n ON extra TYPE int; THROW 'broken';",
            );
            let e = migrate_with(&conn, &[INIT, broken, TO_TEXT], quick())
                .await
                .unwrap_err();
            let MigrateError::Statement {
                version, request, ..
            } = e
            else {
                panic!("{e:?}");
            };
            assert_eq!((version, request), (SchemaVersion(2), 1));
            // 0001 is recorded; 0002 isn't, and 0003 never ran.
            let recorded = applied(&conn).await.unwrap();
            assert_eq!(recorded.len(), 1);
            // Fixed, the run resumes where it stopped.
            let report = migrate_with(&conn, &[INIT, EXTRA, TO_TEXT], quick())
                .await
                .unwrap();
            assert_eq!(report.applied, [SchemaVersion(2), SchemaVersion(3)]);
        });
    }

    #[test]
    fn a_list_out_of_order_is_refused_before_anything_runs() {
        run(|| async {
            let conn = conn().await;
            for (list, index) in [
                (vec![EXTRA], 0),
                (vec![INIT, TO_TEXT], 1),
                (
                    vec![INIT, Migration::new(SchemaVersion(2), "0001_init", "")],
                    1,
                ),
                (vec![INIT, Migration::new(SchemaVersion(2), "", "")], 1),
            ] {
                let e = migrate_with(&conn, &list, quick()).await.unwrap_err();
                assert!(
                    matches!(e, MigrateError::BadList { index: i } if i == index),
                    "{e:?}"
                );
            }
            assert_eq!(applied(&conn).await.unwrap(), []);
        });
    }

    #[test]
    fn a_record_that_is_no_migration_number_is_refused() {
        run(|| async {
            let conn = conn().await;
            let _ = migrate(&conn).await.unwrap();
            conn.run_text("CREATE schema_migration:x SET name = 'x', applied_at = time::now();")
                .await
                .unwrap();
            let e = applied(&conn).await.unwrap_err();
            assert!(matches!(e, MigrateError::BadRecord), "{e:?}");
        });
    }

    #[test]
    fn a_running_named_migration_is_seen() {
        // INFO FOR TABLE's shape while a migration runs and after (docs/spikes/p0-6.md).
        let running = Value::from_t(serde_json::json!({
            "migrations": {
                "generation": 3,
                "guaranteed": [],
                "migrations": [{"field": "note", "generation": 3, "name": "note_trim"}],
                "verification": [{"failures": 0, "field": "note", "finished": false}]
            }
        }));
        let unverified = Value::from_t(serde_json::json!({
            "migrations": {
                "guaranteed": [],
                "migrations": [{"field": "note", "generation": 3, "name": "note_trim"}]
            }
        }));
        let done = Value::from_t(serde_json::json!({
            "migrations": {
                "guaranteed": ["note"],
                "migrations": [{"field": "note", "generation": 3, "name": "note_trim"}]
            }
        }));
        let none = Value::from_t(serde_json::json!({
            "migrations": {"generation": 32, "guaranteed": [], "migrations": []}
        }));
        assert!(verifying(&running));
        assert!(verifying(&unverified));
        assert!(!verifying(&done));
        assert!(!verifying(&none));
        let building = Value::from_t(serde_json::json!({"building": {"status": "indexing"}}));
        let ready = Value::from_t(serde_json::json!({"building": {"status": "ready"}}));
        assert!(!index_ready(&building));
        assert!(index_ready(&ready));
    }
}
