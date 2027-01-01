//! `deploy/launchd/launchd-run`, the shim the Mac's launchd jobs run under, as launchd
//! stops it: `SIGTERM` to the shim alone. launchd's own `SIGKILL` at `ExitTimeOut` reaches
//! only the shim, so the deadline that ends a command is the shim's.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

fn deploy(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../deploy")
        .join(file)
}

/// The interpreter on the shim's first line, which is what launchd runs it with. `None` on a
/// Linux without it, where the test that asked returns early, saying why on stderr; not where
/// `CI` is set, so that CI can't lose these tests unnoticed.
fn interpreter() -> Option<String> {
    let text = std::fs::read_to_string(deploy("launchd/launchd-run")).unwrap();
    let first = text.lines().next().unwrap();
    let shell = first.strip_prefix("#!").unwrap().trim();
    if cfg!(target_os = "linux") && !Path::new(shell).exists() {
        let thread = std::thread::current();
        let caller = thread.name().unwrap_or("a test");
        assert!(
            std::env::var_os("CI").is_none(),
            "{caller}: no {shell}, which deploy/launchd/launchd-run runs under, and CI is set, \
             so this fails instead of skipping: install your distribution's dash package \
             (docs/development/pull-requests.md)"
        );
        let skipped = format!(
            "SKIPPED {caller}: no {shell}, which deploy/launchd/launchd-run runs under; install \
             your distribution's dash package (docs/development/pull-requests.md)\n"
        );
        // Not `eprintln!`, which libtest captures for a test that passes.
        std::io::stderr().write_all(skipped.as_bytes()).unwrap();
        return None;
    }
    Some(shell.to_owned())
}

/// The shim run by `shell`, running `script`, with `env` added to its environment, and the pid
/// the script prints first, once it has set its traps.
fn start(shell: &str, script: &str, env: &[(&str, &str)]) -> (Child, String) {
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

/// Sends the shim `SIGTERM` and waits up to 90 s for it, well past the deadline of a shim that
/// has to use it. On a timeout, kills both processes the test started and fails.
fn stop(shim: &mut Child, command: &str) -> ExitStatus {
    assert!(signal("-TERM", &shim.id().to_string()));
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Some(status) = shim.try_wait().unwrap() {
            return status;
        }
        sleep(Duration::from_millis(50));
    }
    shim.kill().unwrap();
    shim.wait().unwrap();
    signal("-KILL", command);
    panic!("launchd-run is still waiting for its command 90 s after SIGTERM");
}

#[test]
fn a_command_that_outlasts_the_stop_is_killed_by_the_shim() {
    let Some(shell) = interpreter() else {
        return;
    };
    let (mut shim, command) = start(
        &shell,
        "trap '' TERM; echo $$; while :; do sleep 1; done",
        &[("LAUNCHD_RUN_KILL_AFTER", "1")],
    );
    let status = stop(&mut shim, &command);
    assert_eq!(status.code(), Some(128 + 9));
    assert!(!signal("-0", &command), "the command is still running");
}

#[test]
fn a_command_that_stops_in_time_ends_the_shim_at_once_with_its_status() {
    let Some(shell) = interpreter() else {
        return;
    };
    let (mut shim, command) = start(
        &shell,
        "trap 'exit 3' TERM; echo $$; while :; do sleep 1; done",
        // Far past `stop`'s 90 s, so a shim that waits out its deadline fails there.
        &[("LAUNCHD_RUN_KILL_AFTER", "600")],
    );
    let status = stop(&mut shim, &command);
    assert_eq!(status.code(), Some(3));
}

/// Every shell at hand, for the tests that don't stop the shim just as it starts to wait for its
/// command. Bash 3.2 and ksh93 can lose a stop there, so the tests that may do so use only the
/// shim's own [`interpreter`].
fn available_shells() -> impl Iterator<Item = &'static str> {
    ["/bin/sh", "/bin/dash", "/bin/bash", "/bin/ksh"]
        .into_iter()
        .filter(|shell| Path::new(shell).exists())
}

/// A command that exits the moment it gets `SIGTERM` can be gone, reaped by the shell, before
/// the interrupted `wait` returns; the shim still passes on its status, not the 143 of the
/// interrupted `wait`.
#[test]
fn a_command_that_exits_at_once_on_the_stop_passes_its_status_on() {
    let Some(shell) = interpreter() else {
        return;
    };
    for _ in 0..3 {
        // `wait`, unlike a foreground `sleep`, lets the trap run at once.
        let (mut shim, command) = start(
            &shell,
            "trap 'exit 3' TERM; echo $$; while :; do sleep 1 & wait; done",
            &[],
        );
        let status = stop(&mut shim, &command);
        assert_eq!(status.code(), Some(3));
    }
}

/// A command that a signal kills ends the shim with exit status `128 + signal`, not with the
/// signal: ksh93 reports 256 + signal, which its `exit` turns into the signal.
#[test]
fn a_command_killed_by_a_signal_is_passed_on_as_128_plus_the_signal() {
    for shell in available_shells() {
        for (name, number) in [("TERM", 15), ("KILL", 9)] {
            let status = Command::new(shell)
                .arg(deploy("launchd/launchd-run"))
                .args(["/bin/sh", "-c", &format!("kill -{name} $$")])
                .status()
                .unwrap();
            assert_eq!(
                status.code(),
                Some(128 + number),
                "under {shell}, SIG{name}: {status:?}"
            );
        }
    }
}

fn read_pidfile(path: &Path, wait: Duration) -> Option<String> {
    read_when(path, wait, |text| {
        text.ends_with('\n') && !text.trim().is_empty()
    })
    .map(|text| text.trim().to_owned())
}

fn read_when(path: &Path, wait: Duration, ready: impl Fn(&str) -> bool) -> Option<String> {
    let deadline = Instant::now() + wait;
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && ready(&text)
        {
            return Some(text);
        }
        if Instant::now() >= deadline {
            return None;
        }
        sleep(Duration::from_millis(5));
    }
}

fn wait_for_exit(shim: &mut Child, pidfile: &Path, timeout: Duration, context: &str) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = shim.try_wait().unwrap() {
            return status;
        }
        sleep(Duration::from_millis(20));
    }
    shim.kill().unwrap();
    shim.wait().unwrap();
    let pid = read_pidfile(pidfile, Duration::ZERO);
    if let Some(p) = pid.as_deref() {
        signal("-KILL", p);
    }
    panic!(
        "{context}: launchd-run is still running {} s after SIGTERM (pidfile={pid:?})",
        timeout.as_secs()
    );
}

fn assert_immediate_stop_after_spawn(shell: &str, pidfile: &Path, delay_ms: u64) -> bool {
    // Use dash as the child command when present (async-signal-safe trap handler; macOS
    // /bin/sh is bash 3.2, which can occasionally SIGSEGV when SIGTERM hits mid-init).
    let child_sh = if Path::new("/bin/dash").exists() {
        "/bin/dash"
    } else {
        "/bin/sh"
    };
    let mut shim = Command::new(shell)
        .arg(deploy("launchd/launchd-run"))
        .args([
            child_sh,
            "-c",
            r#"printf '%s\n' "$$" > "$1"; trap 'exit 3' TERM; while :; do sleep 1 & wait; done"#,
            "_",
        ])
        .arg(pidfile)
        // Use the default 28 s deadline so a swallowed fork-to-exec SIGTERM can't hide
        // behind a 1 s SIGKILL, whose status is 137; the 1 s TERM re-send must stop the command
        // before then, with a status of its own.
        .env_remove("LAUNCHD_RUN_KILL_AFTER")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    if delay_ms > 0 {
        sleep(Duration::from_millis(delay_ms));
    }
    let stopped_at = Instant::now();
    let signalled = signal("-TERM", &shim.id().to_string());
    let status = wait_for_exit(
        &mut shim,
        pidfile,
        Duration::from_secs(90),
        &format!("under {shell} (delay {delay_ms} ms, SIGTERM sent: {signalled})"),
    );
    let elapsed = stopped_at.elapsed();

    if let Some(code) = status.code() {
        let pid = read_pidfile(pidfile, Duration::ZERO);
        let alive = pid.as_deref().is_some_and(|p| signal("-0", p));
        if alive && let Some(p) = pid.as_deref() {
            signal("-KILL", p);
        }
        assert!(
            matches!(code, 3 | 143),
            "under {shell} (delay {delay_ms} ms): expected clean stop (3 or 143), got {code} after {elapsed:?}"
        );
        assert!(
            !alive,
            "under {shell} (delay {delay_ms} ms): command {pid:?} is still running after shim exited {code}"
        );
        return pid.is_some();
    }

    // The shim died by signal before installing its trap: the command must never have started.
    let pid = read_pidfile(pidfile, Duration::from_millis(80));
    if let Some(p) = pid.as_deref() {
        signal("-KILL", p);
    }
    assert!(
        pid.is_none() && !pidfile.exists(),
        "under {shell} (delay {delay_ms} ms): shim died by signal ({status}) after starting command {pid:?}"
    );
    false
}

/// `SIGTERM` arriving right after the shim starts must never kill the shim after it has
/// spawned its command and leave the command running unsupervised (#612), and must stop the
/// command cleanly well before the 28 s `SIGKILL`. A sweep over real timings, so it meets the
/// narrow windows only by chance: the two tests below it that place a stop in one, and
/// `an_early_swallowed_stop_is_resent_after_about_a_second`, pin what the shim does there.
#[test]
fn a_stop_right_after_start_never_leaves_the_command_running() {
    let delays_ms = [0, 0, 0, 1, 2, 3, 4, 5, 6, 8, 10, 12, 15, 20];
    let Some(shell) = interpreter() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut started = 0usize;
    for (i, &delay_ms) in delays_ms.iter().enumerate() {
        let pidfile = dir.path().join(format!("{i}.pid"));
        if assert_immediate_stop_after_spawn(&shell, &pidfile, delay_ms) {
            started += 1;
        }
    }
    for _ in 0..10 {
        let (mut shim, command) = start(
            &shell,
            "echo $$; trap 'exit 3' TERM; while :; do sleep 1 & wait; done",
            &[],
        );
        let stopped_at = Instant::now();
        let status = stop(&mut shim, &command);
        let elapsed = stopped_at.elapsed();
        let alive = signal("-0", &command);
        if alive {
            signal("-KILL", &command);
        }
        assert!(
            matches!(status.code(), Some(3 | 143)),
            "shim exited with {status:?} after {elapsed:?} (command alive={alive})"
        );
        assert!(!alive, "command {command} is still running");
        started += 1;
    }
    assert!(started > 0, "no iteration started the command");
}

/// `text` as an executable `name` in `dir`, and the `PATH` that finds it first.
fn path_with(dir: &Path, name: &str, text: &str) -> String {
    let file = dir.join(name);
    std::fs::write(&file, text).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", dir.display(), std::env::var("PATH").unwrap())
}

/// Bash must be able to die by TERM while reading the shim, before the shim can
/// start a command. A live trap during parsing can lose the stop in Bash 5.2.
#[test]
fn a_stop_while_bash_parses_the_start_time_uses_the_default_signal_action() {
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("verbose");
    let ran = dir.path().join("ran");
    let text = std::fs::read_to_string(deploy("launchd/launchd-run")).unwrap();
    let (prefix, _) = text.split_once("started=$(date +%s)").unwrap();
    let mut shim = Command::new("/bin/bash")
        .args(["-v", "-s", "--", "/bin/sh", "-c", "echo $$ > \"$1\"", "_"])
        .arg(&ran)
        .env_remove("BASH_ENV")
        .stdin(Stdio::piped())
        .stderr(std::fs::File::create(&trace).unwrap())
        .spawn()
        .unwrap();

    // Bash -v echoes the line it reads. Hold the pipe open without the closing
    // parenthesis so parsing cannot finish before we send the signal.
    let mut input = shim.stdin.take().unwrap();
    writeln!(input, "{prefix}started=$(").unwrap();
    let reading_substitution = read_when(&trace, Duration::from_secs(10), |text| {
        text.ends_with("started=$(\n")
    });
    if reading_substitution.is_none() || !signal("-TERM", &shim.id().to_string()) {
        let _ = shim.kill();
        shim.wait().unwrap();
        panic!(
            "could not signal Bash while parsing: {:?}",
            std::fs::read_to_string(trace)
        );
    }

    let status = wait_for_exit(&mut shim, &ran, Duration::from_secs(5), "while parsing");
    drop(input);
    assert_eq!(status.signal(), Some(15), "under Bash: {status:?}");
    assert!(!ran.exists(), "Bash started the command");
}

/// During the startup timestamp's execution the default SIGTERM action still applies.
/// The shim must terminate without starting the supervised command.
#[test]
fn a_stop_while_the_shim_is_still_starting_starts_nothing() {
    for shell in available_shells() {
        let dir = tempfile::tempdir().unwrap();
        let starting = dir.path().join("starting");
        let ran = dir.path().join("ran");
        let path = path_with(
            dir.path(),
            "date",
            "#!/bin/sh\necho $$ > \"$STARTING\"\nexec /bin/sleep 2\n",
        );
        let mut shim = Command::new(shell)
            .arg(deploy("launchd/launchd-run"))
            .args(["/bin/sh", "-c", ": > \"$1\"", "_"])
            .arg(&ran)
            .env("PATH", path)
            .env("STARTING", &starting)
            .spawn()
            .unwrap();
        let date = read_pidfile(&starting, Duration::from_secs(10))
            .unwrap_or_else(|| panic!("under {shell}: the shim never ran date"));
        assert!(signal("-TERM", &shim.id().to_string()));
        let status = wait_for_exit(&mut shim, &ran, Duration::from_secs(8), shell);
        signal("-TERM", &date);
        assert_eq!(status.signal(), Some(15), "under {shell}: {status:?}");
        assert!(!ran.exists(), "under {shell}: the command was started");
    }
}

/// A stop between the shim's last check and its learning the command's pid is delivered once
/// it has the pid, and re-sent if the command misses it. No signal from outside can be timed
/// into that gap, so a copy of the shim signals itself there, and waits for the command to set
/// its trap before going on.
#[test]
fn a_stop_before_the_shim_has_the_command_s_pid_is_delivered_and_resent() {
    let mut text = std::fs::read_to_string(deploy("launchd/launchd-run")).unwrap();
    for (line, with) in [
        ("\n  \"$@\" &\n", "\n  kill -TERM $$\n  \"$@\" &\n"),
        (
            "\n  child=$!\n",
            "\n  child=$!\n  while [ ! -s \"$READY\" ]; do sleep 0.01; done\n",
        ),
    ] {
        assert_eq!(text.matches(line).count(), 1, "launchd-run's {line:?}");
        text = text.replace(line, with);
    }
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("launchd-run");
    std::fs::write(&copy, text).unwrap();
    for (i, shell) in available_shells().enumerate() {
        let ready = dir.path().join(format!("{i}.pid"));
        let mut shim = Command::new(shell)
            .arg(&copy)
            .args([
                "/bin/sh",
                "-c",
                "n=0; trap 'n=$((n+1)); [ \"$n\" -ge 2 ] && exit 7' TERM; echo $$ > \"$READY\"; while :; do sleep 1 & wait; done",
            ])
            .env_remove("LAUNCHD_RUN_KILL_AFTER")
            .env("READY", &ready)
            .spawn()
            .unwrap();
        let status = wait_for_exit(&mut shim, &ready, Duration::from_secs(10), shell);
        assert_eq!(status.code(), Some(7), "under {shell}: {status:?}");
    }
}

/// A stop that lands as the shim enters `wait`, after the shell last looked for traps to run, is
/// still passed on. Bash 3.2, macOS's `/bin/sh`, only records such a signal, then waits until the
/// command ends by itself. No signal from outside can be timed into that gap, so a copy of the
/// shim signals itself while the shell expands the argument of its first `wait`.
#[test]
fn a_stop_as_the_shim_enters_its_wait_is_passed_on() {
    let Some(shell) = interpreter() else {
        return;
    };
    let mut text = std::fs::read_to_string(deploy("launchd/launchd-run")).unwrap();
    let line = "\n    wait \"$child\"\n";
    assert_eq!(text.matches(line).count(), 1, "launchd-run's {line:?}");
    text = text.replace(
        line,
        "\n    wait \"$([ -e \"$SENT\" ] || { while [ ! -s \"$READY\" ]; do sleep 0.01; done; : > \"$SENT\"; kill -TERM $$; }; echo \"$child\")\"\n",
    );
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("launchd-run");
    std::fs::write(&copy, text).unwrap();
    let ready = dir.path().join("ready.pid");
    let sent = dir.path().join("sent");
    let mut shim = Command::new(&shell)
        .arg(&copy)
        .args([
            "/bin/sh",
            "-c",
            "trap 'exit 3' TERM; echo $$ > \"$READY\"; while :; do sleep 1 & wait; done",
        ])
        .env_remove("LAUNCHD_RUN_KILL_AFTER")
        .env("READY", &ready)
        .env("SENT", &sent)
        .spawn()
        .unwrap();
    let status = wait_for_exit(
        &mut shim,
        &ready,
        Duration::from_secs(10),
        &format!("under {shell}"),
    );
    assert!(sent.exists(), "under {shell}: the stop was never sent");
    assert_eq!(status.code(), Some(3), "under {shell}: {status:?}");
}

/// A command stopped after startup (well past the fork-to-exec window) that takes several
/// seconds to drain must receive only one `SIGTERM` so services such as SurrealDB — which
/// abort graceful shutdown on a second `SIGTERM` — can finish draining cleanly.
#[test]
fn a_late_stop_sends_only_one_term_while_the_command_shuts_down() {
    let shells: Vec<_> = available_shells().collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> = shells
            .into_iter()
            .map(|shell| {
                scope.spawn(move || {
                    let (mut shim, command) = start(
                        shell,
                        "n=0; trap 'n=$((n+1)); [ \"$n\" -gt 1 ] && exit 9' TERM; echo $$; while [ \"$n\" -eq 0 ]; do sleep 1 & wait; done; sleep 3 & wait; exit 4",
                        &[],
                    );
                    // Wait past the ~2 s (whole-second 2..3 s) early-stop window before stopping.
                    sleep(Duration::from_millis(3200));
                    let stopped_at = Instant::now();
                    let status = stop(&mut shim, &command);
                    let elapsed = stopped_at.elapsed();
                    assert_eq!(
                        status.code(),
                        Some(4),
                        "under {shell}: expected graceful exit 4 (9 means a second SIGTERM arrived), got {status:?} after {elapsed:?}"
                    );
                    assert!(
                        elapsed >= Duration::from_secs(2),
                        "under {shell}: command exited too early ({elapsed:?})"
                    );
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    });
}

/// When an early stop's initial `SIGTERM` is missed (as in the POSIX `sh` fork-to-exec
/// window), the shim re-sends `SIGTERM` once about a second later so the command still
/// stops cleanly well before the 28 s `SIGKILL`.
#[test]
fn an_early_swallowed_stop_is_resent_after_about_a_second() {
    let Some(shell) = interpreter() else {
        return;
    };
    let (mut shim, command) = start(
        &shell,
        "n=0; trap 'n=$((n+1)); [ \"$n\" -ge 2 ] && exit 7' TERM; echo $$; while :; do sleep 1 & wait; done",
        &[],
    );
    let stopped_at = Instant::now();
    let status = stop(&mut shim, &command);
    let elapsed = stopped_at.elapsed();
    assert_eq!(
        status.code(),
        Some(7),
        "expected exit 7 from the 1 s re-sent SIGTERM (137 is the SIGKILL's), got {status:?} after {elapsed:?}"
    );
}

/// The deadline is the clock's, not a count of `sleep 1`s. A job that launchd isn't itself
/// stopping can have each second stretched: 28 of them took 31.9 s on macOS 27.2 after a
/// `launchctl kill SIGTERM`, and past `ExitTimeOut` launchd's `SIGKILL` reaches only the
/// shim. Here every `sleep` takes 5 s, so counting 8 of them would kill at 40 s.
#[test]
fn the_deadline_holds_when_each_sleep_runs_long() {
    let Some(shell) = interpreter() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let path = path_with(dir.path(), "sleep", "#!/bin/sh\nexec /bin/sleep 5\n");
    let (mut shim, command) = start(
        &shell,
        "trap '' TERM; echo $$; while :; do sleep 1; done",
        &[("LAUNCHD_RUN_KILL_AFTER", "8"), ("PATH", &path)],
    );
    let started = Instant::now();
    let status = stop(&mut shim, &command);
    let elapsed = started.elapsed();
    assert_eq!(status.code(), Some(128 + 9));
    assert!(
        elapsed < Duration::from_secs(30),
        "killed {elapsed:?} after the stop, for a deadline of 8 s"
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
