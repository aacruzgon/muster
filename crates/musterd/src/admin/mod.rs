//! `musterd admin`: administration on the PC, task D5 (docs/cli-and-api.md,
//! "Administration"). Commands marked "socket" talk to the running `musterd` over
//! `$XDG_RUNTIME_DIR/musterd/admin.sock`; the others connect to SurrealDB directly.
//!
//! D1 declares the subcommands and their dispatch, so D5 fills [`run`] and this directory
//! without editing `lib.rs` or `main.rs`. D5 may add subcommands here and in its own
//! modules.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Subcommand;
use muster_core::Machine;

/// `musterd admin`.
#[derive(Debug, Subcommand)]
pub enum Admin {
    /// Apply the missing schema migrations in order, after taking an export (direct,
    /// as `muster_admin`).
    Migrate,
    /// Check a restored database: counts match the manifest, every edge points at a
    /// task, no task is in progress without a claim (direct, as `muster_admin`).
    Verify {
        /// The export's manifest.
        #[arg(long)]
        manifest: PathBuf,
    },
    /// Expire every claim (socket; `--direct` while `musterd` is stopped, as
    /// `muster_admin`).
    ExpireAll {
        /// Connect to SurrealDB directly; for a restore, while `musterd` is stopped.
        #[arg(long)]
        direct: bool,
    },
    /// Import a plaintext export into an in-memory SurrealDB and run `verify` on it.
    RestoreTest {
        /// The export.
        file: PathBuf,
        /// Its manifest.
        #[arg(long)]
        manifest: PathBuf,
    },
    /// Define the `musterd`, `muster_admin` and `muster_backup` database users from
    /// their password files, as root: at setup, and after every restore (direct, as
    /// root, with `/etc/muster/root.pass`).
    DefineUsers,
    /// Machine tokens.
    #[command(subcommand)]
    Token(TokenCommand),
}

/// `musterd admin token`.
#[derive(Debug, Subcommand)]
pub enum TokenCommand {
    /// Issue a new token for a machine; the old one stops working at once (socket).
    Rotate {
        /// The machine, such as `mac`.
        machine: Machine,
    },
}

/// Runs an admin command. `config` is the path of `musterd.toml`.
///
/// # Errors
/// Until D5, always: the commands aren't built.
pub fn run(command: &Admin, config: &Path) -> anyhow::Result<ExitCode> {
    let _ = config;
    anyhow::bail!("`musterd admin` isn't built yet (roadmap task D5): {command:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_isnt_built_says_so_and_fails() {
        let err = run(&Admin::Migrate, Path::new("musterd.toml")).unwrap_err();
        assert!(err.to_string().contains("D5"), "{err}");
    }
}
