//! `--force` with `MUSTER_TOKEN` in the environment, as `rex-agent` sets it, with
//! `MUSTER_TASK`, for a worker spawned from a task: the command line must parse, so
//! an orchestrating worker can take a task back, and the token must not be sent, even
//! for the task `MUSTER_TASK` names. Runs the real binary, since clap reads the
//! environment itself.

use std::process::Command;

const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Runs `muster` with `MUSTER_TOKEN` set to `token`, if any, for `uwb-1`, the task
/// the commands below force.
fn muster(args: &[&str], token: Option<&str>) -> (Option<i32>, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_muster"));
    cmd.args(args)
        .env_remove("MUSTER_TOKEN")
        .env_remove("MUSTER_TASK");
    if let Some(t) = token {
        cmd.env("MUSTER_TOKEN", t).env("MUSTER_TASK", "uwb-1");
    }
    let out = cmd.output().unwrap();
    (out.status.code(), String::from_utf8(out.stderr).unwrap())
}

/// The binary got past parsing: the commands aren't built yet, and it says so.
fn parsed(stderr: &str) -> bool {
    stderr.contains("isn't built yet")
}

#[test]
fn force_works_whether_or_not_muster_token_is_set() {
    let block = [
        "block", "uwb-1", "--force", "--on", "person", "--reason", "hung",
    ];
    let close = ["close", "uwb-1", "--force", "--outcome", "done"];
    for args in [&block[..], &close[..]] {
        for token in [None, Some(TOKEN)] {
            let (code, stderr) = muster(args, token);
            assert!(
                parsed(&stderr),
                "{args:?} with {token:?}: {code:?} {stderr}"
            );
            // Under `--force` the environment's token is the caller's own claim, not
            // the forced task's, so it is never sent.
            assert!(!stderr.contains(TOKEN), "{args:?}: {stderr}");
        }
    }
}

#[test]
fn an_explicit_token_with_force_is_still_refused_as_bad_input() {
    let (code, stderr) = muster(
        &[
            "block", "uwb-1", "--force", "--token", TOKEN, "--on", "person", "--reason", "hung",
        ],
        None,
    );
    assert!(!parsed(&stderr), "{stderr}");
    assert!(stderr.contains("cannot be used with"), "{stderr}");
    assert_eq!(code, Some(1));
}
