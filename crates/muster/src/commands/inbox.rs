//! `muster inbox`: the calling agent's notices.
//!
//! A stub: R4 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`] (K11); this file is all that task edits.

use super::Context;
use crate::cli::InboxArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until R4 builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context, _args: &InboxArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "inbox" })
}
