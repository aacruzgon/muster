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

mod support;

use std::process::Command;

use support::{Muster, Run};

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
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

/// `python3`, or `None` (with a note) where there is none.
fn python() -> Option<&'static str> {
    let found = Command::new("python3")
        .args(["-I", "-c", "import socket; socket.recv_fds"])
        .status()
        .is_ok_and(|s| s.success());
    if !found {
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
/// the sandbox's doing, not the binary's, and the test is skipped.
#[cfg(target_os = "linux")]
fn may_open_a_childs_memory() -> bool {
    let mut control = Command::new("sleep").arg("30").spawn().unwrap();
    let opens = std::fs::File::open(format!("/proc/{}/mem", control.id()));
    control.kill().unwrap();
    control.wait().unwrap();
    if let Err(e) = &opens {
        eprintln!("skipped: this sandbox lets no process open its child's memory ({e})");
    }
    opens.is_ok()
}

/// What another process of the same user (this test) sees of a running `muster` that has
/// read its token and waits on a server that never answers: its memory and environment
/// can't be opened, and its command line, which anyone may read, holds `flag` and not the
/// token.
///
/// Where `/proc` is mounted with `hidepid=invisible` (systemd's `ProtectProc=invisible`,
/// as on the CI runners), a process this one may not trace, which a non-dumpable one is,
/// has no folder there at all: that is the same refusal, made stronger. A process that has
/// exited has none either, so `connection`, the binary's one to the server, must still be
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
        let refused = if invisible {
            ErrorKind::NotFound
        } else {
            ErrorKind::PermissionDenied
        };
        assert_eq!(e.kind(), refused, "{flag} {file}: {e}");
    }
    if !invisible {
        let cmdline = std::fs::read(format!("{folder}/cmdline")).unwrap();
        let cmdline = String::from_utf8_lossy(&cmdline);
        assert!(cmdline.contains(flag), "{cmdline:?}");
        assert!(!cmdline.contains(TOKEN), "{cmdline:?}");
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
    use std::io::{BufRead as _, BufReader};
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
    // No answer, ever: closing the connection ends the binary (it can't reach the
    // server), and then the caller, which waits for it.
    drop(connection);
    drop(hang);
    caller.wait().unwrap();
}

/// `--token-socket` against an attacker of the same user, as #558's audit found one: it
/// stops each child right after its exec, copies every descriptor it can while the
/// child is dumpable (`pidfd_getfd`, `/proc/<pid>/fd/N`), keeps trying for as long as the
/// child lives, takes whatever comes over a socket it copied and sends the caller sockets
/// of its own. The careful caller refuses those by their peer's pid, and the token never
/// reaches the attacker.
#[cfg(target_os = "linux")]
#[test]
fn an_attacker_in_the_window_never_gets_the_token() {
    let Some(python) = python() else { return };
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
    if c["window_copies"] == "0" {
        eprintln!("skipped: this sandbox lets no process copy its child's descriptors");
        return;
    }
    // The attack got in: it held a copy of the child's socket from the window.
    assert_eq!(c["stolen"], "0", "{out}");
    assert_eq!(c["stolen_sockets"], "0", "{out}");
    // Every socket it sent was refused, and every call got its token.
    assert_eq!(c["refused"], c["forged_sent"], "{out}");
    assert_eq!(c["written"], trials, "{out}");
    assert_eq!(c["unwritten"], "0", "{out}");
    // No socket or pipe was copied once the child went on: it opens them only once it
    // has hidden itself. (A file its loader or runtime opens read-only before that, a
    // shared library or its own maps, may be: `late_files`.)
    assert_eq!(c["late_copies"], "0", "{out}");
    assert!(run.sent(TOKEN), "{out} {run:?}");
}

/// The control for the test above: the same attacker against a caller that writes the
/// token into the first socket it gets, without checking its peer, takes the token. So
/// the attacker is able, and the peer check is what stops it.
#[cfg(target_os = "linux")]
#[test]
fn the_same_attacker_gets_the_token_from_a_caller_that_doesnt_check_its_peer() {
    let Some(python) = python() else { return };
    let m = Muster::configured();
    let (run, out) = socket_caller(
        &m,
        python,
        &["race-trusting", env!("CARGO_BIN_EXE_muster"), TOKEN, "5"],
        &["renew", "uwb-1"],
    );
    let c = counts(&run, &out);
    eprintln!("{out}");
    if c["window_copies"] == "0" {
        eprintln!("skipped: this sandbox lets no process copy its child's descriptors");
        return;
    }
    assert_ne!(c["stolen"], "0", "{out}");
}
