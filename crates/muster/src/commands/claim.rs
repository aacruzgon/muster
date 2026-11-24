//! `muster claim [ID]`: claim a task, or the top ready one, and print the claim token.
//!
//! The token is the answer: it is printed here and nowhere else, and the claimer keeps it
//! (`rex-agent` stores it in the run's `meta.json`). A claim with no id takes the top
//! ready task of the project when one is named, else of every project; exit 2 means
//! nothing is ready.

use muster_api::{ClaimBody, ClaimResponse, NextClaimBody};

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::ClaimArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with: exit 3 when someone else holds the task, exit 2 when it
/// doesn't exist or nothing is ready.
pub fn run(ctx: &Context, args: &ClaimArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &ClaimArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let claimed: ClaimResponse = match &args.id {
        Some(id) => shared::post(
            ctx,
            &shared::task_path(id, "/claim"),
            &ClaimBody { lease: args.lease },
        )?,
        None => shared::post(
            ctx,
            "/claims",
            &NextClaimBody {
                project: shared::optional_project(ctx, host)?,
                labels: std::collections::BTreeSet::new(),
                lease: args.lease,
            },
        )?,
    };
    host.emit(ctx.output, &claimed, |out| format::claimed(out, &claimed))
}

#[cfg(test)]
mod tests {
    use muster_api::ClaimResponse;
    use muster_core::{ClaimMode, ExitCode, Repeat, Status};

    use crate::commands::shared::testing::Rig;

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        rig.create("uwb", "second");
        rig
    }

    #[test]
    fn claims_the_named_task_and_prints_the_token_once() {
        let rig = rig();
        let c: ClaimResponse = rig
            .run(&["--json", "claim", "uwb-2", "--lease", "30m"])
            .json();
        assert_eq!(c.task.to_string(), "uwb-2");
        assert_eq!(
            (c.mode, c.repeat, c.epoch.get()),
            (ClaimMode::Fresh, Repeat::New, 1)
        );
        assert_eq!(c.token.expose().len(), 64);
        assert!(
            c.lease_until.to_string().starts_with("2026-11-24T00:30:00"),
            "{}",
            c.lease_until
        );
        assert_eq!(rig.task(&c.task).status, Status::InProgress);
    }

    #[test]
    fn human_output_gives_the_token_on_a_line_of_its_own() {
        let rig = rig();
        let out = rig.run(&["claim", "uwb-1"]);
        let lines: Vec<&str> = out.out().lines().collect();
        assert!(
            lines[0].starts_with("claimed uwb-1 until 2026-11-24T00:15:00"),
            "{lines:?}"
        );
        assert!(lines[0].ends_with("(epoch 1)"), "{lines:?}");
        assert!(
            lines[1]
                .strip_prefix("token: ")
                .is_some_and(|t| t.len() == 64),
            "{lines:?}"
        );
    }

    #[test]
    fn the_text_forms_token_line_is_the_token_json_gives() {
        // A repeat claim by its holder answers with the same token, in either form.
        let rig = rig();
        let json = rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        let out = rig.run(&["--agent", "w-1", "claim", "uwb-1"]);
        let token_lines: Vec<&str> = out
            .out()
            .lines()
            .filter_map(|l| l.strip_prefix("token: "))
            .collect();
        assert_eq!(token_lines, [json.token.expose()]);
        let wire: serde_json::Value = serde_json::from_str(
            rig.run(&["--json", "--agent", "w-1", "claim", "uwb-1"])
                .out(),
        )
        .unwrap();
        assert_eq!(wire["token"], json.token.expose());
    }

    #[test]
    fn with_no_id_it_claims_the_top_ready_task() {
        let rig = rig();
        rig.run(&["--project", "uwb", "create", "urgent", "-p", "0"])
            .out();
        let c: ClaimResponse = rig.run(&["--json", "--project", "uwb", "claim"]).json();
        assert_eq!(c.task.to_string(), "uwb-3");
        let c: ClaimResponse = rig.run(&["--json", "--project", "uwb", "claim"]).json();
        assert_eq!(c.task.to_string(), "uwb-1");
    }

    #[test]
    fn with_no_id_and_nothing_ready_it_is_exit_2() {
        let rig = Rig::new();
        rig.add_project("uwb");
        assert_eq!(
            rig.run(&["--project", "uwb", "claim"]).code(),
            ExitCode::NotFound
        );
        // Epics are never handed out.
        rig.run(&["--project", "uwb", "create", "e", "--kind", "epic"])
            .out();
        assert_eq!(
            rig.run(&["--project", "uwb", "claim"]).code(),
            ExitCode::NotFound
        );
    }

    #[test]
    fn a_task_someone_else_holds_is_exit_3_and_a_missing_one_exit_2() {
        let rig = rig();
        rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        let out = rig.run(&["--agent", "w-2", "claim", "uwb-1"]);
        assert_eq!(out.code(), ExitCode::AlreadyClaimed);
        assert!(out.problem().detail().contains("mac:w-1"));
        assert_eq!(rig.run(&["claim", "uwb-9"]).code(), ExitCode::NotFound);
    }

    #[test]
    fn claiming_your_own_task_again_returns_the_same_token() {
        let rig = rig();
        let first = rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        let again: ClaimResponse = rig
            .run(&["--json", "--agent", "w-1", "claim", "uwb-1"])
            .json();
        assert_eq!(again.repeat, Repeat::AlreadyYours);
        assert_eq!(again.token, first.token);
        let out = rig.run(&["--agent", "w-1", "claim", "uwb-1"]);
        assert!(out.out().contains("already yours"), "{}", out.out());
    }

    #[test]
    fn an_expired_claim_is_taken_over() {
        let rig = rig();
        rig.run(&["--agent", "w-1", "claim", "uwb-1", "--lease", "1m"])
            .out();
        rig.advance(jiff::SignedDuration::from_secs(120));
        let c: ClaimResponse = rig
            .run(&["--json", "--agent", "w-2", "claim", "uwb-1"])
            .json();
        assert_eq!((c.mode, c.epoch.get()), (ClaimMode::TakeOverExpired, 2));
        assert!(
            rig.run(&["--agent", "w-2", "claim", "uwb-1"])
                .out()
                .contains("already yours")
        );
    }
}
