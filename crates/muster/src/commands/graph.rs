//! `muster graph`: what blocks a task and what it blocks.
//!
//! A stub: a Phase 4 task (docs/roadmap.md: `import` and `graph` are Phase 4's) builds it (docs/roadmap.md). Its arguments are declared in
//! [`crate::cli`]; this file is all that task edits.

use super::Context;
use crate::cli::GraphArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// Until a Phase 4 task (docs/roadmap.md: `import` and `graph` are Phase 4's) builds it, always [`CliError::NotBuilt`].
pub fn run(_ctx: &Context, _args: &GraphArgs) -> Result<(), CliError> {
    Err(CliError::NotBuilt { command: "graph" })
}
