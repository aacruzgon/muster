//! See `main.rs`. The procedure commands (docs/procedures.md): `muster procedure`, `step` and
//! `decision`, `create --procedure`, and `muster run`'s `work` step, run as the binary against
//! `musterd`'s routes over the real store on a throwaway SurrealDB 4.0.1, since `MemStore`
//! keeps no runs. Each test is skipped without a `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, as CI sets.
//!
//! The goldens are checked as the other commands' are: the document against the schema
//! `muster schema` prints and against its file in `tests/golden/`. The rig's clock is stopped,
//! so the instants in them are the same on every run.

use core::fmt::Write as _;

use serde_json::{Value, json};

use super::golden;
use super::rig::{Busy, MACHINE_TOKEN, Rig, Run};
use super::validate::validate;

/// A head, as a run's evidence takes one.
pub(super) const H1: &str = "1111111111111111111111111111111111111111";
/// Another.
pub(super) const H2: &str = "2222222222222222222222222222222222222222";

/// An earlier version of the PR procedure, which starts with a GitHub issue and has an `issue`
/// step after the merge, kept to test runs of that shape; its audit's body is in a file of its own.
/// The current one is `procedures/pr.toml`.
pub(super) const PR: &str = r#"
name = "pr"
description = "A code task from claim to merge"
head = "head"
on_new_head = "ci"

[start]
evidence = { issue = "int" }

[[step]]
name = "build"
kind = "work"
evidence = { pr = "int", head = "sha", branch = "text" }
next = "ci"

[[step]]
name = "ci"
kind = "check"
by = "not_author"
evidence = { head = "sha" }
checks = ["check", "check-macos"]
next = "audit"
on_fail = "build"

[[step]]
name = "audit"
kind = "task"
task = { title = "Audit PR #{pr}: {title}", labels = ["audit"], body = "procedures/pr-audit.md", exclude = "authors" }
evidence = { head = "sha" }
next = "decisions"
on_fail = "build"

[[step]]
name = "decisions"
kind = "decision"
next = "merge"
on_fail = "build"

[[step]]
name = "merge"
kind = "record"
by = "not_author"
evidence = { merge = "sha", head = "sha" }
breach = true
next = "issue"

[[step]]
name = "issue"
kind = "record"
by = "not_author"
evidence = { issue_closed = "int" }
"#;

/// The golden cases: name, the schema of what is printed, and the exit code.
pub(super) const PROCEDURE_GOLDENS: &[(&str, &str, i32)] = &[
    ("procedure-define", "procedure-define", 0),
    ("procedure-list", "procedure-list", 0),
    ("procedure-list-runs", "procedure-list-runs", 0),
    ("procedure-show", "procedure-show", 0),
    ("procedure-start", "procedure-start", 0),
    ("procedure-detach", "procedure-detach", 0),
    ("procedure-gate", "procedure-gate", 0),
    ("create-procedure", "create", 0),
    ("step-pass", "step-pass", 0),
    ("step-fail", "step-fail", 0),
    ("step-head", "step-head", 0),
    ("step-retry", "step-retry", 0),
    ("decision-raise", "decision-raise", 0),
    ("decision-answer", "decision-answer", 0),
    ("show-procedure", "show", 0),
    ("errors/1-procedure-gate-refused", "problem", 1),
    ("errors/1-step-pass-not-at-step", "problem", 1),
    ("errors/2-procedure-show-unknown", "problem", 2),
    ("errors/4-step-pass-stale-token", "problem", 4),
];

/// A rig over the real store with project `uwb` and `pr` defined in it; `None` to skip.
pub(super) fn defined() -> Option<Rig> {
    let r = Rig::surreal()?;
    r.add_project("uwb");
    write_definition(&r);
    r.json(&["--project", "uwb", "procedure", "define", "pr.toml"]);
    Some(r)
}

/// `pr.toml` and its audit body, in the rig's working directory.
pub(super) fn write_definition(r: &Rig) {
    std::fs::write(r.work().join("pr.toml"), PR).unwrap();
    std::fs::create_dir_all(r.work().join("procedures")).unwrap();
    std::fs::write(
        r.work().join("procedures/pr-audit.md"),
        "Audit PR #{pr} at {head}.\n",
    )
    .unwrap();
}

/// `uwb-1`, following `pr` from its start.
pub(super) fn with_run(r: &Rig) {
    r.json(&[
        "--project",
        "uwb",
        "create",
        "Fix the relay",
        "--procedure",
        "pr",
        "--evidence",
        "issue=303",
    ]);
}

/// `uwb-1` passed `build` by `w-1` at [`H1`], so its run is at `ci`; `w-1`'s token.
pub(super) fn at_ci(r: &Rig) -> String {
    with_run(r);
    let token = r.claim("w-1", "uwb-1");
    pass_build(r, &token, H1);
    token
}

/// `w-1` passes `build` with its token at `head`.
pub(super) fn pass_build(r: &Rig, token: &str, head: &str) -> Value {
    let head = format!("head={head}");
    r.run_with(
        &[
            "--json",
            "--agent",
            "w-1",
            "step",
            "pass",
            "uwb-1",
            "build",
            "--token",
            token,
            "--evidence",
            "pr=17",
            "--evidence",
            &head,
            "--evidence",
            "branch=fix-relay",
            "--report",
            "-",
        ],
        "Fixed, with tests.",
        &[],
    )
    .document()
}

/// `uwb-1` at `audit`, its audit task `uwb-2` created.
pub(super) fn at_audit(r: &Rig) -> String {
    let token = at_ci(r);
    let head = format!("head={H1}");
    r.json(&[
        "--agent",
        "orch",
        "step",
        "pass",
        "uwb-1",
        "ci",
        "--evidence",
        &head,
    ]);
    token
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm per golden, each the few commands that make its state"
)]
fn case(name: &str, r: &Rig) -> Run {
    match name {
        "procedure-define" => {
            r.add_project("uwb");
            write_definition(r);
            r.run(&[
                "--json",
                "--project",
                "uwb",
                "procedure",
                "define",
                "pr.toml",
            ])
        }
        "procedure-list" => {
            prepare(r);
            r.run(&["--json", "--project", "uwb", "procedure", "list"])
        }
        "procedure-list-runs" => {
            prepare(r);
            at_ci(r);
            r.run(&["--json", "procedure", "list", "--runs", "--step", "ci"])
        }
        "procedure-show" => {
            prepare(r);
            r.run(&["--json", "--project", "uwb", "procedure", "show", "pr"])
        }
        "procedure-start" => {
            prepare(r);
            r.create("uwb", "Fix the relay");
            r.run(&[
                "--json",
                "procedure",
                "start",
                "uwb-1",
                "pr",
                "--evidence",
                "issue=303",
            ])
        }
        "procedure-detach" => {
            prepare(r);
            with_run(r);
            r.run_with(
                &[
                    "--json",
                    "--agent",
                    "orch",
                    "procedure",
                    "detach",
                    "uwb-1",
                    "--reason",
                    "-",
                ],
                "Merged by hand before the restore.",
                &[],
            )
        }
        "procedure-gate" => {
            prepare(r);
            with_run(r);
            r.run(&["--json", "procedure", "gate", "uwb-1", "build"])
        }
        "create-procedure" => {
            prepare(r);
            r.run(&[
                "--json",
                "--project",
                "uwb",
                "create",
                "Fix the relay",
                "--procedure",
                "pr",
                "--evidence",
                "issue=303",
            ])
        }
        "step-pass" => {
            prepare(r);
            with_run(r);
            let token = r.claim("w-1", "uwb-1");
            let head = format!("head={H1}");
            r.run_with(
                &[
                    "--json",
                    "--agent",
                    "w-1",
                    "step",
                    "pass",
                    "uwb-1",
                    "build",
                    "--token",
                    &token,
                    "--evidence",
                    "pr=17",
                    "--evidence",
                    &head,
                    "--evidence",
                    "branch=fix-relay",
                    "--report",
                    "-",
                ],
                "Fixed, with tests.",
                &[],
            )
        }
        "step-fail" => {
            prepare(r);
            at_ci(r);
            let head = format!("head={H1}");
            r.run(&[
                "--json",
                "--agent",
                "orch",
                "step",
                "fail",
                "uwb-1",
                "ci",
                "--evidence",
                &head,
                "--reason",
                "clippy failed",
            ])
        }
        "step-head" => {
            prepare(r);
            at_ci(r);
            r.run(&[
                "--json", "--agent", "orch", "step", "head", "uwb-1", "--head", H2,
            ])
        }
        "step-retry" => {
            prepare(r);
            at_audit(r);
            r.run(&[
                "--json", "--agent", "orch", "step", "retry", "uwb-1", "audit",
            ])
        }
        "decision-raise" => {
            prepare(r);
            with_run(r);
            r.run_with(
                &[
                    "--json",
                    "--agent",
                    "w-1",
                    "decision",
                    "raise",
                    "uwb-1",
                    "--question",
                    "-",
                    "--option",
                    "keep it",
                    "--option",
                    "drop it",
                ],
                "Keep the old relay?",
                &[],
            )
        }
        "decision-answer" => {
            prepare(r);
            with_run(r);
            r.json(&[
                "--agent",
                "w-1",
                "decision",
                "raise",
                "uwb-1",
                "--question",
                "Keep it?",
                "--to",
                "mac:orch",
            ]);
            r.run(&[
                "--json", "--agent", "orch", "decision", "answer", "uwb-1", "1", "--answer",
                "keep it",
            ])
        }
        "show-procedure" => {
            prepare(r);
            at_ci(r);
            r.json(&[
                "--agent",
                "w-1",
                "decision",
                "raise",
                "uwb-1",
                "--question",
                "Keep it?",
            ]);
            r.run(&["--json", "show", "uwb-1"])
        }
        "errors/1-procedure-gate-refused" => {
            prepare(r);
            with_run(r);
            r.run(&["--json", "procedure", "gate", "uwb-1", "merge"])
        }
        "errors/1-step-pass-not-at-step" => {
            // GitHub closed the issue before the merge was recorded: refused, and reported
            // again once the run is at `issue` (docs/procedures.md, "External checks").
            prepare(r);
            at_ci(r);
            r.run(&[
                "--json",
                "--agent",
                "orch",
                "step",
                "pass",
                "uwb-1",
                "issue",
                "--evidence",
                "issue_closed=303",
            ])
        }
        "errors/2-procedure-show-unknown" => {
            prepare(r);
            r.run(&["--json", "--project", "uwb", "procedure", "show", "release"])
        }
        "errors/4-step-pass-stale-token" => {
            prepare(r);
            with_run(r);
            let token = r.claim("w-1", "uwb-1");
            r.json(&["--agent", "w-1", "release", "uwb-1", "--token", &token]);
            r.claim("w-2", "uwb-1");
            let head = format!("head={H1}");
            r.run_with(
                &[
                    "--json",
                    "--agent",
                    "w-1",
                    "step",
                    "pass",
                    "uwb-1",
                    "build",
                    "--token",
                    &token,
                    "--evidence",
                    "pr=17",
                    "--evidence",
                    &head,
                    "--evidence",
                    "branch=b",
                    "--report",
                    "-",
                ],
                "late",
                &[],
            )
        }
        other => panic!("no case {other}"),
    }
}

/// Project `uwb` with `pr` defined in it.
fn prepare(r: &Rig) {
    r.add_project("uwb");
    write_definition(r);
    r.json(&["--project", "uwb", "procedure", "define", "pr.toml"]);
}

/// Every case's run, on a rig of its own; `None` to skip. For the request check.
pub(super) fn runs_of_every_case(mut each: impl FnMut(&str, &Rig, &dyn Fn(&Rig) -> Run)) -> bool {
    for (name, ..) in PROCEDURE_GOLDENS {
        let Some(rig) = Rig::surreal() else {
            return false;
        };
        each(name, &rig, &|r| case(name, r));
    }
    true
}

#[test]
fn every_procedure_golden() {
    for (name, schema, exit) in PROCEDURE_GOLDENS {
        let Some(rig) = Rig::surreal() else {
            return;
        };
        let run = case(name, &rig);
        assert_eq!(run.code, *exit, "{name}: {run:?}");
        let live = if *exit == 0 {
            run.document()
        } else {
            run.problem()
        };
        let doc = muster::commands::schema::document(schema).unwrap();
        validate(&doc, &json!({"$ref": doc["$ref"]}), &live)
            .unwrap_or_else(|e| panic!("{name} against `muster schema {schema}`: {e}\n{live}"));
        if *exit != 0 {
            assert_eq!(live["code"], *exit, "the problem's code is the exit code");
        }
        golden::check(name, &stamped(&golden::redact(&live)));
    }
}

/// What the real store stamps with SurrealDB's own clock, not the rig's stopped one: a
/// task's `created_at` and `updated_at`. They are replaced by one instant, which is still
/// one, so the golden stays valid against its schema.
pub(super) fn stamped(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if matches!(k.as_str(), "created_at" | "updated_at") && v.is_string() {
                        json!(STAMP)
                    } else {
                        stamped(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(stamped).collect()),
        other => other.clone(),
    }
}

/// The instant [`stamped`] puts in place of the database's.
const STAMP: &str = "1970-01-01T00:00:00Z";

// ---- this repository's own procedure ----------------------------------------------------------

/// Project `uwb` with this repository's `procedures/pr.toml` defined in it, read as the
/// orchestrator defines it: from a directory that holds `procedures/`.
fn with_this_repositorys_pr() -> Option<Rig> {
    let r = Rig::surreal()?;
    r.add_project("uwb");
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../procedures");
    let to = r.work().join("procedures");
    std::fs::create_dir_all(&to).unwrap();
    for file in ["pr.toml", "pr-audit.md"] {
        std::fs::copy(from.join(file), to.join(file)).unwrap();
    }
    r.json(&[
        "--project",
        "uwb",
        "procedure",
        "define",
        "procedures/pr.toml",
    ]);
    Some(r)
}

/// `agent` passes `step` of `uwb-1` with `evidence`; where the run is then.
#[track_caller]
fn passes(r: &Rig, agent: &str, step: &str, evidence: &[String]) -> Value {
    let mut args = vec!["--agent", agent, "step", "pass", "uwb-1", step];
    for field in evidence {
        args.extend(["--evidence", field]);
    }
    r.json(&args)["procedure"].clone()
}

/// The environment `rex-agent` gives `agent` for the audit the run awaits, which it claims.
fn auditing(r: &Rig, agent: &str) -> (String, String) {
    let audit = task(r, "uwb-1")["procedure"]["awaits"]
        .as_str()
        .expect("an audit task")
        .to_owned();
    let token = r.claim(agent, &audit);
    (audit, token)
}

/// `muster args` as `agent`, holding the audit that `held` names.
fn as_auditor(r: &Rig, agent: &str, held: &(String, String), args: &[&str]) -> Run {
    let mut all = vec!["--json", "--agent", agent];
    all.extend_from_slice(args);
    r.run_with(
        &all,
        "",
        &[("MUSTER_TASK", &held.0), ("MUSTER_TOKEN", &held.1)],
    )
}

#[test]
fn this_repositorys_pr_procedure_runs_from_claim_to_the_merge() {
    let Some(r) = with_this_repositorys_pr() else {
        return;
    };
    // The task has no GitHub issue, and the run starts with no evidence.
    r.json(&[
        "--project",
        "uwb",
        "create",
        "Fix the relay",
        "--procedure",
        "pr",
    ]);
    let token = r.claim("w-1", "uwb-1");
    pass_build(&r, &token, H1);
    passes(&r, "orch", "ci", &[format!("head={H1}")]);

    // The audit is a task whose text the run filled in.
    let (audit, claim) = auditing(&r, "aud-1");
    let spawned = task(&r, &audit);
    assert_eq!(spawned["title"], json!("Audit PR #17: Fix the relay"));
    assert_eq!(spawned["labels"], json!(["audit"]));
    let body = spawned["body"].as_str().unwrap();
    for filled in [
        "#17 (`fix-relay`, task `uwb-1`) at",
        "git push origin HEAD:fix-relay",
        &format!("muster step pass uwb-1 audit --evidence head={H1}"),
    ] {
        assert!(body.contains(filled), "{filled}: {body}");
    }

    // The auditor leaves a must-fix finding to the author, and only then pushes what it fixed
    // (pr-audit.md, 3): the run is back at `build`, and the auditor is an author of the head.
    let claim = (audit, claim);
    let failed = as_auditor(
        &r,
        "aud-1",
        &claim,
        &["step", "fail", "uwb-1", "audit", "--reason", "a race"],
    );
    assert_eq!(failed.document()["procedure"]["step"], json!("build"));
    let reported = as_auditor(
        &r,
        "aud-1",
        &claim,
        &["step", "head", "uwb-1", "--head", H2],
    );
    let run = &reported.document()["procedure"];
    assert_eq!(run["step"], json!("build"));
    assert_eq!(run["authors"], json!(["mac:aud-1", "mac:w-1"]));

    // The next round's audit isn't that auditor's to claim; a fresh one passes it.
    pass_build(&r, &token, H2);
    passes(&r, "orch", "ci", &[format!("head={H2}")]);
    let audit = task(&r, "uwb-1")["procedure"]["awaits"].clone();
    let audit = audit.as_str().unwrap();
    let refused = r.run(&["--json", "--agent", "aud-1", "claim", audit]);
    assert_eq!(refused.code, 1, "{refused:?}");
    assert_eq!(
        r.run(&["procedure", "gate", "uwb-1", "merge"]).code,
        1,
        "not before the audit"
    );
    let claim = auditing(&r, "aud-2");
    let head = format!("head={H2}");
    let verdict = as_auditor(
        &r,
        "aud-2",
        &claim,
        &["step", "pass", "uwb-1", "audit", "--evidence", &head],
    );
    assert_eq!(verdict.document()["procedure"]["step"], json!("merge"));

    // The merge, by the orchestrator and never the worker, which ends the run.
    assert_eq!(r.run(&["procedure", "gate", "uwb-1", "merge"]).code, 0);
    let merge = [format!("merge={}", "3".repeat(40)), head];
    let by_author = r.run(&[
        "--json",
        "--agent",
        "w-1",
        "step",
        "pass",
        "uwb-1",
        "merge",
        "--evidence",
        &merge[0],
        "--evidence",
        &merge[1],
    ]);
    assert_eq!(by_author.code, 1, "{by_author:?}");
    assert_eq!(passes(&r, "orch", "merge", &merge)["ended"], json!("done"));
    let done = task(&r, "uwb-1");
    assert_eq!(
        (&done["status"], &done["report"]),
        (&json!("closed"), &json!("Fixed, with tests."))
    );
}

// ---- what the CLI decides itself -------------------------------------------------------------

/// `uwb-1`'s task view, as `show` gives it.
fn task(r: &Rig, id: &str) -> Value {
    r.json(&["show", id])["task"].clone()
}

#[test]
fn evidence_is_typed_by_the_definition_the_run_pins() {
    let Some(r) = defined() else { return };
    with_run(&r);
    let token = r.claim("w-1", "uwb-1");
    let head = format!("head={H1}");
    // `branch` is text: digits go as a string. `pr` is an int: digits go as a number.
    let pass = |pr: &str, branch: &str| {
        r.run_with(
            &[
                "--json",
                "--agent",
                "w-1",
                "step",
                "pass",
                "uwb-1",
                "build",
                "--token",
                &token,
                "--evidence",
                pr,
                "--evidence",
                &head,
                "--evidence",
                branch,
                "--report",
                "-",
            ],
            "done",
            &[],
        )
    };
    let refused = pass("pr=seventeen", "branch=fix");
    assert_eq!(refused.code, 1, "{refused:?}");
    assert!(refused.stderr.contains("pr"), "{refused:?}");
    let twice = pass("pr=17", "pr=18");
    assert_eq!(twice.code, 1, "{twice:?}");
    assert!(twice.stderr.contains("given twice"), "{twice:?}");
    let passed = pass("pr=17", "branch=1234").document();
    let fields = &passed["procedure"]["evidence"]["build"]["fields"];
    assert_eq!(fields["pr"], json!(17));
    assert_eq!(fields["branch"], json!("1234"));
    // The start's too: `issue` is an int.
    assert_eq!(passed["procedure"]["start"]["issue"], json!(303));
}

#[test]
fn a_new_version_types_new_runs_and_a_run_keeps_its_own() {
    let Some(r) = defined() else { return };
    with_run(&r);
    // Version 2 makes `branch` an int. The run pins version 1, where it is text.
    std::fs::write(
        r.work().join("pr.toml"),
        PR.replace("branch = \"text\"", "branch = \"int\""),
    )
    .unwrap();
    let v2 = r.json(&["--project", "uwb", "procedure", "define", "pr.toml"]);
    assert_eq!(v2["version"], json!(2));
    let shown = r.json(&[
        "--project",
        "uwb",
        "procedure",
        "show",
        "pr",
        "--version",
        "1",
    ]);
    assert_eq!(shown["version"], json!(1));
    let token = r.claim("w-1", "uwb-1");
    let head = format!("head={H1}");
    let passed = r.json(&[
        "--agent",
        "w-1",
        "step",
        "pass",
        "uwb-1",
        "build",
        "--token",
        &token,
        "--evidence",
        "pr=17",
        "--evidence",
        &head,
        "--evidence",
        "branch=1234",
        "--report",
        "r",
    ]);
    assert_eq!(passed["procedure"]["version"], json!(1));
    assert_eq!(
        passed["procedure"]["evidence"]["build"]["fields"]["branch"],
        json!("1234")
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one run, from the worker's token to an auditor's push and a fresh auditor's verdict"
)]
fn muster_token_goes_with_this_tasks_report_and_with_its_auditors_and_never_under_force() {
    let Some(r) = defined() else { return };
    with_run(&r);
    r.create("uwb", "Something else");
    let token = r.claim("w-1", "uwb-1");
    let other = r.claim("w-1", "uwb-2");
    let head = format!("head={H1}");
    let build = |env: &[(&str, &str)], extra: &[&str]| {
        let mut args = vec![
            "--json",
            "--agent",
            "w-1",
            "step",
            "pass",
            "uwb-1",
            "build",
            "--evidence",
            "pr=17",
            "--evidence",
            &head,
            "--evidence",
            "branch=b",
            "--report",
            "r",
        ];
        args.extend_from_slice(extra);
        r.run_with(&args, "", env)
    };
    // A worker on another task: its token isn't sent here, so the pass has no holder's.
    let elsewhere = build(&[("MUSTER_TASK", "uwb-2"), ("MUSTER_TOKEN", &other)], &[]);
    assert_eq!(elsewhere.code, 1, "{elsewhere:?}");
    // `--force` never sends it, even for its own task: a token with `--force` is refused.
    let forced = build(
        &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", &token)],
        &["--force"],
    );
    assert_eq!(forced.code, 0, "{forced:?}");
    assert_eq!(forced.document()["procedure"]["step"], json!("ci"));

    // The auditor's claim is on the audit task, which serves `uwb-1`.
    r.json(&[
        "--agent",
        "orch",
        "step",
        "pass",
        "uwb-1",
        "ci",
        "--evidence",
        &head,
    ]);
    let audit = task(&r, "uwb-1")["procedure"]["awaits"]
        .as_str()
        .unwrap()
        .to_owned();
    let auditor = r.claim("aud", &audit);
    let env = [
        ("MUSTER_TASK", audit.as_str()),
        ("MUSTER_TOKEN", auditor.as_str()),
    ];
    // A push it reports makes it an author, so it can't pass this round.
    let pushed = r.run_with(
        &[
            "--json", "--agent", "aud", "step", "head", "uwb-1", "--head", H2,
        ],
        "",
        &env,
    );
    assert_eq!(pushed.code, 0, "{pushed:?}");
    let run = &pushed.document()["procedure"];
    assert!(
        run["authors"]
            .as_array()
            .unwrap()
            .contains(&json!("mac:aud")),
        "{run}"
    );
    assert_eq!(run["step"], json!("ci"));
    // A fresh auditor's verdict, with its own audit token from the environment, passes.
    let head = format!("head={H2}");
    r.json(&[
        "--agent",
        "orch",
        "step",
        "pass",
        "uwb-1",
        "ci",
        "--evidence",
        &head,
    ]);
    let audit = task(&r, "uwb-1")["procedure"]["awaits"]
        .as_str()
        .unwrap()
        .to_owned();
    let auditor = r.claim("aud-2", &audit);
    let env = [
        ("MUSTER_TASK", audit.as_str()),
        ("MUSTER_TOKEN", auditor.as_str()),
    ];
    let verdict = r.run_with(
        &[
            "--json",
            "--agent",
            "aud-2",
            "step",
            "pass",
            "uwb-1",
            "audit",
            "--evidence",
            &head,
        ],
        "",
        &env,
    );
    assert_eq!(verdict.code, 0, "{verdict:?}");
    // No decision is open, so the run goes through `decisions` to `merge`.
    assert_eq!(verdict.document()["procedure"]["step"], json!("merge"));
}

#[test]
fn a_malformed_muster_token_for_the_task_is_refused_not_sent() {
    let Some(r) = defined() else { return };
    with_run(&r);
    let out = r.run_with(
        &["--json", "step", "fail", "uwb-1", "build", "--reason", "r"],
        "",
        &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", "abc")],
    );
    assert_eq!(out.code, 1, "{out:?}");
    assert!(
        out.stderr.contains("MUSTER_TOKEN isn't a claim token"),
        "{out:?}"
    );
    assert!(!out.stderr.contains("abc"), "{out:?}");
}

#[test]
fn a_worker_environment_never_answers_the_persons_decision() {
    let Some(r) = defined() else { return };
    with_run(&r);
    r.json(&[
        "--agent",
        "w-1",
        "decision",
        "raise",
        "uwb-1",
        "--question",
        "Ship it?",
    ]);
    r.json(&[
        "--agent",
        "w-1",
        "decision",
        "raise",
        "uwb-1",
        "--question",
        "Which relay?",
        "--to",
        "mac:orch",
    ]);
    // `human`, with no launcher: the server would take it, so the CLI refuses it first.
    for env in [
        &[("MUSTER_TASK", "uwb-1")][..],
        &[("MUSTER_TOKEN", "0123")],
        &[("MUSTER_TASK", "not a task")],
    ] {
        let out = r.run_with(
            &[
                "--json", "decision", "answer", "uwb-1", "1", "--answer", "yes",
            ],
            "",
            env,
        );
        assert_eq!(out.code, 1, "{env:?}: {out:?}");
        assert!(out.stderr.contains("person's to answer"), "{out:?}");
    }
    assert!(task(&r, "uwb-1")["decisions"][0].get("answer").is_none());
    // A decision to a named agent isn't the person's: the guard lets its addressee answer.
    let answered = r.run_with(
        &[
            "--json", "--agent", "orch", "decision", "answer", "uwb-1", "2", "--answer", "B",
        ],
        "",
        &[("MUSTER_TASK", "uwb-1")],
    );
    assert_eq!(answered.code, 0, "{answered:?}");
    // And from a person's own shell, the first is answered.
    let person = r.run(&[
        "--json", "decision", "answer", "uwb-1", "1", "--answer", "yes",
    ]);
    assert_eq!(person.document()["answered_by"], json!("mac:human"));
}

#[test]
fn a_send_back_fails_the_decision_step_and_is_refused_anywhere_else() {
    let Some(r) = defined() else { return };
    with_run(&r);
    r.json(&[
        "--agent",
        "w-1",
        "decision",
        "raise",
        "uwb-1",
        "--question",
        "Rename it?",
    ]);
    // The run is at `build`, not `decisions`: refused, and the answer isn't recorded.
    let early = r.run(&[
        "--json",
        "decision",
        "answer",
        "uwb-1",
        "1",
        "--answer",
        "yes",
        "--send-back",
    ]);
    assert_eq!(early.code, 1, "{early:?}");
    assert!(task(&r, "uwb-1")["decisions"][0].get("answer").is_none());
    let token = r.claim("w-1", "uwb-1");
    pass_build(&r, &token, H1);
    let head = format!("head={H1}");
    r.json(&[
        "--agent",
        "orch",
        "step",
        "pass",
        "uwb-1",
        "ci",
        "--evidence",
        &head,
    ]);
    let audit = task(&r, "uwb-1")["procedure"]["awaits"]
        .as_str()
        .unwrap()
        .to_owned();
    let auditor = r.claim("aud", &audit);
    r.json(&[
        "--agent",
        "aud",
        "step",
        "pass",
        "uwb-1",
        "audit",
        "--token",
        &auditor,
        "--evidence",
        &head,
    ]);
    assert_eq!(task(&r, "uwb-1")["procedure"]["step"], json!("decisions"));
    let back = r.json(&[
        "decision",
        "answer",
        "uwb-1",
        "1",
        "--answer",
        "rename it",
        "--send-back",
    ]);
    assert_eq!(back["answer"], json!("rename it"));
    assert_eq!(task(&r, "uwb-1")["procedure"]["step"], json!("build"));
}

#[test]
fn the_gate_exits_0_only_when_the_run_could_pass_and_writes_nothing() {
    let Some(r) = defined() else { return };
    with_run(&r);
    let before = task(&r, "uwb-1")["rev"].clone();
    let refused = r.run(&["--json", "procedure", "gate", "uwb-1", "ci"]);
    assert_eq!(refused.code, 1, "{refused:?}");
    assert!(refused.stdout.is_empty(), "{refused:?}");
    let refused = r.run(&["procedure", "gate", "uwb-1", "ci"]);
    assert!(
        refused
            .stderr
            .contains("can't pass `ci` now: the run is at build"),
        "{refused:?}"
    );
    let allowed = r.run(&["procedure", "gate", "uwb-1", "build"]);
    assert_eq!(
        (allowed.code, allowed.stdout.as_str()),
        (0, "uwb-1 may pass build\n")
    );
    assert_eq!(task(&r, "uwb-1")["rev"], before);
    // An unknown task is not found, and a task with no run is refused.
    assert_eq!(r.run(&["procedure", "gate", "uwb-9", "build"]).code, 2);
    r.create("uwb", "No run");
    assert_eq!(r.run(&["procedure", "gate", "uwb-2", "build"]).code, 1);
}

#[test]
fn every_exit_code_the_procedure_commands_name() {
    let Some(r) = defined() else { return };
    with_run(&r);
    // 1: a definition the server refuses, a start on a task that has a live run, a detach
    // of a task with none, a close as done while the run is live.
    std::fs::write(
        r.work().join("loop.toml"),
        "name = \"loop\"\n[[step]]\nname = \"a\"\nkind = \"work\"\nnext = \"a\"\n",
    )
    .unwrap();
    let looped = r.run(&[
        "--json",
        "--project",
        "uwb",
        "procedure",
        "define",
        "loop.toml",
    ]);
    assert_eq!(looped.code, 1, "{looped:?}");
    let again = r.run(&["procedure", "start", "uwb-1", "pr", "--evidence", "issue=1"]);
    assert_eq!(again.code, 1, "{again:?}");
    r.create("uwb", "No run");
    assert_eq!(
        r.run(&["procedure", "detach", "uwb-2", "--reason", "r"])
            .code,
        1
    );
    let token = r.claim("w-1", "uwb-1");
    let done = r.run(&["--agent", "w-1", "close", "uwb-1", "--token", &token]);
    assert_eq!(done.code, 1, "{done:?}");
    assert!(done.stderr.contains("build"), "{done:?}");
    // 1: a step the run doesn't have, with no `on_fail`.
    let fail = r.run(&[
        "--agent", "orch", "step", "fail", "uwb-1", "nope", "--reason", "r",
    ]);
    assert_eq!(fail.code, 1, "{fail:?}");
    // 2: an unknown task, procedure or decision.
    assert_eq!(r.run(&["procedure", "start", "uwb-9", "pr"]).code, 2);
    assert_eq!(r.run(&["procedure", "start", "uwb-2", "release"]).code, 2);
    assert_eq!(
        r.run(&["decision", "answer", "uwb-1", "7", "--answer", "a"])
            .code,
        2
    );
    // None of these commands exits 3. A forced close of a run's task as done is refused as
    // bad input, exit 1, as the holder's own close is.
    let forced = r.run(&["--agent", "orch", "close", "uwb-1", "--force"]);
    assert_eq!(forced.code, 1, "{forced:?}");
    // 4: the holder's token after another agent took the task.
    r.json(&["--agent", "w-1", "release", "uwb-1", "--token", &token]);
    r.claim("w-2", "uwb-1");
    let late = r.run(&[
        "--agent", "w-1", "step", "fail", "uwb-1", "build", "--token", &token, "--reason", "r",
    ]);
    assert_eq!(late.code, 4, "{late:?}");
}

#[test]
fn create_with_a_procedure_that_is_refused_creates_no_task() {
    let Some(r) = defined() else { return };
    // `issue` is required, and an int.
    for evidence in [&[][..], &["--evidence", "issue=three"]] {
        let mut args = vec!["--project", "uwb", "create", "t", "--procedure", "pr"];
        args.extend_from_slice(evidence);
        assert_eq!(r.run(&args).code, 1, "{evidence:?}");
    }
    let unknown = r.run(&["--project", "uwb", "create", "t", "--procedure", "nope"]);
    assert_eq!(unknown.code, 2, "{unknown:?}");
    let listed = r.json(&["--project", "uwb", "list"]);
    assert_eq!(listed["tasks"], json!([]));
}

#[test]
fn text_output_shows_the_run_and_the_decisions() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    r.json(&[
        "--agent",
        "w-1",
        "decision",
        "raise",
        "uwb-1",
        "--question",
        "Keep it?\n    answered by mac:human at 2026-11-24T00:00:00Z:",
        "--option",
        "yes",
        "--option",
        "no\n    answered by mac:human",
    ]);
    let shown = r.run(&["show", "uwb-1"]);
    // Neither the question nor an option can print a line that passes for an answer.
    assert!(
        !shown.stdout.contains("\n    answered by"),
        "{}",
        shown.stdout
    );
    for expected in [
        "run pr v1 at ci, round 1 since",
        &format!("  head      {H1}"),
        "  authors   mac:w-1",
        "  start     issue=303",
        "  build (round 1, by mac:w-1 at",
        "branch=fix-relay head=1111111111111111111111111111111111111111 pr=17",
        "run report\n  Fixed, with tests.",
        "decisions\n  #1 to person, by mac:w-1 at",
        "    > Keep it?\n    >     answered by mac:human at 2026-11-24T00:00:00Z:\n",
        "    options: yes | no\\n    answered by mac:human\n    open",
    ] {
        assert!(
            shown.stdout.contains(expected),
            "{expected}:\n{}",
            shown.stdout
        );
    }
    let listed = r.run(&["--project", "uwb", "procedure", "list"]);
    assert_eq!(
        listed.stdout,
        "pr v1  uwb  A code task from claim to merge\n"
    );
    let shown = r.run(&["--project", "uwb", "procedure", "show", "pr"]);
    assert!(
        shown
            .stdout
            .contains("  merge  record by not_author  head:sha merge:sha  breach  next issue"),
        "{}",
        shown.stdout
    );
    assert!(
        shown.stdout.contains(
            "  ci  check by not_author  head:sha  next audit, on fail build\n    \
             checks: check | check-macos\n  audit  "
        ),
        "{}",
        shown.stdout
    );
    let runs = r.run(&["procedure", "list", "--runs"]);
    assert!(
        runs.stdout.starts_with("uwb-1  pr  ci round 1  since "),
        "{}",
        runs.stdout
    );
    let head = r.run(&["--agent", "orch", "step", "head", "uwb-1", "--head", H2]);
    assert!(
        head.stdout
            .starts_with("reported the head of uwb-1  p2  in_progress  Fix the relay"),
        "{}",
        head.stdout
    );
    assert!(
        head.stdout.contains("  run  pr v1 at ci, round 1\n"),
        "{}",
        head.stdout
    );
    // A pass out of order is accepted, and says it breached the run.
    let (merge, at) = (format!("merge={H2}"), format!("head={H2}"));
    let breach = r.run(&[
        "--agent",
        "orch",
        "step",
        "pass",
        "uwb-1",
        "merge",
        "--evidence",
        &merge,
        "--evidence",
        &at,
    ]);
    assert_eq!(breach.code, 0, "{breach:?}");
    assert!(
        breach.stdout.starts_with("breached the run of uwb-1  ")
            && breach.stdout.contains(", ended breached\n"),
        "{}",
        breach.stdout
    );
}

#[test]
fn muster_task_naming_another_task_is_read_only_with_a_token_to_send() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let head = format!("head={H1}");
    let args = [
        "--agent",
        "orch",
        "step",
        "fail",
        "uwb-1",
        "ci",
        "--evidence",
        &head,
        "--reason",
        "red",
    ];
    // No `MUSTER_TOKEN`: the task `MUSTER_TASK` names, which doesn't exist, isn't read.
    let failed = r.run_with(&args, "", &[("MUSTER_TASK", "uwb-99")]);
    assert_eq!(failed.code, 0, "{failed:?}");
    assert_eq!(task(&r, "uwb-1")["procedure"]["step"], json!("build"));
}

// ---- muster run's work step ------------------------------------------------------------------

/// `muster run --agent w-1 --task uwb-1 --close-on-success -- sh -c SCRIPT`, with the server's
/// clock moving while it runs, as a real one does.
fn muster_run(r: &Rig, script: &str) -> Run {
    muster_run_with(r, script, &[])
}

/// [`muster_run`], with `env` set too.
fn muster_run_with(r: &Rig, script: &str, env: &[(&str, &str)]) -> Run {
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                r.advance(jiff::SignedDuration::from_millis(10));
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        let ran = r.run_with(
            &[
                "run",
                "--agent",
                "w-1",
                "--task",
                "uwb-1",
                "--close-on-success",
                "--",
                "sh",
                "-c",
                script,
            ],
            "",
            env,
        );
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        ran
    })
}

/// The evidence of `build`, written where `muster run` reads it.
const EVIDENCE: &str = r#"printf 'pr=17\n\nhead=1111111111111111111111111111111111111111\nbranch=fix\n' > "$MUSTER_EVIDENCE"; echo 'Built it.' > "$MUSTER_REPORT""#;

#[test]
fn exit_0_passes_the_work_step_with_the_evidence_file_and_releases_the_claim() {
    let Some(r) = defined() else { return };
    with_run(&r);
    let ran = muster_run(&r, EVIDENCE);
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(
        ran.stderr.contains("passed the run's step on uwb-1"),
        "{ran:?}"
    );
    let t = task(&r, "uwb-1");
    // Not closed: the run closes it at its end.
    assert_eq!(t["status"], json!("open"));
    assert!(t.get("claim").is_none(), "{t}");
    let run = &t["procedure"];
    assert_eq!(run["step"], json!("ci"));
    assert_eq!(run["report"], json!("Built it.\n"));
    assert_eq!(run["evidence"]["build"]["fields"]["pr"], json!(17));
    assert_eq!(run["evidence"]["build"]["by"], json!("mac:w-1"));
    // Not ready while the run waits on CI; ready again when CI sends it back.
    assert_eq!(r.json(&["ready"])["tasks"], json!([]));
    let head = format!("head={H1}");
    r.json(&[
        "--agent",
        "orch",
        "step",
        "fail",
        "uwb-1",
        "ci",
        "--evidence",
        &head,
        "--reason",
        "red",
    ]);
    assert_eq!(r.json(&["ready"])["tasks"][0]["id"], json!("uwb-1"));
}

#[test]
fn missing_or_malformed_evidence_releases_the_task_saying_why_and_exits_1() {
    for (script, says) in [
        // No evidence file: the server refuses the pass for the fields it needs.
        (r#"echo 'Built it.' > "$MUSTER_REPORT""#, "was refused"),
        (
            r#"echo 'pr 17' > "$MUSTER_EVIDENCE"; echo 'Built it.' > "$MUSTER_REPORT""#,
            "line 1: evidence is KEY=VALUE",
        ),
    ] {
        let Some(r) = defined() else { return };
        with_run(&r);
        let ran = muster_run(&r, script);
        assert_eq!(ran.code, 1, "{ran:?}");
        assert!(ran.stderr.contains(says), "{says}: {ran:?}");
        let detail = r.json(&["show", "uwb-1", "--notes"]);
        let t = &detail["task"];
        assert_eq!(t["status"], json!("open"), "{t}");
        assert_eq!(t["procedure"]["step"], json!("build"));
        let note = detail["notes"][0]["body"].as_str().unwrap();
        assert!(note.contains(says) && note.contains("Built it."), "{note}");
        // A file that is there and doesn't read stays.
        let kept = script.contains("MUSTER_EVIDENCE").then_some("pr 17\n");
        assert_eq!(kept_evidence(&ran).as_deref(), kept, "{ran:?}");
    }
}

#[test]
fn a_run_already_past_its_work_step_is_left_to_the_run() {
    let Some(r) = defined() else { return };
    with_run(&r);
    // The command passes `build` itself, with the token `muster run` gave it.
    let script = format!(
        r#""$MUSTER" step pass "$MUSTER_TASK" build --evidence pr=17 --evidence head={H1} \
           --evidence branch=b --report done >/dev/null"#
    );
    let ran = muster_run_with(&r, &script, &[("MUSTER", env!("CARGO_BIN_EXE_muster"))]);
    assert_eq!(ran.code, 0, "{ran:?}");
    let detail = r.json(&["show", "uwb-1", "--notes"]);
    assert_eq!(detail["task"]["status"], json!("open"));
    assert_eq!(detail["task"]["procedure"]["step"], json!("ci"));
    let note = detail["notes"][0]["body"].as_str().unwrap();
    assert!(note.contains("past its work step"), "{note}");
}

// ---- from the audit of PR #813 ---------------------------------------------------------------

#[test]
fn unreadable_evidence_is_kept_and_the_note_says_why() {
    let cases = [
        (
            r#"echo 'pr 17' > "$MUSTER_EVIDENCE""#,
            "line 1: evidence is KEY=VALUE",
        ),
        (
            r#"head -c 65537 /dev/zero | tr '\0' '\n' > "$MUSTER_EVIDENCE""#,
            "it is over 64 KiB",
        ),
    ];
    // A run that moved while the command ran is left to itself; one that didn't is refused.
    for ((write, says), moved) in cases.into_iter().flat_map(|c| [(c, true), (c, false)]) {
        let Some(r) = defined() else { return };
        define(&r, "uwb", FREE);
        r.json(&["--project", "uwb", "create", "t", "--procedure", "free"]);
        let retry = if moved {
            format!("{ORCH} step retry uwb-1 w >/dev/null && ")
        } else {
            String::new()
        };
        let script = format!(r#"{retry}{write} && echo 'Built it.' > "$MUSTER_REPORT""#);
        let ran = muster_run_with(&r, &script, &[("MUSTER", env!("CARGO_BIN_EXE_muster"))]);
        assert_eq!(ran.code, i32::from(!moved), "{moved}: {ran:?}");
        assert!(kept_evidence(&ran).is_some(), "{moved}: {ran:?}");
        // The report is in the note, so only the evidence is said to be unrecorded.
        assert!(
            !ran.stderr.contains("the report wasn't recorded"),
            "{moved}: {ran:?}"
        );
        let detail = r.json(&["show", "uwb-1", "--notes"]);
        let note = detail["notes"][0]["body"].as_str().unwrap();
        assert!(note.contains("doesn't read and is kept"), "{moved}: {note}");
        assert!(note.contains(says), "{moved}: {says}: {note}");
        assert!(note.ends_with("Built it.\n"), "{moved}: {note}");
    }
}

/// The evidence file `muster run` says it kept, read and removed.
fn kept_evidence(ran: &Run) -> Option<String> {
    let path = ran
        .stderr
        .lines()
        .find_map(|l| l.split_once("the evidence wasn't recorded; it is in "))?
        .1;
    let text = std::fs::read_to_string(path).unwrap();
    std::fs::remove_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
    Some(text)
}

/// Where `muster run` says it kept the report, and removes it.
fn kept_report(ran: &Run) -> Option<String> {
    let path = ran
        .stderr
        .lines()
        .find_map(|l| l.split_once("the report wasn't recorded; it is in "))?
        .1;
    let text = std::fs::read_to_string(path).unwrap();
    std::fs::remove_dir_all(std::path::Path::new(path).parent().unwrap()).unwrap();
    Some(text)
}

#[test]
fn a_refused_pass_whose_release_fails_keeps_the_report_and_doesnt_say_released() {
    let Some(r) = defined() else { return };
    with_run(&r);
    let busy = Busy::before(r.server(), "/uwb-1/release", usize::MAX);
    r.point_at(&busy.url, MACHINE_TOKEN);
    // No evidence, so the pass is refused; the release after it is answered busy.
    let ran = muster_run(&r, r#"echo 'Built it.' > "$MUSTER_REPORT""#);
    assert!(busy.answered() > 0, "{ran:?}");
    assert_eq!(task(&r, "uwb-1")["status"], json!("in_progress"));
    assert_eq!(kept_report(&ran).as_deref(), Some("Built it.\n"), "{ran:?}");
    assert!(!ran.stderr.contains("so it was released"), "{ran:?}");
}

#[test]
fn a_pass_whose_release_fails_doesnt_say_the_report_wasnt_recorded() {
    let Some(r) = defined() else { return };
    with_run(&r);
    let busy = Busy::before(r.server(), "/uwb-1/release", usize::MAX);
    r.point_at(&busy.url, MACHINE_TOKEN);
    let ran = muster_run(&r, EVIDENCE);
    assert!(busy.answered() > 0, "{ran:?}");
    let run = &task(&r, "uwb-1")["procedure"];
    assert_eq!(
        (&run["step"], &run["report"]),
        (&json!("ci"), &json!("Built it.\n"))
    );
    assert_eq!(kept_report(&ran), None, "{ran:?}");
}

/// A procedure whose head field isn't called `head`, and whose `ci` may fail back to `work`.
const ODD: &str = r#"
name = "odd"
head = "commit"
on_new_head = "ci"

[[step]]
name = "work"
kind = "work"
next = "ci"

[[step]]
name = "ci"
kind = "check"
by = "anyone"
evidence = { commit = "sha" }
on_fail = "work"
"#;

fn define(r: &Rig, project: &str, definition: &str) {
    std::fs::write(r.work().join("def.toml"), definition).unwrap();
    r.json(&["--project", project, "procedure", "define", "def.toml"]);
}

#[test]
fn a_head_goes_in_the_definitions_field_and_never_with_a_token_under_force() {
    let Some(r) = defined() else { return };
    define(&r, "uwb", ODD);
    r.json(&["--project", "uwb", "create", "t", "--procedure", "odd"]);
    let token = r.claim("w-1", "uwb-1");
    for head in [H1, H2] {
        let at = r.json(&["step", "head", "uwb-1", "--head", head]);
        assert_eq!(at["procedure"]["head"], json!(head));
    }
    // Back to a head it has seen, from the worker's environment.
    let args = [
        "--json", "--agent", "w-1", "step", "head", "uwb-1", "--head", H1, "--force",
    ];
    let env = [("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", token.as_str())];
    let back = r.run_with(&args, "", &env);
    assert_eq!(back.code, 0, "{back:?}");
    assert_eq!(back.document()["procedure"]["head"], json!(H1));
}

#[test]
fn a_failure_of_a_stale_head_is_refused() {
    let Some(r) = defined() else { return };
    at_ci(&r);
    let head = format!("head={H2}");
    let stale = r.run(&[
        "--agent",
        "orch",
        "step",
        "fail",
        "uwb-1",
        "ci",
        "--evidence",
        &head,
        "--reason",
        "red",
    ]);
    assert_eq!(stale.code, 1, "{stale:?}");
    assert_eq!(task(&r, "uwb-1")["procedure"]["step"], json!("ci"));
}

#[test]
fn the_live_runs_are_the_projects_and_the_steps_asked_for() {
    let Some(r) = defined() else { return };
    define(&r, "uwb", ODD);
    r.add_project("app");
    define(&r, "app", ODD);
    for project in ["uwb", "app"] {
        r.json(&["--project", project, "create", "t", "--procedure", "odd"]);
    }
    let listed = |args: &[&str]| {
        let mut all = args.to_vec();
        all.extend(["procedure", "list", "--runs"]);
        let runs = r.json(&all)["runs"].clone();
        let ids = runs.as_array().unwrap().iter();
        ids.map(|r| r["task"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(listed(&[]), ["app-1".to_owned(), "uwb-1".to_owned()].into());
    assert_eq!(listed(&["--project", "uwb"]), ["uwb-1".to_owned()].into());
    let at_ci = r.json(&["procedure", "list", "--runs", "--step", "ci"]);
    assert_eq!(at_ci["runs"], json!([]));
}

#[test]
fn a_pass_that_ends_the_run_closes_the_task_and_exits_0() {
    let Some(r) = defined() else { return };
    define(
        &r,
        "uwb",
        "name = \"one\"\n[[step]]\nname = \"w\"\nkind = \"work\"\n",
    );
    r.json(&["--project", "uwb", "create", "t", "--procedure", "one"]);
    let ran = muster_run(&r, r#"echo 'Built it.' > "$MUSTER_REPORT""#);
    assert_eq!(ran.code, 0, "{ran:?}");
    // Nothing is left to release: the end ended the claim.
    assert!(
        ran.stderr.contains("passed the run's step on uwb-1"),
        "{ran:?}"
    );
    assert!(!ran.stderr.contains("couldn't release"), "{ran:?}");
    let t = task(&r, "uwb-1");
    assert_eq!(
        (&t["status"], &t["report"]),
        (&json!("closed"), &json!("Built it.\n"))
    );
}

#[test]
fn muster_run_reads_the_version_the_run_pins() {
    let Some(r) = defined() else { return };
    with_run(&r);
    // In version 2, `build` is a check: only version 1 says the run is at its work step.
    define(
        &r,
        "uwb",
        "name = \"pr\"\n[[step]]\nname = \"build\"\nkind = \"check\"\nby = \"anyone\"\n",
    );
    let ran = muster_run(&r, EVIDENCE);
    assert_eq!(ran.code, 0, "{ran:?}");
    assert_eq!(task(&r, "uwb-1")["procedure"]["step"], json!("ci"));
}

#[test]
fn an_evidence_file_over_64_kib_is_refused_not_cut() {
    let Some(r) = defined() else { return };
    with_run(&r);
    // Valid evidence first, then blank lines past the cap.
    let script =
        format!("{EVIDENCE}; head -c 65536 /dev/zero | tr '\\0' '\\n' >> \"$MUSTER_EVIDENCE\"");
    let ran = muster_run(&r, &script);
    assert_eq!(ran.code, 1, "{ran:?}");
    assert!(ran.stderr.contains("over 64 KiB"), "{ran:?}");
    assert_eq!(task(&r, "uwb-1")["procedure"]["step"], json!("build"));
    assert!(kept_evidence(&ran).is_some_and(|text| text.len() > 65536));
}

#[test]
fn a_run_sent_back_while_the_command_ran_is_not_passed_again() {
    let Some(r) = defined() else { return };
    with_run(&r);
    // The command passes `build` itself, CI sends the run back to it, and the command then
    // writes evidence and a report that would pass round 2 of `build`.
    let script = format!(
        r#""$MUSTER" step pass "$MUSTER_TASK" build --evidence pr=17 --evidence head={H1} \
           --evidence branch=b --report first >/dev/null &&
         env -u MUSTER_TASK -u MUSTER_TOKEN "$MUSTER" --agent orch step fail "$MUSTER_TASK" ci \
           --evidence head={H1} --reason red >/dev/null &&
         {EVIDENCE}"#
    );
    let ran = muster_run_with(&r, &script, &[("MUSTER", env!("CARGO_BIN_EXE_muster"))]);
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(ran.stderr.contains("doesn't pass it"), "{ran:?}");
    let detail = r.json(&["show", "uwb-1", "--notes"]);
    let run = &detail["task"]["procedure"];
    assert_eq!(
        (&detail["task"]["status"], &run["step"], &run["round"]),
        (&json!("open"), &json!("build"), &json!(2))
    );
    assert_eq!(run["report"], json!("first"));
    let note = detail["notes"][0]["body"].as_str().unwrap();
    assert!(note.contains("while `sh` ran"), "{note}");
    assert!(note.ends_with("Built it.\n"), "{note}");
}

#[test]
fn a_run_that_cant_be_read_before_the_command_starts_gives_the_claim_back() {
    let Some(r) = defined() else { return };
    with_run(&r);
    let busy = Busy::before(r.server(), "GET /v1/tasks/uwb-1 HTTP", usize::MAX);
    r.point_at(&busy.url, MACHINE_TOKEN);
    let ran = muster_run(&r, "echo COMMAND-STARTED >&2");
    assert_eq!(ran.code, 5, "{ran:?}");
    // Asked again while it is busy, as the history is.
    assert_eq!(busy.answered(), 5, "{ran:?}");
    assert!(!ran.stderr.contains("COMMAND-STARTED"), "{ran:?}");
    let detail = r.json(&["show", "uwb-1", "--notes"]);
    assert_eq!(detail["task"]["status"], json!("open"));
    let note = detail["notes"][0]["body"].as_str().unwrap();
    assert!(note.contains("couldn't read the task's run"), "{note}");
}

#[test]
fn a_refused_pass_whose_release_fails_keeps_the_evidence_too() {
    let Some(r) = defined() else { return };
    with_run(&r);
    let busy = Busy::before(r.server(), "/uwb-1/release", usize::MAX);
    r.point_at(&busy.url, MACHINE_TOKEN);
    // `pr` isn't an int, so the pass is refused.
    let script = r#"printf 'pr=x\n' > "$MUSTER_EVIDENCE"; echo 'Built it.' > "$MUSTER_REPORT""#;
    let ran = muster_run(&r, script);
    assert_eq!(ran.code, 5, "{ran:?}");
    let path = ran
        .stderr
        .lines()
        .find_map(|l| l.split_once("the evidence wasn't recorded; it is in "))
        .map_or_else(|| panic!("{ran:?}"), |(_, path)| path.to_owned());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "pr=x\n");
    assert_eq!(kept_report(&ran).as_deref(), Some("Built it.\n"));
}

#[test]
fn a_refused_pass_leaves_its_evidence_in_the_note() {
    let Some(r) = defined() else { return };
    with_run(&r);
    // No `head`, so the pass is refused.
    let script =
        r#"printf 'pr=17\nbranch=fix\n' > "$MUSTER_EVIDENCE"; echo 'Built it.' > "$MUSTER_REPORT""#;
    let ran = muster_run(&r, script);
    assert_eq!(ran.code, 1, "{ran:?}");
    // The evidence is in the note, so no file is left behind.
    assert_eq!(kept_evidence(&ran), None, "{ran:?}");
    let detail = r.json(&["show", "uwb-1", "--notes"]);
    let note = detail["notes"][0]["body"].as_str().unwrap();
    assert!(note.contains("pr=17\nbranch=fix\n"), "{note}");
    assert!(note.ends_with("Built it.\n"), "{note}");
}

/// A procedure whose `work` step needs no evidence, so only the round stops its pass.
const FREE: &str = "name = \"free\"\n[[step]]\nname = \"w\"\nkind = \"work\"\nnext = \"c\"\n\
    [[step]]\nname = \"c\"\nkind = \"check\"\nby = \"anyone\"\non_fail = \"w\"\n";

/// The orchestrator's `muster`, from inside the command.
const ORCH: &str = r#"env -u MUSTER_TASK -u MUSTER_TOKEN "$MUSTER" --agent orch"#;

#[test]
fn a_run_at_the_same_step_in_another_round_is_left_with_the_report() {
    for (follows, moves, round) in [
        // Started while the command ran.
        (false, vec!["procedure start uwb-1 free"], 1),
        // Another run, at the same step, version and round.
        (
            true,
            vec![
                "procedure detach uwb-1 --reason x",
                "procedure start uwb-1 free",
            ],
            1,
        ),
        // A new round of the step.
        (true, vec!["step retry uwb-1 w"], 2),
    ] {
        let Some(r) = defined() else { return };
        define(&r, "uwb", FREE);
        let mut create = vec!["--project", "uwb", "create", "t"];
        if follows {
            create.extend(["--procedure", "free"]);
        }
        r.json(&create);
        let moved = moves.iter().fold(String::new(), |mut all, m| {
            let _ = write!(all, "{ORCH} {m} >/dev/null && ");
            all
        });
        let script = format!(
            r#"{moved}printf 'pr=17\n' > "$MUSTER_EVIDENCE"; echo 'Built it.' > "$MUSTER_REPORT""#
        );
        let ran = muster_run_with(&r, &script, &[("MUSTER", env!("CARGO_BIN_EXE_muster"))]);
        assert_eq!(ran.code, 0, "{moves:?}: {ran:?}");
        let detail = r.json(&["show", "uwb-1", "--notes"]);
        let (t, note) = (&detail["task"], &detail["notes"][0]);
        assert_eq!(t["status"], json!("open"), "{moves:?}: {t}");
        assert_eq!(
            (&t["procedure"]["step"], &t["procedure"]["round"]),
            (&json!("w"), &json!(round)),
            "{moves:?}: {t}"
        );
        assert_eq!(note["kind"], json!("report"), "{moves:?}: {note}");
        assert!(
            note["body"]
                .as_str()
                .unwrap()
                .ends_with("Evidence:\npr=17\n\nBuilt it.\n"),
            "{moves:?}: {note}"
        );
    }
}

#[test]
fn a_moved_run_whose_release_fails_keeps_the_report() {
    let Some(r) = defined() else { return };
    define(&r, "uwb", FREE);
    r.json(&["--project", "uwb", "create", "t", "--procedure", "free"]);
    let busy = Busy::before(r.server(), "/uwb-1/release", usize::MAX);
    r.point_at(&busy.url, MACHINE_TOKEN);
    let script = format!(
        r#"{ORCH} step retry uwb-1 w >/dev/null && echo 'pr 17' > "$MUSTER_EVIDENCE" &&
           echo 'Built it.' > "$MUSTER_REPORT""#
    );
    let ran = muster_run_with(&r, &script, &[("MUSTER", env!("CARGO_BIN_EXE_muster"))]);
    assert_eq!(ran.code, 5, "{ran:?}");
    // The evidence file is kept too, and said to be once.
    let said = ran.stderr.matches("the evidence wasn't recorded").count();
    assert_eq!(said, 1, "{ran:?}");
    assert_eq!(kept_report(&ran).as_deref(), Some("Built it.\n"), "{ran:?}");
}
