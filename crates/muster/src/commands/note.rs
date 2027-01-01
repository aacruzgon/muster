//! `muster note ID`: attach a note, given with `--body` or read from standard input.
//!
//! The author is the agent that runs it; the server never takes one from the body.

use muster_api::{NoteBody, NoteView};
use muster_core::NoteKind;

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::{NoteArgs, NoteKindArg};
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What reading the note or the request fails with.
pub fn run(ctx: &Context, args: &NoteArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

/// A note's kind as the API spells it.
pub(super) const fn kind(k: NoteKindArg) -> NoteKind {
    match k {
        NoteKindArg::Progress => NoteKind::Progress,
        NoteKindArg::Finding => NoteKind::Finding,
        NoteKindArg::Question => NoteKind::Question,
        NoteKindArg::Report => NoteKind::Report,
    }
}

pub(super) fn execute(ctx: &Context, args: &NoteArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let body = NoteBody {
        kind: kind(args.kind),
        body: match host.text(args.body.as_deref())? {
            Some(text) => text,
            None => host.stdin_text()?,
        },
        source: None,
    };
    let note: NoteView = shared::post(ctx, &shared::task_path(&args.id, "/notes"), &body)?;
    host.emit(ctx.output, &note, |out| format::noted(out, &note))
}

#[cfg(test)]
mod tests {
    use muster_api::Growing;
    use muster_api::{NoteView, TaskDetail};
    use muster_core::{ExitCode, NoteKind};

    use crate::commands::shared::testing::{Env, Rig};

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.create("uwb", "a");
        rig
    }

    #[test]
    fn the_note_is_read_from_stdin_and_written_by_the_caller() {
        let rig = rig();
        let n: NoteView = rig
            .run_in(
                &[
                    "--json", "--agent", "w-1", "note", "uwb-1", "--kind", "question",
                ],
                "is this\nintended?",
                &Env::default(),
            )
            .json();
        assert_eq!(
            (n.kind, n.body.as_str()),
            (Growing::Known(NoteKind::Question), "is this\nintended?")
        );
        assert_eq!(n.author.to_string(), "mac:w-1");
        assert_eq!(n.task.to_string(), "uwb-1");
        let d: TaskDetail = rig.run(&["--json", "show", "uwb-1", "--notes"]).json();
        assert_eq!(d.notes.unwrap().len(), 1);
    }

    #[test]
    fn the_body_can_be_an_argument_and_stdin_is_then_not_read() {
        let rig = rig();
        let n: NoteView = rig
            .run_in(
                &[
                    "--json",
                    "--agent",
                    "w-1",
                    "note",
                    "uwb-1",
                    "--body",
                    "from the argument",
                ],
                "from stdin",
                &Env::default(),
            )
            .json();
        assert_eq!(n.body, "from the argument");
        let n: NoteView = rig
            .run_in(
                &["--json", "--agent", "w-1", "note", "uwb-1", "--body", "-"],
                "from stdin",
                &Env::default(),
            )
            .json();
        assert_eq!(n.body, "from stdin");
    }

    #[test]
    fn the_default_kind_is_progress_and_human_output_says_what_was_added() {
        let rig = rig();
        let out = rig.run_in(&["note", "uwb-1"], "halfway", &Env::default());
        assert_eq!(out.out(), "noted uwb-1 (progress)\n");
    }

    #[test]
    fn a_missing_task_is_exit_2() {
        let rig = rig();
        assert_eq!(
            rig.run_in(&["note", "uwb-9"], "x", &Env::default()).code(),
            ExitCode::NotFound
        );
    }
}
