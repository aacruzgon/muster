//! `muster ready`: the ready tasks, by priority then age; never epics.
//!
//! Scoped to the project when one is named (`--project`, the repo's mapping, or
//! `MUSTER_PROJECT`), else every project's.

use muster_api::TaskList;

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::ReadyArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with.
pub fn run(ctx: &Context, args: &ReadyArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &ReadyArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let mut query = vec![("limit", args.limit.to_string())];
    if let Some(project) = shared::optional_project(ctx, host)? {
        query.push(("project", project.to_string()));
    }
    query.extend(args.label.iter().map(|l| ("label", l.clone())));
    let list: TaskList = shared::get(ctx, "/ready", &query)?;
    host.emit(ctx.output, &list, |out| format::task_list(out, &list.tasks))
}

#[cfg(test)]
mod tests {
    use muster_api::TaskList;
    use muster_core::ExitCode;

    use crate::commands::shared::testing::{Env, Rig};

    fn titles(l: &TaskList) -> Vec<&str> {
        l.tasks.iter().map(|t| t.title.as_str()).collect()
    }

    #[test]
    fn lists_ready_tasks_by_priority_then_age_and_never_epics() {
        let rig = Rig::new();
        rig.add_project("uwb");
        for args in [
            &["create", "old, middling", "-p", "2"][..],
            &["create", "newer, urgent", "-p", "0"],
            &["create", "an epic", "--kind", "epic", "-p", "0"],
            &["create", "newest, middling", "-p", "2"],
        ] {
            let mut full = vec!["--project", "uwb"];
            full.extend(args);
            rig.run(&full).out();
        }
        let list: TaskList = rig.run(&["--json", "--project", "uwb", "ready"]).json();
        assert_eq!(
            titles(&list),
            ["newer, urgent", "old, middling", "newest, middling"]
        );
    }

    #[test]
    fn limit_and_label_narrow_the_list() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.run(&["--project", "uwb", "create", "a", "--label", "ui"])
            .out();
        rig.run(&[
            "--project",
            "uwb",
            "create",
            "b",
            "--label",
            "ui",
            "--label",
            "css",
        ])
        .out();
        rig.run(&["--project", "uwb", "create", "c"]).out();
        let ready = |extra: &[&str]| {
            let mut args = vec!["--json", "--project", "uwb", "ready"];
            args.extend(extra);
            rig.run(&args).json::<TaskList>()
        };
        assert_eq!(titles(&ready(&["--limit", "2"])), ["a", "b"]);
        assert_eq!(titles(&ready(&["--label", "ui"])), ["a", "b"]);
        assert_eq!(titles(&ready(&["--label", "ui", "--label", "css"])), ["b"]);
    }

    #[test]
    fn the_project_scopes_it_and_without_one_every_project_is_listed() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.add_project("web");
        rig.create("uwb", "in uwb");
        rig.create("web", "in web");
        let json = |args: &[&str], env: &Env| {
            let mut full = vec!["--json"];
            full.extend(args);
            rig.run_in(&full, "", env).json::<TaskList>()
        };
        assert_eq!(
            titles(&json(&["--project", "web", "ready"], &Env::default())),
            ["in web"]
        );
        let by_env = Env {
            project: Some("uwb".to_owned()),
            ..Env::default()
        };
        assert_eq!(titles(&json(&["ready"], &by_env)), ["in uwb"]);
        assert_eq!(json(&["ready"], &Env::default()).tasks.len(), 2);
    }

    #[test]
    fn a_wrong_project_from_the_environment_is_an_error_not_every_project() {
        let rig = Rig::new();
        let env = Env {
            project: Some("Not A Key".to_owned()),
            ..Env::default()
        };
        assert_eq!(rig.run_in(&["ready"], "", &env).code(), ExitCode::BadInput);
    }

    #[test]
    fn human_output_is_one_aligned_line_per_task_and_nothing_for_none() {
        let rig = Rig::new();
        rig.add_project("uwb");
        assert_eq!(rig.run(&["--project", "uwb", "ready"]).out(), "");
        rig.run(&["--project", "uwb", "create", "Fix the relay", "-p", "1"])
            .out();
        assert_eq!(
            rig.run(&["--project", "uwb", "ready"]).out(),
            "uwb-1  p1  open         Fix the relay\n"
        );
    }
}
