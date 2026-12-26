//! `muster agents [--retired]`: the agents Muster has recorded, every machine's, with what each
//! watches and the tasks each holds (`GET /v1/agents`, docs/cli-and-api.md). `--retired` lists
//! those marked retired too.

use std::io::{self, Write};

use muster_api::{AgentList, AgentView};

use super::Context;
use super::shared::{self, Host};
use crate::cli::AgentsArgs;
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with.
pub fn run(ctx: &Context, args: &AgentsArgs) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, args, host))
}

pub(super) fn execute(
    ctx: &Context,
    args: &AgentsArgs,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    let query = if args.retired {
        vec![("retired", "true".to_owned())]
    } else {
        Vec::new()
    };
    let list: AgentList = shared::get(ctx, "/agents", &query)?;
    host.emit(ctx.output, &list, |out| {
        if list.agents.is_empty() {
            return writeln!(out, "no agents recorded");
        }
        let width = list
            .agents
            .iter()
            .map(|a| a.agent.to_string().len())
            .max()
            .unwrap_or(0);
        list.agents.iter().try_for_each(|a| line(out, a, width))
    })
}

/// `mac:w-3  claude · opus  rex-agent w-3  orchestrated by mac:o  seen <time>  watches app, ops
/// holds uwb-17`: the agent padded to `width`, what it is, what started it, which agent
/// orchestrates it, when it was last seen, what it watches, and what it holds;
/// `retired <time>` for one marked retired.
fn line(out: &mut dyn Write, a: &AgentView, width: usize) -> io::Result<()> {
    write!(out, "{:<width$}  {}", a.agent.to_string(), a.kind)?;
    if let Some(model) = &a.model {
        write!(out, " · {model}")?;
    }
    match (&a.launcher, &a.run) {
        (Some(launcher), Some(run)) => write!(out, "  {launcher} {run}")?,
        (Some(launcher), None) => write!(out, "  {launcher}")?,
        (None, Some(run)) => write!(out, "  run {run}")?,
        (None, None) => {}
    }
    if let Some(orchestrator) = &a.orchestrator {
        write!(out, "  orchestrated by {orchestrator}")?;
    }
    write!(out, "  seen {}", a.last_seen)?;
    if let Some(at) = a.retired_at {
        write!(out, "  retired {at}")?;
    }
    watches(out, a)?;
    if !a.claims.is_empty() {
        let held: Vec<String> = a.claims.iter().map(ToString::to_string).collect();
        write!(out, "  holds {}", held.join(", "))?;
    }
    writeln!(out)
}

/// `  watches app, ops, every project`: the projects the agent's subscriptions name, then
/// `every project` when one of them is for every project; `  watches nothing` when a server
/// that sends the fields finds neither. An older server's answer has neither field, so
/// nothing is printed for it, rather than "watches nothing".
fn watches(out: &mut dyn Write, a: &AgentView) -> io::Result<()> {
    let (Some(projects), Some(every)) = (&a.watching, a.watching_every_project) else {
        return Ok(());
    };
    let mut scopes: Vec<String> = projects.iter().map(ToString::to_string).collect();
    if every {
        scopes.push("every project".to_owned());
    }
    if scopes.is_empty() {
        write!(out, "  watches nothing")
    } else {
        write!(out, "  watches {}", scopes.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use muster_api::AgentList;

    use super::{AgentView, line};
    use crate::commands::shared::testing::Rig;

    #[test]
    fn lists_every_agent_with_what_it_watches_and_holds() {
        let rig = Rig::new();
        rig.run(&["--json", "project", "add", "uwb", "--name", "UWB"]);
        rig.run(&["--json", "--project", "uwb", "create", "a task"]);
        rig.run(&["--json", "--agent", "w-1", "claim", "uwb-1"]);
        rig.run(&["--agent", "w-1", "--project", "uwb", "watch"]);
        rig.run(&["--agent", "w-1", "watch"]);
        let list: AgentList = rig.run(&["--json", "agents"]).json();
        let names: Vec<String> = list.agents.iter().map(|a| a.agent.to_string()).collect();
        assert_eq!(names, ["mac:human", "mac:w-1"]);
        assert_eq!(list.agents[1].claims, ["uwb-1".parse().unwrap()]);
        assert_eq!(list.agents[0].claims, []);
        assert_eq!(list.agents[1].watching.as_ref().map(BTreeSet::len), Some(1));
        assert_eq!(list.agents[1].watching_every_project, Some(true));
        assert_eq!(list.agents[0].watching, Some(BTreeSet::new()));
        assert_eq!(list.agents[0].watching_every_project, Some(false));

        let text = rig.run(&["agents"]);
        let text = text.out();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].starts_with("mac:human  human  seen "), "{text}");
        assert!(lines[0].ends_with("  watches nothing"), "{text}");
        assert!(lines[1].starts_with("mac:w-1    other  seen "), "{text}");
        assert!(
            lines[1].ends_with("  watches uwb, every project  holds uwb-1"),
            "{text}"
        );
        let all: AgentList = rig.run(&["--json", "agents", "--retired"]).json();
        assert_eq!(all, list);
    }

    #[test]
    fn names_the_orchestrator_of_a_worker_that_reported_one() {
        let rig = Rig::new();
        rig.add_project("uwb");
        let list: AgentList = rig.run(&["--json", "agents"]).json();
        let mut view = list.agents[0].clone();
        let text = |view: &AgentView| {
            let mut out = Vec::<u8>::new();
            line(&mut out, view, 9).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert!(!text(&view).contains("orchestrated"), "{}", text(&view));

        view.launcher = Some("rex-agent".to_owned());
        view.run = Some("w-1".to_owned());
        view.orchestrator = Some("debian:orch".parse().unwrap());
        assert!(
            text(&view).contains("  rex-agent w-1  orchestrated by debian:orch  seen "),
            "{}",
            text(&view)
        );
    }

    #[test]
    fn prints_named_projects_without_every_project() {
        let rig = Rig::new();
        rig.add_project("ops");
        rig.add_project("app");
        rig.run(&["--agent", "w-1", "--project", "ops", "watch"]);
        rig.run(&["--agent", "w-1", "--project", "app", "watch"]);

        let list: AgentList = rig.run(&["--json", "agents"]).json();
        let agent = list
            .agents
            .iter()
            .find(|a| a.agent.to_string() == "mac:w-1")
            .expect("w-1 in agent list");
        let projects: Option<Vec<String>> = agent
            .watching
            .as_ref()
            .map(|keys| keys.iter().map(ToString::to_string).collect());
        assert_eq!(projects, Some(vec!["app".to_owned(), "ops".to_owned()]));
        assert_eq!(agent.watching_every_project, Some(false));

        let text = rig.run(&["agents"]);
        let text = text.out();
        let line = text
            .lines()
            .find(|l| l.starts_with("mac:w-1 "))
            .expect("w-1 line");
        assert!(line.ends_with("  watches app, ops"), "{text}");
        assert!(!line.contains("every project"), "{text}");
    }

    #[test]
    fn an_older_servers_answer_says_nothing_of_what_an_agent_watches() {
        let rig = Rig::new();
        rig.run(&["--json", "project", "add", "uwb", "--name", "UWB"]);
        rig.run(&["--json", "--project", "uwb", "create", "a task"]);
        rig.run(&["--json", "--agent", "w-1", "claim", "uwb-1"]);
        let list: AgentList = rig.run(&["--json", "agents"]).json();
        let mut view = list.agents[1].clone();

        view.watching = None;
        view.watching_every_project = None;
        let mut out = Vec::<u8>::new();
        line(&mut out, &view, 9).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("watches"), "{text}");
        assert!(text.ends_with("  holds uwb-1\n"), "{text}");

        view.watching = Some(BTreeSet::new());
        view.watching_every_project = Some(true);
        let mut out = Vec::<u8>::new();
        line(&mut out, &view, 9).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.ends_with("  watches every project  holds uwb-1\n"),
            "{text}"
        );
    }
}
