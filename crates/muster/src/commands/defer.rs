//! `muster defer`: hide an open task from ready until a date.
//!
//! A stub: C2 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use super::Context;
use crate::cli::DeferArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until C2 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context, _args: &DeferArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "defer" })
}
