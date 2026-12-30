//! Muster's build tasks, run as `cargo xtask <task>` (the alias is in
//! `.cargo/config.toml`).
//!
//! - [`openapi`]: writes `openapi.yaml`, the `/v1` contract (ADR 0002), or checks it.
//! - [`deploy`]: installs `HEAD` on the server and the Mac (task O1).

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
    /// Install HEAD on the server and the Mac: build, stop musterd, migrate, start it and wait
    /// for /readyz.
    Deploy(Box<deploy::Args>),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().task {
        Task::Openapi(args) => openapi::run(&args),
        Task::Deploy(args) => deploy::run(&args),
    }
}
