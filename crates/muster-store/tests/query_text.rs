//! No schema statements in the store's queries (docs/security.md, "What the editor role lets
//! `musterd` do"; docs/testing.md). The editor role `musterd` signs in as can define, alter and
//! remove tables, fields, indexes, events and the rest, so this test reads every string literal
//! in `muster-store`'s source, which is where its query text lives, and fails on any that holds
//! `DEFINE`, `ALTER` or `REMOVE` as a SurrealQL statement, in any case. Only the migrations in
//! `schema/migrations/`, applied as `muster_admin`, may say them; they are files, not literals,
//! and the source names them only by path.
//!
//! Test code is left out (`#[cfg(test)]` items): its fixtures are migrations and setup, which
//! no `musterd` build carries.

use std::path::{Path, PathBuf};

/// The SurrealQL keywords that change the schema, each followed, in a statement, by what it
/// defines, alters or removes.
const VERBS: [&str; 3] = ["DEFINE", "ALTER", "REMOVE"];
const TARGETS: [&str; 21] = [
    "TABLE",
    "FIELD",
    "INDEX",
    "EVENT",
    "ANALYZER",
    "FUNCTION",
    "PARAM",
    "USER",
    "ACCESS",
    "DATABASE",
    "NAMESPACE",
    "SEQUENCE",
    "API",
    "BUCKET",
    "MODEL",
    "MODULE",
    "CONFIG",
    "TOKEN",
    "SCOPE",
    "TYPE",
    "OVERWRITE",
];

/// A string literal found in Rust source, with the line it starts on.
#[derive(Debug, PartialEq, Eq)]
struct Literal {
    line: usize,
    text: String,
}

/// What a scan of one file found: its string literals outside test code.
fn literals(source: &str) -> Vec<Literal> {
    let tokens = tokenize(source);
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::CfgTest => {
                i = skip_item(&tokens, i + 1);
            }
            Token::Str(line, text) => {
                out.push(Literal {
                    line: *line,
                    text: text.clone(),
                });
                i += 1;
            }
            _ => i += 1,
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// `#[cfg(test)]`.
    CfgTest,
    /// A string literal: the line it starts on, and its text (escapes left as written).
    Str(usize, String),
    Open,
    Close,
    Semi,
    /// Anything else that isn't space or a comment.
    Other,
}

/// Splits Rust source into the tokens [`literals`] needs: comments are dropped, string
/// literals (plain, raw, byte) kept whole, character literals told from lifetimes.
fn tokenize(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = Vec::new();
    let mut line = 1;
    let mut i = 0;
    let count_lines = |s: &[char]| s.iter().filter(|c| **c == '\n').count();
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            let start = i;
            while i < chars.len() {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            line += count_lines(&chars[start..i]);
        } else if let Some((len, text)) = string_at(&chars, i) {
            out.push(Token::Str(line, text));
            line += count_lines(&chars[i..i + len]);
            i += len;
        } else if c == '\'' {
            // A character literal ('x', '\n', '\'') or a lifetime ('a).
            if next == Some('\\') {
                // The quote, the backslash and the escaped character, then to the close.
                i += 3;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if chars.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
            }
            out.push(Token::Other);
        } else if c == '#' && source_at(&chars, i, "#[cfg(test)]") {
            out.push(Token::CfgTest);
            i += "#[cfg(test)]".len();
        } else if c == '{' {
            out.push(Token::Open);
            i += 1;
        } else if c == '}' {
            out.push(Token::Close);
            i += 1;
        } else if c == ';' {
            out.push(Token::Semi);
            i += 1;
        } else if c.is_alphanumeric() || c == '_' {
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Token::Other);
        } else {
            out.push(Token::Other);
            i += 1;
        }
    }
    out
}

fn source_at(chars: &[char], i: usize, s: &str) -> bool {
    s.chars()
        .enumerate()
        .all(|(k, c)| chars.get(i + k) == Some(&c))
}

/// A string literal starting at `i`: its length in chars and its text. Handles `"..."`,
/// `b"..."`, `r"..."`, `r#"..."#` and `br#"..."#`; an identifier that merely ends in `r` or
/// `b` never reaches here, since identifiers are consumed whole.
fn string_at(chars: &[char], i: usize) -> Option<(usize, String)> {
    let mut j = i;
    if chars.get(j) == Some(&'b') {
        j += 1;
    }
    let raw = chars.get(j) == Some(&'r');
    if raw {
        j += 1;
        let mut hashes = 0;
        while chars.get(j) == Some(&'#') {
            hashes += 1;
            j += 1;
        }
        if chars.get(j) != Some(&'"') {
            return None;
        }
        j += 1;
        let start = j;
        loop {
            if j >= chars.len() {
                return None;
            }
            if chars[j] == '"' && (0..hashes).all(|k| chars.get(j + 1 + k) == Some(&'#')) {
                let text: String = chars[start..j].iter().collect();
                return Some((j + 1 + hashes - i, text));
            }
            j += 1;
        }
    }
    if chars.get(j) != Some(&'"') {
        return None;
    }
    j += 1;
    let start = j;
    while j < chars.len() {
        match chars[j] {
            '\\' => j += 2,
            '"' => {
                let text: String = chars[start..j].iter().collect();
                return Some((j + 1 - i, text));
            }
            _ => j += 1,
        }
    }
    None
}

/// The index after the item that starts at `i`: further attributes, then everything to the
/// `;` that ends it or the `}` that closes its first `{`.
fn skip_item(tokens: &[Token], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < tokens.len() {
        match tokens[i] {
            Token::Open => depth += 1,
            Token::Close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            Token::Semi if depth == 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    i
}

/// The schema statements in `text`: each `DEFINE`, `ALTER` or `REMOVE`, in any case, that
/// stands as a word and is followed by what it changes.
fn schema_statements(text: &str) -> Vec<String> {
    let words: Vec<String> = text
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_uppercase)
        .collect();
    words
        .windows(2)
        .filter(|w| VERBS.contains(&w[0].as_str()) && TARGETS.contains(&w[1].as_str()))
        .map(|w| format!("{} {}", w[0], w[1]))
        .collect()
}

/// Every `.rs` file under `dir`.
fn sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(sources(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out.sort();
    out
}

/// What [`schema_statements`] finds in each literal of `source`, as `line: statement`.
fn findings(source: &str) -> Vec<String> {
    literals(source)
        .into_iter()
        .flat_map(|lit| {
            schema_statements(&lit.text)
                .into_iter()
                .map(move |s| format!("{}: {s}", lit.line))
        })
        .collect()
}

#[test]
fn no_query_text_in_the_store_defines_alters_or_removes_anything() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let files = sources(&src);
    assert!(files.len() >= 10, "{files:?}");
    let mut literals_seen = 0;
    let mut found = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file).unwrap();
        literals_seen += literals(&source).len();
        for f in findings(&source) {
            found.push(format!("{}:{f}", file.display()));
        }
    }
    // The scan saw the store's queries: `SELECT ... FROM schema_migration` is one of them.
    assert!(literals_seen > 50, "{literals_seen} literals");
    let all: String = files
        .iter()
        .map(|f| std::fs::read_to_string(f).unwrap())
        .flat_map(|s| literals(&s))
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        all.contains("FROM schema_migration"),
        "the queries were read"
    );
    assert!(
        found.is_empty(),
        "schema statements in the store's queries: {found:#?}"
    );
}

/// The control: a query that says `REMOVE TABLE`, in any case or spelling of a literal, is
/// caught; the same words in a comment, in test code or in prose that changes nothing, are
/// not.
#[test]
fn the_check_catches_a_schema_statement() {
    let caught = r##"
        const Q: &str = "REMOVE TABLE task";
        fn f() { run("define field sneaky ON task TYPE string"); }
        fn g() { run(r#"Alter
            Table project SCHEMALESS"#); }
        fn h() { run(format!("DEFINE INDEX {} ON task FIELDS a", name)); }
        fn i() { let c = '"'; let q = '\''; let s = "REMOVE EVENT append_only ON event"; }
        fn j<'a>(x: &'a str) { run(b"DEFINE   TABLE x"); }
    "##;
    assert_eq!(
        findings(caught),
        [
            "2: REMOVE TABLE",
            "3: DEFINE FIELD",
            "4: ALTER TABLE",
            "6: DEFINE INDEX",
            "7: REMOVE EVENT",
            "8: DEFINE TABLE",
        ]
    );
    let missed = r#"
        // REMOVE TABLE task, in a comment
        /* DEFINE FIELD x ON y, /* nested */ in a block */
        const E: &str = "the database records later migrations, defines nothing";
        const R: &str = "remove it from the table";
        #[cfg(test)]
        mod tests {
            const FIXTURE: &str = "DEFINE TABLE IF NOT EXISTS extra SCHEMAFULL;";
            fn inner() { if true { "REMOVE INDEX x ON y"; } }
        }
        #[cfg(test)]
        #[path = "x.rs"]
        mod x;
        const AFTER: &str = "SELECT * FROM task";
    "#;
    assert_eq!(findings(missed), Vec::<String>::new());
    assert_eq!(literals(missed).last().unwrap().text, "SELECT * FROM task");
}
