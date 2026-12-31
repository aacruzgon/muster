//! The server's side of the deploy, [`REMOTE`], run by `sh` against stand-ins for
//! `systemctl`, `journalctl`, `curl` and the new `musterd`, each of which records its call.

use std::fs;
use std::path::Path;
use std::process::Command;

use clap::{Args as _, FromArgMatches as _};

use super::{Args, LocalBinaries, Mode, REMOTE, Shown, install_locally, local_cargo, shell_quote};

/// A home directory with a built `musterd` and `muster` in the build directory, a
/// `musterd.toml`, and stand-ins on `PATH`.
struct Server {
    home: tempfile::TempDir,
}

impl Server {
    /// `migrate` is the stand-in `musterd admin migrate`'s exit status; `state` and `status`
    /// are what `systemctl show` reports once the unit has started; `ready` is the HTTP
    /// status `/readyz` answers.
    fn new(migrate: u8, state: &str, status: u8, ready: u16) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let release = root.join("build/target/release");
        fs::create_dir_all(&release).unwrap();
        fs::create_dir_all(root.join("stubs")).unwrap();
        fs::create_dir_all(root.join(".config/muster")).unwrap();
        fs::write(
            root.join(".config/muster/musterd.toml"),
            "# the server\n  bind = \"100.64.0.1:7070\"\nallowed_peers = [\"host-a\"]\n",
        )
        .unwrap();
        let log = root.join("calls");
        let log = log.display();
        script(
            &release.join("musterd"),
            &format!(
                "echo \"new-musterd $* XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR \
                 MUSTER_SURREAL_BIN=$MUSTER_SURREAL_BIN\" >> {log}\n\
                 exit {migrate}"
            ),
        );
        script(&release.join("muster"), "exit 0");
        script(
            &root.join("stubs/systemctl"),
            &format!(
                "echo \"systemctl $* XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR\" >> {log}\n\
                 case \"$*\" in\n\
                 *is-active*) [ -e reporter-runs ] ;;\n\
                 *\"restart muster-report-github\") [ ! -e reporter-fails ] ;;\n\
                 *ActiveState*) echo {state} ;;\n\
                 *ExecMainStatus*) echo {status} ;;\n\
                 esac"
            ),
        );
        script(
            &root.join("stubs/journalctl"),
            &format!("echo \"journalctl $*\" >> {log}"),
        );
        script(
            &root.join("stubs/curl"),
            &format!("echo \"curl $*\" >> {log}\nprintf {ready}"),
        );
        Self { home }
    }

    /// Runs `switch`, and returns its exit status and the calls, in order.
    fn switch(&self, timeout_secs: &str) -> (Option<i32>, Vec<String>) {
        self.switch_with_runtime("", timeout_secs)
    }

    /// Runs `switch` with `runtime` as its admin-socket directory.
    fn switch_with_runtime(&self, runtime: &str, timeout_secs: &str) -> (Option<i32>, Vec<String>) {
        let root = self.home.path();
        let path = format!(
            "{}:{}",
            root.join("stubs").display(),
            std::env::var("PATH").unwrap()
        );
        let status = Command::new("sh")
            .args([
                "-c",
                REMOTE,
                "muster-deploy",
                "switch",
                "build",
                "musterd",
                ".local/bin",
                ".config/muster/musterd.toml",
                runtime,
                timeout_secs,
                "/opt/surreal-stand-in",
                "muster-report-github",
            ])
            .env("HOME", root)
            .env_remove("XDG_RUNTIME_DIR")
            .env("PATH", path)
            .status()
            .unwrap();
        let calls = fs::read_to_string(root.join("calls")).unwrap_or_default();
        (status.code(), calls.lines().map(replace_uid).collect())
    }

    fn installed(&self, binary: &str) -> bool {
        self.home.path().join(".local/bin").join(binary).is_file()
    }
}

/// `/run/user/<uid>` with the uid as `UID`, so the expectations hold for any user.
fn replace_uid(line: &str) -> String {
    let uid = String::from_utf8(Command::new("id").arg("-u").output().unwrap().stdout).unwrap();
    line.replace(&format!("/run/user/{}", uid.trim()), "/run/user/UID")
}

/// A stand-in program, written by `sh` and not by this process: a test on another thread
/// that starts a program would copy our write descriptor into its child, and running the
/// script could then fail with "text file busy". As `muster_testkit::script`, which would
/// bring the store and `SurrealDB` into `xtask`'s tests.
pub(super) fn script(path: &Path, body: &str) {
    let status = Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
        .arg(path)
        .arg(format!("#!/bin/sh\n{body}\n"))
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}

#[test]
fn a_deploy_stops_migrates_with_the_new_binary_starts_and_waits_for_readyz() {
    let server = Server::new(0, "active", 0, 200);
    let (status, calls) = server.switch("5");
    assert_eq!(status, Some(0), "{calls:#?}");
    assert_eq!(
        calls,
        [
            "systemctl --user stop musterd XDG_RUNTIME_DIR=/run/user/UID",
            "new-musterd --config .config/muster/musterd.toml admin migrate \
             XDG_RUNTIME_DIR=/run/user/UID MUSTER_SURREAL_BIN=/opt/surreal-stand-in",
            "systemctl --user reset-failed musterd XDG_RUNTIME_DIR=/run/user/UID",
            "systemctl --user start musterd XDG_RUNTIME_DIR=/run/user/UID",
            "systemctl --user show -p ActiveState --value musterd XDG_RUNTIME_DIR=/run/user/UID",
            "curl -s -o /dev/null -w %{http_code} -m 2 http://100.64.0.1:7070/readyz",
            "systemctl --user is-active --quiet muster-report-github XDG_RUNTIME_DIR=/run/user/UID",
        ]
    );
    assert!(server.installed("musterd") && server.installed("muster"));
}

/// It would stay on the old binary. The deploy is done whether or not it starts again.
#[test]
fn a_reporter_that_runs_is_restarted_once_musterd_is_ready() {
    let restart = "systemctl --user restart muster-report-github XDG_RUNTIME_DIR=/run/user/UID";
    for fails in [false, true] {
        let server = Server::new(0, "active", 0, 200);
        fs::write(server.home.path().join("reporter-runs"), "").unwrap();
        if fails {
            fs::write(server.home.path().join("reporter-fails"), "").unwrap();
        }
        let (status, calls) = server.switch("5");
        assert_eq!(status, Some(0), "{calls:#?}");
        assert_eq!(calls.last().map(String::as_str), Some(restart));
    }
    // One that isn't ready is what the deploy reports, and the reporter is left as it is.
    let server = Server::new(0, "active", 0, 503);
    fs::write(server.home.path().join("reporter-runs"), "").unwrap();
    let (status, calls) = server.switch("1");
    assert_eq!(status, Some(1), "{calls:#?}");
    assert!(!calls.iter().any(|call| call == restart), "{calls:#?}");
}

#[test]
fn a_runtime_directory_given_is_migrate_s_alone() {
    let server = Server::new(0, "active", 0, 200);
    let (status, calls) = server.switch_with_runtime("/run/stand-in", "5");
    assert_eq!(status, Some(0), "{calls:#?}");
    assert!(
        calls[1]
            .ends_with("XDG_RUNTIME_DIR=/run/stand-in MUSTER_SURREAL_BIN=/opt/surreal-stand-in"),
        "{calls:#?}"
    );
    assert!(
        calls
            .iter()
            .filter(|call| call.starts_with("systemctl"))
            .all(|call| call.ends_with("XDG_RUNTIME_DIR=/run/user/UID")),
        "systemctl keeps the user manager's runtime directory: {calls:#?}"
    );
}

#[test]
fn a_failed_migration_leaves_musterd_stopped() {
    let server = Server::new(1, "active", 0, 200);
    let (status, calls) = server.switch("5");
    assert_eq!(status, Some(3), "{calls:#?}");
    assert_eq!(
        calls.first().map(String::as_str),
        Some("systemctl --user stop musterd XDG_RUNTIME_DIR=/run/user/UID")
    );
    assert!(calls[1].starts_with("new-musterd "), "{calls:#?}");
    assert_eq!(calls.len(), 2, "nothing after the migration: {calls:#?}");
}

#[test]
fn exit_78_is_reported_from_the_unit_with_its_journal() {
    let server = Server::new(0, "failed", 78, 503);
    let (status, calls) = server.switch("5");
    assert_eq!(status, Some(78), "{calls:#?}");
    assert!(
        calls.contains(&"systemctl --user start musterd XDG_RUNTIME_DIR=/run/user/UID".to_owned())
    );
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("journalctl --user -u musterd")),
        "{calls:#?}"
    );
    assert!(
        !calls.iter().any(|call| call.starts_with("curl")),
        "a failed unit isn't waited for: {calls:#?}"
    );
}

#[test]
fn a_server_that_never_gets_ready_times_out() {
    let server = Server::new(0, "active", 0, 503);
    let (status, calls) = server.switch("1");
    assert_eq!(status, Some(1), "{calls:#?}");
    assert!(
        calls.iter().filter(|call| call.starts_with("curl")).count() >= 1,
        "/readyz was asked: {calls:#?}"
    );
}

#[test]
fn a_quoted_word_reaches_the_shell_unchanged() {
    for text in ["plain", "it's", "a b", "$HOME", "'", "", "a\nb"] {
        let output = Command::new("sh")
            .args(["-c", &format!("printf %s {}", shell_quote(text))])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), text);
    }
}

#[test]
fn without_a_host_nothing_runs_and_the_error_says_how_to_name_one() {
    let matches = Args::augment_args(clap::Command::new("deploy"))
        .try_get_matches_from(["deploy", "--dry-run"])
        .unwrap();
    let mut args = Args::from_arg_matches(&matches).unwrap();
    // The machine that runs the test may have MUSTER_DEPLOY_HOST set.
    args.host = None;
    let error = super::run(&args).unwrap_err().to_string();
    assert!(error.contains("--host"), "{error}");
    assert!(error.contains("MUSTER_DEPLOY_HOST"), "{error}");
}

#[test]
fn the_mac_gets_its_own_muster_and_ci_s_musterd() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join(".local/bin");
    let new = LocalBinaries {
        muster: home.path().join("built"),
        musterd: home.path().join("downloaded"),
    };
    script(&new.muster, "echo built");
    script(&new.musterd, "echo downloaded");
    install_locally(Mode::DryRun, &new, &bin).unwrap();
    assert!(!bin.exists(), "a dry run installs nothing");
    install_locally(Mode::Run, &new, &bin).unwrap();
    for (name, from) in [("muster", &new.muster), ("musterd", &new.musterd)] {
        let installed = fs::read(bin.join(name)).unwrap();
        assert_eq!(installed, fs::read(from).unwrap(), "{name}");
    }
}

#[test]
fn the_local_build_takes_a_slot_where_the_mac_has_the_lock() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(Shown(&local_cargo(home.path())).to_string(), "cargo");
    let lock = home.path().join(".local/bin/mac-cargo-lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    script(&lock, "exec \"$@\"");
    let shown = Shown(&local_cargo(home.path())).to_string();
    assert_eq!(shown, format!("{} cargo", lock.display()));
}
