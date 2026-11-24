//! `muster reopen ID --why TEXT`: reopen a closed task; the reason is kept as a note.

use muster_api::{ReopenBody, TaskView};

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::ReopenArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with.
pub fn run(ctx: &Context, args: &ReopenArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &ReopenArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let body = ReopenBody {
        why: args.why.clone(),
    };
    let task: TaskView = shared::post(ctx, &shared::task_path(&args.id, "/reopen"), &body)?;
    host.emit(ctx.output, &task, |out| {
        format::done(out, "reopened", &task)
    })
}

#[cfg(test)]
mod tests {
    use muster_api::TaskDetail;
    use muster_core::{ExitCode, Status};

    use crate::commands::shared::testing::Rig;

    #[test]
    fn reopens_a_closed_task_and_keeps_the_reason_as_a_note() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        rig.run(&["close", "uwb-1", "--force", "--outcome", "wontfix"])
            .out();
        let out = rig.run(&["reopen", "uwb-1", "--why", "it came back"]);
        assert_eq!(out.out(), "reopened uwb-1  p2  open  first\n");
        let d: TaskDetail = rig.run(&["--json", "show", "uwb-1", "--notes"]).json();
        assert_eq!(d.task.status, Status::Open);
        assert!(
            d.notes
                .unwrap()
                .iter()
                .any(|n| n.body.contains("it came back"))
        );
    }

    #[test]
    fn an_open_task_cant_be_reopened_and_a_missing_one_is_exit_2() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        assert_eq!(
            rig.run(&["reopen", "uwb-1", "--why", "w"]).code(),
            ExitCode::BadInput
        );
        assert_eq!(
            rig.run(&["reopen", "uwb-9", "--why", "w"]).code(),
            ExitCode::NotFound
        );
    }
}
