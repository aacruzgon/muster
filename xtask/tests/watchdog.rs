//! `deploy/watchdog/muster-watchdog`, the check a timer runs on the machine that watches a
//! Muster server: what it tells, and that it tells one outage once. `muster` and the
//! notification are stand-in scripts, under a scratch `HOME`.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// What `muster doctor` does in one run of the watchdog.
#[derive(Debug, Clone, Copy)]
enum Doctor {
    /// Every check passes, one with a warning: exit 0.
    Passes,
    /// A check fails: exit 1.
    Fails,
    /// The server can't be reached: exit 6.
    Unreachable,
    /// The CLI can't use its token: exit 8.
    Refused,
}

impl Doctor {
    const fn script(self) -> &'static str {
        match self {
            Self::Passes => {
                "echo 'ok   server: musterd'; echo 'warn disk_free: 15% free'; exit 0\n"
            }
            Self::Fails => concat!(
                "echo 'ok   server: musterd'; echo 'fail disk_free: 3% free'\n",
                "echo 'fail restore_test: it failed'\n",
                "echo 'muster: a doctor check failed' >&2; exit 1\n",
            ),
            Self::Unreachable => "echo \"muster: can't reach musterd\" >&2; exit 6\n",
            Self::Refused => "echo 'muster: the token file is missing' >&2; exit 8\n",
        }
    }
}

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/watchdog/muster-watchdog")
}

struct Watchdog {
    home: TempDir,
}

/// Writes a script that can run at once: `sh` writes it, so no descriptor of this process
/// holds it open ("text file busy"; `muster_testkit::script::write_executable`).
fn write_script(path: &Path, body: &str) {
    let status = Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf '#!/bin/sh\n%s' "$1" > "$0" && chmod 755 "$0""#,
        ])
        .arg(path)
        .arg(body)
        .status()
        .unwrap();
    assert!(status.success());
}

impl Watchdog {
    fn new() -> Self {
        let watchdog = Self {
            home: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(watchdog.path(".config/muster")).unwrap();
        write_script(
            &watchdog.path("notify"),
            "printf '%s|%s\\n' \"$1\" \"$2\" >>\"$HOME/told\"\n",
        );
        std::fs::write(
            watchdog.path(".config/muster/watchdog.env"),
            "MUSTER_WATCHDOG_MUSTER=\"$HOME/muster\"\nMUSTER_WATCHDOG_NOTIFY=\"$HOME/notify\"\n",
        )
        .unwrap();
        watchdog
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.home.path().join(relative)
    }

    fn command(&self) -> Command {
        self.command_of(&script())
    }

    /// [`Self::command`], for a copy of the script.
    fn command_of(&self, script: &Path) -> Command {
        let mut command = Command::new("/bin/bash");
        command
            .arg(script)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.home.path());
        command
    }

    fn run(&self, doctor: Doctor) -> Output {
        write_script(&self.path("muster"), doctor.script());
        self.command().output().unwrap()
    }

    /// Runs once per entry, each run succeeding.
    fn runs(&self, doctors: &[Doctor]) {
        for &doctor in doctors {
            let output = self.run(doctor);
            assert!(output.status.success(), "{doctor:?}: {output:?}");
        }
    }

    /// The titles told so far, in order.
    fn told(&self) -> Vec<String> {
        std::fs::read_to_string(self.path("told"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.split_once('|').unwrap().0.to_owned())
            .collect()
    }
}

const DOWN: &str = "Muster is unreachable";
const FAILING: &str = "Muster: a health check fails";
const ERROR: &str = "Muster watchdog can't check the server";
const BACK: &str = "Muster is back";

use Doctor::{Fails, Passes, Refused, Unreachable};

#[test]
fn an_outage_is_told_once_at_its_second_run_and_its_end_once() {
    let watchdog = Watchdog::new();
    watchdog.runs(&[Passes, Unreachable]);
    assert_eq!(watchdog.told(), [""; 0]);
    watchdog.runs(&[Unreachable, Unreachable, Unreachable, Passes]);
    assert_eq!(watchdog.told(), [DOWN]);
    watchdog.runs(&[Passes, Passes, Passes]);
    assert_eq!(watchdog.told(), [DOWN, BACK]);
    watchdog.runs(&[Unreachable, Unreachable]);
    assert_eq!(watchdog.told(), [DOWN, BACK, DOWN]);
}

#[test]
fn one_failed_run_and_one_passing_run_in_an_outage_tell_nothing() {
    let watchdog = Watchdog::new();
    watchdog.runs(&[Unreachable, Passes, Unreachable, Passes]);
    assert_eq!(watchdog.told(), [""; 0]);
    watchdog.runs(&[Unreachable, Unreachable, Passes, Unreachable, Unreachable]);
    assert_eq!(watchdog.told(), [DOWN]);
}

#[test]
fn another_kind_of_failure_is_told_once_two_runs_find_it() {
    let watchdog = Watchdog::new();
    watchdog.runs(&[Fails, Fails, Fails]);
    assert_eq!(watchdog.told(), [FAILING]);
    let told = std::fs::read_to_string(watchdog.path("told")).unwrap();
    assert!(
        told.ends_with("|muster doctor: failing checks: disk_free, restore_test\n"),
        "{told}"
    );
    // The server goes down behind the failing check: that is told too.
    watchdog.runs(&[Unreachable]);
    assert_eq!(watchdog.told(), [FAILING]);
    watchdog.runs(&[Unreachable, Unreachable]);
    assert_eq!(watchdog.told(), [FAILING, DOWN]);
    watchdog.runs(&[Refused, Refused]);
    assert_eq!(watchdog.told(), [FAILING, DOWN, ERROR]);
}

#[test]
fn a_notification_that_fails_is_tried_again() {
    let watchdog = Watchdog::new();
    write_script(&watchdog.path("notify"), "exit 1\n");
    watchdog.runs(&[Unreachable]);
    assert!(!watchdog.run(Unreachable).status.success());
    write_script(
        &watchdog.path("notify"),
        "printf '%s|%s\\n' \"$1\" \"$2\" >>\"$HOME/told\"\n",
    );
    watchdog.runs(&[Unreachable, Unreachable]);
    assert_eq!(watchdog.told(), [DOWN]);
}

/// Runs the watchdog with a notifier that never returns, which must be killed with all it
/// started: each process holds this test's pipes open, so the run ends in time only then. The
/// next run tries again.
fn assert_killed_and_tried_again(notifier: &str) {
    let watchdog = Watchdog::new();
    write_script(&watchdog.path("notify"), notifier);
    watchdog.runs(&[Unreachable]);
    let started = Instant::now();
    let output = watchdog
        .command()
        .env("MUSTER_WATCHDOG_NOTIFY_SECONDS", "1")
        .output()
        .unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(120), "the run took {took:?}");
    assert!(!output.status.success(), "{output:?}");
    write_script(
        &watchdog.path("notify"),
        "printf '%s|%s\\n' \"$1\" \"$2\" >>\"$HOME/told\"\n",
    );
    watchdog.runs(&[Unreachable]);
    assert_eq!(watchdog.told(), [DOWN]);
}

#[test]
fn a_notification_that_never_returns_is_killed_and_tried_again() {
    // It ignores SIGTERM, and so do the child and grandchild it waits on, a process whose own
    // parent has exited, which only the kill of the group reaches, and one in a group of its
    // own (`set -m`), which only the kill of the tree reaches; that one ignores SIGHUP, which
    // the kernel sends it once its parent is killed.
    assert_killed_and_tried_again(concat!(
        "trap '' TERM\n(sleep 300 &)\n/bin/sh -c 'sleep 300; :' &\n",
        "/bin/bash -c 'set -m; (trap \"\" HUP; exec sleep 300) & wait' &\nwait\n",
    ));
}

/// The notifier's last child ends when its first one does, whose pipe it reads, and leaves a
/// process in a group of its own. If the first were killed before the last is stopped, nothing
/// would lead to that process any more; the children between them give the last time to end.
#[test]
fn a_child_that_ends_with_another_leaves_nothing_running() {
    assert_killed_and_tried_again(concat!(
        "trap '' TERM\nmkfifo \"$HOME/pipe\"\nsleep 300 >\"$HOME/pipe\" &\n",
        "for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do sleep 300 & done\n",
        "/bin/bash -c 'set -m; sleep 300 & cat' <\"$HOME/pipe\" &\nwait\n",
    ));
}

/// The kernel sends SIGHUP to a whole process group that is orphaned while a process in it is
/// stopped, as `stop_tree` stops the notifier's. In launchd's session, where the `LaunchAgent`
/// and GitHub's macOS runners are, macOS also does so when a process that launchd inherited
/// exits in the group, so killing a notifier could kill the watchdog, and this test's process
/// with it. Here the group is orphaned for certain: the process that ties it to its session
/// exits once the notifier is stopped.
#[test]
fn a_stopped_notifier_in_an_orphaned_group_does_not_end_the_watchdog() {
    let watchdog = Watchdog::new();
    write_script(
        &watchdog.path("notify"),
        concat!(
            "echo $$ >\"$HOME/notifier\"\nkill -STOP $$\n",
            "printf '%s|%s\\n' \"$1\" \"$2\" >>\"$HOME/told\"\n",
        ),
    );
    watchdog.runs(&[Unreachable]);
    let run = watchdog.command();
    let mut leader = Command::new("/bin/sh")
        .args([
            "-c",
            concat!(
                "\"$@\" &\nn=0\n",
                "until ps -o stat= -p \"$(cat \"$HOME/notifier\")\" | grep -q T; do\n",
                "  n=$((n + 1)); [ \"$n\" -lt 1200 ] || exit 1; sleep 0.05\ndone",
            ),
            "sh",
        ])
        .arg(run.get_program())
        .args(run.get_args())
        .env_clear()
        .envs(
            run.get_envs()
                .filter_map(|(key, value)| Some((key, value?))),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut stdout = leader.stdout.take().unwrap();
    assert!(leader.wait().unwrap().success());

    // The notifier goes on, unless the SIGHUP has ended it.
    let notifier = std::fs::read_to_string(watchdog.path("notifier")).unwrap();
    Command::new("kill")
        .args(["-CONT", notifier.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap();
    // The pipe closes when the watchdog has ended.
    let mut log = String::new();
    stdout.read_to_string(&mut log).unwrap();
    assert_eq!(watchdog.told(), [DOWN], "{log}");
    let state = std::fs::read_to_string(watchdog.path(".local/state/muster-watchdog/state"));
    assert_eq!(state.unwrap(), "told down\nlast down\ncount 2\n", "{log}");
}

/// A notifier that ignores SIGTERM, and so does its child. Both hold the watchdog's stdout.
const HANGS: &str = "trap '' TERM\necho ready\nsleep 300 &\nwait\n";

/// Reads the rest of `stdout`, which closes only when the watchdog, its notifier and the
/// notifier's child have all ended.
fn assert_all_end(mut stdout: impl Read) {
    let started = Instant::now();
    stdout.read_to_end(&mut Vec::new()).unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(120), "the stop took {took:?}");
}

/// The notifier is in a process group of its own, which launchd doesn't end with the job's.
#[test]
fn a_watchdog_that_is_stopped_ends_its_notifier() {
    for (signal, number) in [("HUP", 1), ("INT", 2), ("TERM", 15)] {
        let watchdog = Watchdog::new();
        write_script(&watchdog.path("notify"), HANGS);
        watchdog.runs(&[Unreachable]);
        let mut run = watchdog.command().stdout(Stdio::piped()).spawn().unwrap();
        let mut stdout = run.stdout.take().unwrap();
        let mut log = Vec::new();
        while !log.ends_with(b"ready\n") {
            let mut byte = [0];
            stdout.read_exact(&mut byte).unwrap();
            log.extend(byte);
        }
        let status = Command::new("kill")
            .args([&format!("-{signal}"), &run.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(run.wait().unwrap().code(), Some(128 + number), "{signal}");
        assert_all_end(stdout);
    }
}

/// No signal from outside can be timed to just before or just after the notifier's launch, so
/// a copy of the script signals itself there.
#[test]
fn a_stop_around_the_launch_leaves_no_notifier() {
    const LAUNCH: &str = "\n  \"$@\" </dev/null &\n";
    let text = std::fs::read_to_string(script()).unwrap();
    assert_eq!(text.matches(LAUNCH).count(), 1);
    for with in [
        format!("\n  kill -TERM $${LAUNCH}"),
        format!("{LAUNCH}  kill -TERM $$\n"),
    ] {
        let watchdog = Watchdog::new();
        write_script(&watchdog.path("notify"), HANGS);
        watchdog.runs(&[Unreachable]);
        let copy = watchdog.path("muster-watchdog");
        std::fs::write(&copy, text.replace(LAUNCH, &with)).unwrap();
        let mut run = watchdog
            .command_of(&copy)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = run.stdout.take().unwrap();
        assert_eq!(run.wait().unwrap().code(), Some(128 + 15), "{with:?}");
        assert_all_end(stdout);
    }
}

#[test]
fn the_number_of_runs_that_must_agree_is_a_setting() {
    let watchdog = Watchdog::new();
    let env = watchdog.path(".config/muster/watchdog.env");
    let mut settings = std::fs::read_to_string(&env).unwrap();
    settings.push_str("MUSTER_WATCHDOG_AFTER=1\n");
    std::fs::write(&env, settings).unwrap();
    watchdog.runs(&[Fails, Unreachable, Passes]);
    assert_eq!(watchdog.told(), [FAILING, DOWN, BACK]);
}

#[test]
fn a_state_it_cannot_read_is_as_none() {
    let watchdog = Watchdog::new();
    let state = watchdog.path(".local/state/muster-watchdog/state");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    // A `told` that names no kind is no memory of what was told: the outage is told at
    // its second run, as with no state, not at its first.
    for told in ["told bogus\n", "told \n"] {
        std::fs::write(&state, format!("{told}last down\ncount 5\n")).unwrap();
        std::fs::remove_file(watchdog.path("told")).ok();
        watchdog.runs(&[Unreachable]);
        assert_eq!(watchdog.told(), [""; 0], "{told:?}");
        watchdog.runs(&[Unreachable]);
        assert_eq!(watchdog.told(), [DOWN], "{told:?}");
    }
    // A count that bash can't add one to would wrap below zero and never tell.
    std::fs::write(&state, "told ok\nlast down\ncount 9223372036854775807\n").unwrap();
    std::fs::remove_file(watchdog.path("told")).ok();
    watchdog.runs(&[Unreachable, Unreachable]);
    assert_eq!(watchdog.told(), [DOWN]);
}

#[test]
fn a_test_notification_checks_nothing() {
    let watchdog = Watchdog::new();
    let output = watchdog.command().arg("--test").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(watchdog.told(), ["Muster watchdog"]);
    assert!(!watchdog.path(".local/state/muster-watchdog").exists());
}
