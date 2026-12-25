//! What the real binary does before a command runs: how it exits when its settings
//! are wrong (docs/cli-and-api.md, "Output and exit codes"), how it prints an error
//! with `--json`, and that it starts in under 20 ms (requirement N9).
//!
//! The binary runs against a local server that answers at once (`support`), so these
//! hold both while the commands are stubs and once they send requests.

mod support;

use std::time::{Duration, Instant};

use muster_api::Problem;
use muster_core::ExitCode;
use support::{MACHINE_TOKEN, Muster, set_mode};

#[test]
fn a_missing_config_file_is_bad_input() {
    let m = Muster::configured();
    std::fs::remove_file(m.config_dir().join("config.toml")).unwrap();
    let run = m.run(&["ready"], &[]);
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(
        run.stderr.contains("cannot read the config file"),
        "{run:?}"
    );
    assert!(run.requests.is_empty(), "{run:?}");
}

#[test]
fn a_missing_token_file_is_not_authorized() {
    let m = Muster::configured();
    std::fs::remove_file(m.config_dir().join("token")).unwrap();
    let run = m.run(&["ready"], &[]);
    assert_eq!(run.code, Some(8), "{run:?}");
    assert!(run.stderr.contains("cannot read the token file"), "{run:?}");
    assert!(run.requests.is_empty(), "{run:?}");
}

#[test]
fn a_token_file_others_can_read_is_refused_as_not_authorized() {
    let m = Muster::configured();
    let token = m.config_dir().join("token");
    for mode in [0o644, 0o640, 0o604] {
        set_mode(&token, mode);
        let run = m.run(&["ready"], &[]);
        assert_eq!(run.code, Some(8), "{mode:o}: {run:?}");
        assert!(
            run.stderr.contains("accessible to others"),
            "{mode:o}: {run:?}"
        );
        assert!(!run.stderr.contains(MACHINE_TOKEN), "{mode:o}: {run:?}");
        // Refused before anything is sent.
        assert!(!run.ran() && !run.sent(MACHINE_TOKEN), "{mode:o}: {run:?}");
    }
    set_mode(&token, 0o600);
    let run = m.run(&["ready"], &[]);
    assert!(run.ran(), "{run:?}");
}

#[test]
fn with_json_an_error_is_the_problem_object_on_stderr() {
    let m = Muster::configured();
    set_mode(&m.config_dir().join("token"), 0o644);
    let run = m.run(&["--json", "ready"], &[]);
    let problem: Problem =
        serde_json::from_str(run.stderr.trim()).unwrap_or_else(|e| panic!("{e}: {run:?}"));
    assert_eq!(problem.code(), ExitCode::Unauthorized);
    assert_eq!(run.code, Some(i32::from(problem.code().code())));
    assert_eq!(problem.status(), 401);
}

#[test]
fn a_command_line_that_doesnt_parse_is_exit_1_and_help_and_version_are_exit_0() {
    let m = Muster::configured();
    let code = |args: &[&str]| m.run(args, &[]).code;
    assert_eq!(code(&["frobnicate"]), Some(1));
    assert_eq!(code(&["show", "uwb-017"]), Some(1));
    assert_eq!(code(&["claim", "uwb-1", "--lease", "-5m"]), Some(1));
    assert_eq!(code(&["--help"]), Some(0));
    assert_eq!(code(&["--version"]), Some(0));
}

#[test]
fn schema_is_answered_without_any_settings() {
    // No config directory at all: `schema` never reads one.
    let m = Muster::configured();
    std::fs::remove_dir_all(m.config_dir()).unwrap();
    let run = m.run(&["schema", "task"], &[]);
    assert!(!run.stderr.contains("config file"), "{run:?}");
    assert!(
        run.code == Some(0) || run.stderr.contains("schema isn't built yet"),
        "{run:?}"
    );
    assert!(run.requests.is_empty(), "{run:?}");
}

/// The shortest of the runs of `args`, from spawn to exit: 30 of them, and then as many more
/// as it takes for one to be under `limit`, for two minutes at most.
fn fastest(m: &Muster, args: &[&str], limit: Duration) -> Duration {
    let began = Instant::now();
    let mut fastest = Duration::MAX;
    let mut runs = 0;
    while runs < 30 || (fastest >= limit && began.elapsed() < Duration::from_secs(120)) {
        let start = Instant::now();
        let _ = m.command(args, &[]).output().unwrap();
        fastest = fastest.min(start.elapsed());
        runs += 1;
    }
    fastest
}

#[test]
fn the_cli_starts_in_under_20_ms() {
    // N9. The fastest of many runs, as many as a loaded machine needs to leave one of them
    // alone, since load only ever adds time: what it measures is the work the CLI itself does
    // before it has an answer: process start, the command line, `config.toml`, the token
    // file, the client, and, once `ready` is built, one request to a local server that
    // answers at once. `--project` keeps the repo-mapping lookup out of it.
    let m = Muster::configured();
    let ready = ["--project", "uwb", "ready"];
    // A first run warms the file cache and the dynamic loader.
    assert!(m.run(&ready, &[]).ran());
    let limit = Duration::from_millis(20);
    let configured = fastest(&m, &ready, limit);
    let bare = fastest(&m, &["--version"], limit);
    eprintln!("start-up: {configured:?} with settings, {bare:?} for --version");
    assert!(configured < limit, "{configured:?}");
    assert!(bare < limit, "{bare:?}");
}

#[test]
fn with_json_a_command_line_that_doesnt_parse_is_a_problem_object_too() {
    let m = Muster::configured();
    let run = m.run(&["--json", "show", "uwb-017"], &[]);
    let problem: Problem =
        serde_json::from_str(run.stderr.trim()).unwrap_or_else(|e| panic!("{e}: {run:?}"));
    assert_eq!(problem.code(), ExitCode::BadInput);
    assert_eq!(run.code, Some(1));
    assert!(problem.detail().contains("uwb-017"), "{}", problem.detail());
    // Help isn't an error: it is printed as help, on stdout, and exits 0.
    let out = m.command(&["--json", "--help"], &[]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8(out.stdout).unwrap().contains("Usage:"));
}

/// A test run inside a worker has `MUSTER_AGENT`, `MUSTER_TASK` and the rest in its own
/// environment, and `XDG_*` of the person's; the binary must see none of them, or its
/// own variables decide what a test proves (#207).
#[test]
fn the_binary_gets_none_of_the_test_processs_environment() {
    let m = Muster::configured();
    let out = m.command_of("/usr/bin/env", &[], &[]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let names: Vec<&str> = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, _)| k)
        .collect();
    for name in &names {
        assert!(
            !name.starts_with("MUSTER_")
                && (!name.starts_with("XDG_") || *name == "XDG_CONFIG_HOME"),
            "{name} leaked into the binary's environment: {names:?}"
        );
    }
    assert!(
        names.contains(&"XDG_CONFIG_HOME") && names.contains(&"HOME"),
        "{names:?}"
    );
    // And one it is given, it sees: an entry in `env` is not lost with the rest.
    let out = m
        .command_of("/usr/bin/env", &[], &[("MUSTER_TASK", "uwb-1")])
        .output()
        .unwrap();
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .any(|l| l == "MUSTER_TASK=uwb-1")
    );
}
