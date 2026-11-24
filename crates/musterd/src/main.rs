//! `musterd`: the Muster server on the Debian PC (docs/operations.md), and
//! `musterd admin`, the administration commands that need the store
//! (docs/cli-and-api.md, "Administration"). Phase 1 builds it; for now it declares
//! its configuration and command surface, and refuses to start.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use jiff::SignedDuration;
use muster_core::{LeasePolicy, Machine};
use serde::Deserialize;

/// `~/.config/muster/musterd.toml` (docs/operations.md, "Configuration"). Backup
/// settings aren't here: `muster-backup.timer` owns the exports.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "declared ahead of Phase 1, which reads it")]
struct Config {
    /// The tailnet address to serve the API on, such as `100.99.23.103:7070`.
    bind: SocketAddr,
    /// The Tailscale nodes allowed to connect, such as `alans-macbook-pro` and
    /// `acruzdebian`.
    allowed_peers: Vec<String>,
    /// The file of machine-token hashes, `~/.local/state/musterd/machine-tokens.toml`
    /// (the unit's `StateDirectory=`: `~/.config/muster` is read-only to `musterd`).
    machine_tokens: PathBuf,
    /// SurrealDB's address on loopback.
    database_url: String,
    /// The database user; its password comes from systemd's `LoadCredential=`.
    database_user: String,
    /// Lease lengths and intervals; each defaults on its own.
    #[serde(default)]
    leases: LeasePolicy,
    /// How long the notifier batches changes.
    notifier_batch: SignedDuration,
}

/// The Muster server.
#[derive(Debug, Parser)]
#[command(name = "musterd", version)]
struct Cli {
    /// The configuration file.
    #[arg(long, global = true, default_value = "~/.config/muster/musterd.toml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the API, run the reaper and the notifier (the systemd unit's command).
    Serve,
    /// Administration on the PC.
    #[command(subcommand)]
    Admin(Admin),
}

/// `musterd admin`. Commands marked "socket" talk to the running `musterd` over
/// `$XDG_RUNTIME_DIR/musterd/admin.sock`; the others connect to SurrealDB directly.
#[derive(Debug, Subcommand)]
enum Admin {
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

#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Issue a new token for a machine; the old one stops working at once (socket).
    Rotate {
        /// The machine, such as `mac`.
        machine: Machine,
    },
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    eprintln!(
        "musterd: {:?} isn't built yet; see docs/roadmap.md",
        cli.command
    );
    std::process::ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_admin_surface_is_declared() {
        Cli::command().debug_assert();
        for args in [
            &["musterd", "serve"][..],
            &["musterd", "admin", "migrate"],
            &["musterd", "admin", "expire-all", "--direct"],
            &[
                "musterd",
                "admin",
                "restore-test",
                "x.surql",
                "--manifest",
                "m.json",
            ],
            &["musterd", "admin", "define-users"],
            &["musterd", "admin", "token", "rotate", "mac"],
        ] {
            Cli::try_parse_from(args).unwrap();
        }
    }

    #[test]
    fn a_partial_leases_table_is_accepted() {
        let toml_like = serde_json::json!({
            "bind": "100.99.23.103:7070",
            "allowed_peers": ["alans-macbook-pro", "acruzdebian"],
            "machine_tokens": "/home/acruzgon/.local/state/musterd/machine-tokens.toml",
            "database_url": "ws://127.0.0.1:8000",
            "database_user": "musterd",
            "leases": { "lease": "PT20M" },
            "notifier_batch": "PT5S",
        });
        let c: Config = serde_json::from_value(toml_like).unwrap();
        assert_eq!(c.leases.reaper_interval, SignedDuration::from_secs(30));
    }
}
