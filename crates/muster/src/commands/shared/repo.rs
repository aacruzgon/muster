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
use muster_core::{Machine, ProjectKey};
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
/// digits, `.` and `-` written `_` (`projects-100.99.23.103_7070.json`). The file also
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

/// The hosts known to treat the path of a repository as case-insensitive: `Org/Repo` and
/// `org/repo` are one repository there. Any other host, a self-hosted server above all,
/// may be case-sensitive, so its paths are compared as they are.
const CASE_INSENSITIVE_PATHS: [&str; 4] =
    ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org"];

/// A remote URL in one spelling, so that the Mac's `git@host:org/repo.git` and the PC's
/// `https://host/org/repo` name the same repository: no scheme, no user, no port, `/`
/// between host and path, and no trailing `/` or `.git`. The host is in lower case
/// always, and the path only on a host in [`CASE_INSENSITIVE_PATHS`].
///
/// An ssh host alias (`git@github-work:org/repo`, where `~/.ssh/config` says which host
/// `github-work` is) has no spelling this function can see through: it isn't the host's
/// name, so it matches nothing else. Such a repository is mapped by its path instead
/// (`muster project map KEY --path`).
pub(in crate::commands) fn canonical_remote(url: &str) -> String {
    let url = url.trim();
    let (scheme, rest) = url
        .split_once("://")
        .map_or((false, url), |(_, rest)| (true, rest));
    // A `user@` before the host.
    let rest = match rest.split_once('@') {
        Some((user, after)) if !user.contains('/') => after,
        _ => rest,
    };
    let (host, path) = if scheme {
        // `host[:port]/path`: the port says how to reach the repository, not which it is
        // (`ssh://host:22/...` and `https://host/...` are one repository).
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = match host.rsplit_once(':') {
            Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                name
            }
            _ => host,
        };
        (host, path.trim_start_matches('/'))
    } else {
        // scp's `host:path`, or a bare path.
        match rest.find(['/', ':']) {
            Some(at) => (&rest[..at], rest[at + 1..].trim_start_matches('/')),
            None => (rest, ""),
        }
    };
    // A host name ignores case. A path does only where the host is known to treat it so
    // (GitHub's `Aacruzgon/Muster` is `aacruzgon/muster`); on any other host, `Repo` and
    // `repo` may be two repositories.
    let host = host.to_lowercase();
    let path = path.trim_end_matches('/');
    let path = if CASE_INSENSITIVE_PATHS.contains(&host.as_str()) {
        path.to_lowercase()
    } else {
        path.to_owned()
    };
    let path = path.strip_suffix(".git").unwrap_or(&path);
    format!("{host}/{path}")
}

/// The project a repo maps to on `machine`: by its `origin` remote first, then by its
/// path. A remote maps to one project and a path to one project per machine (the store
/// refuses a second), so the first match is the only one.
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
            "ssh://git@github.com:22/aacruzgon/muster.git",
            "https://github.com:443/aacruzgon/muster",
            "git@github.com:aacruzgon/muster.git",
            " git@github.com:aacruzgon/muster \n",
            // Case is ignored in the host, and in the path on a host known to ignore it.
            "https://github.com/AACruzgon/Muster",
            "git@GitHub.com:aacruzgon/MUSTER.GIT",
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
            // An ssh host alias is a name only `~/.ssh/config` knows: it matches nothing.
            "git@github-work:aacruzgon/muster.git",
        ] {
            assert_ne!(
                canonical_remote(other),
                "github.com/aacruzgon/muster",
                "{other}"
            );
        }
    }

    #[test]
    fn the_path_of_a_remote_ignores_case_only_on_the_hosts_known_to_ignore_it() {
        for host in ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org"] {
            assert_eq!(
                canonical_remote(&format!("git@{host}:Org/Repo.git")),
                canonical_remote(&format!("https://{}/org/repo", host.to_uppercase())),
                "{host}"
            );
        }
        // A self-hosted server may be case-sensitive: the host still ignores case, the
        // path does not, and `.git` is cut only as it is written.
        assert_eq!(
            canonical_remote("git@Git.Example.com:Org/Repo.git"),
            "git.example.com/Org/Repo"
        );
        assert_eq!(
            canonical_remote("https://git.example.com/Org/Repo"),
            canonical_remote("ssh://git@GIT.EXAMPLE.COM:22/Org/Repo.git")
        );
        assert_ne!(
            canonical_remote("https://git.example.com/Org/Repo"),
            canonical_remote("https://git.example.com/org/repo")
        );
        // A host that only contains a known one is not it.
        assert_ne!(
            canonical_remote("https://notgithub.com/Org/Repo"),
            canonical_remote("https://notgithub.com/org/repo")
        );
        assert_ne!(
            canonical_remote("https://github.com.example.com/Org/Repo"),
            canonical_remote("https://github.com.example.com/org/repo")
        );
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

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            rng_algorithm: RngAlgorithm::ChaCha,
            rng_seed: RngSeed::Fixed(0x00C2),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// For any host, owner and repository: every spelling of the same remote, in the
        /// transport, the user, the port, a trailing `/` or `.git` and the host's case, is one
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
                format!("ssh://git@{host}:2222/{owner}/{name}.git"),
                format!("git@{host}:{owner}/{name}.git"),
                format!("git@{}:{owner}/{name}", host.to_uppercase()),
            ] {
                prop_assert_eq!(&canonical_remote(&url), &canonical, "{}", url);
            }
            prop_assume!(other != name);
            prop_assert_ne!(canonical_remote(&format!("git@{host}:{owner}/{other}.git")), canonical);
        }

        /// Two remotes match if and only if they are equal under their host's rule: the
        /// host ignoring case, the path ignoring it only on a host known to. The second
        /// remote is the first with its case toggled (and, sometimes, one letter
        /// changed), spelled in any transport, so both outcomes are common.
        #[test]
        fn two_remotes_match_iff_they_are_equal_under_their_hosts_rule(
            host in prop::sample::select(vec![
                "github.com", "GitHub.com", "gitlab.com", "codeberg.org", "bitbucket.org",
                "git.example.com", "Git.Example.com", "notgithub.com", "github.com.example.com",
            ]),
            other_host in prop::sample::select(vec!["github.com", "git.example.com", "GIT.EXAMPLE.COM"]),
            change_host in any::<bool>(),
            owner in "[a-z]{1,3}",
            name in "[a-z]{1,3}",
            mask in prop::collection::vec(any::<bool>(), 8),
            replace in prop::option::of(0usize..8),
            from in 0usize..3,
            to in 0usize..3,
        ) {
            let path = format!("{owner}/{name}");
            let toggled: String = path
                .chars()
                .zip(mask.iter().cycle())
                .enumerate()
                .map(|(i, (c, up))| match c {
                    '/' => '/',
                    _ if replace == Some(i) => if c == 'z' { 'a' } else { char::from(c as u8 + 1) },
                    _ if *up => c.to_ascii_uppercase(),
                    _ => c,
                })
                .collect();
            let other = if change_host { other_host } else { host };
            let spell = |kind: usize, host: &str, path: &str| match kind {
                0 => format!("https://{host}/{path}.git"),
                1 => format!("git@{host}:{path}"),
                _ => format!("ssh://git@{host}:22/{path}/"),
            };
            let a = spell(from, host, &path);
            let b = spell(to, other, &toggled);
            let known = CASE_INSENSITIVE_PATHS.contains(&host.to_lowercase().as_str());
            let same_path = if known { path.to_lowercase() == toggled.to_lowercase() } else { path == toggled };
            let expected = host.to_lowercase() == other.to_lowercase() && same_path;
            prop_assert_eq!(canonical_remote(&a) == canonical_remote(&b), expected, "{} / {}", a, b);
            let projects = [project("uwb", vec![remote(&a)])];
            let found = project_of(&projects, &repo("/x", Some(&b)), &"mac".parse().unwrap());
            prop_assert_eq!(found.is_some(), expected, "{} / {}", a, b);
            // The test store applies the same rule to what it maps.
            prop_assert_eq!(muster_testkit::mem::same_remote(&a, &b), expected, "{} / {}", a, b);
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
        "http://100.99.23.103:7070".parse().unwrap()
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
        assert_eq!(cache_file(&server()), "projects-100.99.23.103_7070.json");
        assert_ne!(cache_file(&server()), cache_file(&other));
        // Another server's list, even under this server's file name, is no cache.
        let (_dir, file) = cache_with(now());
        assert!(read_cache(&file, &other, now()).is_none());
        assert!(read_cache(&file, &server(), now()).is_some());
    }
}
