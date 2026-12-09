//! `cargo xtask deploy` (docs/operations.md, "Install and update"): task O1, Phase 2
//! (docs/roadmap.md). O1 fills this file.

/// `cargo xtask deploy`'s arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct Args {}

/// Refuses, until O1.
pub(crate) fn run(_: &Args) -> anyhow::Result<()> {
    anyhow::bail!("deploy isn't built yet (roadmap task O1)")
}
