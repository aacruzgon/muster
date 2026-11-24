//! `muster link A KIND B`: add an edge.
//!
//! The server refuses an edge that would make a cycle, join a task to itself, give a task
//! a second parent, or that exists already (exit 1).

use muster_api::{LinkBody, LinkView};
use muster_core::LinkKind;

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::{LinkArgs, LinkKindArg};
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with.
pub fn run(ctx: &Context, args: &LinkArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

/// The edge's kind as the API spells it.
pub(super) const fn kind(k: LinkKindArg) -> LinkKind {
    match k {
        LinkKindArg::Blocks => LinkKind::Blocks,
        LinkKindArg::ParentOf => LinkKind::ParentOf,
        LinkKindArg::RelatesTo => LinkKind::RelatesTo,
        LinkKindArg::Duplicates => LinkKind::Duplicates,
    }
}

pub(super) fn execute(ctx: &Context, args: &LinkArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let body = LinkBody {
        kind: kind(args.kind),
        to: args.to.clone(),
    };
    let link: LinkView = shared::post(ctx, &shared::task_path(&args.from, "/links"), &body)?;
    host.emit(ctx.output, &link, |out| {
        writeln!(out, "linked {}", format::link_text(&link))
    })
}

#[cfg(test)]
mod tests {
    use muster_api::{LinkView, TaskDetail};
    use muster_core::{ExitCode, LinkKind};

    use crate::commands::shared::testing::Rig;

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        for t in ["a", "b", "c"] {
            rig.create("uwb", t);
        }
        rig
    }

    #[test]
    fn adds_an_edge_of_each_kind() {
        let rig = rig();
        for (kind, from, to) in [
            ("blocks", "uwb-1", "uwb-2"),
            ("parent_of", "uwb-1", "uwb-3"),
            ("relates_to", "uwb-2", "uwb-3"),
            ("duplicates", "uwb-3", "uwb-2"),
        ] {
            let l: LinkView = rig.run(&["--json", "link", from, kind, to]).json();
            assert_eq!(
                (l.from.to_string(), l.to.to_string()),
                (from.to_owned(), to.to_owned())
            );
            assert_eq!(serde_json::to_value(l.kind).unwrap(), kind);
        }
        let d: TaskDetail = rig.run(&["--json", "show", "uwb-2"]).json();
        assert_eq!(d.links.len(), 3);
        assert_eq!(
            rig.run(&["link", "uwb-2", "blocks", "uwb-3"]).out(),
            "linked uwb-2 blocks uwb-3\n"
        );
    }

    #[test]
    fn a_cycle_a_self_link_and_a_second_parent_are_refused_as_bad_input() {
        let rig = rig();
        rig.run(&["link", "uwb-1", "blocks", "uwb-2"]).out();
        rig.run(&["link", "uwb-2", "blocks", "uwb-3"]).out();
        for args in [
            &["link", "uwb-3", "blocks", "uwb-1"][..],
            &["link", "uwb-1", "blocks", "uwb-1"],
            &["link", "uwb-1", "blocks", "uwb-2"],
        ] {
            assert_eq!(rig.run(args).code(), ExitCode::BadInput, "{args:?}");
        }
        rig.run(&["link", "uwb-1", "parent_of", "uwb-3"]).out();
        assert_eq!(
            rig.run(&["link", "uwb-2", "parent_of", "uwb-3"]).code(),
            ExitCode::BadInput
        );
        assert_eq!(
            rig.run(&["link", "uwb-1", "blocks", "uwb-9"]).code(),
            ExitCode::NotFound
        );
    }

    #[test]
    fn the_kinds_map_one_to_one() {
        use crate::cli::LinkKindArg::{Blocks, Duplicates, ParentOf, RelatesTo};
        assert_eq!(super::kind(Blocks), LinkKind::Blocks);
        assert_eq!(super::kind(ParentOf), LinkKind::ParentOf);
        assert_eq!(super::kind(RelatesTo), LinkKind::RelatesTo);
        assert_eq!(super::kind(Duplicates), LinkKind::Duplicates);
    }
}
