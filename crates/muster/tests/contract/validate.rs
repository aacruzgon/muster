//! A JSON Schema validator for the keywords `muster-api`'s schemas use, and no others.
//!
//! The workspace has no JSON Schema crate and the CLI's task may not add one, so the
//! contract tests carry the little they need. It fails on a keyword it doesn't know, so a
//! schema that starts using one cannot be checked by silently passing it.

use serde_json::Value;

/// Keywords that describe, and don't constrain.
const ANNOTATIONS: &[&str] = &[
    "description",
    "title",
    "default",
    "$schema",
    "$id",
    "example",
];

/// Whether `instance` satisfies `schema`, where `document` is the document the `$ref`s
/// (`#/components/schemas/Name`) point into.
///
/// # Errors
/// Where and how it doesn't.
pub(crate) fn validate(document: &Value, schema: &Value, instance: &Value) -> Result<(), String> {
    // Every schema is read whole before the instance is: a keyword under a property the
    // instance lacks, or in a `oneOf` alternative that fails anyway, is never reached by
    // the check, so the check alone could pass a schema it can't read.
    lint(document, schema, "$")?;
    for (name, each) in document["components"]["schemas"]
        .as_object()
        .into_iter()
        .flatten()
    {
        lint(document, each, &format!("#/components/schemas/{name}"))?;
    }
    check(document, schema, instance, "$")
}

/// The formats the validator reads: `date-time` is checked; a number's format is a hint.
const FORMATS: &[&str] = &["date-time", "int32", "int64", "double"];

/// That `schema` uses only keywords the validator knows, each in a shape it can read.
fn lint(document: &Value, schema: &Value, at: &str) -> Result<(), String> {
    let Some(map) = schema.as_object() else {
        return Err(format!("{at}: a schema that isn't an object: {schema}"));
    };
    let fail = |what: &str| Err(format!("{at}: {what}"));
    for (keyword, value) in map {
        let here = format!("{at}/{keyword}");
        let need = |ok: bool| {
            if ok {
                Ok(())
            } else {
                Err(format!(
                    "{here}: {value} isn't a {keyword} the validator reads"
                ))
            }
        };
        match keyword.as_str() {
            k if ANNOTATIONS.contains(&k) => {}
            "$ref" => {
                let name = value
                    .as_str()
                    .and_then(|t| t.strip_prefix("#/components/schemas/"))
                    .ok_or_else(|| format!("{here}: {value} isn't a $ref into the document"))?;
                if document["components"]["schemas"].get(name).is_none() {
                    return fail(&format!("the document has no schema `{name}`"));
                }
            }
            "type" => {
                let names = match value {
                    Value::String(_) => vec![value],
                    Value::Array(names) if !names.is_empty() => names.iter().collect(),
                    _ => return fail(&format!("a type of {value}")),
                };
                for name in names {
                    if !name.as_str().is_some_and(|n| TYPES.contains(&n)) {
                        return fail(&format!("a type of {name}"));
                    }
                }
            }
            "enum" => need(value.is_array())?,
            "required" => need(
                value
                    .as_array()
                    .is_some_and(|names| names.iter().all(Value::is_string)),
            )?,
            "pattern" => {
                let pattern = value.as_str().ok_or_else(|| format!("{here}: not text"))?;
                matches(pattern, "").map_err(|e| format!("{here}: {e}"))?;
            }
            "format" => {
                if !value.as_str().is_some_and(|f| FORMATS.contains(&f)) {
                    return fail(&format!("the validator doesn't know the format {value}"));
                }
            }
            "minLength" | "maxLength" | "minItems" | "maxItems" | "maxProperties" => {
                need(value.is_u64())?;
            }
            "minimum" | "maximum" => need(value.is_number())?,
            "uniqueItems" => need(value.is_boolean())?,
            "properties" => {
                let properties = value
                    .as_object()
                    .ok_or_else(|| format!("{here}: not an object"))?;
                for (name, each) in properties {
                    lint(document, each, &format!("{here}/{name}"))?;
                }
            }
            "additionalProperties" if value.is_boolean() => {}
            "additionalProperties" | "propertyNames" | "items" => lint(document, value, &here)?,
            "oneOf" | "allOf" => {
                let list = value
                    .as_array()
                    .filter(|l| !l.is_empty())
                    .ok_or_else(|| format!("{here}: not a list"))?;
                for (i, each) in list.iter().enumerate() {
                    lint(document, each, &format!("{here}/{i}"))?;
                }
            }
            other => {
                return fail(&format!("the validator doesn't know the keyword `{other}`"));
            }
        }
    }
    Ok(())
}

/// The types JSON Schema names.
const TYPES: &[&str] = &[
    "string", "boolean", "null", "object", "array", "number", "integer",
];

fn check(document: &Value, schema: &Value, instance: &Value, at: &str) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Err(format!("{at}: a schema that isn't an object: {schema}"));
    };
    for (keyword, value) in schema {
        match keyword.as_str() {
            k if ANNOTATIONS.contains(&k) => {}
            "$ref" => {
                let target = value.as_str().ok_or("a $ref that isn't text")?;
                let name = target
                    .strip_prefix("#/components/schemas/")
                    .ok_or_else(|| format!("{at}: the $ref `{target}` isn't in the document"))?;
                let resolved = document["components"]["schemas"]
                    .get(name)
                    .ok_or_else(|| format!("{at}: the document has no schema `{name}`"))?;
                check(document, resolved, instance, at)?;
            }
            "type" => {
                let types: Vec<&str> = match value {
                    Value::String(t) => vec![t.as_str()],
                    Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
                    other => return Err(format!("{at}: a type of {other}")),
                };
                if !types.iter().any(|t| has_type(instance, t)) {
                    return Err(format!("{at}: expected {types:?}, got {instance}"));
                }
            }
            "enum" => {
                let allowed = value.as_array().ok_or("an enum that isn't a list")?;
                if !allowed.contains(instance) {
                    return Err(format!("{at}: {instance} is not one of {allowed:?}"));
                }
            }
            "pattern" => {
                if let Some(text) = instance.as_str() {
                    let pattern = value.as_str().ok_or("a pattern that isn't text")?;
                    if !matches(pattern, text)? {
                        return Err(format!("{at}: `{text}` doesn't match {pattern}"));
                    }
                }
            }
            "format" => {
                // A number's format (`int64`, `uint32`) is a hint; its range is `minimum`
                // and `maximum`. A string's must be one the validator checks.
                if let Some(text) = instance.as_str() {
                    match value.as_str() {
                        Some("date-time") => date_time(text)
                            .map_err(|e| format!("{at}: `{text}` isn't a date-time: {e}"))?,
                        // A number's format, on text: the type says whether text is
                        // allowed at all.
                        Some("int32" | "int64") => {}
                        other => return Err(format!("{at}: unknown format {other:?}")),
                    }
                }
            }
            "minLength" | "maxLength" | "minimum" | "maximum" => {
                bound(keyword, value, instance, at)?;
            }
            "properties"
            | "required"
            | "additionalProperties"
            | "propertyNames"
            | "maxProperties" => {
                if let Some(object) = instance.as_object() {
                    object_keyword(document, schema, keyword, value, object, at)?;
                }
            }
            "items" | "minItems" | "maxItems" | "uniqueItems" => {
                if let Some(items) = instance.as_array() {
                    array_keyword(document, keyword, value, items, at)?;
                }
            }
            "oneOf" => {
                let wins = alternatives(document, value, instance, at)?;
                if wins != 1 {
                    return Err(format!(
                        "{at}: {wins} alternatives of oneOf match {instance}"
                    ));
                }
            }
            "allOf" => {
                for each in value.as_array().ok_or("an allOf that isn't a list")? {
                    check(document, each, instance, at)?;
                }
            }
            other => {
                return Err(format!(
                    "{at}: the validator doesn't know the keyword `{other}`"
                ));
            }
        }
    }
    Ok(())
}

/// `minLength`, `maxLength`, `minimum` and `maximum`.
fn bound(keyword: &str, value: &Value, instance: &Value, at: &str) -> Result<(), String> {
    if let Some(text) = instance.as_str() {
        let len = u64::try_from(text.chars().count()).unwrap_or(u64::MAX);
        let limit = value.as_u64().ok_or("a length that isn't a number")?;
        if (keyword == "minLength" && len < limit) || (keyword == "maxLength" && len > limit) {
            return Err(format!(
                "{at}: `{text}` has {len} characters, {keyword} {limit}"
            ));
        }
    }
    if let Some(n) = instance.as_f64().filter(|_| instance.is_number()) {
        let limit = value.as_f64().ok_or("a bound that isn't a number")?;
        if (keyword == "minimum" && n < limit) || (keyword == "maximum" && n > limit) {
            return Err(format!("{at}: {n} is outside {keyword} {limit}"));
        }
    }
    Ok(())
}

fn alternatives(
    document: &Value,
    list: &Value,
    instance: &Value,
    at: &str,
) -> Result<usize, String> {
    let list = list.as_array().ok_or("a oneOf that isn't a list")?;
    Ok(list
        .iter()
        .filter(|s| check(document, s, instance, at).is_ok())
        .count())
}

fn object_keyword(
    document: &Value,
    schema: &serde_json::Map<String, Value>,
    keyword: &str,
    value: &Value,
    object: &serde_json::Map<String, Value>,
    at: &str,
) -> Result<(), String> {
    match keyword {
        "maxProperties" => {
            let limit = value
                .as_u64()
                .ok_or("a maxProperties that isn't a number")?;
            let held = u64::try_from(object.len()).unwrap_or(u64::MAX);
            if held > limit {
                return Err(format!("{at}: {held} properties, maxProperties {limit}"));
            }
        }
        "propertyNames" => {
            for name in object.keys() {
                check(
                    document,
                    value,
                    &Value::String(name.clone()),
                    &format!("{at}.{name}"),
                )?;
            }
        }
        "properties" => {
            for (name, sub) in value.as_object().ok_or("properties that isn't an object")? {
                if let Some(inner) = object.get(name) {
                    check(document, sub, inner, &format!("{at}.{name}"))?;
                }
            }
        }
        "required" => {
            for name in value.as_array().ok_or("a required that isn't a list")? {
                let name = name.as_str().ok_or("a required name that isn't text")?;
                if !object.contains_key(name) {
                    return Err(format!("{at}: `{name}` is required"));
                }
            }
        }
        _ => {
            let known = schema
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (name, inner) in object.iter().filter(|(n, _)| !known.contains_key(*n)) {
                match value {
                    Value::Bool(false) => return Err(format!("{at}: `{name}` isn't declared")),
                    Value::Bool(true) => {}
                    sub => check(document, sub, inner, &format!("{at}.{name}"))?,
                }
            }
        }
    }
    Ok(())
}

fn array_keyword(
    document: &Value,
    keyword: &str,
    value: &Value,
    items: &[Value],
    at: &str,
) -> Result<(), String> {
    match keyword {
        "items" => {
            for (i, inner) in items.iter().enumerate() {
                check(document, value, inner, &format!("{at}[{i}]"))?;
            }
        }
        "minItems" => {
            let bound = value.as_u64().ok_or("a minItems that isn't a number")?;
            if u64::try_from(items.len()).unwrap_or(u64::MAX) < bound {
                return Err(format!("{at}: fewer than {bound} items"));
            }
        }
        "maxItems" => {
            let bound = value.as_u64().ok_or("a maxItems that isn't a number")?;
            if u64::try_from(items.len()).unwrap_or(u64::MAX) > bound {
                return Err(format!("{at}: more than {bound} items"));
            }
        }
        _ => {
            if value == &Value::Bool(true) {
                for (i, a) in items.iter().enumerate() {
                    if items[..i].contains(a) {
                        return Err(format!("{at}: {a} appears twice"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// RFC 3339's `date-time`, which JSON Schema's `date-time` format is: `jiff` alone reads
/// more (`20261201T093000Z`, `2026-12-01 09:30Z`, `2026-12-01T09Z`), so the shape is
/// checked first and `jiff` then checks the ranges.
fn date_time(text: &str) -> Result<(), String> {
    let shape = "^[0-9]{4}-[0-9]{2}-[0-9]{2}[Tt][0-9]{2}:[0-9]{2}:[0-9]{2}";
    let (Some(head), Some(mut rest)) = (text.get(..19), text.get(19..)) else {
        return Err("not YYYY-MM-DDTHH:MM:SS".to_owned());
    };
    if !matches(&format!("{shape}$"), head)? {
        return Err("not YYYY-MM-DDTHH:MM:SS".to_owned());
    }
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return Err("a `.` with no digits".to_owned());
        }
        rest = &fraction[digits..];
    }
    if !(rest.eq_ignore_ascii_case("z") || matches("^[+-][0-9]{2}:[0-9]{2}$", rest)?) {
        return Err(format!("`{rest}` is not Z or an offset"));
    }
    text.parse::<jiff::Timestamp>()
        .map(drop)
        .map_err(|e| e.to_string())
}

fn has_type(instance: &Value, name: &str) -> bool {
    match name {
        "string" => instance.is_string(),
        "boolean" => instance.is_boolean(),
        "null" => instance.is_null(),
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "number" => instance.is_number(),
        "integer" => instance
            .as_f64()
            .is_some_and(|n| instance.is_number() && n.fract() == 0.0),
        _ => false,
    }
}

// ---- patterns -------------------------------------------------------------------------

/// One piece of an anchored pattern: a set of characters, repeated `min` to `max` times.
struct Piece {
    set: Vec<(char, char)>,
    min: usize,
    max: usize,
}

/// Whether `text` matches `pattern`, an anchored sequence of character classes and
/// literals with `{m}`, `{m,n}`, `*`, `+` or `?` after them: all `muster-api` writes.
fn matches(pattern: &str, text: &str) -> Result<bool, String> {
    let body = pattern
        .strip_prefix('^')
        .and_then(|p| p.strip_suffix('$'))
        .ok_or_else(|| format!("the pattern `{pattern}` isn't anchored"))?;
    let pieces =
        parse(body).ok_or_else(|| format!("the validator can't read the pattern `{pattern}`"))?;
    let chars: Vec<char> = text.chars().collect();
    Ok(run(&pieces, &chars))
}

fn parse(body: &str) -> Option<Vec<Piece>> {
    let chars: Vec<char> = body.chars().collect();
    let mut pieces = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let set = match chars[i] {
            '[' => {
                let end = chars[i..].iter().position(|c| *c == ']')? + i;
                let inside = &chars[i + 1..end];
                // A negated class, or an escape in one (`[\d]`), would be read as the
                // characters themselves: refuse them rather than misread them.
                if inside.is_empty() || inside[0] == '^' || inside.contains(&'\\') {
                    return None;
                }
                let mut set = Vec::new();
                let mut j = 0;
                while j < inside.len() {
                    if inside.get(j + 1) == Some(&'-') && j + 2 < inside.len() {
                        set.push((inside[j], inside[j + 2]));
                        j += 3;
                    } else {
                        set.push((inside[j], inside[j]));
                        j += 1;
                    }
                }
                i = end + 1;
                set
            }
            '\\' => {
                // `\.` is a dot, but `\d`, `\w`, `\s`, `\b` and the like are classes or
                // anchors: only punctuation is read as itself.
                let c = *chars.get(i + 1)?;
                if c.is_ascii_alphanumeric() || !c.is_ascii() {
                    return None;
                }
                i += 2;
                vec![(c, c)]
            }
            '(' | ')' | '|' | '.' | '^' | '$' | '*' | '+' | '?' | '{' | '}' | ']' => {
                return None;
            }
            c => {
                i += 1;
                vec![(c, c)]
            }
        };
        let (min, max) = match chars.get(i) {
            Some('{') => {
                let end = chars[i..].iter().position(|c| *c == '}')? + i;
                let text: String = chars[i + 1..end].iter().collect();
                i = end + 1;
                match text.split_once(',') {
                    Some((a, b)) => (a.parse().ok()?, b.parse().ok()?),
                    None => (text.parse().ok()?, text.parse().ok()?),
                }
            }
            Some('*') => {
                i += 1;
                (0, usize::MAX)
            }
            Some('+') => {
                i += 1;
                (1, usize::MAX)
            }
            Some('?') => {
                i += 1;
                (0, 1)
            }
            _ => (1, 1),
        };
        pieces.push(Piece { set, min, max });
    }
    Some(pieces)
}

fn run(pieces: &[Piece], text: &[char]) -> bool {
    let Some((piece, rest)) = pieces.split_first() else {
        return text.is_empty();
    };
    let fits = |c: &char| piece.set.iter().any(|(a, b)| a <= c && c <= b);
    let mut taken = 0;
    loop {
        if taken >= piece.min && run(rest, &text[taken..]) {
            return true;
        }
        if taken == piece.max || taken >= text.len() || !fits(&text[taken]) {
            return false;
        }
        taken += 1;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_object_with_too_many_properties_is_refused() {
        let schema = json!({"type": "object", "maxProperties": 2});
        let two = json!({"a": 1, "b": 2});
        assert_eq!(check(&Value::Null, &schema, &two, "$"), Ok(()));
        let three = json!({"a": 1, "b": 2, "c": 3});
        let refused = check(&Value::Null, &schema, &three, "$").unwrap_err();
        assert!(
            refused.contains("3 properties, maxProperties 2"),
            "{refused}"
        );
    }

    #[test]
    fn patterns_of_the_shapes_muster_api_writes() {
        let id = "^[a-z][a-z0-9-]{0,15}-[1-9][0-9]*$";
        assert!(matches(id, "uwb-17").unwrap());
        assert!(matches(id, "my-proj-1").unwrap());
        assert!(!matches(id, "uwb-0").unwrap());
        assert!(!matches(id, "uwb-").unwrap());
        assert!(!matches(id, "Uwb-1").unwrap());
        assert!(matches("^[0-9a-f]{64}$", &"a".repeat(64)).unwrap());
        assert!(!matches("^[0-9a-f]{64}$", &"a".repeat(63)).unwrap());
        assert!(matches("^a\\.b$", "a.b").unwrap());
        assert!(matches("^(a|b)$", "a").is_err());
        assert!(matches("a", "a").is_err());
    }

    /// What the reader can't read it refuses, rather than read as literal characters.
    #[test]
    fn a_pattern_it_would_misread_is_refused() {
        for pattern in [
            "^[^a]$",
            "^\\d$",
            "^\\w+$",
            "^[\\d]$",
            "^[a-z]{2,}$",
            "^*a$",
            "^a{1}{2}$",
            "^[]$",
        ] {
            assert!(matches(pattern, "a").is_err(), "{pattern}");
        }
        assert!(matches("^a\\-b$", "a-b").unwrap());
    }

    /// A keyword the instance never reaches is still one the validator must know: under a
    /// property the instance lacks, or in a `oneOf` alternative that fails on other
    /// grounds. Before the lint, each of these passed.
    #[test]
    fn a_keyword_it_doesnt_know_fails_wherever_it_is_in_the_document() {
        let doc = json!({"components": {"schemas": {
            "Hidden": {"type": "string", "contentEncoding": "base64"}
        }}});
        let root = json!({"type": "object"});
        assert!(
            validate(&doc, &root, &json!({}))
                .unwrap_err()
                .contains("contentEncoding")
        );
        let doc = json!({"components": {"schemas": {}}});
        for (schema, instance, word) in [
            (
                json!({"oneOf": [{"type": "string", "contains": {}}, {"type": "string"}]}),
                json!("x"),
                "contains",
            ),
            (
                json!({"type": "object", "properties": {"a": {"const": "y"}}}),
                json!({}),
                "const",
            ),
            (
                json!({"type": "array", "items": {"type": "string", "format": "uuid"}}),
                json!([]),
                "uuid",
            ),
            (json!({"type": ["string", 5]}), json!("x"), "type"),
            (json!({"pattern": "^[^a]$"}), json!(1), "pattern"),
            (
                json!({"$ref": "#/components/schemas/Gone"}),
                json!(1),
                "Gone",
            ),
        ] {
            let e = validate(&doc, &schema, &instance).unwrap_err();
            assert!(e.contains(word), "{schema}: {e}");
        }
    }

    /// RFC 3339 and no more, which `jiff` alone isn't.
    #[test]
    fn a_date_time_is_rfc_3339() {
        for good in [
            "2026-12-01T09:30:00Z",
            "2026-12-01t09:30:00z",
            "2026-12-01T09:30:00.123Z",
            "2026-12-01T09:30:00+02:00",
            "2026-12-01T09:30:00-05:30",
        ] {
            date_time(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        for bad in [
            "20261201T093000Z",
            "2026-12-01 09:30:00Z",
            "2026-12-01T09:30Z",
            "2026-12-01T09Z",
            "2026-12-01T09:30:00",
            "2026-12-01T09:30:00+0200",
            "2026-12-01T09:30:00+02:00[Europe/Paris]",
            "2026-12-01T09:30:00.Z",
            "2026-13-01T09:30:00Z",
            "2026-12-01T09:30:00\u{e9}",
            "2026-12-01T09:30:0\u{e9}",
            "2026-12-0\u{e9}T09:30:00Z",
            "",
        ] {
            assert!(date_time(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_keywords_it_knows_constrain_and_the_ones_it_doesnt_fail() {
        let doc =
            json!({"components": {"schemas": {"Id": {"type": "string", "pattern": "^[a-z]{2}$"}}}});
        let schema = json!({
            "type": "object",
            "required": ["id"],
            "additionalProperties": false,
            "properties": {
                "id": {"$ref": "#/components/schemas/Id"},
                "n": {"type": ["integer", "null"], "minimum": 0, "maximum": 4},
                "t": {"type": "string", "format": "date-time"},
                "l": {"type": "array", "items": {"type": "string"}, "uniqueItems": true, "minItems": 1, "maxItems": 2}
            }
        });
        let ok = json!({"id": "ab", "n": null, "t": "2026-01-01T00:00:00Z", "l": ["x"]});
        validate(&doc, &schema, &ok).unwrap();
        for bad in [
            json!({}),
            json!({"id": "abc"}),
            json!({"id": "ab", "extra": 1}),
            json!({"id": "ab", "n": 5}),
            json!({"id": "ab", "n": 1.5}),
            json!({"id": "ab", "t": "yesterday"}),
            json!({"id": "ab", "l": []}),
            json!({"id": "ab", "l": ["x", "x"]}),
            json!({"id": "ab", "l": ["x", "y", "z"]}),
            json!([]),
        ] {
            assert!(validate(&doc, &schema, &bad).is_err(), "{bad}");
        }
        let keys = json!({"propertyNames": {"maxLength": 2}});
        validate(&doc, &keys, &json!({"id": 1})).unwrap();
        assert!(validate(&doc, &keys, &json!({"long": 1})).is_err());
        let unknown = json!({"type": "string", "contains": {}});
        assert!(
            validate(&doc, &unknown, &json!("x"))
                .unwrap_err()
                .contains("contains")
        );
        let one = json!({"oneOf": [{"type": "string"}, {"type": "null"}]});
        validate(&doc, &one, &json!(null)).unwrap();
        assert!(validate(&doc, &one, &json!(1)).is_err());
    }
}
