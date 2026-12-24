//! The `surreal` binary: `surreal export` and `surreal import`, which the SDK can't do over
//! the WebSocket protocol the store uses (docs/backup-and-recovery.md, "How an export is
//! made"), and the throwaway `surreal start memory` that `restore-test` imports into.
//!
//! Passwords reach the binary through its environment, never its command line, which every
//! local user can read.

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep};

use crate::admin::env::Env;
use crate::admin::sql::{Endpoint, Sql};
use crate::admin::{DATABASE, NAMESPACE, ROOT_USER};

/// The SurrealDB version the workspace pins (ADR 0001), which names the binary production
/// runs, `/opt/muster/surreal-<version>` (docs/operations.md).
pub(crate) const SURREAL_VERSION: &str = "4.0.1";

/// The flags of the throwaway server: production's, so an import that works here works in a
/// restore (docs/security.md).
const SERVER_FLAGS: [&str; 5] = [
    "--no-defaults",
    "--deny-net",
    "--deny-scripting",
    "--deny-arbitrary-query=guest,record",
    "--deny-http=mcp,graphql,gql,key,signup,api,bucket",
];

/// The ports the throwaway server takes one of: Muster's block, below the ephemeral range
/// (deploy/ci-runner/HOST-CI-BUDGET.md, "Ports").
pub(crate) const SERVER_PORTS: std::ops::Range<u16> = 23_000..24_500;
/// How long a throwaway server may take to answer.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How many ports are tried when a server doesn't start, as when another process took the
/// port first.
const START_ATTEMPTS: usize = 5;
/// How many lines of a command's output an error keeps.
const KEPT_LINES: usize = 20;
/// util-linux's `setpriv`, which every Debian has.
const SETPRIV: &str = "/usr/bin/setpriv";

/// The binary to run: `MUSTER_SURREAL_BIN`, else the pinned one in `/opt/muster`, else
/// `surreal` on `PATH`.
pub(crate) fn binary(env: &Env) -> PathBuf {
    env.surreal_bin.clone().unwrap_or_else(|| {
        let pinned = PathBuf::from(format!("/opt/muster/surreal-{SURREAL_VERSION}"));
        if pinned.is_file() {
            pinned
        } else {
            PathBuf::from("surreal")
        }
    })
}

/// Who `surreal export` or `surreal import` signs in as.
#[derive(Clone, Copy)]
pub(crate) enum Login<'a> {
    /// A root user.
    Root {
        /// Its password.
        password: &'a str,
    },
    /// A user of Muster's database.
    Database {
        /// Its name.
        user: &'a str,
        /// Its password.
        password: &'a str,
    },
}

impl std::fmt::Debug for Login<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Root { .. } => f.write_str("Root"),
            Self::Database { user, .. } => write!(f, "Database({user})"),
        }
    }
}

/// Why a `surreal` command failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum SurrealCliError {
    /// The binary couldn't be run.
    #[error("can't run {}", .binary.display())]
    Run {
        /// The binary.
        binary: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// The command exited with a failure. A failed import has applied the statements that
    /// didn't fail, so what it left is partial (docs/backup-and-recovery.md, "Restore").
    #[error("`surreal {command}` failed ({status}):\n{output}")]
    Failed {
        /// `export` or `import`.
        command: &'static str,
        /// How it exited.
        status: ExitStatus,
        /// The end of what it printed, token-shaped text removed.
        output: String,
    },
    /// The throwaway server didn't start.
    #[error("the throwaway SurrealDB didn't start:\n{log}")]
    NotReady {
        /// The end of its log.
        log: String,
    },
    /// No port in the block is free.
    #[error("no free port from {} to {}", SERVER_PORTS.start, SERVER_PORTS.end - 1)]
    NoPort,
    /// The operating system gave no random bytes.
    #[error("can't make a random password")]
    Random(#[source] getrandom::Error),
}

/// A command with none of the `SURREAL_*` variables of this process, which would otherwise
/// choose who it signs in as and where.
fn command(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("SURREAL_") {
            command.env_remove(name);
        }
    }
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

/// The command that starts the throwaway server. On Linux it goes through `setpriv
/// --pdeathsig KILL`, which has the kernel kill the server when this process dies with no
/// chance to (`SIGKILL`, the OOM killer), then becomes it, keeping its process id. The
/// parent the kernel watches is the spawning thread: the one `admin::run` blocks on, which
/// lives as long as the process. macOS has no such signal.
fn server_command(binary: &Path) -> Command {
    if cfg!(target_os = "linux") && Path::new(SETPRIV).is_file() && found(binary) {
        let mut setpriv = command(Path::new(SETPRIV));
        setpriv.args(["--pdeathsig", "KILL", "--"]).arg(binary);
        setpriv
    } else {
        command(binary)
    }
}

/// Whether `binary`, a path or a name on `PATH`, is a file. One that isn't is started
/// directly, so the error says it can't be run: `setpriv` would only log that.
fn found(binary: &Path) -> bool {
    if binary.components().count() > 1 {
        return binary.is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(binary).is_file()))
}

/// `surreal export --users false` of Muster's database into `file`
/// (docs/backup-and-recovery.md, "How an export is made", step 1).
pub(crate) async fn export(
    binary: &Path,
    endpoint: &Endpoint,
    login: Login<'_>,
    file: &Path,
) -> Result<(), SurrealCliError> {
    transfer(
        binary,
        "export",
        endpoint,
        login,
        &["--users", "false"],
        file,
    )
    .await
}

/// `surreal import` of `file` into Muster's database. Any non-zero exit is a failure, even
/// though the statements that didn't fail were applied.
pub(crate) async fn import(
    binary: &Path,
    endpoint: &Endpoint,
    login: Login<'_>,
    file: &Path,
) -> Result<(), SurrealCliError> {
    transfer(binary, "import", endpoint, login, &[], file).await
}

async fn transfer(
    binary: &Path,
    name: &'static str,
    endpoint: &Endpoint,
    login: Login<'_>,
    options: &[&str],
    file: &Path,
) -> Result<(), SurrealCliError> {
    let mut surreal = command(binary);
    surreal
        .arg(name)
        .args(["--endpoint", &endpoint.http_url()])
        .args(["--namespace", NAMESPACE, "--database", DATABASE]);
    let (level, user, password) = match login {
        Login::Root { password } => ("root", ROOT_USER, password),
        Login::Database { user, password } => ("database", user, password),
    };
    surreal
        .args(["--auth-level", level])
        .env("SURREAL_USER", user)
        .env("SURREAL_PASS", password)
        .args(options)
        .arg(file);
    let output = surreal
        .output()
        .await
        .map_err(|source| SurrealCliError::Run {
            binary: binary.to_owned(),
            source,
        })?;
    if output.status.success() {
        return Ok(());
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let kept = lines[lines.len().saturating_sub(KEPT_LINES)..].join("\n");
    Err(SurrealCliError::Failed {
        command: name,
        status: output.status,
        output: redact(&kept),
    })
}

/// `text` with every run of 64 or more hexadecimal digits replaced: a claim token or a
/// token hash, which a parse error would quote from an export.
fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        out.push_str(if run.len() >= 64 { "<redacted>" } else { run });
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_hexdigit() {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// The last lines a server printed.
type Log = Arc<Mutex<VecDeque<String>>>;

/// Keeps the last lines of `stream` in `log`.
fn keep(stream: impl AsyncRead + Unpin + Send + 'static, log: Log) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
            if log.len() == KEPT_LINES {
                log.pop_front();
            }
            log.push_back(line);
        }
    });
}

/// A `surreal start memory` on loopback, with a root password only this process knows. It is
/// killed, by its own process id, when it is stopped or dropped, and on Linux when this
/// process dies.
#[derive(Debug)]
pub(crate) struct ThrowawayServer {
    child: Child,
    port: u16,
    root: Password,
}

/// The throwaway server's root password. `Debug` never prints it.
struct Password(String);

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(<redacted>)")
    }
}

impl ThrowawayServer {
    /// Starts one on a free port of [`SERVER_PORTS`] and waits until it answers.
    pub(crate) async fn start(binary: &Path) -> Result<Self, SurrealCliError> {
        let mut last = SurrealCliError::NoPort;
        for _ in 0..START_ATTEMPTS {
            let port = free_port()?;
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).map_err(SurrealCliError::Random)?;
            let root = Password(hex::encode(bytes));
            let mut child = server_command(binary)
                .args(["start", "--bind", &format!("127.0.0.1:{port}")])
                .args(["--log", "warn"])
                .args(SERVER_FLAGS)
                .arg("memory")
                .env("SURREAL_USER", ROOT_USER)
                .env("SURREAL_PASS", &root.0)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                // Out of the terminal's process group: SurrealDB stops on SIGHUP and SIGINT
                // even when it was started ignoring them, as under `nohup`.
                .process_group(0)
                .spawn()
                .map_err(|source| SurrealCliError::Run {
                    binary: binary.to_owned(),
                    source,
                })?;
            let log = Log::default();
            if let Some(stdout) = child.stdout.take() {
                keep(stdout, Arc::clone(&log));
            }
            if let Some(stderr) = child.stderr.take() {
                keep(stderr, Arc::clone(&log));
            }
            let mut server = Self { child, port, root };
            if server.ready().await {
                return Ok(server);
            }
            server.stop().await;
            let log = log.lock().unwrap_or_else(PoisonError::into_inner);
            last = SurrealCliError::NotReady {
                log: redact(&log.iter().cloned().collect::<Vec<_>>().join("\n")),
            };
        }
        Err(last)
    }

    /// Whether the server answers a sign-in with its own password before it exits or the
    /// wait runs out. Another server that took the port first would refuse it.
    async fn ready(&mut self) -> bool {
        let deadline = Instant::now() + READY_TIMEOUT;
        while Instant::now() < deadline {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return false;
            }
            if Sql::root(&self.endpoint(), ROOT_USER, self.root_password())
                .await
                .is_ok()
            {
                return true;
            }
            sleep(Duration::from_millis(25)).await;
        }
        false
    }

    /// Where it listens.
    pub(crate) fn endpoint(&self) -> Endpoint {
        Endpoint::loopback(self.port)
    }

    /// Its port.
    #[cfg(test)]
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// Its process id.
    #[cfg(test)]
    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Its root user's password.
    pub(crate) fn root_password(&self) -> &str {
        &self.root.0
    }

    /// Kills it and waits until it is gone.
    pub(crate) async fn stop(mut self) {
        // It holds nothing worth a clean shutdown; an error means it has exited already.
        self.child.kill().await.ok();
    }
}

/// A port of [`SERVER_PORTS`] that nothing listens on now.
fn free_port() -> Result<u16, SurrealCliError> {
    let span = SERVER_PORTS.end - SERVER_PORTS.start;
    for _ in 0..64 {
        let mut bytes = [0u8; 2];
        getrandom::fill(&mut bytes).map_err(SurrealCliError::Random)?;
        let port = SERVER_PORTS.start + u16::from_le_bytes(bytes) % span;
        if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return Ok(port);
        }
    }
    Err(SurrealCliError::NoPort)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngSeed};

    use super::*;

    fn env(surreal_bin: Option<&str>) -> Env {
        Env::from_vars(|name| {
            surreal_bin
                .filter(|_| name == crate::admin::env::SURREAL_BIN_ENV)
                .map(OsString::from)
        })
    }

    #[test]
    fn the_named_binary_wins_and_the_pinned_version_is_the_testkits() {
        assert_eq!(binary(&env(Some("/x/surreal"))), Path::new("/x/surreal"));
        let fallback = binary(&env(None));
        assert!(
            fallback == Path::new("surreal") || fallback == Path::new("/opt/muster/surreal-4.0.1"),
            "{}",
            fallback.display()
        );
        assert_eq!(SURREAL_VERSION, muster_testkit::surreal::PINNED_VERSION);
        assert_eq!(SERVER_FLAGS, muster_testkit::surreal::SERVER_FLAGS);
    }

    #[test]
    fn token_shaped_text_is_redacted_and_the_rest_kept() {
        let token = "0123456789abcdef".repeat(4);
        let line = format!("--> [11:60] token: '{token}', id: task:['uwb', 17] cafe");
        assert_eq!(
            redact(&line),
            "--> [11:60] token: '<redacted>', id: task:['uwb', 17] cafe"
        );
        assert_eq!(redact(&token), "<redacted>");
        assert_eq!(redact(&token[..63]), token[..63]);
        assert_eq!(redact(&format!("{token}{token}")), "<redacted>");
        assert_eq!(redact(""), "");
    }

    proptest! {
        #![proptest_config(Config {
            rng_seed: RngSeed::Fixed(0xD5_0001),
            ..Config::default()
        })]

        /// Whatever surrounds it, no run of 64 hexadecimal digits survives.
        #[test]
        fn no_token_survives_redaction(
            before in "\\PC{0,40}",
            token in "[0-9a-fA-F]{64,80}",
            after in "\\PC{0,40}",
        ) {
            let out = redact(&format!("{before} {token} {after}"));
            prop_assert!(!out.contains(&token), "{out}");
            let longest = out
                .split(|c: char| !c.is_ascii_hexdigit())
                .map(str::len)
                .max()
                .unwrap_or(0);
            prop_assert!(longest < 64, "{out}");
        }
    }

    #[test]
    fn a_free_port_is_in_musters_block() {
        for _ in 0..32 {
            let port = free_port().unwrap();
            assert!(SERVER_PORTS.contains(&port), "{port}");
        }
    }
}
