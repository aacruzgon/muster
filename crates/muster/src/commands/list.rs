//! `muster list`: the filtered task list.
//!
//! `--mine` asks for the tasks this invocation's agent holds. With no `--status`, every
//! status is listed, closed included.

use muster_api::TaskList;

use super::Context;
use super::shared::{self, Host, format};
use crate::cli::{ListArgs, StatusArg};
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with.
pub fn run(ctx: &Context, args: &ListArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(ctx: &Context, args: &ListArgs, host: &mut Host<'_>) -> Result<(), CliError> {
    let mut query = Vec::new();
    if let Some(project) = shared::optional_project(ctx, host)? {
        query.push(("project", project.to_string()));
    }
    query.extend(
        args.status
            .iter()
            .map(|s| ("status", status_text(*s).to_owned())),
    );
    query.extend(args.label.iter().map(|l| ("label", l.clone())));
    if args.mine {
        query.push(("claimed_by", ctx.agent().to_string()));
    }
    let one_page = args.limit.is_some() || args.after.is_some();
    if let Some(limit) = args.limit {
        query.push(("limit", limit.to_string()));
    }
    let mut first = query.clone();
    if let Some(after) = &args.after {
        first.push(("after", after.to_string()));
    }
    let mut list: TaskList = shared::get(ctx, "/tasks", &first)?;
    if !one_page {
        // Follow the cursor: a caller that wants everything gets everything.
        while let Some(after) = list.next.take() {
            let mut page_query = query.clone();
            page_query.push(("after", after.to_string()));
            let page: TaskList = shared::get(ctx, "/tasks", &page_query)?;
            list.tasks.extend(page.tasks);
            list.next = page.next;
        }
    }
    host.emit(ctx.output, &list, |out| {
        format::task_list(out, &list.tasks)?;
        match &list.next {
            Some(next) => writeln!(out, "more: --after {next}"),
            None => Ok(()),
        }
    })
}

/// The wire spelling of a status, which is also the command line's.
const fn status_text(s: StatusArg) -> &'static str {
    match s {
        StatusArg::Open => "open",
        StatusArg::InProgress => "in_progress",
        StatusArg::Blocked => "blocked",
        StatusArg::Closed => "closed",
    }
}

#[cfg(test)]
mod tests {
    use muster_api::TaskList;
    use muster_core::Status;

    use crate::commands::shared::testing::Rig;

    fn rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.run(&["--project", "uwb", "create", "open one", "--label", "ui"])
            .out();
        rig.run(&["--project", "uwb", "create", "mine"]).out();
        rig.run(&["--project", "uwb", "create", "done"]).out();
        rig.claim_as("w-1", &"uwb-2".parse().unwrap());
        rig.run(&["--agent", "w-2", "claim", "uwb-3"]).out();
        rig.run(&["--agent", "w-2", "close", "uwb-3", "--force"])
            .out();
        rig
    }

    fn ids(rig: &Rig, args: &[&str]) -> Vec<String> {
        let mut full = vec!["--json", "--project", "uwb"];
        full.extend(args);
        rig.run(&full)
            .json::<TaskList>()
            .tasks
            .iter()
            .map(|t| t.id.to_string())
            .collect()
    }

    #[test]
    fn lists_every_status_unless_asked_for_some() {
        let rig = rig();
        assert_eq!(ids(&rig, &["list"]), ["uwb-1", "uwb-2", "uwb-3"]);
        assert_eq!(ids(&rig, &["list", "--status", "open"]), ["uwb-1"]);
        assert_eq!(
            ids(
                &rig,
                &["list", "--status", "in_progress", "--status", "closed"]
            ),
            ["uwb-2", "uwb-3"]
        );
    }

    #[test]
    fn mine_is_what_this_agent_holds() {
        let rig = rig();
        assert_eq!(ids(&rig, &["--agent", "w-1", "list", "--mine"]), ["uwb-2"]);
        assert_eq!(ids(&rig, &["--agent", "w-9", "list", "--mine"]).len(), 0);
    }

    #[test]
    fn labels_narrow_it() {
        assert_eq!(ids(&rig(), &["list", "--label", "ui"]), ["uwb-1"]);
    }

    #[test]
    fn a_task_line_names_its_status_and_holder() {
        let rig = rig();
        let out = rig.run(&["--project", "uwb", "list"]);
        let lines: Vec<&str> = out.out().lines().collect();
        assert_eq!(lines[0], "uwb-1  p2  open         open one");
        assert_eq!(lines[1], "uwb-2  p2  in_progress  mine  (mac:w-1)");
        assert_eq!(lines[2], "uwb-3  p2  closed       done");
        let list: TaskList = rig.run(&["--json", "--project", "uwb", "list"]).json();
        assert_eq!(list.tasks[2].status, Status::Closed);
    }
}
