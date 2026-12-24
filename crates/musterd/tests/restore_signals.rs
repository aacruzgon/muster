//! `musterd admin restore-test` leaves no throwaway SurrealDB behind when it is stopped or
//! killed (docs/backup-and-recovery.md, "A run that doesn't finish").
//!
//! `surreal` here is a shell script that logs its process id. As a server that never answers
//! it needs no SurrealDB; the case with a server that is up, and an import that never ends,
//! needs the real one behind the script.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use muster_testkit::sandbox::Sandbox;
use muster_testkit::surreal::{BIN_ENV, Locator, REQUIRE_ENV};
use rustix::process::{Pid, Signal, kill_process, kill_process_group, test_kill_process};
use tokio::signal::unix::{SignalKind, signal};

const MUSTERD: &str = env!("CARGO_BIN_EXE_musterd");

/// What the running `restore-test` is doing when the signal arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for its server to answer.
    Starting,
    /// Waiting for `surreal import` into a server that is up.
    Importing,
}

/// A running `restore-test` and the processes its `surreal` logged. Whatever a failed test
/// leaves running is killed on drop.
struct Run {
    musterd: Child,
    processes: Vec<Pid>,
}

impl Drop for Run {
    fn drop(&mut self) {
        self.musterd.kill().ok();
        self.musterd.wait().ok();
        if thread::panicking() {
            for &pid in &self.processes {
                kill_process(pid, Signal::KILL).ok();
            }
        }
    }
}

/// Waits for `pid_file`'s line, which a script writes once it runs.
fn logged(pid_file: &Path) -> Pid {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(line) = fs::read_to_string(pid_file)
            && line.ends_with('\n')
        {
            return Pid::from_raw(line.trim().parse().unwrap()).unwrap();
        }
        assert!(Instant::now() < deadline, "{}", pid_file.display());
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether `pid` ends within a few seconds. An orphan is reaped by whoever inherits it.
fn ends(pid: Pid) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while test_kill_process(pid).is_ok() {
        if Instant::now() > deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
    true
}

/// Whether `pid` runs, and isn't a zombie its parent has yet to reap.
fn runs(pid: Pid) -> bool {
    let ps = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.as_raw_nonzero().to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&ps.stdout);
    ps.status.success() && !state.trim_start().starts_with('Z')
}

/// A `restore-test` in a sandbox and a process group of its own, waited for until it is in
/// `phase`, started with the signal `ignored` ignored if there is one.
fn start(dir: &Path, phase: Phase, real: Option<&Path>, ignored: Option<&str>) -> Run {
    let server = dir.join("server.pid");
    let import = dir.join("import.pid");
    let script = match (phase, real) {
        (Phase::Importing, Some(real)) => format!(
            "#!/bin/sh\nif [ \"$1\" = start ]; then echo $$ > '{}'; exec '{}' \"$@\"; fi\n\
             echo $$ > '{}'\nexec sleep 300\n",
            server.display(),
            real.display(),
            import.display(),
        ),
        _ => format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 300\n",
            server.display()
        ),
    };
    let surreal = dir.join("surreal");
    fs::write(&surreal, script).unwrap();
    fs::set_permissions(&surreal, fs::Permissions::from_mode(0o755)).unwrap();
    let export = dir.join("export.surql");
    fs::write(&export, "OPTION IMPORT;\n").unwrap();
    let manifest = dir.join("manifest.json");
    let schema = muster_store::schema::latest().0;
    fs::write(
        &manifest,
        format!(r#"{{"schema_version":{schema},"tasks":0,"events":0}}"#),
    )
    .unwrap();

    let sandbox = Sandbox::new(dir);
    let mut command = match ignored {
        Some(signal) => {
            let mut shell = sandbox.command("/bin/sh");
            shell
                .args(["-c", &format!("trap '' {signal}; exec \"$0\" \"$@\"")])
                .arg(MUSTERD);
            shell
        }
        None => sandbox.command(MUSTERD),
    };
    let musterd = command
        .args(["admin", "restore-test"])
        .arg(&export)
        .arg("--manifest")
        .arg(&manifest)
        .env(BIN_ENV, &surreal)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut run = Run {
        musterd,
        processes: Vec::new(),
    };
    run.processes.push(logged(&server));
    if phase == Phase::Importing {
        run.processes.push(logged(&import));
    }
    run
}

/// Sends `signal` to `restore-test`, and says how it ended and what it printed on stderr.
fn stop(run: &mut Run, signal: Signal) -> (Option<i32>, String) {
    kill_process(Pid::from_child(&run.musterd), signal).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = run.musterd.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "{signal:?} didn't end it");
        thread::sleep(Duration::from_millis(10));
    };
    let stderr = std::io::read_to_string(run.musterd.stderr.take().unwrap()).unwrap();
    (status.code(), stderr)
}

/// The real `surreal`, which the cases with a server that is up need.
fn real_surreal() -> Option<PathBuf> {
    let found = Locator::from_env().resolve().ok();
    assert!(
        found.is_some() || std::env::var(REQUIRE_ENV).as_deref() != Ok("1"),
        "MUSTER_REQUIRE_SURREAL=1 and there is no surreal binary"
    );
    found
}

/// Catches `SIGINT` and `SIGHUP` in this process, which `exec` turns back into their default
/// actions in every child. A test run as a shell's background job, say, inherits them
/// ignored, and `restore-test` would rightly leave them so.
fn catch_stop_signals() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = runtime.enter();
    let _ = signal(SignalKind::interrupt()).unwrap();
    let _ = signal(SignalKind::hangup()).unwrap();
}

/// One test, one case at a time: a script being written while another thread forks can't be
/// run ("text file busy").
#[test]
fn a_stopped_or_killed_restore_test_leaves_no_server_behind() {
    catch_stop_signals();
    let real = real_surreal();
    let phases: &[Phase] = if real.is_some() {
        &[Phase::Starting, Phase::Importing]
    } else {
        &[Phase::Starting]
    };
    for &phase in phases {
        let mut signals = vec![
            (Signal::TERM, "SIGTERM"),
            (Signal::INT, "SIGINT"),
            (Signal::HUP, "SIGHUP"),
        ];
        // Not on macOS, where a `SIGQUIT` nobody handles raises a crash report.
        if cfg!(target_os = "linux") {
            signals.push((Signal::QUIT, "SIGQUIT"));
        }
        for (signal, name) in signals {
            let dir = tempfile::tempdir().unwrap();
            let mut run = start(dir.path(), phase, real.as_deref(), None);
            let (code, stderr) = stop(&mut run, signal);
            assert_eq!(code, Some(1), "{phase:?} {name}: {stderr}");
            assert!(
                stderr.contains(&format!("stopped by {name}")),
                "{phase:?} {name}: {stderr}"
            );
            for &pid in &run.processes {
                assert!(ends(pid), "{phase:?} {name}: {pid:?} still runs");
            }
        }

        // `SIGKILL` can't be handled: Linux's parent-death signal ends the server.
        if cfg!(target_os = "linux") {
            let dir = tempfile::tempdir().unwrap();
            let mut run = start(dir.path(), phase, real.as_deref(), None);
            stop(&mut run, Signal::KILL);
            assert!(
                ends(run.processes[0]),
                "{phase:?}: the server outlived SIGKILL"
            );
            // The script's import is no `surreal`, so losing the server doesn't end it.
            for &pid in &run.processes[1..] {
                kill_process(pid, Signal::KILL).ok();
            }
        }
    }

    // As under `nohup`: an ignored signal stays ignored. A closed terminal signals the whole
    // process group, and SurrealDB handles `SIGHUP` and `SIGINT` even when it was started
    // ignoring them, so the server must not be in that group.
    for &phase in phases {
        for (signal, name) in [(Signal::HUP, "HUP"), (Signal::INT, "INT")] {
            let dir = tempfile::tempdir().unwrap();
            let mut run = start(dir.path(), phase, real.as_deref(), Some(name));
            kill_process_group(Pid::from_child(&run.musterd), signal).unwrap();
            thread::sleep(Duration::from_millis(500));
            assert!(
                run.musterd.try_wait().unwrap().is_none(),
                "{phase:?}: SIG{name} ended it"
            );
            assert!(
                runs(run.processes[0]),
                "{phase:?}: SIG{name} ended the server"
            );
            let (_, stderr) = stop(&mut run, Signal::TERM);
            assert!(stderr.contains("stopped by SIGTERM"), "{stderr}");
            assert!(ends(run.processes[0]));
        }
    }

    // `SIGTERM` stops it even when inherited as ignored, as the backup job stops it with
    // that; `SIGQUIT` does too.
    let mut always = vec![(Signal::TERM, "TERM")];
    if cfg!(target_os = "linux") {
        always.push((Signal::QUIT, "QUIT"));
    }
    for (signal, name) in always {
        let dir = tempfile::tempdir().unwrap();
        let mut run = start(dir.path(), Phase::Starting, None, Some(name));
        let (code, stderr) = stop(&mut run, signal);
        assert_eq!(code, Some(1), "SIG{name}: {stderr}");
        assert!(
            stderr.contains(&format!("stopped by SIG{name}")),
            "{stderr}"
        );
        assert!(ends(run.processes[0]));
    }
}
