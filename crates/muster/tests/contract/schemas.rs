//! See `main.rs`.

use serde_json::json;

use super::cases::GOLDENS;
use super::golden;
use super::rig::Rig;
use super::validate::validate;

fn check(schema: &str, instance: &serde_json::Value) -> Result<(), String> {
    let doc = muster::commands::schema::document(schema).unwrap();
    validate(&doc, &json!({"$ref": doc["$ref"]}), instance)
}

#[test]
fn every_golden_is_valid_against_the_schema_its_command_prints() {
    for (name, schema, _) in GOLDENS {
        let golden = golden::read(name);
        check(schema, &golden)
            .unwrap_or_else(|e| panic!("{name} against `muster schema {schema}`: {e}"));
    }
}

#[test]
fn the_check_can_fail() {
    let claim = golden::read("claim");
    check("claim", &claim).unwrap();
    let mut short = claim.clone();
    short["token"] = json!("abc");
    assert!(check("claim", &short).unwrap_err().contains("token"));
    let mut extra = claim.clone();
    extra["surprise"] = json!(1);
    assert!(check("claim", &extra).is_err());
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
