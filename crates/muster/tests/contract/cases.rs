//! See `main.rs`.

use muster_testkit::net::RefusingPort;
use serde_json::Value;

use super::golden;
use super::rig::{MACHINE_TOKEN, Rig, Run, Stub};
use super::validate::validate;

/// The golden of `muster schema`, which is not a server's answer and has no schema of its
/// own.
pub(super) const SCHEMA_GOLDEN: &str = "schema";

/// The golden of `muster export`, which prints JSONL (one `ExportLine` per line) rather
/// than one JSON document.
pub(super) const EXPORT_GOLDEN: &str = "export";

/// Every golden but that: its name, the schema its document has, and the exit code.
pub(super) const GOLDENS: &[(&str, &str, i32)] = &GOLDEN_TABLE;

/// Runs `case` on a fresh rig, and checks what it printed: the exit code, the document
/// against its schema and against its golden.
#[track_caller]
fn check(name: &str, schema: &str, exit: i32, case: impl FnOnce(&Rig) -> Run) {
    let rig = Rig::new();
    let run = case(&rig);
    assert_eq!(run.code, exit, "{run:?}");
    let live = if exit == 0 {
        run.document()
    } else {
        run.problem()
    };
    // The document, as printed, is what the schema describes.
    let doc = muster::commands::schema::document(schema).unwrap();
    validate(
        &doc,
        &doc["$ref"]
            .as_str()
            .map(|r| serde_json::json!({"$ref": r}))
            .unwrap(),
        &live,
    )
    .unwrap_or_else(|e| panic!("{name} against `muster schema {schema}`: {e}\n{live}"));
    if exit != 0 {
        assert_eq!(live["code"], exit, "the problem's code is the exit code");
    }
    golden::check(name, &golden::redact(&live));
}

/// What a case does to a rig, and the run whose output is checked.
pub(super) type Case = fn(&Rig) -> Run;

macro_rules! cases {
    ($( $test:ident: $name:literal, $schema:literal, $exit:literal, |$rig:ident| $body:block )*) => {
        const GOLDEN_TABLE: [(&str, &str, i32); { [$($name),*].len() }] = [$(($name, $schema, $exit)),*];
        /// Every case, by its golden's name, for the tests that run them all again.
        pub(super) const CASES: [(&str, Case); { [$($name),*].len() }] = [$(
            ($name, {
                fn $test($rig: &Rig) -> Run $body
                $test
            })
        ),*];
        $(
            #[test]
            fn $test() {
                let (_, case) = CASES.iter().find(|(name, _)| *name == $name).unwrap();
                check($name, $schema, $exit, case);
            }
        )*
    };
}

/// A Linux machine's reading with a GPU, as `muster host report --reading -` takes it.
const READING: &str = r#"{
    "cpus": 16, "load": 2.5, "cpu_pressure": 1.25,
    "memory_total_mib": 64000, "memory_available_mib": 20000, "memory_pressure": 0.25,
    "swap_total_mib": 8192, "swap_used_mib": 100,
    "disk_total_mib": 1900000, "disk_free_mib": 700000,
    "gpus": [{"busy_percent": 87, "memory_used_mib": 6000, "memory_total_mib": 8192}]
}"#;

/// A project with one task, `uwb-1`, and a second, `uwb-2`.
fn two_tasks(r: &Rig) {
    r.add_project("uwb");
    r.create("uwb", "Fix the relay");
    r.create("uwb", "Tune the filter");
}

/// Project `uwb` with a plan: `uwb-1` is its root, `uwb-2` a phase with a gate that has `uwb-4` and
/// `uwb-5`, and `uwb-3` a standing phase. `uwb-6` is in no plan. `uwb-4` is claimed.
pub(super) fn plan(r: &Rig) {
    r.add_project("uwb");
    r.json(&["--project", "uwb", "roadmap", "init", "UWB"]);
    for (title, more) in [
        (
            "Phase 1: one gateway",
            &["--kind", "epic", "--acceptance", "no frame lost"][..],
        ),
        ("Upkeep", &["--kind", "epic"]),
    ] {
        let mut args = vec!["--project", "uwb", "create", title, "--parent", "uwb-1"];
        args.extend_from_slice(more);
        r.json(&args);
    }
    for title in ["Fix the relay", "Tune the filter"] {
        r.json(&["--project", "uwb", "create", title, "--parent", "uwb-2"]);
    }
    r.create("uwb", "Bump the crate");
    r.claim("w-1", "uwb-4");
}

/// Fix the response so the test only depends on the CLI, even if a busy index would skip
/// the optional lookup during a real create.
fn create_with_matches(r: &Rig) -> Stub {
    let stub = Stub::answering(
        "201 Created",
        &[
            ("Content-Type", "application/json"),
            ("Muster-API-Version", "1"),
            ("Muster-Min-CLI-Version", "0.1.0"),
        ],
        include_str!("../../../../tests/golden/create-similar.json"),
    );
    r.point_at(&stub.url, MACHINE_TOKEN);
    stub
}

cases! {
    import: "import", "import", 0, |r| {
        let path = golden::dir().canonicalize().unwrap().join("export.jsonl");
        r.run(&["--json", "import", path.to_str().unwrap()])
    }
    import_beads: "import-beads", "import", 0, |r| {
        let path = golden::dir().canonicalize().unwrap().join("../fixtures/import/beads.jsonl");
        r.run(&[
            "--json", "--project", "relay", "import", "--from", "beads", path.to_str().unwrap(),
        ])
    }
    ready: "ready", "ready", 0, |r| {
        // No `--project`, and no repo: every project's ready tasks.
        two_tasks(r);
        r.add_project("web");
        r.create("web", "Ship the page");
        r.run(&["--json", "ready"])
    }
    show: "show", "show", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "link", "uwb-1", "blocks", "uwb-2"]);
        r.run_with(&["--json", "note", "uwb-1", "--kind", "finding"], "It drops frames.", &[]);
        r.run(&["--json", "show", "uwb-1", "--notes", "--events"])
    }
    graph: "graph", "graph", 0, |r| {
        two_tasks(r);
        r.create("uwb", "Ship the release");
        r.json(&["link", "uwb-1", "blocks", "uwb-2"]);
        r.json(&["link", "uwb-2", "blocks", "uwb-3"]);
        r.run(&["--json", "graph", "uwb-2", "--depth", "1"])
    }
    roadmap: "roadmap", "roadmap", 0, |r| {
        plan(r);
        r.run(&["--json", "--project", "uwb", "roadmap"])
    }
    roadmap_since: "roadmap-since", "roadmap", 0, |r| {
        plan(r);
        r.json(&["roadmap", "replace", "uwb-5", "--with", "uwb-6", "--reason", "the crate does it"]);
        r.run(&["--json", "--project", "uwb", "roadmap", "--since", "2026-11-24T00:00:00.08Z"])
    }
    // With no project to show, as with `--all`.
    roadmap_all: "roadmap-all", "roadmap-all", 0, |r| {
        plan(r);
        r.add_project("web");
        r.json(&["--agent", "orch", "--project", "uwb", "watch"]);
        r.run(&["--json", "roadmap"])
    }
    roadmap_init: "roadmap-init", "roadmap-init", 0, |r| {
        r.add_project("uwb");
        for title in ["Phase 1", "Phase 2"] {
            r.json(&["--project", "uwb", "create", title, "--kind", "epic"]);
        }
        r.run(&["--json", "--project", "uwb", "roadmap", "init", "UWB", "--adopt"])
    }
    roadmap_place: "roadmap-place", "roadmap-place", 0, |r| {
        plan(r);
        r.run(&["--json", "roadmap", "place", "uwb-6", "--before", "uwb-5", "--reason",
                "the filter needs it"])
    }
    roadmap_replace: "roadmap-replace", "roadmap-replace", 0, |r| {
        plan(r);
        r.create("uwb", "Ship the release");
        r.json(&["link", "uwb-5", "blocks", "uwb-7"]);
        r.run(&["--json", "roadmap", "replace", "uwb-5", "--with", "uwb-6", "--reason",
                "the crate does it"])
    }
    roadmap_apply: "roadmap-apply", "roadmap-apply", 0, |r| {
        plan(r);
        let changes = r#"{"reason": "the relay comes first", "changes": [
            {"change": "place", "task": "uwb-5", "under": "uwb-3"},
            {"change": "place", "task": "uwb-6", "after": "uwb-4"}]}"#;
        r.run_with(&["--json", "--project", "uwb", "roadmap", "apply", "-", "--dry-run"], changes, &[])
    }
    error_roadmap_held: "errors/3-roadmap-replace-held", "problem", 3, |r| {
        plan(r);
        r.run(&["--json", "roadmap", "replace", "uwb-4", "--with", "uwb-6", "--reason", "r"])
    }
    list: "list", "list", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "--project", "uwb", "list", "--status", "open"])
    }
    search: "search", "search", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "search", "relay"])
    }
    search_similar: "search-similar", "search", 0, |_r| {
        let scratch = tempfile::tempdir().unwrap();
        let r = Rig::indexed(&scratch.path().join("search"));
        r.add_project("uwb");
        r.create("uwb", "Fix the relay");
        r.create("uwb", "Fix the relay timeout");
        let env = [("MUSTER_PROJECT", "uwb")];
        let search = |limit| r.run_with(
            &["--json", "search", "--similar", "Fix the relay timeout", "--limit", limit],
            "",
            &env,
        );
        let all = search("500").document();
        assert_eq!(all["hits"].as_array().unwrap().len(), 2);
        search("1")
    }
    search_similar_empty: "search-similar-empty", "search", 0, |_r| {
        let scratch = tempfile::tempdir().unwrap();
        let r = Rig::indexed(&scratch.path().join("search"));
        r.add_project("uwb");
        r.create("uwb", "Fix the relay");
        r.run(&["--json", "--project", "uwb", "search", "--similar", "Tune the filter"])
    }
    create: "create", "create", 0, |r| {
        r.add_project("uwb");
        r.run_with(
            &["--json", "--project", "uwb", "create", "Fix the relay", "--body", "-", "--kind", "bug",
              "-p", "1", "--label", "relay", "--acceptance", "no drops"],
            "It drops frames.",
            &[],
        )
    }
    create_similar: "create-similar", "create", 0, |r| {
        let _stub = create_with_matches(r);
        r.run(&["--json", "--project", "uwb", "create", "Fix the relay"])
    }
    edit: "edit", "edit", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "edit", "uwb-1", "--title", "Fix the relay", "-p", "0", "--label", "+ui"])
    }
    link: "link", "link", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "link", "uwb-1", "blocks", "uwb-2"])
    }
    unlink: "unlink", "unlink", 0, |r| {
        two_tasks(r);
        r.json(&["link", "uwb-1", "blocks", "uwb-2"]);
        r.run(&["--json", "unlink", "uwb-1", "blocks", "uwb-2"])
    }
    claim: "claim", "claim", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "--agent", "w-1", "claim", "uwb-2", "--lease", "15m"])
    }
    claim_next: "claim-next", "claim", 0, |r| {
        // No id, no project: the top ready task of any project.
        two_tasks(r);
        r.run(&["--json", "--agent", "w-1", "claim"])
    }
    renew: "renew", "renew", 0, |r| {
        two_tasks(r);
        let token = r.claim("w-1", "uwb-1");
        r.run(&["--json", "--agent", "w-1", "renew", "uwb-1", "--token", &token, "--lease", "30m"])
    }
    release: "release", "release", 0, |r| {
        two_tasks(r);
        let token = r.claim("w-1", "uwb-1");
        r.run_with(&["--json", "--agent", "w-1", "release", "uwb-1", "--token", &token, "--note", "-"], "Handing back.", &[])
    }
    close: "close", "close", 0, |r| {
        two_tasks(r);
        let token = r.claim("w-1", "uwb-1");
        r.run_with(
            &["--json", "--agent", "w-1", "close", "uwb-1", "--token", &token, "--outcome", "done", "--report", "-"],
            "Done, with tests.",
            &[],
        )
    }
    close_duplicate: "close-duplicate", "close", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "close", "uwb-1", "--duplicate-of", "uwb-2"])
    }
    block: "block", "block", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "block", "uwb-1", "--on", "external", "--reason", "waiting for the vendor"])
    }
    unblock: "unblock", "unblock", 0, |r| {
        two_tasks(r);
        r.json(&["block", "uwb-1", "--on", "person", "--reason", "r"]);
        r.run(&["--json", "unblock", "uwb-1"])
    }
    reopen: "reopen", "reopen", 0, |r| {
        two_tasks(r);
        r.json(&["close", "uwb-1", "--force", "--outcome", "wontfix"]);
        r.run(&["--json", "reopen", "uwb-1", "--why", "it came back"])
    }
    defer: "defer", "defer", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "defer", "uwb-1", "--until", "2027-01-01"])
    }
    note: "note", "note", 0, |r| {
        two_tasks(r);
        r.run_with(&["--json", "note", "uwb-1", "--kind", "question"], "Which relay?", &[])
    }
    watch: "watch", "watch", 0, |r| {
        r.add_project("uwb");
        r.run(&["--json", "--agent", "orch", "--project", "uwb", "watch", "--notice", "claimed",
                "--until", "2027-01-01"])
    }
    watch_add: "watch-add", "watch", 0, |r| {
        r.add_project("uwb");
        r.run(&["--json", "--agent", "orch", "--project", "uwb", "watch", "--notice", "health",
                "--until", "2027-01-01"]);
        r.run(&["--json", "--agent", "orch", "--project", "uwb", "watch", "--add"])
    }
    inbox: "inbox", "inbox", 0, |r| {
        r.notices_for("mac:w-1");
        r.run(&["--json", "--agent", "w-1", "inbox"])
    }
    push: "push", "push", 0, |r| {
        r.run(&["--json", "--agent", "w-1", "push", "rex"])
    }
    push_show: "push-show", "push", 0, |r| {
        r.run(&["--json", "--agent", "w-1", "push", "rex"]);
        r.run(&["--json", "--agent", "w-1", "push", "--show"])
    }
    push_if_unset: "push-if-unset", "push", 0, |r| {
        r.run(&["--json", "--agent", "w-1", "push", "rex", "--if-unset"])
    }
    host_report: "host-report", "host-report", 0, |r| {
        r.run_with(&["--json", "host", "report", "--reading", "-"], READING, &[])
    }
    // The second report is within 30 s of the first, so one sample is kept.
    host_list: "host-list", "host-list", 0, |r| {
        r.run_with(&["--json", "host", "report", "--reading", "-"], READING, &[]);
        r.run_with(&["--json", "host", "report", "--reading", "-"], READING, &[]);
        r.run(&["--json", "host", "list"])
    }
    error_bad_input_machine_report: "errors/1-host-report-bad-figure", "problem", 1, |r| {
        r.run_with(
            &["--json", "host", "report", "--reading", "-"],
            &READING.replace("\"swap_used_mib\": 100", "\"swap_used_mib\": 9000"),
            &[],
        )
    }
    agents: "agents", "agents", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "--agent", "w-1", "claim", "uwb-1"]);
        r.run(&["--json", "--agent", "w-1", "--project", "uwb", "watch"]);
        r.run(&["--json", "watch"]);
        r.run(&["--json", "agents"])
    }
    watch_show: "watch-show", "watch-show", 0, |r| {
        r.add_project("uwb");
        r.run(&["--json", "--agent", "orch", "--project", "uwb", "watch"]);
        r.run(&["--json", "--agent", "orch", "watch", "--notice", "health",
                "--until", "2027-01-01"]);
        r.run(&["--json", "--agent", "orch", "watch", "--show"])
    }
    project_add: "project-add", "project-add", 0, |r| {
        r.run(&["--json", "project", "add", "uwb", "--name", "UWB"])
    }
    project_list: "project-list", "project-list", 0, |r| {
        r.add_project("uwb");
        r.add_project("web");
        r.run(&["--json", "project", "list"])
    }
    project_graph: "project-graph", "project-graph", 0, |r| {
        two_tasks(r);
        r.create("uwb", "Ship the release");
        r.run(&["--json", "--project", "uwb", "create", "Relay", "--kind", "epic"]);
        r.json(&["link", "uwb-4", "parent_of", "uwb-1"]);
        r.json(&["link", "uwb-1", "blocks", "uwb-2"]);
        r.json(&["link", "uwb-2", "blocks", "uwb-3"]);
        r.run(&["--json", "project", "graph", "uwb", "--frontier", "ready", "--hops", "1"])
    }
    project_map: "project-map", "project-map", 0, |r| {
        r.add_project("uwb");
        r.init_repo("git@github.com:aacruzgon/uwb.git");
        r.run(&["--json", "project", "map", "uwb"])
    }
    doctor: "doctor", "doctor", 0, |r| {
        // Both views accept extra fields, so the fixture can answer /status and /doctor
        // with the same JSON. Real /doctor answers are covered by musterd's contract test.
        let response = serde_json::json!({
            "api_version": 1,
            "schema_version": 2,
            "server_version": "0.2.0",
            "surrealdb_version": "4.0.1",
            "min_cli_version": "0.2.0",
            "now": jiff::Timestamp::now(),
            "checks": [
                {
                    "check": "read_latency",
                    "level": "ok",
                    "detail": "ready p95 24 ms (1520 requests); show: too few requests to judge p95 (37)"
                },
                {
                    "check": "write_latency_p99",
                    "level": "warn",
                    "detail": "claim p99 215 ms (240 requests); close: too few requests to judge p99 (0)"
                }
            ]
        });
        let stub = Stub::answering(
            "200 OK",
            &[
                ("Content-Type", "application/json"),
                ("Muster-API-Version", "1"),
                ("Muster-Schema-Version", "2"),
                ("Muster-Min-CLI-Version", "0.1.0"),
            ],
            &response.to_string(),
        );
        r.point_at(&stub.url, MACHINE_TOKEN);
        r.run(&["--json", "doctor"])
    }
    status: "status", "status", 0, |r| {
        two_tasks(r);
        r.run(&["--json", "status"])
    }

    error_bad_input_nothing_to_change: "errors/1-edit-nothing-to-change", "problem", 1, |r| {
        two_tasks(r);
        r.run(&["--json", "edit", "uwb-1"])
    }
    error_bad_input_cycle: "errors/1-link-cycle", "problem", 1, |r| {
        two_tasks(r);
        r.json(&["link", "uwb-1", "blocks", "uwb-2"]);
        r.run(&["--json", "link", "uwb-2", "blocks", "uwb-1"])
    }
    error_bad_input_duplicate_target: "errors/1-close-duplicate-target", "problem", 1, |r| {
        two_tasks(r);
        r.create("uwb", "Another report");
        r.json(&["close", "uwb-2", "--duplicate-of", "uwb-1"]);
        r.run(&["--json", "close", "uwb-3", "--duplicate-of", "uwb-2"])
    }
    error_bad_input_no_project: "errors/1-create-no-project", "problem", 1, |r| {
        r.add_project("uwb");
        r.run(&["--json", "create", "Which project?"])
    }
    error_bad_input_repo_mapped: "errors/1-project-map-held", "problem", 1, |r| {
        r.add_project("uwb");
        r.add_project("web");
        r.init_repo("git@github.com:aacruzgon/uwb.git");
        r.json(&["project", "map", "uwb"]);
        r.run(&["--json", "project", "map", "web"])
    }
    error_bad_input_bad_remote: "errors/1-project-map-bad-remote", "problem", 1, |r| {
        r.add_project("uwb");
        r.init_repo("file:///srv/git/uwb.git");
        r.run(&["--json", "project", "map", "uwb"])
    }
    error_bad_input_search_no_word: "errors/1-search-no-word", "problem", 1, |r| {
        r.add_project("uwb");
        r.run(&["--json", "--project", "uwb", "search", "?!"])
    }
    error_bad_input_search_only_stopwords: "errors/1-search-only-stopwords", "problem", 1, |r| {
        r.add_project("uwb");
        r.run(&["--json", "--project", "uwb", "search", "in the"])
    }
    error_search_similar_no_project: "errors/1-search-similar-no-project", "problem", 1, |r| {
        r.add_project("uwb");
        r.run(&["--json", "search", "--similar", "Fix the relay"])
    }
    error_search_similar_no_index: "errors/6-search-similar-no-index", "problem", 6, |r| {
        two_tasks(r);
        r.run(&["--json", "--project", "uwb", "search", "--similar", "Fix the relay"])
    }
    error_bad_input_command_line: "errors/1-command-line", "problem", 1, |r| {
        r.run(&["--json", "show"])
    }
    error_not_found_task: "errors/2-show-unknown-task", "problem", 2, |r| {
        two_tasks(r);
        r.run(&["--json", "show", "uwb-99"])
    }
    error_not_found_no_ready_task: "errors/2-claim-no-ready-task", "problem", 2, |r| {
        r.add_project("uwb");
        r.run(&["--json", "--agent", "w-1", "claim"])
    }
    error_already_claimed: "errors/3-claim-held", "problem", 3, |r| {
        two_tasks(r);
        r.claim("w-1", "uwb-1");
        r.run(&["--json", "--agent", "w-2", "claim", "uwb-1"])
    }
    error_lease_lost: "errors/4-renew-released", "problem", 4, |r| {
        two_tasks(r);
        let token = r.claim("w-1", "uwb-1");
        r.json(&["--agent", "w-1", "release", "uwb-1", "--token", &token]);
        r.run(&["--json", "--agent", "w-1", "renew", "uwb-1", "--token", &token])
    }
    error_busy: "errors/5-busy", "problem", 5, |r| {
        let stub = Stub::answering("503 Service Unavailable", &problem_headers(&[("Retry-After", "1")]), &problem_body(5, "the store is busy"));
        r.point_at(&stub.url, MACHINE_TOKEN);
        r.run(&["--json", "status"])
    }
    error_unreachable: "errors/6-unreachable", "problem", 6, |r| {
        // A port nothing listens on, held until the run has ended.
        let port = RefusingPort::hold();
        r.point_at(&port.url(), MACHINE_TOKEN);
        r.run(&["--json", "status"])
    }
    error_version_mismatch: "errors/7-newer-api", "problem", 7, |r| {
        let stub = Stub::answering(
            "200 OK",
            &[("Content-Type", "application/json"), ("Muster-API-Version", "2"), ("Muster-Min-CLI-Version", "0.1.0")],
            "{}",
        );
        r.point_at(&stub.url, MACHINE_TOKEN);
        r.run(&["--json", "status"])
    }
    error_unauthorized: "errors/8-wrong-machine-token", "problem", 8, |r| {
        r.point_at(r.server(), "not-this-machines-token");
        r.run(&["--json", "status"])
    }
    error_internal: "errors/9-internal", "problem", 9, |r| {
        let stub = Stub::answering(
            "500 Internal Server Error",
            &problem_headers(&[]),
            &problem_body(9, "status and claim disagree"),
        );
        r.point_at(&stub.url, MACHINE_TOKEN);
        r.run(&["--json", "status"])
    }
}

#[test]
fn create_warns_on_stderr_and_keeps_the_created_line() {
    let r = Rig::new();
    let _stub = create_with_matches(&r);
    let run = r.run(&["--project", "uwb", "create", "Fix the relay"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert_eq!(run.stdout, "created uwb-3  p2  open  Fix the relay\n");
    assert_eq!(
        run.stderr,
        concat!(
            "warning: uwb-3 looks like uwb-1 (open): Fix the relay\n",
            "  inspect:        muster show uwb-1\n",
            "  the same work?  muster close uwb-3 --duplicate-of uwb-1\n",
            "  related work?   muster link uwb-3 relates_to uwb-1\n",
            "warning: uwb-3 looks like uwb-2 (closed): Fix the relay timeout\n",
            "  inspect:        muster show uwb-2\n",
            "  the same work?  muster close uwb-3 --duplicate-of uwb-2\n",
            "  related work?   muster link uwb-3 relates_to uwb-2\n",
        ),
    );
}

/// `muster schema` is the one command that prints no server data: its golden is the
/// document itself.
#[test]
fn schema() {
    let rig = Rig::new();
    let run = rig.run(&["schema", "claim"]);
    assert_eq!(run.code, 0, "{run:?}");
    let doc: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(doc, muster::commands::schema::document("claim").unwrap());
    golden::check(SCHEMA_GOLDEN, &doc);
}

/// `muster export` prints one `ExportLine` JSON object per line (JSONL), with or without
/// `--json`, and never carries a claim token.
#[test]
fn export() {
    let r = Rig::new();
    two_tasks(&r);
    r.init_repo("git@github.com:aacruzgon/uwb.git");
    r.json(&["project", "map", "uwb"]);
    let token = r.claim("w-1", "uwb-1");
    r.json(&["link", "uwb-1", "blocks", "uwb-2"]);
    r.run_with(
        &["--json", "note", "uwb-1", "--kind", "finding"],
        "It drops frames.",
        &[],
    )
    .document();

    let run = r.run(&["export"]);
    assert_eq!(run.code, 0, "{run:?}");
    assert!(run.stderr.is_empty(), "{run:?}");
    assert!(!run.stdout.contains(&token), "claim token leaked");
    assert!(run.stdout.ends_with('\n'), "{:?}", run.stdout);

    let json_run = r.run(&["--json", "export"]);
    assert_eq!(json_run.code, 0, "{json_run:?}");
    assert_eq!(json_run.stdout, run.stdout);

    let doc = muster::commands::schema::document("export").unwrap();
    let root = serde_json::json!({"$ref": doc["$ref"]});
    let mut lines = Vec::new();
    for raw in run.stdout.lines() {
        let value: Value = serde_json::from_str(raw).unwrap();
        validate(&doc, &root, &value)
            .unwrap_or_else(|e| panic!("export against `muster schema export`: {e}\n{value}"));
        lines.push(golden::redact(&value));
    }
    assert_eq!(lines.len(), 5, "{lines:?}");
    golden::check_lines(EXPORT_GOLDEN, &lines);
}

fn problem_headers(more: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut headers = vec![
        ("Content-Type", "application/problem+json"),
        ("Muster-API-Version", "1"),
        ("Muster-Min-CLI-Version", "0.1.0"),
    ];
    headers.extend_from_slice(more);
    headers
}

fn problem_body(code: u8, detail: &str) -> String {
    let code = muster_core::ExitCode::try_from(code).unwrap();
    serde_json::to_string(&muster_api::Problem::new(code, detail).unwrap()).unwrap()
}

#[test]
fn import_timeout_explains_how_to_check_the_commit_in_both_output_modes() {
    let rig = Rig::new();
    let stub = Stub::answering(
        "503 Service Unavailable",
        &problem_headers(&[]),
        &problem_body(6, "database unavailable"),
    );
    rig.point_at(&stub.url, MACHINE_TOKEN);
    let exported = std::fs::read_to_string(golden::dir().join("export.jsonl")).unwrap();
    let file = rig.work().join("tasks.jsonl");
    std::fs::write(&file, &exported).unwrap();
    let run = rig.run(&["--json", "import", "tasks.jsonl"]);
    assert_eq!(run.code, 6);
    let problem = run.problem();
    let detail = problem["detail"].as_str().unwrap();
    assert!(
        detail.contains("muster show uwb-1") && detail.contains("retry"),
        "{detail}"
    );
    std::fs::write(&file, exported.lines().next().unwrap()).unwrap();
    let run = rig.run(&["import", "tasks.jsonl"]);
    assert_eq!(run.code, 6);
    assert!(
        run.stderr.contains("muster project list")
            && run.stderr.contains("uwb")
            && run.stderr.contains("retry"),
        "{run:?}"
    );
    assert_eq!(stub.requests(), 2);
}
