//! `muster agents [--retired]`: the agents Muster has recorded, every machine's, with the
//! tasks each holds (`GET /v1/agents`, docs/cli-and-api.md). `--retired` lists those marked
//! retired too.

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

/// `mac:w-build-3  claude · opus  rex-agent w-build-3  seen <time>  holds uwb-17`: the
/// agent padded to `width`, what it is, what started it, when it was last seen, and what it
/// holds; `retired <time>` for one marked retired.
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
    write!(out, "  seen {}", a.last_seen)?;
    if let Some(at) = a.retired_at {
        write!(out, "  retired {at}")?;
    }
    if !a.claims.is_empty() {
        let held: Vec<String> = a.claims.iter().map(ToString::to_string).collect();
        write!(out, "  holds {}", held.join(", "))?;
    }
    writeln!(out)
}

#[cfg(test)]
mod tests {
    use muster_api::AgentList;

    use crate::commands::shared::testing::Rig;

    #[test]
    fn lists_every_agent_with_what_it_holds() {
        let rig = Rig::new();
        rig.run(&["--json", "project", "add", "uwb", "--name", "UWB"]);
        rig.run(&["--json", "--project", "uwb", "create", "a task"]);
        rig.run(&["--json", "--agent", "w-1", "claim", "uwb-1"]);
        let list: AgentList = rig.run(&["--json", "agents"]).json();
        let names: Vec<String> = list.agents.iter().map(|a| a.agent.to_string()).collect();
        assert_eq!(names, ["mac:human", "mac:w-1"]);
        assert_eq!(list.agents[1].claims, ["uwb-1".parse().unwrap()]);
        assert!(list.agents[0].claims.is_empty());

        let text = rig.run(&["agents"]);
        let text = text.out();
        assert!(text.contains("mac:w-1    other  seen "), "{text}");
        assert!(text.contains("holds uwb-1"), "{text}");
        assert!(text.lines().count() == 2, "{text}");
        let all: AgentList = rig.run(&["--json", "agents", "--retired"]).json();
        assert_eq!(all, list);
    }
}
