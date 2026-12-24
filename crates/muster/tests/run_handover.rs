//! `muster run` across a deploy that raises the oldest CLI the server supports
//! (docs/cli-and-api.md, "muster run"): the server refuses every request of the running
//! process, which then makes them through the `muster` installed where its program was.
//!
//! The server here answers the claim, and the read of the task that `--close-on-success`
//! makes before the command starts, and refuses everything after them, as one deployed just
//! then would. The command the run starts does the deploy's part: it puts a stand-in where
//! the running `muster` is, which keeps what it is asked and answers as told.

#[expect(
    dead_code,
    reason = "these tests use a part of the other tests' harness"
)]
mod support;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use clap::Parser as _;
use muster::cli::Cli;
use muster_api::{API_VERSION, HEADER_API_VERSION, HEADER_MIN_CLI_VERSION, Problem};
use muster_core::ExitCode;
use support::{Muster, set_mode};

const TOKEN: &str = "abababababababababababababababababababababababababababababababab";

/// The newer `muster`. Each call's arguments, standard input and token go to `calls/<n>.*`;
/// `answers/<command>` is what it prints for that command, and `refusals/<command>` the
/// problem it fails with instead, exiting with `refusals/<command>.code`.
const INSTALLED: &str = r#"#!/bin/sh
here=$(dirname "$0")
n=$(ls "$here/calls" | grep -c args)
printf '%s\n' "$@" > "$here/calls/$n.args"
cat > "$here/calls/$n.input"
printf '%s %s %s %s' "$MUSTER_TASK" "$MUSTER_TOKEN" "$MUSTER_LAUNCHER" "$MUSTER_RUN" > "$here/calls/$n.env"
command=$4
if [ -f "$here/refusals/$command" ]; then
    cat "$here/refusals/$command" >&2
    exit "$(cat "$here/refusals/$command.code")"
fi
[ -f "$here/answers/$command" ] && cat "$here/answers/$command"
exit 0
"#;

/// A home whose config names a server that hands out one claim and then refuses this CLI,
/// and a copy of the binary where a deploy would replace it.
struct Deploy {
    home: Muster,
    bin: tempfile::TempDir,
}

/// One call of the newer `muster`.
#[derive(Debug)]
struct Call {
    arguments: Vec<String>,
    input: String,
    environment: String,
}

impl Deploy {
    /// A deploy whose server shows the task as `muster show` does in its golden.
    fn new() -> Self {
        Self::showing(include_str!("../../../tests/golden/show.json").to_owned())
    }

    /// A deploy whose server shows the task, before the deploy, as `task`.
    fn showing(task: String) -> Self {
        let home = Muster::configured();
        std::fs::write(
            home.config_dir().join("config.toml"),
            format!("server = \"{}\"\nmachine = \"mac\"\n", serve(task)),
        )
        .unwrap();
        let bin = tempfile::tempdir().unwrap();
        for directory in ["calls", "answers", "refusals"] {
            std::fs::create_dir(bin.path().join(directory)).unwrap();
        }
        let deploy = Self { home, bin };
        // Copied by `cp`, so this process never holds a file it is about to run open for
        // writing, which another test's fork would inherit ("Text file busy").
        deploy.copy(Path::new(env!("CARGO_BIN_EXE_muster")), "muster");
        std::fs::write(deploy.path("newer.sh"), INSTALLED).unwrap();
        deploy.copy(&deploy.path("newer.sh"), "newer");
        set_mode(&deploy.path("newer"), 0o755);
        deploy
    }

    fn path(&self, name: &str) -> PathBuf {
        self.bin.path().join(name)
    }

    fn copy(&self, from: &Path, name: &str) {
        let status = Command::new("cp")
            .arg(from)
            .arg(self.path(name))
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// `muster run` of a command that deploys and then does `then`.
    fn run(&self, flags: &[&str], then: &str) -> Output {
        let script = format!("mv \"$1/newer\" \"$1/muster\"\n{then}");
        let program = self.path("muster");
        let bin = self.bin.path().to_str().unwrap();
        let mut arguments = vec!["--agent", "build-1", "run", "--task", "uwb-1"];
        arguments.extend(flags);
        arguments.extend(["--", "sh", "-c", &script, "sh", bin]);
        let mut command = self.home.command_of(
            program.to_str().unwrap(),
            &arguments,
            &[("PATH", "/usr/bin:/bin")],
        );
        command.output().unwrap()
    }

    /// What the newer `muster` was asked, in order.
    fn calls(&self) -> Vec<Call> {
        (0..)
            .map_while(|n| {
                let read = |kind: &str| {
                    std::fs::read_to_string(self.path(&format!("calls/{n}.{kind}"))).ok()
                };
                Some(Call {
                    arguments: read("args")?.lines().map(str::to_owned).collect(),
                    input: read("input")?,
                    environment: read("env")?,
                })
            })
            .collect()
    }
}

/// Every command line the run gave the newer `muster` is one this CLI takes, so a newer
/// one, which only adds to it, takes them too.
fn assert_parses(calls: &[Call]) {
    for call in calls {
        let line = std::iter::once("muster").chain(call.arguments.iter().map(String::as_str));
        if let Err(e) = Cli::try_parse_from(line) {
            panic!("{:?}: {e}", call.arguments);
        }
        assert!(
            !call.arguments.iter().any(|a| a.contains(TOKEN)),
            "{call:?}"
        );
        assert!(
            call.environment
                .starts_with(&format!("uwb-1 {TOKEN} muster-run ")),
            "{call:?}"
        );
    }
}

/// The commands called, such as `block`.
fn commands(calls: &[Call]) -> Vec<&str> {
    calls.iter().map(|c| c.arguments[3].as_str()).collect()
}

#[test]
fn a_block_and_its_report_note_go_through_the_newer_muster() {
    let deploy = Deploy::new();
    let out = deploy.run(
        &["--block-on", "3"],
        "printf 'need a key\\nfor the deploy\\n' > \"$MUSTER_REPORT\"\nexit 3",
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{said}");
    assert!(!said.contains("wasn't recorded"), "{said}");
    assert!(
        said.contains("the server needs CLI 9.9.9 or newer"),
        "{said}"
    );

    let calls = deploy.calls();
    assert_parses(&calls);
    assert_eq!(commands(&calls), ["block", "note"], "{said}");
    assert_eq!(
        calls[0].arguments[4..],
        ["uwb-1", "--on", "person", "--reason=need a key"]
    );
    assert_eq!(
        calls[1].arguments[4..],
        ["uwb-1", "--kind", "report", "--body", "-"]
    );
    assert_eq!(calls[1].input, "need a key\nfor the deploy\n");
}

#[test]
fn a_close_goes_through_the_newer_muster_and_the_report_counts_as_recorded() {
    let deploy = Deploy::new();
    let out = deploy.run(
        &["--close-on-success"],
        "echo 'all done' > \"$MUSTER_REPORT\"",
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(!said.contains("wasn't recorded"), "{said}");
    assert!(said.contains("closed uwb-1"), "{said}");

    let calls = deploy.calls();
    assert_parses(&calls);
    assert_eq!(commands(&calls), ["close"], "{said}");
    assert_eq!(
        calls[0].arguments[4..],
        ["uwb-1", "--outcome", "done", "--report", "-"]
    );
    assert_eq!(calls[0].input, "all done\n");
}

#[test]
fn a_command_that_closed_its_own_task_still_exits_0() {
    let deploy = Deploy::new();
    let lost = Problem::new(ExitCode::LeaseLost, "lease lost").unwrap();
    std::fs::write(
        deploy.path("refusals/close"),
        serde_json::to_string(&lost).unwrap(),
    )
    .unwrap();
    std::fs::write(deploy.path("refusals/close.code"), "4").unwrap();
    // The task as `show --events` gives it, last closed by this run's claim.
    let mut shown: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/golden/show.json")).unwrap();
    shown["events"] = serde_json::json!([{
        "id": shown["events"][0]["id"],
        "task": "uwb-1",
        "actor": {"agent": "mac:build-1"},
        "verb": "closed",
        "before": {"claim": {"epoch": 1}},
        "at": "2026-11-24T00:00:00Z",
    }]);
    std::fs::write(deploy.path("answers/show"), shown.to_string()).unwrap();

    let out = deploy.run(&["--close-on-success"], "exit 0");
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    assert!(said.contains("closed or blocked uwb-1 itself"), "{said}");
    let calls = deploy.calls();
    assert_parses(&calls);
    assert_eq!(commands(&calls), ["close", "show"], "{said}");
}

#[test]
fn a_history_the_newer_muster_finds_busy_is_asked_again_and_is_exit_5() {
    let deploy = Deploy::new();
    for (command, code) in [("close", ExitCode::LeaseLost), ("show", ExitCode::Busy)] {
        let problem = Problem::new(code, "refused").unwrap();
        std::fs::write(
            deploy.path(&format!("refusals/{command}")),
            serde_json::to_string(&problem).unwrap(),
        )
        .unwrap();
        std::fs::write(
            deploy.path(&format!("refusals/{command}.code")),
            code.code().to_string(),
        )
        .unwrap();
    }

    let out = deploy.run(&["--close-on-success"], "echo 'kept' > \"$MUSTER_REPORT\"");
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{said}");
    assert!(said.contains("muster show uwb-1 --events"), "{said}");
    let kept = said
        .lines()
        .find_map(|l| l.split_once("the report wasn't recorded; it is in "))
        .map_or_else(|| panic!("{said}"), |(_, path)| PathBuf::from(path));
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept\n");
    std::fs::remove_dir_all(kept.parent().unwrap()).unwrap();

    let calls = deploy.calls();
    assert_parses(&calls);
    // Each `show` of the newer `muster` asks `musterd` three times by itself, so two of
    // them are the reads this run would make itself: a busy history takes as long as
    // before the deploy, not three times as long (GitHub #516).
    assert_eq!(commands(&calls), ["close", "show", "show"], "{said}");
}

#[test]
fn a_release_goes_through_and_a_newer_muster_that_fails_keeps_the_report() {
    let deploy = Deploy::new();
    let busy = Problem::new(ExitCode::Busy, "busy").unwrap();
    std::fs::write(
        deploy.path("refusals/release"),
        serde_json::to_string(&busy).unwrap(),
    )
    .unwrap();
    std::fs::write(deploy.path("refusals/release.code"), "5").unwrap();

    let out = deploy.run(&[], "echo 'got halfway' > \"$MUSTER_REPORT\"\nexit 2");
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{said}");
    let kept = said
        .lines()
        .find_map(|l| l.split_once("the report wasn't recorded; it is in "))
        .map_or_else(|| panic!("{said}"), |(_, path)| PathBuf::from(path));
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "got halfway\n");
    std::fs::remove_dir_all(kept.parent().unwrap()).unwrap();

    let calls = deploy.calls();
    assert_parses(&calls);
    assert_eq!(commands(&calls), ["release"], "{said}");
    assert_eq!(
        calls[0].arguments[4..],
        ["uwb-1", "--note", "-", "--note-kind", "report"]
    );
}

#[test]
fn a_renewal_goes_through_the_newer_muster() {
    let deploy = Deploy::new();
    // A 3-second lease renews every second; wait until the newer one has been asked.
    let out = deploy.run(
        &["--lease", "3s"],
        "for i in $(seq 300); do [ -f \"$1/calls/0.env\" ] && break; sleep 0.1; done",
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    let calls = deploy.calls();
    assert_parses(&calls);
    assert_eq!(calls[0].arguments[3..], ["renew", "uwb-1", "--lease", "3s"]);
    assert_eq!(*commands(&calls).last().unwrap(), "release", "{said}");
}

/// Starts the server: the claim and a read of the task, as `task`, are answered, and everything
/// else refused as a server that needs CLI 9.9.9 refuses it. Its address.
fn serve(task: String) -> String {
    let task = std::sync::Arc::new(task);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let task = std::sync::Arc::clone(&task);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone()?);
                let (mut first, mut length) = (String::new(), 0);
                reader.read_line(&mut first)?;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        length = v.trim().parse().unwrap_or(0);
                    }
                }
                reader.read_exact(&mut vec![0; length])?;
                let answered = if first.starts_with("POST /v1/tasks/uwb-1/claim ") {
                    Some(format!(
                        r#"{{"task":"uwb-1","token":"{TOKEN}","epoch":1,"lease_until":"2099-01-01T00:00:00Z","lease":"15m","mode":"fresh","repeat":"new"}}"#
                    ))
                } else if first.starts_with("GET /v1/tasks/uwb-1 ") {
                    Some(task.to_string())
                } else {
                    None
                };
                answer(stream, answered)
            });
        }
    });
    address
}

fn answer(mut out: std::net::TcpStream, answered: Option<String>) -> std::io::Result<()> {
    let (status, kind, min, body) = if let Some(body) = answered {
        ("200 OK", "application/json", "0.1.0", body)
    } else {
        let refusal = Problem::new(ExitCode::VersionMismatch, "too old").unwrap();
        (
            "426 Upgrade Required",
            "application/problem+json",
            "9.9.9",
            serde_json::to_string(&refusal).unwrap(),
        )
    };
    write!(
        out,
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: {kind}\r\n\
         Content-Length: {}\r\n{HEADER_API_VERSION}: {API_VERSION}\r\n\
         {HEADER_MIN_CLI_VERSION}: {min}\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn a_live_runs_work_step_is_passed_through_the_newer_muster() {
    let mut shown: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/golden/show-procedure.json")).unwrap();
    shown["task"]["procedure"]["step"] = "build".into();
    // The run is in the same round when the command starts and when it ends.
    let deploy = Deploy::showing(shown.to_string());
    let live = Problem::new(ExitCode::BadInput, "the run is at build").unwrap();
    std::fs::write(
        deploy.path("refusals/close"),
        serde_json::to_string(&live).unwrap(),
    )
    .unwrap();
    std::fs::write(deploy.path("refusals/close.code"), "1").unwrap();
    let mut passed: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/golden/step-pass.json")).unwrap();
    passed["claim"]["agent"] = "mac:build-1".into();
    let definition = include_str!("../../../tests/golden/procedure-show.json");
    // The stand-in goes by the fourth argument, `--project` for `--project uwb procedure show`.
    for (command, answer) in [
        ("show", shown.to_string()),
        ("--project", definition.to_owned()),
        ("step", passed.to_string()),
    ] {
        std::fs::write(deploy.path(&format!("answers/{command}")), answer).unwrap();
    }

    let out = deploy.run(
        &["--close-on-success"],
        "echo 'all done' > \"$MUSTER_REPORT\"\nprintf 'pr=17\\nbranch=a b\\n' > \"$MUSTER_EVIDENCE\"",
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}");
    let calls = deploy.calls();
    assert_parses(&calls);
    assert_eq!(
        commands(&calls),
        ["close", "show", "--project", "step", "release"],
        "{said}"
    );
    assert_eq!(
        calls[2].arguments[3..],
        [
            "--project",
            "uwb",
            "procedure",
            "show",
            "pr",
            "--version",
            "1"
        ]
    );
    assert_eq!(
        calls[3].arguments[4..],
        [
            "pass",
            "uwb-1",
            "build",
            "--evidence=pr=17",
            "--evidence=branch=a b",
            "--report",
            "-"
        ]
    );
    assert_eq!(calls[3].input, "all done\n");
}
