//! `muster close`: close a task with an outcome and a report.
//!
//! A stub: C2 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use super::Context;
use crate::cli::CloseArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until C2 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context, _args: &CloseArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "close" })
}
