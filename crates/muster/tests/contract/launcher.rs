//! `muster run`, as the binary: it prints no document, so it has no golden, and what is
//! checked is what it does to the task, its exit status and its signals
//! (docs/cli-and-api.md, "muster run").
//!
//! The command it runs is `sh -c`, in a scratch directory `$OUT` where it leaves what it
//! saw. Every signal sent here goes to a `muster run` this file started, or to the process
//! group made for it. The server's clock is kept running while one runs, since `musterd`
//! refuses a write at the same instant as the last.

use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use jiff::SignedDuration;
use muster_api::{NoteView, TaskDetail, TaskView};
use muster_core::{BlockedOn, NoteKind, Outcome, Status};
use nix::sys::signal::{SigSet, Signal, kill, killpg};
use nix::unistd::Pid;

use super::rig::{Busy, MACHINE_TOKEN, Rig};

const MUSTER: &str = env!("CARGO_BIN_EXE_muster");

/// Longer than anything here takes, on a loaded CI machine.
const PATIENCE: Duration = Duration::from_secs(60);

/// How many times a helper process looks for `$OUT/stop`, 50 ms apart, before it gives up:
/// `$LOOKS`. Five times [`PATIENCE`], so it outlives every wait of its test, and a stall is
/// never taken for a signal that didn't come (GitHub #848). It gives up at all only for a test
/// that was itself killed: any other one, failed or not, stops its helpers (`Bench::drop`),
/// and one that starts too late for that sees that `$OUT` is gone.
const LOOKS: u64 = 5 * PATIENCE.as_secs() * 20;

/// Waits until `stop` exists. Its process id goes to `$OUT/pids`, for `Bench::drop`.
const UNTIL_STOPPED: &str = r#"echo $$ >> "$OUT/pids"; i=0
    while [ -d "$OUT" ] && [ ! -e "$OUT/stop" ] && [ $i -lt "$LOOKS" ]; do sleep 0.05; i=$((i+1)); done"#;

/// Logs each signal it gets to `$OUT/signals`.
const LOG_SIGNALS: &str =
    r#"for s in TERM HUP INT QUIT; do trap "echo $s >> \"\$OUT/signals\"" $s; done"#;

/// A rig with one project and `tasks` tasks, and the directory the command writes in.
struct Bench {
    rig: Rig,
    out: tempfile::TempDir,
}

impl Bench {
    fn with_tasks(tasks: usize) -> Self {
        let rig = Rig::new();
        rig.json(&["project", "add", "uwb", "--name", "UWB"]);
        for n in 1..=tasks {
            rig.json(&["--project", "uwb", "create", &format!("task {n}")]);
        }
        let out = tempfile::tempdir().unwrap();
        std::fs::create_dir(out.path().join("tmp")).unwrap();
        Self { rig, out }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.out.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.file(name)).unwrap_or_default()
    }

    /// `TMPDIR` for `muster run`, so a test sees what it leaves there.
    fn tmp(&self) -> PathBuf {
        self.file("tmp")
    }

    fn left_in_tmp(&self) -> usize {
        std::fs::read_dir(self.tmp()).unwrap().count()
    }

    /// `program`, in the environment `muster run` is tested in.
    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.rig.config_home())
            .env("XDG_CONFIG_HOME", self.rig.config_home())
            .env("TMPDIR", self.tmp())
            .env("OUT", self.out.path())
            .env("LOOKS", LOOKS.to_string())
            .env("MUSTER", MUSTER)
            .current_dir(self.rig.work())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// The binary, started with `SIGHUP` at its default: `muster run` leaves an ignored one
    /// ignored, and a test run under `nohup` inherits it so. `exec` keeps the process id.
    fn muster(&self) -> Command {
        let mut command = self.command("perl");
        command.args([
            "-e",
            r#"$SIG{HUP} = "DEFAULT"; exec @ARGV or die $!"#,
            MUSTER,
        ]);
        command
    }

    /// `muster run --agent w-1 OPTIONS -- sh -c SCRIPT`.
    fn muster_run(&self, options: &[&str], script: &str) -> Command {
        let mut command = self.muster();
        command
            .args(["run", "--agent", "w-1"])
            .args(options)
            .args(["--", "sh", "-c", script]);
        command
    }

    fn start(&self, mut command: Command) -> Running {
        self.rig.advance(SignedDuration::from_millis(10));
        Running(Some(command.spawn().unwrap()))
    }

    /// Runs `command` to its end.
    fn finish(&self, command: Command) -> Ran {
        let running = self.start(command);
        self.ticking(|| running.wait())
    }

    fn run(&self, options: &[&str], script: &str) -> Ran {
        self.finish(self.muster_run(options, script))
    }

    /// Runs `f` with the server's clock moving, as a real one does.
    fn ticking<T>(&self, f: impl FnOnce() -> T) -> T {
        let done = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    self.rig.advance(SignedDuration::from_millis(10));
                    thread::sleep(Duration::from_millis(10));
                }
            });
            // Stops the clock's thread even if `f` panics, so the panic is reported.
            let _stop = SetOnDrop(&done);
            f()
        })
    }

    /// Waits until the command has made `$OUT/name`.
    #[track_caller]
    fn wait_for(&self, name: &str) {
        wait_until(name, || self.file(name).exists());
    }

    fn stop(&self) {
        std::fs::write(self.file("stop"), "").unwrap();
    }

    fn detail(&self, id: &str) -> TaskDetail {
        let document = self.rig.json(&["show", id, "--notes", "--events"]);
        serde_json::from_value(document).unwrap()
    }

    fn task(&self) -> TaskView {
        self.detail("uwb-1").task
    }

    fn notes(&self) -> Vec<NoteView> {
        self.detail("uwb-1").notes.unwrap()
    }

    /// The one note on `uwb-1`.
    #[track_caller]
    fn note(&self) -> (NoteKind, String) {
        let notes = self.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        (*notes[0].kind.known().unwrap(), notes[0].body.clone())
    }
}

/// Stops the helper processes the test started and waits until they are gone, so that none
/// outlives it, even when it failed. Those that ran under a `muster run` or a terminal that is
/// gone aren't this process's children: it can only see them end.
impl Drop for Bench {
    fn drop(&mut self) {
        self.stop();
        let pids = self.read("pids");
        let start = Instant::now();
        while pids.lines().any(is_alive) {
            if start.elapsed() >= PATIENCE {
                // A second panic would abort the test binary and hide the first.
                assert!(
                    thread::panicking(),
                    "a helper process outlived its test: {pids:?}"
                );
                return;
            }
            // An orphaned `muster run` records its command's exit, for which the clock moves.
            self.rig.advance(SignedDuration::from_millis(10));
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Whether the process `pid` still runs: a zombie doesn't.
fn is_alive(pid: &str) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&out.stdout);
    !state.trim().is_empty() && !state.trim().starts_with('Z')
}

struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[track_caller]
fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < PATIENCE, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A `muster run` in progress, killed if the test ends first.
struct Running(Option<Child>);

impl Running {
    fn pid(&self) -> Pid {
        let id = self.0.as_ref().unwrap().id();
        Pid::from_raw(i32::try_from(id).unwrap())
    }

    fn signal(&self, signal: Signal) {
        kill(self.pid(), signal).unwrap();
    }

    fn is_running(&mut self) -> bool {
        self.0.as_mut().unwrap().try_wait().unwrap().is_none()
    }

    #[track_caller]
    fn wait(mut self) -> Ran {
        wait_until("muster run to exit", || !self.is_running());
        Ran::from(self.0.take().unwrap().wait_with_output().unwrap())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// What a `muster run` did.
#[derive(Debug)]
struct Ran {
    /// The exit code, or 128 plus the signal that ended it, as a shell reports it.
    code: i32,
    /// The signal it died of, if it did.
    signal: Option<i32>,
    stdout: String,
    stderr: String,
}

impl From<Output> for Ran {
    fn from(out: Output) -> Self {
        let signal = out.status.signal();
        Self {
            code: out
                .status
                .code()
                .or_else(|| signal.map(|s| 128 + s))
                .expect("ended neither by an exit nor by a signal"),
            signal,
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        }
    }
}

// ---- the claim and the command's environment --------------------------------------------

#[test]
fn the_command_gets_the_claim_and_standard_output_is_its_own() {
    let bench = Bench::with_tasks(1);
    let script = r#"env | grep '^MUSTER_' > "$OUT/env"
        ls -ld "$(dirname "$MUSTER_REPORT")" > "$OUT/dir"
        echo halfway | "$MUSTER" note "$MUSTER_TASK" >/dev/null
        "$MUSTER" agents > "$OUT/agents"
        "$MUSTER" renew "$MUSTER_TASK" >/dev/null && echo "the command's own line""#;
    let mut command = bench.muster_run(&["--task", "uwb-1"], script);
    command.env("MUSTER_AGENT_KIND", "codex");
    command.env("MUSTER_ORCHESTRATOR", "debian:orch");
    let ran = bench.finish(command);
    assert_eq!(ran.code, 0, "{ran:?}");
    assert_eq!(ran.stdout, "the command's own line\n");

    let env = bench.read("env");
    let var = |name: &str| {
        env.lines()
            .find_map(|l| l.strip_prefix(&format!("{name}=")))
            .unwrap_or_else(|| panic!("no {name}: {env}"))
    };
    assert_eq!(var("MUSTER_AGENT"), "w-1");
    assert_eq!(var("MUSTER_TASK"), "uwb-1");
    assert_eq!(var("MUSTER_PROJECT"), "uwb");
    assert_eq!(var("MUSTER_LAUNCHER"), "muster-run");
    assert_eq!(var("MUSTER_AGENT_KIND"), "codex");
    // Set for `muster run`, it is passed on, and recorded with the agent from the claim on.
    assert_eq!(var("MUSTER_ORCHESTRATOR"), "debian:orch");
    let agents = bench.read("agents");
    assert!(
        agents
            .lines()
            .any(|l| l.starts_with("mac:w-1 ") && l.contains("  orchestrated by debian:orch  ")),
        "{agents}"
    );
    let run_id = var("MUSTER_RUN");
    assert_eq!(run_id.len(), 16, "{run_id}");
    assert!(
        run_id
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    );
    let token = var("MUSTER_TOKEN");
    assert_eq!(token.len(), 64);
    let report = PathBuf::from(var("MUSTER_REPORT"));
    assert!(report.starts_with(bench.tmp()), "{report:?}");
    assert!(bench.read("dir").starts_with("drwx------"));
    assert!(!report.parent().unwrap().exists());
    assert_eq!(bench.left_in_tmp(), 0);

    // One line for the claim, one for the exit, and no token in either.
    let lines: Vec<&str> = ran.stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{ran:?}");
    assert!(
        lines[0].starts_with("muster run: claimed uwb-1 until "),
        "{ran:?}"
    );
    assert!(
        lines[0].ends_with(&format!("(epoch 1), run {run_id}")),
        "{ran:?}"
    );
    assert_eq!(lines[1], "muster run: released uwb-1 (sh exited 0)");
    assert!(!ran.stderr.contains(token));
}

#[test]
fn next_claims_the_top_ready_task_of_the_project() {
    let bench = Bench::with_tasks(1);
    bench
        .rig
        .json(&["--project", "uwb", "create", "urgent", "-p", "0"]);
    let ran = bench.run(
        &["--next", "--project", "uwb", "--close-on-success"],
        r#"echo "$MUSTER_TASK" > "$OUT/task""#,
    );
    assert_eq!(ran.code, 0, "{ran:?}");
    assert_eq!(bench.read("task"), "uwb-2\n");
    assert_eq!(bench.detail("uwb-2").task.status, Status::Closed);
    assert_eq!(bench.task().status, Status::Open);
}

#[test]
fn a_claim_that_fails_never_starts_the_command() {
    let bench = Bench::with_tasks(1);
    bench.rig.json(&["--agent", "w-2", "claim", "uwb-1"]);
    let marker = r#"touch "$OUT/started""#;
    for (options, code) in [
        (&["--task", "uwb-1"][..], 3),
        (&["--task", "uwb-9"], 2),
        (&["--next", "--project", "uwb"], 2),
    ] {
        let ran = bench.run(options, marker);
        assert_eq!(ran.code, code, "{options:?}: {ran:?}");
        assert!(ran.stderr.starts_with("muster: "), "{ran:?}");
    }
    // The problem as JSON.
    let mut command = bench.command(MUSTER);
    command.args(["--json", "run", "--agent", "w-1", "--task", "uwb-1"]);
    command.args(["--", "sh", "-c", marker]);
    let ran = bench.finish(command);
    let problem: serde_json::Value = serde_json::from_str(ran.stderr.trim_end()).unwrap();
    assert_eq!(problem["code"], 3, "{ran:?}");
    // Nothing listens here.
    bench
        .rig
        .point_at("http://127.0.0.1:1", super::rig::MACHINE_TOKEN);
    let ran = bench.run(&["--task", "uwb-1"], marker);
    assert_eq!(ran.code, 6, "{ran:?}");
    assert!(!bench.file("started").exists());
    assert_eq!(bench.left_in_tmp(), 0);
}

#[test]
fn the_person_at_the_terminal_is_refused_before_anything_is_claimed() {
    let bench = Bench::with_tasks(1);
    for agent in [&[][..], &["--agent", "human"]] {
        let mut command = bench.command(MUSTER);
        command.arg("run").args(agent).args([
            "--task",
            "uwb-1",
            "--",
            "sh",
            "-c",
            r#"touch "$OUT/started""#,
        ]);
        let ran = bench.finish(command);
        assert_eq!(ran.code, 1, "{ran:?}");
        assert!(ran.stderr.contains("MUSTER_AGENT"), "{ran:?}");
    }
    assert!(!bench.file("started").exists());
    assert_eq!(bench.task().claim_epoch.get(), 0);
    // `MUSTER_AGENT` names it as well as `--agent` does.
    let mut command = bench.command(MUSTER);
    command
        .env("MUSTER_AGENT", "w-7")
        .args(["run", "--task", "uwb-1", "--", "true"]);
    assert_eq!(bench.finish(command).code, 0);
    assert_eq!(bench.task().last_claim.unwrap().agent.name(), "w-7");
}

#[test]
fn a_command_that_cant_be_started_gives_the_task_back() {
    let bench = Bench::with_tasks(1);
    let mut command = bench.command(MUSTER);
    command.args(["run", "--agent", "w-1", "--task", "uwb-1"]);
    command.args(["--", "/no/such/program"]);
    let ran = bench.finish(command);
    assert_eq!(ran.code, 1, "{ran:?}");
    assert!(
        ran.stderr.contains("can't run `/no/such/program`"),
        "{ran:?}"
    );
    assert_eq!(bench.task().status, Status::Open);
    let (kind, body) = bench.note();
    assert_eq!(kind, NoteKind::Progress);
    assert!(body.contains("couldn't start"), "{body}");
    assert_eq!(bench.left_in_tmp(), 0);
}

// ---- the exit mapping -------------------------------------------------------------------

#[test]
fn exit_0_with_close_on_success_closes_with_the_report() {
    let bench = Bench::with_tasks(2);
    let ran = bench.run(
        &["--task", "uwb-1", "--close-on-success"],
        r#"printf 'built it\nall tests pass\n' > "$MUSTER_REPORT""#,
    );
    assert_eq!(ran.code, 0, "{ran:?}");
    let task = bench.task();
    assert_eq!(task.status, Status::Closed);
    assert_eq!(task.outcome.unwrap(), Outcome::Done);
    assert_eq!(task.report.as_deref(), Some("built it\nall tests pass\n"));
    assert!(ran.stderr.contains("closed uwb-1"), "{ran:?}");
    assert_eq!(bench.left_in_tmp(), 0);

    let ran = bench.run(&["--task", "uwb-2", "--close-on-success"], "true");
    assert_eq!(ran.code, 0, "{ran:?}");
    let task = bench.detail("uwb-2").task;
    assert_eq!(task.report.as_deref(), Some("sh exited 0"));
}

#[test]
fn exit_0_without_it_releases_with_the_report_as_a_note() {
    let bench = Bench::with_tasks(2);
    let ran = bench.run(&["--task", "uwb-1"], r#"echo halfway > "$MUSTER_REPORT""#);
    assert_eq!(ran.code, 0, "{ran:?}");
    assert_eq!(bench.task().status, Status::Open);
    assert_eq!(bench.note(), (NoteKind::Report, "halfway\n".to_owned()));

    let ran = bench.run(&["--task", "uwb-2"], "true");
    assert_eq!(ran.code, 0, "{ran:?}");
    let detail = bench.detail("uwb-2");
    assert_eq!(detail.task.status, Status::Open);
    assert_eq!(detail.notes.unwrap(), []);
}

#[test]
fn block_ons_code_blocks_on_a_person() {
    let bench = Bench::with_tasks(2);
    let ran = bench.run(
        &["--task", "uwb-1", "--block-on", "3"],
        r#"printf 'need the key\nit is in the vault\n' > "$MUSTER_REPORT"; exit 3"#,
    );
    assert_eq!(ran.code, 3, "{ran:?}");
    let task = bench.task();
    assert_eq!(task.status, Status::Blocked);
    let blocked = task.blocked.unwrap();
    assert_eq!(blocked.reason, "need the key");
    assert_eq!(blocked.on, BlockedOn::Person);
    assert_eq!(
        bench.note(),
        (
            NoteKind::Report,
            "need the key\nit is in the vault\n".to_owned()
        )
    );
    assert!(ran.stderr.contains("blocked uwb-1"), "{ran:?}");

    let ran = bench.run(&["--task", "uwb-2", "--block-on", "3"], "exit 3");
    assert_eq!(ran.code, 3, "{ran:?}");
    let task = bench.detail("uwb-2").task;
    assert_eq!(task.blocked.unwrap().reason, "sh exited 3");
}

#[test]
fn another_code_releases_saying_how_and_is_the_exit_status() {
    let bench = Bench::with_tasks(2);
    let ran = bench.run(
        &["--task", "uwb-1", "--close-on-success", "--block-on", "3"],
        "exit 42",
    );
    assert_eq!(ran.code, 42, "{ran:?}");
    assert_eq!(bench.task().status, Status::Open);
    assert_eq!(
        bench.note(),
        (NoteKind::Progress, "sh exited 42".to_owned())
    );

    let ran = bench.run(
        &["--task", "uwb-2"],
        r#"echo 'the build broke' > "$MUSTER_REPORT"; exit 1"#,
    );
    assert_eq!(ran.code, 1, "{ran:?}");
    let notes = bench.detail("uwb-2").notes.unwrap();
    assert_eq!(notes[0].kind, NoteKind::Report);
    assert_eq!(notes[0].body, "sh exited 1\n\nthe build broke\n");
}

#[test]
fn a_signal_releases_and_exits_128_plus_its_number() {
    let bench = Bench::with_tasks(1);
    let ran = bench.run(&["--task", "uwb-1", "--close-on-success"], "kill -KILL $$");
    assert_eq!(ran.code, 137, "{ran:?}");
    assert_eq!(bench.task().status, Status::Open);
    assert_eq!(
        bench.note(),
        (NoteKind::Progress, "sh was killed by signal 9".to_owned())
    );
}

#[test]
fn a_report_the_server_never_got_is_kept() {
    let bench = Bench::with_tasks(1);
    // Taken back before any renewal: the exit's own write is what finds out.
    let ran = bench.run(
        &["--task", "uwb-1"],
        r#"echo 'hours of work' > "$MUSTER_REPORT"
           "$MUSTER" --agent boss block "$MUSTER_TASK" --force --on person --reason taken >/dev/null"#,
    );
    assert_eq!(ran.code, 4, "{ran:?}");
    let path = ran
        .stderr
        .lines()
        .find_map(|l| l.strip_prefix("muster run: the report wasn't recorded; it is in "))
        .unwrap_or_else(|| panic!("{ran:?}"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "hours of work\n");
    assert_eq!(bench.task().blocked.unwrap().reason, "taken");
    assert_eq!(bench.notes(), []);
}

// ---- a command that finishes its own task -----------------------------------------------

#[test]
fn a_command_that_closed_its_own_task_keeps_its_exit_status() {
    let bench = Bench::with_tasks(3);
    let close = r#"echo 'my own report' | "$MUSTER" close "$MUSTER_TASK" --report - >/dev/null"#;
    let ran = bench.run(&["--task", "uwb-1", "--close-on-success"], close);
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(
        ran.stderr.contains("closed or blocked uwb-1 itself"),
        "{ran:?}"
    );
    assert_eq!(bench.task().report.as_deref(), Some("my own report\n"));
    // The one note is the command's own close's: `muster run` added none.
    assert_eq!(
        bench.note(),
        (NoteKind::Report, "my own report\n".to_owned())
    );

    // Whatever it exits with.
    let ran = bench.run(&["--task", "uwb-2"], &format!("{close}; exit 5"));
    assert_eq!(ran.code, 5, "{ran:?}");
    assert_eq!(bench.detail("uwb-2").task.status, Status::Closed);

    let ran = bench.run(
        &["--task", "uwb-3", "--block-on", "3"],
        r#"echo 'from the file' > "$MUSTER_REPORT"
           "$MUSTER" block "$MUSTER_TASK" --on person --reason 'my own reason' >/dev/null
           exit 3"#,
    );
    assert_eq!(ran.code, 3, "{ran:?}");
    let detail = bench.detail("uwb-3");
    assert_eq!(detail.task.blocked.unwrap().reason, "my own reason");
    assert_eq!(detail.notes.unwrap(), []);
    assert_eq!(bench.left_in_tmp(), 0);
}

/// `muster run` finds the command's own close on any page of the task's events (GitHub #443):
/// four edits of a 1.5 MiB body fill two pages at 4 MiB each, so the claim and the close
/// come on a third.
#[test]
fn a_command_that_closed_its_own_task_is_found_past_the_first_page_of_events() {
    let bench = Bench::with_tasks(1);
    let large = "relay ".repeat(1536 * 1024 / 6);
    for n in 1..=4 {
        let edit = bench.rig.run_with(
            &["edit", "uwb-1", "--body", "-"],
            &format!("{n} {large}"),
            &[],
        );
        assert_eq!(edit.code, 0, "{}", edit.stderr);
    }
    let close = r#""$MUSTER" close "$MUSTER_TASK" >/dev/null"#;
    let ran = bench.run(&["--task", "uwb-1", "--close-on-success"], close);
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(
        ran.stderr.contains("closed or blocked uwb-1 itself"),
        "{ran:?}"
    );
    assert_eq!(bench.task().status, Status::Closed);
}

#[test]
fn a_command_that_closed_its_own_task_is_not_signalled_by_the_next_renewal() {
    let bench = Bench::with_tasks(1);
    // A renewal every second, and the command stays for two more after closing.
    let script = format!(
        r#"{LOG_SIGNALS}
        "$MUSTER" close "$MUSTER_TASK" >/dev/null
        sleep 2.5
        touch "$OUT/outlived"
        exit 5"#
    );
    let ran = bench.run(&["--task", "uwb-1", "--lease", "3s"], &script);
    assert_eq!(ran.code, 5, "{ran:?}");
    assert!(bench.file("outlived").exists());
    assert_eq!(bench.read("signals"), "");
    assert!(
        ran.stderr.contains("closed or blocked uwb-1 itself"),
        "{ran:?}"
    );
}

/// A history read that `musterd` answers busy, as it does when every turn for pages is taken
/// for a second (GitHub #464), is asked again: it says nothing about who ended the claim.
#[test]
fn a_command_that_closed_its_own_task_is_told_apart_through_a_busy_history() {
    let bench = Bench::with_tasks(1);
    let busy = Busy::before(bench.rig.server(), "events=true", 2);
    bench.rig.point_at(&busy.url, MACHINE_TOKEN);
    let close = r#""$MUSTER" close "$MUSTER_TASK" >/dev/null"#;
    let ran = bench.run(&["--task", "uwb-1", "--close-on-success"], close);
    assert_eq!(busy.answered(), 2, "{ran:?}");
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(
        ran.stderr.contains("closed or blocked uwb-1 itself"),
        "{ran:?}"
    );
    bench.rig.point_at(bench.rig.server(), MACHINE_TOKEN);
    assert_eq!(bench.task().status, Status::Closed);
}

/// The same for the renewal that finds the claim gone while the command still runs: a
/// history busy through all five of its reads is no reason to signal the command, and the
/// next renewal looks again.
#[test]
fn a_busy_history_after_a_renewal_is_no_reason_to_signal_the_command() {
    let bench = Bench::with_tasks(1);
    let busy = Busy::before(bench.rig.server(), "events=true", 5);
    bench.rig.point_at(&busy.url, MACHINE_TOKEN);
    // A renewal every second, and the command stays for eight more after closing: the
    // renewal's five reads, a second apart, and the next renewal's end before it does.
    let script = format!(
        r#"{LOG_SIGNALS}
        "$MUSTER" close "$MUSTER_TASK" >/dev/null
        sleep 8
        touch "$OUT/outlived"
        exit 5"#
    );
    let ran = bench.run(&["--task", "uwb-1", "--lease", "3s"], &script);
    assert_eq!(busy.answered(), 5, "{ran:?}");
    assert_eq!(ran.code, 5, "{ran:?}");
    assert!(bench.file("outlived").exists());
    assert_eq!(bench.read("signals"), "");
    assert!(
        ran.stderr.contains("closed or blocked uwb-1 itself"),
        "{ran:?}"
    );
}

/// A history that stays busy leaves the question open: exit 5, not a lost lease, and the
/// report is kept.
#[test]
fn a_history_that_stays_busy_is_exit_5_not_a_lost_lease() {
    let bench = Bench::with_tasks(1);
    let busy = Busy::before(bench.rig.server(), "events=true", usize::MAX);
    bench.rig.point_at(&busy.url, MACHINE_TOKEN);
    let ran = bench.run(
        &["--task", "uwb-1", "--close-on-success"],
        r#"echo 'kept' > "$MUSTER_REPORT"; "$MUSTER" close "$MUSTER_TASK" >/dev/null"#,
    );
    // `muster run`'s own five reads: the client's retries are off, or each would be three.
    assert_eq!(busy.answered(), 5, "{ran:?}");
    assert_eq!(ran.code, 5, "{ran:?}");
    assert!(ran.stderr.contains("muster show uwb-1 --events"), "{ran:?}");
    assert!(ran.stderr.contains("the report wasn't recorded"), "{ran:?}");
    assert_eq!(bench.left_in_tmp(), 1);
    assert!(busy.left() > 0);
    bench.rig.point_at(bench.rig.server(), MACHINE_TOKEN);
    assert_eq!(bench.task().status, Status::Closed);
}

#[test]
fn a_command_that_released_its_own_task_has_lost_it() {
    let bench = Bench::with_tasks(1);
    let ran = bench.run(
        &["--task", "uwb-1"],
        r#""$MUSTER" release "$MUSTER_TASK" >/dev/null"#,
    );
    assert_eq!(ran.code, 4, "{ran:?}");
}

#[test]
fn another_agents_force_close_is_a_lost_lease() {
    let bench = Bench::with_tasks(1);
    let ran = bench.run(
        &["--task", "uwb-1"],
        r#""$MUSTER" --agent boss close "$MUSTER_TASK" --force >/dev/null"#,
    );
    assert_eq!(ran.code, 4, "{ran:?}");
    assert!(!ran.stderr.contains("itself"), "{ran:?}");
}

#[test]
fn the_same_agents_close_of_a_later_claim_is_a_lost_lease() {
    let bench = Bench::with_tasks(1);
    // The run's claim is taken away, and the same agent claims the task again, with a new
    // epoch, and closes it: that close didn't end this run's claim.
    let ran = bench.run(
        &["--task", "uwb-1"],
        r#""$MUSTER" --agent boss block "$MUSTER_TASK" --force --on person --reason x >/dev/null
           "$MUSTER" --agent boss unblock "$MUSTER_TASK" >/dev/null
           token=$("$MUSTER" --json claim "$MUSTER_TASK" | sed -n 's/.*"token": *"\([0-9a-f]*\)".*/\1/p')
           "$MUSTER" close "$MUSTER_TASK" --token "$token" >/dev/null"#,
    );
    assert_eq!(ran.code, 4, "{ran:?}");
    assert!(!ran.stderr.contains("itself"), "{ran:?}");
    let task = bench.task();
    assert_eq!(task.status, Status::Closed);
    assert_eq!(task.claim_epoch.get(), 2);
}

// ---- renewal ----------------------------------------------------------------------------

#[test]
fn it_asks_for_the_default_lease_when_none_is_given() {
    let bench = Bench::with_tasks(1);
    let script = format!(r#"touch "$OUT/ready"; {UNTIL_STOPPED}"#);
    let running = bench.start(bench.muster_run(&["--task", "uwb-1"], &script));
    bench.ticking(|| {
        bench.wait_for("ready");
        let claim = bench.task().claim.unwrap();
        assert_eq!(
            claim.lease_until.duration_since(claim.claimed_at),
            SignedDuration::from_mins(15)
        );
        bench.stop();
        let ran = running.wait();
        assert_eq!(ran.code, 0, "{ran:?}");
    });
}

#[test]
fn it_renews_on_its_timer() {
    let bench = Bench::with_tasks(1);
    let script = format!(r#"touch "$OUT/ready"; {UNTIL_STOPPED}"#);
    let running = bench.start(bench.muster_run(&["--task", "uwb-1", "--lease", "3s"], &script));
    bench.ticking(|| {
        bench.wait_for("ready");
        let first = bench.task().claim.unwrap().lease_until;
        // An hour on, long past the lease: only a renewal moves its end after that.
        bench.rig.advance(SignedDuration::from_hours(1));
        wait_until("a renewal", || {
            bench.task().claim.unwrap().lease_until > first + SignedDuration::from_mins(59)
        });
        // And again, a period later.
        let second = bench.task().claim.unwrap().lease_until;
        wait_until("another renewal", || {
            bench.task().claim.unwrap().lease_until > second
        });
        bench.stop();
        let ran = running.wait();
        assert_eq!(ran.code, 0, "{ran:?}");
    });
}

#[test]
fn a_renewal_that_gets_exit_4_ends_the_command_and_records_nothing() {
    let bench = Bench::with_tasks(1);
    let script = format!(
        r#"trap 'echo TERM >> "$OUT/signals"; exit 0' TERM
        touch "$OUT/ready"; {UNTIL_STOPPED}"#
    );
    let running = bench.start(bench.muster_run(
        &["--task", "uwb-1", "--lease", "3s", "--close-on-success"],
        &script,
    ));
    let ran = bench.ticking(|| {
        bench.wait_for("ready");
        bench.rig.json(&[
            "--agent", "boss", "block", "uwb-1", "--force", "--on", "person", "--reason", "taken",
        ]);
        running.wait()
    });
    // 4, though the command exited 0 when it was told to stop.
    assert_eq!(ran.code, 4, "{ran:?}");
    assert_eq!(bench.read("signals"), "TERM\n");
    assert_eq!(bench.task().blocked.unwrap().reason, "taken");
    assert_eq!(bench.notes(), []);
    assert_eq!(bench.left_in_tmp(), 0);
}

#[test]
fn a_command_that_ignores_sigterm_after_a_lost_lease_is_killed_10_s_later() {
    let bench = Bench::with_tasks(1);
    let script = format!(r#"trap '' TERM; touch "$OUT/ready"; {UNTIL_STOPPED}"#);
    let running = bench.start(bench.muster_run(&["--task", "uwb-1", "--lease", "3s"], &script));
    let (ran, took) = bench.ticking(|| {
        bench.wait_for("ready");
        bench.rig.json(&[
            "--agent",
            "boss",
            "close",
            "uwb-1",
            "--force",
            "--outcome",
            "wontfix",
        ]);
        let taken = Instant::now();
        (running.wait(), taken.elapsed())
    });
    assert_eq!(ran.code, 4, "{ran:?}");
    // The script gives up by itself only after minutes.
    assert!(took >= Duration::from_secs(10), "{took:?}");
    assert!(took < Duration::from_secs(25), "{took:?}");
}

// ---- signals ----------------------------------------------------------------------------

#[test]
fn sigterm_and_sighup_are_passed_on_once_and_the_exit_is_recorded() {
    let bench = Bench::with_tasks(1);
    let script = format!(r#"{LOG_SIGNALS}; touch "$OUT/ready"; {UNTIL_STOPPED}; exit 7"#);
    let mut running = bench.start(bench.muster_run(&["--task", "uwb-1"], &script));
    let ran = bench.ticking(|| {
        bench.wait_for("ready");
        running.signal(Signal::SIGTERM);
        wait_until("TERM", || bench.read("signals") == "TERM\n");
        running.signal(Signal::SIGHUP);
        wait_until("HUP", || bench.read("signals") == "TERM\nHUP\n");
        // The command handles them and carries on, so `muster run` waits for it.
        thread::sleep(Duration::from_millis(500));
        assert!(running.is_running());
        assert_eq!(bench.read("signals"), "TERM\nHUP\n");
        bench.stop();
        running.wait()
    });
    assert_eq!(ran.code, 7, "{ran:?}");
    assert_eq!(bench.note(), (NoteKind::Progress, "sh exited 7".to_owned()));
}

#[test]
fn a_command_that_dies_of_the_sigterm_passed_on_is_recorded() {
    let bench = Bench::with_tasks(1);
    // `exec`, so the process that gets the signal is the one that sleeps.
    let script = r#"echo $$ >> "$OUT/pids"; touch "$OUT/ready"; exec sleep 300"#;
    let running = bench.start(bench.muster_run(&["--task", "uwb-1"], script));
    let ran = bench.ticking(|| {
        bench.wait_for("ready");
        running.signal(Signal::SIGTERM);
        running.wait()
    });
    // Recorded first, then this process dies of the same signal.
    assert_eq!((ran.code, ran.signal), (143, Some(15)), "{ran:?}");
    assert_eq!(bench.task().status, Status::Open);
    assert_eq!(
        bench.note(),
        (NoteKind::Progress, "sh was killed by signal 15".to_owned())
    );
}

#[test]
fn a_command_killed_by_sigint_makes_muster_run_die_of_it_too() {
    let bench = Bench::with_tasks(1);
    let ran = bench.run(&["--task", "uwb-1"], "kill -INT $$; sleep 1");
    // What a shell loop around it needs to see to stop on Ctrl-C.
    assert_eq!(ran.signal, Some(2), "{ran:?}");
    assert_eq!(bench.detail("uwb-1").task.status, Status::Open);
    assert!(ran.stderr.contains("was killed by signal"), "{ran:?}");
}

#[test]
fn a_command_killed_by_sigquit_makes_muster_run_exit_131_without_a_core_dump() {
    let bench = Bench::with_tasks(1);
    let ran = bench.run(&["--task", "uwb-1"], "kill -QUIT $$; sleep 1");
    // `SIGQUIT`'s default action is a core dump; dying of it would dump `muster run`.
    assert_eq!((ran.code, ran.signal), (131, None), "{ran:?}");
    assert_eq!(bench.detail("uwb-1").task.status, Status::Open);
    assert!(ran.stderr.contains("was killed by signal 3"), "{ran:?}");
}

#[test]
fn a_command_killed_by_sigkill_or_a_fault_is_a_status_not_a_signal() {
    let bench = Bench::with_tasks(2);
    // `SIGKILL` can't be reset, and a crash of the command isn't one of this process.
    for (n, (name, number)) in [("KILL", 9), ("SEGV", 11)].into_iter().enumerate() {
        let task = format!("uwb-{}", n + 1);
        let ran = bench.run(&["--task", &task], &format!("kill -{name} $$; sleep 1"));
        assert_eq!(
            (ran.code, ran.signal),
            (128 + number, None),
            "{name}: {ran:?}"
        );
    }
}

#[test]
fn sigint_and_sigquit_are_not_passed_on() {
    let bench = Bench::with_tasks(1);
    let script = format!(r#"{LOG_SIGNALS}; touch "$OUT/ready"; {UNTIL_STOPPED}"#);
    let mut command = bench.muster_run(&["--task", "uwb-1"], &script);
    // A group of its own, as a shell with job control gives it: the terminal's Ctrl-C
    // goes to the whole group.
    command.process_group(0);
    let mut running = bench.start(command);
    let ran = bench.ticking(|| {
        bench.wait_for("ready");
        // To `muster run` alone: it neither dies nor passes them on.
        running.signal(Signal::SIGINT);
        running.signal(Signal::SIGQUIT);
        thread::sleep(Duration::from_millis(500));
        assert!(running.is_running());
        assert_eq!(bench.read("signals"), "");
        // To the group: the command gets its own, and no second one.
        killpg(running.pid(), Signal::SIGINT).unwrap();
        wait_until("INT", || bench.read("signals") == "INT\n");
        thread::sleep(Duration::from_millis(500));
        assert_eq!(bench.read("signals"), "INT\n");
        bench.stop();
        running.wait()
    });
    assert_eq!(ran.code, 0, "{ran:?}");
}

#[test]
fn the_command_starts_with_its_signals_at_their_default_and_none_blocked() {
    let signals = [("HUP", 1), ("INT", 2), ("QUIT", 3), ("TERM", 15)];
    let bench = Bench::with_tasks(signals.len() * 2);
    for (n, (name, number)) in signals.iter().enumerate() {
        // `muster run` is itself started with all four ignored, as a shell script's
        // background job is with `SIGINT` and `SIGQUIT`.
        let task = format!("uwb-{}", n + 1);
        let die = format!("kill -{name} $$; sleep 1; exit 0");
        let ran = bench.finish(bench.ignoring("HUP INT QUIT TERM", &task, &die));
        // `muster run` dies of all of these but `SIGQUIT`, which would dump its core.
        let died_of = (*number != 3).then_some(*number);
        if *name == "HUP" {
            // The one that stays ignored, as `nohup` asks.
            assert_eq!((ran.code, ran.signal), (0, None), "ignored HUP: {ran:?}");
        } else {
            assert_eq!(ran.code, 128 + number, "ignored {name}: {ran:?}");
            assert_eq!(ran.signal, died_of, "ignored {name}: {ran:?}");
        }

        // And started with it blocked, which a child inherits from this thread.
        let task = format!("uwb-{}", signals.len() + n + 1);
        let signal = Signal::try_from(*number).unwrap();
        let mut blocked = SigSet::empty();
        blocked.add(signal);
        let command = bench.muster_run(&["--task", &task], &die);
        blocked.thread_block().unwrap();
        let running = bench.start(command);
        blocked.thread_unblock().unwrap();
        let ran = bench.ticking(|| running.wait());
        assert_eq!(ran.code, 128 + number, "blocked {name}: {ran:?}");
        assert_eq!(ran.signal, died_of, "blocked {name}: {ran:?}");
    }
}

/// Whether `SIGHUP` is ignored is asked of a child process, which a `muster run` that ignored
/// `SIGCHLD` couldn't wait for (the audit of #947).
#[test]
fn a_muster_run_started_ignoring_sigchld_runs_its_command() {
    let bench = Bench::with_tasks(1);
    // `perl`, since some shells don't pass on an ignored `SIGCHLD`.
    let mut command = bench.command("perl");
    command
        .args(["-e", r#"$SIG{CHLD} = "IGNORE"; exec @ARGV or die $!"#])
        .args([MUSTER, "run", "--agent", "w-1", "--task", "uwb-1"])
        .args(["--", "sh", "-c", "exit 7"]);
    let ran = bench.finish(command);
    assert_eq!(ran.code, 7, "{ran:?}");
    assert_eq!(bench.note(), (NoteKind::Progress, "sh exited 7".to_owned()));
}

/// `nohup muster run ... &` outlives a hangup, its command included (GitHub #848).
#[test]
fn a_hangup_ends_neither_a_muster_run_started_ignoring_it_nor_its_command() {
    let bench = Bench::with_tasks(1);
    let script = format!(r#"touch "$OUT/ready"; {UNTIL_STOPPED}; exit 7"#);
    let mut command = bench.ignoring("HUP", "uwb-1", &script);
    // A group of its own: a terminal's hangup goes to the whole foreground group.
    command.process_group(0);
    let mut running = bench.start(command);
    let ran = bench.ticking(|| {
        bench.wait_for("ready");
        running.signal(Signal::SIGHUP);
        killpg(running.pid(), Signal::SIGHUP).unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(running.is_running());
        bench.stop();
        running.wait()
    });
    // The command ran to its own end, and that is what was recorded.
    assert_eq!((ran.code, ran.signal), (7, None), "{ran:?}");
    assert_eq!(bench.note(), (NoteKind::Progress, "sh exited 7".to_owned()));
}

// ---- who sent the signal ----------------------------------------------------------------

/// A command in a session of its own, which the kernel's hangup of a terminal can't reach:
/// whatever it logs it was sent by a process, and only `muster run` can have.
const DETACHED: &str = r#"use POSIX qw(setsid);
setsid();
my $out = $ENV{OUT};
for my $name (qw(HUP TERM)) {
    $SIG{$name} = sub { open my $f, '>>', "$out/signals"; print $f "$name\n"; close $f };
}
# `muster run`'s too: under a terminal that is gone, the test has no other way to see it end.
open my $pids, '>>', "$out/pids"; print $pids "$$\n", getppid(), "\n"; close $pids;
open my $ready, '>', "$out/ready"; close $ready;
for (1..$ENV{LOOKS}) { select(undef, undef, undef, 0.05); last if -e "$out/stop" || !-d $out }
"#;

/// A process in `muster run`'s own group, which only the kernel's hangup of the terminal
/// reaches: it logs that it did.
#[cfg(target_os = "linux")]
const WITNESS: &str = r#"my $out = $ENV{OUT};
$SIG{HUP} = sub { open my $f, '>>', "$out/witness"; print $f "HUP\n"; close $f };
open my $pids, '>>', "$out/pids"; print $pids "$$\n"; close $pids;
open my $ready, '>', "$out/witness-ready"; close $ready;
for (1..$ENV{LOOKS}) { select(undef, undef, undef, 0.05); last if -e "$out/stop" || !-d $out }
"#;

impl Bench {
    /// `muster run --agent w-1 --task TASK -- sh -c SCRIPT`, started with `signals` ignored.
    fn ignoring(&self, signals: &str, task: &str, script: &str) -> Command {
        let mut command = self.command("sh");
        command
            .args(["-c", &format!(r#"trap '' {signals}; exec "$@""#), "sh"])
            .args([MUSTER, "run", "--agent", "w-1", "--task", task])
            .args(["--", "sh", "-c", script]);
        command
    }

    /// `muster run --task uwb-1 -- perl child.pl`, with the scripts above in place.
    fn detached_command(&self) -> Command {
        std::fs::write(self.file("child.pl"), DETACHED).unwrap();
        let mut command = self.muster();
        command.args(["run", "--agent", "w-1", "--task", "uwb-1", "--", "perl"]);
        command.arg(self.file("child.pl"));
        command
    }

    /// `shell`, run under a terminal of its own that goes when the returned process is
    /// killed: `script`, whose arguments differ between macOS and Linux.
    ///
    /// `SIGHUP` is at its default in there. A test run under `nohup` inherits it ignored,
    /// which a shell can't undo: the session's leader would outlive the hangup, and the
    /// kernel would never tell the rest of its group. It is ignored here first, so that
    /// every run checks that `env` gives the default back.
    #[cfg(target_os = "linux")]
    fn under_a_terminal(&self, shell: &str) -> Command {
        let mut command = self.command("sh");
        command.args([
            "-c",
            r#"trap '' HUP; exec env --default-signal=HUP script -q -c "$1" /dev/null"#,
            "sh",
            shell,
        ]);
        // Held open, so that `script` doesn't take the end of its input for the end of the
        // session.
        command.stdin(Stdio::piped());
        command
    }
}

#[test]
fn a_signal_a_process_sent_is_passed_on_once() {
    let bench = Bench::with_tasks(1);
    let running = bench.start(bench.detached_command());
    let ran = bench.ticking(|| {
        bench.wait_for("ready");
        // The command is in another session: it can only have it from `muster run`.
        running.signal(Signal::SIGHUP);
        wait_until("HUP", || bench.read("signals") == "HUP\n");
        running.signal(Signal::SIGTERM);
        wait_until("TERM", || bench.read("signals") == "HUP\nTERM\n");
        thread::sleep(Duration::from_millis(500));
        assert_eq!(bench.read("signals"), "HUP\nTERM\n");
        bench.stop();
        running.wait()
    });
    assert_eq!(ran.code, 0, "{ran:?}");
}

// Linux only: macOS gives no cause for a signal, and the hangup of a terminal there names the
// process that closed it, so it is passed on like a `kill` (see `sent_by_a_process`).
//
// The kernel's hangup reaches the leader of the terminal's session, and the rest of its
// foreground group only once the leader is gone.
#[cfg(target_os = "linux")]
#[test]
fn a_hangup_that_reaches_only_muster_run_is_passed_on_to_the_command() {
    let bench = Bench::with_tasks(1);
    bench.detached_command();
    // `exec`: `muster run` leads the session, as under `ssh -t host muster run ...`.
    let shell = format!(r#"exec "{MUSTER}" run --agent w-1 --task uwb-1 -- perl "$OUT/child.pl""#);
    let terminal = bench.start(bench.under_a_terminal(&shell));
    bench.ticking(|| {
        bench.wait_for("ready");
        terminal.signal(Signal::SIGKILL);
        // The command is in a session of its own: the kernel's hangup can't reach it, so
        // it can only have it from `muster run`.
        wait_until("the hangup", || bench.read("signals") == "HUP\n");
        thread::sleep(Duration::from_millis(500));
        assert_eq!(bench.read("signals"), "HUP\n");
        bench.stop();
        wait_until("the task to be released", || {
            bench.task().status == Status::Open
        });
        let _ = terminal.wait();
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_hangup_that_reached_the_whole_group_is_not_passed_on_again() {
    let bench = Bench::with_tasks(1);
    bench.detached_command();
    std::fs::write(bench.file("witness.pl"), WITNESS).unwrap();
    // The shell leads the session, and `muster run` is one of its group: the hangup kills
    // the shell, and then the kernel signals the whole foreground group, the witness too.
    let shell = format!(
        r#"perl "$OUT/witness.pl" & "{MUSTER}" run --agent w-1 --task uwb-1 -- perl "$OUT/child.pl"; exit $?"#
    );
    let terminal = bench.start(bench.under_a_terminal(&shell));
    bench.ticking(|| {
        bench.wait_for("ready");
        // The detached command can be ready before the witness installs its HUP handler.
        bench.wait_for("witness-ready");
        terminal.signal(Signal::SIGKILL);
        wait_until("the hangup of the group", || {
            bench.read("witness") == "HUP\n"
        });
        // `muster run` got the same, and left the command, in a session of its own, alone.
        thread::sleep(Duration::from_millis(500));
        assert_eq!(bench.read("signals"), "");
        // It outlived the hangup, and records the exit when the command ends.
        assert_eq!(bench.task().status, Status::InProgress);
        bench.stop();
        wait_until("the task to be released", || {
            bench.task().status == Status::Open
        });
        let _ = terminal.wait();
    });
    assert_eq!(bench.read("signals"), "");
    // It exited 0 and wrote no report: released, with nothing to say.
    assert_eq!(bench.notes(), []);
}

// ---- a signal before the command starts -------------------------------------------------

/// A server in front of the rig's that holds every new connection for `delay` before it
/// passes anything on, so that a claim takes a moment.
fn slow_proxy(target: &str, delay: Duration) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let target = target.trim_start_matches("http://").to_owned();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    thread::spawn(move || {
        for client in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::Relaxed);
            let target = target.clone();
            thread::spawn(move || {
                thread::sleep(delay);
                let Ok(server) = TcpStream::connect(&target) else {
                    return;
                };
                let (mut up, mut server_in) =
                    (client.try_clone().unwrap(), server.try_clone().unwrap());
                let upward = thread::spawn(move || {
                    let _ = io::copy(&mut up, &mut server_in);
                    let _ = server_in.shutdown(Shutdown::Write);
                });
                let (mut server, mut client) = (server, client);
                let _ = io::copy(&mut server, &mut client);
                let _ = client.shutdown(Shutdown::Write);
                let _ = upward.join();
            });
        }
    });
    (address, accepted)
}

#[test]
fn a_ctrl_c_during_the_claim_gives_the_claim_back_and_starts_nothing() {
    let bench = Bench::with_tasks(1);
    let (address, accepted) = slow_proxy(bench.rig.server(), Duration::from_secs(1));
    bench.rig.point_at(&address, super::rig::MACHINE_TOKEN);
    let running = bench.start(bench.muster_run(&["--task", "uwb-1"], r#"touch "$OUT/started""#));
    let ran = bench.ticking(|| {
        // The claim is on its way, so the signals are caught.
        wait_until("the claim", || accepted.load(Ordering::Relaxed) > 0);
        running.signal(Signal::SIGINT);
        running.wait()
    });
    bench
        .rig
        .point_at(bench.rig.server(), super::rig::MACHINE_TOKEN);
    // It waited for the claim, saw the signal, released, and died of it.
    assert_eq!((ran.code, ran.signal), (130, Some(2)), "{ran:?}");
    assert!(ran.stderr.contains("claimed uwb-1"), "{ran:?}");
    assert!(!bench.file("started").exists());
    let task = bench.task();
    assert_eq!(task.status, Status::Open);
    assert!(task.claim.is_none());
    let (kind, body) = bench.note();
    assert_eq!(kind, NoteKind::Progress);
    assert_eq!(
        body,
        "muster run was interrupted by signal 2 before `sh` started"
    );
    assert_eq!(bench.left_in_tmp(), 0);
}

#[test]
fn a_ctrl_c_during_the_read_before_the_command_gives_the_claim_back_and_starts_nothing() {
    // A read that recovers, and one that stays busy to its last try and fails: the signal is the
    // answer to both.
    for busy_reads in [2, usize::MAX] {
        interrupted_during_the_read(busy_reads);
    }
}

fn interrupted_during_the_read(busy_reads: usize) {
    let bench = Bench::with_tasks(1);
    // The read of the task's run, which `--close-on-success` makes once it has the claim.
    let busy = Busy::before(bench.rig.server(), "GET /v1/tasks/uwb-1 HTTP", busy_reads);
    bench.rig.point_at(&busy.url, MACHINE_TOKEN);
    let running = bench.start(bench.muster_run(
        &["--task", "uwb-1", "--close-on-success"],
        r#"touch "$OUT/started""#,
    ));
    let ran = bench.ticking(|| {
        wait_until("the read", || busy.answered() > 0);
        running.signal(Signal::SIGINT);
        running.wait()
    });
    bench.rig.point_at(bench.rig.server(), MACHINE_TOKEN);
    assert_eq!((ran.code, ran.signal), (130, Some(2)), "{ran:?}");
    assert!(!bench.file("started").exists());
    let (kind, body) = bench.note();
    assert_eq!(kind, NoteKind::Progress);
    assert_eq!(
        body,
        "muster run was interrupted by signal 2 before `sh` started"
    );
}

/// What `muster run` is tested in has none of the caller's `MUSTER_*` or `XDG_*` variables:
/// a `MUSTER_AGENT` of a worker's own would name the agent for the tests that give none
/// (#207).
#[test]
fn the_launcher_tests_environment_has_none_of_the_callers() {
    let bench = Bench::with_tasks(1);
    let out = bench.command("/usr/bin/env").output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    for name in text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, _)| k)
    {
        assert!(
            !name.starts_with("MUSTER_")
                && (!name.starts_with("XDG_") || name == "XDG_CONFIG_HOME"),
            "{name} leaked into the test's environment"
        );
    }
}
