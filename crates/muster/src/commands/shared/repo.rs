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

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jiff::{SignedDuration, Timestamp};
use muster_api::{ProjectList, ProjectView, RepoView};
use muster_core::{Machine, ProjectKey};
use serde::{Deserialize, Serialize};

use super::Host;
use crate::commands::Context;
use crate::error::CliError;

/// How long a fetched project list is used.
const FRESH_FOR: SignedDuration = SignedDuration::from_secs(60);

/// The cache's file name, in the cache directory.
const CACHE_FILE: &str = "projects.json";

/// A checkout: its root on this machine, and its `origin` remote, if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::commands) struct Repo {
    /// The repository's root directory.
    pub(in crate::commands) root: String,
    /// The `origin` remote's URL.
    pub(in crate::commands) origin: Option<String>,
}

/// The repository `dir` is in, or `None` when it isn't in one (or `git` isn't there).
pub(in crate::commands) fn discover(dir: &Path) -> Option<Repo> {
    let root = git(dir, &["rev-parse", "--show-toplevel"])?;
    let origin = git(dir, &["config", "--get", "remote.origin.url"]);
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

/// A remote URL in one spelling, so that the Mac's `git@host:org/repo.git` and the PC's
/// `https://host/org/repo` name the same repository: no scheme, no user, the host in
/// lower case, `/` between host and path, and no trailing `/` or `.git`.
pub(in crate::commands) fn canonical_remote(url: &str) -> String {
    let url = url.trim();
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    // A `user@` before the host; the host ends at the first `/` or, in scp's spelling, `:`.
    let rest = match rest.split_once('@') {
        Some((user, after)) if !user.contains('/') => after,
        _ => rest,
    };
    let (host, path) = match rest.find(['/', ':']) {
        Some(at) => (&rest[..at], rest[at + 1..].trim_start_matches('/')),
        None => (rest, ""),
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    format!("{}/{path}", host.to_lowercase())
}

/// The project a repo maps to on `machine`: by its `origin` remote first, then by its
/// path. Two projects can't map one remote or one path, so the first match is the one.
pub(in crate::commands) fn project_of(
    projects: &[ProjectView],
    repo: &Repo,
    machine: &Machine,
) -> Option<ProjectKey> {
    let by_remote = repo.origin.as_deref().and_then(|origin| {
        let origin = canonical_remote(origin);
        projects.iter().find(|p| {
            p.repos
                .iter()
                .any(|r| matches!(r, RepoView::Remote { url } if canonical_remote(url) == origin))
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

/// The cached list and when it was fetched.
#[derive(Debug, Serialize, Deserialize)]
struct Cached {
    fetched_at: Timestamp,
    projects: Vec<ProjectView>,
}

fn cache_path(host: &Host<'_>) -> Option<PathBuf> {
    host.cache.map(|dir| dir.join(CACHE_FILE))
}

/// The cached list, if there is one no older than 60 seconds at `now`. A file that is
/// missing, unreadable, from the future (a clock set back) or not a cache is no cache.
fn read_cache(path: &Path, now: Timestamp) -> Option<Vec<ProjectView>> {
    let cached: Cached = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let age = now.duration_since(cached.fetched_at);
    (SignedDuration::ZERO <= age && age < FRESH_FOR).then_some(cached.projects)
}

/// Keeps `projects`, written beside the cache and moved into place, so a reader never
/// sees half a file. A cache that can't be written is only a cache that isn't there.
fn write_cache(path: &Path, now: Timestamp, projects: &[ProjectView]) {
    let cached = Cached {
        fetched_at: now,
        projects: projects.to_vec(),
    };
    let Ok(bytes) = serde_json::to_vec(&cached) else {
        return;
    };
    let Some(dir) = path.parent() else { return };
    let temporary = dir.join(format!("{CACHE_FILE}.{}", std::process::id()));
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&temporary, bytes))
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

/// Throws the cached list away, after a write that changes it.
pub(in crate::commands) fn forget(host: &Host<'_>) {
    if let Some(path) = cache_path(host) {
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
    let path = cache_path(host);
    if let Some(fresh) = path.as_deref().and_then(|p| read_cache(p, now)) {
        return Ok(fresh);
    }
    let list: ProjectList = ctx.client.read("/projects", &[])?;
    if let Some(path) = &path {
        write_cache(path, now, &list.projects);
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
    if let Some(path) = cache_path(host) {
        write_cache(&path, now, &list.projects);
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
    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed};

    use super::*;

    fn project(key: &str, repos: Vec<RepoView>) -> ProjectView {
        ProjectView {
            key: key.parse().unwrap(),
            name: key.parse().unwrap(),
            repos,
            next_number: serde_json::from_value(serde_json::json!(1)).unwrap(),
            created_at: "2026-11-24T00:00:00Z".parse().unwrap(),
        }
    }

    fn remote(url: &str) -> RepoView {
        RepoView::Remote {
            url: url.to_owned(),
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
    fn a_remote_has_one_spelling_whatever_the_transport() {
        let same = [
            "https://github.com/aacruzgon/muster.git",
            "https://github.com/aacruzgon/muster",
            "https://github.com/aacruzgon/muster/",
            "https://aacruzgon@GitHub.com/aacruzgon/muster.git",
            "ssh://git@github.com/aacruzgon/muster.git",
            "git@github.com:aacruzgon/muster.git",
            " git@github.com:aacruzgon/muster \n",
        ];
        for url in same {
            assert_eq!(
                canonical_remote(url),
                "github.com/aacruzgon/muster",
                "{url}"
            );
        }
        for other in [
            "https://github.com/aacruzgon/other.git",
            "https://gitlab.com/aacruzgon/muster.git",
            "https://github.com/someone/muster.git",
        ] {
            assert_ne!(
                canonical_remote(other),
                "github.com/aacruzgon/muster",
                "{other}"
            );
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            rng_algorithm: RngAlgorithm::ChaCha,
            rng_seed: RngSeed::Fixed(0x00C2),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// For any host, owner and repository: every spelling of the same remote is one
        /// canonical form, and a different repository is another.
        #[test]
        fn every_spelling_of_a_remote_is_one_form(
            host in "[a-z][a-z0-9]{0,8}\\.(com|org|dev)",
            owner in "[a-z][a-z0-9-]{0,10}",
            name in "[a-z][a-z0-9_-]{0,10}",
            other in "[a-z][a-z0-9_-]{0,10}",
        ) {
            let canonical = canonical_remote(&format!("https://{host}/{owner}/{name}"));
            for url in [
                format!("https://{host}/{owner}/{name}.git"),
                format!("https://{host}/{owner}/{name}/"),
                format!("https://me@{host}/{owner}/{name}.git"),
                format!("ssh://git@{host}/{owner}/{name}.git"),
                format!("git@{host}:{owner}/{name}.git"),
                format!("git@{}:{owner}/{name}", host.to_uppercase()),
            ] {
                prop_assert_eq!(&canonical_remote(&url), &canonical, "{}", url);
            }
            prop_assume!(other != name);
            prop_assert_ne!(canonical_remote(&format!("git@{host}:{owner}/{other}.git")), canonical);
        }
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
    }

    fn now() -> Timestamp {
        "2026-11-24T12:00:00Z".parse().unwrap()
    }

    fn cache_with(fetched_at: Timestamp) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested").join(CACHE_FILE);
        write_cache(&file, fetched_at, &[project("uwb", vec![])]);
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
            assert_eq!(read_cache(&file, now()).is_some(), fresh, "{age} s old");
        }
        // Written at a time that hasn't come (the clock was set back): not trusted.
        let (_dir, file) = cache_with(now() + SignedDuration::from_secs(5));
        assert!(read_cache(&file, now()).is_none());
    }

    #[test]
    fn a_cache_that_is_missing_or_garbage_is_no_cache_and_a_write_that_fails_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_cache(&dir.path().join("none.json"), now()).is_none());
        let garbage = dir.path().join("garbage.json");
        std::fs::write(&garbage, "{\"fetched_at\": 1").unwrap();
        assert!(read_cache(&garbage, now()).is_none());
        // A cache directory that is a file: nothing is written, nothing fails.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, "x").unwrap();
        write_cache(&blocked.join(CACHE_FILE), now(), &[]);
        assert!(blocked.is_file());
    }

    #[test]
    fn a_cache_is_rewritten_whole_and_leaves_no_temporary_file() {
        let (dir, file) = cache_with(now());
        write_cache(&file, now(), &[project("web", vec![])]);
        let list = read_cache(&file, now()).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key.to_string(), "web");
        let names: Vec<_> = std::fs::read_dir(dir.path().join("nested"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(CACHE_FILE)]);
    }
}
