//! `muster push rex|webhook:NAME` / `--off`: set the calling agent's push target, or clear it
//! so its notices only wait in its inbox (docs/notices.md, "Push adapters"). A webhook must be
//! one `musterd.toml` defines, or it is bad input (exit 1).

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
    // clap makes `--off` and a target exclusive, and one of them present.
    let view = if let (Some(target), false) = (&args.target, args.off) {
        shared::post::<_, PushView>(
            ctx,
            "/push",
            &PushBody {
                target: target.clone(),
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
    fn a_webhook_musterd_doesnt_define_is_bad_input() {
        let rig = Rig::new();
        assert_eq!(
            rig.run(&["push", "webhook:nowhere"]).code(),
            ExitCode::BadInput
        );
    }
}
