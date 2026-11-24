//! `muster doctor`: health checks.
//!
//! A stub: O2 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use super::Context;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until O2 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "doctor" })
}
