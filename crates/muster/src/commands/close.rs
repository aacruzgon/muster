//! `muster close ID`: close with an outcome and a report.
//!
//! The claim token (`--token`, or `MUSTER_TOKEN` for `MUSTER_TASK`'s own task) is sent
//! while the task is claimed; `--force` closes a task another agent holds, or one nobody
//! does, with any outcome. The command line has settled which of the two applies.

use muster_api::{CloseBody, TaskView};
use muster_core::{ExitCode, Outcome};

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::{CloseArgs, OutcomeArg};
use crate::error::CliError;

#[derive(Debug, thiserror::Error)]
#[error("--duplicate-of requires --outcome duplicate")]
struct DuplicateOutcome;

/// Runs the command.
///
/// # Errors
/// What the request fails with: exit 3 when another agent holds the task and `--force`
/// wasn't given, exit 4 when the lease was lost.
pub fn run(ctx: &Context, args: &CloseArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

const fn outcome(o: OutcomeArg) -> Outcome {
    match o {
        OutcomeArg::Done => Outcome::Done,
        OutcomeArg::Wontfix => Outcome::Wontfix,
        OutcomeArg::Duplicate => Outcome::Duplicate,
        OutcomeArg::Superseded => Outcome::Superseded,
    }
}

pub(super) fn execute(
    ctx: &Context,
    args: &CloseArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    if args.duplicate_of.is_some() && args.outcome != OutcomeArg::Duplicate {
        return Err(CliError::command(ExitCode::BadInput, DuplicateOutcome));
    }
    let body = CloseBody {
        token: args.holder.token.clone(),
        force: args.holder.force,
        outcome: outcome(args.outcome),
        duplicate_of: args.duplicate_of.clone(),
        report: host.text(args.report.as_deref())?,
    };
    let task: TaskView = shared::post(ctx, &shared::task_path(&args.id, "/close"), &body)?;
    host.emit(ctx.output, &task, |out| format::done(out, "closed", &task))
}

#[cfg(test)]
mod tests {
    use muster_api::Growing;
    use muster_api::TaskView;
    use muster_core::{ClaimEnd, ClaimToken, ExitCode, Outcome, Status};

    use crate::commands::shared::testing::{Env, Rig};

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        for t in ["first", "second", "third"] {
            rig.create("uwb", t);
        }
        rig
    }

    fn claim(rig: &Rig, agent: &str, id: &str) -> ClaimToken {
        rig.claim_as(agent, &id.parse().unwrap()).token
    }

    #[test]
    fn closes_with_the_token_an_outcome_and_a_report() {
        let rig = rig();
        let token = claim(&rig, "w-1", "uwb-1");
        let t: TaskView = rig
            .run_in(
                &[
                    "--json",
                    "--agent",
                    "w-1",
                    "close",
                    "uwb-1",
                    "--token",
                    token.expose(),
                    "--report",
                    "-",
                ],
                "all green\n",
                &Env::default(),
            )
            .json();
        assert_eq!(
            (t.status, t.outcome),
            (
                Growing::Known(Status::Closed),
                Some(Growing::Known(Outcome::Done))
            )
        );
        assert_eq!(t.report.as_deref(), Some("all green\n"));
        let out = rig.run(&["--agent", "w-1", "claim", "uwb-2"]);
        assert!(out.out().starts_with("claimed uwb-2"));
    }

    #[test]
    fn duplicate_of_accepts_an_explicit_duplicate_but_no_other_outcome() {
        let rig = rig();
        for outcome in ["done", "wontfix", "superseded"] {
            let refused = rig.run(&[
                "close",
                "uwb-1",
                "--duplicate-of",
                "uwb-2",
                "--force",
                "--outcome",
                outcome,
            ]);
            assert_eq!(refused.code(), ExitCode::BadInput);
            assert!(refused.problem().detail().contains("--duplicate-of"));
        }
        let task: TaskView = rig
            .run(&[
                "--json",
                "close",
                "uwb-1",
                "--duplicate-of",
                "uwb-2",
                "--outcome",
                "duplicate",
            ])
            .json();
        assert_eq!(task.outcome, Some(Growing::Known(Outcome::Duplicate)));
    }

    #[test]
    fn a_worker_closes_its_own_task_with_the_environments_token() {
        let rig = rig();
        let token = claim(&rig, "w-1", "uwb-1");
        let env = Env::worker("uwb-1", token.expose());
        let out = rig.run_in(
            &["--agent", "w-1", "close", "uwb-1", "--report", "done"],
            "",
            &env,
        );
        assert_eq!(out.out(), "closed uwb-1  p2  closed  first\n");
    }

    #[test]
    fn the_workers_own_token_is_not_sent_for_another_task() {
        // A worker for uwb-1 finds that uwb-2 is a duplicate. Nobody holds uwb-2, so closing
        // it needs no token: it closes. Had uwb-1's token travelled, the server would have
        // judged it against uwb-2 and answered "lease lost" (exit 4).
        let rig = rig();
        let token = claim(&rig, "w-1", "uwb-1");
        let env = Env::worker("uwb-1", token.expose());
        rig.run(&["link", "uwb-2", "duplicates", "uwb-1"]).out();
        rig.run(&["link", "uwb-3", "duplicates", "uwb-1"]).out();
        let t: TaskView = rig
            .run_in(
                &[
                    "--json",
                    "--agent",
                    "w-1",
                    "close",
                    "uwb-2",
                    "--outcome",
                    "duplicate",
                ],
                "",
                &env,
            )
            .json();
        assert_eq!(t.outcome, Some(Growing::Known(Outcome::Duplicate)));
        // And where another agent holds the task the answer is its own: exit 3.
        claim(&rig, "w-3", "uwb-3");
        let held = rig.run_in(
            &["--agent", "w-1", "close", "uwb-3", "--outcome", "duplicate"],
            "",
            &env,
        );
        assert_eq!(held.code(), ExitCode::AlreadyClaimed);
        assert!(!held.problem().detail().contains(token.expose()));
    }

    #[test]
    fn force_ignores_the_environments_token_even_for_its_own_task() {
        let rig = rig();
        let token = claim(&rig, "w-1", "uwb-1");
        let env = Env::worker("uwb-1", token.expose());
        // `--force` from the claimer's own environment: the token isn't sent, so the
        // server sees a forced close by `w-1` itself, which ends its claim as released.
        let t: TaskView = rig
            .run_in(
                &[
                    "--json",
                    "--agent",
                    "w-1",
                    "close",
                    "uwb-1",
                    "--force",
                    "--outcome",
                    "wontfix",
                ],
                "",
                &env,
            )
            .json();
        assert_eq!(t.status, Status::Closed);
        let detail: muster_api::TaskDetail = rig.run(&["--json", "show", "uwb-1"]).json();
        assert_eq!(detail.task.last_claim.unwrap().ended, ClaimEnd::Released);
    }

    #[test]
    fn force_closes_what_another_agent_holds_and_the_holder_loses_its_lease() {
        let rig = rig();
        let token = claim(&rig, "w-1", "uwb-1");
        assert_eq!(
            rig.run(&["--agent", "w-2", "close", "uwb-1", "--outcome", "wontfix"])
                .code(),
            ExitCode::AlreadyClaimed
        );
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
    }

    #[test]
    fn done_needs_a_claim_or_force() {
        let rig = rig();
        let unclaimed = rig.run(&["--agent", "w-2", "close", "uwb-1"]);
        assert_eq!(
            unclaimed.code(),
            ExitCode::BadInput,
            "{:?}",
            unclaimed.result
        );
        assert_eq!(rig.task(&"uwb-1".parse().unwrap()).status, Status::Open);
        // `--force` stands in for the claim, whether another agent holds the task or nobody.
        rig.run(&[
            "--agent", "w-2", "close", "uwb-1", "--force", "--report", "merged",
        ])
        .out();
        claim(&rig, "w-1", "uwb-2");
        rig.run(&["--agent", "w-2", "close", "uwb-2", "--force"])
            .out();
        for id in ["uwb-1", "uwb-2"] {
            let t = rig.task(&id.parse().unwrap());
            assert_eq!(
                (t.status, t.outcome),
                (
                    Growing::Known(Status::Closed),
                    Some(Growing::Known(Outcome::Done))
                )
            );
        }
        assert_eq!(
            rig.run(&["close", "uwb-9", "--force", "--outcome", "wontfix"])
                .code(),
            ExitCode::NotFound
        );
    }
}
