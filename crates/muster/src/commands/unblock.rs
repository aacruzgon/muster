//! `muster unblock ID`: back to open.

use muster_api::{Method, TaskView};

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::UnblockArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with.
pub fn run(ctx: &Context, args: &UnblockArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &UnblockArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let task: TaskView = ctx
        .client
        .write_empty(Method::Post, &shared::task_path(&args.id, "/unblock"))?;
    host.emit(ctx.output, &task, |out| {
        format::done(out, "unblocked", &task)
    })
}

#[cfg(test)]
mod tests {
    use muster_api::Growing;
    use muster_api::TaskView;
    use muster_core::{ExitCode, Status};

    use crate::commands::shared::testing::Rig;

    #[test]
    fn a_blocked_task_goes_back_to_open_and_an_open_one_is_refused() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        assert_eq!(rig.run(&["unblock", "uwb-1"]).code(), ExitCode::BadInput);
        rig.run(&["block", "uwb-1", "--on", "person", "--reason", "r"])
            .out();
        let t: TaskView = rig.run(&["--json", "unblock", "uwb-1"]).json();
        assert_eq!((t.status, t.blocked), (Growing::Known(Status::Open), None));
        assert_eq!(rig.run(&["unblock", "uwb-9"]).code(), ExitCode::NotFound);
    }

    #[test]
    fn human_output_says_what_was_done() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        rig.run(&["block", "uwb-1", "--on", "person", "--reason", "r"])
            .out();
        assert_eq!(
            rig.run(&["unblock", "uwb-1"]).out(),
            "unblocked uwb-1  p2  open  first\n"
        );
    }
}
