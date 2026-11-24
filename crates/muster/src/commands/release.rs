//! `muster release`: give a task back to ready.
//!
//! A stub: C2 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use super::Context;
use crate::cli::ReleaseArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until C2 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context, _args: &ReleaseArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "release" })
}
