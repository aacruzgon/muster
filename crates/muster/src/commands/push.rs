//! `muster push`: set or clear the calling agent's push target.
//!
//! A stub: R4 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`] (K11); this file is all that task edits.

use super::Context;
use crate::cli::PushArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until R4 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context, _args: &PushArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "push" })
}
