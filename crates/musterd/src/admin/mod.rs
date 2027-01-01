//! `musterd admin`: administration on the PC, task D5 (docs/cli-and-api.md,
//! "Administration"). Commands marked "socket" talk to the running `musterd` over
//! `$XDG_RUNTIME_DIR/musterd/admin.sock`; the others connect to SurrealDB directly.
//!
//! D1 declares the subcommands and their dispatch, so D5 fills [`run`] and this directory
//! without editing `lib.rs` or `main.rs`. D5 may add subcommands here and in its own
//! modules.
//!
//! | Command | Module | Connects |
//! | --- | --- | --- |
//! | `migrate` | `migrate` | as `muster_admin`, with `musterd` stopped |
//! | `verify` | `verify` | as `muster_admin`, with `musterd` stopped |
//! | `expire-all` | `expire` | the socket, or `--direct` as `muster_admin` |
//! | `restore-test` | `restore_test` | a throwaway server of its own |
//! | `define-users` | `define_users` | as root |
//! | `token rotate` | `tokens` | the socket |
//!
//! A command ends in the exit code `muster` gives the same trouble: 0, 1 for bad input or a
//! refused rule, 5 busy, 6 for a server that can't be reached (`musterd` or SurrealDB), and
//! 9 when records don't add up, a failed `verify` included.

mod archive;
mod define_users;
mod env;
mod error;
mod expire;
mod migrate;
mod restore_test;
mod socket;
mod sql;
mod surreal_cli;
mod tokens;
mod verify;

#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::fmt;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context;
use clap::Subcommand;
use muster_core::{ExitCode as Exit, Machine, TaskId};
use muster_store::{ConnectOptions, Credentials, Password, Store};

pub use tokens::load_machine_tokens;
pub use verify::Manifest;

use crate::auth::MachineTokens;
use crate::config::{Config, expand_home};
use crate::{AppState, PasswordFileError, Secret, read_password};
use define_users::DatabaseUser;
pub(crate) use env::Env;
use error::AdminError;
use sql::Endpoint;

pub(crate) use socket::bind_api;

/// The namespace Muster's database is in (docs/security.md).
const NAMESPACE: &str = "muster";
/// Muster's database.
const DATABASE: &str = "main";
/// SurrealDB's root user, as the unit creates it (docs/operations.md).
const ROOT_USER: &str = "root";

/// `musterd admin`.
#[derive(Debug, Subcommand)]
pub enum Admin {
    /// Apply the missing schema migrations in order, after taking an export (direct,
    /// as `muster_admin`). Refused while `musterd` runs.
    Migrate,
    /// Check a restored database: counts match the manifest, every field fits the schema,
    /// every edge points at a task, no task is in progress without a claim (direct, as
    /// `muster_admin`). Refused while `musterd` runs. An older-schema manifest is skipped, not
    /// verified (exit 7).
    Verify {
        /// The export's manifest.
        #[arg(long)]
        manifest: PathBuf,
    },
    /// Expire every claim, a task at a time (socket; `--direct` while `musterd` is stopped,
    /// as `muster_admin`). After a failure, run it again to end the rest.
    ExpireAll {
        /// Connect to SurrealDB directly; for a restore, while `musterd` is stopped.
        #[arg(long)]
        direct: bool,
    },
    /// Import a plaintext export into an in-memory SurrealDB and run `verify` on it.
    /// An older-schema manifest is skipped, not verified (exit 7).
    RestoreTest {
        /// The export.
        file: PathBuf,
        /// Its manifest.
        #[arg(long)]
        manifest: PathBuf,
    },
    /// Define the `musterd`, `muster_admin` and `muster_backup` database users from
    /// their password files, as root: at setup, and after every restore (direct, as
    /// root, with `/etc/muster/root.pass` or `--root-password-file`).
    ///
    /// With root's `/etc/muster/root.pass`, run it with `sudo`, and name your
    /// `musterd.toml` with `--config`: `musterd.pass`, `admin.pass` and `backup.pass` are
    /// read from its directory.
    DefineUsers {
        /// Read SurrealDB's root password from this file instead of
        /// `/etc/muster/root.pass`: a single-user install keeps it in its own mode-700
        /// configuration directory, and needs no `sudo` (docs/quickstart-macos.md). A
        /// leading `~/` is your home directory.
        #[arg(long, value_name = "FILE")]
        root_password_file: Option<PathBuf>,
    },
    /// Machine tokens.
    #[command(subcommand)]
    Token(TokenCommand),
    /// The event archive's two steps: select the events past the 365-day retention, then
    /// delete them once they are archived (socket; `--direct` while `musterd` is stopped, as
    /// `muster_admin`).
    #[command(subcommand)]
    ArchiveEvents(ArchiveEventsCommand),
}

/// `musterd admin archive-events` (docs/backup-and-recovery.md, "Event retention").
#[derive(Debug, Subcommand)]
pub enum ArchiveEventsCommand {
    /// Writes archivable events, by `musterd`'s clock, as JSON Lines to `--out` (mode 0600),
    /// and prints a JSON summary: the cut-off, how many, whether more may be left, and the
    /// task they start from. Changes nothing.
    Select {
        /// Where to write the events.
        #[arg(long)]
        out: PathBuf,
        /// The most events to select, capped at 1000; fewer if they don't fit in one reply.
        #[arg(long, default_value = "1000")]
        limit: NonZeroU32,
        /// The task to go on from: the `next` of the summary before. Without it, from the start.
        #[arg(long, value_name = "TASK")]
        from: Option<TaskId>,
        /// Connect to SurrealDB directly while `musterd` is stopped.
        #[arg(long)]
        direct: bool,
    },
    /// Deletes the events named in `--ids-file`, a JSON array of event ids already written
    /// to an archive, by one cut-off from `musterd`'s clock; prints how many it deleted.
    Delete {
        /// The JSON array of event ids.
        #[arg(long)]
        ids_file: PathBuf,
        /// Connect to SurrealDB directly while `musterd` is stopped.
        #[arg(long)]
        direct: bool,
    },
}

/// `musterd admin token`.
#[derive(Debug, Subcommand)]
pub enum TokenCommand {
    /// Issue a new token for a machine; the old one stops working at once (socket).
    ///
    /// The token is printed alone on standard output, and nowhere else.
    Rotate {
        /// The machine, such as `mac`.
        machine: Machine,
    },
}

/// What the direct commands read from `musterd.toml` and its directory.
#[derive(Debug)]
struct Setup {
    config: Config,
    /// The configuration file's directory, where the password files are.
    directory: PathBuf,
}

impl Setup {
    fn load(path: &Path, env: &Env) -> Result<Self, AdminError> {
        let path = expand_home(path, env.home.as_deref())?;
        let config = Config::load(&path)?;
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_owned();
        Ok(Self { config, directory })
    }

    /// Where SurrealDB listens.
    fn endpoint(&self) -> Result<Endpoint, AdminError> {
        Ok(Endpoint::parse(&self.config.database_url).map_err(sql::SqlError::from)?)
    }

    /// `user`'s password, from its file beside the configuration.
    fn password(&self, user: DatabaseUser) -> Result<Secret, PasswordFileError> {
        read_password(&self.directory.join(user.password_file))
    }

    /// How the store connects to Muster's database as `user`.
    fn connect_options(&self, user: DatabaseUser, password: &Secret) -> ConnectOptions {
        ConnectOptions::new(
            self.config.database_url.as_str(),
            NAMESPACE,
            DATABASE,
            Credentials::Database {
                username: user.name.to_owned(),
                password: Password::new(password.expose()),
            },
        )
    }
}

/// Writes one line of a command's output.
fn write_line(out: &mut impl Write, line: fmt::Arguments<'_>) -> Result<(), AdminError> {
    writeln!(out, "{line}").map_err(AdminError::Output)
}

/// Carries `command` out in `env`, writing its output to `out` and what isn't output to
/// `notes`.
async fn execute(
    command: &Admin,
    config: &Path,
    env: &Env,
    out: &mut impl Write,
    notes: &mut impl Write,
) -> Result<(), AdminError> {
    let setup = || Setup::load(config, env);
    match command {
        Admin::Migrate => migrate::run(&setup()?, env, out).await,
        Admin::Verify { manifest } => verify::command(&setup()?, env, manifest, out).await,
        Admin::ExpireAll { direct: true } => expire::direct(&setup()?, env, out).await,
        Admin::ExpireAll { direct: false } => expire::over_socket(env, out).await,
        Admin::RestoreTest { file, manifest } => restore_test::run(env, file, manifest, out).await,
        Admin::DefineUsers { root_password_file } => {
            let root = match root_password_file {
                Some(path) => expand_home(path, env.home.as_deref())?,
                None => env.root_password_file.clone(),
            };
            define_users::run(&setup()?, &root, out).await
        }
        Admin::Token(TokenCommand::Rotate { machine }) => {
            tokens::command(env, machine, out, notes).await
        }
        Admin::ArchiveEvents(ArchiveEventsCommand::Select {
            out: out_path,
            limit,
            from,
            direct: true,
        }) => archive::select_direct(&setup()?, env, out_path, from.clone(), *limit, out).await,
        Admin::ArchiveEvents(ArchiveEventsCommand::Select {
            out: out_path,
            limit,
            from,
            direct: false,
        }) => archive::select_over_socket(env, out_path, from.clone(), *limit, out).await,
        Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file,
            direct: true,
        }) => archive::delete_direct(&setup()?, env, ids_file, out).await,
        Admin::ArchiveEvents(ArchiveEventsCommand::Delete {
            ids_file,
            direct: false,
        }) => archive::delete_over_socket(env, ids_file, out).await,
    }
}

/// Runs an admin command. `config` is the path of `musterd.toml`.
///
/// A command that fails with exit code 1 is the returned error, which `musterd` prints; one
/// that fails with another code is printed here and ends in it.
///
/// # Errors
/// When the command fails with bad input or a refused rule, or the runtime can't start.
pub fn run(command: &Admin, config: &Path) -> anyhow::Result<ExitCode> {
    run_in(&Env::from_process(), command, config)
}

/// [`run`] in the surroundings `env`.
pub(crate) fn run_in(env: &Env, command: &Admin, config: &Path) -> anyhow::Result<ExitCode> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;
    let result = runtime.block_on(execute(
        command,
        config,
        env,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    ));
    ended(result)
}

/// How the process ends after a command.
fn ended(result: Result<(), AdminError>) -> anyhow::Result<ExitCode> {
    match result {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(error) => match error.exit_code() {
            Exit::BadInput => Err(error.into()),
            code => {
                eprintln!("musterd: {:#}", anyhow::Error::new(error));
                Ok(ExitCode::from(code.code()))
            }
        },
    }
}

/// The admin socket (`$XDG_RUNTIME_DIR/musterd/admin.sock`), bound before `musterd`
/// connects to SurrealDB so `migrate`, `verify` and `expire-all --direct` see the server as
/// running throughout startup.
///
/// While `musterd` connects and checks the schema, [`AdminSocket::serve_starting`] answers
/// socket requests (`expire-all`, `token rotate`) with exit 6 ("starting"). Once the store
/// is ready, [`AdminSocket::serve`] serves full requests on the same listener with no gap.
/// Dropping the socket removes its file unless another server has replaced it.
#[derive(Debug)]
pub struct AdminSocket {
    bound: Option<socket::BoundSocket>,
}

impl AdminSocket {
    /// Binds `$XDG_RUNTIME_DIR/musterd/admin.sock` (for an unset or relative runtime
    /// directory, `/run/user/<uid>` on Linux when it is this user's, else `~/.local/run`).
    /// It replaces a stale socket and waits while another
    /// server or admin command holds the lock.
    ///
    /// Without an absolute runtime or home directory, logs an error and returns an inactive
    /// socket whose serve futures wait forever.
    ///
    /// # Errors
    /// When the socket can't be set up or its path is occupied by a live socket or another
    /// kind of file.
    pub async fn bind() -> anyhow::Result<Self> {
        Self::bind_in(&Env::from_process()).await
    }

    /// Binds `<runtime_dir>/musterd/admin.sock` in an explicit runtime directory, for tests
    /// that isolate the socket from the host's `$XDG_RUNTIME_DIR`.
    ///
    /// # Errors
    /// When the socket can't be set up or its path is occupied by a live socket or another
    /// kind of file.
    pub async fn bind_in_dir(runtime_dir: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            bound: Some(socket::bind(&socket::socket_path(runtime_dir)).await?),
        })
    }

    pub(crate) async fn bind_in(env: &Env) -> anyhow::Result<Self> {
        match socket::path_in(env) {
            Ok(path) => Ok(Self {
                bound: Some(socket::bind(&path).await?),
            }),
            Err(error) => {
                tracing::error!(%error, "serving no admin socket");
                Ok(Self { bound: None })
            }
        }
    }

    /// Answers socket requests with `"starting"` (exit 6) while probes still see `musterd`
    /// as running. Never returns; drop it once the store is ready and pass the same
    /// [`AdminSocket`] to [`AdminSocket::serve`].
    pub async fn serve_starting(&mut self) -> Infallible {
        match &mut self.bound {
            Some(bound) => bound.serve_starting().await,
            None => std::future::pending().await,
        }
    }

    /// Serves full admin requests on the bound socket until dropped, which removes the
    /// socket file. Never returns.
    ///
    /// # Errors
    /// Never returns an error once bound; the `Result` matches the server's background-task
    /// signature.
    pub async fn serve<S: Store + 'static>(
        self,
        state: AppState<S>,
        tokens: Arc<MachineTokens>,
    ) -> anyhow::Result<()> {
        match self.bound {
            Some(bound) => match bound.serve(state, tokens).await {},
            None => std::future::pending().await,
        }
    }
}

/// The admin socket, `$XDG_RUNTIME_DIR/musterd/admin.sock`, served by the running
/// `musterd` beside the API (docs/topology.md, "Addresses and ports"): `expire-all` over
/// the store, and `token rotate`, which swaps a hash in `tokens` (the API's own, so the old
/// token stops working at once) and in the file. [`crate::serve_with_store`] runs it beside
/// the API and drops it when the API stops, which removes the socket; if it returns first,
/// with an error or without, the server stops too.
///
/// When systemd doesn't supply an absolute `XDG_RUNTIME_DIR`, the socket lives under
/// `/run/user/<uid>` on Linux when that is this user's directory, else `~/.local/run`. While another process holds the admin lock, the server waits for it to
/// finish.
///
/// # Errors
/// When the socket can't be set up.
pub async fn serve_socket<S: Store + 'static>(
    state: AppState<S>,
    tokens: Arc<MachineTokens>,
) -> anyhow::Result<()> {
    serve_socket_in(&Env::from_process(), state, tokens).await
}

pub(crate) async fn serve_socket_in<S: Store + 'static>(
    env: &Env,
    state: AppState<S>,
    tokens: Arc<MachineTokens>,
) -> anyhow::Result<()> {
    AdminSocket::bind_in(env).await?.serve(state, tokens).await
}
