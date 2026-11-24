//! `MUSTER_TOKEN` is the claim on the task `MUSTER_TASK` names, as `rex-agent` sets
//! both for a worker spawned from a task. The CLI uses it only for that task: a worker
//! that also closes or blocks another task, such as a duplicate it found, must not send
//! its own claim's token there.
//!
//! These run the real binary, since it reads the process environment, against a
//! server that records every request (`support`). Until C2 builds the commands they
//! send nothing (their stubs say so), so the token's journey into a request is tested
//! where it is decided, on the parsed arguments, in `cli.rs`'s tests and `config.rs`'s,
//! and here what is seen from outside is whether the command line was accepted and
//! what the process said: that a worker's environment is read at all, that an empty
//! token is refused, not sent as `""`, and that no message repeats a token. Once the
//! commands send, the same assertions also check what reached the server.

mod support;

use support::Muster;

const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

const BLOCK: [&str; 5] = ["--on", "person", "--reason", "r", "--force"];

#[test]
fn an_empty_muster_token_for_its_task_is_refused_before_anything_is_sent() {
    let m = Muster::configured();
    for verb in ["close", "renew", "release"] {
        let run = m.run(
            &[verb, "uwb-1"],
            &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", "")],
        );
        assert!(!run.ran(), "{verb}: {run:?}");
        assert!(
            run.stderr.contains("MUSTER_TOKEN is empty"),
            "{verb}: {run:?}"
        );
        assert_eq!(run.code, Some(1), "{verb}: {run:?}");
    }
    let run = m.run(
        &["block", "uwb-1", "--on", "person", "--reason", "r"],
        &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", "")],
    );
    assert!(!run.ran(), "{run:?}");
    assert!(run.stderr.contains("MUSTER_TOKEN is empty"), "{run:?}");
    assert_eq!(run.code, Some(1), "{run:?}");
}

#[test]
fn an_empty_muster_token_for_another_task_or_under_force_is_not_in_the_way() {
    let m = Muster::configured();
    let env = [("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", "")];
    // The token isn't this task's: it is never going to be sent, so it isn't judged.
    assert!(
        m.run(&["close", "uwb-2", "--outcome", "duplicate"], &env)
            .ran()
    );
    // Under `--force` the environment's token is ignored altogether.
    assert!(m.run(&["close", "uwb-1", "--force"], &env).ran());
    let mut block = vec!["block", "uwb-1"];
    block.extend(BLOCK);
    assert!(m.run(&block, &env).ran());
    // And an explicit token is the one that counts: once sent, it is the one sent.
    let run = m.run(&["close", "uwb-1", "--token", OTHER], &env);
    assert!(run.ran(), "{run:?}");
    assert!(run.requests.is_empty() || run.sent(OTHER), "{run:?}");
}

#[test]
fn a_worker_closing_another_task_as_a_duplicate_gets_past_parsing() {
    let m = Muster::configured();
    let run = m.run(
        &["close", "uwb-2", "--outcome", "duplicate"],
        &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", TOKEN)],
    );
    assert!(run.ran(), "{run:?}");
    // The worker's own claim doesn't travel with a request about another task.
    assert!(!run.sent(TOKEN), "{run:?}");
    assert!(!run.stderr.contains(TOKEN), "{run:?}");
}

#[test]
fn renew_and_release_take_the_token_for_muster_task_only() {
    let m = Muster::configured();
    for verb in ["renew", "release"] {
        let env = [("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", TOKEN)];
        let run = m.run(&[verb, "uwb-1"], &env);
        assert!(run.ran(), "{verb}: {run:?}");
        // Once the command sends, the token it took is the one sent.
        assert!(
            run.requests.is_empty() || run.sent(TOKEN),
            "{verb}: {run:?}"
        );

        // For another task there is no token, and these need one: bad input.
        let run = m.run(&[verb, "uwb-2"], &env);
        assert!(!run.ran(), "{verb}: {run:?}");
        assert!(run.stderr.contains("--token"), "{verb}: {run:?}");
        assert!(!run.stderr.contains(TOKEN), "{verb}: {run:?}");
        assert_eq!(run.code, Some(1), "{verb}: {run:?}");

        let run = m.run(&[verb, "uwb-2", "--token", OTHER], &env);
        assert!(run.ran(), "{verb}: {run:?}");
        assert!(!run.sent(TOKEN), "{verb}: {run:?}");
    }
}

#[test]
fn a_malformed_muster_token_is_refused_and_never_repeated() {
    let m = Muster::configured();
    let secret = format!("{TOKEN}z");
    let run = m.run(
        &["close", "uwb-1"],
        &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", &secret)],
    );
    assert!(!run.ran(), "{run:?}");
    assert!(!run.sent(&secret), "{run:?}");
    assert!(!run.stderr.contains(&secret), "{run:?}");
    assert_eq!(run.code, Some(1), "{run:?}");
}
