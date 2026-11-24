//! `MUSTER_TOKEN` is the claim on the task `MUSTER_TASK` names, as `rex-agent` sets
//! both for a worker spawned from a task. The CLI sends it only for that task: a
//! worker that also closes or blocks another task, such as a duplicate it found, must
//! not send its own claim's token there. Runs the real binary, which prints the parsed
//! command until Phase 1 builds the commands.

use std::process::Command;

const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Runs `muster` with `MUSTER_TOKEN` set to [`TOKEN`] and `MUSTER_TASK` to `task`.
fn muster(args: &[&str], task: Option<&str>) -> (Option<i32>, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_muster"));
    cmd.args(args)
        .env_remove("MUSTER_TASK")
        .env("MUSTER_TOKEN", TOKEN);
    if let Some(t) = task {
        cmd.env("MUSTER_TASK", t);
    }
    let out = cmd.output().unwrap();
    (out.status.code(), String::from_utf8(out.stderr).unwrap())
}

/// The binary got past parsing: the commands aren't built yet, and it says so.
fn parsed(stderr: &str) -> bool {
    stderr.contains("isn't built yet")
}

#[test]
fn closing_another_task_as_a_duplicate_sends_no_token() {
    let (code, stderr) = muster(&["close", "uwb-2", "--outcome", "duplicate"], Some("uwb-1"));
    assert!(parsed(&stderr), "{code:?} {stderr}");
    assert!(stderr.contains("token: None"), "{stderr}");
    assert!(!stderr.contains(TOKEN), "{stderr}");
}

#[test]
fn close_and_block_send_the_token_for_muster_task_only() {
    let close = |id| ["close", id, "--outcome", "duplicate"];
    let block = |id| ["block", id, "--on", "person", "--reason", "r"];
    for (args, task, sent) in [
        (&close("uwb-1")[..], Some("uwb-1"), true),
        (&block("uwb-1")[..], Some("uwb-1"), true),
        (&block("uwb-2")[..], Some("uwb-1"), false),
        // Without MUSTER_TASK, the token's task is unknown, so it is sent for none.
        (&close("uwb-1")[..], None, false),
        // A MUSTER_TASK that isn't a task id names no task.
        (&close("uwb-1")[..], Some("uwb-01"), false),
    ] {
        let (code, stderr) = muster(args, task);
        assert!(parsed(&stderr), "{args:?} {task:?}: {code:?} {stderr}");
        assert_eq!(stderr.contains(TOKEN), sent, "{args:?} {task:?}: {stderr}");
    }
}

#[test]
fn an_explicit_token_is_sent_for_any_task() {
    let (code, stderr) = muster(
        &["close", "uwb-2", "--token", OTHER, "--outcome", "duplicate"],
        Some("uwb-1"),
    );
    assert!(parsed(&stderr), "{code:?} {stderr}");
    assert!(stderr.contains(OTHER), "{stderr}");
    assert!(!stderr.contains(TOKEN), "{stderr}");
}

#[test]
fn renew_and_release_take_the_token_for_muster_task_only() {
    for verb in ["renew", "release"] {
        let (code, stderr) = muster(&[verb, "uwb-1"], Some("uwb-1"));
        assert!(parsed(&stderr), "{verb}: {code:?} {stderr}");
        assert!(stderr.contains(TOKEN), "{verb}: {stderr}");

        // For another task there is no token, and these need one: bad input.
        let (code, stderr) = muster(&[verb, "uwb-2"], Some("uwb-1"));
        assert!(!parsed(&stderr), "{verb}: {stderr}");
        assert!(!stderr.contains(TOKEN), "{verb}: {stderr}");
        assert!(stderr.contains("--token"), "{verb}: {stderr}");
        assert_eq!(code, Some(1), "{verb}: {stderr}");

        let (code, stderr) = muster(&[verb, "uwb-2", "--token", OTHER], Some("uwb-1"));
        assert!(parsed(&stderr), "{verb}: {code:?} {stderr}");
        assert!(stderr.contains(OTHER), "{verb}: {stderr}");
    }
}
