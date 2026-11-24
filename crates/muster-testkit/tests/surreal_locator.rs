//! Finding the `surreal` binary, checking its version, and what a missing binary does: skip,
//! or fail under `MUSTER_REQUIRE_SURREAL=1`. These tests use stand-in scripts, so they run
//! without SurrealDB installed.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tokio::sync::{Mutex, MutexGuard};

use muster_testkit::surreal::{
    BinaryMissing, Locator, PINNED_VERSION, Requirement, ScratchConfig, ScratchServer, Storage,
    SurrealError,
};

/// Writing a script and running it from several threads at once can fail with "text file
/// busy" (another thread's fork holds the write handle until its exec), so these tests take
/// turns.
static TURN: Mutex<()> = Mutex::const_new(());

/// For the tests that aren't async.
fn take_turn() -> MutexGuard<'static, ()> {
    TURN.blocking_lock()
}

/// A `surreal` stand-in in `dir` that prints `output` for any arguments and exits.
fn script(dir: &Path, name: &str, output: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\necho '{output}'\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn locator(bin: Option<&Path>, path: Option<&Path>, requirement: Requirement) -> Locator {
    Locator::new(
        bin.map(|b| b.as_os_str().to_owned()),
        path.map(|p| p.as_os_str().to_owned()),
        requirement,
        PINNED_VERSION,
    )
}

#[test]
fn the_pin_is_the_one_adr_0001_names() {
    assert_eq!(PINNED_VERSION, "4.0.1");
}

#[test]
fn the_env_binary_wins_over_path() {
    let _turn = take_turn();
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let named = script(a.path(), "mine", "x");
    script(b.path(), "surreal", "x");
    let found = locator(Some(&named), Some(b.path()), Requirement::Optional).resolve();
    assert_eq!(found.unwrap(), named);
}

#[test]
fn path_is_searched_in_order_when_no_binary_is_named() {
    let _turn = take_turn();
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let second = script(b.path(), "surreal", "x");
    let search = std::env::join_paths([a.path(), b.path()]).unwrap();
    let found = Locator::new(
        None,
        Some(search.clone()),
        Requirement::Optional,
        PINNED_VERSION,
    )
    .resolve();
    assert_eq!(found.unwrap(), second, "skips the directory without one");

    let first = script(a.path(), "surreal", "x");
    let found = Locator::new(None, Some(search), Requirement::Optional, PINNED_VERSION).resolve();
    assert_eq!(found.unwrap(), first, "the first directory wins");
}

#[test]
fn an_empty_env_binary_falls_through_to_path() {
    let _turn = take_turn();
    let dir = tempfile::tempdir().unwrap();
    let on_path = script(dir.path(), "surreal", "x");
    let found = Locator::new(
        Some(OsString::new()),
        Some(dir.path().into()),
        Requirement::Optional,
        PINNED_VERSION,
    )
    .resolve();
    assert_eq!(found.unwrap(), on_path);
}

#[test]
fn a_named_binary_that_is_missing_is_not_replaced_by_one_on_path() {
    let _turn = take_turn();
    let dir = tempfile::tempdir().unwrap();
    script(dir.path(), "surreal", "x");
    let gone = dir.path().join("nope");
    let missing = locator(Some(&gone), Some(dir.path()), Requirement::Required)
        .resolve()
        .unwrap_err();
    assert_eq!(
        missing,
        BinaryMissing {
            requirement: Requirement::Required,
            named: Some(gone.clone())
        }
    );
    assert!(missing.to_string().contains("MUSTER_SURREAL_BIN"));
    assert!(missing.to_string().contains(gone.to_str().unwrap()));
}

#[test]
fn a_file_that_is_not_executable_is_not_a_binary() {
    let _turn = take_turn();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("surreal");
    fs::write(&path, "not a program").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        locator(None, Some(dir.path()), Requirement::Optional)
            .resolve()
            .is_err()
    );
    assert!(
        locator(Some(&path), None, Requirement::Optional)
            .resolve()
            .is_err()
    );
    // A directory named `surreal` isn't one either.
    let nested = tempfile::tempdir().unwrap();
    fs::create_dir(nested.path().join("surreal")).unwrap();
    assert!(
        locator(None, Some(nested.path()), Requirement::Optional)
            .resolve()
            .is_err()
    );
}

#[test]
fn no_binary_and_no_path_is_missing_and_says_so() {
    let missing = locator(None, None, Requirement::Optional)
        .resolve()
        .unwrap_err();
    assert_eq!(
        missing,
        BinaryMissing {
            requirement: Requirement::Optional,
            named: None
        }
    );
    assert!(missing.to_string().contains("no `surreal` on PATH"));
}

fn config_with(locator: Locator) -> ScratchConfig {
    let mut config = ScratchConfig::new(Storage::Memory);
    config.locator = locator;
    config
}

#[tokio::test]
async fn a_binary_of_another_version_is_refused() {
    let _turn = TURN.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let old = script(dir.path(), "surreal", "3.9.9 for linux on x86_64");
    let error = ScratchServer::start_with(&config_with(locator(
        Some(&old),
        None,
        Requirement::Optional,
    )))
    .await
    .unwrap_err();
    assert!(
        matches!(&error, SurrealError::VersionMismatch { found, expected }
            if found == "3.9.9" && expected == PINNED_VERSION),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_version_that_cannot_be_read_is_refused() {
    let _turn = TURN.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let odd = script(dir.path(), "surreal", "surreal: command rewritten");
    let error = ScratchServer::start_with(&config_with(locator(
        Some(&odd),
        None,
        Requirement::Optional,
    )))
    .await
    .unwrap_err();
    assert!(
        matches!(error, SurrealError::VersionUnreadable { .. }),
        "{error:?}"
    );
}

#[tokio::test]
async fn the_expected_version_can_be_overridden_for_the_upgrade_matrix() {
    let _turn = TURN.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let newer = script(dir.path(), "surreal", "4.1.0 for linux on x86_64");
    let override_to = |v: &str| {
        Locator::new(
            Some(newer.as_os_str().to_owned()),
            None,
            Requirement::Optional,
            v,
        )
    };
    // With the override the version check passes, and the stand-in then fails to serve: the
    // error is the server not becoming ready, which is only reached past the version check.
    let accepted = ScratchServer::start_with(&config_with(override_to("4.1.0")))
        .await
        .unwrap_err();
    assert!(
        matches!(accepted, SurrealError::NotReady { .. }),
        "{accepted:?}"
    );
    let refused = ScratchServer::start_with(&config_with(override_to(PINNED_VERSION)))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, SurrealError::VersionMismatch { .. }),
        "{refused:?}"
    );
}

#[tokio::test]
async fn start_or_skip_returns_none_for_a_missing_optional_binary() {
    let config = config_with(locator(None, None, Requirement::Optional));
    assert!(ScratchServer::start_or_skip_with(&config).await.is_none());
}

#[tokio::test]
#[should_panic(expected = "MUSTER_SURREAL_BIN")]
async fn start_or_skip_fails_for_a_missing_required_binary() {
    let config = config_with(locator(None, None, Requirement::Required));
    ScratchServer::start_or_skip_with(&config).await;
}

#[test]
fn the_requirement_comes_from_the_environment_the_way_ci_sets_it() {
    // Run in a child process, since a test may not change this process's environment.
    let _turn = take_turn();
    let optional = run_probe(&[("PATH", "/nonexistent")]);
    assert!(optional.status.success(), "{}", stderr(&optional));
    let text = stderr(&optional);
    assert!(text.contains("SKIPPED"), "{text}");
    assert!(
        text.contains("MUSTER_REQUIRE_SURREAL=1"),
        "the skip says how to make it fail: {text}"
    );

    let required = run_probe(&[("PATH", "/nonexistent"), ("MUSTER_REQUIRE_SURREAL", "1")]);
    assert!(
        !required.status.success(),
        "a missing binary must fail when required"
    );
    let text = stderr(&required);
    assert!(
        text.contains("cannot start a throwaway SurrealDB"),
        "{text}"
    );
    assert!(!text.contains("SKIPPED"), "{text}");

    // Only `1` requires it.
    let other = run_probe(&[("PATH", "/nonexistent"), ("MUSTER_REQUIRE_SURREAL", "yes")]);
    assert!(other.status.success(), "{}", stderr(&other));
}

#[test]
fn the_binary_and_version_come_from_the_environment() {
    let _turn = take_turn();
    let dir = tempfile::tempdir().unwrap();
    let fake = script(dir.path(), "mine", "4.1.0 for linux on x86_64");
    let fake = fake.to_str().unwrap();
    // A named binary of another version fails the probe with the mismatch...
    let wrong = run_probe(&[("MUSTER_SURREAL_BIN", fake)]);
    assert!(!wrong.status.success());
    assert!(
        stderr(&wrong).contains("expected 4.0.1"),
        "{}",
        stderr(&wrong)
    );
    // ...and naming the version it has moves the check on to the start-up.
    let named = run_probe(&[
        ("MUSTER_SURREAL_BIN", fake),
        ("MUSTER_SURREAL_VERSION", "4.1.0"),
    ]);
    assert!(!named.status.success());
    assert!(
        stderr(&named).contains("did not become ready"),
        "{}",
        stderr(&named)
    );
    // A named binary that isn't there skips when optional, and the message names it.
    let gone = run_probe(&[("MUSTER_SURREAL_BIN", "/nonexistent/surreal")]);
    assert!(gone.status.success(), "{}", stderr(&gone));
    assert!(
        stderr(&gone).contains("/nonexistent/surreal"),
        "{}",
        stderr(&gone)
    );
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs the probe test below in a child process with `env` set, and no other of the
/// variables the locator reads.
fn run_probe(env: &[(&str, &str)]) -> std::process::Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "probe_for_the_child_process",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env_remove("MUSTER_SURREAL_BIN")
        .env_remove("MUSTER_REQUIRE_SURREAL")
        .env_remove("MUSTER_SURREAL_VERSION")
        .env("MUSTER_TESTKIT_PROBE", "1");
    for (name, value) in env {
        command.env(name, value);
    }
    command.output().unwrap()
}

/// Does nothing unless a parent test started it: then it asks for a server as a test would.
#[tokio::test]
async fn probe_for_the_child_process() {
    if std::env::var_os("MUSTER_TESTKIT_PROBE").is_none() {
        return;
    }
    let started = ScratchServer::start_or_skip(Storage::Memory).await;
    if started.is_some() {
        println!("started a server");
    }
}
