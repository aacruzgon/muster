//! `muster block ID --on person|task|external --reason TEXT`: set blocked.
//!
//! A claim on the task ends. The token is sent while the task is claimed by the caller;
//! `--force` blocks a task another agent holds.

use muster_api::{BlockBody, TaskView};
use muster_core::BlockedOn;

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::{BlockArgs, BlockedOnArg};
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with: exit 3 when another agent holds the task and `--force`
/// wasn't given, exit 4 when the lease was lost.
pub fn run(ctx: &Context, args: &BlockArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

const fn on(o: BlockedOnArg) -> BlockedOn {
    match o {
        BlockedOnArg::Person => BlockedOn::Person,
        BlockedOnArg::Task => BlockedOn::Task,
        BlockedOnArg::External => BlockedOn::External,
    }
}

pub(super) fn execute(
    ctx: &Context,
    args: &BlockArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let body = BlockBody {
        token: args.holder.token.clone(),
        force: args.holder.force,
        on: on(args.on),
        reason: args.reason.clone(),
    };
    let task: TaskView = shared::post(ctx, &shared::task_path(&args.id, "/block"), &body)?;
    host.emit(ctx.output, &task, |out| format::done(out, "blocked", &task))
}

#[cfg(test)]
mod tests {
    use muster_api::Growing;
    use muster_api::TaskView;
    use muster_core::{BlockedOn, ExitCode, Status};

    use crate::commands::shared::testing::{Env, Rig};

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        rig
    }

    #[test]
    fn blocks_with_the_token_and_the_claim_ends() {
        let rig = rig();
        let token = rig.claim_as("w-1", &"uwb-1".parse().unwrap()).token;
        let env = Env::worker("uwb-1", token.expose());
        let t: TaskView = rig
            .run_in(
                &[
                    "--json",
                    "--agent",
                    "w-1",
                    "block",
                    "uwb-1",
                    "--on",
                    "person",
                    "--reason",
                    "needs a decision",
                ],
                "",
                &env,
            )
            .json();
        assert_eq!(t.status, Status::Blocked);
        let b = t.blocked.unwrap();
        assert_eq!(
            (b.on, b.reason.as_str()),
            (Growing::Known(BlockedOn::Person), "needs a decision")
        );
        assert!(t.claim.is_none());
        assert_eq!(
            rig.run(&[
                "--agent",
                "w-1",
                "renew",
                "uwb-1",
                "--token",
                token.expose()
            ])
            .code(),
            ExitCode::LeaseLost
        );
    }

    #[test]
    fn an_unclaimed_task_blocks_without_a_token_and_another_holders_needs_force() {
        let rig = rig();
        rig.create("uwb", "second");
        let out = rig.run(&[
            "block",
            "uwb-1",
            "--on",
            "external",
            "--reason",
            "waiting on CI",
        ]);
        assert_eq!(out.out(), "blocked uwb-1  p2  blocked  first\n");
        rig.claim_as("w-1", &"uwb-2".parse().unwrap());
        let refused = rig.run(&[
            "--agent", "w-2", "block", "uwb-2", "--on", "task", "--reason", "x",
        ]);
        assert_eq!(refused.code(), ExitCode::AlreadyClaimed);
        rig.run(&[
            "--agent", "w-2", "block", "uwb-2", "--on", "task", "--reason", "x", "--force",
        ])
        .out();
        assert_eq!(rig.task(&"uwb-2".parse().unwrap()).status, Status::Blocked);
    }

    #[test]
    fn a_missing_task_is_exit_2() {
        let rig = rig();
        assert_eq!(
            rig.run(&["block", "uwb-9", "--on", "person", "--reason", "r"])
                .code(),
            ExitCode::NotFound
        );
    }
}
