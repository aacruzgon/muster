//! The schema migrations this binary carries: the numbered SurrealQL files under
//! `schema/migrations/`, compiled in (docs/versioning.md, "Schema migrations").
//! [`crate::migrate::migrate`] applies the ones a database lacks.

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
pub const MIGRATIONS: &[Migration] = &[Migration::new(
    SchemaVersion(1),
    "0001_init",
    include_str!("../../../schema/migrations/0001_init.surql"),
)];

/// The newest schema version this binary knows: a database at a newer one was migrated by a
/// newer `musterd`, and this one refuses it.
pub const fn latest() -> SchemaVersion {
    match MIGRATIONS.last() {
        Some(m) => m.version,
        None => SchemaVersion(0),
    }
}

#[cfg(test)]
mod tests {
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
        assert_eq!(latest(), SchemaVersion(1));
    }

    /// `0001_init.surql` is the data model's sketch, statement for statement, apart from the
    /// sketch's first line, which names the namespace and database: the connection selects
    /// them instead.
    #[test]
    fn the_first_migration_is_the_data_models_sketch() {
        let doc = std::fs::read_to_string(repo_root().join("docs/data-model.md")).unwrap();
        let start = doc.find("```sql\n").unwrap() + "```sql\n".len();
        let end = start + doc[start..].find("```").unwrap();
        let sketch = &doc[start..end];
        let (first, rest) = sketch.split_once('\n').unwrap();
        assert!(
            first.starts_with("DEFINE NAMESPACE IF NOT EXISTS muster;"),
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
