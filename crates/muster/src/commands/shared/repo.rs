//! Which project the current repository belongs to: the repo-mapping lookup
//! (docs/cli-and-api.md, "Commands"), and the 60-second cache of the project list that
//! keeps it from asking `musterd` on every command (requirement F1).
//!
//! The server holds the mapping, so both machines share it; nothing is written into the
//! repo. The CLI looks the repo up by its `origin` remote, then by its path on this
//! machine.
//!
//! The cache is a file, since the CLI is one process per command. It holds only the
//! project list, which rarely changes, and only a fresh copy is used: a copy older than
//! 60 seconds is fetched again, and a server that can't be reached is never answered
//! from the cache (docs/topology.md). `project add` and `project map` throw it away.
//!
//! Each server has its own file, and the file names the server it came from, so a CLI
//! pointed at another `musterd` never reads the first one's projects.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jiff::{SignedDuration, Timestamp};
use muster_api::{ProjectList, ProjectView, RepoView};
use muster_core::{Machine, ProjectKey, RepoRemote};
use serde::{Deserialize, Serialize};

use super::Host;
use crate::commands::Context;
use crate::config::ServerUrl;
use crate::error::CliError;

/// How long a fetched project list is used.
const FRESH_FOR: SignedDuration = SignedDuration::from_secs(60);

/// The start of a cache file's name, in the cache directory: `projects-<server>.json`.
const CACHE_PREFIX: &str = "projects-";

/// The cache file's name for `server`: its host and port, with anything but letters,
/// digits, `.` and `-` written `_` (`projects-musterd.example_7070.json`). The file also
/// names the server in full, so two that spell alike are still told apart.
pub(in crate::commands) fn cache_file(server: &ServerUrl) -> String {
    let authority = server.as_str().trim_start_matches("http://");
    let safe: String = authority
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{CACHE_PREFIX}{safe}.json")
}

/// A checkout: its root on this machine, and its `origin` remote, if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::commands) struct Repo {
    /// The repository's root directory.
    pub(in crate::commands) root: String,
    /// The `origin` remote's URL.
    pub(in crate::commands) origin: Option<String>,
}

/// The repository `dir` is in, or `None` when it isn't in one (or `git` isn't there).
///
/// The remote is what `git remote get-url origin` prints: the configured URL with git's
/// `url.<base>.insteadOf` rewrites applied, so a shorthand such as `gh:org/repo` is the
/// address it stands for, as the other machine sees it.
pub(in crate::commands) fn discover(dir: &Path) -> Option<Repo> {
    let root = git(dir, &["rev-parse", "--show-toplevel"])?;
    let origin = git(dir, &["remote", "get-url", "origin"]);
    Some(Repo { root, origin })
}

/// What `git` prints for `args` in `dir`, trimmed; `None` when it fails or prints nothing.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (out.status.success() && !text.is_empty()).then(|| text.to_owned())
}

/// The project a repo maps to on `machine`: by its `origin` remote first, then by its
/// path. A remote maps to one project and a path to one project per machine (the store
/// refuses a second), so the first match is the only one.
pub(in crate::commands) fn project_of(
    projects: &[ProjectView],
    repo: &Repo,
    machine: &Machine,
) -> Option<ProjectKey> {
    // An `origin` that isn't a remote URL maps nothing by its remote, as an ssh alias
    // doesn't: the path still does.
    let by_remote = repo
        .origin
        .as_deref()
        .and_then(|origin| RepoRemote::new(origin).ok())
        .and_then(|origin| {
            projects.iter().find(|p| {
                p.repos
                    .iter()
                    .any(|r| matches!(r, RepoView::Remote { url } if *url == origin))
            })
        });
    by_remote
        .or_else(|| {
            projects.iter().find(|p| {
                p.repos.iter().any(|r| {
                    matches!(r, RepoView::Path { machine: m, path }
                        if m == machine && *path == repo.root)
                })
            })
        })
        .map(|p| p.key.clone())
}

/// The cached list, which server it came from, and when it was fetched.
#[derive(Debug, Serialize, Deserialize)]
struct Cached {
    server: String,
    fetched_at: Timestamp,
    projects: Vec<ProjectView>,
}

fn cache_path(ctx: &Context, host: &Host<'_>) -> Option<PathBuf> {
    host.cache.map(|dir| dir.join(cache_file(ctx.server())))
}

/// `server`'s cached list, if there is one no older than 60 seconds at `now`. A file
/// that is missing, unreadable, from the future (a clock set back), another server's or
/// not a cache is no cache.
fn read_cache(path: &Path, server: &ServerUrl, now: Timestamp) -> Option<Vec<ProjectView>> {
    let cached: Cached = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let age = now.duration_since(cached.fetched_at);
    (cached.server == server.as_str() && SignedDuration::ZERO <= age && age < FRESH_FOR)
        .then_some(cached.projects)
}

/// Keeps `projects`, written beside the cache and moved into place, so a reader never
/// sees half a file. A cache that can't be written is only a cache that isn't there.
fn write_cache(path: &Path, server: &ServerUrl, now: Timestamp, projects: &[ProjectView]) {
    let cached = Cached {
        server: server.as_str().to_owned(),
        fetched_at: now,
        projects: projects.to_vec(),
    };
    let Ok(bytes) = serde_json::to_vec(&cached) else {
        return;
    };
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let mut temporary = name.to_owned();
    temporary.push(format!(".{}", std::process::id()));
    let temporary = dir.join(temporary);
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&temporary, bytes))
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

/// Throws the server's cached list away, after a write that changes it.
pub(in crate::commands) fn forget(ctx: &Context, host: &Host<'_>) {
    if let Some(path) = cache_path(ctx, host) {
        let _ = std::fs::remove_file(path);
    }
}

/// The project list from the server, remembered for 60 seconds.
///
/// # Errors
/// What asking `musterd` fails with, when the cache has no fresh copy.
pub(in crate::commands) fn projects(
    ctx: &Context,
    host: &Host<'_>,
    now: Timestamp,
) -> Result<Vec<ProjectView>, CliError> {
    let path = cache_path(ctx, host);
    if let Some(fresh) = path
        .as_deref()
        .and_then(|p| read_cache(p, ctx.server(), now))
    {
        return Ok(fresh);
    }
    let list: ProjectList = ctx.client.read("/projects", &[])?;
    if let Some(path) = &path {
        write_cache(path, ctx.server(), now, &list.projects);
    }
    Ok(list.projects)
}

/// Fetches the list afresh and keeps it: what `project list` shows.
///
/// # Errors
/// What asking `musterd` fails with.
pub(in crate::commands) fn fetch_projects(
    ctx: &Context,
    host: &Host<'_>,
    now: Timestamp,
) -> Result<Vec<ProjectView>, CliError> {
    let list: ProjectList = ctx.client.read("/projects", &[])?;
    if let Some(path) = cache_path(ctx, host) {
        write_cache(&path, ctx.server(), now, &list.projects);
    }
    Ok(list.projects)
}

/// The project the current repository maps to, for [`Context::project`]'s `mapped` step.
/// A repository that nothing maps, or a directory that isn't one, is `None`: the next
/// source (`MUSTER_PROJECT`) then answers. The server is asked only when it could
/// matter: when some project has a repo mapped at all.
///
/// # Errors
/// What asking `musterd` for the projects fails with.
pub(in crate::commands) fn mapped(
    ctx: &Context,
    host: &Host<'_>,
    now: Timestamp,
) -> Result<Option<ProjectKey>, CliError> {
    let projects = projects(ctx, host, now)?;
    if projects.iter().all(|p| p.repos.is_empty()) {
        return Ok(None);
    }
    Ok(discover(host.dir).and_then(|repo| project_of(&projects, &repo, ctx.agent().machine())))
}

#[cfg(test)]
mod tests {
    use muster_api::ProjectView;

    use super::*;

    fn project(key: &str, repos: Vec<RepoView>) -> ProjectView {
        ProjectView {
            key: key.parse().unwrap(),
            name: key.parse().unwrap(),
            repos,
            next_number: serde_json::from_value(serde_json::json!(1)).unwrap(),
            roadmap: None,
            created_at: "2026-11-24T00:00:00Z".parse().unwrap(),
        }
    }

    fn remote(url: &str) -> RepoView {
        RepoView::Remote {
            url: url.parse().unwrap(),
        }
    }

    fn path(machine: &str, path: &str) -> RepoView {
        RepoView::Path {
            machine: machine.parse().unwrap(),
            path: path.to_owned(),
        }
    }

    fn repo(root: &str, origin: Option<&str>) -> Repo {
        Repo {
            root: root.to_owned(),
            origin: origin.map(str::to_owned),
        }
    }

    #[test]
    fn a_remote_on_a_case_sensitive_host_maps_only_the_path_spelled_exactly() {
        let projects = [project(
            "uwb",
            vec![remote("git@git.example.com:Org/Repo.git")],
        )];
        let mac: Machine = "mac".parse().unwrap();
        let key = |url: &str| project_of(&projects, &repo("/x", Some(url)), &mac);
        assert!(key("https://GIT.example.com/Org/Repo").is_some());
        assert!(key("https://git.example.com/org/repo").is_none());
        assert!(key("https://git.example.com/ORG/REPO").is_none());
    }

    #[test]
    fn a_repo_maps_by_its_remote_first_then_by_its_path_on_this_machine() {
        let projects = [
            project("web", vec![path("mac", "/work/muster")]),
            project("uwb", vec![remote("git@github.com:aacruzgon/muster.git")]),
            project("ml", vec![path("debian", "/home/a/muster")]),
        ];
        let mac: Machine = "mac".parse().unwrap();
        let key = |r: &Repo, m: &Machine| project_of(&projects, r, m).map(|k| k.to_string());
        // The remote wins over a path that also matches.
        let both = repo("/work/muster", Some("https://github.com/aacruzgon/muster"));
        assert_eq!(key(&both, &mac).as_deref(), Some("uwb"));
        // No remote, or one nothing maps: the path on this machine.
        assert_eq!(
            key(&repo("/work/muster", None), &mac).as_deref(),
            Some("web")
        );
        let unmapped = repo("/work/muster", Some("https://example.com/x/y"));
        assert_eq!(key(&unmapped, &mac).as_deref(), Some("web"));
        // Another machine's path is not this machine's.
        assert_eq!(key(&repo("/home/a/muster", None), &mac), None);
        assert_eq!(
            key(&repo("/home/a/muster", None), &"debian".parse().unwrap()).as_deref(),
            Some("ml")
        );
        assert_eq!(key(&repo("/elsewhere", None), &mac), None);
        // Case is ignored in the remote, but not in a path.
        let shouted = repo("/x", Some("https://GITHUB.com/AACruzgon/MUSTER.git"));
        assert_eq!(key(&shouted, &mac).as_deref(), Some("uwb"));
        assert_eq!(key(&repo("/WORK/muster", None), &mac), None);
        // An ssh host alias maps nothing by its remote; the path still does.
        let alias = repo("/work/muster", Some("git@github-work:aacruzgon/muster.git"));
        assert_eq!(key(&alias, &mac).as_deref(), Some("web"));
        assert_eq!(
            key(
                &repo("/x", Some("git@github-work:aacruzgon/muster.git")),
                &mac
            ),
            None
        );
    }

    fn now() -> Timestamp {
        "2026-11-24T12:00:00Z".parse().unwrap()
    }

    fn server() -> ServerUrl {
        "http://musterd.example:7070".parse().unwrap()
    }

    fn cache_with(fetched_at: Timestamp) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested").join(cache_file(&server()));
        write_cache(&file, &server(), fetched_at, &[project("uwb", vec![])]);
        (dir, file)
    }

    #[test]
    fn a_cached_list_is_used_for_less_than_60_seconds() {
        let at = |secs: i64| now() - SignedDuration::from_secs(secs);
        for (age, fresh) in [
            (0, true),
            (1, true),
            (59, true),
            (60, false),
            (61, false),
            (3600, false),
        ] {
            let (_dir, file) = cache_with(at(age));
            assert_eq!(
                read_cache(&file, &server(), now()).is_some(),
                fresh,
                "{age} s old"
            );
        }
        // Written at a time that hasn't come (the clock was set back): not trusted.
        let (_dir, file) = cache_with(now() + SignedDuration::from_secs(5));
        assert!(read_cache(&file, &server(), now()).is_none());
    }

    #[test]
    fn a_cache_that_is_missing_or_garbage_is_no_cache_and_a_write_that_fails_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_cache(&dir.path().join("none.json"), &server(), now()).is_none());
        let garbage = dir.path().join("garbage.json");
        std::fs::write(&garbage, "{\"fetched_at\": 1").unwrap();
        assert!(read_cache(&garbage, &server(), now()).is_none());
        // A cache directory that is a file: nothing is written, nothing fails.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "x").unwrap();
        write_cache(&blocked.join(cache_file(&server())), &server(), now(), &[]);
        assert!(blocked.is_file());
    }

    #[test]
    fn a_cache_is_rewritten_whole_and_leaves_no_temporary_file() {
        let (dir, file) = cache_with(now());
        write_cache(&file, &server(), now(), &[project("web", vec![])]);
        let list = read_cache(&file, &server(), now()).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key.to_string(), "web");
        let names: Vec<_> = std::fs::read_dir(dir.path().join("nested"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(cache_file(&server()))]);
    }

    #[test]
    fn each_server_has_its_own_cache_and_never_reads_anothers() {
        let other: ServerUrl = "http://127.0.0.1:7070".parse().unwrap();
        assert_eq!(cache_file(&server()), "projects-musterd.example_7070.json");
        assert_ne!(cache_file(&server()), cache_file(&other));
        // Another server's list, even under this server's file name, is no cache.
        let (_dir, file) = cache_with(now());
        assert!(read_cache(&file, &other, now()).is_none());
        assert!(read_cache(&file, &server(), now()).is_some());
    }
}
