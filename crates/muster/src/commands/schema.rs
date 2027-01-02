//! `muster schema NAME`: the JSON Schema of a command's `--json` output.
//!
//! The schemas are `muster-api`'s own, the ones `openapi.yaml` is generated from
//! ([`muster_api::openapi`]), so what a script validates against is what the server
//! promises. `NAME` is the command whose output it is (`claim`, `project-list`), `task`
//! for a task as every command that prints one gives it, or `problem` for what goes to
//! stderr with `--json`.
//!
//! The document is a JSON Schema (2020-12) of its own: a `$ref` to the output's schema,
//! and the `components.schemas` it reaches, so every `$ref` in it resolves within it.
//!
//! One output is no answer of the API's: `roadmap --all`, which the CLI puts together from
//! several. Its schemas are the command's ([`super::roadmap::list`]), over the API's own.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use super::Output;
use super::shared::{self, CommandError, Host};
use crate::cli::SchemaArgs;
use crate::error::CliError;

/// The dialect the printed documents are written in. OpenAPI 3.1's and 3.2's schema
/// objects are JSON Schema 2020-12.
pub const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

/// Where a `$ref` to a schema starts.
const REF_PREFIX: &str = "#/components/schemas/";

/// Every name `muster schema` takes, and the schema it prints: `muster-api`'s, or for
/// `roadmap-all`, which is `roadmap --all`'s, the command's own. A command's
/// name is the command line without its flags, joined by `-`: `project-list`. `watch-show`
/// is `watch --show`'s, whose output isn't `watch`'s.
///
/// `unlink` is here although the API answers it with 204 (no body): the CLI prints the
/// link it removed, a [`LinkView`](muster_api::LinkView). `procedure-list-runs` is
/// `procedure list --runs`'s, whose output isn't `procedure list`'s; `procedure` and `run`
/// are a definition and a run, as `task` is a task.
const NAMES: &[(&str, &str)] = &[
    ("ready", "TaskList"),
    ("list", "TaskList"),
    ("search", "SearchResults"),
    ("show", "TaskDetail"),
    ("graph", "Graph"),
    ("roadmap", "RoadmapView"),
    ("roadmap-all", "RoadmapList"),
    ("roadmap-init", "RoadmapChanges"),
    ("roadmap-place", "RoadmapChanges"),
    ("roadmap-replace", "RoadmapChanges"),
    ("roadmap-apply", "RoadmapChanges"),
    ("create", "CreatedTaskView"),
    ("edit", "TaskView"),
    ("link", "LinkView"),
    ("unlink", "LinkView"),
    ("claim", "ClaimResponse"),
    ("renew", "RenewResponse"),
    ("release", "TaskView"),
    ("close", "TaskView"),
    ("block", "TaskView"),
    ("unblock", "TaskView"),
    ("reopen", "TaskView"),
    ("defer", "TaskView"),
    ("note", "NoteView"),
    ("watch", "SubscriptionView"),
    ("watch-show", "SubscriptionList"),
    ("inbox", "InboxPage"),
    ("push", "PushView"),
    ("agents", "AgentList"),
    ("host-report", "MachineView"),
    ("host-list", "MachineList"),
    ("project-add", "ProjectView"),
    ("project-list", "ProjectList"),
    ("project-map", "ProjectView"),
    ("project-graph", "ProjectGraph"),
    ("procedure-define", "ProcedureView"),
    ("procedure-list", "ProcedureList"),
    ("procedure-list-runs", "RunList"),
    ("procedure-show", "ProcedureView"),
    ("procedure-start", "TaskView"),
    ("procedure-detach", "TaskView"),
    ("procedure-gate", "GateView"),
    ("step-pass", "TaskView"),
    ("step-fail", "TaskView"),
    ("step-head", "TaskView"),
    ("step-retry", "TaskView"),
    ("decision-raise", "DecisionView"),
    ("decision-answer", "DecisionView"),
    ("import", "ImportReport"),
    ("export", "ExportLine"),
    ("status", "ServerStatus"),
    ("doctor", "DoctorReport"),
    ("task", "TaskView"),
    ("procedure", "ProcedureView"),
    ("run", "RunView"),
    ("problem", "Problem"),
];

/// Every name `muster schema` takes, in the order the documentation lists them.
pub fn names() -> Vec<&'static str> {
    NAMES.iter().map(|(name, _)| *name).collect()
}

/// The name of the schema `name` prints, if `name` is one.
pub fn component(name: &str) -> Option<&'static str> {
    NAMES.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
}

/// The schema document for `name`: a `$ref` to its component, and the components it
/// reaches.
///
/// # Errors
/// [`CommandError::UnknownSchema`] when `name` is not one of [`names`].
///
/// # Panics
/// When there is no schema that a name in the table points at: a bug the tests catch.
pub fn document(name: &str) -> Result<Value, CommandError> {
    let root = component(name).ok_or_else(|| CommandError::UnknownSchema {
        name: name.to_owned(),
    })?;
    let mut api = serde_json::to_value(muster_api::openapi()).expect("the spec is JSON");
    let all = api["components"]["schemas"]
        .as_object_mut()
        .expect("the spec has schemas");
    all.extend(super::roadmap::list::schemas());
    let mut reached = BTreeSet::new();
    let mut todo = vec![root.to_owned()];
    while let Some(next) = todo.pop() {
        if reached.insert(next.clone()) {
            let schema = all
                .get(&next)
                .unwrap_or_else(|| panic!("there is no schema `{next}`"));
            references(schema, &mut todo);
        }
    }
    let schemas: Map<String, Value> = reached
        .into_iter()
        .map(|n| {
            let schema = all[&n].clone();
            (n, schema)
        })
        .collect();
    Ok(json!({
        "$schema": DIALECT,
        "$id": format!("https://muster.local/schema/{name}"),
        "$ref": format!("{REF_PREFIX}{root}"),
        "components": { "schemas": schemas },
    }))
}

/// Every schema `value` refers to.
fn references(value: &Value, into: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                match inner {
                    Value::String(target) if key == "$ref" => {
                        into.extend(target.strip_prefix(REF_PREFIX).map(str::to_owned));
                    }
                    _ => references(inner, into),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|i| references(i, into)),
        _ => {}
    }
}

/// Runs the command.
///
/// # Errors
/// Exit 1 for a name that names no output.
pub fn run(args: &SchemaArgs) -> Result<(), CliError> {
    shared::with_stdio(None, |host| execute(args, host))
}

pub(super) fn execute(args: &SchemaArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let document = document(&args.name)?;
    // A schema is JSON whether or not `--json` was given.
    host.emit(Output::Json, &document, |_| Ok(()))
}

#[cfg(test)]
mod tests {
    use muster_api::OPERATIONS;
    use muster_core::ExitCode;

    use super::*;

    fn printed(name: &str) -> Result<Value, CliError> {
        let mut out = Vec::new();
        let mut input = &b""[..];
        let dir = std::env::temp_dir();
        let mut host = Host {
            stdin: &mut input,
            stdout: &mut out,
            stderr: &mut std::io::sink(),
            dir: &dir,
            cache: None,
        };
        execute(
            &SchemaArgs {
                name: name.to_owned(),
            },
            &mut host,
        )?;
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.ends_with('\n') && text.matches('\n').count() == 1,
            "{text:?}"
        );
        Ok(serde_json::from_str(&text).unwrap())
    }

    #[test]
    fn every_name_prints_a_document_whose_refs_all_resolve_inside_it() {
        for name in names() {
            let doc = printed(name).unwrap();
            let schemas = doc["components"]["schemas"].as_object().unwrap();
            let mut refs = Vec::new();
            references(&doc, &mut refs);
            assert!(!refs.is_empty(), "{name}");
            for r in refs {
                assert!(
                    schemas.contains_key(&r),
                    "{name}: `{r}` is not in the document"
                );
            }
            let root = doc["$ref"].as_str().unwrap();
            assert_eq!(root, format!("{REF_PREFIX}{}", component(name).unwrap()));
        }
    }

    /// The command's own schemas are beside the API's and never in place of one.
    #[test]
    fn the_schemas_made_here_take_no_name_of_the_apis() {
        let api = serde_json::to_value(muster_api::openapi()).unwrap();
        let own = super::super::roadmap::list::schemas();
        assert_eq!(own.len(), 3);
        for name in own.keys() {
            assert!(api["components"]["schemas"].get(name).is_none(), "{name}");
        }
    }

    #[test]
    fn a_name_that_names_nothing_is_bad_input_and_lists_the_names() {
        let e = printed("claims").unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        let detail = e.problem().detail().to_owned();
        assert!(detail.contains("`claims`"), "{detail}");
        for name in names() {
            assert!(detail.contains(name), "{name}: {detail}");
        }
    }

    /// The table can't drift from the API: every operation's response is the schema of
    /// its command's name, and the one operation with no body (`unlink`) is named.
    #[test]
    fn every_operation_of_the_api_has_its_commands_name() {
        for op in OPERATIONS {
            // `show --events` and `watch --off` are flags of a command named by its words.
            let words: Vec<&str> = op
                .command
                .split(' ')
                .take_while(|w| !w.starts_with("--"))
                .collect();
            // `watch --show` prints the caller's subscriptions, not `watch`'s one: its own
            // name, `watch-show`.
            // `procedure list --runs` prints the runs, not the procedures: its own name too.
            let name = match op.id {
                "listSubscriptions" => "watch-show".to_owned(),
                "listRuns" => "procedure-list-runs".to_owned(),
                _ => words.join("-"),
            };
            // `reportStep` is four commands, `step pass|fail|head|retry`, each printing the
            // task it answers with.
            if op.id == "reportStep" {
                for verb in ["pass", "fail", "head", "retry"] {
                    let name = format!("step-{verb}");
                    assert_eq!(component(&name), op.response, "{name}");
                }
                assert_eq!(component("step"), None, "`step` is no command line");
                continue;
            }
            let known = component(&name);
            match op.response {
                // `show --events` folds the events into the task's `TaskDetail`,
                // `watch` prints the stream's items, not the subscription it makes, and
                // `inbox` prints the page it read, not the read position it advances.
                Some(_) if matches!(op.id, "listEvents" | "streamEvents" | "markInboxRead") => {
                    assert!(known.is_some(), "{name}");
                }
                Some(response) => assert_eq!(known, Some(response), "{} ({name})", op.id),
                None => assert!(known.is_some(), "{} ({name}) prints something", op.id),
            }
        }
        assert_eq!(component("unlink"), Some("LinkView"));
        // Three more command lines send `roadmap apply`'s request.
        for change in ["roadmap-init", "roadmap-place", "roadmap-replace"] {
            assert_eq!(component(change), component("roadmap-apply"), "{change}");
        }
        assert_eq!(component("procedure"), Some("ProcedureView"));
        assert_eq!(component("run"), Some("RunView"));
    }
}
