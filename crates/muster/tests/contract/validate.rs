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
    check(document, schema, instance, "$")
}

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
                        Some("date-time") => {
                            text.parse::<jiff::Timestamp>()
                                .map_err(|e| format!("{at}: `{text}` isn't a date-time: {e}"))?;
                        }
                        other => return Err(format!("{at}: unknown format {other:?}")),
                    }
                }
            }
            "minLength" | "maxLength" | "minimum" | "maximum" => {
                bound(keyword, value, instance, at)?;
            }
            "properties" | "required" | "additionalProperties" => {
                if let Some(object) = instance.as_object() {
                    object_keyword(document, schema, keyword, value, object, at)?;
                }
            }
            "items" | "minItems" | "uniqueItems" => {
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
                let c = *chars.get(i + 1)?;
                i += 2;
                vec![(c, c)]
            }
            c @ ('(' | ')' | '|' | '.' | '^' | '$') => {
                let _ = c;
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
                "l": {"type": "array", "items": {"type": "string"}, "uniqueItems": true, "minItems": 1}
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
            json!([]),
        ] {
            assert!(validate(&doc, &schema, &bad).is_err(), "{bad}");
        }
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
