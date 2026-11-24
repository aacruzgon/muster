//! `muster list`: the filtered task list.
//!
//! A stub: C2 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use super::Context;
use crate::cli::ListArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until C2 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context, _args: &ListArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "list" })
}
