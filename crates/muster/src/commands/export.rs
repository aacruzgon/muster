//! `muster export`: tasks out as JSONL.
//!
//! A stub: B1 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use super::Context;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until B1 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "export" })
}
