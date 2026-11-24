//! `musterd`: the Muster server on the Debian PC (docs/operations.md). Phase 1 builds
//! it; for now it declares its configuration and refuses to start.

use std::net::SocketAddr;
use std::path::PathBuf;

use jiff::SignedDuration;
use muster_core::LeasePolicy;
use serde::Deserialize;

/// `~/.config/muster/musterd.toml` (docs/operations.md, "Configuration").
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "declared ahead of Phase 1, which reads it")]
struct Config {
    /// The tailnet address to serve the API on, such as `100.99.23.103:7070`.
    bind: SocketAddr,
    /// SurrealDB's address on loopback.
    database_url: String,
    /// The database user; its password comes from systemd's `LoadCredential=`.
    database_user: String,
    /// Lease lengths and intervals.
    #[serde(default)]
    leases: LeasePolicy,
    /// How long the notifier batches changes.
    notifier_batch: SignedDuration,
    /// Where hourly exports go.
    export_dir: PathBuf,
    /// The age public key exports are encrypted to.
    backup_recipient: String,
}

fn main() -> std::process::ExitCode {
    eprintln!("musterd: not built yet; see docs/roadmap.md");
    std::process::ExitCode::FAILURE
}
