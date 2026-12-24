//! `muster renew ID`: extend the lease, or revive an expired claim.
//!
//! The token is `--token`, or `MUSTER_TOKEN` for the task `MUSTER_TASK` names; the command
//! line has filled it by now, and a renewal always needs one.

use muster_api::{RenewBody, RenewResponse};

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::RenewArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with: exit 4 when the lease was lost.
pub fn run(ctx: &Context, args: &RenewArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &RenewArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let body = RenewBody {
        token: shared::require_token(args.token.token.as_ref(), "renew")?,
        lease: args.lease,
    };
    let renewed: RenewResponse =
        shared::post(ctx, &shared::task_path(&args.token.id, "/renew"), &body)?;
    host.emit(ctx.output, &renewed, |out| {
        format::renewed(out, &args.token.id, &renewed)
    })
}

#[cfg(test)]
mod tests {
    use muster_api::RenewResponse;
    use muster_core::{ClaimToken, ExitCode, RenewMode};

    use crate::commands::shared::testing::{Env, Rig};

    fn rig() -> (Rig, ClaimToken) {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        rig.create("uwb", "second");
        let claim = rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        (rig, claim.token)
    }

    #[test]
    fn extends_the_lease_with_the_token_flag() {
        let (rig, token) = rig();
        let r: RenewResponse = rig
            .run(&[
                "--json",
                "--agent",
                "w-1",
                "renew",
                "uwb-1",
                "--token",
                token.expose(),
                "--lease",
                "1h",
            ])
            .json();
        assert_eq!(r.mode, RenewMode::Extended);
        assert!(
            r.lease_until.to_string().starts_with("2026-11-24T01:00:"),
            "{}",
            r.lease_until
        );
        let out = rig.run(&[
            "--agent",
            "w-1",
            "renew",
            "uwb-1",
            "--token",
            token.expose(),
        ]);
        assert!(
            out.out().starts_with("renewed uwb-1 until "),
            "{}",
            out.out()
        );
        assert!(!out.out().contains(token.expose()));
    }

    #[test]
    fn a_worker_renews_its_own_task_with_the_environments_token() {
        let (rig, token) = rig();
        let env = Env::worker("uwb-1", token.expose());
        let r = rig.run_in(&["--json", "--agent", "w-1", "renew", "uwb-1"], "", &env);
        assert_eq!(r.json::<RenewResponse>().mode, RenewMode::Extended);
    }

    #[test]
    fn a_lapsed_lease_nobody_has_taken_is_extended_and_a_taken_claim_is_lost() {
        // With no reaper running the expired claim is still there; renewing it extends it.
        // A claim the reaper released is revived instead (`format::tests`).
        let (rig, token) = rig();
        rig.advance(jiff::SignedDuration::from_secs(3600));
        let r: RenewResponse = rig
            .run(&[
                "--json",
                "--agent",
                "w-1",
                "renew",
                "uwb-1",
                "--token",
                token.expose(),
            ])
            .json();
        assert_eq!(r.mode, RenewMode::Extended);
        // `--force` ends the claim; the next renewal is exit 4.
        rig.run(&[
            "--agent",
            "w-2",
            "close",
            "uwb-1",
            "--force",
            "--outcome",
            "wontfix",
        ])
        .out();
        let lost = rig.run(&[
            "--agent",
            "w-1",
            "renew",
            "uwb-1",
            "--token",
            token.expose(),
        ]);
        assert_eq!(lost.code(), ExitCode::LeaseLost);
        assert!(!lost.problem().detail().contains(token.expose()));
    }

    #[test]
    fn a_wrong_token_is_refused_and_a_missing_task_is_exit_2() {
        let (rig, _) = rig();
        let wrong = "b".repeat(64);
        let out = rig.run(&["--agent", "w-1", "renew", "uwb-1", "--token", &wrong]);
        // Not the claim's token: judged as one that lost the claim (`check_holder`).
        assert_eq!(out.code(), ExitCode::LeaseLost, "{:?}", out.result);
        assert_eq!(
            rig.run(&["renew", "uwb-9", "--token", &wrong]).code(),
            ExitCode::NotFound
        );
    }

    #[test]
    fn the_command_refuses_to_run_without_a_token() {
        // The command line never lets this reach the command; calling it directly doesn't
        // either send an empty token.
        let args = crate::cli::RenewArgs {
            token: crate::cli::TokenArgs {
                id: "uwb-1".parse().unwrap(),
                token: None,
                token_fd: None,
                token_socket: None,
            },
            lease: None,
        };
        let rig = Rig::behind_proxy();
        let before = rig.proxy().bytes_from_client();
        let mut stdin = &b""[..];
        let mut stdout = Vec::new();
        let dir = rig.work();
        let mut host = crate::commands::shared::Host {
            stdin: &mut stdin,
            stdout: &mut stdout,
            stderr: &mut std::io::sink(),
            dir: &dir,
            cache: None,
        };
        let ctx = rig.context();
        let e = super::execute(&ctx, &args, &mut host).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        assert_eq!(rig.proxy().bytes_from_client(), before, "nothing was sent");
    }
}
