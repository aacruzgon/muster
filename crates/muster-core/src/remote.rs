//! The rule that says when two remote URLs name one repository (docs/data-model.md,
//! "Projects"; docs/cli-and-api.md, "Commands").
//!
//! It lives here, once, so that the CLI's repo lookup, the in-memory store and the
//! SurrealDB store tell the same remotes apart. It does no I/O: a remote is read from
//! its text alone.

use core::fmt;
use core::hash::{Hash, Hasher};

/// The hosts known to treat the path of a repository as case-insensitive. Any other host,
/// a self-hosted server above all, may be case-sensitive, so its paths are compared as
/// they are.
const CASE_INSENSITIVE_PATHS: [&str; 4] =
    ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org"];

/// A repository's remote URL: the text as the user gave it, and the canonical form that
/// decides equality.
///
/// Two remotes are equal when they name one repository under their host's rule:
///
/// - the host is always compared ignoring case;
/// - the path ignores case only on `github.com`, `gitlab.com`, `codeberg.org` and
///   `bitbucket.org`, and every other host compares it exactly;
/// - the ssh, scp and https spellings of one remote are equal, so a user, a port in an
///   `ssh://` or `https://` URL, a trailing `/` and a trailing `.git` never matter.
///
/// [`Eq`] and [`Hash`] follow that rule and look at nothing else, so `git@GitHub.com:Org/Repo.git`
/// and `https://github.com/org/repo` are one key in a map. [`RepoRemote::as_str`] and
/// [`Display`](fmt::Display) give the remote as it was written, which is what is stored
/// and shown.
///
/// An ssh host alias (`git@github-work:org/repo`, where `~/.ssh/config` says which host
/// `github-work` is) has no spelling this type can see through: it isn't the host's name,
/// so it equals nothing else. Such a repository is mapped by its path instead.
///
/// ```
/// use muster_core::RepoRemote;
///
/// let ssh = RepoRemote::new("git@GitHub.com:Aacruzgon/Muster.git");
/// let https = RepoRemote::new("https://github.com/aacruzgon/muster");
/// assert_eq!(ssh, https);
/// assert_eq!(ssh.canonical(), "github.com/aacruzgon/muster");
/// assert_eq!(ssh.as_str(), "git@GitHub.com:Aacruzgon/Muster.git");
/// ```
#[derive(Debug, Clone)]
pub struct RepoRemote {
    given: String,
    canonical: String,
}

impl RepoRemote {
    /// A remote read from `url`, kept as written. Any text is accepted: a URL the rule
    /// can't make sense of has a canonical form that equals no real remote's.
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        let given = url.into();
        let canonical = canonicalise(&given);
        Self { given, canonical }
    }

    /// The remote as it was given.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.given
    }

    /// The remote in one spelling, `host/path`: no scheme, user or port, no trailing `/`
    /// or `.git`, the host in lower case and the path in lower case only on a host that
    /// ignores case there.
    #[must_use]
    pub fn canonical(&self) -> &str {
        &self.canonical
    }
}

impl PartialEq for RepoRemote {
    fn eq(&self, other: &Self) -> bool {
        self.canonical == other.canonical
    }
}

impl Eq for RepoRemote {}

impl Hash for RepoRemote {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.canonical.hash(state);
    }
}

impl fmt::Display for RepoRemote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.given)
    }
}

impl AsRef<str> for RepoRemote {
    fn as_ref(&self) -> &str {
        &self.given
    }
}

impl From<&str> for RepoRemote {
    fn from(url: &str) -> Self {
        Self::new(url)
    }
}

impl From<String> for RepoRemote {
    fn from(url: String) -> Self {
        Self::new(url)
    }
}

fn canonicalise(url: &str) -> String {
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed};

    use super::*;

    fn canonical(url: &str) -> String {
        RepoRemote::new(url).canonical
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
        let first = RepoRemote::new(same[0]);
        for url in same {
            assert_eq!(canonical(url), "github.com/aacruzgon/muster", "{url}");
            assert_eq!(RepoRemote::new(url), first, "{url}");
        }
        for other in [
            "https://github.com/aacruzgon/other.git",
            "https://gitlab.com/aacruzgon/muster.git",
            "https://github.com/someone/muster.git",
            // An ssh host alias is a name only `~/.ssh/config` knows: it matches nothing.
            "git@github-work:aacruzgon/muster.git",
        ] {
            assert_ne!(RepoRemote::new(other), first, "{other}");
        }
    }

    #[test]
    fn the_path_of_a_remote_ignores_case_only_on_the_hosts_known_to_ignore_it() {
        for host in ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org"] {
            assert_eq!(
                RepoRemote::new(format!("git@{host}:Org/Repo.git")),
                RepoRemote::new(format!("https://{}/org/repo", host.to_uppercase())),
                "{host}"
            );
        }
        // A self-hosted server may be case-sensitive: the host still ignores case, the
        // path does not, and `.git` is cut only as it is written.
        assert_eq!(
            canonical("git@Git.Example.com:Org/Repo.git"),
            "git.example.com/Org/Repo"
        );
        assert_eq!(
            RepoRemote::new("https://git.example.com/Org/Repo"),
            RepoRemote::new("ssh://git@GIT.EXAMPLE.COM:22/Org/Repo.git")
        );
        assert_ne!(
            RepoRemote::new("https://git.example.com/Org/Repo"),
            RepoRemote::new("https://git.example.com/org/repo")
        );
        // A host that only contains a known one is not it.
        assert_ne!(
            RepoRemote::new("https://notgithub.com/Org/Repo"),
            RepoRemote::new("https://notgithub.com/org/repo")
        );
        assert_ne!(
            RepoRemote::new("https://github.com.example.com/Org/Repo"),
            RepoRemote::new("https://github.com.example.com/org/repo")
        );
    }

    #[test]
    fn a_leading_slash_run_and_a_colon_that_is_not_a_port_are_read_as_they_are() {
        // `https://host//org/repo` names the path `org/repo`.
        assert_eq!(
            RepoRemote::new("https://github.com//Org/Repo"),
            RepoRemote::new("https://github.com/org/repo")
        );
        assert_eq!(
            RepoRemote::new("git@github.com:/Org/Repo.git"),
            RepoRemote::new("https://github.com/org/repo")
        );
        // Only digits make a port: any other `:text` is part of the host's name.
        assert_ne!(
            RepoRemote::new("https://github.com:abc/org/repo"),
            RepoRemote::new("https://github.com/org/repo")
        );
        assert_eq!(
            canonical("https://github.com:abc/org/repo"),
            "github.com:abc/org/repo"
        );
    }

    #[test]
    fn a_remote_keeps_the_text_it_was_given_for_display_and_storage() {
        let given = "git@GitHub.com:Aacruzgon/Muster.git";
        let remote = RepoRemote::new(given);
        assert_eq!(remote.as_str(), given);
        assert_eq!(remote.as_ref(), given);
        assert_eq!(remote.to_string(), given);
        assert_eq!(remote.canonical(), "github.com/aacruzgon/muster");
        // Not trimmed: the user's text is kept whole, only the comparison trims.
        assert_eq!(RepoRemote::from(" x \n").as_str(), " x \n");
        assert_eq!(RepoRemote::from(String::from("a")), RepoRemote::from("a"));
    }

    #[test]
    fn hash_follows_equality_so_one_remote_is_one_key() {
        let mut set = HashSet::new();
        assert!(set.insert(RepoRemote::new("git@GitHub.com:Org/Repo.git")));
        assert!(!set.insert(RepoRemote::new("https://github.com/org/repo")));
        assert!(set.insert(RepoRemote::new("https://git.example.com/Org/Repo")));
        assert!(set.insert(RepoRemote::new("https://git.example.com/org/repo")));
        assert_eq!(set.len(), 3);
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
        /// transport, the user, the port, a trailing `/` or `.git` and the host's case, is
        /// one canonical form, and a different repository is another.
        #[test]
        fn every_spelling_of_a_remote_is_one_form(
            host in "[a-z][a-z0-9]{0,8}\\.(com|org|dev)",
            owner in "[a-z][a-z0-9-]{0,10}",
            name in "[a-z][a-z0-9_-]{0,10}",
            other in "[a-z][a-z0-9_-]{0,10}",
        ) {
            let form = RepoRemote::new(format!("https://{host}/{owner}/{name}"));
            for url in [
                format!("https://{host}/{owner}/{name}.git"),
                format!("https://{host}/{owner}/{name}/"),
                format!("https://me@{host}/{owner}/{name}.git"),
                format!("ssh://git@{host}/{owner}/{name}.git"),
                format!("ssh://git@{host}:2222/{owner}/{name}.git"),
                format!("git@{host}:{owner}/{name}.git"),
                format!("git@{}:{owner}/{name}", host.to_uppercase()),
            ] {
                let spelled = RepoRemote::new(&url);
                prop_assert_eq!(&spelled, &form, "{}", url);
                prop_assert_eq!(spelled.canonical(), form.canonical(), "{}", url);
            }
            prop_assume!(other != name);
            prop_assert_ne!(RepoRemote::new(format!("git@{host}:{owner}/{other}.git")), form);
        }

        /// Two remotes are equal if and only if they are the same under their host's rule:
        /// the host ignoring case, the path ignoring it only on a host known to. The second
        /// remote is the first with its case toggled (and, sometimes, one letter changed),
        /// spelled in any transport, so both outcomes are common. Equal remotes hash alike.
        #[test]
        fn two_remotes_are_equal_iff_they_are_the_same_under_their_hosts_rule(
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
            // The oracle names the four hosts itself: it must not read the list under test.
            let known = ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org"]
                .contains(&host.to_lowercase().as_str());
            let same_path = if known { path.to_lowercase() == toggled.to_lowercase() } else { path == toggled };
            let expected = host.to_lowercase() == other.to_lowercase() && same_path;
            let (a, b) = (RepoRemote::new(a), RepoRemote::new(b));
            prop_assert_eq!(a == b, expected, "{} / {}", a, b);
            let distinct: HashSet<_> = [a.clone(), b.clone()].into_iter().collect();
            prop_assert_eq!(distinct.len(), if expected { 1 } else { 2 }, "{} / {}", a, b);
        }
    }
}
