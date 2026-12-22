//! The queries that find what breaks a table's definitions, written from the schema this
//! binary expects ([`muster_store::schema::EXPECTED`]): for each field, a condition that
//! holds for a record whose value doesn't fit the field's type or `ASSERT`.
//!
//! The condition never fails on a value of the wrong type, which a coercion would: it tests
//! the value's type before anything reads it. A nested field, such as `claim.token` or
//! `repos.*.by`, is judged only where what holds it has the right shape; the field above it
//! reports the rest.

use std::collections::BTreeMap;

use serde::Deserialize;

/// The integer kinds SurrealDB 4.0.1 stores, as `type::of` names them.
const INTEGERS: &str = "['int', 'u8', 'u16', 'u32', 'u64', 'i8', 'i16', 'i32']";

/// A table's checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableChecks {
    /// The table.
    pub(crate) name: String,
    /// Its fields, in name order.
    pub(crate) fields: Vec<FieldCheck>,
    /// For an edge table, the condition that holds for an edge that doesn't join two
    /// existing tasks.
    pub(crate) dangles: Option<String>,
}

/// One field's check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FieldCheck {
    /// The field, such as `claim.token`.
    pub(crate) name: String,
    /// Its type, and its `ASSERT` if it has one, as the schema spells them.
    pub(crate) definition: String,
    /// The condition that holds for a record that doesn't fit.
    pub(crate) fails: String,
}

/// A definition `verify` can't write a check for.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("verify can't check this definition: {0}")]
pub(crate) struct UnsupportedDefinition(pub(crate) String);

/// The parts of a schema snapshot that the checks are written from.
#[derive(Debug, Deserialize)]
struct Snapshot {
    database: Database,
    tables: BTreeMap<String, Table>,
}

#[derive(Debug, Deserialize)]
struct Database {
    tables: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct Table {
    fields: BTreeMap<String, String>,
}

/// Every table's checks, from a schema snapshot's JSON, in table order.
pub(crate) fn table_checks(snapshot: &str) -> Result<Vec<TableChecks>, UnsupportedDefinition> {
    let snapshot: Snapshot = serde_json::from_str(snapshot)
        .map_err(|error| UnsupportedDefinition(format!("the snapshot: {error}")))?;
    snapshot
        .database
        .tables
        .iter()
        .map(|(name, definition)| {
            let fields = snapshot.tables.get(name).map(|table| &table.fields);
            let fields = fields
                .into_iter()
                .flatten()
                .map(|(field, definition)| field_check(field, definition))
                .collect::<Result<_, _>>()?;
            let dangles = definition.contains(" TYPE RELATION ").then(dangling_edge);
            Ok(TableChecks {
                name: identifier(name)?.to_owned(),
                fields,
                dangles,
            })
        })
        .collect()
}

/// The condition for an edge whose `in` or `out` isn't a task that exists.
fn dangling_edge() -> String {
    let end = |name: &str| {
        format!(
            "(type::is_record(`{name}`) AND record::tb(`{name}`) = 'task' \
             AND record::exists(`{name}`))"
        )
    };
    format!("!({} AND {})", end("in"), end("out"))
}

/// `name` as an identifier: letters, digits and `_`, which every name in Muster's schema is.
fn identifier(name: &str) -> Result<&str, UnsupportedDefinition> {
    let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain {
        Ok(name)
    } else {
        Err(UnsupportedDefinition(format!("the name {name:?}")))
    }
}

/// A step of a field's path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// A key of an object.
    Key(String),
    /// Each element of an array or a set (`*`).
    Each,
}

/// A field definition's check. `definition` is the normalised `DEFINE FIELD` statement
/// SurrealDB reads back.
fn field_check(name: &str, definition: &str) -> Result<FieldCheck, UnsupportedDefinition> {
    let unsupported = || UnsupportedDefinition(definition.to_owned());
    let (_, rest) = definition.split_once(" TYPE ").ok_or_else(unsupported)?;
    let rest = rest
        .rsplit_once(" PERMISSIONS ")
        .map_or(rest, |(before, _)| before);
    let (clauses, assert) = match rest.split_once(" ASSERT ") {
        Some((clauses, assert)) => (clauses, Some(assert)),
        None => (rest, None),
    };
    let kind_end = [" FLEXIBLE", " DEFAULT ", " READONLY", " VALUE "]
        .iter()
        .filter_map(|clause| clauses.find(clause))
        .min()
        .unwrap_or(clauses.len());
    let (spelled, after) = clauses.split_at(kind_end);
    // What a `DEFAULT` or a `VALUE` fills is present in every record, `option` or not.
    let filled = after.contains(" DEFAULT ") || after.contains(" VALUE ");
    let mut kind = Kind::parse(spelled).ok_or_else(unsupported)?;
    if filled {
        kind = kind.required().ok_or_else(unsupported)?;
    }
    // The runner's rule: an `ASSERT` that reads only `$value` can be judged on its own.
    if assert.is_some_and(reads_more_than_value) {
        return Err(unsupported());
    }
    let steps = name
        .split('.')
        .map(|step| match step {
            "*" => Ok(Step::Each),
            key => identifier(key.trim_matches('`')).map(|key| Step::Key(key.to_owned())),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let Some((Step::Key(first), below)) = steps.split_first() else {
        return Err(unsupported());
    };
    let holds = path_holds(&format!("`{first}`"), below, 0, &|value| {
        value_holds(&kind, assert, value)
    });
    Ok(FieldCheck {
        name: name.to_owned(),
        definition: match assert {
            Some(assert) => format!("{spelled} ASSERT {assert}"),
            None => spelled.to_owned(),
        },
        fails: format!("!{holds}"),
    })
}

/// Whether `assert` names a parameter other than `$value`. A `$` in a string counts too,
/// which only refuses the definition.
fn reads_more_than_value(assert: &str) -> bool {
    assert.split('$').skip(1).any(|after| {
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        &after[..end] != "value"
    })
}

/// A parenthesised condition: every value at `steps` below `base` meets `holds`, where what
/// is above it has the shape the step needs.
fn path_holds(base: &str, steps: &[Step], depth: usize, holds: &dyn Fn(&str) -> String) -> String {
    match steps.split_first() {
        None => holds(base),
        Some((Step::Key(key), below)) => {
            let inner = path_holds(&format!("{base}.`{key}`"), below, depth, holds);
            format!("(!type::is_object({base}) OR {inner})")
        }
        Some((Step::Each, below)) => {
            let element = format!("$p{depth}");
            let inner = path_holds(&element, below, depth + 1, holds);
            format!(
                "(!(type::is_array({base}) OR type::is_set({base})) \
                 OR {base}.all(|{element}| {inner}))"
            )
        }
    }
}

/// A parenthesised condition: the value `x` fits `kind` and, if there is one, `assert`,
/// which an absent optional value need not meet.
fn value_holds(kind: &Kind, assert: Option<&str>, x: &str) -> String {
    let Some(assert) = assert else {
        return kind.holds(x, 0);
    };
    let asserted = |kind: &Kind| format!("({} AND (|$value| ({assert}))({x}))", kind.holds(x, 0));
    match kind.required() {
        Some(required) if required != *kind => {
            format!("({x} = NONE OR {})", asserted(&required))
        }
        _ => asserted(kind),
    }
}

/// A field's type, as far as Muster's schema uses `SurrealDB`'s.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    None,
    Literal(String),
    String,
    Datetime,
    Bytes,
    Object,
    Bool,
    /// `float`: a machine sample's load and pressures.
    Float,
    /// `int`, or an unsigned integer with its greatest value.
    Integer(Option<u64>),
    Record(String),
    Array(Box<Self>),
    Set(Box<Self>),
    /// `{ task: record<task>, round: int }`: an object of exactly these keys, of which only
    /// an optional one may be absent.
    Fields(Vec<(String, Self)>),
    Either(Vec<Self>),
}

impl Kind {
    /// Reads a type as SurrealDB spells it, such as `none | record<task>`.
    fn parse(text: &str) -> Option<Self> {
        let mut rest = text;
        let kind = Self::either(&mut rest)?;
        rest.trim().is_empty().then_some(kind)
    }

    fn either(rest: &mut &str) -> Option<Self> {
        let mut kinds = vec![Self::one(rest)?];
        while eat(rest, '|') {
            kinds.push(Self::one(rest)?);
        }
        Some(if kinds.len() == 1 {
            kinds.pop()?
        } else {
            Self::Either(kinds)
        })
    }

    fn one(rest: &mut &str) -> Option<Self> {
        *rest = rest.trim_start();
        if let Some(quoted) = rest.strip_prefix('\'') {
            let (literal, after) = quoted.split_once('\'')?;
            // An escaped quote would need unescaping, which no literal of Muster's has.
            if literal.contains('\\') {
                return None;
            }
            *rest = after;
            return Some(Self::Literal(literal.to_owned()));
        }
        if eat(rest, '{') {
            return Self::fields(rest);
        }
        let word = word(rest)?;
        Some(match word {
            "none" => Self::None,
            "string" => Self::String,
            "datetime" => Self::Datetime,
            "bytes" => Self::Bytes,
            "object" => Self::Object,
            "bool" => Self::Bool,
            "float" => Self::Float,
            "int" => Self::Integer(None),
            "u8" => Self::Integer(Some(u8::MAX.into())),
            "u16" => Self::Integer(Some(u16::MAX.into())),
            "u32" => Self::Integer(Some(u32::MAX.into())),
            "record" | "array" | "set" => {
                if !eat(rest, '<') {
                    return None;
                }
                let kind = if word == "record" {
                    *rest = rest.trim_start();
                    Self::Record(self::word(rest)?.to_owned())
                } else {
                    let element = Box::new(Self::either(rest)?);
                    if word == "array" {
                        Self::Array(element)
                    } else {
                        Self::Set(element)
                    }
                };
                if !eat(rest, '>') {
                    return None;
                }
                kind
            }
            _ => return None,
        })
    }

    /// The rest of an object's keys and their types, after its `{`.
    fn fields(rest: &mut &str) -> Option<Self> {
        let mut fields = Vec::new();
        loop {
            *rest = rest.trim_start();
            let key = word(rest)?.to_owned();
            if !eat(rest, ':') {
                return None;
            }
            fields.push((key, Self::either(rest)?));
            if !eat(rest, ',') {
                break;
            }
        }
        eat(rest, '}').then_some(Self::Fields(fields))
    }

    /// The kind without `none`: `None` if that is all it was.
    fn required(&self) -> Option<Self> {
        match self {
            Self::None => None,
            Self::Either(kinds) => {
                let mut kept: Vec<Self> = kinds.iter().filter_map(Self::required).collect();
                match kept.len() {
                    0 | 1 => kept.pop(),
                    _ => Some(Self::Either(kept)),
                }
            }
            other => Some(other.clone()),
        }
    }

    /// A condition that holds when the value `x` is of this kind. It reads `x` as anything
    /// but its own kind only after testing it. `depth` names the closures it nests.
    fn holds(&self, x: &str, depth: usize) -> String {
        match self {
            Self::None => format!("({x} = NONE)"),
            Self::Literal(literal) => format!("({x} = '{literal}')"),
            Self::String => format!("type::is_string({x})"),
            Self::Datetime => format!("type::is_datetime({x})"),
            Self::Bytes => format!("type::is_bytes({x})"),
            Self::Object => format!("type::is_object({x})"),
            Self::Bool => format!("type::is_bool({x})"),
            Self::Float => format!("type::is_float({x})"),
            Self::Integer(None) => format!("(type::of({x}) IN {INTEGERS})"),
            Self::Integer(Some(max)) => {
                format!("(type::of({x}) IN {INTEGERS} AND {x} >= 0 AND {x} <= {max})")
            }
            Self::Record(table) => {
                format!("(type::is_record({x}) AND record::tb({x}) = '{table}')")
            }
            Self::Array(element) => Self::all_hold("type::is_array", element, x, depth),
            Self::Set(element) => Self::all_hold("type::is_set", element, x, depth),
            Self::Fields(fields) => {
                let key = format!("$e{depth}");
                let names: Vec<String> = fields.iter().map(|(k, _)| format!("'{k}'")).collect();
                let mut all = vec![
                    format!("type::is_object({x})"),
                    format!(
                        "object::keys({x}).all(|{key}| {key} IN [{}])",
                        names.join(", ")
                    ),
                ];
                all.extend(
                    fields
                        .iter()
                        .map(|(k, kind)| kind.holds(&format!("{x}.`{k}`"), depth + 1)),
                );
                format!("({})", all.join(" AND "))
            }
            Self::Either(kinds) => {
                let any: Vec<String> = kinds.iter().map(|kind| kind.holds(x, depth)).collect();
                format!("({})", any.join(" OR "))
            }
        }
    }

    fn all_hold(is: &str, element: &Self, x: &str, depth: usize) -> String {
        let name = format!("$e{depth}");
        let inner = element.holds(&name, depth + 1);
        format!("({is}({x}) AND {x}.all(|{name}| {inner}))")
    }
}

/// Takes `c`, after spaces, off the front of `rest`.
fn eat(rest: &mut &str, c: char) -> bool {
    rest.trim_start()
        .strip_prefix(c)
        .map(|after| *rest = after)
        .is_some()
}

/// Takes a word of letters, digits and `_` off the front of `rest`.
fn word<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let (word, after) = rest.split_at(end);
    *rest = after;
    (!word.is_empty()).then_some(word)
}

#[cfg(test)]
mod tests {
    use muster_store::schema::{EXPECTED, SchemaSnapshot};

    use super::*;

    fn check(table: &str, field: &str, definition: &str) -> FieldCheck {
        field_check(
            field,
            &format!("DEFINE FIELD {field} ON {table} TYPE {definition} PERMISSIONS FULL"),
        )
        .unwrap()
    }

    /// Every field of every table this binary's schema defines gets a check, and each edge
    /// table an edge check. A migration that brings a definition `verify` can't express
    /// fails here.
    #[test]
    fn every_definition_of_the_schema_gets_a_check() {
        let tables = table_checks(EXPECTED).unwrap();
        let names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
        let expected: Vec<&str> = SchemaSnapshot::expected().table_names().collect();
        assert_eq!(names, expected);
        let json: serde_json::Value = serde_json::from_str(EXPECTED).unwrap();
        for table in &tables {
            let defined: Vec<&String> = json["tables"][&table.name]["fields"]
                .as_object()
                .unwrap()
                .keys()
                .collect();
            let checked: Vec<&String> = table.fields.iter().map(|f| &f.name).collect();
            assert_eq!(checked, defined, "{}", table.name);
        }
        let edges: Vec<&str> = tables
            .iter()
            .filter(|t| t.dangles.is_some())
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(edges, ["blocks", "duplicates", "parent_of", "relates_to"]);
    }

    #[test]
    fn a_required_scalar_is_judged_by_its_type_and_assert() {
        assert_eq!(
            check("task", "title", "string").fails,
            "!type::is_string(`title`)"
        );
        assert_eq!(
            check("notice", "push_pending", "bool DEFAULT false").fails,
            "!type::is_bool(`push_pending`)"
        );
        assert_eq!(
            check("machine_sample", "load", "float ASSERT $value >= 0").fails,
            "!(type::is_float(`load`) AND (|$value| ($value >= 0))(`load`))"
        );
        let priority = check("task", "priority", "u8 DEFAULT 2 ASSERT $value <= 4");
        assert_eq!(priority.definition, "u8 ASSERT $value <= 4");
        assert_eq!(
            priority.fails,
            "!((type::of(`priority`) IN ['int', 'u8', 'u16', 'u32', 'u64', 'i8', 'i16', 'i32'] \
             AND `priority` >= 0 AND `priority` <= 255) AND (|$value| ($value <= 4))(`priority`))"
        );
    }

    #[test]
    fn an_optional_value_may_be_absent_unless_a_default_fills_it() {
        assert_eq!(
            check("agent", "model", "none | string").fails,
            "!((`model` = NONE) OR type::is_string(`model`))"
        );
        assert_eq!(
            check("t", "x", "none | string DEFAULT 'a'").fails,
            "!type::is_string(`x`)"
        );
        assert_eq!(
            check("t", "x", "none | string ASSERT $value != ''").fails,
            "!(`x` = NONE OR (type::is_string(`x`) AND (|$value| ($value != ''))(`x`)))"
        );
    }

    #[test]
    fn a_nested_field_is_judged_only_inside_what_holds_it() {
        assert_eq!(
            check("task", "blocked.on", "'person' | 'task'").fails,
            "!(!type::is_object(`blocked`) OR ((`blocked`.`on` = 'person') \
             OR (`blocked`.`on` = 'task')))"
        );
        assert_eq!(
            check("project", "repos.*.by", "string").fails,
            "!(!(type::is_array(`repos`) OR type::is_set(`repos`)) OR `repos`.all(|$p0| \
             (!type::is_object($p0) OR type::is_string($p0.`by`))))"
        );
    }

    #[test]
    fn a_collection_tests_each_element() {
        assert_eq!(
            check("t", "x", "set<'a' | 'b'>").fails,
            "!(type::is_set(`x`) AND `x`.all(|$e0| ((`$e0` = 'a') OR (`$e0` = 'b'))))"
                .replace("`$e0`", "$e0")
        );
        assert_eq!(
            check("t", "x", "array<array<string>>").fails,
            "!(type::is_array(`x`) AND `x`.all(|$e0| (type::is_array($e0) AND \
             $e0.all(|$e1| type::is_string($e1)))))"
        );
        assert_eq!(
            check("t", "x", "none | record<task>").fails,
            "!((`x` = NONE) OR (type::is_record(`x`) AND record::tb(`x`) = 'task'))"
        );
    }

    #[test]
    fn an_object_literal_tests_its_keys_and_each_value() {
        assert_eq!(
            check("t", "x", "none | { a: int, b: none | string }").fails,
            "!((`x` = NONE) OR (type::is_object(`x`) \
             AND object::keys(`x`).all(|$e0| $e0 IN ['a', 'b']) \
             AND (type::of(`x`.`a`) IN ['int', 'u8', 'u16', 'u32', 'u64', 'i8', 'i16', 'i32']) \
             AND ((`x`.`b` = NONE) OR type::is_string(`x`.`b`))))"
        );
    }

    #[test]
    fn a_definition_verify_cant_express_is_refused() {
        for definition in [
            "{  }",
            "{ a }",
            "{ a: int",
            "{ a: int, }",
            "decimal",
            "array<string, 3>",
            "'it\\'s'",
            "record",
            "string | ",
            "string ASSERT $value != $before",
        ] {
            let spelled = format!("DEFINE FIELD x ON t TYPE {definition} PERMISSIONS FULL");
            let err = field_check("x", &spelled).unwrap_err();
            assert_eq!(err, UnsupportedDefinition(spelled), "{definition}");
        }
        assert!(field_check("x", "DEFINE FIELD x ON t PERMISSIONS FULL").is_err());
        assert!(field_check("x y", "DEFINE FIELD x ON t TYPE int").is_err());
        assert!(table_checks("{}").is_err());
    }
}
