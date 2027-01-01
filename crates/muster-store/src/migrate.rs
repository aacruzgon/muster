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
//!   table lists a rewrite's `progress` or an unfinished `verification` (a named `ALTER FIELD
//!   ... MIGRATE` still rewriting rows, which reads can't show) and every index is `ready`. So
//!   the next request starts on finished rows, and the migration is recorded only once its last
//!   one is done. It never waits for a field to be listed as `guaranteed`, which 4.0.1 may
//!   never do for a migration that has finished (GitHub #955).
//! - Before its first request it waits the same way for what an earlier run, killed part way,
//!   left running in the server. A build still running commits to the index's table, and on a
//!   starved machine it can beat a request that removes the index at every one of 4.0.1's ten
//!   tries, so the request fails with a transaction conflict (GitHub #749).
//! - What the database finished but couldn't do is a failure, reported at once and never waited
//!   on: an index build that ended in `error` (a `UNIQUE` index whose rows repeat a value, which
//!   then refuses writes that add to it: review N13), and a verification or undeclared-key check
//!   that finished with rows that don't fit (S1's audit).
//! - It judges only what the request it just ran changed. 4.0.1 keeps listing a failed check
//!   after the rows are fixed and the same `DEFINE FIELD OVERWRITE` is run again (only a
//!   *different* definition of the field checks again: S1b's audit), so a listed failure of a
//!   field whose definition the request left as it was, or of a table whose definition and
//!   fields it left as they were, is from before, and the listing can't say whether the rows
//!   were fixed since. So the runner checks such rows itself before it records anything: it
//!   counts the rows whose value fails the field's type or `ASSERT`, or that hold a key no
//!   definition declares, and refuses the migration if any do ([`MigrateError::RowsDoNotFit`]).
//!   Running `migrate` again after the rows are fixed then resumes it, a rerun over rows still
//!   unfixed fails as the first run did, and a stale entry whose rows were fixed doesn't block
//!   the migrations after it. A definition the runner can't check that way (one with
//!   definitions beneath it, or an `ASSERT` that reads more than `$value`) is refused as
//!   [`MigrateError::CannotRecheck`] rather than recorded.
//!
//! It is also where the schema the binary expects is compared with the database's
//! ([`schema_drift`]), and the store's startup check of the schema version
//! ([`check_version`]) reads the records through [`applied`].
//!
//! This module is a child of `surreal.rs`, the only code that may run a statement outside a
//! transaction (`Connection::run` is private to it, and `run_text` to this module): its
//! statements are the migrations' own, and reads of `INFO`, `schema_migration` and the rows a
//! definition checks. A migration's schema statements go through `run_text`, which makes no
//! check of them; the store's queries go through `Tx::run`, which refuses them.

use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use surrealdb::types::{RecordId, SurrealValue, Value};

use crate::SchemaVersion;
use crate::schema::{self, Migration, SchemaDifference, SchemaSnapshot};
use crate::surreal::{Connection, Param, Stmt, from_datetime, to_datetime};

const ID: Param = Param::new("id");
const NAME: Param = Param::new("name");
const APPLIED_AT: Param = Param::new("applied_at");
const TB: Param = Param::new("tb");
const DECLARED: Param = Param::new("declared");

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
    /// The database was still rewriting rows or building an index when the wait ran out: for
    /// a request of this migration, or, before its first, for what an earlier run left
    /// running. The migration isn't recorded, and running `migrate` again waits again.
    #[error("migration {version:?}: table {table} was still busy after the wait")]
    Unfinished {
        /// The migration.
        version: SchemaVersion,
        /// A table still rewriting rows or building an index.
        table: String,
    },
    /// An index build ended in `error` rather than `ready`, such as a `UNIQUE` index over rows
    /// that repeat a value. While it stays so, a `UNIQUE` index refuses writes that add to it,
    /// so the migration has failed and must be fixed, not waited on (review N13). The
    /// database's own message is logged.
    #[error("migration {version:?}: the build of index {index} on table {table} failed")]
    IndexBuildFailed {
        /// The migration.
        version: SchemaVersion,
        /// The table.
        table: String,
        /// The index.
        index: String,
    },
    /// A check the database ran over a table's rows after a definition changed finished with
    /// rows that don't fit: a field's verification (`field` is the field), or the check for
    /// keys no definition declares (`field` is `None`). The migration isn't recorded.
    ///
    /// For a failed check the database still lists from an earlier run, the runner counts the
    /// rows itself (see the module's notes), and `failures` is its count, except for rows
    /// whose value isn't of the field's type at all: their count is the database's from its
    /// last check.
    #[error("migration {version:?}: {failures} rows of table {table} don't fit its definitions")]
    RowsDoNotFit {
        /// The migration.
        version: SchemaVersion,
        /// The table.
        table: String,
        /// The field whose verification failed, or `None` for undeclared keys.
        field: Option<String>,
        /// How many rows didn't fit.
        failures: u64,
    },
    /// The database lists a failed check, from an earlier run, of a definition this run left as
    /// it was, and the runner can't check the rows again itself: the field has definitions
    /// beneath it, or its `ASSERT` reads more than `$value`. 4.0.1 doesn't check rows again for
    /// a definition restated unchanged, so recording the migration could record it over rows
    /// that break it. The migration isn't recorded; once the rows are fixed, a migration that
    /// changes the definition makes the database check them again.
    #[error(
        "migration {version:?}: table {table} lists rows that didn't fit field {field}, \
         which the runner can't check again ({why})"
    )]
    CannotRecheck {
        /// The migration.
        version: SchemaVersion,
        /// The table.
        table: String,
        /// The field.
        field: String,
        /// Why not.
        why: &'static str,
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

impl Connection {
    /// Runs a query text that is not a literal, a migration file's request or an `INFO` naming
    /// a table, outside any client-side transaction: 4.0.1 refuses some definitions inside one
    /// (docs/versioning.md). Every statement is checked.
    ///
    /// The migrations' path, which takes any text: it has none of the check of schema
    /// statements [`crate::surreal::Tx::run`] makes, so it is private to this module.
    async fn run_text(&self, sql: &str) -> surrealdb::Result<surrealdb::IndexedResults> {
        self.db.query(sql.to_owned()).await?.check()
    }
}

/// How long the runner waits for the database to finish a migration in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrateOptions {
    /// The longest each wait for the database may take: after each request of a migration, and
    /// before the first for what an earlier run left running.
    pub settle_timeout: Duration,
    /// How often it looks.
    pub poll_every: Duration,
}

impl Default for MigrateOptions {
    fn default() -> Self {
        // The crate's unit tests migrate small databases, and one that never settles must fail
        // them in minutes: 15 minutes each would outlast a whole run of the tests.
        let settle_timeout = if cfg!(test) {
            Duration::from_secs(30)
        } else {
            Duration::from_mins(15)
        };
        Self {
            settle_timeout,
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
    let recorded = applied(conn).await?;
    let before = recorded.last().map(|m| m.version);
    check_records(&recorded, migrations)?;
    let mut report = MigrationReport {
        before,
        applied: Vec::new(),
        after: before.unwrap_or(SchemaVersion(0)),
    };
    let pending = &migrations[recorded.len()..];
    if let Some(first) = pending.first() {
        wait_for_earlier_run(conn, first.version(), options).await?;
    }
    for m in pending {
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
    if !table_definitions(conn)
        .await?
        .contains_key("schema_migration")
    {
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

/// Whether the records are `migrations`' first ones, numbered from 1 with no gap, each under
/// its own name, and none beyond them.
fn check_records(
    recorded: &[AppliedMigration],
    migrations: &[Migration],
) -> Result<(), MigrateError> {
    let newest = recorded.last().map(|m| m.version);
    for (i, m) in recorded.iter().enumerate() {
        let want = version_at(i)?;
        if m.version != want {
            return Err(MigrateError::Gap { missing: want });
        }
        let Some(ours) = migrations.get(i) else {
            return Err(MigrateError::DatabaseNewer {
                database: newest.unwrap_or(m.version),
                binary: migrations
                    .last()
                    .map_or(SchemaVersion(0), Migration::version),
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
    Ok(())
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
    if m.requests().is_empty() {
        return Ok(());
    }
    for (request, text) in m.requests().into_iter().enumerate() {
        // What the request changes is what it is judged on (see the module's notes).
        let before = definitions(conn).await?;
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
        settle(conn, m.version(), &before, options).await?;
    }
    if m.name() == "0011_background_change" {
        background_prefix(conn).await?;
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

/// Preserve the retained event feed's original stamps before switching background readers.
/// A legacy import is decoded here, in the offline admin process, never by `musterd`. Each
/// commit is copied separately so the migration holds at most one, and INSERT IGNORE makes
/// a retry after a partial migration safe. The admin guard excludes a running server.
async fn background_prefix(conn: &Connection) -> Result<(), MigrateError> {
    use crate::feed::ChangeRow;
    use crate::surreal::FeedTable;
    use core::num::NonZeroU32;
    use muster_core::{ProjectKey, Versionstamp};
    use surrealdb::types::{Object, RecordIdKey, SurrealValue};

    let mut since = Versionstamp::ZERO;
    let mut prefix_end = None;
    loop {
        let mut result = conn
            .run(Stmt::show_changes(FeedTable::Event, since, NonZeroU32::MIN))
            .await?;
        let rows: Vec<ChangeRow> = result.take(0)?;
        let Some(row) = rows.into_iter().next() else {
            break;
        };
        let mut changes = Vec::new();
        let mut projects = BTreeSet::new();
        for change in row.changes {
            let Value::Object(object) = &change else {
                continue;
            };
            let Some(Value::Object(event)) = object.get("update") else {
                continue;
            };
            let imported = matches!(event.get("after"), Some(Value::Object(after)) if after.get("imported") == Some(&Value::Bool(true)));
            if !imported {
                changes.push(change);
            } else if event.get("verb") == Some(&Value::String("created".into()))
                && let Some(Value::RecordId(task)) = event.get("task")
                && let RecordIdKey::Array(key) = &task.key
                && let Some(Value::String(project)) = key.first()
            {
                let key = ProjectKey::new(project.clone())
                    .map_err(|e| MigrateError::Unavailable(Box::new(e)))?;
                projects.insert(key.to_string());
            }
        }
        if !changes.is_empty() || !projects.is_empty() {
            let stamp = i64::try_from(row.versionstamp)
                .map_err(|e| MigrateError::Unavailable(Box::new(e)))?;
            let mut record = Object::new();
            record.insert("id", RecordId::new("background_legacy", stamp));
            record.insert("stamp", stamp);
            record.insert("changes", changes);
            record.insert("projects", projects.into_iter().collect::<Vec<_>>());
            conn.run(
                Stmt::new("INSERT IGNORE INTO background_legacy $rows RETURN NONE")
                    .bind(Param::new("rows"), vec![record].into_value()),
            )
            .await?;
            prefix_end = Some(stamp.saturating_add(1));
        }
        let Some(next) = Versionstamp::from_raw(row.versionstamp).next() else {
            break;
        };
        since = next;
    }
    conn.run(Stmt::new("UPSERT background_change:legacy SET legacy = $legacy, prefix_end = $prefix_end RETURN NONE")
        .bind(Param::new("legacy"), prefix_end.is_some())
        .bind(Param::new("prefix_end"), prefix_end)).await?;
    Ok(())
}

/// The database's tables and their definitions (`INFO FOR DB`).
async fn table_definitions(conn: &Connection) -> Result<BTreeMap<String, String>, MigrateError> {
    let mut res = conn.run(Stmt::new("INFO FOR DB")).await?;
    let info: Value = res.take(0)?;
    Ok(object_strings(&info, "tables"))
}

/// The string values of the object `info[field]`, by key; other values are left out.
fn object_strings(info: &Value, field: &str) -> BTreeMap<String, String> {
    match info {
        Value::Object(o) => match o.get(field) {
            Some(Value::Object(inner)) => inner
                .iter()
                .filter_map(|(k, v)| match v {
                    Value::String(s) => Some((k.clone(), s.clone())),
                    _ => None,
                })
                .collect(),
            _ => BTreeMap::new(),
        },
        _ => BTreeMap::new(),
    }
}

/// What the database's definitions said at one moment: for each table its own definition and
/// its fields' (`INFO FOR DB`, `INFO FOR TABLE`). The runner takes one before each request and
/// compares it with what it finds after ([`Scope`]).
#[derive(Debug, Default)]
struct Definitions(BTreeMap<String, TableDefinition>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct TableDefinition {
    /// The table's `DEFINE TABLE` as `INFO FOR DB` gives it.
    table: String,
    /// Each field's `DEFINE FIELD`, by name.
    fields: BTreeMap<String, String>,
}

impl TableDefinition {
    fn new(table: String, info: &Value) -> Self {
        Self {
            table,
            fields: object_strings(info, "fields"),
        }
    }
}

async fn definitions(conn: &Connection) -> Result<Definitions, MigrateError> {
    let mut out = BTreeMap::new();
    for (name, table) in table_definitions(conn).await? {
        let info = table_info(conn, &name).await?;
        out.insert(name, TableDefinition::new(table, &info));
    }
    Ok(Definitions(out))
}

/// Which of a table's listed failures a request is answerable for. 4.0.1 keeps listing a
/// finished check that failed until a *different* definition replaces it, so a failure the
/// request couldn't have made is from before (see the module's notes).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    /// Everything listed counts.
    Everything,
    /// What the request changed.
    Changed {
        /// The fields whose definition is new or differs from before.
        fields: BTreeSet<String>,
        /// Whether the table's definition or its set of fields differs from before: what
        /// starts the check for keys no definition declares.
        table: bool,
    },
}

impl Scope {
    /// The scope of a request that left the table `now`, where it was `before`: `None` for a
    /// table the request created.
    fn since(before: Option<&TableDefinition>, now: &TableDefinition) -> Self {
        let Some(before) = before else {
            return Self::Everything;
        };
        Self::Changed {
            fields: now
                .fields
                .iter()
                .filter(|(name, def)| before.fields.get(*name) != Some(*def))
                .map(|(name, _)| name.clone())
                .collect(),
            table: before.table != now.table || !before.fields.keys().eq(now.fields.keys()),
        }
    }

    /// Whether a failed verification of `field` is this request's.
    fn judges_field(&self, field: &str) -> bool {
        match self {
            Self::Everything => true,
            Self::Changed { fields, .. } => fields.contains(field),
        }
    }

    /// Whether a failed check for undeclared keys is this request's.
    fn judges_undeclared(&self) -> bool {
        match self {
            Self::Everything => true,
            Self::Changed { table, .. } => *table,
        }
    }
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
/// `ready`, or the wait runs out. A build or check that finished badly ends the wait at once.
async fn settle(
    conn: &Connection,
    version: SchemaVersion,
    before: &Definitions,
    options: MigrateOptions,
) -> Result<(), MigrateError> {
    let deadline = tokio::time::Instant::now() + options.settle_timeout;
    // The failed checks from before whose rows the runner has found fit, so it counts each
    // once.
    let mut rechecked = BTreeSet::new();
    loop {
        let Some(table) = busy_table(conn, version, before, &mut rechecked).await? else {
            return Ok(());
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(MigrateError::Unfinished { version, table });
        }
        tokio::time::sleep(options.poll_every).await;
    }
}

/// Waits until nothing an earlier run left in the background is running: no table is rewriting
/// rows and no index is building. What it left failed isn't waited for and doesn't stop the run
/// here, since the first request may be what mends it; each request is judged after it
/// ([`settle`]), against every table's indexes, so a failed build the first request leaves
/// stops the run.
async fn wait_for_earlier_run(
    conn: &Connection,
    version: SchemaVersion,
    options: MigrateOptions,
) -> Result<(), MigrateError> {
    let deadline = tokio::time::Instant::now() + options.settle_timeout;
    let mut said = false;
    while let Some(table) = running_table(conn).await? {
        if tokio::time::Instant::now() >= deadline {
            return Err(MigrateError::Unfinished { version, table });
        }
        if !said {
            tracing::info!(table, "waiting for what an earlier run left running");
            said = true;
        }
        tokio::time::sleep(options.poll_every).await;
    }
    Ok(())
}

/// A table with rows being rewritten or an index being built, if any.
async fn running_table(conn: &Connection) -> Result<Option<String>, MigrateError> {
    for (table, definition) in table_definitions(conn).await? {
        let info = table_info(conn, &table).await?;
        let now = TableDefinition::new(definition, &info);
        if rewrite_state(&info, &Scope::since(Some(&now), &now)) == Progress::Running {
            return Ok(Some(table));
        }
        for index in object_keys(&info, "indexes") {
            if index_build(conn, &table, &index).await? == Build::Building {
                return Ok(Some(table));
            }
        }
    }
    Ok(None)
}

/// `INFO FOR TABLE table`.
async fn table_info(conn: &Connection, table: &str) -> Result<Value, MigrateError> {
    let mut res = conn
        .run_text(&format!("INFO FOR TABLE {}", ident(table)?))
        .await?;
    Ok(res.take(0)?)
}

/// Where the build of `index` on `table` stands.
async fn index_build(conn: &Connection, table: &str, index: &str) -> Result<Build, MigrateError> {
    let mut res = conn
        .run_text(&format!(
            "INFO FOR INDEX {} ON {}",
            ident(index)?,
            ident(table)?
        ))
        .await?;
    Ok(index_state(&res.take(0)?))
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

/// A table still finishing a migration, if any; the first failure found, as an error.
async fn busy_table(
    conn: &Connection,
    version: SchemaVersion,
    before: &Definitions,
    rechecked: &mut BTreeSet<(String, Stale)>,
) -> Result<Option<String>, MigrateError> {
    let mut busy = None;
    for (table, table_definition) in table_definitions(conn).await? {
        let info = table_info(conn, &table).await?;
        let now = TableDefinition::new(table_definition, &info);
        let scope = Scope::since(before.0.get(&table), &now);
        match rewrite_state(&info, &scope) {
            Progress::Done => {}
            Progress::Running => {
                busy.get_or_insert_with(|| table.clone());
            }
            Progress::Failed { field, failures } => {
                return Err(MigrateError::RowsDoNotFit {
                    version,
                    table,
                    field,
                    failures,
                });
            }
            Progress::Recheck(stale) => {
                for check in stale {
                    let key = (table.clone(), check.clone());
                    if rechecked.contains(&key) {
                        continue;
                    }
                    let found = match &check {
                        Stale::Field { field, listed } => {
                            recheck_field(conn, version, &table, &now, field, *listed).await?
                        }
                        Stale::Undeclared => recheck_undeclared(conn, &table, &now).await?,
                    };
                    if let Some(failures) = found {
                        return Err(MigrateError::RowsDoNotFit {
                            version,
                            table,
                            field: match check {
                                Stale::Field { field, .. } => Some(field),
                                Stale::Undeclared => None,
                            },
                            failures,
                        });
                    }
                    tracing::debug!(
                        table,
                        ?check,
                        "a failed check from before: the rows fit now"
                    );
                    rechecked.insert(key);
                }
            }
        }
        for index in object_keys(&info, "indexes") {
            match index_build(conn, &table, &index).await? {
                Build::Ready => {}
                Build::Building => {
                    busy.get_or_insert_with(|| table.clone());
                }
                Build::Failed(why) => {
                    tracing::error!(
                        table,
                        index,
                        error = why.as_deref(),
                        "an index build failed"
                    );
                    return Err(MigrateError::IndexBuildFailed {
                        version,
                        table,
                        index,
                    });
                }
            }
        }
    }
    Ok(busy)
}

/// Where a table's migrations and checks stand, from `INFO FOR TABLE`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Progress {
    /// Nothing running, nothing failed.
    Done,
    /// A named migration is still rewriting rows, or a check is still running.
    Running,
    /// A check finished with rows that don't fit: a field's verification, or the
    /// undeclared-key check (`field` is `None`).
    Failed {
        field: Option<String>,
        failures: u64,
    },
    /// Nothing running, and checks that finished with failures the request didn't make: they
    /// are from before, and the rows must be checked again ([`Stale`]).
    Recheck(Vec<Stale>),
}

/// A failed check the database lists from before the request, whose rows the runner checks
/// itself, since 4.0.1 doesn't check them again for a definition restated unchanged.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Stale {
    /// A field's verification, with the failures the database counted.
    Field { field: String, listed: u64 },
    /// The check for keys no definition declares.
    Undeclared,
}

/// Whether `INFO FOR TABLE` shows a named migration still running, or a check that finished
/// with failures, as far as `scope` makes them the request's; those it doesn't are to be
/// checked again once nothing is running ([`Progress::Recheck`]).
///
/// Running: its `migrations` object lists a rewrite's `progress`, an unfinished `verification`
/// entry (docs/spikes/p0-6.md: `{"progress": {"rewritten": 7424, ...}, "verification":
/// [{"field": "note", "finished": false, ...}], "guaranteed": [], ...}` until it completes), or
/// an unfinished `undeclared` check. 4.0.1 queues that work in the transaction that makes the
/// change, and `INFO` counts what is queued, so a request that has returned is listed until the
/// server has finished with it (`Transaction::get_tb_migration_job`).
///
/// Failed: a `verification` entry or the `undeclared` check that is `finished` with `failures`
/// above zero, which 4.0.1 keeps listing (tested: `DEFINE FIELD OVERWRITE a ON t TYPE int ASSERT
/// $value > 5` over a row holding 1 gives `{"failures": 1, "field": "a", "finished": true}`).
///
/// `guaranteed` says nothing about whether the work is done, so it isn't read. 4.0.1 withdraws
/// every guarantee of a table when any of its fields changes, and checks only that field again,
/// so a migrated field is never listed if the table's next `ALTER` or `REMOVE FIELD` lands after
/// the server finished with it (GitHub #955). Nor does it list a field migrated while the table
/// had no rows, one the table no longer defines, or one beneath another field.
fn rewrite_state(info: &Value, scope: &Scope) -> Progress {
    let Value::Object(table) = info else {
        return Progress::Done;
    };
    let Some(Value::Object(migrations)) = table.get("migrations") else {
        return Progress::Done;
    };
    let mut running = !matches!(
        migrations.get("progress"),
        None | Some(Value::None | Value::Null)
    );
    let mut stale = Vec::new();
    match migrations.get("verification") {
        Some(Value::Array(entries)) => {
            for entry in entries {
                match check_state(entry) {
                    Check::Running => running = true,
                    Check::Passed => {}
                    Check::Failed(failures) => {
                        let field = match entry {
                            Value::Object(o) => match o.get("field") {
                                Some(Value::String(f)) => Some(f.clone()),
                                _ => None,
                            },
                            _ => None,
                        };
                        if let Some(f) = field.as_deref().filter(|f| !scope.judges_field(f)) {
                            tracing::debug!(field = f, failures, "a failed check from before");
                            stale.push(Stale::Field {
                                field: f.to_owned(),
                                listed: failures,
                            });
                            continue;
                        }
                        return Progress::Failed { field, failures };
                    }
                }
            }
        }
        Some(Value::None | Value::Null) | None => {}
        // A shape this runner doesn't know: wait rather than record too early.
        Some(_) => running = true,
    }
    if let Some(check) = migrations.get("undeclared") {
        match check_state(check) {
            Check::Running => running = true,
            Check::Passed => {}
            Check::Failed(failures) if scope.judges_undeclared() => {
                return Progress::Failed {
                    field: None,
                    failures,
                };
            }
            Check::Failed(failures) => {
                tracing::debug!(failures, "a failed check for undeclared keys, from before");
                stale.push(Stale::Undeclared);
            }
        }
    }
    if running {
        return Progress::Running;
    }
    if stale.is_empty() {
        Progress::Done
    } else {
        Progress::Recheck(stale)
    }
}

/// Counts the rows of `table` whose `field` fails its definition as the table holds it now
/// (`now`): its type, with `object` read as the empty shape a `SCHEMAFULL` table gives an
/// object field that isn't `FLEXIBLE` and has no definitions beneath it, and its `ASSERT`
/// over the value coerced to it. That is 4.0.1's own verification of a field (`exec/migrate.rs`,
/// `verification_test`), written as a query: a closure whose return type is the field's
/// coerces each value as a write does, and the `ASSERT` reads it as `$value`. `None` when
/// every row fits.
///
/// A value of the wrong type fails the coercion with an error rather than a count, and then
/// the count is `listed`, the database's from its last check.
async fn recheck_field(
    conn: &Connection,
    version: SchemaVersion,
    table: &str,
    now: &TableDefinition,
    field: &str,
    listed: u64,
) -> Result<Option<u64>, MigrateError> {
    let cannot = |why| MigrateError::CannotRecheck {
        version,
        table: table.to_owned(),
        field: field.to_owned(),
        why,
    };
    let mut res = conn
        .run_text(&format!("INFO FOR TABLE {} STRUCTURE", ident(table)?))
        .await?;
    let info: Value = res.take(0)?;
    let Some(test) = FieldTest::of(&info, field, now).map_err(cannot)? else {
        // No definition, or one with no type, checks nothing.
        return Ok(None);
    };
    let query = format!(
        "SELECT count() AS n FROM {table} \
         WHERE !((|$value| ({assert}))((|$value| -> {kind} {{ $value }})({field}))) GROUP ALL",
        table = ident(table)?,
        field = ident(field)?,
        assert = test.assert.as_deref().unwrap_or("true"),
        kind = test.kind,
    );
    match conn.run_text(&query).await {
        Ok(mut res) => {
            let counts: Vec<Count> = res.take(0)?;
            Ok(counts.first().map(|c| c.n).filter(|n| *n > 0))
        }
        Err(e) if e.to_string().contains(COERCE_FAILED) => Ok(Some(listed.max(1))),
        Err(e) => Err(e.into()),
    }
}

/// How 4.0.1 says a closure's return value isn't of its type.
const COERCE_FAILED: &str = "Couldn't coerce return value from function `ANONYMOUS`";

#[derive(Debug, SurrealValue)]
struct Count {
    n: u64,
}

/// What a field's verification tests, as query text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FieldTest {
    /// The field's type, with `object` read as `{}` where the table admits no other keys.
    kind: String,
    /// Its `ASSERT`, which reads only `$value`.
    assert: Option<String>,
}

impl FieldTest {
    /// The test of `field` from `INFO FOR TABLE ... STRUCTURE`: `None` for a field with no
    /// definition or no type, which a verification doesn't check, and why not when the
    /// runner can't write the test.
    fn of(info: &Value, field: &str, now: &TableDefinition) -> Result<Option<Self>, &'static str> {
        let fields = match info {
            Value::Object(o) => match o.get("fields") {
                Some(Value::Array(fields)) => fields.iter().collect::<Vec<_>>(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        let text = |entry: &Value, key: &str| match entry {
            Value::Object(o) => match o.get(key) {
                Some(Value::String(s)) => Some(s.clone()),
                _ => None,
            },
            _ => None,
        };
        let Some(entry) = fields
            .iter()
            .find(|entry| text(entry, "name").as_deref() == Some(field))
        else {
            return Ok(None);
        };
        let Some(kind) = text(entry, "kind") else {
            return Ok(None);
        };
        let beneath = fields.iter().filter_map(|e| text(e, "name")).any(|name| {
            name.strip_prefix(field)
                .is_some_and(|rest| rest.starts_with('.') || rest.starts_with('['))
        });
        if beneath {
            return Err("it has definitions beneath it");
        }
        let assert = text(entry, "assert");
        if assert.as_deref().is_some_and(reads_more_than_value) {
            return Err("its ASSERT reads more than $value");
        }
        let flexible = match entry {
            Value::Object(o) => matches!(o.get("flexible"), Some(Value::Bool(true))),
            _ => false,
        };
        let schemafull = now.table.split_whitespace().any(|w| w == "SCHEMAFULL");
        let kind = if schemafull && !flexible {
            empty_objects(&kind)
        } else {
            kind
        };
        Ok(Some(Self { kind, assert }))
    }
}

/// Whether `assert` names a parameter other than `$value`, which the runner's test can't
/// bind as a write would (4.0.1's verification then tests the type alone). A `$` inside a
/// string counts too, which only makes the runner refuse to check.
fn reads_more_than_value(assert: &str) -> bool {
    let mut rest = assert;
    while let Some(at) = rest.find('$') {
        rest = &rest[at + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        if &rest[..end] != "value" {
            return true;
        }
        rest = &rest[end..];
    }
    false
}

/// `kind` with each `object` outside a string literal written `{}`, the shape a `SCHEMAFULL`
/// table gives an object with no definitions beneath it: it admits no key (4.0.1,
/// `fold_children`).
fn empty_objects(kind: &str) -> String {
    let mut out = String::with_capacity(kind.len());
    let mut quote: Option<char> = None;
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if word == "object" {
            out.push_str("{}");
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in kind.chars() {
        match quote {
            Some(q) => {
                out.push(c);
                if c == q {
                    quote = None;
                }
            }
            None if c.is_ascii_alphanumeric() || c == '_' => word.push(c),
            None => {
                flush(&mut word, &mut out);
                if c == '\'' || c == '"' {
                    quote = Some(c);
                }
                out.push(c);
            }
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Counts the rows of `table` that hold a top-level key no definition of `now` declares,
/// other than `id`, `in` and `out`: 4.0.1's check for undeclared keys (`exec/migrate.rs`,
/// `holds_undeclared_key`), written as a query. `None` when no row does.
async fn recheck_undeclared(
    conn: &Connection,
    table: &str,
    now: &TableDefinition,
) -> Result<Option<u64>, MigrateError> {
    let declared: BTreeSet<String> = now
        .fields
        .keys()
        .map(|name| {
            name.split(['.', '['])
                .next()
                .unwrap_or(name)
                .trim_matches('`')
                .to_owned()
        })
        .chain(["id", "in", "out"].map(str::to_owned))
        .collect();
    let mut res = conn
        .run(
            Stmt::new(
                "SELECT count() AS n FROM type::table($tb) \
                 WHERE array::len(array::complement(object::keys($this), $declared)) > 0 \
                 GROUP ALL",
            )
            .bind(TB, ident(table)?.to_owned())
            .bind(DECLARED, declared.into_iter().collect::<Vec<_>>()),
        )
        .await?;
    let counts: Vec<Count> = res.take(0)?;
    Ok(counts.first().map(|c| c.n).filter(|n| *n > 0))
}

/// One check's state: `{failures, finished}`.
enum Check {
    Running,
    Passed,
    Failed(u64),
}

fn check_state(entry: &Value) -> Check {
    let Value::Object(o) = entry else {
        // A shape this runner doesn't know: wait.
        return Check::Running;
    };
    let finished = matches!(o.get("finished"), Some(Value::Bool(true)));
    let failures = match o.get("failures") {
        Some(Value::Number(n)) => n.to_int().and_then(|n| u64::try_from(n).ok()),
        None => Some(0),
        _ => None,
    };
    match (finished, failures) {
        (false, _) => Check::Running,
        (true, Some(0)) => Check::Passed,
        (true, Some(n)) => Check::Failed(n),
        // A count that isn't a count: report it as a failure rather than wait or pass it.
        (true, None) => Check::Failed(u64::MAX),
    }
}

/// An index build, from `INFO FOR INDEX`'s `building`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Build {
    /// `ready`, or no build reported.
    Ready,
    /// Any other status: still building.
    Building,
    /// `error`, with the database's message if it gave one, or `aborted`: 4.0.1 withdraws that
    /// generation of the build and nothing resumes it.
    Failed(Option<String>),
}

fn index_state(info: &Value) -> Build {
    let Value::Object(o) = info else {
        return Build::Ready;
    };
    let Some(Value::Object(b)) = o.get("building") else {
        return Build::Ready;
    };
    match b.get("status") {
        Some(Value::String(s)) if s == "ready" => Build::Ready,
        Some(Value::String(s)) if s == "error" => Build::Failed(match b.get("error") {
            Some(Value::String(e)) => Some(e.clone()),
            _ => None,
        }),
        Some(Value::String(s)) if s == "aborted" => {
            Build::Failed(Some("the build was aborted".to_owned()))
        }
        _ => Build::Building,
    }
}

// ---------------------------------------------------------------------------------------------
// The schema the database holds
// ---------------------------------------------------------------------------------------------

/// The database's definitions, as `INFO FOR DB` and `INFO FOR TABLE` (for each table) give
/// them, in SurrealDB's normalised spelling ([`SchemaSnapshot::from_info`]). A table whose name
/// isn't a plain identifier, which no migration defines, is kept with its definition and no
/// table info: it is drift either way.
///
/// # Errors
///
/// [`MigrateError::Unavailable`] when a read fails.
pub async fn read_schema(conn: &Connection) -> Result<SchemaSnapshot, MigrateError> {
    let mut res = conn.run(Stmt::new("INFO FOR DB")).await?;
    let db: Value = res.take(0)?;
    let db = db.into_json_value();
    let names: Vec<String> = db
        .get("tables")
        .and_then(serde_json::Value::as_object)
        .map(|t| t.keys().filter(|n| ident(n).is_ok()).cloned().collect())
        .unwrap_or_default();
    let mut tables = Vec::with_capacity(names.len());
    if !names.is_empty() {
        let mut text = String::new();
        for n in &names {
            text.push_str("INFO FOR TABLE ");
            text.push_str(n);
            text.push_str("; INFO FOR TABLE ");
            text.push_str(n);
            text.push_str(" STRUCTURE;");
        }
        let mut res = conn.run_text(&text).await?;
        for (i, name) in names.into_iter().enumerate() {
            let info: Value = res.take(2 * i)?;
            let structure: Value = res.take(2 * i + 1)?;
            let mut info = info.into_json_value();
            mark_prepared_removals(&mut info, &structure.into_json_value());
            tables.push((name, info));
        }
    }
    Ok(SchemaSnapshot::from_info(&db, tables))
}

/// What `ALTER INDEX ... PREPARE REMOVE` adds to an index's definition here. 4.0.1's plain
/// `INFO FOR TABLE` doesn't show the flag, though the index then stops being maintained, so a
/// `UNIQUE` index no longer refuses a repeated value; only the `STRUCTURE` form shows it
/// (`prepare_remove: true`). The editor role can set it.
const PREPARED_REMOVAL: &str = " PREPARE REMOVE";

/// Appends [`PREPARED_REMOVAL`] to the definition, in `info` (plain `INFO FOR TABLE`), of each
/// index that `structure` (`INFO FOR TABLE ... STRUCTURE`) shows prepared for removal, so the
/// schema check sees it as a changed index.
fn mark_prepared_removals(info: &mut serde_json::Value, structure: &serde_json::Value) {
    let Some(indexes) = structure
        .get("indexes")
        .and_then(serde_json::Value::as_array)
    else {
        return;
    };
    for index in indexes {
        let prepared = index
            .get("prepare_remove")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let Some(name) = index.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !prepared {
            continue;
        }
        let definition = info
            .get_mut("indexes")
            .and_then(|i| i.get_mut(name))
            .and_then(|d| match d {
                serde_json::Value::String(s) => Some(s),
                _ => None,
            });
        match definition {
            Some(s) => s.push_str(PREPARED_REMOVAL),
            // Shown by one form and not the other: keep it, so it is drift either way.
            None => {
                if let Some(serde_json::Value::Object(map)) = info.get_mut("indexes") {
                    map.insert(
                        name.to_owned(),
                        serde_json::Value::String(format!("{name}{PREPARED_REMOVAL}")),
                    );
                }
            }
        }
    }
}

/// How the database's definitions differ from the ones this binary's schema version expects
/// ([`SchemaSnapshot::expected`]): empty when they match. `musterd` refuses to start on any
/// difference, and `muster doctor` reports them (docs/operations.md). The database's schema
/// version is checked first, by [`check_version`]: at another version every difference is
/// expected.
///
/// # Errors
///
/// [`MigrateError::Unavailable`] when a read fails.
pub async fn schema_drift(conn: &Connection) -> Result<Vec<SchemaDifference>, MigrateError> {
    let found = read_schema(conn).await?;
    Ok(SchemaSnapshot::expected().differences(&found))
}

// ---------------------------------------------------------------------------------------------
// The startup check of the schema version
// ---------------------------------------------------------------------------------------------

/// The database's schema isn't the one this binary serves: [`crate::SurrealStore::open`]
/// refuses it as the source of [`crate::StoreError::Unavailable`], so `musterd` exits before it
/// serves (exit 6 for a CLI that meets it), rather than failing request by request.
///
/// **This is fatal, not transient.** docs/operations.md and docs/versioning.md have `musterd`
/// exit 78 and stay down on it, as on a refused sign-in ([`super::SignInRejected`]); other
/// opening failures (no route to SurrealDB, a timeout) are retried with backoff. `open`
/// returns these as `StoreError::Unavailable`, so a caller that retries on that variant
/// would retry a wrong version forever. Tell them apart with [`WrongSchemaVersion::of`] on
/// `open`'s error, or call [`check_version`] first (see there).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WrongSchemaVersion {
    /// No migration is recorded: the database was never migrated.
    #[error("the database records no schema migration; this binary needs {binary:?}")]
    NotMigrated {
        /// The version this binary needs.
        binary: SchemaVersion,
    },
    /// The database is at an older version: its migration hasn't run.
    #[error("the database is at schema {database:?}, older than this binary's {binary:?}")]
    Older {
        /// The database's version.
        database: SchemaVersion,
        /// This binary's.
        binary: SchemaVersion,
    },
    /// The database is at a newer version: a newer `musterd` migrated it.
    #[error("the database is at schema {database:?}, newer than this binary's {binary:?}")]
    Newer {
        /// The database's version.
        database: SchemaVersion,
        /// This binary's.
        binary: SchemaVersion,
    },
    /// The records disagree with this binary's migrations: a gap, a renamed migration or a
    /// record that isn't a migration number.
    #[error("the database's schema records don't match this binary's migrations")]
    Records(#[source] MigrateError),
}

impl WrongSchemaVersion {
    /// The wrong schema version behind `e`, an error of [`crate::SurrealStore::open`] or
    /// [`crate::SurrealStore::from_connection`], or `None` for any other failure. Callers also
    /// check [`super::SignInRejected::of`] before retrying opening failures with backoff.
    #[must_use]
    pub fn of(e: &crate::StoreError) -> Option<&Self> {
        match e {
            crate::StoreError::Unavailable(source) => source.downcast_ref::<Self>(),
            _ => None,
        }
    }
}

/// Checks that the database records exactly this binary's migrations
/// ([`schema::MIGRATIONS`]), the newest being [`schema::latest`].
///
/// The answer has three parts, and `musterd`'s startup (roadmap D3) must keep them apart:
///
/// - `Err(_)`: the check couldn't be made (no connection, a timeout, a failed read). That is
///   **transient**: retry with backoff.
/// - `Ok(Err(WrongSchemaVersion))`: the database is at another version than this binary's. That
///   is **fatal**: exit 78 and stay down (docs/operations.md, docs/versioning.md); retrying
///   can't fix it, only `musterd admin migrate` or the right binary can.
/// - `Ok(Ok(()))`: the version is right.
///
/// [`crate::SurrealStore::open`] runs this check itself but reports both failures as
/// `StoreError::Unavailable`. So D3 either calls `check_version` on a connection first (then
/// builds the store with [`crate::SurrealStore::from_connection`]), or matches `open`'s error
/// with [`WrongSchemaVersion::of`].
///
/// The check has no time bound of its own (`open` bounds it): on a connection that lost its
/// server it waits for the SDK's reconnect, so a caller wraps it in a timeout.
///
/// # Errors
///
/// [`MigrateError::Unavailable`] when the read fails, else `Ok(Err(_))` with why the version
/// is refused.
pub async fn check_version(
    conn: &Connection,
) -> Result<Result<(), WrongSchemaVersion>, MigrateError> {
    let recorded = match applied(conn).await {
        Ok(r) => r,
        Err(e @ MigrateError::BadRecord) => return Ok(Err(WrongSchemaVersion::Records(e))),
        Err(e) => return Err(e),
    };
    Ok(version_verdict(&recorded, schema::MIGRATIONS))
}

/// The verdict on `recorded` for a binary carrying `migrations`.
fn version_verdict(
    recorded: &[AppliedMigration],
    migrations: &[Migration],
) -> Result<(), WrongSchemaVersion> {
    let binary = migrations
        .last()
        .map_or(SchemaVersion(0), Migration::version);
    match check_records(recorded, migrations) {
        Ok(()) => {}
        Err(MigrateError::DatabaseNewer { database, binary }) => {
            return Err(WrongSchemaVersion::Newer { database, binary });
        }
        Err(e) => return Err(WrongSchemaVersion::Records(e)),
    }
    match recorded.last() {
        None => Err(WrongSchemaVersion::NotMigrated { binary }),
        Some(m) if m.version < binary => Err(WrongSchemaVersion::Older {
            database: m.version,
            binary,
        }),
        Some(_) => Ok(()),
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
            let report = migrate_with(&conn, &[INIT], quick()).await.unwrap();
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
            assert_eq!(rewrite_state(&info, &Scope::Everything), Progress::Done);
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
            let mut future = schema::MIGRATIONS.to_vec();
            future.push(Migration::new(SchemaVersion(24), "0024_future", ""));
            let _ = migrate_with(&conn, &future, quick()).await.unwrap();
            let e = migrate(&conn).await.unwrap_err();
            assert!(
                matches!(
                    e,
                    MigrateError::DatabaseNewer {
                        database: SchemaVersion(24),
                        binary: SchemaVersion(23),
                    }
                ),
                "{e:?}"
            );
            // Nothing was applied or recorded on the way.
            assert_eq!(applied(&conn).await.unwrap().len(), 24);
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

    /// A field migrated while its table was empty, which 4.0.1 never lists as guaranteed, isn't
    /// waited for, and rows recorded later don't change that.
    #[test]
    fn a_migration_of_an_empty_table_is_not_waited_for() {
        run(|| async {
            let conn = conn().await;
            conn.run_text("DEFINE TABLE t SCHEMAFULL; DEFINE FIELD n ON t TYPE int;")
                .await
                .unwrap();
            // The table as it was before the request that names the migration.
            let before = definitions(&conn).await.unwrap();
            conn.run_text(
                "ALTER FIELD n ON t TYPE int MIGRATE EXISTING ROWS AS t_n USING $value \
                 FALLBACK 0;",
            )
            .await
            .unwrap();
            settle(&conn, SchemaVersion(2), &before, quick())
                .await
                .unwrap();
            conn.run_text("CREATE t:1 SET n = 1").await.unwrap();
            settle(&conn, SchemaVersion(2), &before, quick())
                .await
                .unwrap();
            let info = table_info(&conn, "t").await.unwrap().into_json_value();
            assert_eq!(info["migrations"]["guaranteed"], serde_json::json!([]));
        });
    }

    /// The same migration, defined while the table was empty, in an earlier request: rows
    /// recorded since never make 4.0.1 list it as guaranteed, and a later request that changes
    /// another field of the table isn't held up by it (K12's `0005_agents.surql` over an
    /// `agent` table that was empty when `0004_notices.surql` defined `inbox_read`).
    #[test]
    fn an_earlier_requests_migration_of_an_empty_table_is_not_waited_for() {
        run(|| async {
            let conn = conn().await;
            conn.run_text(
                "DEFINE TABLE t SCHEMAFULL; DEFINE FIELD k ON t TYPE 'a' | 'b'; \
                 DEFINE FIELD n ON t TYPE int DEFAULT 0 MIGRATE EXISTING ROWS AS t_n USING 0 \
                 FALLBACK 0;",
            )
            .await
            .unwrap();
            conn.run_text("CREATE t:1 SET k = 'a'; CREATE t:2 SET k = 'b';")
                .await
                .unwrap();
            let before = definitions(&conn).await.unwrap();
            conn.run_text("ALTER FIELD k ON t TYPE 'a' | 'b' | 'c';")
                .await
                .unwrap();
            settle(&conn, SchemaVersion(2), &before, quick())
                .await
                .unwrap();
            // Settled, `k` is guaranteed and `n` still isn't, though the table has rows.
            let mut res = conn.run_text("INFO FOR TABLE t").await.unwrap();
            let info: Value = res.take(0).unwrap();
            assert_eq!(rewrite_state(&info, &Scope::Everything), Progress::Done);
            let json = info.into_json_value();
            assert_eq!(json["migrations"]["guaranteed"], serde_json::json!(["k"]));
        });
    }

    /// GitHub #955: 4.0.1 withdraws every field's guarantee on a table when one of its fields
    /// changes, and checks only the field that changed. So when it finishes a request's named
    /// migration before the request's next `ALTER` of the table, as `0004_notices.surql` lets
    /// it on `subscription`, it never lists the migrated field as guaranteed again, and a
    /// runner that waits for that waits until it gives up.
    #[test]
    fn a_guarantee_a_later_statement_withdraws_is_not_waited_for() {
        run(|| async {
            let conn = conn().await;
            conn.run_text(
                "DEFINE TABLE t SCHEMAFULL; DEFINE FIELD k ON t TYPE 'a' | 'b'; \
                 DEFINE FIELD n ON t TYPE option<string>; \
                 CREATE t:1 SET k = 'a', n = 'x'; CREATE t:2 SET k = 'b', n = 'y';",
            )
            .await
            .unwrap();
            let guaranteed = async || {
                let info = table_info(&conn, "t").await.unwrap().into_json_value();
                info["migrations"]["guaranteed"].clone()
            };
            // One request's two statements, with the server's job done in between.
            let before = definitions(&conn).await.unwrap();
            conn.run_text(
                "ALTER FIELD n ON t TYPE string MIGRATE EXISTING ROWS AS t_n USING $value \
                 FALLBACK '';",
            )
            .await
            .unwrap();
            let deadline = tokio::time::Instant::now() + quick().settle_timeout;
            while !guaranteed()
                .await
                .as_array()
                .is_some_and(|fields| fields.contains(&serde_json::json!("n")))
            {
                assert!(tokio::time::Instant::now() < deadline, "n isn't guaranteed");
                tokio::time::sleep(quick().poll_every).await;
            }
            conn.run_text("ALTER FIELD k ON t TYPE 'a' | 'b' | 'c';")
                .await
                .unwrap();
            settle(&conn, SchemaVersion(2), &before, quick())
                .await
                .unwrap();
            assert_eq!(guaranteed().await, serde_json::json!(["k"]));
        });
    }

    /// 4.0.1 lists no `verification` for a named migration of a field beneath another, only the
    /// rewrite's `progress`, so that is waited for too.
    #[test]
    fn a_rewrite_with_no_verification_is_waited_for() {
        run(|| async {
            let conn = conn().await;
            conn.run_text(
                "DEFINE TABLE t SCHEMAFULL; DEFINE FIELD o ON t TYPE object; \
                 DEFINE FIELD o.n ON t TYPE int; \
                 INSERT INTO t array::map(array::range(0, 9000), |$n| { o: { n: $n } }) \
                 RETURN NONE;",
            )
            .await
            .unwrap();
            let before = definitions(&conn).await.unwrap();
            conn.run_text(
                "ALTER FIELD o.n ON t TYPE string MIGRATE EXISTING ROWS AS t_o_n \
                 USING <string> $value FALLBACK '';",
            )
            .await
            .unwrap();
            settle(&conn, SchemaVersion(2), &before, quick())
                .await
                .unwrap();
            let info = table_info(&conn, "t").await.unwrap().into_json_value();
            assert!(info["migrations"]["migrations"].is_array(), "{info}");
            assert!(info["migrations"]["progress"].is_null(), "{info}");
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
        // A rewrite whose field has no verification of its own (one beneath another field).
        let rewriting = Value::from_t(serde_json::json!({
            "migrations": {
                "guaranteed": [],
                "migrations": [{"field": "note", "generation": 3, "name": "note_trim"}],
                "progress": {"fallbacks": 0, "lap": 1, "rewritten": 0, "scanned": 0}
            }
        }));
        // Finished, and the guarantee withdrawn since (GitHub #955).
        let withdrawn = Value::from_t(serde_json::json!({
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
        assert_eq!(
            rewrite_state(&running, &Scope::Everything),
            Progress::Running
        );
        assert_eq!(
            rewrite_state(&rewriting, &Scope::Everything),
            Progress::Running
        );
        assert_eq!(
            rewrite_state(&withdrawn, &Scope::Everything),
            Progress::Done
        );
        assert_eq!(rewrite_state(&done, &Scope::Everything), Progress::Done);
        assert_eq!(rewrite_state(&none, &Scope::Everything), Progress::Done);
        // 4.0.1's shapes for checks that finished with rows that don't fit (tested on a real
        // server: a field redefined over a row it refuses, and a table made SCHEMAFULL over a
        // row with an undeclared key).
        let verified_badly = Value::from_t(serde_json::json!({
            "migrations": {
                "generation": 2, "guaranteed": [], "migrations": [],
                "verification": [{"failures": 1, "field": "a", "finished": true}]
            }
        }));
        let undeclared = Value::from_t(serde_json::json!({
            "migrations": {
                "generation": 2, "guaranteed": ["a"], "migrations": [],
                "undeclared": {"failures": 3, "finished": true}
            }
        }));
        let undeclared_running = Value::from_t(serde_json::json!({
            "migrations": {"guaranteed": [], "migrations": [],
                           "undeclared": {"failures": 0, "finished": false}}
        }));
        let verified_well = Value::from_t(serde_json::json!({
            "migrations": {"guaranteed": ["a"], "migrations": [],
                           "verification": [{"failures": 0, "field": "a", "finished": true}]}
        }));
        assert_eq!(
            rewrite_state(&verified_badly, &Scope::Everything),
            Progress::Failed {
                field: Some("a".to_owned()),
                failures: 1
            }
        );
        assert_eq!(
            rewrite_state(&undeclared, &Scope::Everything),
            Progress::Failed {
                field: None,
                failures: 3
            }
        );
        assert_eq!(
            rewrite_state(&undeclared_running, &Scope::Everything),
            Progress::Running
        );
        assert_eq!(
            rewrite_state(&verified_well, &Scope::Everything),
            Progress::Done
        );

        let building = Value::from_t(serde_json::json!({"building": {"status": "indexing"}}));
        let ready = Value::from_t(serde_json::json!({"building": {"status": "ready"}}));
        let failed = Value::from_t(serde_json::json!({
            "building": {"status": "error", "error": "Database index `x` already contains 1"}
        }));
        assert_eq!(index_state(&building), Build::Building);
        assert_eq!(index_state(&ready), Build::Ready);
        assert_eq!(
            index_state(&failed),
            Build::Failed(Some("Database index `x` already contains 1".to_owned()))
        );
    }

    /// A failed check that 4.0.1 keeps listing is the request's only if the request changed
    /// what it checks: the field's definition, or the table's definition or fields for the
    /// check for undeclared keys. The rest are from before, and the runner checks their rows
    /// again itself.
    #[test]
    fn a_failed_check_is_judged_only_when_the_request_changed_what_it_checks() {
        let info = Value::from_t(serde_json::json!({
            "migrations": {
                "guaranteed": [], "migrations": [],
                "verification": [
                    {"failures": 1, "field": "a", "finished": true},
                    {"failures": 2, "field": "b", "finished": true}
                ],
                "undeclared": {"failures": 3, "finished": true}
            }
        }));
        let def = |fields: &[(&str, &str)], table: &str| TableDefinition {
            table: table.to_owned(),
            fields: fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        };
        let before = def(&[("a", "TYPE int"), ("b", "TYPE int")], "SCHEMAFULL");
        let failed = |field: Option<&str>, failures| Progress::Failed {
            field: field.map(str::to_owned),
            failures,
        };

        // Nothing changed: all three are from before, to be checked again.
        let same = Scope::since(Some(&before), &before.clone());
        assert_eq!(
            rewrite_state(&info, &same),
            Progress::Recheck(vec![
                Stale::Field {
                    field: "a".to_owned(),
                    listed: 1
                },
                Stale::Field {
                    field: "b".to_owned(),
                    listed: 2
                },
                Stale::Undeclared,
            ])
        );

        // `b` was redefined: its failure is the request's, and the rest are still stale.
        let redefined = def(
            &[("a", "TYPE int"), ("b", "TYPE int ASSERT $value > 1")],
            "SCHEMAFULL",
        );
        assert_eq!(
            rewrite_state(&info, &Scope::since(Some(&before), &redefined)),
            failed(Some("b"), 2)
        );

        // A field added: the check for undeclared keys runs again, so its failure is the
        // request's (the fields are checked first, and they're unchanged).
        let added = def(
            &[("a", "TYPE int"), ("b", "TYPE int"), ("c", "TYPE int")],
            "SCHEMAFULL",
        );
        assert_eq!(
            rewrite_state(&info, &Scope::since(Some(&before), &added)),
            failed(None, 3)
        );

        // So is the table's own definition changing.
        let altered = def(
            &[("a", "TYPE int"), ("b", "TYPE int")],
            "SCHEMAFULL COMMENT 'x'",
        );
        assert_eq!(
            rewrite_state(&info, &Scope::since(Some(&before), &altered)),
            failed(None, 3)
        );

        // A table the request created has everything judged.
        assert_eq!(Scope::since(None, &before), Scope::Everything);
        assert_eq!(
            rewrite_state(&info, &Scope::since(None, &before)),
            failed(Some("a"), 1)
        );

        // A running check is waited on whatever the scope.
        let running = Value::from_t(serde_json::json!({
            "migrations": {"guaranteed": [], "migrations": [],
                           "verification": [{"failures": 0, "field": "a", "finished": false}]}
        }));
        assert_eq!(rewrite_state(&running, &same), Progress::Running);
        // And a stale failure is checked only once nothing is running.
        let stale_and_running = Value::from_t(serde_json::json!({
            "migrations": {"guaranteed": [], "migrations": [],
                           "verification": [{"failures": 1, "field": "a", "finished": true},
                                            {"failures": 0, "field": "b", "finished": false}]}
        }));
        assert_eq!(rewrite_state(&stale_and_running, &same), Progress::Running);
    }

    /// The runner's own check of a field is 4.0.1's verification as a query: the type, with
    /// `object` the empty shape where a `SCHEMAFULL` table admits no other key, and an
    /// `ASSERT` that reads only `$value`; anything else it refuses to write.
    #[test]
    fn a_field_test_is_written_only_when_it_is_the_whole_test() {
        let schemafull = TableDefinition {
            table: "DEFINE TABLE t TYPE NORMAL SCHEMAFULL PERMISSIONS NONE".to_owned(),
            fields: BTreeMap::new(),
        };
        let schemaless = TableDefinition {
            table: "DEFINE TABLE t TYPE ANY SCHEMALESS PERMISSIONS NONE".to_owned(),
            fields: BTreeMap::new(),
        };
        let info = |fields: serde_json::Value| Value::from_t(serde_json::json!({"fields": fields}));
        let one = info(serde_json::json!([
            {"name": "n", "kind": "int", "assert": "$value > 5"},
            {"name": "o", "kind": "option<object | 'object'>"},
            {"name": "f", "kind": "object", "flexible": true},
            {"name": "u"},
            {"name": "p", "kind": "object"},
            {"name": "p.q", "kind": "int"},
            {"name": "r", "kind": "int", "assert": "$value > $this.n"},
        ]));
        let test = |field, table| FieldTest::of(&one, field, table);
        assert_eq!(
            test("n", &schemafull),
            Ok(Some(FieldTest {
                kind: "int".to_owned(),
                assert: Some("$value > 5".to_owned())
            }))
        );
        // `object` is the empty shape on a SCHEMAFULL table, but not inside a string, not
        // for a FLEXIBLE field, and not on a SCHEMALESS table.
        assert_eq!(
            test("o", &schemafull).unwrap().unwrap().kind,
            "option<{} | 'object'>"
        );
        assert_eq!(
            test("o", &schemaless).unwrap().unwrap().kind,
            "option<object | 'object'>"
        );
        assert_eq!(test("f", &schemafull).unwrap().unwrap().kind, "object");
        // No type, or no definition: nothing to check.
        assert_eq!(test("u", &schemafull), Ok(None));
        assert_eq!(test("gone", &schemafull), Ok(None));
        // What the query can't test as 4.0.1 does is refused, not passed.
        assert_eq!(test("p", &schemafull), Err("it has definitions beneath it"));
        assert_eq!(
            test("r", &schemafull),
            Err("its ASSERT reads more than $value")
        );
        assert!(!reads_more_than_value("$value > 5 AND $value < 10"));
        assert!(reads_more_than_value("$value > $other"));
        assert!(reads_more_than_value("$values > 1"));
        assert_eq!(empty_objects("array<object>"), "array<{}>");
        assert_eq!(
            empty_objects("objects | \"object\""),
            "objects | \"object\""
        );
    }

    /// A migration that leaves rows its new definition refuses fails at once with how many,
    /// rather than waiting out the settle timeout and calling it unfinished (S1's audit).
    #[test]
    fn rows_that_dont_fit_a_new_definition_fail_the_migration_at_once() {
        const TIGHTEN: Migration = Migration::new(
            SchemaVersion(3),
            "0003_tighten",
            "DEFINE FIELD OVERWRITE n ON extra TYPE int ASSERT $value > 5;\n",
        );
        run(|| async {
            let conn = conn().await;
            // Rows with n = 1 and n = 22: one of them doesn't fit `> 5`.
            let _ = migrate_with(&conn, &[INIT, EXTRA], quick()).await.unwrap();
            let started = tokio::time::Instant::now();
            let e = migrate_with(&conn, &[INIT, EXTRA, TIGHTEN], MigrateOptions::default())
                .await
                .unwrap_err();
            assert!(
                started.elapsed() < MigrateOptions::default().settle_timeout,
                "it didn't wait"
            );
            assert!(
                matches!(
                    &e,
                    MigrateError::RowsDoNotFit { version: SchemaVersion(3), table, field: Some(f), failures: 1 }
                        if table == "extra" && f == "n"
                ),
                "{e:?}"
            );
            assert_eq!(
                applied(&conn).await.unwrap().len(),
                2,
                "0003 isn't recorded"
            );
        });
    }

    /// An index build that ends in `error`, here a `UNIQUE` index over a repeated value built
    /// `CONCURRENTLY`, fails the migration at once (review N13).
    #[test]
    fn an_index_build_that_fails_fails_the_migration_at_once() {
        const UNIQUE: Migration = Migration::new(
            SchemaVersion(3),
            "0003_unique",
            "UPSERT extra:c SET n = 22;\n\
             DEFINE INDEX IF NOT EXISTS extra_n_unique ON extra FIELDS n UNIQUE CONCURRENTLY;\n",
        );
        run(|| async {
            let conn = conn().await;
            let _ = migrate_with(&conn, &[INIT, EXTRA], quick()).await.unwrap();
            let started = tokio::time::Instant::now();
            let e = migrate_with(&conn, &[INIT, EXTRA, UNIQUE], MigrateOptions::default())
                .await
                .unwrap_err();
            assert!(
                started.elapsed() < MigrateOptions::default().settle_timeout,
                "it didn't wait"
            );
            assert!(
                matches!(
                    &e,
                    MigrateError::IndexBuildFailed { version: SchemaVersion(3), table, index }
                        if table == "extra" && index == "extra_n_unique"
                ),
                "{e:?}"
            );
            assert_eq!(
                applied(&conn).await.unwrap().len(),
                2,
                "0003 isn't recorded"
            );
        });
    }

    /// A run killed part way leaves its index build running in the server. The next run waits
    /// for it before its first request (GitHub #749): on a starved machine the build's commits
    /// can beat a `REMOVE INDEX` of the same index at every one of 4.0.1's ten tries. With no
    /// time to wait, it stops before it changes anything.
    #[test]
    fn a_build_an_earlier_run_left_running_is_waited_for_before_anything_runs() {
        const REBUILD: Migration = Migration::new(
            SchemaVersion(3),
            "0003_rebuild",
            "DEFINE TABLE IF NOT EXISTS rebuilt SCHEMAFULL;\n\
             REMOVE INDEX IF EXISTS extra_n ON extra;\n\
             DEFINE INDEX OVERWRITE extra_n ON extra FIELDS n CONCURRENTLY;\n",
        );
        run(|| async {
            let conn = conn().await;
            let _ = migrate_with(&conn, &[INIT, EXTRA], quick()).await.unwrap();
            let _ = conn
                .run_text(
                    "INSERT INTO extra array::map(array::range(100, 9100), |$n| { n: $n }) RETURN NONE",
                )
                .await
                .unwrap();
            // The first run, killed once its request had applied.
            let _ = conn.run_text(REBUILD.requests()[0]).await.unwrap();
            let _ = conn.run_text("REMOVE TABLE rebuilt").await.unwrap();
            let no_wait = MigrateOptions {
                settle_timeout: Duration::ZERO,
                ..quick()
            };
            let e = migrate_with(&conn, &[INIT, EXTRA, REBUILD], no_wait)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &e,
                    MigrateError::Unfinished { version: SchemaVersion(3), table } if table == "extra"
                ),
                "{e:?}"
            );
            assert!(
                !table_definitions(&conn)
                    .await
                    .unwrap()
                    .contains_key("rebuilt"),
                "nothing of the migration ran"
            );
            let report = migrate_with(&conn, &[INIT, EXTRA, REBUILD], quick())
                .await
                .unwrap();
            assert_eq!(report.applied, [SchemaVersion(3)]);
        });
    }

    /// The same for the rows a named `ALTER FIELD ... MIGRATE` is still rewriting.
    #[test]
    fn a_row_rewrite_an_earlier_run_left_running_is_waited_for_before_anything_runs() {
        const NEXT: Migration = Migration::new(
            SchemaVersion(3),
            "0003_next",
            "DEFINE TABLE IF NOT EXISTS next SCHEMAFULL;\n",
        );
        run(|| async {
            let conn = conn().await;
            let _ = migrate_with(&conn, &[INIT, EXTRA], quick()).await.unwrap();
            let _ = conn
                .run_text(
                    "INSERT INTO extra array::map(array::range(100, 9100), |$n| { n: $n }) RETURN NONE",
                )
                .await
                .unwrap();
            // The first run, killed once the request that starts the rewrite had applied.
            for request in &TO_TEXT.requests()[..2] {
                let _ = conn.run_text(request).await.unwrap();
            }
            let no_wait = MigrateOptions {
                settle_timeout: Duration::ZERO,
                ..quick()
            };
            let e = migrate_with(&conn, &[INIT, EXTRA, NEXT], no_wait)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    &e,
                    MigrateError::Unfinished { version: SchemaVersion(3), table } if table == "extra"
                ),
                "{e:?}"
            );
            assert!(
                !table_definitions(&conn).await.unwrap().contains_key("next"),
                "nothing of the migration ran"
            );
            let report = migrate_with(&conn, &[INIT, EXTRA, NEXT], quick())
                .await
                .unwrap();
            assert_eq!(report.applied, [SchemaVersion(3)]);
        });
    }

    #[test]
    fn an_index_build_is_waited_for_until_it_is_over() {
        let state = |status: &str| {
            index_state(&Value::from_t(
                serde_json::json!({ "building": { "status": status } }),
            ))
        };
        for status in ["started", "cleaning", "indexing"] {
            assert_eq!(state(status), Build::Building, "{status}");
        }
        assert_eq!(state("ready"), Build::Ready);
        assert_eq!(state("error"), Build::Failed(None));
        assert!(matches!(state("aborted"), Build::Failed(Some(_))));
    }

    /// A build an earlier run left failed isn't waited for, and doesn't stop the next run, whose
    /// first request removes it and builds it again.
    #[test]
    fn a_build_an_earlier_run_left_failed_does_not_stop_the_next() {
        const UNIQUE: Migration = Migration::new(
            SchemaVersion(3),
            "0003_unique",
            "REMOVE INDEX IF EXISTS extra_n_unique ON extra;\n\
             DEFINE INDEX OVERWRITE extra_n_unique ON extra FIELDS n UNIQUE CONCURRENTLY;\n",
        );
        run(|| async {
            let conn = conn().await;
            let _ = migrate_with(&conn, &[INIT, EXTRA], quick()).await.unwrap();
            let _ = conn.run_text("UPSERT extra:c SET n = 22").await.unwrap();
            let e = migrate_with(&conn, &[INIT, EXTRA, UNIQUE], quick())
                .await
                .unwrap_err();
            assert!(matches!(e, MigrateError::IndexBuildFailed { .. }), "{e:?}");
            let _ = conn.run_text("DELETE extra:c").await.unwrap();
            let report = migrate_with(&conn, &[INIT, EXTRA, UNIQUE], quick())
                .await
                .unwrap();
            assert_eq!(report.applied, [SchemaVersion(3)]);
        });
    }

    fn recorded(versions: &[u32]) -> Vec<AppliedMigration> {
        versions
            .iter()
            .map(|&v| AppliedMigration {
                version: SchemaVersion(v),
                name: [INIT, EXTRA, TO_TEXT]
                    .get(usize::try_from(v).unwrap() - 1)
                    .map_or("0009_future", |m| m.name())
                    .to_owned(),
                applied_at: Timestamp::UNIX_EPOCH,
            })
            .collect()
    }

    /// The startup check's verdict: only exactly this binary's migrations pass.
    #[test]
    fn only_the_binarys_own_version_passes_the_startup_check() {
        let binary = [INIT, EXTRA];
        assert!(version_verdict(&recorded(&[1, 2]), &binary).is_ok());
        assert!(matches!(
            version_verdict(&recorded(&[]), &binary),
            Err(WrongSchemaVersion::NotMigrated {
                binary: SchemaVersion(2)
            })
        ));
        assert!(matches!(
            version_verdict(&recorded(&[1]), &binary),
            Err(WrongSchemaVersion::Older {
                database: SchemaVersion(1),
                binary: SchemaVersion(2)
            })
        ));
        assert!(matches!(
            version_verdict(&recorded(&[1, 2, 3]), &binary),
            Err(WrongSchemaVersion::Newer {
                database: SchemaVersion(3),
                binary: SchemaVersion(2)
            })
        ));
        assert!(matches!(
            version_verdict(&recorded(&[1, 3]), &binary),
            Err(WrongSchemaVersion::Records(MigrateError::Gap {
                missing: SchemaVersion(2)
            }))
        ));
        let mut renamed = recorded(&[1, 2]);
        renamed[1].name = "0002_other".to_owned();
        assert!(matches!(
            version_verdict(&renamed, &binary),
            Err(WrongSchemaVersion::Records(
                MigrateError::NameMismatch { .. }
            ))
        ));
    }

    /// The build that brought `0022_note_source` shows the text of `outside` notes, and carries
    /// nothing later: its startup check refuses a database that has had `0023_outside_withheld`,
    /// though that one changes no definition.
    #[test]
    fn the_build_that_shows_outside_text_refuses_a_database_that_withheld_it() {
        run(|| async {
            let conn = conn().await;
            let (shows, withholds) = (&schema::MIGRATIONS[..22], &schema::MIGRATIONS[..23]);
            let _ = migrate_with(&conn, shows, quick()).await.unwrap();
            let before = applied(&conn).await.unwrap();
            assert!(version_verdict(&before, shows).is_ok());
            let _ = migrate_with(&conn, withholds, quick()).await.unwrap();
            let after = applied(&conn).await.unwrap();
            assert_eq!(after.last().unwrap().name, "0023_outside_withheld");
            assert!(matches!(
                version_verdict(&after, shows),
                Err(WrongSchemaVersion::Newer {
                    database: SchemaVersion(23),
                    binary: SchemaVersion(22)
                })
            ));
        });
    }

    /// The golden of the definitions the binary expects is what its migrations define, read
    /// back from the embedded engine too, byte for byte as its writer, the server test in
    /// `tests/server.rs`, writes it.
    #[test]
    fn the_expected_schema_is_what_the_migrations_define() {
        run(|| async {
            let conn = conn().await;
            let _ = migrate(&conn).await.unwrap();
            let found = read_schema(&conn).await.unwrap();
            let text = serde_json::to_string_pretty(&found).unwrap() + "\n";
            assert_eq!(
                schema::EXPECTED,
                text,
                "schema/expected.json is stale: rewrite it with \
                 MUSTER_UPDATE_GOLDENS=1 cargo test -p muster-store --all-features --test server"
            );
            assert_eq!(SchemaSnapshot::expected(), &found);
            assert_eq!(schema_drift(&conn).await.unwrap(), []);
            // Every table the schema defines is in it, with its fields, and the guards.
            assert_eq!(SchemaSnapshot::expected().table_names().count(), 19);
        });
    }

    /// The check sees a definition added, removed or changed, as the editor role could, in
    /// each kind it compares, and reports each as one difference.
    #[test]
    fn the_schema_check_sees_drift() {
        use crate::schema::{Change, DefinitionKind};
        run(|| async {
            for (statement, kind, table, name, change) in [
                (
                    "DEFINE FIELD sneaky ON task TYPE option<string>",
                    DefinitionKind::Field,
                    Some("task"),
                    "sneaky",
                    "extra",
                ),
                (
                    "REMOVE INDEX task_status ON task",
                    DefinitionKind::Index,
                    Some("task"),
                    "task_status",
                    "missing",
                ),
                (
                    "REMOVE EVENT append_only ON event",
                    DefinitionKind::Event,
                    Some("event"),
                    "append_only",
                    "missing",
                ),
                (
                    "DEFINE TABLE OVERWRITE agent SCHEMALESS",
                    DefinitionKind::Table,
                    None,
                    "agent",
                    "changed",
                ),
                (
                    "DEFINE TABLE editor_made SCHEMALESS",
                    DefinitionKind::Table,
                    None,
                    "editor_made",
                    "extra",
                ),
                (
                    "ALTER FIELD title ON task DROP ASSERT",
                    DefinitionKind::Field,
                    Some("task"),
                    "title",
                    "changed",
                ),
                (
                    "DEFINE FUNCTION fn::editor_fn() { RETURN 1 }",
                    DefinitionKind::Function,
                    None,
                    "editor_fn",
                    "extra",
                ),
                (
                    "DEFINE PARAM $editor_param VALUE 1",
                    DefinitionKind::Param,
                    None,
                    "editor_param",
                    "extra",
                ),
                (
                    "DEFINE ANALYZER OVERWRITE words TOKENIZERS blank",
                    DefinitionKind::Analyzer,
                    None,
                    "words",
                    "changed",
                ),
            ] {
                let conn = conn().await;
                let _ = migrate(&conn).await.unwrap();
                assert_eq!(schema_drift(&conn).await.unwrap(), [], "clean first");
                conn.run_text(statement).await.unwrap();
                let drift = schema_drift(&conn).await.unwrap();
                assert_eq!(drift.len(), 1, "{statement}: {drift:#?}");
                let d = &drift[0];
                assert_eq!(d.kind, kind, "{statement}");
                assert_eq!(d.table.as_deref(), table, "{statement}");
                assert!(d.name.contains(name), "{statement}: {}", d.name);
                let got = match d.change {
                    Change::Missing { .. } => "missing",
                    Change::Extra { .. } => "extra",
                    Change::Changed { .. } => "changed",
                };
                assert_eq!(got, change, "{statement}: {d}");
            }
        });
    }
}
