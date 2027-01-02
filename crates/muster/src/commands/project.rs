//! `muster project add | list | map | graph`: projects, which repository belongs to which,
//! and what a project's open work holds up.
//!
//! `map` records the current repository on the server, so both machines share it: by its
//! `origin` remote, or, with `--path`, by this checkout's path on this machine.
//! Nothing is written into the repository.

use std::cmp::Reverse;
use std::io::{self, Write};

use jiff::Timestamp;
use muster_api::{
    CreateProjectBody, MapRepoBody, ProjectGraph, ProjectGraphTask, ProjectList, ProjectView,
    RepoView,
};
use muster_core::{DisplayStatus, ProjectName, RepoRemote, TaskKind};

use super::Context;
use super::shared::format::{self, one_line};
use super::shared::{self, CommandError, Host, repo};
use crate::cli::{DisplayArg, ProjectCommand};
use crate::error::CliError;

/// Runs the command.
///
/// # Errors
/// What the request fails with; exit 1 for a refused name, or `map` outside a repository.
pub fn run(ctx: &Context, command: &ProjectCommand) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, command, host))
}

pub(super) fn execute(
    ctx: &Context,
    command: &ProjectCommand,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    match command {
        ProjectCommand::Add { key, name } => {
            let body = CreateProjectBody {
                key: key.clone(),
                name: ProjectName::new(name.as_str()).map_err(CommandError::ProjectName)?,
            };
            let project: ProjectView = shared::post(ctx, "/projects", &body)?;
            repo::forget(ctx, host);
            host.emit(ctx.output, &project, |out| {
                format::project(out, "added", &project)
            })
        }
        ProjectCommand::List => {
            let projects = repo::fetch_projects(ctx, host, Timestamp::now())?;
            let list = ProjectList { projects };
            host.emit(ctx.output, &list, |out| {
                format::projects(out, &list.projects)
            })
        }
        ProjectCommand::Graph {
            key,
            frontier,
            hops,
        } => {
            let frontier: Vec<DisplayStatus> = frontier.iter().map(|d| (*d).into()).collect();
            let graph = ctx.client.project_graph(key, &frontier, Some(*hops))?;
            host.emit(ctx.output, &graph, |out| lines(out, &graph))
        }
        ProjectCommand::Map { key, path } => {
            let checkout = repo::discover(host.dir).ok_or(CommandError::NotInRepo)?;
            let repo_view = if *path {
                RepoView::Path {
                    machine: ctx.agent().machine().clone(),
                    path: checkout.root,
                }
            } else {
                let origin = checkout.origin.ok_or(CommandError::NoOrigin)?;
                let url =
                    RepoRemote::new(origin.as_str()).map_err(|source| CommandError::BadRemote {
                        url: origin,
                        source,
                    })?;
                RepoView::Remote { url }
            };
            let body = MapRepoBody { repo: repo_view };
            let project: ProjectView = shared::post(ctx, &format!("/projects/{key}/repos"), &body)?;
            repo::forget(ctx, host);
            host.emit(ctx.output, &project, |out| {
                format::project(out, "mapped", &project)
            })
        }
    }
}

impl From<DisplayArg> for DisplayStatus {
    fn from(arg: DisplayArg) -> Self {
        match arg {
            DisplayArg::Claimed => Self::Claimed,
            DisplayArg::OnPerson => Self::OnPerson,
            DisplayArg::Ready => Self::Ready,
            DisplayArg::Waiting => Self::Waiting,
            DisplayArg::Deferred => Self::Deferred,
            DisplayArg::Blocked => Self::Blocked,
        }
    }
}

/// The open tasks, those that hold up the most first, then the epics, then what was left out.
/// The closed ones are only counted: `--json` has them.
fn lines(out: &mut dyn Write, graph: &ProjectGraph) -> io::Result<()> {
    let is_epic = |t: &ProjectGraphTask| t.kind == TaskKind::Epic;
    let is_closed = |t: &ProjectGraphTask| t.display == DisplayStatus::Closed;
    let mut open: Vec<&ProjectGraphTask> = graph
        .tasks
        .iter()
        .filter(|t| !is_epic(t) && !is_closed(t))
        .collect();
    open.sort_by_key(|t| Reverse(t.downstream_open));
    let least = if graph.truncated || graph.chains_truncated {
        "+"
    } else {
        ""
    };
    for t in &open {
        let holds = match t.downstream_open {
            0 => String::new(),
            n => format!("  holds up {n}{least}"),
        };
        let by = t
            .claimed_by
            .as_ref()
            .map_or_else(String::new, |agent| format!(" by {agent}"));
        writeln!(
            out,
            "{}  {}{by}{holds}  {}",
            t.id,
            t.display,
            one_line(t.title.as_str())
        )?;
    }
    for t in graph.tasks.iter().filter(|t| is_epic(t)) {
        let done = t.subtasks.map_or_else(
            || "not counted".to_owned(),
            |s| format!("{} of {} closed", s.closed, s.total),
        );
        writeln!(
            out,
            "{}  epic, {done}  {}",
            t.id,
            one_line(t.title.as_str())
        )?;
    }
    let closed = graph.tasks.iter().filter(|t| !is_epic(t) && is_closed(t));
    match closed.count() {
        0 => {}
        n => writeln!(out, "{n} closed near them")?,
    }
    if graph.tasks.is_empty() {
        writeln!(out, "no tasks")?;
    }
    if graph.truncated {
        writeln!(out, "Open work may be left out at the server's limits.")?;
    }
    if graph.chains_truncated {
        writeln!(
            out,
            "A chain through other projects wasn't followed to its end, so a task may hold up more."
        )?;
    }
    if graph.closed_truncated {
        writeln!(
            out,
            "Closed work, and open work past it, may be left out at the server's limits."
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use muster_api::{ProjectGraph, ProjectList, ProjectView, RepoView};
    use muster_core::ExitCode;

    use crate::commands::shared::testing::Rig;

    #[test]
    fn adds_and_lists_projects() {
        let rig = Rig::new();
        let p: ProjectView = rig
            .run(&[
                "--json",
                "project",
                "add",
                "uwb",
                "--name",
                "UWB positioning",
            ])
            .json();
        assert_eq!(
            (p.key.to_string(), p.name.as_str()),
            ("uwb".to_owned(), "UWB positioning")
        );
        assert_eq!(p.next_number.to_string(), "1");
        rig.run(&["project", "add", "web", "--name", "Web"]).out();
        let l: ProjectList = rig.run(&["--json", "project", "list"]).json();
        assert_eq!(l.projects.len(), 2);
        assert_eq!(
            rig.run(&["project", "list"]).out(),
            "uwb  UWB positioning\nweb  Web\n"
        );
        assert_eq!(
            rig.run(&["project", "add", "ml", "--name", "ML"]).out(),
            "added ml  ML\n"
        );
    }

    #[test]
    fn a_graph_ranks_what_holds_up_the_most_and_counts_each_epic() {
        let rig = Rig::new();
        rig.add_project("uwb");
        for title in ["Relay", "Filter", "Release", "Docs"] {
            rig.run(&["--project", "uwb", "create", title]).out();
        }
        rig.run(&["--project", "uwb", "create", "Phase 1", "--kind", "epic"])
            .out();
        for (from, kind, to) in [
            ("uwb-2", "blocks", "uwb-1"),
            ("uwb-1", "blocks", "uwb-3"),
            ("uwb-4", "blocks", "uwb-2"),
            ("uwb-5", "parent_of", "uwb-4"),
            ("uwb-5", "parent_of", "uwb-3"),
        ] {
            rig.run(&["link", from, kind, to]).out();
        }
        rig.run(&["close", "uwb-4", "--force", "--report", "done"])
            .out();
        assert_eq!(
            rig.run(&["project", "graph", "uwb"]).out(),
            "uwb-2  ready  holds up 2  Filter\n\
             uwb-1  waiting  holds up 1  Relay\n\
             uwb-3  waiting  Release\n\
             uwb-5  epic, 1 of 2 closed  Phase 1\n\
             1 closed near them\n"
        );
        let near: ProjectGraph = rig
            .run(&["--json", "project", "graph", "uwb", "--hops", "0"])
            .json();
        let ids: Vec<String> = near.tasks.iter().map(|t| t.id.to_string()).collect();
        assert_eq!(ids, ["uwb-2"]);
        assert_eq!(
            rig.run(&["project", "graph", "uwb", "--frontier", "deferred"])
                .out(),
            "no tasks\n"
        );
        assert_eq!(
            rig.run(&["project", "graph", "nope"]).code(),
            ExitCode::NotFound
        );
    }

    #[test]
    fn a_graph_says_why_a_count_may_be_low() {
        let said = |cut: &[&str]| {
            let mut graph = serde_json::json!({ "project": "uwb", "links": [], "tasks": [{
                "id": "uwb-1", "title": "Relay", "kind": "task", "status": "open",
                "display": "ready", "downstream_open": 2 }] });
            for field in cut {
                graph[*field] = true.into();
            }
            let mut out = Vec::new();
            super::lines(&mut out, &serde_json::from_value(graph).unwrap()).unwrap();
            String::from_utf8(out).unwrap()
        };
        let size = "Open work may be left out at the server's limits.\n";
        let chain = "A chain through other projects wasn't followed to its end, so a task may hold up more.\n";
        let closed =
            "Closed work, and open work past it, may be left out at the server's limits.\n";
        assert_eq!(said(&[]), "uwb-1  ready  holds up 2  Relay\n");
        let low = "uwb-1  ready  holds up 2+  Relay\n";
        assert_eq!(said(&["truncated"]), format!("{low}{size}"));
        assert_eq!(said(&["chains_truncated"]), format!("{low}{chain}"));
        assert_eq!(
            said(&["truncated", "chains_truncated"]),
            format!("{low}{size}{chain}")
        );
        // No count is low for it.
        assert_eq!(
            said(&["closed_truncated"]),
            format!("uwb-1  ready  holds up 2  Relay\n{closed}")
        );
    }

    #[test]
    fn a_duplicate_key_or_a_refused_name_is_bad_input() {
        let rig = Rig::new();
        rig.add_project("uwb");
        assert_eq!(
            rig.run(&["project", "add", "uwb", "--name", "again"])
                .code(),
            ExitCode::BadInput
        );
        for name in ["", "  ", &"x".repeat(101), "tab\there"] {
            let out = rig.run(&["project", "add", "ok", "--name", name]);
            assert_eq!(out.code(), ExitCode::BadInput, "{name:?}");
        }
        assert_eq!(
            rig.run(&["--json", "project", "list"])
                .json::<ProjectList>()
                .projects
                .len(),
            1
        );
    }

    #[test]
    fn maps_the_origin_remote_or_this_checkouts_path() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.init_repo(Some("git@github.com:aacruzgon/uwb.git"));
        let p: ProjectView = rig.run(&["--json", "project", "map", "uwb"]).json();
        assert_eq!(
            p.repos,
            [RepoView::Remote {
                url: "git@github.com:aacruzgon/uwb.git".parse().unwrap()
            }]
        );
        let p: ProjectView = rig
            .run(&["--json", "project", "map", "uwb", "--path"])
            .json();
        assert_eq!(p.repos.len(), 2);
        assert_eq!(
            p.repos[1],
            RepoView::Path {
                machine: "mac".parse().unwrap(),
                path: rig.work().to_str().unwrap().to_owned()
            }
        );
    }

    #[test]
    fn mapping_outside_a_repository_or_without_an_origin_is_bad_input() {
        let rig = Rig::new();
        rig.add_project("uwb");
        let outside = rig.run(&["project", "map", "uwb"]);
        assert_eq!(outside.code(), ExitCode::BadInput);
        assert!(outside.problem().detail().contains("git repository"));
        rig.init_repo(None);
        let none = rig.run(&["project", "map", "uwb"]);
        assert_eq!(none.code(), ExitCode::BadInput);
        assert!(none.problem().detail().contains("--path"));
        // The path still maps.
        rig.run(&["project", "map", "uwb", "--path"]).out();
        assert_eq!(
            rig.run(&["project", "map", "nope", "--path"]).code(),
            ExitCode::NotFound
        );
    }

    #[test]
    fn an_origin_that_is_not_a_remote_url_is_bad_input_and_maps_nothing() {
        for origin in [
            "/srv/git/uwb.git",
            "file:///srv/git/uwb.git",
            "https://github.com",
            "a b",
        ] {
            let rig = Rig::new();
            rig.add_project("uwb");
            rig.init_repo(Some(origin));
            let out = rig.run(&["project", "map", "uwb"]);
            assert_eq!(out.code(), ExitCode::BadInput, "{origin}");
            let problem = out.problem();
            let detail = problem.detail();
            assert!(
                detail.contains(origin) && detail.contains("--path"),
                "{detail}"
            );
            let list: ProjectList = rig.run(&["--json", "project", "list"]).json();
            assert_eq!(list.projects[0].repos, [], "{origin}");
            // The path still maps such a repository.
            rig.run(&["project", "map", "uwb", "--path"]).out();
        }
    }
}
