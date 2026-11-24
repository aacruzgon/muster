//! `muster schema`: the JSON Schema of a command's `--json` output.
//!
//! A stub: C3 builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use crate::cli::SchemaArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until C3 builds it, always [`CliError::NotBuilt`].
pub fn run(_args: &SchemaArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "schema" })
}
