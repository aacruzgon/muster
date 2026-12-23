//! See `main.rs`.

use serde_json::json;

use super::cases::{EXPORT_GOLDEN, GOLDENS};
use super::golden;
use super::procedures::PROCEDURE_GOLDENS;
use super::rig::Rig;
use super::validate::validate;

fn check(schema: &str, instance: &serde_json::Value) -> Result<(), String> {
    let doc = muster::commands::schema::document(schema).unwrap();
    validate(&doc, &json!({"$ref": doc["$ref"]}), instance)
}

#[test]
fn every_golden_is_valid_against_the_schema_its_command_prints() {
    for (name, schema, _) in GOLDENS.iter().chain(PROCEDURE_GOLDENS) {
        let golden = golden::read(name);
        check(schema, &golden)
            .unwrap_or_else(|e| panic!("{name} against `muster schema {schema}`: {e}"));
    }
    for (i, line) in golden::read_lines(EXPORT_GOLDEN).iter().enumerate() {
        check("export", line)
            .unwrap_or_else(|e| panic!("export line {i} against `muster schema export`: {e}"));
        let mut extra = line.clone();
        extra
            .as_object_mut()
            .unwrap()
            .insert("undeclared".into(), json!(1));
        check("export", &extra).unwrap_or_else(|e| panic!("export line {i} with extra field: {e}"));
        let mut missing_record = line.clone();
        missing_record.as_object_mut().unwrap().remove("record");
        assert!(check("export", &missing_record).is_err());
    }
}

#[test]
fn the_check_can_fail() {
    let claim = golden::read("claim");
    check("claim", &claim).unwrap();
    let mut short = claim.clone();
    short["token"] = json!("abc");
    assert!(check("claim", &short).unwrap_err().contains("token"));
    // A field the schema doesn't declare is valid: a newer server may add one, and the
    // document an older client has must still accept its answers (docs/versioning.md).
    let mut extra = claim.clone();
    extra["surprise"] = json!(1);
    check("claim", &extra).unwrap();
    let mut wrong = claim.clone();
    wrong["epoch"] = json!("two");
    assert!(check("claim", &wrong).unwrap_err().contains("epoch"));
    let mut missing = claim;
    missing.as_object_mut().unwrap().remove("lease_until");
    assert!(check("claim", &missing).is_err());
    // And a golden of one command is not another's.
    assert!(check("status", &golden::read("claim")).is_err());
}

#[test]
fn the_binary_prints_the_schema_of_every_name_and_refuses_any_other() {
    let rig = Rig::new();
    for name in muster::commands::schema::names() {
        let run = rig.run(&["schema", name]);
        assert_eq!(run.code, 0, "{name}: {run:?}");
        let doc: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(
            doc,
            muster::commands::schema::document(name).unwrap(),
            "{name}"
        );
    }
    let run = rig.run(&["--json", "schema", "claims"]);
    assert_eq!(run.code, 1, "{run:?}");
    assert_eq!(run.stdout, "");
    assert!(
        run.problem()["detail"]
            .as_str()
            .unwrap()
            .contains("`claims`")
    );
}

/// Every place in `value`, as a JSON pointer, and the value there.
fn places(value: &serde_json::Value, at: String, into: &mut Vec<(String, serde_json::Value)>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                places(v, format!("{at}/{k}"), into);
            }
        }
        serde_json::Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                places(v, format!("{at}/{i}"), into);
            }
        }
        _ => {}
    }
    into.push((at, value.clone()));
}

/// Whether the schema leaves `at` open, so that any value is valid there: an event's
/// `before` and `after` are the fields it changed, whatever they are (`HistoryView`).
fn open_at(at: &str) -> bool {
    at.contains("/before") || at.contains("/after") || evidence_value_at(at)
}

/// Whether `at` is a reported evidence field's value, which is an integer or a string,
/// whichever the definition says: a run's start, or a step's accepted fields.
fn evidence_value_at(at: &str) -> bool {
    at.rsplit_once('/').is_some_and(|(parent, _)| {
        parent.ends_with("/procedure/start") || parent.ends_with("/fields")
    })
}

/// Whether the object at `at` is a map from names to values of one type, not a record: a
/// definition's evidence rules, a run's rounds, start and evidence, and a step's fields. A new
/// key there takes a value of that type, not just any.
fn map_at(at: &str) -> bool {
    ["/evidence", "/fields", "/rounds", "/procedure/start"]
        .iter()
        .any(|end| at.ends_with(end))
}

/// Every golden, broken one place at a time, fails its schema: a value of the wrong type
/// anywhere, and a required field missing. A field added to any object is valid, as a
/// newer server's would be, but in an actor, whose one field says which it is.
#[test]
fn every_golden_broken_in_any_one_place_is_invalid_and_grown_in_one_is_valid() {
    for (name, schema, _) in GOLDENS.iter().chain(PROCEDURE_GOLDENS) {
        let golden = golden::read(name);
        let mut all = Vec::new();
        places(&golden, String::new(), &mut all);
        for (at, value) in all {
            let wrong = if value.is_string() {
                json!(12345)
            } else {
                json!("x")
            };
            let mut broken = golden.clone();
            if at.is_empty() {
                broken = wrong;
            } else {
                *broken.pointer_mut(&at).unwrap() = wrong;
            }
            if !open_at(&at) {
                assert!(
                    check(schema, &broken).is_err(),
                    "{name}: a wrong type at {at}"
                );
            }
            if value.is_object() && !open_at(&at) {
                let mut broken = golden.clone();
                let object = if at.is_empty() {
                    &mut broken
                } else {
                    broken.pointer_mut(&at).unwrap()
                };
                let object = object.as_object_mut().unwrap();
                let grown = if map_at(&at) {
                    // An empty map has no value to copy the type of.
                    let Some(first) = object.values().next().cloned() else {
                        continue;
                    };
                    first
                } else {
                    json!(1)
                };
                object.insert("undeclared".into(), grown);
                if at.ends_with("/actor") {
                    assert!(
                        check(schema, &broken).is_err(),
                        "{name}: a second field in the actor at {at}"
                    );
                } else {
                    check(schema, &broken)
                        .unwrap_or_else(|e| panic!("{name}: a new field at {at}: {e}"));
                }
            }
        }
        // A required field of the output's own schema, removed.
        let doc = muster::commands::schema::document(schema).unwrap();
        let root = muster::commands::schema::component(schema).unwrap();
        // `PushView`'s one field is optional: `push --off` prints it with none.
        let Some(required) = doc["components"]["schemas"][root]["required"].as_array() else {
            assert_eq!(*schema, "push", "{name}: its schema requires nothing");
            continue;
        };
        assert!(!required.is_empty(), "{name}");
        for field in required {
            let mut broken = golden.clone();
            broken
                .as_object_mut()
                .unwrap()
                .remove(field.as_str().unwrap());
            assert!(check(schema, &broken).is_err(), "{name}: without {field}");
        }
    }
}
