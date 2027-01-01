//! The generated document against `muster-api`'s table and the docs, and the check
//! against the committed file.

use std::collections::{BTreeMap, BTreeSet};

use muster_api::{Method, OPENAPI_VERSION, OPERATIONS, Operation};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};
use serde_json::{Value, json};
use utoipa::openapi::OpenApi;

use super::document::{build, build_from};
use super::{check, committed_file, difference, yaml};

/// Every key of a Path Item Object that holds an operation (OpenAPI 3.2).
const METHOD_KEYS: [&str; 9] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace", "query",
];

/// The document as the YAML says it, read by a YAML reader, not by the code that built it.
fn document() -> Value {
    yaml_serde::from_str(&yaml().unwrap()).unwrap()
}

/// One operation as the document has it.
struct Found<'a> {
    method: String,
    path: &'a str,
    operation: &'a Value,
}

/// Every operation in the document, under whatever method key.
fn found(document: &Value) -> Vec<Found<'_>> {
    let mut all = Vec::new();
    for (path, item) in document["paths"].as_object().unwrap() {
        for (key, value) in item.as_object().unwrap() {
            if METHOD_KEYS.contains(&key.as_str()) {
                all.push(Found {
                    method: key.to_uppercase(),
                    path,
                    operation: value,
                });
            } else {
                // Anything else on a path item could hide an operation
                // (`additionalOperations`, `$ref`).
                panic!("{path}: unexpected path item field {key}");
            }
        }
    }
    all
}

/// The operations of the document by `operationId`.
fn by_id(document: &Value) -> BTreeMap<&str, Found<'_>> {
    found(document)
        .into_iter()
        .map(|f| (f.operation["operationId"].as_str().unwrap(), f))
        .collect()
}

const fn verb(method: Method) -> &'static str {
    match method {
        Method::Get => "GET",
        Method::Post => "POST",
        Method::Patch => "PATCH",
        Method::Delete => "DELETE",
    }
}

/// A parameter as written, following its `$ref` into `components.parameters`.
fn resolve<'a>(document: &'a Value, parameter: &'a Value) -> &'a Value {
    match parameter["$ref"].as_str() {
        Some(reference) => document.pointer(&reference[1..]).unwrap(),
        None => parameter,
    }
}

/// The names of an operation's parameters in `place`, with whether each is required.
fn parameters<'a>(
    document: &'a Value,
    operation: &'a Value,
    place: &str,
) -> BTreeMap<&'a str, bool> {
    operation["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| resolve(document, p))
        .filter(|p| p["in"] == place)
        .map(|p| {
            (
                p["name"].as_str().unwrap(),
                p["required"].as_bool().unwrap(),
            )
        })
        .collect()
}

// ---- The three the task asks for ------------------------------------------------------

#[test]
fn the_document_round_trips() {
    let text = yaml().unwrap();
    // The YAML says exactly what the built document says.
    assert_eq!(
        document(),
        serde_json::to_value(build().unwrap()).unwrap(),
        "the YAML and the document differ"
    );
    // Read back into utoipa's model and written again: the same bytes, so nothing in it
    // is beyond what that model can hold.
    let parsed: OpenApi = yaml_serde::from_str(&text).unwrap();
    assert_eq!(parsed.to_yaml().unwrap(), text);
}

#[test]
fn two_generations_give_the_same_bytes() {
    // `tests/openapi_cli.rs` runs the binary twice, so the same holds across processes.
    assert_eq!(yaml().unwrap(), yaml().unwrap());
}

#[test]
fn the_document_lists_exactly_operations() {
    let document = document();
    let listed: Vec<_> = found(&document)
        .into_iter()
        .map(|f| {
            (
                f.operation["operationId"].as_str().unwrap().to_owned(),
                f.method,
                f.path.to_owned(),
            )
        })
        .collect();
    let table: Vec<_> = OPERATIONS
        .iter()
        .map(|op| {
            (
                op.id.to_owned(),
                verb(op.method).to_owned(),
                format!("/v1{}", op.path),
            )
        })
        .collect();
    // Same count, then same set: none missing, none extra, none twice.
    assert_eq!(listed.len(), table.len());
    let listed: BTreeSet<_> = listed.into_iter().collect();
    let table: BTreeSet<_> = table.into_iter().collect();
    assert_eq!(listed.len(), OPERATIONS.len());
    assert_eq!(listed, table);
}

// ---- The committed file -------------------------------------------------------------

/// The drift check in CI's `test` job, beside the `openapi` job's own: the committed file is
/// what the code generates, byte for byte.
#[test]
fn the_committed_openapi_yaml_is_what_the_code_generates() {
    check(&committed_file().unwrap(), &yaml().unwrap()).unwrap();
}

#[test]
fn the_document_starts_by_saying_openapi_3_2_0() {
    let text = yaml().unwrap();
    assert_eq!(text.lines().next(), Some("openapi: 3.2.0"));
    assert_eq!(OPENAPI_VERSION, "3.2.0");
}

// ---- What each operation says -------------------------------------------------------

#[test]
fn each_operation_carries_the_body_and_response_the_table_names() {
    let document = document();
    let found = by_id(&document);
    for op in OPERATIONS {
        let operation = found[op.id].operation;
        let refs = |value: &Value| {
            let mut all = Vec::new();
            references(value, &mut all);
            all
        };
        let schema = |name: &str| format!("#/components/schemas/{name}");

        let body = &operation["requestBody"];
        match op.body {
            Some(name) => {
                let mut expected = vec![schema(name)];
                // Each format of an import has a body of its own; a plan's is only a string.
                if op.id == "importTasks" {
                    expected.insert(0, schema("BeadsIssue"));
                }
                assert_eq!(refs(&body["content"]), expected, "{}", op.id);
            }
            None => assert!(body.is_null(), "{} has a body", op.id),
        }

        let successes: Vec<_> = operation["responses"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(status, _)| status.starts_with('2'))
            .collect();
        let [(_, success)] = successes[..] else {
            panic!("{}: not exactly one success: {successes:?}", op.id);
        };
        match op.response {
            Some(name) => assert_eq!(refs(&success["content"]), [schema(name)], "{}", op.id),
            None => assert!(success["content"].is_null(), "{} answers a body", op.id),
        }
    }
}

#[test]
fn creates_answer_201_removals_204_and_everything_else_200() {
    let document = document();
    let status: BTreeMap<_, _> = by_id(&document)
        .into_iter()
        .map(|(id, f)| {
            let success = f.operation["responses"]
                .as_object()
                .unwrap()
                .keys()
                .find(|status| status.starts_with('2'))
                .unwrap()
                .clone();
            (id, success)
        })
        .collect();
    let with = |code: &str| -> BTreeSet<&str> {
        status
            .iter()
            .filter(|(_, s)| *s == code)
            .map(|(id, _)| *id)
            .collect()
    };
    assert_eq!(
        with("201"),
        ["addNote", "addProject", "createTask", "linkTask"].into()
    );
    assert_eq!(
        with("204"),
        ["clearPush", "unlinkTask", "unsubscribe"].into()
    );
    assert_eq!(with("200").len(), OPERATIONS.len() - 7);
}

#[test]
fn every_operation_answers_errors_as_problems_with_the_version_headers() {
    let document = document();
    for (id, f) in by_id(&document) {
        let responses = f.operation["responses"].as_object().unwrap();
        assert_eq!(responses.len(), 2, "{id}");
        assert_eq!(
            responses["default"]["$ref"], "#/components/responses/Problem",
            "{id}"
        );
        for (status, response) in responses {
            let response = resolve(&document, response);
            for header in [
                "Muster-API-Version",
                "Muster-Schema-Version",
                "Muster-Min-CLI-Version",
            ] {
                assert!(
                    response["headers"][header].is_object(),
                    "{id} {status}: no {header}"
                );
            }
        }
    }
    let problem = &document["components"]["responses"]["Problem"];
    assert_eq!(
        problem["content"]["application/problem+json"]["schema"]["$ref"],
        "#/components/schemas/Problem"
    );
    // Every exit code's status is named, as `muster_api::Problem` gives it.
    let described = problem["description"].as_str().unwrap();
    for code in muster_core::ExitCode::ALL.into_iter().skip(1) {
        let status = muster_api::Problem::new(code, "x").unwrap().status();
        let line = format!("{status} (code {}, ", code.code());
        assert!(described.contains(&line), "{line} isn't in {described}");
    }
}

#[test]
fn every_operation_needs_the_machine_token_and_names_its_agent() {
    let document = document();
    assert_eq!(
        document["security"],
        serde_json::json!([{ "machineToken": [] }])
    );
    let scheme = &document["components"]["securitySchemes"]["machineToken"];
    assert_eq!(scheme["type"], "http");
    assert_eq!(scheme["scheme"], "bearer");
    for (id, f) in by_id(&document) {
        // None lifts or replaces the document's requirement.
        assert!(f.operation.get("security").is_none(), "{id}");
        let headers = parameters(&document, f.operation, "header");
        assert_eq!(headers.get("Muster-Agent"), Some(&true), "{id}");
        for optional in [
            "Muster-Agent-Kind",
            "Muster-Agent-Model",
            "Muster-Agent-Launcher",
            "Muster-Agent-Run",
            "Muster-Agent-Orchestrator",
            "Muster-CLI-Version",
        ] {
            assert_eq!(headers.get(optional), Some(&false), "{id} {optional}");
        }
        // OpenAPI ignores a header parameter of this name: the security scheme says it.
        assert!(!headers.contains_key("Authorization"), "{id}");
    }
}

#[test]
fn the_model_launcher_and_run_headers_carry_the_servers_bounds() {
    let document = document();
    let parameters = &document["components"]["parameters"];
    for (name, max) in [
        ("Muster-Agent-Model", muster_api::MAX_AGENT_MODEL_LEN),
        ("Muster-Agent-Launcher", muster_api::MAX_AGENT_LAUNCHER_LEN),
        ("Muster-Agent-Run", muster_api::MAX_AGENT_RUN_LEN),
    ] {
        assert_eq!(parameters[name]["schema"]["maxLength"], max, "{name}");
    }
}

#[test]
fn every_write_takes_an_idempotency_key_and_no_read_does() {
    let document = document();
    let found = by_id(&document);
    for op in OPERATIONS {
        let headers = parameters(&document, found[op.id].operation, "header");
        let want = op.writes().then_some(&true);
        assert_eq!(headers.get("Idempotency-Key"), want, "{}", op.id);
    }
}

/// Only a read may be passive (`Muster-Agent-Passive`, GitHub #218), and only `true` says
/// so: a write that sends it is refused.
#[test]
fn every_read_and_no_write_may_be_passive() {
    let document = document();
    let found = by_id(&document);
    for op in OPERATIONS {
        let headers = parameters(&document, found[op.id].operation, "header");
        let want = (!op.writes()).then_some(&false);
        assert_eq!(headers.get("Muster-Agent-Passive"), want, "{}", op.id);
    }
    assert_eq!(
        document["components"]["parameters"]["Muster-Agent-Passive"]["schema"]["enum"],
        serde_json::json!(["true"])
    );
}

#[test]
fn every_path_declares_exactly_its_placeholders() {
    let document = document();
    for (id, f) in by_id(&document) {
        let in_path: BTreeSet<_> = f
            .path
            .split('/')
            .filter_map(|s| s.strip_prefix('{')?.strip_suffix('}'))
            .collect();
        let declared = parameters(&document, f.operation, "path");
        assert!(declared.values().all(|required| *required), "{id}");
        assert_eq!(
            declared.into_keys().collect::<BTreeSet<_>>(),
            in_path,
            "{id}"
        );
    }
}

/// The query parameters `musterd`'s routes read (`routes/tasks.rs`, `routes/projects.rs`),
/// each with whether it is required.
#[test]
fn each_operation_takes_its_query_parameters() {
    let expected: BTreeMap<&str, Vec<(&str, bool)>> = [
        (
            "readyTasks",
            vec![
                ("by", false),
                ("label", false),
                ("limit", false),
                ("project", false),
            ],
        ),
        (
            "listTasks",
            vec![
                ("after", false),
                ("claimed_by", false),
                ("label", false),
                ("limit", false),
                ("project", false),
                ("status", false),
            ],
        ),
        (
            "searchTasks",
            vec![
                ("limit", false),
                ("project", false),
                ("q", true),
                ("similar", false),
            ],
        ),
        (
            "showTask",
            vec![
                ("events", false),
                ("events_after", false),
                ("events_limit", false),
                ("notes", false),
                ("notes_after", false),
                ("notes_limit", false),
                ("outside", false),
            ],
        ),
        (
            "exportTasks",
            vec![("procedures", false), ("project", false)],
        ),
        ("getProcedure", vec![("version", false)]),
        (
            "listRuns",
            vec![("procedure", false), ("project", false), ("step", false)],
        ),
        ("graphTask", vec![("depth", false)]),
        ("graphProject", vec![("frontier", false), ("hops", false)]),
        (
            "getRoadmap",
            vec![
                ("at", false),
                ("closed", false),
                ("since", false),
                ("summary", false),
                ("under", false),
            ],
        ),
        ("listEvents", vec![("after", false), ("limit", false)]),
        ("importTasks", vec![("from", false), ("project", false)]),
        ("unsubscribe", vec![("project", false)]),
        ("listInbox", vec![("after", false), ("wait", false)]),
        ("listAgents", vec![("retired", false)]),
        ("listMachines", vec![("since", false)]),
    ]
    .into();
    let document = document();
    for (id, f) in by_id(&document) {
        let got: Vec<_> = parameters(&document, f.operation, "query")
            .into_iter()
            .collect();
        assert_eq!(got, expected.get(id).cloned().unwrap_or_default(), "{id}");
    }
}

/// The document declares the query parameters `muster-api` gives each operation, as it
/// gives them: the CLI's contract tests check requests against those, so the two can't
/// say different things.
#[test]
fn the_query_parameters_are_muster_apis() {
    let document = document();
    let operations = by_id(&document);
    for op in OPERATIONS {
        let declared = serde_json::to_value(op.query_parameters()).unwrap();
        let in_document: Vec<&Value> = operations[op.id].operation["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["in"] == "query")
            .collect();
        let declared: Vec<&Value> = declared.as_array().unwrap().iter().collect();
        assert_eq!(in_document, declared, "{}", op.id);
    }
}

#[test]
fn a_body_with_no_required_field_may_be_left_out() {
    let document = document();
    let required: BTreeMap<_, _> = by_id(&document)
        .into_iter()
        .filter(|(_, f)| !f.operation["requestBody"].is_null())
        .map(|(id, f)| {
            (
                id,
                f.operation["requestBody"]["required"].as_bool().unwrap(),
            )
        })
        .collect();
    let optional: BTreeSet<_> = required
        .iter()
        .filter(|(_, required)| !**required)
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(
        optional,
        // A subscription with no body is the caller's, to every project, with the default
        // notices.
        [
            "claimNext",
            "claimTask",
            "deferTask",
            "editTask",
            "subscribe"
        ]
        .into()
    );
    assert!(required["createTask"] && required["importTasks"]);
}

#[test]
fn the_stream_and_the_export_describe_each_item() {
    let document = document();
    let found = by_id(&document);
    let content = |id: &str| &found[id].operation["responses"]["200"]["content"];

    let event = &content("streamEvents")["text/event-stream"]["itemSchema"];
    assert_eq!(event["required"], serde_json::json!(["id", "data"]));
    assert_eq!(event["properties"]["data"]["type"], "string");
    assert_eq!(
        event["properties"]["data"]["contentMediaType"],
        "application/json"
    );
    assert_eq!(
        event["properties"]["data"]["contentSchema"]["$ref"],
        "#/components/schemas/StreamItem"
    );
    // The SSE `id` is the item's cursor, which `Last-Event-ID` sends back to resume.
    assert_eq!(
        event["properties"]["id"],
        document["components"]["schemas"]["StreamItem"]["properties"]["cursor"]
    );
    let resume = parameters(&document, found["streamEvents"].operation, "header");
    assert_eq!(resume.get("Last-Event-ID"), Some(&false));

    let export = &content("exportTasks")["application/x-ndjson"];
    assert_eq!(
        export["itemSchema"]["$ref"],
        "#/components/schemas/ExportLine"
    );
    assert!(export["schema"].is_null(), "{export}");

    // An import takes an export's lines, a Beads file's, or a plan, which is one text.
    let import = &found["importTasks"].operation["requestBody"]["content"];
    for (media, item) in [
        ("application/x-ndjson", "ExportLine"),
        ("application/x-beads-ndjson", "BeadsIssue"),
    ] {
        assert_eq!(
            import[media]["itemSchema"]["$ref"],
            format!("#/components/schemas/{item}")
        );
        assert!(import[media]["schema"].is_null(), "{import}");
    }
    assert_eq!(import["text/markdown"]["schema"]["type"], "string");
}

/// Every `$ref` in `value`.
fn references(value: &Value, into: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                match inner.as_str() {
                    Some(reference) if key == "$ref" => into.push(reference.to_owned()),
                    _ => references(inner, into),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|i| references(i, into)),
        _ => {}
    }
}

#[test]
fn every_reference_resolves_inside_the_document() {
    let document = document();
    let mut all = Vec::new();
    references(&document, &mut all);
    assert!(all.len() > OPERATIONS.len(), "{} references", all.len());
    for reference in all {
        let pointer = reference.strip_prefix('#').unwrap();
        assert!(document.pointer(pointer).is_some(), "{reference}");
    }
}

// ---- A table the document can't be made from ----------------------------------------

/// [`OPERATIONS`] with `change` made to the operation `id`.
fn changed(id: &str, change: impl Fn(&mut Operation)) -> Vec<Operation> {
    let mut table = OPERATIONS.to_vec();
    change(table.iter_mut().find(|op| op.id == id).unwrap());
    table
}

fn refusal(table: &[Operation]) -> String {
    let Err(error) = build_from(table) else {
        panic!("a document was built");
    };
    format!("{error:#}")
}

#[test]
fn a_table_the_document_cant_follow_is_refused() {
    assert!(build_from(OPERATIONS).is_ok());

    let unknown = changed("showTask", |op| op.response = Some("NoSuchView"));
    assert!(refusal(&unknown).contains("no schema NoSuchView"));
    let unknown = changed("addNote", |op| op.body = Some("NoSuchBody"));
    assert!(refusal(&unknown).contains("no schema NoSuchBody"));

    let placeholder = changed("showTask", |op| op.path = "/tasks/{number}");
    assert!(refusal(&placeholder).contains("{number}"));

    let twice = changed("listTasks", |op| op.path = "/ready");
    assert!(refusal(&twice).contains("same method and path"));

    // An operation xtask knows by name, renamed in the table, in each of its lists. (The
    // query parameters are `muster-api`'s, which checks its own names against the table.)
    for id in ["createTask", "streamEvents"] {
        let renamed = changed(id, |op| op.id = "renamed");
        assert!(refusal(&renamed).contains(id), "{id}");
    }

    let silent = changed("addNote", |op| op.response = None);
    assert!(refusal(&silent).contains("listed as creating"));
}

// ---- The check ----------------------------------------------------------------------

#[test]
fn the_check_passes_the_generated_text_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("openapi.yaml");
    let generated = yaml().unwrap();

    let missing = check(&file, &generated).unwrap_err().to_string();
    assert!(missing.contains("is missing"), "{missing}");

    std::fs::write(&file, &generated).unwrap();
    check(&file, &generated).unwrap();

    // One byte more, in each place a careless comparison could overlook.
    for stale in [
        format!("{generated}\n"),
        generated.trim_end().to_owned(),
        generated.replacen('\n', "\r\n", 1),
    ] {
        std::fs::write(&file, &stale).unwrap();
        let refused = check(&file, &generated).unwrap_err().to_string();
        assert!(refused.contains("differs"), "{refused}");
    }

    // A file that can't be read is an error, not a missing file or a match.
    let refused = check(dir.path(), &generated).unwrap_err().to_string();
    assert!(refused.contains("can't read"), "{refused}");
}

proptest! {
    #![proptest_config(Config {
        cases: 128,
        rng_seed: RngSeed::Fixed(0x00D4),
        failure_persistence: None,
        ..Config::default()
    })]

    /// Whichever line of the file is lost, doubled or edited, there is a difference, and
    /// the diff shows the line the code generates or the one the file has.
    #[test]
    fn any_changed_line_is_in_the_diff(at in any::<prop::sample::Index>(), how in 0..3_u8) {
        let generated = yaml().unwrap();
        let mut lines: Vec<String> = generated.lines().map(str::to_owned).collect();
        let at = at.index(lines.len());
        let original = lines[at].clone();
        let shown = match how {
            0 => {
                lines.remove(at);
                format!("+{original}")
            }
            1 => {
                lines.insert(at, original.clone());
                format!("-{original}")
            }
            _ => {
                lines[at].push_str(" edited");
                format!("-{original} edited")
            }
        };
        let committed = lines.join("\n") + "\n";
        let diff = difference(&committed, &generated);
        prop_assert!(diff.is_some());
        let diff = diff.unwrap_or_default();
        prop_assert!(diff.lines().any(|l| l == shown), "{shown:?} not in:\n{diff}");
        prop_assert_eq!(difference(&generated, &generated), None);
    }
}

/// A `muster` webhook's batch is described under `webhooks`, signed, with no machine token,
/// and is no `/v1` operation.
#[test]
fn the_muster_webhook_is_described_under_webhooks() {
    let document = document();
    let hook = &document["webhooks"]["noticesPushed"]["post"];
    assert_eq!(hook["operationId"], "noticesPushed");
    assert_eq!(
        hook["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/NoticeBatch"
    );
    assert_eq!(hook["requestBody"]["required"], true);
    let signature = &hook["parameters"][0];
    assert_eq!(
        (
            signature["name"].clone(),
            signature["in"].clone(),
            signature["required"].clone()
        ),
        (json!("Muster-Signature"), json!("header"), json!(true))
    );
    assert_eq!(hook["security"], json!([]));
    assert!(hook["responses"]["2XX"].is_object());
    assert!(
        !OPERATIONS.iter().any(|op| op.id == "noticesPushed"),
        "the webhook is musterd's request, not an operation it serves"
    );
}
