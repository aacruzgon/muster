//! `muster show`: one task with its links, claim, notes and history.
//!
//! A stub: C2 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use super::Context;
use crate::cli::ShowArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until C2 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context, _args: &ShowArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "show" })
}
