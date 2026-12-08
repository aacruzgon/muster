//! Muster's build tasks, run as `cargo xtask <task>` (the alias is in
//! `.cargo/config.toml`).
//!
//! - [`openapi`]: writes `openapi.yaml`, the `/v1` contract (ADR 0002), or checks it.
//! - [`deploy`]: task O1's, in Phase 2; declared here so O1 fills only its file.

mod deploy;
mod openapi;

use clap::{Parser, Subcommand};

/// Muster's build tasks.
#[derive(Debug, Parser)]
#[command(name = "cargo xtask", bin_name = "cargo xtask")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Write openapi.yaml from muster-api's types, or check that it is up to date.
    Openapi(openapi::Args),
    /// Install a new build on the PC and the Mac (not built yet: roadmap O1).
    Deploy(deploy::Args),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().task {
        Task::Openapi(args) => openapi::run(&args),
        Task::Deploy(args) => deploy::run(&args),
    }
}
