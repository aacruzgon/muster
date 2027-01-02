//! The schema migrations this binary carries: the numbered SurrealQL files under
//! `schema/migrations/`, compiled in (docs/versioning.md, "Schema migrations").
//! [`crate::migrate::migrate`] applies the ones a database lacks.

use core::fmt;
use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::SchemaVersion;

/// A line that ends one request of a migration file and starts the next. 4.0.1 refuses some
/// definitions in the request that runs a migration, such as a `DEFINE INDEX` on a field a
/// named `ALTER FIELD ... MIGRATE` just changed, so such a file sends them in a later request
/// (docs/versioning.md). The line must be exactly this, apart from surrounding spaces.
pub const NEXT_REQUEST: &str = "-- muster: next request";

/// One numbered migration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migration {
    version: SchemaVersion,
    name: &'static str,
    text: &'static str,
}

impl Migration {
    /// A migration: its number, its name (the file's, without `.surql`, such as
    /// `0001_init`) and its SurrealQL.
    pub const fn new(version: SchemaVersion, name: &'static str, text: &'static str) -> Self {
        Self {
            version,
            name,
            text,
        }
    }

    /// Its number: the schema version once it is applied.
    pub const fn version(&self) -> SchemaVersion {
        self.version
    }

    /// Its name, as `schema_migration` records it.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Its SurrealQL, whole.
    pub const fn text(&self) -> &'static str {
        self.text
    }

    /// The requests the file is sent as, in order: the text between [`NEXT_REQUEST`] lines,
    /// leaving out any part with no statement in it (only blank lines and `--` comments).
    pub fn requests(&self) -> Vec<&'static str> {
        split_requests(self.text)
    }
}

/// Splits `text` at [`NEXT_REQUEST`] lines, keeping the parts that hold a statement.
pub(crate) fn split_requests(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.trim() == NEXT_REQUEST {
            parts.push(&text[start..at]);
            start = at + line.len();
        }
        at += line.len();
    }
    parts.push(&text[start..]);
    parts.into_iter().filter(|p| has_statement(p)).collect()
}

/// Whether a part of a file holds anything but blank lines and `--` comments.
fn has_statement(part: &str) -> bool {
    part.lines().any(|l| {
        let l = l.trim();
        !l.is_empty() && !l.starts_with("--")
    })
}

/// Every migration this binary carries, in order, numbered from 1 with no gap.
pub const MIGRATIONS: &[Migration] = &[
    Migration::new(
        SchemaVersion(1),
        "0001_init",
        include_str!("../../../schema/migrations/0001_init.surql"),
    ),
    Migration::new(
        SchemaVersion(2),
        "0002_task_status_first",
        include_str!("../../../schema/migrations/0002_task_status_first.surql"),
    ),
    Migration::new(
        SchemaVersion(3),
        "0003_event_archive",
        include_str!("../../../schema/migrations/0003_event_archive.surql"),
    ),
    Migration::new(
        SchemaVersion(4),
        "0004_notices",
        include_str!("../../../schema/migrations/0004_notices.surql"),
    ),
    Migration::new(
        SchemaVersion(5),
        "0005_agents",
        include_str!("../../../schema/migrations/0005_agents.surql"),
    ),
    Migration::new(
        SchemaVersion(6),
        "0006_agy",
        include_str!("../../../schema/migrations/0006_agy.surql"),
    ),
    Migration::new(
        SchemaVersion(7),
        "0007_machines",
        include_str!("../../../schema/migrations/0007_machines.surql"),
    ),
    Migration::new(
        SchemaVersion(8),
        "0008_task_status_order",
        include_str!("../../../schema/migrations/0008_task_status_order.surql"),
    ),
    Migration::new(
        SchemaVersion(9),
        "0009_stopwords",
        include_str!("../../../schema/migrations/0009_stopwords.surql"),
    ),
    Migration::new(
        SchemaVersion(10),
        "0010_search_long_text",
        include_str!("../../../schema/migrations/0010_search_long_text.surql"),
    ),
    Migration::new(
        SchemaVersion(11),
        "0011_background_change",
        include_str!("../../../schema/migrations/0011_background_change.surql"),
    ),
    Migration::new(
        SchemaVersion(12),
        "0012_procedures",
        include_str!("../../../schema/migrations/0012_procedures.surql"),
    ),
    Migration::new(
        SchemaVersion(13),
        "0013_task_serves",
        include_str!("../../../schema/migrations/0013_task_serves.surql"),
    ),
    Migration::new(
        SchemaVersion(14),
        "0014_search_index_cap",
        include_str!("../../../schema/migrations/0014_search_index_cap.surql"),
    ),
    Migration::new(
        SchemaVersion(15),
        "0015_notice_detail",
        include_str!("../../../schema/migrations/0015_notice_detail.surql"),
    ),
    Migration::new(
        SchemaVersion(16),
        "0016_claim_lease",
        include_str!("../../../schema/migrations/0016_claim_lease.surql"),
    ),
    Migration::new(
        SchemaVersion(17),
        "0017_background_by_time",
        include_str!("../../../schema/migrations/0017_background_by_time.surql"),
    ),
    Migration::new(
        SchemaVersion(18),
        "0018_task_created_by",
        include_str!("../../../schema/migrations/0018_task_created_by.surql"),
    ),
    Migration::new(
        SchemaVersion(19),
        "0019_agent_orchestrator",
        include_str!("../../../schema/migrations/0019_agent_orchestrator.surql"),
    ),
    Migration::new(
        SchemaVersion(20),
        "0020_roadmap",
        include_str!("../../../schema/migrations/0020_roadmap.surql"),
    ),
    Migration::new(
        SchemaVersion(21),
        "0021_event_archive_later",
        include_str!("../../../schema/migrations/0021_event_archive_later.surql"),
    ),
    Migration::new(
        SchemaVersion(22),
        "0022_note_source",
        include_str!("../../../schema/migrations/0022_note_source.surql"),
    ),
    Migration::new(
        SchemaVersion(23),
        "0023_outside_withheld",
        include_str!("../../../schema/migrations/0023_outside_withheld.surql"),
    ),
];

/// The newest schema version this binary knows: a database at a newer one was migrated by a
/// newer `musterd`, and this one refuses it.
pub const fn latest() -> SchemaVersion {
    match MIGRATIONS.last() {
        Some(m) => m.version,
        None => SchemaVersion(0),
    }
}

// ---------------------------------------------------------------------------------------------
// The schema the binary expects
// ---------------------------------------------------------------------------------------------

/// The definitions [`latest`]'s schema holds, as SurrealDB 4.0.1 reads them back: the golden
/// file `schema/expected.json`, which one test writes by applying the migrations to a scratch
/// server (`MUSTER_UPDATE_GOLDENS=1 cargo test -p muster-store --all-features --test server`),
/// and which the embedded engine is checked against too. It is regenerated with each new
/// migration and ships in the binary (docs/versioning.md).
pub const EXPECTED: &str = include_str!("../../../schema/expected.json");

/// `INFO FOR DB`'s sections that aren't the schema: users are setup's (`define-users`), and
/// neither they nor access methods can be changed by the editor role (docs/security.md).
const NOT_SCHEMA_DB: [&str; 2] = ["users", "accesses"];
/// `INFO FOR TABLE`'s sections that aren't definitions: live queries, and the state of the
/// table's migrations.
const NOT_SCHEMA_TABLE: [&str; 2] = ["lives", "migrations"];

/// A database's definitions, as `INFO FOR DB` and `INFO FOR TABLE` give them: each statement in
/// SurrealDB's normalised spelling (`DEFINE FIELD actor ON event TYPE string PERMISSIONS FULL`,
/// `365d` read back as `1y`), by section and name. Comparing two of these compares what the
/// server stores, never the migration's own spelling, so two definitions that differ only in how
/// they were written are equal.
///
/// Every section is kept but users, access methods (`INFO FOR DB`), live queries and the
/// migrations' state (`INFO FOR TABLE`), so a kind of definition a later SurrealDB adds is
/// compared too.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaSnapshot {
    /// `INFO FOR DB`: section (`tables`, `analyzers`, `functions`, `params`, ...), then name,
    /// then the definition.
    database: BTreeMap<String, BTreeMap<String, String>>,
    /// `INFO FOR TABLE`, per table: section (`fields`, `indexes`, `events`, `tables`), then
    /// name, then the definition.
    tables: BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>,
}

/// What kind of definition differs: the `INFO` section it is in.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum DefinitionKind {
    /// A table (`INFO FOR DB`'s `tables`).
    Table,
    /// An analyzer.
    Analyzer,
    /// A function.
    Function,
    /// A param.
    Param,
    /// A field of a table (`INFO FOR TABLE`'s `fields`).
    Field,
    /// An index of a table.
    Index,
    /// An event of a table.
    Event,
    /// Another section of `INFO FOR DB`, or of `INFO FOR TABLE` when the difference names a
    /// table: its name, such as `sequences`.
    Other(String),
}

impl DefinitionKind {
    fn of(section: &str, in_table: bool) -> Self {
        match (in_table, section) {
            (false, "tables") => Self::Table,
            (false, "analyzers") => Self::Analyzer,
            (false, "functions") => Self::Function,
            (false, "params") => Self::Param,
            (true, "fields") => Self::Field,
            (true, "indexes") => Self::Index,
            (true, "events") => Self::Event,
            (_, other) => Self::Other(other.to_owned()),
        }
    }
}

impl fmt::Display for DefinitionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Table => "table",
            Self::Analyzer => "analyzer",
            Self::Function => "function",
            Self::Param => "param",
            Self::Field => "field",
            Self::Index => "index",
            Self::Event => "event",
            Self::Other(section) => section,
        })
    }
}

/// How one definition differs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Change {
    /// Expected and not in the database, such as a removed index or guard.
    Missing {
        /// The definition expected.
        expected: String,
    },
    /// In the database and not expected, such as a field the editor defined.
    Extra {
        /// The definition found.
        found: String,
    },
    /// In both, defined differently.
    Changed {
        /// The definition expected.
        expected: String,
        /// The definition found.
        found: String,
    },
}

/// One definition that differs between the schema the binary expects and the database's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDifference {
    /// Its kind.
    pub kind: DefinitionKind,
    /// The table it belongs to, for a field, index, event or other table section.
    pub table: Option<String>,
    /// Its name.
    pub name: String,
    /// How it differs.
    pub change: Change,
}

impl fmt::Display for SchemaDifference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ", self.kind)?;
        if let Some(table) = &self.table {
            write!(f, "{table}.")?;
        }
        write!(f, "{} ", self.name)?;
        match &self.change {
            Change::Missing { expected } => write!(f, "is missing (expected `{expected}`)"),
            Change::Extra { found } => write!(f, "is not expected (found `{found}`)"),
            Change::Changed { expected, found } => {
                write!(f, "differs (expected `{expected}`, found `{found}`)")
            }
        }
    }
}

/// The sections of an `INFO` object that hold definitions: every object-valued one not in
/// `skip`, with its string-valued entries.
fn sections(info: &serde_json::Value, skip: &[&str]) -> BTreeMap<String, BTreeMap<String, String>> {
    let Some(info) = info.as_object() else {
        return BTreeMap::new();
    };
    info.iter()
        .filter(|(name, _)| !skip.contains(&name.as_str()))
        .filter_map(|(name, section)| {
            let section = section.as_object()?;
            let defs = section
                .iter()
                .map(|(k, v)| {
                    let def = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                    (k.clone(), def)
                })
                .collect();
            Some((name.clone(), defs))
        })
        .collect()
}

/// Compares two section maps, adding a difference for each definition missing, extra or
/// changed.
fn compare(
    expected: &BTreeMap<String, BTreeMap<String, String>>,
    found: &BTreeMap<String, BTreeMap<String, String>>,
    table: Option<&str>,
    out: &mut Vec<SchemaDifference>,
) {
    let empty = BTreeMap::new();
    let names: std::collections::BTreeSet<&String> = expected.keys().chain(found.keys()).collect();
    for section in names {
        let want = expected.get(section).unwrap_or(&empty);
        let have = found.get(section).unwrap_or(&empty);
        let kind = DefinitionKind::of(section, table.is_some());
        let mut push = |name: &String, change| {
            out.push(SchemaDifference {
                kind: kind.clone(),
                table: table.map(str::to_owned),
                name: name.clone(),
                change,
            });
        };
        for (name, def) in want {
            match have.get(name) {
                None => push(
                    name,
                    Change::Missing {
                        expected: def.clone(),
                    },
                ),
                Some(other) if other != def => push(
                    name,
                    Change::Changed {
                        expected: def.clone(),
                        found: other.clone(),
                    },
                ),
                Some(_) => {}
            }
        }
        for (name, def) in have {
            if !want.contains_key(name) {
                push(name, Change::Extra { found: def.clone() });
            }
        }
    }
}

impl SchemaSnapshot {
    /// A snapshot from the JSON of `INFO FOR DB` and of `INFO FOR TABLE` for each table.
    pub fn from_info(
        database: &serde_json::Value,
        tables: impl IntoIterator<Item = (String, serde_json::Value)>,
    ) -> Self {
        Self {
            database: sections(database, &NOT_SCHEMA_DB),
            tables: tables
                .into_iter()
                .map(|(name, info)| (name, sections(&info, &NOT_SCHEMA_TABLE)))
                .collect(),
        }
    }

    /// The schema this binary's [`latest`] version holds: [`EXPECTED`], parsed once.
    ///
    /// # Panics
    ///
    /// If [`EXPECTED`] isn't a snapshot, which a test rules out before the binary is built.
    pub fn expected() -> &'static Self {
        static EXPECTED_SNAPSHOT: LazyLock<SchemaSnapshot> = LazyLock::new(|| {
            serde_json::from_str(EXPECTED).expect("schema/expected.json is a schema snapshot")
        });
        &EXPECTED_SNAPSHOT
    }

    /// The tables it defines.
    pub fn table_names(&self) -> impl Iterator<Item = &str> {
        self.database
            .get("tables")
            .into_iter()
            .flat_map(|t| t.keys().map(String::as_str))
    }

    /// How `found` differs from this snapshot, taken as the one expected: every definition
    /// missing, extra or changed, in the order of `INFO`'s sections and names. A table missing
    /// or extra is one difference, not one per field. Empty when they match.
    pub fn differences(&self, found: &Self) -> Vec<SchemaDifference> {
        let mut out = Vec::new();
        compare(&self.database, &found.database, None, &mut out);
        let empty = BTreeMap::new();
        let expected_tables = self.database.get("tables");
        let found_tables = found.database.get("tables");
        for table in self.table_names() {
            if found_tables.is_some_and(|t| t.contains_key(table))
                && expected_tables.is_some_and(|t| t.contains_key(table))
            {
                compare(
                    self.tables.get(table).unwrap_or(&empty),
                    found.tables.get(table).unwrap_or(&empty),
                    Some(table),
                    &mut out,
                );
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngSeed};

    use super::*;

    fn repo_root() -> &'static Path {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
    }

    #[test]
    fn every_file_on_disk_is_carried_in_order_with_its_name() {
        let dir = repo_root().join("schema/migrations");
        let mut files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| Path::new(n).extension().is_some_and(|e| e == "surql"))
            .collect();
        files.sort();
        assert_eq!(files.len(), MIGRATIONS.len(), "{files:?}");
        for (i, (file, m)) in files.iter().zip(MIGRATIONS).enumerate() {
            let n = u32::try_from(i + 1).unwrap();
            assert_eq!(m.version(), SchemaVersion(n));
            assert_eq!(format!("{}.surql", m.name()), *file);
            assert!(file.starts_with(&format!("{n:04}_")), "{file}");
            let on_disk = std::fs::read_to_string(dir.join(file)).unwrap();
            assert_eq!(on_disk, m.text(), "{file} differs from the compiled copy");
        }
        assert_eq!(latest(), SchemaVersion(23));
    }

    /// `0001_init.surql` is the data model's sketch, statement for statement, apart from the
    /// sketch's setup line, which names the namespace and the `STRICT` database: root runs it
    /// at setup, and the connection selects them instead.
    #[test]
    fn the_first_migration_is_the_data_models_sketch() {
        let doc = std::fs::read_to_string(repo_root().join("docs/data-model.md")).unwrap();
        let start = doc.find("```sql\n").unwrap() + "```sql\n".len();
        let end = start + doc[start..].find("```").unwrap();
        let sketch = &doc[start..end];
        // Comments, then the setup line, then the schema.
        let mut rest = sketch;
        let first = loop {
            let (line, after) = rest.split_once('\n').unwrap();
            rest = after;
            if !line.trim_start().starts_with("--") {
                break line;
            }
        };
        assert!(
            first.starts_with("DEFINE NAMESPACE IF NOT EXISTS muster;")
                && first.contains("DEFINE DATABASE IF NOT EXISTS main STRICT;"),
            "{first}"
        );
        let file = MIGRATIONS[0].text();
        let (header, body) = file.split_at(file.find("-- project:uwb").unwrap());
        assert_eq!(body.trim(), rest.trim());
        // The header above the sketch's part is comments only, so no statement escapes the
        // comparison.
        for line in header.lines() {
            let line = line.trim();
            assert!(line.is_empty() || line.starts_with("--"), "{line}");
        }
        // Every definition can run twice.
        for line in body.lines().filter(|l| l.starts_with("DEFINE")) {
            assert!(line.contains(" IF NOT EXISTS "), "{line}");
        }
        assert_eq!(MIGRATIONS[0].requests().len(), 1);
    }

    /// The stopwords the `words` analyzer drops (`0009_stopwords`) are the ones `SearchText`
    /// refuses text of only, and the store drops from a search: `muster_core::STOPWORDS`.
    #[test]
    fn the_analyzers_stopwords_are_muster_cores() {
        let file = MIGRATIONS[8].text();
        assert_eq!(MIGRATIONS[8].name(), "0009_stopwords");
        let start = file.find(r"/(?i)\b(?:").unwrap() + r"/(?i)\b(?:".len();
        let end = start + file[start..].find(r")\b/").unwrap();
        let listed: Vec<&str> = file[start..end].split('|').collect();
        assert_eq!(listed, muster_core::STOPWORDS);
        // Each index is built again in a request of its own, so the runner waits for one
        // before the next.
        let requests = MIGRATIONS[8].requests();
        assert_eq!(requests.len(), 3);
        for (request, index) in requests
            .iter()
            .zip(["task_title", "task_body", "note_text"])
        {
            assert_eq!(request.matches("DEFINE INDEX").count(), 1, "{request}");
            assert!(
                request.contains(&format!("REMOVE INDEX IF EXISTS {index} ON "))
                    && request.contains(&format!("DEFINE INDEX OVERWRITE {index} ON "))
                    && request.contains("FULLTEXT ANALYZER words BM25 CONCURRENTLY;"),
                "{request}"
            );
        }
    }

    /// `0010_search_long_text` redefines `fn::search_words` with 0009's two regexes, each
    /// wherever it uses it, so it drops the same punctuation and the same stopwords, and it
    /// touches no index: one request, which defines the function and nothing else.
    #[test]
    fn the_long_text_function_keeps_0009s_regexes_and_builds_nothing() {
        let regexes = |text: &str, from: &str| -> Vec<String> {
            text.match_indices(from)
                .map(|(at, _)| {
                    let rest = &text[at..];
                    rest[..=rest[1..].find('/').unwrap() + 1].to_owned()
                })
                .collect()
        };
        let old = MIGRATIONS[8].text();
        let new = MIGRATIONS[9].text();
        assert_eq!(MIGRATIONS[9].name(), "0010_search_long_text");
        let punctuation = regexes(old, "/[^");
        let stopwords = regexes(old, "/(?i)");
        assert_eq!(punctuation.len(), 1);
        assert_eq!(stopwords.len(), 1);
        assert_eq!(regexes(new, "/[^"), [punctuation[0].as_str(); 2]);
        assert_eq!(regexes(new, "/(?i)"), [stopwords[0].as_str(); 3]);
        let requests = MIGRATIONS[9].requests();
        assert_eq!(requests.len(), 1);
        let statements: Vec<&str> = requests[0]
            .lines()
            .filter(|l| !l.starts_with([' ', '-', '}']) && !l.is_empty())
            .collect();
        assert_eq!(
            statements,
            ["DEFINE FUNCTION OVERWRITE fn::search_words($text: string) -> string {"]
        );
    }

    /// `0014_search_index_cap` redefines `fn::search_words` with 0009's two replaces over the
    /// first `muster_core::INDEXED_CHARS` characters, and builds the body and note indexes
    /// again over the rows written before it, one request each.
    #[test]
    fn the_capped_function_keeps_0009s_replaces_and_muster_cores_cap() {
        let old = MIGRATIONS[8].text();
        let new = MIGRATIONS[13].text();
        assert_eq!(MIGRATIONS[13].name(), "0014_search_index_cap");
        let function = |file: &str| {
            let start = file.find("DEFINE FUNCTION").unwrap();
            let end = start + file[start..].find("\n};\n").unwrap();
            file[start..end].to_owned()
        };
        let cap = format!("string::slice($text, 0, {})", muster_core::INDEXED_CHARS);
        assert_eq!(
            function(new),
            function(old).replace("replace($text, ", &format!("replace({cap}, "))
        );
        let requests = MIGRATIONS[13].requests();
        assert_eq!(requests.len(), 2);
        for (request, index) in requests.iter().zip(["task_body", "note_text"]) {
            assert_eq!(request.matches("DEFINE INDEX").count(), 1, "{request}");
            assert!(
                request.contains(&format!("REMOVE INDEX IF EXISTS {index} ON "))
                    && request.contains(&format!("DEFINE INDEX OVERWRITE {index} ON "))
                    && request.contains("FULLTEXT ANALYZER words BM25 CONCURRENTLY;"),
                "{request}"
            );
        }
    }

    /// The first field, as its table and its path, that `request` defines or alters twice.
    fn field_changed_twice(request: &str) -> Option<(String, String)> {
        let code: Vec<&str> = request
            .lines()
            .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
            .flat_map(str::split_whitespace)
            .collect();
        let is = |word: Option<&&str>, keyword: &str| {
            word.is_some_and(|word| word.eq_ignore_ascii_case(keyword))
        };
        let mut seen = BTreeSet::new();
        for (at, word) in code.iter().enumerate() {
            let changes = is(Some(word), "DEFINE") || is(Some(word), "ALTER");
            if !changes || !is(code.get(at + 1), "FIELD") {
                continue;
            }
            // `[IF [NOT] EXISTS | OVERWRITE] <field> ON [TABLE] <table>`
            let mut rest = code[at + 2..].iter().skip_while(|word| {
                ["IF", "NOT", "EXISTS", "OVERWRITE"]
                    .iter()
                    .any(|keyword| word.eq_ignore_ascii_case(keyword))
            });
            let field = rest.next().expect("a field's name");
            assert!(is(rest.next(), "ON"), "no ON after field {field}");
            let table = rest
                .find(|word| !word.eq_ignore_ascii_case("TABLE"))
                .expect("a table's name")
                .trim_end_matches(';');
            let key = (table.to_owned(), (*field).to_owned());
            if !seen.insert(key.clone()) {
                return Some(key);
            }
        }
        None
    }

    /// 4.0.1 drops the check of the stored rows it queued for a field when the field is defined
    /// again before the check runs, and queues no new one if the type, `FLEXIBLE` and `ASSERT`
    /// are the same. The runner would then find nothing to wait for and record the migration
    /// over rows that don't fit, so no request changes one field twice (schema/README.md).
    #[test]
    fn no_request_of_a_migration_changes_a_field_twice() {
        for m in MIGRATIONS {
            for (i, request) in m.requests().into_iter().enumerate() {
                assert_eq!(
                    field_changed_twice(request),
                    None,
                    "{}, request {i}: put the second change after a next-request line",
                    m.name()
                );
            }
        }
        let n = Some(("t".to_owned(), "n".to_owned()));
        for twice in [
            "DEFINE FIELD OVERWRITE n ON t TYPE int ASSERT $value > 5;\n\
             DEFINE FIELD OVERWRITE n ON t TYPE int DEFAULT 9 ASSERT $value > 5;",
            "DEFINE FIELD IF NOT EXISTS n ON TABLE t; alter field n on t type int;",
        ] {
            assert_eq!(field_changed_twice(twice), n, "{twice}");
        }
        for once in [
            "DEFINE FIELD n ON t TYPE int; DEFINE FIELD n ON u TYPE int; DEFINE FIELD n.a ON t;",
            "DEFINE FIELD n ON t TYPE int;\n-- ALTER FIELD n ON t TYPE string;",
            "REMOVE FIELD IF EXISTS n ON t; DEFINE FIELD n ON t TYPE int;",
        ] {
            assert_eq!(field_changed_twice(once), None, "{once}");
        }
    }

    #[test]
    fn a_file_splits_at_its_request_lines() {
        let text = "DEFINE TABLE a;\n-- muster: next request\n  -- muster: next request  \n\
                    -- only a comment\n\n-- muster: next request\nDEFINE TABLE b;\nDEFINE TABLE c;";
        assert_eq!(
            split_requests(text),
            ["DEFINE TABLE a;\n", "DEFINE TABLE b;\nDEFINE TABLE c;"]
        );
        // A marker inside a line is not a break.
        assert_eq!(split_requests("A; -- muster: next request\nB;").len(), 1);
        assert_eq!(split_requests(""), [""; 0]);
        assert_eq!(split_requests("-- nothing\n\n"), [""; 0]);
    }

    fn statement() -> impl Strategy<Value = String> {
        "[A-Z]{1,6}( [a-z]{1,6}){0,3};"
    }

    proptest! {
        #![proptest_config(Config {
            rng_seed: RngSeed::Fixed(0x5_0001),
            ..Config::default()
        })]

        /// Parts joined with the break line, in any mix of statements, comments and blank
        /// lines, come back as the parts that hold a statement, in order, each with its
        /// statements intact.
        #[test]
        fn splitting_undoes_joining(
            parts in prop::collection::vec(
                prop::collection::vec(
                    prop_oneof![
                        statement(),
                        Just("-- a comment".to_owned()),
                        Just(String::new()),
                    ],
                    0..5,
                ),
                0..6,
            )
        ) {
            let texts: Vec<String> = parts.iter().map(|lines| lines.join("\n")).collect();
            let joined = texts.join(&format!("\n{NEXT_REQUEST}\n"));
            let want: Vec<Vec<&str>> = parts
                .iter()
                .map(|lines| {
                    lines
                        .iter()
                        .map(String::as_str)
                        .filter(|l| !l.is_empty() && !l.starts_with("--"))
                        .collect::<Vec<_>>()
                })
                .filter(|s| !s.is_empty())
                .collect();
            let got: Vec<Vec<&str>> = split_requests(&joined)
                .into_iter()
                .map(|p| {
                    p.lines()
                        .filter(|l| !l.is_empty() && !l.starts_with("--"))
                        .collect::<Vec<_>>()
                })
                .collect();
            prop_assert_eq!(got, want);
        }
    }
}
