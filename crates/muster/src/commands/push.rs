//! `muster push rex|webhook:NAME [--if-unset]` / `--off` / `--show`: set the calling agent's
//! push target, clear it so its notices only wait in its inbox, or show it (docs/notices.md,
//! "Push adapters"). With `--if-unset` the server sets it only if the agent has none, in one
//! transaction, and answers the target in force. A webhook must be one `musterd.toml`
//! defines, or it is bad input (exit 1).

use muster_api::{Growing, Method, PushBody, PushView};

use super::Context;
use super::shared::{self, Host};
use crate::cli::PushArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with.
pub fn run(ctx: &Context, args: &PushArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(ctx: &Context, args: &PushArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    // clap makes `--off`, `--show` and a target exclusive, and one of them present.
    let view = if args.show {
        ctx.client.read::<PushView>("/push", &[])?
    } else if let (Some(target), false) = (&args.target, args.off) {
        shared::post::<_, PushView>(
            ctx,
            "/push",
            &PushBody {
                target: target.clone(),
                if_unset: args.if_unset,
            },
        )?
    } else {
        ctx.client.write_empty::<()>(Method::Delete, "/push")?;
        PushView { target: None }
    };
    host.emit(ctx.output, &view, |out| match &view.target {
        Some(Growing::Known(target)) => {
            writeln!(out, "notices for {} are pushed to {target}", ctx.agent())
        }
        Some(Growing::Unknown(name)) => {
            writeln!(
                out,
                "notices for {} are pushed to {name} (unknown)",
                ctx.agent()
            )
        }
        None => writeln!(out, "notices for {} wait in the inbox only", ctx.agent()),
    })
}

#[cfg(test)]
mod tests {
    use muster_api::{Growing, PushView};
    use muster_core::ExitCode;

    use crate::commands::shared::testing::Rig;

    #[test]
    fn push_sets_and_clears_the_callers_target() {
        let rig = Rig::new();
        let view: PushView = rig.run(&["--json", "--agent", "w-1", "push", "rex"]).json();
        assert_eq!(view.target, Some(Growing::Known("rex".parse().unwrap())));
        let out = rig.run(&["--agent", "w-1", "push", "--off"]);
        assert_eq!(out.out(), "notices for mac:w-1 wait in the inbox only\n");
        let cleared: PushView = rig.run(&["--json", "push", "--off"]).json();
        assert_eq!(cleared.target, None);
    }

    #[test]
    fn show_reads_the_callers_target_and_changes_nothing() {
        let rig = Rig::new();
        let none: PushView = rig
            .run(&["--json", "--agent", "w-1", "push", "--show"])
            .json();
        assert_eq!(none.target, None);
        let out = rig.run(&["--agent", "w-1", "push", "--show"]);
        assert_eq!(out.out(), "notices for mac:w-1 wait in the inbox only\n");
        rig.run(&["--agent", "w-1", "push", "rex"]);
        let shown: PushView = rig
            .run(&["--json", "--agent", "w-1", "push", "--show"])
            .json();
        assert_eq!(shown.target, Some(Growing::Known("rex".parse().unwrap())));
        // Another agent's target is never shown: each sees its own.
        let other: PushView = rig
            .run(&["--json", "--agent", "w-2", "push", "--show"])
            .json();
        assert_eq!(other.target, None);
        let again = rig.run(&["--agent", "w-1", "push", "--show"]);
        assert_eq!(again.out(), "notices for mac:w-1 are pushed to rex\n");
    }

    #[test]
    fn if_unset_sets_a_target_only_where_there_is_none_and_shows_the_one_in_force() {
        let rig = Rig::new();
        let rex = Some(Growing::Known("rex".parse().unwrap()));
        let set: PushView = rig
            .run(&["--json", "--agent", "o", "push", "rex", "--if-unset"])
            .json();
        assert_eq!(set.target, rex);
        // A second agent with a target keeps it; the answer is the one in force.
        rig.run(&["--agent", "p", "push", "rex"]);
        rig.run(&["--agent", "p", "push", "--off"]);
        let cleared: PushView = rig
            .run(&["--json", "--agent", "p", "push", "--show"])
            .json();
        assert_eq!(cleared.target, None);
        let again: PushView = rig
            .run(&["--json", "--agent", "o", "push", "rex", "--if-unset"])
            .json();
        assert_eq!(again.target, rex);
        let shown = rig.run(&["--agent", "o", "push", "rex", "--if-unset"]);
        assert_eq!(shown.out(), "notices for mac:o are pushed to rex\n");
    }

    #[test]
    fn a_webhook_musterd_doesnt_define_is_bad_input() {
        let rig = Rig::new();
        assert_eq!(
            rig.run(&["push", "webhook:nowhere"]).code(),
            ExitCode::BadInput
        );
    }
}
