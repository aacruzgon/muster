//! `muster release ID`: give the task back to ready, with a note if you have one.
//!
//! The note is written in the release's own commit, `progress` unless `--note-kind` says
//! otherwise (`rex-agent close` leaves the worker's last report as a `report`).

use muster_api::{ReleaseBody, TaskView};

use super::Context;
use super::note::kind;
use super::shared::{self, Host, format};
use crate::cli::ReleaseArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with: exit 4 when the lease was lost.
pub fn run(ctx: &Context, args: &ReleaseArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &ReleaseArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let body = ReleaseBody {
        token: shared::require_token(args.token.token.as_ref(), "release")?,
        note: host.text(args.note.as_deref())?,
        note_kind: kind(args.note_kind),
    };
    let task: TaskView = shared::post(ctx, &shared::task_path(&args.token.id, "/release"), &body)?;
    host.emit(ctx.output, &task, |out| {
        format::done(out, "released", &task)
    })
}

#[cfg(test)]
mod tests {
    use muster_api::Growing;
    use muster_api::{TaskDetail, TaskView};
    use muster_core::{ClaimToken, ExitCode, NoteKind, Status};

    use crate::commands::shared::testing::{Env, Rig};

    fn rig() -> (Rig, ClaimToken) {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "first");
        let claim = rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        (rig, claim.token)
    }

    #[test]
    fn gives_the_task_back_to_ready() {
        let (rig, token) = rig();
        let t: TaskView = rig
            .run(&[
                "--json",
                "--agent",
                "w-1",
                "release",
                "uwb-1",
                "--token",
                token.expose(),
            ])
            .json();
        assert_eq!(t.status, Status::Open);
        assert!(t.claim.is_none());
        let out = rig.run(&["--project", "uwb", "ready"]);
        assert!(out.out().contains("uwb-1"), "{}", out.out());
    }

    #[test]
    fn the_note_is_progress_unless_a_kind_is_given_and_dash_reads_stdin() {
        let (rig, token) = rig();
        let env = Env::worker("uwb-1", token.expose());
        rig.run_in(
            &["--agent", "w-1", "release", "uwb-1", "--note", "-"],
            "stopped at the relay\n",
            &env,
        )
        .out();
        let d: TaskDetail = rig.run(&["--json", "show", "uwb-1", "--notes"]).json();
        let notes = d.notes.unwrap();
        assert_eq!(
            (notes[0].kind.clone(), notes[0].body.as_str()),
            (Growing::Known(NoteKind::Progress), "stopped at the relay\n")
        );

        let token = rig.claim_as("w-1", &"uwb-1".parse().unwrap()).token;
        rig.run(&[
            "--agent",
            "w-1",
            "release",
            "uwb-1",
            "--token",
            token.expose(),
            "--note",
            "worker died",
            "--note-kind",
            "report",
        ])
        .out();
        let d: TaskDetail = rig.run(&["--json", "show", "uwb-1", "--notes"]).json();
        assert_eq!(d.notes.unwrap()[1].kind, NoteKind::Report);
    }

    #[test]
    fn a_note_kind_needs_a_note() {
        use clap::Parser as _;
        let argv = [
            "muster",
            "release",
            "uwb-1",
            "--token",
            &"a".repeat(64),
            "--note-kind",
            "report",
        ];
        assert!(crate::cli::Cli::try_parse_from(argv).is_err());
    }

    #[test]
    fn a_released_claim_is_lost_to_its_old_holder() {
        let (rig, token) = rig();
        rig.run(&[
            "--agent",
            "w-1",
            "release",
            "uwb-1",
            "--token",
            token.expose(),
        ])
        .out();
        let again = rig.run(&[
            "--agent",
            "w-1",
            "release",
            "uwb-1",
            "--token",
            token.expose(),
        ]);
        assert_eq!(again.code(), ExitCode::LeaseLost);
        assert_eq!(
            rig.run(&["release", "uwb-9", "--token", token.expose()])
                .code(),
            ExitCode::NotFound
        );
    }
}
