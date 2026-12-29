//! `--token-fd` and `--token-socket` as a caller sees them: the real binary, its token on
//! an inherited descriptor, against a server that records every request (`support`).
//!
//! A pipe is handed down by `sh`, as `exec muster ... 3<&0`: the test writes the token to
//! the shell's standard input, which becomes the binary's descriptor 3, and the binary's
//! own standard input is `/dev/null`. The socket mode's caller is
//! `support/token_socket.py`, since it receives a descriptor and reads its peer's
//! credentials, which neither the standard library nor a test without `unsafe` can.
//!
//! On Linux two tests check what another process of the same user can get:
//! `the_token_is_in_no_file_another_process_can_read` (`--token-fd`, its command line,
//! environment and memory) and `an_attacker_in_the_window_never_gets_the_token`
//! (`--token-socket`, against copies of its descriptors taken while it is dumpable).
//!
//! `claim --token-socket` sends the token the other way, against a server that answers
//! a claim with [`TOKEN`]: it reaches the caller over the socket and never standard
//! output, a token the caller drops is released, and on Linux the claim's connection is
//! made once the binary is hidden, and the same attacker, reading standard output's pipe
//! too, never gets it (`an_attacker_in_the_window_never_gets_a_claims_token`).

mod support;

use std::process::Command;

use support::{Muster, Run};

// Non-sequential hex so reading a shared library in full (e.g. libc's hex digit table
// `0123456789abcdef`) never matches an 8-byte window of the token.
const TOKEN: &str = "3f9a1c7e4b2d8056a4c2e9170f83b6d5c1e7429a6f083d5b2e74a9c18f36d052";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// The holder writes, with the flags each needs besides the token's.
const WRITES: [&[&str]; 4] = [
    &["renew", "uwb-1"],
    &["release", "uwb-1"],
    &["close", "uwb-1"],
    &["block", "uwb-1", "--on", "person", "--reason", "r"],
];

/// Runs `muster args` through `sh -c script`, with `fd3` on the shell's standard input.
fn through_sh(m: &Muster, script: &str, args: &[&str], env: &[(&str, &str)], fd3: &str) -> Run {
    let mut words = vec!["-c", script, env!("CARGO_BIN_EXE_muster")];
    words.extend(args);
    let mut env = env.to_vec();
    env.push(("PATH", "/usr/bin:/bin"));
    m.run_command(m.command_of("/bin/sh", &words, &env), fd3)
}

/// Runs `muster args` with `fd3` on its descriptor 3.
fn with_fd3(m: &Muster, args: &[&str], env: &[(&str, &str)], fd3: &str) -> Run {
    through_sh(m, r#"exec "$0" "$@" 3<&0 0</dev/null"#, args, env, fd3)
}

/// Whether tests that skip on a missing `python3` or a restrictive Linux sandbox must
/// fail instead (`MUSTER_REQUIRE_TOKEN_FD=1`, set in CI).
fn require_token_fd() -> bool {
    std::env::var("MUSTER_REQUIRE_TOKEN_FD").as_deref() == Ok("1")
}

/// `python3`, or `None` (with a note) where there is none.
fn python() -> Option<&'static str> {
    let found = Command::new("python3")
        .args(["-I", "-c", "import socket; socket.recv_fds"])
        .status()
        .is_ok_and(|s| s.success());
    if !found {
        assert!(
            !require_token_fd(),
            "MUSTER_REQUIRE_TOKEN_FD=1 but no python3 3.9 or later was found"
        );
        eprintln!("skipped: no python3 3.9 or later");
    }
    found.then_some("python3")
}

/// The socket caller's script.
fn script() -> String {
    format!(
        "{}/tests/support/token_socket.py",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// The counts the script printed, by name.
fn counts(run: &Run, out: &str) -> std::collections::BTreeMap<String, String> {
    out.lines()
        .last()
        .unwrap_or_else(|| panic!("no counts: {run:?}"))
        .split_whitespace()
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// Runs the socket caller's script in `mode` with `args`, against `m`'s server.
fn socket_caller(m: &Muster, python: &str, mode: &[&str], args: &[&str]) -> (Run, String) {
    let script = script();
    let mut words = vec!["-I", script.as_str()];
    words.extend(mode);
    words.extend(args);
    let mut command = m.command_of(python, &words, &[("PATH", "/usr/bin:/bin")]);
    // The script prints its counts on standard output, which `Run` doesn't keep.
    let out = tempfile::NamedTempFile::new().unwrap();
    command.stdout(out.reopen().unwrap());
    let run = m.run_command_keeping_stdout(command, "");
    assert_eq!(run.code, Some(0), "token_socket.py failed:\n{}", run.stderr);
    let text = std::fs::read_to_string(out.path()).unwrap();
    (run, text)
}

#[test]
fn the_token_on_a_pipe_is_sent_for_every_holder_write() {
    let m = Muster::configured();
    for write in WRITES {
        let mut args = write.to_vec();
        args.extend(["--token-fd", "3"]);
        let run = with_fd3(&m, &args, &[], &format!("{TOKEN}\n"));
        assert!(run.ran(), "{args:?}: {run:?}");
        assert!(run.sent(TOKEN), "{args:?}: {run:?}");
        assert!(!run.stderr.contains(TOKEN), "{args:?}: {run:?}");
    }
}

#[test]
fn the_token_over_a_socket_is_sent_for_every_holder_write() {
    let Some(python) = python() else { return };
    let m = Muster::configured();
    for write in WRITES {
        let mut mode = vec!["call", env!("CARGO_BIN_EXE_muster"), TOKEN];
        mode.extend(write);
        let (run, out) = socket_caller(&m, python, &mode, &[]);
        let c = counts(&run, &out);
        assert_eq!(c["written"], "1", "{write:?}: {out} {run:?}");
        assert!(run.sent(TOKEN), "{write:?}: {out} {run:?}");
        assert!(!run.stderr.contains(TOKEN), "{write:?}: {run:?}");
    }
}

#[test]
fn a_descriptor_flag_wins_over_muster_token_and_muster_token_fd_is_no_more() {
    let m = Muster::configured();
    let run = with_fd3(
        &m,
        &["renew", "uwb-1", "--token-fd", "3"],
        &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", OTHER)],
        TOKEN,
    );
    assert!(run.sent(TOKEN) && !run.sent(OTHER), "{run:?}");

    // `MUSTER_TOKEN_FD` was dropped: it names no token, so `renew` has none.
    let run = with_fd3(
        &m,
        &["renew", "uwb-1"],
        &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN_FD", "3")],
        TOKEN,
    );
    assert!(!run.ran(), "{run:?}");
    assert_eq!(run.code, Some(1), "{run:?}");
}

#[test]
fn a_descriptor_that_gives_no_token_is_refused_before_anything_is_sent() {
    let m = Muster::configured();
    let env = [("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", OTHER)];
    let long = "a".repeat(300);
    for (fd3, says) in [
        ("", "descriptor 3 gave no token"),
        ("\n", "descriptor 3 gave no token"),
        (long.as_str(), "bytes before a newline"),
        ("not a token\n", "isn't a claim token"),
    ] {
        let run = with_fd3(&m, &["renew", "uwb-1", "--token-fd", "3"], &env, fd3);
        assert!(!run.ran(), "{fd3:?}: {run:?}");
        assert_eq!(run.code, Some(1), "{fd3:?}: {run:?}");
        assert!(run.stderr.contains(says), "{fd3:?}: {run:?}");
        // No fall back to `MUSTER_TOKEN`.
        assert!(!run.stderr.contains(OTHER), "{fd3:?}: {run:?}");
    }
}

#[test]
fn a_closed_standard_or_wrong_kind_of_descriptor_is_refused() {
    let m = Muster::configured();
    for flag in ["--token-fd", "--token-socket"] {
        let run = through_sh(
            &m,
            r#"exec "$0" "$@" 9<&-"#,
            &["close", "uwb-1", flag, "9"],
            &[],
            "",
        );
        assert!(!run.ran(), "{flag}: {run:?}");
        assert_eq!(run.code, Some(1), "{flag}: {run:?}");
        assert!(run.stderr.contains("descriptor 9 isn't open"), "{run:?}");

        for (fd, name) in [("0", "input"), ("1", "output"), ("2", "error")] {
            let run = m.run(&["renew", "uwb-1", flag, fd], &[]);
            assert!(!run.ran(), "{flag} {fd}: {run:?}");
            assert_eq!(run.code, Some(1), "{flag} {fd}: {run:?}");
            assert!(run.stderr.contains(&format!("standard {name}")), "{run:?}");
        }
        for bad in ["x", "-3"] {
            let run = m.run(&["renew", "uwb-1", flag, bad], &[]);
            assert_eq!(run.code, Some(1), "{flag} {bad}: {run:?}");
        }
    }
    // A closed `M` whose number the CLI's own socket pair then gets, the lowest free
    // ones: refused as not open, never sent over or closed.
    for (closed, fd) in [("3<&-", "3"), ("3<&- 4<&-", "4")] {
        let run = through_sh(
            &m,
            &format!(r#"exec "$0" "$@" {closed}"#),
            &["renew", "uwb-1", "--token-socket", fd],
            &[],
            "",
        );
        assert!(!run.ran(), "{fd}: {run:?}");
        assert_eq!(run.code, Some(1), "{fd}: {run:?}");
        assert!(
            run.stderr.contains(&format!("descriptor {fd} isn't open")),
            "{fd}: {run:?}"
        );
    }
    // A pipe is no socket to send the token's socket over.
    let run = with_fd3(&m, &["renew", "uwb-1", "--token-socket", "3"], &[], TOKEN);
    assert!(!run.ran(), "{run:?}");
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(
        run.stderr
            .contains("descriptor 3 can't be sent the token's socket"),
        "{run:?}"
    );
    // `--ready-fd` is gone.
    let run = m.run(
        &["renew", "uwb-1", "--token-fd", "3", "--ready-fd", "4"],
        &[],
    );
    assert_eq!(run.code, Some(1), "{run:?}");
}

/// A server that takes a connection and never answers, so the binary waits with the
/// token in its memory; `m`'s config points at it.
#[cfg(target_os = "linux")]
fn hang(m: &Muster) -> std::net::TcpListener {
    let hang = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::write(
        m.config_dir().join("config.toml"),
        format!(
            "server = \"http://{}\"\nmachine = \"mac\"\n",
            hang.local_addr().unwrap()
        ),
    )
    .unwrap();
    hang.set_nonblocking(true).unwrap();
    hang
}

/// Waits for the binary to connect to `hang`: by then it has read its token.
#[cfg(target_os = "linux")]
fn connected(hang: &std::net::TcpListener) -> std::net::TcpStream {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    loop {
        match hang.accept() {
            Ok((stream, _)) => return stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    start.elapsed() < Duration::from_secs(20),
                    "it never connected"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// Whether this test may open a dumpable child's memory: if not, a refusal below would be
/// the sandbox's doing, not the binary's, and the test is skipped unless
/// `MUSTER_REQUIRE_TOKEN_FD=1`.
#[cfg(target_os = "linux")]
fn may_open_a_childs_memory() -> bool {
    let mut control = Command::new("sleep").arg("30").spawn().unwrap();
    let opens = std::fs::File::open(format!("/proc/{}/mem", control.id()));
    control.kill().unwrap();
    control.wait().unwrap();
    if let Err(e) = &opens {
        assert!(
            !require_token_fd(),
            "MUSTER_REQUIRE_TOKEN_FD=1 but this sandbox lets no process open its child's memory ({e})"
        );
        eprintln!("skipped: this sandbox lets no process open its child's memory ({e})");
    }
    opens.is_ok()
}

/// Whether this sandbox lets a process stop a child at its exec (`ptrace`) and copy a
/// dumpable child's descriptors via `pidfd_getfd` and `/proc/<pid>/fd/N`: probed once up
/// front on a dumpable child of the test's own, so a broken attacker that copies nothing
/// fails rather than skipping.
#[cfg(target_os = "linux")]
fn may_copy_a_childs_descriptors(python: &str) -> bool {
    use std::sync::OnceLock;

    static PROBE: OnceLock<Result<(), String>> = OnceLock::new();
    let result = PROBE.get_or_init(|| {
        let out = Command::new(python)
            .args(["-I", &script(), "probe"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(
            out.status.success(),
            "descriptor-copy probe failed ({:?}):\nstdout: {stdout}\nstderr: {stderr}",
            out.status
        );
        let c: std::collections::BTreeMap<String, String> = stdout
            .lines()
            .last()
            .unwrap_or_else(|| panic!("descriptor-copy probe printed nothing: {stderr}"))
            .split_whitespace()
            .filter_map(|pair| pair.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        match c.get("ok").map(String::as_str) {
            Some("1") => Ok(()),
            Some("0") => Err(c
                .get("reason")
                .cloned()
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| panic!("probe returned ok=0 without reason: {stdout}"))),
            _ => panic!("unexpected probe output: {stdout}\nstderr: {stderr}"),
        }
    });
    if let Err(reason) = result {
        assert!(
            !require_token_fd(),
            "MUSTER_REQUIRE_TOKEN_FD=1 but this sandbox lets no process stop its child at its exec \
             and copy its descriptors ({reason})"
        );
        eprintln!(
            "skipped: this sandbox lets no process stop its child at its exec and copy its \
             descriptors ({reason})"
        );
        return false;
    }
    true
}

/// What another process of the same user (this test) sees of a running `muster` that has
/// read its token and waits on a server that never answers: its memory and environment
/// can't be opened, and its command line, which anyone may read, holds `flag` and not the
/// token.
///
/// Where `/proc` is mounted with `hidepid=invisible` or `ptraceable` (systemd's
/// `ProtectProc=invisible`, as in CI's second run of these tests), a process this one may
/// not trace, which a non-dumpable one is, has no folder there to be seen: that is the same
/// refusal, made stronger. Opening a file in it is refused with `NotFound` under `invisible`, and with
/// `PermissionDenied` under `ptraceable` (Linux's `proc_pid_permission` says `ENOENT` for
/// `invisible` alone); a visible folder's is `PermissionDenied`. A process that has exited
/// has no folder either, so `connection`, the binary's one to the server, must still be
/// open after the checks: it is closed when the binary exits.
#[cfg(target_os = "linux")]
fn assert_hidden(pid: u32, connection: &std::net::TcpStream, flag: &str) {
    use std::io::{ErrorKind, Read as _};

    let folder = format!("/proc/{pid}");
    let invisible = match std::fs::metadata(&folder) {
        Ok(_) => false,
        Err(e) if e.kind() == ErrorKind::NotFound => true,
        Err(e) => panic!("{flag} {folder}: {e}"),
    };
    for file in ["mem", "environ"] {
        let e = std::fs::File::open(format!("{folder}/{file}")).unwrap_err();
        let refused = e.kind() == ErrorKind::PermissionDenied
            || (invisible && e.kind() == ErrorKind::NotFound);
        assert!(refused, "{flag} {file}: {e}");
    }
    if !invisible {
        // Under `hidepid=noaccess` (`1`) the folder is there, but none of its files,
        // the command line too, is this process's to read unless it may trace the binary.
        match std::fs::read(format!("{folder}/cmdline")) {
            Ok(cmdline) => {
                let cmdline = String::from_utf8_lossy(&cmdline);
                assert!(cmdline.contains(flag), "{cmdline:?}");
                assert!(!cmdline.contains(TOKEN), "{cmdline:?}");
            }
            Err(e) if e.kind() == ErrorKind::PermissionDenied && proc_hidepid().is_some() => {}
            Err(e) => panic!("{flag} cmdline: {e}"),
        }
    }
    // Its request is read and dropped: then the end of the stream, not data, is what
    // a closed connection gives.
    connection.set_nonblocking(true).unwrap();
    let mut buffer = [0; 4096];
    loop {
        match (&*connection).read(&mut buffer) {
            Ok(0) => panic!("{flag}: the binary is gone, so its /proc folder proves nothing"),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(e) => panic!("{flag}: {e}"),
        }
    }
}

/// A running `muster renew --token-fd 3`, the token written before it started, once it
/// has read the token ([`assert_hidden`]).
#[cfg(target_os = "linux")]
#[test]
fn the_token_is_in_no_file_another_process_can_read() {
    use std::io::Write as _;
    use std::process::Stdio;

    if !may_open_a_childs_memory() {
        return;
    }
    let m = Muster::configured();
    let hang = hang(&m);
    let mut child = m
        .command_of(
            "/bin/sh",
            &[
                "-c",
                r#"exec "$0" "$@" 3<&0 0</dev/null"#,
                env!("CARGO_BIN_EXE_muster"),
                "renew",
                "uwb-1",
                "--token-fd",
                "3",
            ],
            &[],
        )
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(format!("{TOKEN}\n").as_bytes()).unwrap();
    drop(stdin);
    let connection = connected(&hang);
    assert_hidden(child.id(), &connection, "--token-fd");
    child.kill().unwrap();
    child.wait().unwrap();
}

/// As above for a running `muster renew --token-socket 3`, given its token by the
/// careful caller.
#[cfg(target_os = "linux")]
#[test]
fn the_token_over_a_socket_is_in_no_file_another_process_can_read() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::Stdio;

    let Some(python) = python() else { return };
    if !may_open_a_childs_memory() {
        return;
    }
    let m = Muster::configured();
    let hang = hang(&m);
    let script = script();
    let mut caller = m
        .command_of(
            python,
            &[
                "-I",
                &script,
                "hold",
                env!("CARGO_BIN_EXE_muster"),
                TOKEN,
                "renew",
                "uwb-1",
            ],
            &[("PATH", "/usr/bin:/bin")],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(caller.stdout.take().unwrap()).lines();
    let pid: u32 = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|l| l.strip_prefix("pid=").map(|p| p.parse().unwrap()))
        .expect("the caller wrote no token");
    let connection = connected(&hang);
    assert_hidden(pid, &connection, "--token-socket");
    // Answer and close so the binary exits at once instead of retrying for 5 s against
    // a closed port, and drain stderr so its error doesn't bleed into the test log.
    let _ = connection.set_nonblocking(false);
    let _ = (&connection)
        .write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
    drop(connection);
    drop(hang);
    let _ = caller.wait_with_output().unwrap();
}

/// `--token-socket` against an attacker of the same user, as #558's audit found one: it
/// copies every descriptor it can while the child is dumpable (`pidfd_getfd`,
/// `/proc/<pid>/fd/N`), keeps trying for as long as the child lives, takes whatever comes
/// over a socket it copied and sends the caller sockets of its own. The careful caller
/// refuses those by their peer's pid, and the token never reaches the attacker.
///
/// The attacker doesn't race the child to the window: the script has the kernel stop each
/// child at its exec, before its first instruction, and the child goes on only once the
/// attacker has taken its copies. `held` counts the trials in which the child was still
/// stopped then, so a trial that missed the window fails the test, however loaded the
/// machine is (#736).
#[cfg(target_os = "linux")]
#[test]
fn an_attacker_in_the_window_never_gets_the_token() {
    let Some(python) = python() else { return };
    if !may_copy_a_childs_descriptors(python) {
        return;
    }
    let m = Muster::configured();
    let trials = "20";
    let (run, out) = socket_caller(
        &m,
        python,
        &["race", env!("CARGO_BIN_EXE_muster"), TOKEN, trials],
        &["renew", "uwb-1"],
    );
    let c = counts(&run, &out);
    eprintln!("{out}");
    let stderr = &run.stderr;
    // The attack got in, every time: the child was stopped in the window while its
    // descriptors were copied, and a socket was sent over the copy of its own.
    assert_eq!(c["held"], trials, "{out}\nstderr: {stderr}");
    assert_ne!(c["window_copies"], "0", "{out}\nstderr: {stderr}");
    assert_eq!(c["forged_sent"], trials, "{out}\nstderr: {stderr}");
    assert_eq!(c["stolen"], "0", "{out}\nstderr: {stderr}");
    assert_eq!(c["stolen_sockets"], "0", "{out}\nstderr: {stderr}");
    // Every socket it sent was refused, and every call got its token.
    assert_eq!(c["refused"], c["forged_sent"], "{out}\nstderr: {stderr}");
    assert_eq!(c["written"], trials, "{out}\nstderr: {stderr}");
    assert_eq!(c["unwritten"], "0", "{out}\nstderr: {stderr}");
    // No socket or pipe was copied once the child went on: it opens them only once it
    // has hidden itself. (A file its loader or runtime opens read-only before that, a
    // shared library or its own maps, may be: `late_files`.)
    assert_eq!(c["late_copies"], "0", "{out}\nstderr: {stderr}");
    assert!(run.sent(TOKEN), "{out} {run:?}");
}

/// The control for the test above: the same attacker against a caller that writes the
/// token into the first socket it gets, without checking its peer, takes the token, every
/// time: its socket is sent before the child goes on, so it is the first to come. So the
/// attacker is able, and the peer check is what stops it.
#[cfg(target_os = "linux")]
#[test]
fn the_same_attacker_gets_the_token_from_a_caller_that_doesnt_check_its_peer() {
    let Some(python) = python() else { return };
    if !may_copy_a_childs_descriptors(python) {
        return;
    }
    let m = Muster::configured();
    let trials = "5";
    let (run, out) = socket_caller(
        &m,
        python,
        &["race-trusting", env!("CARGO_BIN_EXE_muster"), TOKEN, trials],
        &["renew", "uwb-1"],
    );
    let c = counts(&run, &out);
    eprintln!("{out}");
    let stderr = &run.stderr;
    assert_eq!(c["held"], trials, "{out}\nstderr: {stderr}");
    assert_eq!(c["stolen"], trials, "{out}\nstderr: {stderr}");
    assert_eq!(c["stolen_from_forged"], trials, "{out}\nstderr: {stderr}");
}

/// The state `/proc/<pid>/stat` gives (`T`: stopped by a signal; `Z`: ended, not yet
/// waited for), `None` if there is no such process.
#[cfg(target_os = "linux")]
fn state_of(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(") ")?.1.chars().next()
}

/// Sends the signal `name` to `pid`, through the shell's `kill`.
#[cfg(target_os = "linux")]
fn send_signal(name: &str, pid: u32) {
    let status = Command::new("/bin/sh")
        .args(["-c", r#"kill -s "$0" "$1""#, name, &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill -s {name} {pid}: {status}");
}

/// A socket caller killed while it holds a child leaves no stopped `muster` behind,
/// whichever signal ends it: on SIGTERM and SIGINT the script kills the child, and the
/// kernel does when the script goes (`PR_SET_PDEATHSIG`), which is all SIGKILL leaves.
#[cfg(target_os = "linux")]
#[test]
fn a_killed_caller_leaves_no_muster_stopped() {
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let Some(python) = python() else { return };
    if !may_copy_a_childs_descriptors(python) {
        return;
    }
    let m = Muster::configured();
    let script = script();
    for (name, number) in [("KILL", 9), ("TERM", 15), ("INT", 2)] {
        let mut caller = m
            .command_of(
                python,
                &[
                    "-I",
                    &script,
                    "stall",
                    env!("CARGO_BIN_EXE_muster"),
                    TOKEN,
                    "renew",
                    "uwb-1",
                ],
                &[("PATH", "/usr/bin:/bin")],
            )
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid: u32 = BufReader::new(caller.stdout.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .find_map(|l| l.strip_prefix("pid=").map(|p| p.parse().unwrap()))
            .expect("the caller held no child");
        assert_eq!(state_of(pid), Some('T'), "SIG{name}: the child isn't held");
        send_signal(name, caller.id());
        assert_eq!(caller.wait().unwrap().signal(), Some(number), "SIG{name}");

        let start = Instant::now();
        while !matches!(state_of(pid), None | Some('Z' | 'X')) {
            if start.elapsed() > Duration::from_secs(10) {
                let state = state_of(pid);
                send_signal("KILL", pid);
                panic!("SIG{name}: the held muster ({pid}) is still there, in state {state:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// What the test's server answers a claim with: `uwb-1` claimed, with [`TOKEN`].
fn claim_answer() -> String {
    serde_json::json!({
        "task": "uwb-1",
        "token": TOKEN,
        "epoch": 1,
        "lease_until": "2026-11-24T00:15:00Z",
        "lease": "15m",
        "mode": "fresh",
        "repeat": "new",
    })
    .to_string()
}

/// Whether `request` is a claim, of `uwb-1` or of the top ready task.
fn is_claim(request: &str) -> bool {
    let line = request.lines().next().unwrap_or_default();
    line.contains("/tasks/uwb-1/claim ") || line.contains("/claims ")
}

/// A binary whose server answers a claim with [`TOKEN`], after `before` returns, and a
/// release of `uwb-1` with the task released.
fn claiming(before: impl Fn() + Send + Sync + 'static) -> Muster {
    Muster::answering(std::sync::Arc::new(move |request: &str| {
        let line = request.lines().next().unwrap_or_default();
        if is_claim(request) {
            before();
            Some((200, claim_answer()))
        } else if line.contains("/tasks/uwb-1/release ") {
            Some((
                200,
                include_str!("../../../tests/golden/release.json").to_owned(),
            ))
        } else {
            None
        }
    }))
}

/// Runs `muster args --token-socket 3` through the claim caller's script in `mode`
/// (`claim` or `claim-drop`): the run, the script's counts, and the binary's standard
/// output. `out` is where that output is written.
fn claim_over_socket(
    m: &Muster,
    python: &str,
    mode: &str,
    out: &std::path::Path,
    args: &[&str],
) -> (Run, std::collections::BTreeMap<String, String>, String) {
    let out_path = out.to_str().unwrap();
    let words = [mode, env!("CARGO_BIN_EXE_muster"), TOKEN, out_path];
    let (run, text) = socket_caller(m, python, &words, args);
    let c = counts(&run, &text);
    let printed = std::fs::read_to_string(out).unwrap_or_default();
    (run, c, printed)
}

#[test]
fn a_claims_token_goes_over_the_socket_and_never_to_standard_output() {
    let Some(python) = python() else { return };
    let m = claiming(|| {});
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    for args in [
        &["--json", "claim", "uwb-1"][..],
        &["claim", "uwb-1"],
        &["--json", "--project", "uwb", "claim"],
    ] {
        let (run, c, printed) = claim_over_socket(&m, python, "claim", &out, args);
        assert_eq!(c["exit"], "0", "{args:?}: {c:?} {run:?}");
        assert_eq!(c["got"], "1", "{args:?}: {c:?} {run:?}");
        assert_eq!(c["stdout_token"], "0", "{args:?}: {printed}");
        assert!(!printed.contains(TOKEN), "{args:?}: {printed}");
        assert!(!run.stderr.contains(TOKEN), "{args:?}: {run:?}");
        if args[0] == "--json" {
            let shown: serde_json::Value = serde_json::from_str(&printed).unwrap();
            assert_eq!(shown["token"], "<on socket>", "{printed}");
            assert_eq!(shown["task"], "uwb-1", "{printed}");
        } else {
            assert!(printed.contains("\ntoken: <on socket>\n"), "{printed}");
        }
    }
}

/// The caller takes the socket and closes it before the claim's answer comes: the
/// token can't be delivered, so the claim is released, with the token, and the command
/// fails without printing it.
#[test]
fn a_claims_token_the_caller_drops_is_released_not_printed() {
    let Some(python) = python() else { return };
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let dropped = dir.path().join("out.dropped");
    let m = claiming(move || {
        let start = std::time::Instant::now();
        while !dropped.exists() && start.elapsed() < std::time::Duration::from_secs(20) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    });
    let (run, c, printed) = claim_over_socket(
        &m,
        python,
        "claim-drop",
        &out,
        &["--json", "claim", "uwb-1"],
    );
    assert_eq!(c["exit"], "1", "{c:?} {run:?}");
    assert_eq!(c["stdout_token"], "0", "{printed}");
    assert_eq!(printed, "");
    assert!(run.stderr.contains("so the claim was released"), "{run:?}");
    assert!(!run.stderr.contains(TOKEN), "{run:?}");
    let release = run
        .requests
        .iter()
        .find(|r| r.contains("/tasks/uwb-1/release "))
        .unwrap_or_else(|| panic!("no release: {run:?}"));
    assert!(release.contains(TOKEN), "{release}");
}

#[test]
fn a_claim_with_a_socket_it_cant_use_is_refused_before_anything_is_claimed() {
    let m = claiming(|| {});
    let run = through_sh(
        &m,
        r#"exec "$0" "$@" 9<&-"#,
        &["claim", "uwb-1", "--token-socket", "9"],
        &[],
        "",
    );
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(run.stderr.contains("descriptor 9 isn't open"), "{run:?}");
    assert!(run.requests.is_empty(), "{run:?}");
    for (fd, name) in [("0", "input"), ("1", "output"), ("2", "error")] {
        let run = m.run(&["claim", "uwb-1", "--token-socket", fd], &[]);
        assert_eq!(run.code, Some(1), "{fd}: {run:?}");
        assert!(run.stderr.contains(&format!("standard {name}")), "{run:?}");
        assert!(run.requests.is_empty(), "{run:?}");
    }
    let run = with_fd3(&m, &["claim", "uwb-1", "--token-socket", "3"], &[], "");
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(
        run.stderr
            .contains("descriptor 3 can't be sent the token's socket"),
        "{run:?}"
    );
    assert!(run.requests.is_empty(), "{run:?}");
}

/// Whether this process's `/proc` is mounted with `hidepid` set to hide a process it
/// may not trace (`invisible` or `2`, or `ptraceable` or `4`, which hides the same
/// ones): there, such a process has no folder to be seen. Opening a file in it is
/// refused with `NotFound` under `invisible`, and with `PermissionDenied` under
/// `ptraceable` (Linux's `proc_pid_permission` says `ENOENT` for `invisible` alone).
#[cfg(target_os = "linux")]
fn proc_hides_processes() -> bool {
    proc_hidepid()
        .is_some_and(|mode| matches!(mode.as_str(), "invisible" | "2" | "ptraceable" | "4"))
}

/// The `hidepid` mode this process's `/proc` is mounted with, `None` if it has none
/// (`off`, `0`): `noaccess` (`1`), `invisible` (`2`) or `ptraceable` (`4`).
#[cfg(target_os = "linux")]
fn proc_hidepid() -> Option<String> {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    // `ID PARENT MAJOR:MINOR ROOT POINT OPTIONS [OPTIONAL...] - TYPE SOURCE SUPER`: the
    // last mount on `/proc` is the one seen.
    mountinfo
        .lines()
        .filter_map(|line| {
            let (mount, filesystem) = line.split_once(" - ")?;
            let point = mount.split(' ').nth(4)?;
            let mut filesystem = filesystem.split(' ');
            let kind = filesystem.next()?;
            let options = filesystem.nth(1)?;
            (point == "/proc" && kind == "proc").then_some(options.to_owned())
        })
        .next_back()?
        .split(',')
        .find_map(|o| o.strip_prefix("hidepid="))
        .filter(|mode| !matches!(*mode, "off" | "0"))
        .map(str::to_owned)
}

/// The claim's connection, which brings the token, is opened by a process that has
/// already hidden itself: when the server has the claim's request, and before it
/// answers, the binary's memory can't be opened (or, under hidepid, its /proc folder
/// isn't there), and the binary then gets that answer, so it was alive when looked at.
#[cfg(target_os = "linux")]
#[test]
fn a_claim_is_made_by_a_process_already_hidden() {
    use std::io::{BufRead as _, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc::channel;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let Some(python) = python() else { return };
    if !may_open_a_childs_memory() {
        return;
    }
    let (arrived, has_arrived) = channel::<()>();
    let (go, wait_for_go) = channel::<()>();
    let (arrived, wait_for_go) = (Mutex::new(arrived), Mutex::new(wait_for_go));
    // How the server's hold on the claim's answer ended, once it has: `true` if by `go`.
    let held = Arc::new(Mutex::new(None::<bool>));
    let m = claiming({
        let held = Arc::clone(&held);
        move || {
            arrived.lock().unwrap().send(()).unwrap();
            let went = wait_for_go
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(20));
            *held.lock().unwrap() = Some(went.is_ok());
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let script = script();
    let mut caller = m
        .command_of(
            python,
            &[
                "-I",
                &script,
                "claim",
                env!("CARGO_BIN_EXE_muster"),
                TOKEN,
                out.to_str().unwrap(),
                "--json",
                "claim",
                "uwb-1",
            ],
            &[("PATH", "/usr/bin:/bin")],
        )
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(caller.stdout.take().unwrap()).lines();
    let pid: u32 = lines
        .by_ref()
        .map_while(Result::ok)
        .find_map(|l| l.strip_prefix("pid=").map(|p| p.parse().unwrap()))
        .expect("the caller started no child");
    has_arrived
        .recv_timeout(Duration::from_secs(20))
        .expect("no claim came");
    // The binary waits for the answer, holding the connection it made. Where /proc
    // is mounted hidepid (ProtectProc=invisible, as on CI's runners), a process this
    // one may not trace has no folder at all: the same refusal, made stronger. Anywhere
    // else a missing folder is a binary already gone, which proves nothing.
    let folder = format!("/proc/{pid}");
    let invisible = match std::fs::metadata(&folder) {
        Ok(_) => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && proc_hides_processes() => true,
        Err(e) => panic!("{folder}: {e}: the binary is gone, so this proves nothing"),
    };
    let mem = std::fs::File::open(format!("{folder}/mem"));
    // That it was still there when looked at: the server hadn't answered it yet, and
    // it gets that answer below (`got=1`), so it was alive, and its pid its own.
    assert_eq!(
        *held.lock().unwrap(),
        None,
        "the claim was answered before the binary was looked at"
    );
    go.send(()).unwrap();
    let rest: Vec<String> = lines.map_while(Result::ok).collect();
    caller.wait().unwrap();
    assert_eq!(
        *held.lock().unwrap(),
        Some(true),
        "the server's hold on the answer ended without `go`"
    );
    let e = mem.expect_err("the claim's connection was made while the binary was dumpable");
    // Either refusal is the one tested, that the binary can't be traced: a hidden
    // folder's file is `NotFound` under `hidepid=invisible`, `PermissionDenied` under
    // `ptraceable` ([`proc_hides_processes`]); a visible one's is `PermissionDenied`.
    let refused = e.kind() == std::io::ErrorKind::PermissionDenied
        || (invisible && e.kind() == std::io::ErrorKind::NotFound);
    assert!(refused, "{e}");
    let last = rest.last().cloned().unwrap_or_default();
    assert!(
        last.contains("got=1") && last.contains("exit=0"),
        "{rest:?}"
    );
}

/// `claim --token-socket` against the attacker of
/// [`an_attacker_in_the_window_never_gets_the_token`], which here also reads standard
/// output's pipe through every copy it took of it: it gets everything the claim prints,
/// and never the token.
#[cfg(target_os = "linux")]
#[test]
fn an_attacker_in_the_window_never_gets_a_claims_token() {
    let Some(python) = python() else { return };
    if !may_copy_a_childs_descriptors(python) {
        return;
    }
    let m = claiming(|| {});
    let trials = "20";
    let (run, out) = socket_caller(
        &m,
        python,
        &["race-claim", env!("CARGO_BIN_EXE_muster"), TOKEN, trials],
        &["--json", "claim", "uwb-1"],
    );
    let c = counts(&run, &out);
    eprintln!("{out}");
    let stderr = &run.stderr;
    assert_eq!(c["held"], trials, "{out}\nstderr: {stderr}");
    assert_ne!(c["window_copies"], "0", "{out}\nstderr: {stderr}");
    assert_eq!(c["forged_sent"], trials, "{out}\nstderr: {stderr}");
    assert_eq!(c["stolen"], "0", "{out}\nstderr: {stderr}");
    assert_eq!(c["stolen_sockets"], "0", "{out}\nstderr: {stderr}");
    assert_eq!(c["refused"], c["forged_sent"], "{out}\nstderr: {stderr}");
    assert_eq!(c["got"], trials, "{out}\nstderr: {stderr}");
    assert_eq!(c["stdout_token"], "0", "{out}\nstderr: {stderr}");
    // Neither the claim's connection (on `M`'s old number, 3) nor its socket was
    // copied: both are made once the child has hidden itself, and the attacker tries
    // every number on every pass, knowing a copy by its file.
    assert_eq!(c["late_copies"], "0", "{out}\nstderr: {stderr}");
    assert_eq!(c["exits"], "0", "{out}\nstderr: {stderr}");
}

/// The control for the test above: the same attacker takes the token of a plain
/// `claim`, which prints it on standard output. So the attacker is able, and keeping the
/// token off standard output is what stops it.
#[cfg(target_os = "linux")]
#[test]
fn the_same_attacker_reads_a_plain_claims_token_off_standard_output() {
    let Some(python) = python() else { return };
    if !may_copy_a_childs_descriptors(python) {
        return;
    }
    let m = claiming(|| {});
    let trials = "5";
    let (run, out) = socket_caller(
        &m,
        python,
        &[
            "race-claim-stdout",
            env!("CARGO_BIN_EXE_muster"),
            TOKEN,
            trials,
        ],
        &["--json", "claim", "uwb-1"],
    );
    let c = counts(&run, &out);
    eprintln!("{out}");
    let stderr = &run.stderr;
    assert_eq!(c["held"], trials, "{out}\nstderr: {stderr}");
    assert_eq!(c["exits"], "0", "{out}\nstderr: {stderr}");
    assert_eq!(c["stolen"], trials, "{out}\nstderr: {stderr}");
    // Require the standard-output pipe path specifically: the plain child is dumpable,
    // so the attacker can occasionally steal the token off the TCP answer too, which
    // must not let this control pass if pipe reading is broken.
    assert_eq!(c["stolen_from_stdout"], trials, "{out}\nstderr: {stderr}");
}
