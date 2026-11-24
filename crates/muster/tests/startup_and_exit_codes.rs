//! What the real binary does before a command runs: how it exits when its settings
//! are wrong (docs/cli-and-api.md, "Output and exit codes"), how it prints an error
//! with `--json`, and that it starts in under 20 ms (requirement N9).

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use muster_api::Problem;
use muster_core::ExitCode;

const MACHINE_TOKEN: &str = "machine-token-0123456789abcdef";

/// A config directory in a throwaway home.
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    /// A home with no `muster` directory at all.
    fn bare() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    /// A home with a good configuration and a token file of `mode`, if any.
    fn with_token(mode: Option<u32>) -> Self {
        let home = Self::bare();
        let config = home.dir.path().join("muster");
        std::fs::create_dir(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            "server = \"http://127.0.0.1:1\"\nmachine = \"mac\"\n",
        )
        .unwrap();
        if let Some(mode) = mode {
            let token = config.join("token");
            std::fs::write(&token, MACHINE_TOKEN).unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        home
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_muster"));
        cmd.args(args)
            .env_clear()
            .env("XDG_CONFIG_HOME", self.dir.path())
            .env("HOME", self.dir.path());
        cmd
    }

    /// The exit code and stderr of a run.
    fn run(&self, args: &[&str]) -> (Option<i32>, String) {
        let out = self.command(args).output().unwrap();
        (out.status.code(), String::from_utf8(out.stderr).unwrap())
    }
}

#[test]
fn a_missing_config_file_is_bad_input() {
    let (code, stderr) = Home::bare().run(&["ready"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("cannot read the config file"), "{stderr}");
}

#[test]
fn a_missing_token_file_is_not_authorized() {
    let (code, stderr) = Home::with_token(None).run(&["ready"]);
    assert_eq!(code, Some(8), "{stderr}");
    assert!(stderr.contains("cannot read the token file"), "{stderr}");
}

#[test]
fn a_token_file_others_can_read_is_refused_as_not_authorized() {
    for mode in [0o644, 0o640, 0o604] {
        let (code, stderr) = Home::with_token(Some(mode)).run(&["ready"]);
        assert_eq!(code, Some(8), "{mode:o}: {stderr}");
        assert!(
            stderr.contains("accessible to others"),
            "{mode:o}: {stderr}"
        );
        assert!(!stderr.contains(MACHINE_TOKEN), "{mode:o}: {stderr}");
    }
    let (code, stderr) = Home::with_token(Some(0o600)).run(&["ready"]);
    assert!(stderr.contains("isn't built yet"), "{code:?} {stderr}");
}

#[test]
fn with_json_an_error_is_the_problem_object_on_stderr() {
    let (code, stderr) = Home::with_token(Some(0o644)).run(&["--json", "ready"]);
    let problem: Problem =
        serde_json::from_str(stderr.trim()).unwrap_or_else(|e| panic!("{e}: {stderr}"));
    assert_eq!(problem.code(), ExitCode::Unauthorized);
    assert_eq!(code, Some(i32::from(problem.code().code())));
    assert_eq!(problem.status(), 401);
}

#[test]
fn a_command_line_that_doesnt_parse_is_exit_1_and_help_and_version_are_exit_0() {
    let home = Home::bare();
    assert_eq!(home.run(&["frobnicate"]).0, Some(1));
    assert_eq!(home.run(&["show", "uwb-017"]).0, Some(1));
    assert_eq!(home.run(&["claim", "uwb-1", "--lease", "-5m"]).0, Some(1));
    assert_eq!(home.run(&["--help"]).0, Some(0));
    assert_eq!(home.run(&["--version"]).0, Some(0));
}

#[test]
fn schema_is_answered_without_any_settings() {
    // No config directory at all: `schema` never reads one.
    let (code, stderr) = Home::bare().run(&["schema", "task"]);
    assert!(
        stderr.contains("schema isn't built yet"),
        "{code:?} {stderr}"
    );
}

/// The shortest of `runs` runs of `args`, from spawn to exit.
fn fastest(home: &Home, args: &[&str], runs: u32) -> Duration {
    (0..runs)
        .map(|_| {
            let start = Instant::now();
            let _ = home.command(args).output().unwrap();
            start.elapsed()
        })
        .min()
        .unwrap()
}

#[test]
fn the_cli_starts_in_under_20_ms() {
    // N9. The fastest of many runs, so that a loaded machine can only make this pass
    // late, never fail: what it measures is the work the CLI itself does before it
    // sends a request: process start, the command line, `config.toml`, the token
    // file, the client.
    let home = Home::with_token(Some(0o600));
    // A first run warms the file cache and the dynamic loader.
    let _ = home.run(&["ready"]);
    let configured = fastest(&home, &["ready"], 30);
    let bare = fastest(&home, &["--version"], 30);
    eprintln!("start-up: {configured:?} with settings, {bare:?} for --version");
    assert!(configured < Duration::from_millis(20), "{configured:?}");
    assert!(bare < Duration::from_millis(20), "{bare:?}");
    assert!(Path::new(env!("CARGO_BIN_EXE_muster")).exists());
}

#[test]
fn with_json_a_command_line_that_doesnt_parse_is_a_problem_object_too() {
    let (code, stderr) = Home::bare().run(&["--json", "show", "uwb-017"]);
    let problem: Problem =
        serde_json::from_str(stderr.trim()).unwrap_or_else(|e| panic!("{e}: {stderr}"));
    assert_eq!(problem.code(), ExitCode::BadInput);
    assert_eq!(code, Some(1));
    assert!(problem.detail().contains("uwb-017"), "{}", problem.detail());
    // Help isn't an error: it is printed as help, on stdout, and exits 0.
    let out = Home::bare()
        .command(&["--json", "--help"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8(out.stdout).unwrap().contains("Usage:"));
}
