//! No test reaches the admin socket or lock of a `musterd` its user runs (GitHub #181).
//!
//! The tests run a `musterd` built with the `test-env` feature, which refuses to run unless
//! its home and every runtime directory are in the test's sandbox
//! (`muster_testkit::sandbox`). So a test that starts the binary any other way fails, and
//! these check that it does. They need no SurrealDB.

use std::fs::File;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use muster_testkit::sandbox::{ROOT_ENV, Sandbox};

const MUSTERD: &str = env!("CARGO_BIN_EXE_musterd");

/// `admin restore-test` of an export that isn't there. It never touches the admin socket or
/// lock, so it is harmless even if the guard let it run with the real directories.
fn restore_test(command: &mut Command) -> Output {
    command
        .args(["--config", "/nonexistent/musterd.toml"])
        .args(["admin", "restore-test", "/nonexistent/export.surql"])
        .args(["--manifest", "/nonexistent/manifest.json"])
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn a_musterd_with_a_directory_outside_its_sandbox_refuses_to_run() {
    let temp = tempfile::tempdir().unwrap();
    let sandbox = Sandbox::new(temp.path());
    let elsewhere = tempfile::tempdir().unwrap();

    // In the sandbox it gets as far as the command's own failure.
    let output = restore_test(&mut sandbox.command(MUSTERD));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(!stderr.contains("sandbox"), "{stderr}");

    let mut no_sandbox = sandbox.command(MUSTERD);
    no_sandbox.env_remove(ROOT_ENV);
    let mut real_runtime = sandbox.command(MUSTERD);
    real_runtime.env("XDG_RUNTIME_DIR", elsewhere.path());
    let mut real_home = sandbox.command(MUSTERD);
    real_home.env("HOME", elsewhere.path());
    for (label, mut command) in [
        ("no sandbox", no_sandbox),
        ("another runtime directory", real_runtime),
        ("another home", real_home),
    ] {
        let output = restore_test(&mut command);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{label}: {stderr}");
        assert!(
            stderr.contains("runs only in a test's sandbox"),
            "{label}: {stderr}"
        );
    }
}

fn expire_all_direct(sandbox: &Sandbox, config: &Path) -> String {
    let output = sandbox
        .command(MUSTERD)
        .arg("--config")
        .arg(config)
        .args(["admin", "expire-all", "--direct"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "{stderr}");
    stderr
}

/// The sandbox replaces `/run/user/<uid>`; it doesn't switch the check of it off.
#[test]
fn a_direct_command_still_refuses_a_server_in_the_users_runtime_directory() {
    let temp = tempfile::tempdir().unwrap();
    let sandbox = Sandbox::new(temp.path());
    let config = temp.path().join("musterd.toml");
    std::fs::write(
        &config,
        format!(
            "bind = \"127.0.0.1:7070\"\n\
             allowed_peers = [\"acruzdebian\"]\n\
             machine_tokens = \"{}\"\n\
             database_url = \"ws://127.0.0.1:1\"\n\
             database_user = \"musterd\"\n",
            temp.path().join("machine-tokens.toml").display()
        ),
    )
    .unwrap();

    let held = sandbox.user_runtime_dir().join("musterd/admin.sock.lock");
    std::fs::create_dir_all(held.parent().unwrap()).unwrap();
    let lock = File::create(&held).unwrap();
    lock.lock().unwrap();
    let stderr = expire_all_direct(&sandbox, &config);
    assert!(stderr.contains("stop `musterd` first"), "{stderr}");
    assert!(
        stderr.contains(&*sandbox.user_runtime_dir().to_string_lossy()),
        "{stderr}"
    );

    // With the lock free it gets past the check, to fail at what comes next.
    lock.unlock().unwrap();
    let stderr = expire_all_direct(&sandbox, &config);
    assert!(!stderr.contains("stop `musterd` first"), "{stderr}");
}
