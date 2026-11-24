//! `muster project add | list | map`: projects, and which repository belongs to which.
//!
//! `map` records the current repository on the server, so both machines share it: by its
//! `origin` remote, or, with `--path`, by this checkout's path on this machine.
//! Nothing is written into the repository.

use jiff::Timestamp;
use muster_api::{CreateProjectBody, MapRepoBody, ProjectList, ProjectView, RepoView};
use muster_core::{ProjectName, RepoRemote};

use super::Context;
use super::shared::{self, CommandError, Host, format, repo};
use crate::cli::ProjectCommand;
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

#[cfg(test)]
mod tests {
    use muster_api::{ProjectList, ProjectView, RepoView};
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
