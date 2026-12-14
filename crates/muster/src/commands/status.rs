//! `muster status`: whether `musterd` answers, and which versions it speaks.
//!
//! A server that can't be reached ends in exit 6, and one that no longer supports this
//! CLI in exit 7, both before anything is printed.

use muster_api::ServerStatus;

use super::Context;
use super::shared::{self, Host, format};
use crate::error::CliError;

/// This CLI's version.
const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Runs the command.
///
/// # Errors
/// What the request fails with.
pub fn run(ctx: &Context) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, host))
}

pub(super) fn execute(ctx: &Context, host: &mut Host<'_>) -> Result<(), CliError> {
    let status: ServerStatus = shared::get(ctx, "/status", &[])?;
    host.emit(ctx.output, &status, |out| {
        format::status(out, &status, CLI_VERSION)
    })
}

#[cfg(test)]
mod tests {
    use muster_api::ServerStatus;

    use crate::commands::shared::testing::Rig;

    #[test]
    fn prints_the_servers_versions() {
        let rig = Rig::new();
        let s: ServerStatus = rig.run(&["--json", "status"]).json();
        assert_eq!(s.api_version, 1);
        assert_eq!(s.min_cli_version, "0.2.0");
        let out = rig.run(&["status"]);
        let out = out.out();
        assert!(out.contains("API v1"), "{out}");
        assert!(
            out.contains(&format!("this CLI is {}", env!("CARGO_PKG_VERSION"))),
            "{out}"
        );
    }
}
