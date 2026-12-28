//! `muster helper` as commands use it (docs/cli-and-api.md, "The connection helper"): the real
//! binary, started by the commands themselves or by hand, in a home of the test's own, against a
//! server that keeps its connections. The servers are on loopback, so each configuration says
//! `helper = "always"` where the helper is wanted.

#![cfg(unix)]

use std::fs::{self, File};
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

#[path = "support/ending.rs"]
mod ending;
#[path = "support/hidepid.rs"]
mod hidepid;
#[path = "support/keeping.rs"]
mod keeping;

use ending::end_helpers;
use hidepid::proc_hidepid;
use keeping::{Keeping, Reply, ok};

const MACHINE_TOKEN: &str = "machine-token-0123456789abcdef";
const CLAIM_TOKEN: &str = "abababababababababababababababababababababababababababababababab";

/// Waits for `what`, a minute at most.
#[track_caller]
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(60), "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A home directory with the CLI's configuration, and whatever helper was started in it.
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    /// A home whose `config.toml` names `server`, with `more` lines.
    fn new(server: &str, more: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("c/muster");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("config.toml"),
            format!("server = \"{server}\"\nmachine = \"mac\"\n{more}\n"),
        )
        .unwrap();
        fs::write(config.join("token"), MACHINE_TOKEN).unwrap();
        fs::set_permissions(config.join("token"), fs::Permissions::from_mode(0o600)).unwrap();
        Self { dir }
    }

    fn always(server: &Keeping) -> Self {
        Self::new(&server.url(), "helper = \"always\"")
    }

    /// The helper's directory.
    fn place(&self) -> PathBuf {
        self.dir.path().join("s/muster/helper")
    }

    fn listens(&self) -> bool {
        std::os::unix::net::UnixStream::connect(self.place().join("helper.sock")).is_ok()
    }

    /// `program` with this home's environment and nothing of the test's.
    fn command_of(&self, program: &str, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.dir.path().join("c"))
            .env("XDG_STATE_HOME", self.dir.path().join("s"))
            .stdin(Stdio::null());
        command
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_of(env!("CARGO_BIN_EXE_muster"), args)
    }

    /// Runs `muster args`, which must succeed.
    #[track_caller]
    fn run(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        out
    }

    /// The process that holds the helper's lock, if one does.
    fn helper(&self) -> Option<Pid> {
        let mut lock = File::open(self.place().join("helper.lock")).ok()?;
        if lock.try_lock_shared().is_ok() {
            return None;
        }
        let mut pid = String::new();
        lock.read_to_string(&mut pid).ok()?;
        pid.trim().parse().ok().map(Pid::from_raw)
    }

    /// Starts `muster helper` by hand and waits until it listens. What it says goes to a file.
    fn start(&self, args: &[&str]) -> ByHand {
        let log = self.dir.path().join("log");
        let mut all = vec!["helper", "--verbose"];
        all.extend_from_slice(args);
        let child = self
            .command(&all)
            .stderr(File::create(&log).unwrap())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        until("the helper listens", || self.listens());
        ByHand { child, log }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        end_helpers(&self.place(), &self.dir.path().join("c"));
    }
}

struct ByHand {
    child: Child,
    log: PathBuf,
}

impl ByHand {
    /// The requests it has forwarded: method, path, status and whether the connection was new.
    fn lines(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .unwrap()
            .lines()
            .map(|line| line.rsplit_once(' ').unwrap().0.to_owned())
            .collect()
    }
}

impl Drop for ByHand {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn connections(server: &Keeping) -> Vec<usize> {
    server.seen().iter().map(|s| s.connection).collect()
}

const PUSH: [&str; 5] = ["--json", "--agent", "w1", "push", "--show"];

/// A server that answers `muster push`, a plain read of one small object.
fn pushes() -> Keeping {
    Keeping::start(|_, _| ok(r#"{"target":"rex"}"#))
}

#[test]
fn the_first_command_starts_the_helper_and_later_ones_share_its_connection() {
    let server = pushes();
    let home = Home::always(&server);
    let first = home.run(&PUSH);
    until("a helper listens", || home.listens());
    let pid = home.helper().expect("it holds the lock");
    for _ in 0..3 {
        // The same answer, whoever brought it.
        assert_eq!(home.run(&PUSH), first);
    }
    assert_eq!(connections(&server), [0, 1, 1, 1]);
    assert_eq!(home.helper(), Some(pid));
    // Only the user can open anything there, and nothing there holds a secret.
    let mode = |path: PathBuf| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(home.place()), 0o700);
    assert_eq!(mode(home.place().join("helper.sock")), 0o600);
    assert_eq!(mode(home.place().join("helper.lock")), 0o600);
    let lock = fs::read_to_string(home.place().join("helper.lock")).unwrap();
    assert_eq!(lock, format!("{pid}\n"));
    let names = fs::read_dir(home.place()).unwrap().count();
    assert_eq!(names, 2, "the socket and the lock");
    let ps = Command::new("/bin/ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let command = String::from_utf8_lossy(&ps.stdout);
    let hidepid = if cfg!(target_os = "linux") {
        proc_hidepid()
    } else {
        None
    };
    if let Some(mode) = hidepid.filter(|_| !nix::unistd::geteuid().is_root()) {
        // On Linux the helper makes itself non-dumpable, and such a `/proc` shows a process like
        // that to nobody but root. So `ps` finds nothing, though the helper still runs.
        assert_eq!(command, "", "/proc has hidepid={mode}, so {pid} is hidden");
        assert_eq!(home.helper(), Some(pid));
        eprintln!("not checked: the helper's command line, which hidepid={mode} hides");
    } else {
        assert!(
            command.trim_end().ends_with("muster helper"),
            "{pid}: {ps:?}"
        );
    }
}

/// The helper outlives the command that started it, and holds nothing of that command's caller:
/// a pipe the caller passed on ends with the command.
#[test]
fn the_helper_keeps_none_of_its_starters_descriptors() {
    let server = pushes();
    let home = Home::always(&server);
    let muster = env!("CARGO_BIN_EXE_muster");
    // Descriptor 7 is the script's standard output, which is read to its end.
    let mut script = home
        .command_of(
            "/bin/sh",
            &[
                "-c",
                "exec 7>&1; \"$0\" --json --agent w1 push --show >/dev/null",
                muster,
            ],
        )
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = script.stdout.take().unwrap();
    let reader = std::thread::spawn(move || pipe.read_to_end(&mut Vec::new()));
    assert!(script.wait().unwrap().success());
    until("the pipe ends with the command", || reader.is_finished());
    until("the helper listens", || home.listens());
    assert!(home.helper().is_some());
}

#[test]
fn commands_racing_to_start_a_helper_all_succeed_and_leave_one() {
    let server = pushes();
    let home = Home::always(&server);
    let racing: Vec<Child> = (0..8)
        .map(|_| {
            home.command(&PUSH)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in racing {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    assert_eq!(server.seen().len(), 8, "one request each");
    until("one listens", || home.listens());
    let pid = home.helper().expect("one holds the lock");
    // Any more started now end at once, and say why.
    for _ in 0..2 {
        let late = home.command(&["helper"]).output().unwrap();
        assert_eq!(late.status.code(), Some(1), "{late:?}");
        let said = String::from_utf8(late.stderr).unwrap();
        assert!(said.contains("already running"), "{said}");
    }
    assert_eq!(home.helper(), Some(pid));
}

/// The helper is killed while the server has a write and hasn't answered: the command sends it
/// again itself, under the same key, and succeeds.
#[test]
fn a_helper_killed_mid_write_doesnt_fail_the_command() {
    let (arrived, arrival) = mpsc::channel();
    let (go, gone) = mpsc::channel::<()>();
    let gone = std::sync::Mutex::new(gone);
    let server = Keeping::start(move |n, _| {
        if n == 0 {
            arrived.send(()).unwrap();
            let _ = gone.lock().unwrap().recv();
            return Reply::HangUp;
        }
        ok(r#"{"target":"rex"}"#)
    });
    let home = Home::always(&server);
    let mut helper = home.start(&[]);
    let command = home
        .command(&["--json", "--agent", "w1", "push", "rex"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    arrival.recv().unwrap();
    helper.child.kill().unwrap();
    helper.child.wait().unwrap();
    let out = command.wait_with_output().unwrap();
    drop(go);
    assert!(out.status.success(), "{out:?}");
    let seen = server.seen();
    assert_eq!(connections(&server), [0, 1]);
    let key = seen[0]
        .header("idempotency-key")
        .expect("a write has a key");
    assert_eq!(seen[1].header("idempotency-key"), Some(key));
}

/// A stopped helper answers nobody, though the system still takes connections for it.
#[test]
fn a_helper_that_hangs_is_given_up_on() {
    let server = pushes();
    let home = Home::always(&server);
    let helper = home.start(&[]);
    let pid = Pid::from_raw(i32::try_from(helper.child.id()).unwrap());
    kill(pid, Signal::SIGSTOP).unwrap();
    home.run(&PUSH);
    assert_eq!(server.seen().len(), 1);
    kill(pid, Signal::SIGCONT).unwrap();
    assert!(helper.lines().is_empty(), "{:?}", helper.lines());
}

#[test]
fn the_helper_is_neither_used_nor_started_when_turned_off_or_for_a_local_server() {
    let server = pushes();
    for (more, env) in [
        ("helper = \"always\"", Some("off")),
        ("helper = \"off\"", None),
        ("helper = \"off\"", Some("")),
        // `auto`: this server is on loopback.
        ("", None),
        ("helper = \"off\"", Some("auto")),
    ] {
        let home = Home::new(&server.url(), more);
        let before = server.seen().len();
        // One there to be used, but for the setting.
        let helper = home.start(&[]);
        let mut command = home.command(&PUSH);
        if let Some(mode) = env {
            command.env("MUSTER_HELPER", mode);
        }
        assert!(command.output().unwrap().status.success());
        assert_eq!(server.seen().len(), before + 1, "{more:?} {env:?}");
        assert!(helper.lines().is_empty(), "{more:?} {env:?}");
        drop(helper);
        // And none to be started.
        fs::remove_dir_all(home.place()).unwrap();
        assert!(command.output().unwrap().status.success());
        assert!(!home.place().exists(), "{more:?} {env:?}");
    }
    let home = Home::new(&server.url(), "");
    let bad = home
        .command(&PUSH)
        .env("MUSTER_HELPER", "on")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1), "{bad:?}");
}

/// Waits, exports, imports and claim tokens on a descriptor are the command's own connection's.
#[test]
fn what_streams_waits_or_hides_a_token_goes_directly() {
    let server = Keeping::start(|_, seen| {
        if seen.line().starts_with("GET /v1/export") {
            return ok("");
        }
        // No command understands it, so each ends with its first request.
        Reply::Answer(404, "{}".into())
    });
    let home = Home::always(&server);
    let helper = home.start(&[]);
    let file = home.dir.path().join("plan.jsonl");
    fs::write(&file, "{}\n").unwrap();
    let file = file.to_str().unwrap();
    let on_fd = |args: &str| {
        let muster = env!("CARGO_BIN_EXE_muster");
        let script = format!("exec \"$0\" --agent w1 {args} 3<&0");
        let mut child = home
            .command_of("/bin/sh", &["-c", &script, muster])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let token = format!("{CLAIM_TOKEN}\n");
        let _ = std::io::Write::write_all(&mut child.stdin.take().unwrap(), token.as_bytes());
        child.wait().unwrap();
    };
    let ask = |args: &[&str]| {
        let _ = home.command(args).output().unwrap();
    };
    let steps: [(&str, &dyn Fn()); 5] = [
        ("GET /v1/inbox", &|| {
            ask(&["--agent", "w1", "inbox", "--wait", "1s"]);
        }),
        ("GET /v1/export", &|| ask(&["export", "--project", "uwb"])),
        ("POST /v1/import", &|| ask(&["import", file])),
        ("POST /v1/tasks/uwb-1/renew", &|| {
            on_fd("renew uwb-1 --token-fd 3");
        }),
        ("POST /v1/tasks/uwb-1/close", &|| {
            on_fd("close uwb-1 --token-fd 3");
        }),
    ];
    for (line, step) in steps {
        let before = server.seen().len();
        step();
        let seen = server.seen();
        assert!(seen.len() > before, "{line}: nothing arrived");
        assert!(seen[before].line().starts_with(line), "{:?}", seen[before]);
        assert!(helper.lines().is_empty(), "{line}: {:?}", helper.lines());
    }
    // The same helper takes the ordinary forms of two of them.
    ask(&["--agent", "w1", "inbox", "--peek"]);
    ask(&["--agent", "w1", "renew", "uwb-1", "--token", CLAIM_TOKEN]);
    assert_eq!(
        helper.lines(),
        [
            "GET /v1/inbox 404 new",
            "POST /v1/tasks/uwb-1/renew 404 reused"
        ]
    );
    let said = fs::read_to_string(&helper.log).unwrap();
    assert!(
        !said.contains(CLAIM_TOKEN) && !said.contains(MACHINE_TOKEN),
        "{said}"
    );
}

#[test]
fn an_unused_helper_exits_by_itself() {
    let server = pushes();
    let home = Home::always(&server);
    let mut helper = home.start(&["--idle", "300ms"]);
    assert!(helper.child.wait().unwrap().success());
    assert!(!home.place().join("helper.sock").exists());
    assert_eq!(home.helper(), None, "its lock is free");
}

#[test]
fn a_helper_that_cant_have_its_directory_says_why() {
    let home = Home::new("http://192.0.2.1:1", "");
    let place = home.place();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&place)
        .unwrap();
    fs::set_permissions(&place, fs::Permissions::from_mode(0o755)).unwrap();
    let out = home
        .command(&["helper", "--idle", "200ms"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains("mode 0700"), "{said}");
}
