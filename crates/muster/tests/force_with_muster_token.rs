//! `--force` with `MUSTER_TOKEN` in the environment, as `rex-agent` sets it, with
//! `MUSTER_TASK`, for a worker spawned from a task: the command line must be accepted,
//! so an orchestrating worker can take a task back, and the token must not be used,
//! even for the task `MUSTER_TASK` names. Runs the real binary, since the environment
//! is read by the process.
//!
//! The commands send nothing yet, so what is observed from outside is acceptance and
//! the messages; that the parsed command holds no token under `--force` is checked on
//! the arguments, in `cli.rs`.

mod support;

use support::Muster;

const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[test]
fn force_works_whether_or_not_muster_token_is_set() {
    let m = Muster::configured();
    let block = [
        "block", "uwb-1", "--force", "--on", "person", "--reason", "hung",
    ];
    let close = ["close", "uwb-1", "--force", "--outcome", "done"];
    for args in [&block[..], &close[..]] {
        for env in [
            &[][..],
            &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", TOKEN)],
            // Even a token that couldn't be sent doesn't stop a forced command: under
            // `--force` it is never looked at.
            &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", "")],
        ] {
            let run = m.run(args, env);
            assert!(run.built_yet(), "{args:?} with {env:?}: {run:?}");
            // Under `--force` the environment's token is the caller's own claim, not
            // the forced task's, so it is never sent, and nothing echoes it.
            assert!(!run.stderr.contains(TOKEN), "{args:?}: {run:?}");
        }
    }
}

#[test]
fn an_explicit_token_with_force_is_still_refused_as_bad_input() {
    let m = Muster::configured();
    let run = m.run(
        &[
            "block", "uwb-1", "--force", "--token", OTHER, "--on", "person", "--reason", "hung",
        ],
        &[],
    );
    assert!(!run.built_yet(), "{run:?}");
    assert!(run.stderr.contains("cannot be used with"), "{run:?}");
    assert_eq!(run.code, Some(1), "{run:?}");
}
