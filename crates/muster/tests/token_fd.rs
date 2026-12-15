//! `--token-fd` and `MUSTER_TOKEN_FD` as a caller sees them: the real binary, its token on
//! an inherited descriptor, against a server that records every request (`support`).
//!
//! A descriptor is handed down by `sh`, as `exec muster ... 3<&0`: the test writes the
//! token to the shell's standard input, which becomes the binary's descriptor 3, and the
//! binary's own standard input is `/dev/null`.
//!
//! On Linux, `the_token_is_in_no_file_another_process_can_read` checks what another
//! process of the same user can see of a running `muster renew --token-fd 3`.

mod support;

use support::{Muster, Run};

const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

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

#[test]
fn the_token_on_a_pipe_is_sent_for_every_holder_write() {
    let m = Muster::configured();
    for args in [
        &["renew", "uwb-1", "--token-fd", "3"][..],
        &["release", "uwb-1", "--token-fd", "3"],
        &["close", "uwb-1", "--token-fd", "3"],
        &[
            "block",
            "uwb-1",
            "--on",
            "person",
            "--reason",
            "r",
            "--token-fd",
            "3",
        ],
    ] {
        let run = with_fd3(&m, args, &[], &format!("{TOKEN}\n"));
        assert!(run.ran(), "{args:?}: {run:?}");
        assert!(run.sent(TOKEN), "{args:?}: {run:?}");
        assert!(!run.stderr.contains(TOKEN), "{args:?}: {run:?}");
    }
}

#[test]
fn muster_token_fd_is_read_for_muster_task_and_refused_beside_muster_token() {
    let m = Muster::configured();
    let run = with_fd3(
        &m,
        &["renew", "uwb-1"],
        &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN_FD", "3")],
        TOKEN,
    );
    assert!(run.ran() && run.sent(TOKEN), "{run:?}");

    let run = with_fd3(
        &m,
        &["renew", "uwb-1"],
        &[
            ("MUSTER_TASK", "uwb-1"),
            ("MUSTER_TOKEN_FD", "3"),
            ("MUSTER_TOKEN", OTHER),
        ],
        TOKEN,
    );
    assert!(!run.ran(), "{run:?}");
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(run.stderr.contains("both set"), "{run:?}");
    assert!(
        !run.stderr.contains(TOKEN) && !run.stderr.contains(OTHER),
        "{run:?}"
    );

    // An explicit `--token-fd` wins over `MUSTER_TOKEN`.
    let run = with_fd3(
        &m,
        &["renew", "uwb-1", "--token-fd", "3"],
        &[("MUSTER_TASK", "uwb-1"), ("MUSTER_TOKEN", OTHER)],
        TOKEN,
    );
    assert!(run.sent(TOKEN) && !run.sent(OTHER), "{run:?}");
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
fn a_closed_or_standard_descriptor_is_refused() {
    let m = Muster::configured();
    let run = through_sh(
        &m,
        r#"exec "$0" "$@" 9<&-"#,
        &["close", "uwb-1", "--token-fd", "9"],
        &[],
        "",
    );
    assert!(!run.ran(), "{run:?}");
    assert_eq!(run.code, Some(1), "{run:?}");
    assert!(run.stderr.contains("descriptor 9 isn't open"), "{run:?}");

    for (fd, name) in [("0", "input"), ("1", "output"), ("2", "error")] {
        let run = m.run(&["renew", "uwb-1", "--token-fd", fd], &[]);
        assert!(!run.ran(), "{fd}: {run:?}");
        assert_eq!(run.code, Some(1), "{fd}: {run:?}");
        assert!(run.stderr.contains(&format!("standard {name}")), "{run:?}");
    }
    for bad in ["x", "-3"] {
        let run = m.run(&["renew", "uwb-1", "--token-fd", bad], &[]);
        assert_eq!(run.code, Some(1), "{bad}: {run:?}");
    }
}

#[test]
fn ready_fd_gets_a_newline_and_needs_token_fd() {
    let m = Muster::configured();
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let run = through_sh(
        &m,
        r#"exec "$0" "$@" 3<&0 0</dev/null 4>"$READY""#,
        &["renew", "uwb-1", "--token-fd", "3", "--ready-fd", "4"],
        &[("READY", ready.to_str().unwrap())],
        TOKEN,
    );
    assert!(run.sent(TOKEN), "{run:?}");
    assert_eq!(std::fs::read(&ready).unwrap(), b"\n");

    let run = m.run(
        &["renew", "uwb-1", "--token", TOKEN, "--ready-fd", "4"],
        &[],
    );
    assert!(!run.ran(), "{run:?}");
    assert_eq!(run.code, Some(1), "{run:?}");
}

/// A running `muster renew --token-fd 3 --ready-fd 4`, as a careful caller starts it:
/// the token is written only once the binary says it is ready. While it waits for the
/// token, and once it has read it and waits on a server that never answers, another
/// process of the same user (this test) can't open its memory, its descriptor 3 or its
/// environment, and its command line doesn't hold the token.
#[cfg(target_os = "linux")]
#[test]
fn the_token_is_in_no_file_another_process_can_read() {
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::net::TcpListener;
    use std::process::Command;
    use std::time::{Duration, Instant};

    let opens = |path: &str| std::fs::File::open(path).map(drop);

    // The control: this test may open a dumpable child's memory, so a refusal below is
    // the binary's doing, not the sandbox's.
    let mut control = Command::new("sleep").arg("30").spawn().unwrap();
    let control_opens = opens(&format!("/proc/{}/mem", control.id()));
    control.kill().unwrap();
    control.wait().unwrap();
    if let Err(e) = control_opens {
        eprintln!("skipped: this sandbox lets no process open its child's memory ({e})");
        return;
    }

    let m = Muster::configured();
    // A server that takes the connection and never answers, so the binary waits with the
    // token in its memory.
    let hang = TcpListener::bind("127.0.0.1:0").unwrap();
    std::fs::write(
        m.config_dir().join("config.toml"),
        format!(
            "server = \"http://{}\"\nmachine = \"mac\"\n",
            hang.local_addr().unwrap()
        ),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (token_fifo, ready_fifo) = (dir.path().join("token"), dir.path().join("ready"));
    for fifo in [&token_fifo, &ready_fifo] {
        assert!(Command::new("mkfifo").arg(fifo).status().unwrap().success());
    }
    let mut child = m
        .command_of(
            "/bin/sh",
            &[
                "-c",
                r#"exec "$0" "$@" 3<"$TOKEN_FIFO" 4>"$READY_FIFO""#,
                env!("CARGO_BIN_EXE_muster"),
                "renew",
                "uwb-1",
                "--token-fd",
                "3",
                "--ready-fd",
                "4",
            ],
            &[
                ("TOKEN_FIFO", token_fifo.to_str().unwrap()),
                ("READY_FIFO", ready_fifo.to_str().unwrap()),
            ],
        )
        .spawn()
        .unwrap();
    let pid = child.id();
    // The shell opens the token's FIFO, then the readiness one, as this does.
    let mut token = std::fs::OpenOptions::new()
        .write(true)
        .open(&token_fifo)
        .unwrap();
    let mut ready = std::fs::File::open(&ready_fifo).unwrap();
    let mut said = Vec::new();
    ready.read_to_end(&mut said).unwrap();
    assert_eq!(said, b"\n");

    // Ready, and waiting for the token: nothing of it can be opened.
    for file in ["mem", "fd/3", "environ"] {
        let e = opens(&format!("/proc/{pid}/{file}")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{file}: {e}");
    }

    token.write_all(format!("{TOKEN}\n").as_bytes()).unwrap();
    drop(token);
    hang.set_nonblocking(true).unwrap();
    let start = Instant::now();
    let _connection = loop {
        match hang.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                assert!(
                    start.elapsed() < Duration::from_secs(20),
                    "it never connected"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("{e}"),
        }
    };

    // The token read and the request on its way: still nothing to open, and the command
    // line, which anyone may read, doesn't hold it.
    for file in ["mem", "environ"] {
        let e = opens(&format!("/proc/{pid}/{file}")).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::PermissionDenied, "{file}: {e}");
    }
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    assert!(
        String::from_utf8_lossy(&cmdline).contains("--token-fd"),
        "{cmdline:?}"
    );
    assert!(
        !String::from_utf8_lossy(&cmdline).contains(TOKEN),
        "{cmdline:?}"
    );
    // Its descriptor 3 was closed once read.
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}/fd/3")).exists() || {
            opens(&format!("/proc/{pid}/fd/3")).is_err()
        }
    );

    child.kill().unwrap();
    child.wait().unwrap();
}
