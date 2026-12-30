//! The rule that says when two remote URLs name one repository (docs/data-model.md,
//! "Projects"; docs/cli-and-api.md, "Commands").
//!
//! It lives here, once, so that the CLI's repo lookup, the in-memory store and the
//! SurrealDB store tell the same remotes apart. It does no I/O: a remote is read from
//! its text alone, and text that isn't a remote is refused when it is read, so no two
//! bad strings can compare equal.

use core::fmt;
use core::hash::{Hash, Hasher};
use core::str::FromStr;

use serde::{Deserialize, Serialize};

/// The hosts known to treat the path of a repository as case-insensitive. Any other host,
/// a self-hosted server above all, may be case-sensitive, so its paths are compared as
/// they are.
const CASE_INSENSITIVE_PATHS: [&str; 4] =
    ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org"];

/// A repository's remote URL: the text as the user gave it, and the canonical form that
/// decides equality.
///
/// # Accepted forms
///
/// [`RepoRemote::new`] accepts the spellings `git remote get-url origin` prints, and the
/// canonical form itself. Leading and trailing whitespace is ignored; anything else that
/// isn't a remote is refused ([`RemoteError`]).
///
/// | Form | Example |
/// | --- | --- |
/// | a URL | `https://github.com/org/repo.git`, `ssh://git@host:2222/org/repo` |
/// | scp-style | `git@github.com:org/repo.git` |
/// | the canonical form | `github.com/org/repo` |
///
/// In every form:
///
/// - the **host** is a name or an address of ASCII letters, digits, `-` and `_`, in
///   dot-separated labels that are none of them empty. A URL may carry a `user[:password]@`
///   before it and a `:port` after it, and scp-style a `user@`; they say how to reach the
///   repository, not which it is, and are dropped;
/// - the **path** after it is not empty once its leading `/`, trailing `/` and trailing
///   `.git` are taken off (`https://host/org/repo/.git` is `host/org/repo`);
/// - no character is whitespace, a control character or `\`;
/// - a URL's scheme is any scheme (`https`, `ssh`, `git`, ...): letters, digits, `+`, `-`
///   and `.`, starting with a letter. A `file:` URL has no host, so it is refused.
///
/// A bare path (`/home/me/repo`, `../repo`), a URL with no host or no path, a host with a
/// `:` that isn't a numeric port (`ssh://host:org/repo`), and text with a space in it are
/// refused.
///
/// # Equality
///
/// Two remotes are equal when they name one repository under their host's rule:
///
/// - the host is always compared ignoring case;
/// - the path ignores case only on `github.com`, `gitlab.com`, `codeberg.org` and
///   `bitbucket.org`, and every other host compares it exactly;
/// - the ssh, scp and https spellings of one remote are equal, so a user, a port in a
///   URL, a trailing `/` and any trailing `.git` never matter.
///
/// [`Eq`] and [`Hash`] follow that rule and look at nothing else, so `git@GitHub.com:Org/Repo.git`
/// and `https://github.com/org/repo` are one key in a map. [`RepoRemote::as_str`] and
/// [`Display`](fmt::Display) give the remote as it was written, which is what is stored
/// and shown. Reading [`RepoRemote::canonical`] again gives an equal remote.
///
/// An ssh host alias (`git@github-work:org/repo`, where `~/.ssh/config` says which host
/// `github-work` is) has no spelling this type can see through: it isn't the host's name,
/// so it equals nothing else. Such a repository is mapped by its path instead.
///
/// ```
/// use muster_core::RepoRemote;
///
/// let ssh = RepoRemote::new("git@GitHub.com:Aacruzgon/Muster.git")?;
/// let https = RepoRemote::new("https://github.com/aacruzgon/muster")?;
/// assert_eq!(ssh, https);
/// assert_eq!(ssh.canonical(), "github.com/aacruzgon/muster");
/// assert_eq!(ssh.as_str(), "git@GitHub.com:Aacruzgon/Muster.git");
///
/// assert!(RepoRemote::new("not a remote").is_err());
/// # Ok::<(), muster_core::RemoteError>(())
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoRemote {
    given: String,
    canonical: String,
}

/// Text that isn't a remote URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RemoteError {
    /// The text is empty or only whitespace.
    #[error("remote is empty")]
    Blank,
    /// The text holds whitespace, a control character or a backslash.
    #[error("remote holds a space, a control character or a backslash")]
    Space,
    /// A `scheme://` that isn't a scheme.
    #[error("remote has no valid url scheme")]
    BadScheme,
    /// There is no host, or it isn't a host name or address.
    #[error("remote has no host")]
    NoHost,
    /// There is a host and nothing after it.
    #[error("remote has no repository path")]
    NoPath,
}

impl RepoRemote {
    /// A remote read from `url`, kept as written.
    ///
    /// # Errors
    /// When `url` isn't a remote URL: it is blank, holds a space, has no host or has no
    /// path. The accepted forms are listed on the type.
    pub fn new(url: impl Into<String>) -> Result<Self, RemoteError> {
        let given = url.into();
        let canonical = canonicalise(&given)?;
        Ok(Self { given, canonical })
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

impl FromStr for RepoRemote {
    type Err = RemoteError;
    fn from_str(url: &str) -> Result<Self, RemoteError> {
        Self::new(url)
    }
}

impl TryFrom<String> for RepoRemote {
    type Error = RemoteError;
    fn try_from(url: String) -> Result<Self, RemoteError> {
        Self::new(url)
    }
}

impl From<RepoRemote> for String {
    fn from(remote: RepoRemote) -> Self {
        remote.given
    }
}

/// Reads `url` into `host/path`, or says what it isn't.
fn canonicalise(url: &str) -> Result<String, RemoteError> {
    let url = url.trim();
    if url.is_empty() {
        return Err(RemoteError::Blank);
    }
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return Err(RemoteError::Space);
    }
    let (host, path) = match url.split_once("://") {
        // `before` must be a scheme: a `://` inside a path (`host/a://b`) isn't one.
        Some((before, rest)) if !before.contains(['/', '@', ':']) => {
            if !is_scheme(before) {
                return Err(RemoteError::BadScheme);
            }
            // `[user[:password]@]host[:port]/path`: the port says how to reach the
            // repository, not which it is (`ssh://host:22/...` and `https://host/...` are
            // one repository).
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            let host = match host.rsplit_once(':') {
                Some((name, port))
                    if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    name
                }
                _ => host,
            };
            (host, path)
        }
        // scp's `[user@]host:path`, or `host/path`, the canonical form.
        _ => {
            let at = url.find(['/', ':']).ok_or(RemoteError::NoPath)?;
            let (host, path) = (&url[..at], &url[at + 1..]);
            (host.rsplit_once('@').map_or(host, |(_, host)| host), path)
        }
    };
    if !is_host(host) {
        return Err(RemoteError::NoHost);
    }
    // A host name ignores case. A path does only where the host is known to treat it so
    // (GitHub's `Aacruzgon/Muster` is `aacruzgon/muster`); on any other host, `Repo` and
    // `repo` may be two repositories.
    let host = host.to_ascii_lowercase();
    let path = if CASE_INSENSITIVE_PATHS.contains(&host.as_str()) {
        trim_path(&path.to_lowercase()).to_owned()
    } else {
        trim_path(path).to_owned()
    };
    if path.is_empty() {
        return Err(RemoteError::NoPath);
    }
    Ok(format!("{host}/{path}"))
}

/// `path` without its leading `/`s and its trailing `/`s and `.git`s, in any order
/// (`org/repo/.git`, `org/repo.git/`): the shortest path that names the same repository.
fn trim_path(path: &str) -> &str {
    let mut path = path.trim_start_matches('/');
    while let Some(shorter) = path.strip_suffix('/').or_else(|| path.strip_suffix(".git")) {
        path = shorter;
    }
    path
}

fn is_scheme(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// A host name or address: dot-separated labels, each of ASCII letters, digits, `-` and
/// `_`, and none empty.
fn is_host(text: &str) -> bool {
    text.split('.').all(|label| {
        !label.is_empty()
            && label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed, TestCaseError};

    use super::*;

    fn remote(url: impl Into<String>) -> RepoRemote {
        let url = url.into();
        RepoRemote::new(url.as_str()).unwrap_or_else(|e| panic!("{url:?} is refused: {e}"))
    }

    fn canonical(url: &str) -> String {
        remote(url).canonical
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
        let first = remote(same[0]);
        for url in same {
            assert_eq!(canonical(url), "github.com/aacruzgon/muster", "{url}");
            assert_eq!(remote(url), first, "{url}");
        }
        for other in [
            "https://github.com/aacruzgon/other.git",
            "https://gitlab.com/aacruzgon/muster.git",
            "https://github.com/someone/muster.git",
            // An ssh host alias is a name only `~/.ssh/config` knows: it matches nothing.
            "git@github-work:aacruzgon/muster.git",
        ] {
            assert_ne!(remote(other), first, "{other}");
        }
    }

    #[test]
    fn the_path_of_a_remote_ignores_case_only_on_the_hosts_known_to_ignore_it() {
        for host in ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org"] {
            assert_eq!(
                remote(format!("git@{host}:Org/Repo.git")),
                remote(format!("https://{}/org/repo", host.to_uppercase())),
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
            remote("https://git.example.com/Org/Repo"),
            remote("ssh://git@GIT.EXAMPLE.COM:22/Org/Repo.git")
        );
        assert_ne!(
            remote("https://git.example.com/Org/Repo"),
            remote("https://git.example.com/org/repo")
        );
        // A host that only contains a known one is not it.
        assert_ne!(
            remote("https://notgithub.com/Org/Repo"),
            remote("https://notgithub.com/org/repo")
        );
        assert_ne!(
            remote("https://github.com.example.com/Org/Repo"),
            remote("https://github.com.example.com/org/repo")
        );
    }

    #[test]
    fn a_leading_slash_run_and_a_colon_that_is_not_a_port_are_read_as_they_are() {
        // `https://host//org/repo` names the path `org/repo`.
        assert_eq!(
            remote("https://github.com//Org/Repo"),
            remote("https://github.com/org/repo")
        );
        assert_eq!(
            remote("git@github.com:/Org/Repo.git"),
            remote("https://github.com/org/repo")
        );
        // Only digits make a port: any other `:text` makes a host that isn't one.
        assert_eq!(
            RepoRemote::new("https://github.com:abc/org/repo"),
            Err(RemoteError::NoHost)
        );
    }

    #[test]
    fn a_remote_keeps_the_text_it_was_given_for_display_and_storage() {
        let given = "git@GitHub.com:Aacruzgon/Muster.git";
        let kept = remote(given);
        assert_eq!(kept.as_str(), given);
        assert_eq!(kept.as_ref(), given);
        assert_eq!(kept.to_string(), given);
        assert_eq!(kept.canonical(), "github.com/aacruzgon/muster");
        // Not trimmed: the user's text is kept whole, only the comparison trims.
        assert_eq!(remote(" h/x \n").as_str(), " h/x \n");
        assert_eq!(
            RepoRemote::try_from(String::from("h/a")).unwrap(),
            "h/a".parse::<RepoRemote>().unwrap()
        );
    }

    #[test]
    fn text_that_is_not_a_remote_is_refused_so_two_bad_strings_are_never_equal() {
        let refused = [
            ("", RemoteError::Blank),
            ("  \n", RemoteError::Blank),
            ("not a remote", RemoteError::Space),
            ("https://github.com/org/my repo", RemoteError::Space),
            (" https://github.com/org/repo\tx", RemoteError::Space),
            ("https://github.com/org\\repo", RemoteError::Space),
            ("https://github.com/org/\u{7}repo", RemoteError::Space),
            // No host.
            ("/home/me/repo", RemoteError::NoHost),
            ("../repo", RemoteError::NoHost),
            ("./repo", RemoteError::NoHost),
            ("https:///org/repo", RemoteError::NoHost),
            ("https://@/org/repo", RemoteError::NoHost),
            ("file:///srv/git/repo.git", RemoteError::NoHost),
            ("git@:org/repo", RemoteError::NoHost),
            (":org/repo", RemoteError::NoHost),
            ("https://host..com/org/repo", RemoteError::NoHost),
            ("https://host:/org/repo", RemoteError::NoHost),
            ("ssh://host:org/repo", RemoteError::NoHost),
            ("https://[::1]/org/repo", RemoteError::NoHost),
            ("https://h\u{e9}.com/org/repo", RemoteError::NoHost),
            // No path.
            ("repo", RemoteError::NoPath),
            ("https://github.com", RemoteError::NoPath),
            ("https://github.com/", RemoteError::NoPath),
            ("https://github.com/.git", RemoteError::NoPath),
            ("https://github.com//", RemoteError::NoPath),
            ("git@github.com:", RemoteError::NoPath),
            ("git@github.com:.git", RemoteError::NoPath),
            ("github.com/", RemoteError::NoPath),
            // Not a scheme.
            ("1http://github.com/org/repo", RemoteError::BadScheme),
            ("ht_tp://github.com/org/repo", RemoteError::BadScheme),
            ("://github.com/org/repo", RemoteError::BadScheme),
        ];
        for (text, error) in refused {
            assert_eq!(RepoRemote::new(text), Err(error), "{text:?}");
            assert!(text.parse::<RepoRemote>().is_err(), "{text:?}");
            assert!(
                serde_json::from_value::<RepoRemote>(text.into()).is_err(),
                "{text:?}"
            );
        }
    }

    #[test]
    fn the_forms_that_are_accepted() {
        for (text, expected) in [
            ("https://github.com/org/repo.git", "github.com/org/repo"),
            (
                "ssh://git@host.example.com:2222/Org/Repo",
                "host.example.com/Org/Repo",
            ),
            ("git://host/org/repo", "host/org/repo"),
            ("git+ssh://git@host/org/repo.git", "host/org/repo"),
            ("https://user:secret@host/org/repo", "host/org/repo"),
            ("git@github.com:org/repo.git", "github.com/org/repo"),
            ("host:org/repo", "host/org/repo"),
            ("github.com/Org/Repo", "github.com/org/repo"),
            ("https://127.0.0.1:8443/team/repo", "127.0.0.1/team/repo"),
            ("https://localhost/repo", "localhost/repo"),
            ("https://host/a/b/c/d.git", "host/a/b/c/d"),
            ("https://host/a://b", "host/a://b"),
        ] {
            assert_eq!(canonical(text), expected, "{text}");
        }
    }

    #[test]
    fn a_trailing_git_and_slashes_in_any_order_are_cut_to_one_repository() {
        for url in [
            "https://host/org/repo/.git",
            "https://host/org/repo.git/",
            "https://host/org/repo/.git/",
            "https://host/org/repo.git.git",
            "https://host/org/repo/.git/.git//",
            "git@host:org/repo/.git",
            "ssh://git@host:22//org/repo.git/",
            "host/org/repo/.git",
        ] {
            assert_eq!(canonical(url), "host/org/repo", "{url}");
            assert_eq!(remote(url), remote("https://host/org/repo"), "{url}");
        }
        // `.git` only as a suffix, and only the whole of it.
        assert_eq!(canonical("https://host/org/.github"), "host/org/.github");
        assert_eq!(
            canonical("https://host/org/repo.git2"),
            "host/org/repo.git2"
        );
        assert_eq!(canonical("https://host/org/git"), "host/org/git");
    }

    #[test]
    fn serde_writes_the_text_as_given_and_reads_only_a_remote() {
        let given = "git@GitHub.com:Org/Repo.git";
        let r = remote(given);
        assert_eq!(serde_json::to_string(&r).unwrap(), format!("{given:?}"));
        let back: RepoRemote = serde_json::from_str(&format!("{given:?}")).unwrap();
        assert_eq!(back.as_str(), given);
        assert_eq!(back, r);
        assert!(serde_json::from_str::<RepoRemote>(r#""two words""#).is_err());
        assert!(serde_json::from_str::<RepoRemote>("3").is_err());
    }

    #[test]
    fn hash_follows_equality_so_one_remote_is_one_key() {
        let mut set = HashSet::new();
        assert!(set.insert(remote("git@GitHub.com:Org/Repo.git")));
        assert!(!set.insert(remote("https://github.com/org/repo")));
        assert!(set.insert(remote("https://git.example.com/Org/Repo")));
        assert!(set.insert(remote("https://git.example.com/org/repo")));
        assert_eq!(set.len(), 3);
        // A set only compares what has one hash, so it can't tell a hash that is always the same.
        let hash = |url: &str| BuildHasherDefault::<DefaultHasher>::default().hash_one(remote(url));
        assert_eq!(
            hash("git@GitHub.com:Org/Repo.git"),
            hash("https://github.com/org/repo")
        );
        assert_ne!(
            hash("https://github.com/org/repo"),
            hash("https://github.com/org/other")
        );
    }

    #[test]
    fn every_form_git_remote_get_url_can_print_is_accepted() {
        // What `git remote get-url origin` prints for a repository a user can clone,
        // after any `url.<base>.insteadOf` rewrite (git applies it before the text gets
        // here, so a rewritten URL is just another URL of these forms).
        for (text, expected) in [
            ("git@github.com:org/repo.git", "github.com/org/repo"),
            ("ssh://git@github.com/org/repo.git", "github.com/org/repo"),
            ("https://github.com/org/repo.git", "github.com/org/repo"),
            (
                "git@gitlab.com:group/sub/repo.git",
                "gitlab.com/group/sub/repo",
            ),
            (
                "ssh://git@gitlab.com/group/sub/repo.git",
                "gitlab.com/group/sub/repo",
            ),
            (
                "https://gitlab.com/group/sub/repo.git",
                "gitlab.com/group/sub/repo",
            ),
            ("git@bitbucket.org:team/repo.git", "bitbucket.org/team/repo"),
            (
                "ssh://git@bitbucket.org/team/repo.git",
                "bitbucket.org/team/repo",
            ),
            (
                "https://me@bitbucket.org/team/repo.git",
                "bitbucket.org/team/repo",
            ),
            // A port.
            (
                "ssh://git@git.example.com:2222/org/repo.git",
                "git.example.com/org/repo",
            ),
            ("ssh://git@host:2222/org/repo.git", "host/org/repo"),
            (
                "https://git.example.com:8443/git/org/repo.git",
                "git.example.com/git/org/repo",
            ),
            (
                "ssh://git@192.168.1.5:2222/org/repo",
                "192.168.1.5/org/repo",
            ),
            // An ssh config host alias, which is not a host this type can see through.
            ("git@github-work:org/repo.git", "github-work/org/repo"),
            ("github-work:org/repo", "github-work/org/repo"),
            // A self-hosted server on a subdomain, and a host with a dash and digits.
            (
                "https://gitea.sub.example.com/org/repo.git",
                "gitea.sub.example.com/org/repo",
            ),
            (
                "git@git-01.example-corp.com:org/repo.git",
                "git-01.example-corp.com/org/repo",
            ),
            (
                "https://host_1.example.com/org/repo",
                "host_1.example.com/org/repo",
            ),
            // Azure DevOps, a home directory, a password, a scheme with a `.` and a `+`.
            (
                "git@ssh.dev.azure.com:v3/org/proj/repo",
                "ssh.dev.azure.com/v3/org/proj/repo",
            ),
            (
                "https://dev.azure.com/org/proj/_git/repo",
                "dev.azure.com/org/proj/_git/repo",
            ),
            ("me@host:~/repo.git", "host/~/repo"),
            ("ssh://git@host/~me/repo", "host/~me/repo"),
            (
                "https://x-access-token:ghp_abc@github.com/org/repo.git",
                "github.com/org/repo",
            ),
            ("git+ssh://git@host/org/repo", "host/org/repo"),
            ("a.b://host/org/repo", "host/org/repo"),
        ] {
            assert_eq!(canonical(text), expected, "{text}");
        }
    }

    #[test]
    fn a_password_with_an_at_a_scp_path_with_a_scheme_and_a_scheme_with_a_dot_are_read_whole() {
        // The user ends at the last `@` of the authority.
        assert_eq!(
            canonical("https://user:p@ss@host/org/repo"),
            "host/org/repo"
        );
        // `://` after a `:` is in the path of an scp form, not a scheme.
        assert_eq!(canonical("host:a://b"), "host/a://b");
        assert_eq!(canonical("git@host:org/a://b"), "host/org/a://b");
        // A scheme may hold a `.`, a `+` and a `-`.
        assert_eq!(canonical("a.b-c+d://host/o/r"), "host/o/r");
        // An underscore is part of a host name.
        assert_eq!(
            canonical("https://a_b.example.com/o/r"),
            "a_b.example.com/o/r"
        );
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
            let form = remote(format!("https://{host}/{owner}/{name}"));
            for url in [
                format!("https://{host}/{owner}/{name}.git"),
                format!("https://{host}/{owner}/{name}/"),
                format!("https://me@{host}/{owner}/{name}.git"),
                format!("ssh://git@{host}/{owner}/{name}.git"),
                format!("ssh://git@{host}:2222/{owner}/{name}.git"),
                format!("git@{host}:{owner}/{name}.git"),
                format!("git@{}:{owner}/{name}", host.to_uppercase()),
            ] {
                let spelled = remote(&url);
                prop_assert_eq!(&spelled, &form, "{}", url);
                prop_assert_eq!(spelled.canonical(), form.canonical(), "{}", url);
            }
            prop_assume!(other != name);
            prop_assert_ne!(remote(format!("git@{host}:{owner}/{other}.git")), form);
        }

        /// Every remote that is accepted re-parses from its canonical form to an equal
        /// remote with that same canonical form, and so does a remote read from any text at
        /// all that is accepted. The text is drawn from the characters that make a remote
        /// hard to read (separators, `@`, `.git`, `://`, digits for ports, case, a non-ASCII
        /// letter and a space), so accepted and refused texts are both common.
        #[test]
        fn every_accepted_remote_reparses_from_its_canonical_form_to_an_equal_remote(
            parts in prop::collection::vec(
                prop::sample::select(vec![
                    "https", "ssh", "git", "://", ":", "/", "//", "@", "git", ".git", ".GIT", ".", "-",
                    "_", "22", "github.com", "GitHub.COM", "Host", "org", "Org", "repo", "REPO",
                    "~", "\u{e9}", "\u{130}", "\u{3a3}", " ", "x",
                ]),
                0..14,
            ),
        ) {
            let text: String = parts.concat();
            if let Ok(first) = RepoRemote::new(text.as_str()) {
                let again = RepoRemote::new(first.canonical())
                    .map_err(|e| TestCaseError::fail(format!("{text:?} canonical {:?}: {e}", first.canonical())))?;
                prop_assert_eq!(&again, &first, "{:?}", text);
                prop_assert_eq!(again.canonical(), first.canonical(), "{:?}", text);
            }
        }

        /// The same property over texts that are nearly always remotes: a scheme or an scp
        /// user, a host with a port, a separator, a path of segments that include `.git`
        /// and `.GIT`, and a tail of `/` and `.git` in any order. The random-text property
        /// above accepts too few texts to catch a rule that breaks only on a real remote.
        #[test]
        fn every_accepted_remote_of_a_realistic_shape_reparses_to_an_equal_remote(
            scheme in prop::sample::select(vec![
                "", "https://", "ssh://", "git://", "ssh://git@", "https://u@", "https://u:p@s@",
                "git@", "u@", "git+ssh://", "HTTPS://",
            ]),
            host in prop::sample::select(vec![
                "github.com", "GitHub.COM", "gitlab.com", "Bitbucket.org", "Codeberg.org",
                "git.example.com", "Git.Example.com", "h", "h-1.x_y.org", "192.168.0.1",
                "github-work",
            ]),
            port in prop::sample::select(vec!["", ":22", ":2222"]),
            sep in prop::sample::select(vec!["/", ":", ":/", "//"]),
            segments in prop::collection::vec(
                prop::sample::select(vec![
                    "org", "Org", "repo", "Repo", ".git", ".GIT", "a.b", "x_y", "-z", "a://b",
                ]),
                1..4,
            ),
            tail in prop::sample::select(vec![
                "", ".git", ".GIT", "/", ".git/", "/.git", ".git.git", "//", "/.git/", ".GIT/",
            ]),
        ) {
            // A port belongs to a URL; scp has none.
            let port = if scheme.contains("://") { port } else { "" };
            let text = format!("{scheme}{host}{port}{sep}{}{tail}", segments.join("/"));
            if let Ok(first) = RepoRemote::new(text.as_str()) {
                let again = RepoRemote::new(first.canonical())
                    .map_err(|e| TestCaseError::fail(format!("{text:?} canonical {:?}: {e}", first.canonical())))?;
                prop_assert_eq!(&again, &first, "{:?}", text);
                prop_assert_eq!(again.canonical(), first.canonical(), "{:?}", text);
            }
        }

        /// Text with a space, a control character or a backslash in it is never a remote,
        /// wherever it falls, and a remote's text never differs from its parse by anything
        /// but the whitespace at its ends.
        #[test]
        fn text_with_a_space_in_it_is_never_a_remote(
            before in "[a-z./:@]{0,6}",
            bad in prop::sample::select(vec![' ', '\t', '\n', '\u{0}', '\\', '\u{a0}']),
            after in "[a-z./:@]{1,6}",
        ) {
            let text = format!("https://github.com/org/{before}{bad}{after}");
            prop_assert_eq!(RepoRemote::new(text), Err(RemoteError::Space));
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
            let (a, b) = (remote(a), remote(b));
            prop_assert_eq!(a == b, expected, "{} / {}", a, b);
            let distinct: HashSet<_> = [a.clone(), b.clone()].into_iter().collect();
            prop_assert_eq!(distinct.len(), if expected { 1 } else { 2 }, "{} / {}", a, b);
        }
    }
}
