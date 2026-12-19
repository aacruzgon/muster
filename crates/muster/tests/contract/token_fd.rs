//! See `main.rs`: every holder write, its token given by `--token-fd 3` from a pipe, gives
//! the same document, problem and exit code as with `--token`. Each pair of runs is made
//! on two rigs alike: the clock is stopped and moved on as much in both, so what differs
//! between their outputs is only what [`golden::redact`] replaces.

use super::golden;
use super::rig::{Rig, Run};

/// The holder writes, each after `uwb-1` is claimed by `w-1`, with the token's flags
/// left to add.
const WRITES: &[&[&str]] = &[
    &[
        "--json", "--agent", "w-1", "renew", "uwb-1", "--lease", "30m",
    ],
    &[
        "--json",
        "--agent",
        "w-1",
        "release",
        "uwb-1",
        "--note",
        "Handing back.",
    ],
    &[
        "--json",
        "--agent",
        "w-1",
        "close",
        "uwb-1",
        "--report",
        "Done, with tests.",
    ],
    &[
        "--json", "--agent", "w-1", "block", "uwb-1", "--on", "person", "--reason", "r",
    ],
];

/// What a run shows an agent, with what differs from run to run made the same.
fn seen(run: &Run) -> (i32, serde_json::Value, serde_json::Value) {
    let parse = |text: &str| {
        if text.trim().is_empty() {
            serde_json::Value::Null
        } else {
            golden::redact(&serde_json::from_str(text.trim_end()).unwrap())
        }
    };
    (run.code, parse(&run.stdout), parse(&run.stderr))
}

/// A rig with `uwb-1` and `uwb-2`, and `uwb-1` claimed by `w-1`: its token.
fn claimed() -> (Rig, String) {
    let rig = Rig::new();
    rig.add_project("uwb");
    rig.create("uwb", "one");
    rig.create("uwb", "two");
    let token = rig.claim("w-1", "uwb-1");
    (rig, token)
}

/// `write` with `--token`, and with `--token-fd 3`, after `before` on each rig.
fn both_ways(write: &[&str], before: impl Fn(&Rig, &str)) -> (Run, Run) {
    let (flag, token) = claimed();
    before(&flag, &token);
    let mut args = write.to_vec();
    args.extend(["--token", &token]);
    let by_flag = flag.run(&args);

    let (piped, token) = claimed();
    before(&piped, &token);
    let mut args = write.to_vec();
    args.extend(["--token-fd", "3"]);
    let by_fd = piped.run_with_fd3(&args, &format!("{token}\n"));
    assert!(!by_fd.stderr.contains(&token), "{by_fd:?}");
    (by_flag, by_fd)
}

#[test]
fn every_holder_write_gives_the_same_with_token_fd_as_with_token() {
    for write in WRITES {
        let (by_flag, by_fd) = both_ways(write, |_, _| {});
        assert_eq!(by_flag.code, 0, "{write:?}: {by_flag:?}");
        assert_eq!(seen(&by_flag), seen(&by_fd), "{write:?}");
    }
}

#[test]
fn a_dead_token_is_lease_lost_either_way() {
    for write in WRITES {
        // The claim is released, then taken again: the first token is dead.
        let (by_flag, by_fd) = both_ways(write, |rig, token| {
            rig.json(&["--agent", "w-1", "release", "uwb-1", "--token", token]);
            rig.claim("w-2", "uwb-1");
        });
        assert_eq!(by_flag.code, 4, "{write:?}: {by_flag:?}");
        assert_eq!(seen(&by_flag), seen(&by_fd), "{write:?}");
    }
}
