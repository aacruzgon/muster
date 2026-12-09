//! `muster unlink A KIND B`: remove an edge.
//!
//! The server answers "no content"; `--json` prints the edge that was removed.

use muster_api::{LinkView, Method};

use super::Context;
use super::link::kind;
use super::shared::{self, Host, format};
use crate::cli::LinkArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with: exit 2 for an edge that doesn't exist.
pub fn run(ctx: &Context, args: &LinkArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(ctx: &Context, args: &LinkArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let kind = kind(args.kind);
    let edge = LinkView {
        kind: kind.into(),
        from: args.from.clone(),
        to: args.to.clone(),
    };
    let path = shared::task_path(&args.from, &format!("/links/{kind}/{}", edge.to));
    ctx.client.write_empty::<()>(Method::Delete, &path)?;
    host.emit(ctx.output, &edge, |out| {
        writeln!(out, "unlinked {}", format::link_text(&edge))
    })
}

#[cfg(test)]
mod tests {
    use muster_api::{LinkView, TaskDetail};
    use muster_core::ExitCode;

    use crate::commands::shared::testing::Rig;

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "a");
        rig.create("uwb", "b");
        rig.run(&["link", "uwb-1", "blocks", "uwb-2"]).out();
        rig.run(&["link", "uwb-1", "relates_to", "uwb-2"]).out();
        rig
    }

    #[test]
    fn removes_the_named_edge_only_and_json_prints_what_was_removed() {
        let rig = rig();
        let gone: LinkView = rig
            .run(&["--json", "unlink", "uwb-1", "blocks", "uwb-2"])
            .json();
        assert_eq!(gone.from.to_string(), "uwb-1");
        let d: TaskDetail = rig.run(&["--json", "show", "uwb-1"]).json();
        assert_eq!(d.links.len(), 1);
        assert_eq!(
            rig.run(&["unlink", "uwb-1", "relates_to", "uwb-2"]).out(),
            "unlinked uwb-1 relates_to uwb-2\n"
        );
    }

    #[test]
    fn an_edge_that_isnt_there_is_exit_2() {
        let rig = rig();
        assert_eq!(
            rig.run(&["unlink", "uwb-2", "blocks", "uwb-1"]).code(),
            ExitCode::NotFound
        );
        assert_eq!(
            rig.run(&["unlink", "uwb-1", "parent_of", "uwb-2"]).code(),
            ExitCode::NotFound
        );
    }
}
