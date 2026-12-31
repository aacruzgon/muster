//! `cargo xtask deploy` as a whole, with stand-ins on `PATH` for every program it starts, so
//! nothing here reaches GitHub or a server, or depends on the state of this checkout.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const COMMIT: &str = "1111111111111111111111111111111111111111";

/// A stand-in that records its call in `calls` and then does `body`. Written by `sh` and not by
/// this process, as in `src/deploy/tests.rs`, so that running it can't fail as a busy file.
fn stand_in(stubs: &Path, calls: &Path, name: &str, body: &str) {
    let text = format!(
        "#!/bin/sh\necho \"{name} $1\" >> '{}'\n{body}\n",
        calls.display()
    );
    let status = Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
        .arg(stubs.join(name))
        .arg(text)
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}

/// Runs the deploy on a commit that `GitHub` lists no run for. Returns what it answered and the
/// names and first arguments of the programs it started, `git` aside.
fn deploy(args: &[&str]) -> (Output, Vec<String>) {
    let home = tempfile::tempdir().unwrap();
    let (stubs, calls) = (home.path().join("stubs"), home.path().join("calls"));
    fs::create_dir(&stubs).unwrap();
    let git = format!("case $1 in rev-parse) echo {COMMIT} ;; esac");
    stand_in(&stubs, &calls, "git", &git);
    stand_in(&stubs, &calls, "gh", r#"echo '{"workflow_runs": []}'"#);
    stand_in(&stubs, &calls, "cargo", "");
    stand_in(&stubs, &calls, "ssh", "cat > /dev/null");
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["deploy", "--host", "me@host-a", "--local-bin-dir"])
        .arg(home.path().join("bin"))
        .args(args)
        .env("HOME", home.path())
        .env("PATH", format!("{}:/usr/bin:/bin", stubs.display()))
        .output()
        .unwrap();
    let calls = fs::read_to_string(calls).unwrap();
    let calls = calls.lines().filter(|call| !call.starts_with("git "));
    (output, calls.map(str::to_owned).collect())
}

#[test]
fn a_refused_download_stops_the_deploy_before_it_builds_or_reaches_the_server() {
    let (output, calls) = deploy(&[]);
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(!output.status.success(), "{error}");
    assert!(error.contains("nothing was deployed"), "{error}");
    assert!(error.contains(COMMIT), "{error}");
    assert_eq!(calls, ["gh api"], "{error}");
}

/// The same stand-ins do record a call of `ssh`: three, to send, build and switch.
#[test]
fn a_server_only_deploy_asks_github_for_nothing() {
    let (output, calls) = deploy(&["--server-only"]);
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{error}");
    assert_eq!(calls, ["ssh --", "ssh --", "ssh --"], "{error}");
}
