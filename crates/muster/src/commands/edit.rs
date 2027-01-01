//! `muster edit`: change a task's fields.
//!
//! Refused while another agent holds the claim (exit 3), unless `--force`. Labels are
//! `+label` to add and `-label` to remove, so that the command line says which; a label
//! with neither sign is refused rather than guessed at. `--acceptance` gives all the criteria
//! anew, which for a phase of a roadmap is its gate (docs/living-roadmap.md), and
//! `--clear-acceptance` takes them all away.

use std::collections::BTreeSet;

use muster_api::{EditTaskBody, TaskView};
use muster_core::{Priority, Title};

use super::Context;
use super::shared::{self, CommandError, Host, format};
use crate::cli::EditArgs;
use crate::error::CliError;
use muster_api::Method;

/// Runs the command.
///
/// # Errors
/// Exit 1 for nothing to change or a refused field; what the request fails with.
pub fn run(ctx: &Context, args: &EditArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

/// The labels to add and to remove.
fn label_changes(labels: &[String]) -> Result<(BTreeSet<String>, BTreeSet<String>), CommandError> {
    let (mut add, mut remove) = (BTreeSet::new(), BTreeSet::new());
    for label in labels {
        match (label.strip_prefix('+'), label.strip_prefix('-')) {
            (Some(name), _) if !name.is_empty() => add.insert(name.to_owned()),
            (_, Some(name)) if !name.is_empty() => remove.insert(name.to_owned()),
            _ => {
                return Err(CommandError::LabelSign {
                    label: label.clone(),
                });
            }
        };
    }
    Ok((add, remove))
}

pub(super) fn execute(ctx: &Context, args: &EditArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let (add_labels, remove_labels) = label_changes(&args.label)?;
    let priority = args
        .priority
        .map(Priority::try_from)
        .transpose()
        .map_err(CommandError::Priority)?;
    if args.title.is_none()
        && args.body.is_none()
        && args.priority.is_none()
        && args.label.is_empty()
        && args.acceptance.is_empty()
        && !args.clear_acceptance
    {
        return Err(CommandError::NothingToChange.into());
    }
    let body = EditTaskBody {
        title: args
            .title
            .as_deref()
            .map(Title::new)
            .transpose()
            .map_err(CommandError::Title)?,
        body: host.text(args.body.as_deref())?,
        priority,
        add_labels,
        remove_labels,
        acceptance: (args.clear_acceptance || !args.acceptance.is_empty())
            .then(|| args.acceptance.clone()),
        force: args.force,
        ..EditTaskBody::default()
    };
    let task: TaskView =
        ctx.client
            .write(Method::Patch, &shared::task_path(&args.id, ""), &body)?;
    host.emit(ctx.output, &task, |out| format::done(out, "edited", &task))
}

#[cfg(test)]
mod tests {
    use muster_api::TaskView;
    use muster_core::ExitCode;

    use super::label_changes;
    use crate::commands::shared::testing::{Env, Rig};

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.run(&[
            "--project",
            "uwb",
            "create",
            "old title",
            "--label",
            "keep",
            "--label",
            "drop",
        ])
        .out();
        rig
    }

    #[test]
    fn changes_the_fields_it_is_given_and_leaves_the_rest() {
        let rig = rig();
        let t: TaskView = rig
            .run(&[
                "--json",
                "edit",
                "uwb-1",
                "--title",
                "new title",
                "-p",
                "0",
                "--label",
                "+new",
                "--label",
                "-drop",
            ])
            .json();
        assert_eq!(t.title.as_str(), "new title");
        assert_eq!(t.priority.get(), 0);
        assert_eq!(
            t.labels.iter().map(String::as_str).collect::<Vec<_>>(),
            ["keep", "new"]
        );
        assert_eq!(
            rig.run(&["edit", "uwb-1", "--title", "x"]).out(),
            "edited uwb-1  p0  open  x\n"
        );
    }

    #[test]
    fn acceptance_criteria_replace_those_there_are_and_another_edit_leaves_them() {
        let rig = rig();
        let edit = |args: &[&str]| -> Vec<String> {
            let words = ["--json", "edit", "uwb-1"].iter().chain(args).copied();
            let t: TaskView = rig.run(&words.collect::<Vec<_>>()).json();
            t.acceptance
        };
        assert_eq!(
            edit(&["--acceptance", "no drops", "--acceptance", "a test"]),
            ["no drops", "a test"]
        );
        assert_eq!(edit(&["--title", "t"]), ["no drops", "a test"]);
        assert_eq!(edit(&["--acceptance", "one"]), ["one"]);
    }

    #[test]
    fn clear_acceptance_takes_every_criterion_away_and_goes_with_no_new_one() {
        let rig = rig();
        rig.run(&["edit", "uwb-1", "--acceptance", "a", "--acceptance", "b"])
            .out();
        let both = ["edit", "uwb-1", "--clear-acceptance", "--acceptance", "c"];
        assert_eq!(rig.run(&both).code(), ExitCode::BadInput);
        let id = "uwb-1".parse().unwrap();
        assert_eq!(rig.task(&id).acceptance, ["a", "b"]);
        rig.run(&["edit", "uwb-1", "--clear-acceptance"]).out();
        assert_eq!(rig.task(&id).acceptance, [""; 0]);
    }

    #[test]
    fn a_body_of_dash_is_read_from_stdin() {
        let rig = rig();
        let t: TaskView = rig
            .run_in(
                &["--json", "edit", "uwb-1", "--body", "-"],
                "the brief\n",
                &Env::default(),
            )
            .json();
        assert_eq!(t.body, "the brief\n");
    }

    #[test]
    fn another_agents_claim_refuses_the_edit_unless_forced() {
        let rig = rig();
        rig.claim_as("w-1", &"uwb-1".parse().unwrap());
        let refused = rig.run(&["--agent", "w-2", "edit", "uwb-1", "--title", "mine now"]);
        assert_eq!(refused.code(), ExitCode::AlreadyClaimed);
        assert_eq!(
            rig.task(&"uwb-1".parse().unwrap()).title.as_str(),
            "old title"
        );
        // The holder itself may edit, and `--force` lets anyone.
        rig.run(&["--agent", "w-1", "edit", "uwb-1", "--title", "holder"])
            .out();
        rig.run(&[
            "--agent", "w-2", "edit", "uwb-1", "--title", "forced", "--force",
        ])
        .out();
        assert_eq!(rig.task(&"uwb-1".parse().unwrap()).title.as_str(), "forced");
    }

    #[test]
    fn nothing_to_change_and_unsigned_labels_are_bad_input_before_anything_is_sent() {
        let rig = Rig::behind_proxy();
        rig.add_project("uwb");
        rig.create("uwb", "t");
        let before = rig.proxy().bytes_from_client();
        assert_eq!(rig.run(&["edit", "uwb-1"]).code(), ExitCode::BadInput);
        assert_eq!(
            rig.run(&["edit", "uwb-1", "--force"]).code(),
            ExitCode::BadInput
        );
        let bare = rig.run(&["edit", "uwb-1", "--label", "bare"]);
        assert_eq!(bare.code(), ExitCode::BadInput);
        assert!(
            bare.problem().detail().contains("+bare"),
            "{}",
            bare.problem().detail()
        );
        assert_eq!(
            rig.run(&["edit", "uwb-1", "--label", "+"]).code(),
            ExitCode::BadInput
        );
        assert_eq!(
            rig.run(&["edit", "uwb-1", "--title", " "]).code(),
            ExitCode::BadInput
        );
        assert_eq!(rig.proxy().bytes_from_client(), before, "nothing was sent");
    }

    #[test]
    fn a_priority_out_of_range_is_bad_input_never_an_edit_of_nothing() {
        // clap refuses `-p 9`; behind it, the command refuses it rather than send an
        // edit that changes nothing.
        let rig = rig();
        let args = crate::cli::EditArgs {
            id: "uwb-1".parse().unwrap(),
            title: None,
            body: None,
            priority: Some(9),
            label: Vec::new(),
            acceptance: Vec::new(),
            clear_acceptance: false,
            force: false,
        };
        let before = rig.task(&"uwb-1".parse().unwrap()).updated_at;
        let e = rig.execute_with(&Env::default(), |ctx, host| {
            super::execute(ctx, &args, host)
        });
        assert_eq!(e.unwrap_err().exit_code(), ExitCode::BadInput);
        assert_eq!(rig.task(&"uwb-1".parse().unwrap()).updated_at, before);
    }

    #[test]
    fn a_missing_task_is_exit_2() {
        assert_eq!(
            rig().run(&["edit", "uwb-9", "--title", "t"]).code(),
            ExitCode::NotFound
        );
    }

    #[test]
    fn label_changes_split_adds_from_removes() {
        let (add, remove) = label_changes(&["+a".into(), "-b".into(), "+c".into()]).unwrap();
        assert_eq!(add.into_iter().collect::<Vec<_>>(), ["a", "c"]);
        assert_eq!(remove.into_iter().collect::<Vec<_>>(), ["b"]);
    }
}
