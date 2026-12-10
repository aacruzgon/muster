//! `muster watch`: subscribe the calling agent to notices.
//!
//! A stub: R4 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use super::Context;
use crate::cli::WatchArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until R4 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context, _args: &WatchArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "watch" })
}
