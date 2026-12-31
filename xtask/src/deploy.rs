//! `cargo xtask deploy` (docs/operations.md, "Install and update"), task O1: installs the
//! commit at `HEAD` on the server and on the Mac.
//!
//! 1. Downloads the Mac's `musterd`, which `main`'s CI built from `HEAD`, and checks it ([`ci`]):
//!    the Mac never builds what links `SurrealDB`. Without one the deploy stops here. Then it
//!    builds `muster`, which links none of it, for the Mac (`--release --locked`).
//! 2. Sends `HEAD` to the server as `git archive`'s tar, over SSH, and builds both there, in
//!    `~/.cache/muster-deploy`: the PC is `x86_64-unknown-linux-gnu`, and cross-compiling
//!    SurrealDB's C dependencies from the Mac would need a Linux toolchain there.
//! 3. On the server, in one SSH session: stops `musterd`, puts the new binaries in
//!    `~/.local/bin`, runs `musterd admin migrate`, starts `musterd` and waits for
//!    `/readyz`. A failed migration leaves `musterd` stopped; a `musterd` that exits 78 (a
//!    drifted schema or a refused sign-in) is reported from the unit, with its journal,
//!    instead of waiting out `/readyz`. Then it restarts the CI reporter, if it runs there, which
//!    would otherwise stay on the old binary.
//! 4. Puts the Mac's new `muster` and `musterd` in `~/.local/bin`, so client and server
//!    never drift.
//!
//! The tree must be clean, since what is built on the server is `HEAD`, not the working
//! tree. `--dry-run` prints the steps and runs none. The server's unit, directories and
//! timeout are options, so the same steps run against a stand-in.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, bail};
use jiff::SignedDuration;

mod ci;

/// What runs on the server, as `sh -c SCRIPT muster-deploy STEP BUILD_DIR [ARG...]`, from
/// the home directory, so the relative paths it is given are under it.
///
/// - `unpack`: replaces `BUILD_DIR/src` with the tar on standard input.
/// - `build`: builds `muster` and `musterd` there, into `BUILD_DIR/target`.
/// - `switch UNIT BIN_DIR CONFIG RUNTIME_DIR TIMEOUT_SECS SURREAL_BIN REPORTER_UNIT`: stops `UNIT`,
///   installs the new binaries in `BIN_DIR`, migrates (with `MUSTER_SURREAL_BIN` set to
///   `SURREAL_BIN` when it isn't empty), starts `UNIT` and waits for the `/readyz` of the
///   `bind` in `CONFIG`; then restarts `REPORTER_UNIT` if it is running. Exits 3 when the migration fails, 78 when `musterd` exits 78, and 1
///   when it isn't ready in time.
const REMOTE: &str = r#"set -eu
cd "$HOME"
step=$1 build_dir=$2
shift 2
say() { echo "muster-deploy: $*" >&2; }
case "$step" in
  unpack)
    rm -rf "$build_dir/src"
    mkdir -p "$build_dir/src"
    tar -x -C "$build_dir/src" -f -
    ;;
  build)
    cd "$build_dir/src"
    CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}" CARGO_TARGET_DIR="$HOME/$build_dir/target" \
      cargo build --release --locked -p muster -p musterd
    ;;
  switch)
    unit=$1 bin=$2 config=$3 runtime=$4 timeout=$5 surreal=$6 reporter=$7
    # systemctl --user finds the user manager's bus in XDG_RUNTIME_DIR, which an SSH
    # session normally has from pam_systemd.
    : "${XDG_RUNTIME_DIR:=/run/user/$(id -u)}"
    export XDG_RUNTIME_DIR
    # The directory of musterd's admin socket, for migrate alone: it refuses while musterd
    # holds the socket's lock there.
    [ -n "$runtime" ] || runtime="$XDG_RUNTIME_DIR"
    # migrate's export runs `surreal export`: the pinned /opt/muster binary unless named.
    [ -z "$surreal" ] || export MUSTER_SURREAL_BIN="$surreal"
    bind=$(sed -n 's/^[[:space:]]*bind[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$config" | head -n 1)
    [ -n "$bind" ] || { say "no bind address in $config"; exit 1; }
    new="$build_dir/target/release"
    mkdir -p "$bin"
    install -m 755 "$new/musterd" "$bin/.musterd.new"
    install -m 755 "$new/muster" "$bin/.muster.new"
    say "stopping $unit"
    systemctl --user stop "$unit"
    mv -f "$bin/.musterd.new" "$bin/musterd"
    mv -f "$bin/.muster.new" "$bin/muster"
    say "migrating"
    if ! XDG_RUNTIME_DIR="$runtime" "$bin/musterd" --config "$config" admin migrate; then
      say "the migration failed: $unit is left stopped; fix the migration and deploy again, or restore the export migrate took first"
      exit 3
    fi
    systemctl --user reset-failed "$unit" 2>/dev/null || true
    say "starting $unit"
    systemctl --user start "$unit"
    deadline=$(( $(date +%s) + timeout ))
    code=none
    while :; do
      if [ "$(systemctl --user show -p ActiveState --value "$unit")" = failed ]; then
        status=$(systemctl --user show -p ExecMainStatus --value "$unit")
        journalctl --user -u "$unit" -n 30 --no-pager >&2 || true
        if [ "$status" = 78 ]; then
          say "$unit exited 78: it found the schema drifted or SurrealDB refused its sign-in (the journal above says which), and is left down"
          exit 78
        fi
        say "$unit failed with status $status"
        exit 1
      fi
      code=$(curl -s -o /dev/null -w '%{http_code}' -m 2 "http://$bind/readyz" || true)
      if [ "$code" = 200 ]; then
        say "$unit is ready: http://$bind/readyz answered 200"
        # One that waits for its next try, or that isn't installed, needs nothing. The deploy
        # is done whatever the reporter does.
        if systemctl --user is-active --quiet "$reporter"; then
          say "restarting $reporter"
          systemctl --user restart "$reporter" || say "$reporter didn't restart: see its journal"
        fi
        exit 0
      fi
      if [ "$(date +%s)" -ge "$deadline" ]; then
        say "$unit isn't ready after ${timeout}s (the last /readyz answered HTTP $code)"
        exit 1
      fi
      sleep 1
    done
    ;;
  *)
    say "unknown step $step"
    exit 2
    ;;
esac
"#;

/// `cargo xtask deploy`'s arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// The server, as `ssh` names it, such as `me@host-a`. There is no default.
    #[arg(long, env = "MUSTER_DEPLOY_HOST")]
    host: Option<String>,
    /// Print the steps and run none.
    #[arg(long)]
    dry_run: bool,
    /// Deploy the server only, and leave the Mac's binaries as they are. Needs no `musterd` from
    /// CI.
    #[arg(long)]
    server_only: bool,
    /// The server's user unit that runs `musterd`.
    #[arg(long, default_value = "musterd")]
    unit: String,
    /// The server's user unit that runs the CI reporter, restarted if it is running.
    #[arg(long, default_value = "muster-report-github")]
    reporter_unit: String,
    /// Where the server's binaries go, under its home directory.
    #[arg(long, default_value = ".local/bin")]
    server_bin_dir: String,
    /// The server's `musterd.toml`, under its home directory.
    #[arg(long, default_value = ".config/muster/musterd.toml")]
    server_config: String,
    /// `XDG_RUNTIME_DIR` for `musterd admin migrate` on the server, the directory that
    /// holds `musterd/admin.sock`: `/run/user/<uid>` when not given, as the unit's.
    #[arg(long)]
    server_runtime_dir: Option<String>,
    /// The `surreal` binary `musterd admin migrate` exports with on the server, when it
    /// isn't the pinned `/opt/muster/surreal-<version>` (a stand-in server).
    #[arg(long)]
    server_surreal_bin: Option<String>,
    /// Where the server builds, under its home directory.
    #[arg(long, default_value = ".cache/muster-deploy")]
    server_build_dir: String,
    /// Where the Mac's binaries go: `~/.local/bin` when not given.
    #[arg(long)]
    local_bin_dir: Option<PathBuf>,
    /// How long to wait for `/readyz` after starting `musterd`.
    #[arg(long, default_value = "2m")]
    ready_timeout: SignedDuration,
}

/// Deploys `HEAD`.
pub(crate) fn run(args: &Args) -> anyhow::Result<()> {
    let Some(host) = args.host.as_deref() else {
        bail!("no server to deploy to: pass --host or set MUSTER_DEPLOY_HOST, such as me@host-a");
    };
    let root = repository_root()?;
    let commit = git_output(&root, &["rev-parse", "HEAD"])?;
    let revision = git_output(&root, &["rev-parse", "--short=12", "HEAD"])?;
    let changes = git_output(&root, &["status", "--porcelain", "--untracked-files=no"])?;
    if !changes.is_empty() {
        bail!(
            "the working tree has changes the server wouldn't get (it builds HEAD, \
             {revision}): commit or stash them first\n{changes}"
        );
    }
    let local_bin = match &args.local_bin_dir {
        Some(dir) => dir.clone(),
        None => home()?.join(".local/bin"),
    };
    let timeout = u64::try_from(args.ready_timeout.as_secs())
        .ok()
        .filter(|secs| *secs > 0)
        .context("--ready-timeout must be at least one second")?;
    let mode = if args.dry_run {
        Mode::DryRun
    } else {
        Mode::Run
    };

    say(format_args!("deploying {revision} to {host}"));
    let local = if args.server_only {
        None
    } else {
        Some(prepare_local(mode, &root, &commit)?)
    };

    let mut archive = Command::new("git");
    archive
        .current_dir(&root)
        .args(["archive", "--format=tar", "HEAD"]);
    let mut unpack = remote(host, "unpack", &args.server_build_dir, &[]);
    piped_step(
        mode,
        &format!("sending {revision} to {host}"),
        &mut archive,
        &mut unpack,
    )?;
    let mut build = remote(host, "build", &args.server_build_dir, &[]);
    step(
        mode,
        &format!("building muster and musterd on {host}"),
        &mut build,
    )?;

    switch_server(args, host, mode, timeout)?;
    if let Some(binaries) = &local {
        install_locally(mode, binaries, &local_bin)?;
    }
    if mode == Mode::Run {
        say(format_args!("deployed {revision}"));
    }
    Ok(())
}

/// This machine's new binaries, not yet installed.
struct LocalBinaries {
    muster: PathBuf,
    musterd: PathBuf,
}

/// Downloads this machine's `musterd` from CI and builds its `muster`. The download is first,
/// since it is what can be refused.
fn prepare_local(mode: Mode, root: &Path, commit: &str) -> anyhow::Result<LocalBinaries> {
    let into = root.join("target/ci-musterd");
    say(format_args!(
        "downloading this machine's musterd, built by main's CI from {commit}"
    ));
    let musterd = match mode {
        Mode::DryRun => {
            for line in ci::plan(commit, &into) {
                say(format_args!("[dry run] {line}"));
            }
            into.join("musterd")
        }
        Mode::Run => ci::fetch("gh".as_ref(), root, commit, &into).context(
            "no musterd for this machine, so nothing was deployed (it is never built here; \
             --server-only deploys the server without it)",
        )?,
    };
    let mut build = local_cargo(&home()?);
    build
        .current_dir(root)
        .args(["build", "--release", "--locked", "-p", "muster"]);
    step(mode, "building muster for this machine", &mut build)?;
    Ok(LocalBinaries {
        muster: root.join("target/release/muster"),
        musterd,
    })
}

/// `cargo`, under `~/.local/bin/mac-cargo-lock` where that is installed: it limits how many
/// builds run at once on the Mac that the agents share (docs/development/pull-requests.md, "What
/// runs where").
fn local_cargo(home: &Path) -> Command {
    let lock = home.join(".local/bin/mac-cargo-lock");
    if lock.is_file() || !lock.is_file() {
        return Command::new("cargo");
    }
    let mut command = Command::new(lock);
    command.arg("cargo");
    command
}

/// Stops `musterd` on the server, installs the new binaries, migrates, starts it and waits
/// for `/readyz`.
fn switch_server(args: &Args, host: &str, mode: Mode, timeout_secs: u64) -> anyhow::Result<()> {
    let timeout = timeout_secs.to_string();
    let runtime = args.server_runtime_dir.as_deref().unwrap_or("");
    let surreal = args.server_surreal_bin.as_deref().unwrap_or("");
    let mut switch = remote(
        host,
        "switch",
        &args.server_build_dir,
        &[
            &args.unit,
            &args.server_bin_dir,
            &args.server_config,
            runtime,
            &timeout,
            surreal,
            &args.reporter_unit,
        ],
    );
    let what = format!(
        "stopping {unit} on {host}, migrating, starting it and waiting for /readyz",
        unit = args.unit
    );
    match step(mode, &what, &mut switch) {
        Ok(()) => Ok(()),
        Err(StepError::Failed {
            status: Some(3), ..
        }) => bail!(
            "the migration failed on {host}, and {} is left stopped (docs/operations.md, \
             \"Install and update\")",
            args.unit
        ),
        Err(StepError::Failed {
            status: Some(78), ..
        }) => bail!(
            "{} exited 78 on {host}: the schema is drifted or SurrealDB refused its sign-in, and \
             it is left down",
            args.unit
        ),
        Err(error) => Err(error.into()),
    }
}

/// Puts this machine's new `muster` and `musterd` in `bin`.
fn install_locally(mode: Mode, new: &LocalBinaries, bin: &Path) -> anyhow::Result<()> {
    for (from, name) in [(&new.muster, "muster"), (&new.muster, "musterd")] {
        let to = bin.join(name);
        match mode {
            Mode::DryRun => say(format_args!(
                "[dry run] install {} as {}",
                from.display(),
                to.display()
            )),
            Mode::Run => install(from, &to)?,
        }
    }
    if mode == Mode::Run {
        say(format_args!(
            "installed muster and musterd in {}",
            bin.display()
        ));
    }
    Ok(())
}

/// Whether a step runs or is only printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Run,
    DryRun,
}

/// Why a step didn't succeed.
#[derive(Debug, thiserror::Error)]
enum StepError {
    /// The command couldn't be started or waited for.
    #[error("{what}: can't run {program}")]
    Spawn {
        what: String,
        program: String,
        #[source]
        source: io::Error,
    },
    /// The command exited with a failure.
    #[error("{what}: failed ({})", match .status { Some(code) => format!("exit {code}"), None => "killed by a signal".to_owned() })]
    Failed { what: String, status: Option<i32> },
}

/// Runs `command`, or prints it in a dry run.
fn step(mode: Mode, what: &str, command: &mut Command) -> Result<(), StepError> {
    say(format_args!("{what}"));
    if mode == Mode::DryRun {
        say(format_args!("[dry run] {}", Shown(command)));
        return Ok(());
    }
    let status = command.status().map_err(|source| StepError::Spawn {
        what: what.to_owned(),
        program: program(command),
        source,
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(StepError::Failed {
            what: what.to_owned(),
            status: status.code(),
        })
    }
}

/// Runs `from | to`, or prints them in a dry run. Both must succeed.
fn piped_step(mode: Mode, what: &str, from: &mut Command, to: &mut Command) -> anyhow::Result<()> {
    say(format_args!("{what}"));
    if mode == Mode::DryRun {
        say(format_args!("[dry run] {} | {}", Shown(from), Shown(to)));
        return Ok(());
    }
    let spawn_error = |command: &Command| {
        let what = what.to_owned();
        let program = program(command);
        move |source| StepError::Spawn {
            what,
            program,
            source,
        }
    };
    let mut upstream = from
        .stdout(Stdio::piped())
        .spawn()
        .map_err(spawn_error(from))?;
    let pipe = upstream
        .stdout
        .take()
        .context("no pipe from the first command")?;
    let downstream_status = to.stdin(pipe).status().map_err(spawn_error(to))?;
    let upstream_status = upstream.wait().map_err(spawn_error(from))?;
    for status in [upstream_status, downstream_status] {
        if !status.success() {
            return Err(StepError::Failed {
                what: what.to_owned(),
                status: status.code(),
            }
            .into());
        }
    }
    Ok(())
}

/// `ssh HOST sh -c REMOTE muster-deploy STEP BUILD_DIR ARG...`, every word quoted for the
/// server's shell, which `ssh` hands the joined command line to.
fn remote(host: &str, step: &str, build_dir: &str, rest: &[&str]) -> Command {
    let mut words = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        shell_quote(REMOTE),
        "muster-deploy".to_owned(),
        shell_quote(step),
        shell_quote(build_dir),
    ];
    words.extend(rest.iter().map(|word| shell_quote(word)));
    let mut command = Command::new("ssh");
    command.arg("--").arg(host).arg(words.join(" "));
    command
}

/// `text` as one word for a POSIX shell.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Copies `from` to `to` through a temporary file beside it, renamed over it, so a running
/// `muster` never sees a half-written binary.
fn install(from: &Path, to: &Path) -> anyhow::Result<()> {
    let directory = to.parent().context("the destination has no directory")?;
    fs::create_dir_all(directory)
        .with_context(|| format!("can't create {}", directory.display()))?;
    let mut temporary = OsString::from(".");
    temporary.push(to.file_name().context("the destination has no file name")?);
    temporary.push(".new");
    let temporary = directory.join(temporary);
    fs::copy(from, &temporary)
        .with_context(|| format!("can't copy {} to {}", from.display(), temporary.display()))?;
    fs::rename(&temporary, to)
        .with_context(|| format!("can't rename {} to {}", temporary.display(), to.display()))
}

/// A command as it would be typed, for a dry run; the remote script shows as `<script>`.
struct Shown<'a>(&'a Command);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&program(self.0))?;
        for arg in self.0.get_args() {
            let arg = arg.to_string_lossy();
            let shown = arg.replace(&shell_quote(REMOTE), "<script>");
            write!(f, " {shown}")?;
        }
        Ok(())
    }
}

fn program(command: &Command) -> String {
    command.get_program().to_string_lossy().into_owned()
}

/// One line of progress, on stderr.
fn say(line: fmt::Arguments<'_>) {
    eprintln!("deploy: {line}");
}

/// The repository's root: xtask's own directory is one level below it.
fn repository_root() -> anyhow::Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_owned)
        .context("xtask's directory has no parent")
}

fn home() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .context("$HOME isn't set")
}

/// `git ARGS` in `root`, its output trimmed.
fn git_output(root: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .context("can't run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)
        .context("git's output isn't UTF-8")?
        .trim()
        .to_owned())
}

#[cfg(all(test, unix))]
mod tests;
