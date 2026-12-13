//! `deploy/launchd/launchd-run`, the shim the Mac's launchd jobs run under, as launchd
//! stops it: `SIGTERM` to the shim alone. launchd's own `SIGKILL` at `ExitTimeOut` reaches
//! only the shim, so the deadline that ends a command is the shim's.

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

fn deploy(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../deploy")
        .join(file)
}

/// The shim running `script` under `sh`, with `env` added to its environment, and the pid
/// the script prints first, once it has set its traps.
fn start(script: &str, env: &[(&str, &str)]) -> (Child, String) {
    start_under("/bin/sh", script, env)
}

/// [`start`], with the shim run by `shell` rather than `/bin/sh`.
fn start_under(shell: &str, script: &str, env: &[(&str, &str)]) -> (Child, String) {
    let mut command = Command::new(shell);
    command
        .arg(deploy("launchd/launchd-run"))
        .args(["/bin/sh", "-c", script])
        .env_remove("LAUNCHD_RUN_KILL_AFTER")
        .envs(env.iter().copied())
        .stdout(Stdio::piped());
    let mut shim = command.spawn().unwrap();
    let mut pid = String::new();
    BufReader::new(shim.stdout.take().unwrap())
        .read_line(&mut pid)
        .unwrap();
    (shim, pid.trim().to_owned())
}

fn signal(signal: &str, pid: &str) -> bool {
    Command::new("kill")
        .args([signal, pid])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Sends the shim `SIGTERM` and waits up to 15 s for it. On a timeout, kills both processes
/// the test started and fails.
fn stop(shim: &mut Child, command: &str) -> ExitStatus {
    assert!(signal("-TERM", &shim.id().to_string()));
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Some(status) = shim.try_wait().unwrap() {
            return status;
        }
        sleep(Duration::from_millis(50));
    }
    shim.kill().unwrap();
    shim.wait().unwrap();
    signal("-KILL", command);
    panic!("launchd-run is still waiting for its command 15 s after SIGTERM");
}

#[test]
fn a_command_that_outlasts_the_stop_is_killed_by_the_shim() {
    let (mut shim, command) = start(
        "trap '' TERM; echo $$; while :; do sleep 1; done",
        &[("LAUNCHD_RUN_KILL_AFTER", "1")],
    );
    let status = stop(&mut shim, &command);
    assert_eq!(status.code(), Some(128 + 9));
    assert!(!signal("-0", &command), "the command is still running");
}

#[test]
fn a_command_that_stops_in_time_ends_the_shim_at_once_with_its_status() {
    let (mut shim, command) = start(
        "trap 'exit 3' TERM; echo $$; while :; do sleep 1; done",
        &[],
    );
    let started = Instant::now();
    let status = stop(&mut shim, &command);
    assert_eq!(status.code(), Some(3));
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// A command that exits the moment it gets `SIGTERM` can be gone, reaped by the shell, before
/// the interrupted `wait` returns; the shim still passes on its status, not the 143 of the
/// interrupted `wait`. Under every `sh` at hand: macOS's is bash, the PC's (and CI's) dash.
#[test]
fn a_command_that_exits_at_once_on_the_stop_passes_its_status_on_under_every_sh() {
    let shells = ["/bin/sh", "/bin/dash", "/bin/bash"];
    for shell in shells.into_iter().filter(|shell| Path::new(shell).exists()) {
        for _ in 0..3 {
            // `wait`, unlike a foreground `sleep`, lets the trap run at once.
            let (mut shim, command) = start_under(
                shell,
                "trap 'exit 3' TERM; echo $$; while :; do sleep 1 & wait; done",
                &[],
            );
            let status = stop(&mut shim, &command);
            assert_eq!(status.code(), Some(3), "under {shell}");
        }
    }
}

/// The deadline is the clock's, not a count of `sleep 1`s. A job that launchd isn't itself
/// stopping can have each second stretched: 28 of them took 31.9 s on macOS 27.2 after a
/// `launchctl kill SIGTERM`, and past `ExitTimeOut` launchd's `SIGKILL` reaches only the
/// shim. Here every `sleep` takes 2 s, so counting 4 of them would kill at 8 s.
#[test]
fn the_deadline_holds_when_each_sleep_runs_long() {
    let dir = tempfile::tempdir().unwrap();
    let sleep = dir.path().join("sleep");
    std::fs::write(&sleep, "#!/bin/sh\nexec /bin/sleep 2\n").unwrap();
    std::fs::set_permissions(&sleep, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let (mut shim, command) = start(
        "trap '' TERM; echo $$; while :; do sleep 1; done",
        &[("LAUNCHD_RUN_KILL_AFTER", "4"), ("PATH", &path)],
    );
    let started = Instant::now();
    let status = stop(&mut shim, &command);
    let elapsed = started.elapsed();
    assert_eq!(status.code(), Some(128 + 9));
    assert!(
        elapsed < Duration::from_secs(6),
        "killed {elapsed:?} after the stop, for a deadline of 4 s"
    );
}

#[test]
fn the_shim_kills_before_every_plist_s_exit_timeout() {
    let shim = std::fs::read_to_string(deploy("launchd/launchd-run")).unwrap();
    let kill_after: u32 = shim
        .split_once("LAUNCHD_RUN_KILL_AFTER:-")
        .and_then(|(_, rest)| rest.split_once('}'))
        .unwrap()
        .0
        .parse()
        .unwrap();
    for plist in [
        "launchd/com.alancruz.musterd.plist",
        "launchd/com.alancruz.muster-surreal.plist",
        "launchd/local/musterd.plist",
        "launchd/local/surreal.plist",
    ] {
        let text = std::fs::read_to_string(deploy(plist)).unwrap();
        let exit_timeout: u32 = text
            .split_once("<key>ExitTimeOut</key>")
            .and_then(|(_, rest)| rest.split_once("<integer>"))
            .and_then(|(_, rest)| rest.split_once("</integer>"))
            .unwrap_or_else(|| panic!("{plist} has no ExitTimeOut"))
            .0
            .parse()
            .unwrap();
        assert!(
            kill_after < exit_timeout,
            "{plist}: {kill_after} s is not inside ExitTimeOut's {exit_timeout} s"
        );
    }
}
