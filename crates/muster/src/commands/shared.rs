//! Code several commands use, so that it has one home instead of living in one
//! command's module and being called from its siblings:
//!
//! - **output formatting** ([`mod@format`]): the text form of a task, a task list, a claim or
//!   a project, and the `--json` document a command prints on stdout ([`Host::emit`]);
//! - **`--until`** ([`mod@until`]): a date as midnight UTC, or an RFC 3339 time, read the
//!   same by `defer` and `watch`;
//! - **the repo-mapping lookup and the 60 s project cache** ([`mod@repo`]): the current
//!   repository's project, by its `origin` remote, then its path on this machine, which
//!   [`super::Context::project`] takes as its `mapped` step (docs/cli-and-api.md,
//!   "Commands"), and the project list kept for 60 seconds so that the lookup doesn't ask
//!   `musterd` on every command (requirement F1);
//! - **what a command reads and writes** ([`Host`]): standard input for the bodies a `-`
//!   names, standard output, the directory the command runs in and the cache's directory.
//!   A command's `run` hands it the process's own; the tests hand it their own.
//!
//! The commands' own tests run the real command line against `musterd`'s router over
//! `MemStore` (the `testing` module).

use std::io::{self, Read, Write};
use std::path::Path;

use jiff::Timestamp;
use muster_api::Method;
use muster_core::{ClaimToken, ExitCode, ProjectKey, TitleError};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{Context, Output};
use crate::config::ConfigError;
use crate::error::CliError;

pub mod evidence;
pub mod format;
pub mod repo;
#[cfg(test)]
pub mod testing;
pub mod until;

/// What a command does that isn't a request: a command line it can't act on, or a stream
/// it can't read or write.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CommandError {
    /// A title the API would refuse.
    #[error("the title is refused")]
    Title(#[source] TitleError),
    /// A priority outside 0 to 4. clap's range check stops it first; this is the
    /// guard behind it, so a priority is never replaced by another.
    #[error("the priority is refused")]
    Priority(#[source] muster_core::PriorityOutOfRange),
    /// A project name the API would refuse.
    #[error("the project name is refused")]
    ProjectName(#[source] muster_core::ProjectNameError),
    /// A `--until` that is neither a date nor an RFC 3339 time.
    #[error("`{value}` isn't a date (2026-12-01) or an RFC 3339 time (2026-12-01T09:00:00Z)")]
    Until {
        /// What was given.
        value: String,
        /// Why it doesn't parse.
        #[source]
        source: jiff::Error,
    },
    /// An `edit --label` that neither adds nor removes.
    #[error("`{label}` doesn't say whether to add or remove: write +{label} or -{label}")]
    LabelSign {
        /// What was given.
        label: String,
    },
    /// An `edit` with nothing to set.
    #[error(
        "nothing to change: give --title, --body, --priority, --label, --acceptance or --clear-acceptance"
    )]
    NothingToChange,
    /// `show --brief` with `--json`: the brief is Markdown for a worker, and the task
    /// itself is `show`'s JSON.
    #[error("--brief prints Markdown, not JSON: leave out --json, or --brief for the task's JSON")]
    BriefIsText,
    /// `roadmap --markdown` with `--json`.
    #[error("--markdown prints Markdown, not JSON: leave out --json, or --markdown for the JSON")]
    MarkdownIsText,
    /// A `muster schema` name that names no output.
    #[error("`{name}` names no output; the names are: {}", super::schema::names().join(", "))]
    UnknownSchema {
        /// What was given.
        name: String,
    },
    /// An `--evidence` field given twice.
    #[error("evidence `{key}` is given twice")]
    EvidenceTwice {
        /// The field.
        key: String,
    },
    /// A `MUSTER_TOKEN` for the task being reported on that can't be sent.
    #[error(transparent)]
    EnvToken(#[from] crate::config::EnvTokenError),
    /// A command that needs a claim token and has none.
    #[error(
        "`{verb}` needs a claim token: --token, --token-fd or --token-socket, or \
         MUSTER_TOKEN with MUSTER_TASK set"
    )]
    NoToken {
        /// The command.
        verb: &'static str,
    },
    /// An export from a server that can't send the procedure definitions, without the flag
    /// that takes one.
    #[error(
        "this server can't export procedure definitions, so nothing was exported: it may hold \
         some, and the file would lack them. Deploy a newer server first, or pass \
         --allow-missing-procedures to export without them. The server said: {said}"
    )]
    NoDefinitions {
        /// The server's own reason.
        said: String,
    },
    /// A command that maps the current repository, run outside one.
    #[error("the current directory isn't in a git repository")]
    NotInRepo,
    /// A command that maps the remote, in a repository without one.
    #[error("the repository has no `origin` remote; use --path to map its path instead")]
    NoOrigin,
    /// The `origin` remote isn't a remote URL (no host, no path or a space in it), so it
    /// can't be mapped; `source` says why.
    #[error(
        "the repository's `origin` remote `{url}` can't be mapped (use --path to map its path instead)"
    )]
    BadRemote {
        /// The remote as `git` printed it.
        url: String,
        /// What is wrong with it.
        #[source]
        source: muster_core::RemoteError,
    },
    /// A body read from standard input that isn't text.
    #[error("standard input isn't UTF-8 text")]
    NotText(#[source] io::Error),
    /// Standard input can't be read.
    #[error("can't read standard input")]
    Input(#[source] io::Error),
    /// Standard output can't be written.
    #[error("can't write the output")]
    Output(#[source] io::Error),
    /// The current directory can't be found.
    #[error("can't find the current directory")]
    NoDirectory(#[source] io::Error),
}

impl CommandError {
    /// The exit code: bad input for what the caller gave, an internal error for a stream
    /// that failed.
    pub const fn exit_code(&self) -> ExitCode {
        match self {
            Self::Input(_) | Self::Output(_) | Self::NoDirectory(_) => ExitCode::Internal,
            _ => ExitCode::BadInput,
        }
    }
}

impl From<CommandError> for CliError {
    fn from(e: CommandError) -> Self {
        Self::command(e.exit_code(), e)
    }
}

/// What a command reads and writes besides the server.
pub struct Host<'a> {
    /// What `-` reads: a body, a report, a note.
    pub stdin: &'a mut dyn Read,
    /// Where the answer goes.
    pub stdout: &'a mut dyn Write,
    /// Where a warning goes, on a command that succeeds all the same.
    pub stderr: &'a mut dyn Write,
    /// The directory the command runs in: where the repo-mapping lookup looks.
    pub dir: &'a Path,
    /// The directory of the project cache; none, and nothing is cached.
    pub cache: Option<&'a Path>,
}

impl core::fmt::Debug for Host<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Host")
            .field("dir", &self.dir)
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

/// Runs `command` with the process's own standard input and output and its current
/// directory, and the cache directory `ctx`'s environment names
/// ([`Context::cache_dir`]).
///
/// # Errors
/// What `command` fails with, or that the current directory can't be found.
pub fn with_process(
    ctx: &Context,
    command: impl FnOnce(&mut Host<'_>) -> Result<(), CliError>,
) -> Result<(), CliError> {
    with_stdio(ctx.cache_dir().as_deref(), command)
}

/// As [`with_process`], for a command that needs no [`Context`] and keeps nothing
/// between runs (`muster schema`): `cache` is the directory of the project cache, if any.
///
/// # Errors
/// What `command` fails with, or that the current directory can't be found.
pub fn with_stdio(
    cache: Option<&Path>,
    command: impl FnOnce(&mut Host<'_>) -> Result<(), CliError>,
) -> Result<(), CliError> {
    let dir = std::env::current_dir().map_err(CommandError::NoDirectory)?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    let (mut input, mut output) = (stdin.lock(), stdout.lock());
    // Not locked: a command's other threads may write to it too.
    let mut errors = io::stderr();
    let mut host = Host {
        stdin: &mut input,
        stdout: &mut output,
        stderr: &mut errors,
        dir: &dir,
        cache,
    };
    command(&mut host)?;
    host.flush()
}

/// Whether a write failed only because whoever reads the output has gone (`muster ready
/// | head -1`): that isn't an error, there is nobody left to tell.
fn reader_gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::BrokenPipe
}

impl Host<'_> {
    /// Prints the answer: `value` as one line of JSON for [`Output::Json`], else `human`.
    ///
    /// # Errors
    /// When the output can't be written.
    pub fn emit<T: Serialize>(
        &mut self,
        output: Output,
        value: &T,
        human: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    ) -> Result<(), CliError> {
        let written = match output {
            Output::Json => serde_json::to_writer(&mut *self.stdout, value)
                .map_err(io::Error::from)
                .and_then(|()| writeln!(self.stdout)),
            Output::Human => human(&mut *self.stdout),
        };
        written
            .or_else(|e| if reader_gone(&e) { Ok(()) } else { Err(e) })
            .map_err(|e| CommandError::Output(e).into())
    }

    fn flush(&mut self) -> Result<(), CliError> {
        self.stdout
            .flush()
            .or_else(|e| if reader_gone(&e) { Ok(()) } else { Err(e) })
            .map_err(|e| CommandError::Output(e).into())
    }

    /// A text argument: `-` reads all of standard input, anything else is the text.
    ///
    /// # Errors
    /// When standard input can't be read, or isn't UTF-8.
    pub fn text(&mut self, given: Option<&str>) -> Result<Option<String>, CliError> {
        match given {
            Some("-") => self.stdin_text().map(Some),
            other => Ok(other.map(str::to_owned)),
        }
    }

    /// All of standard input, as text.
    ///
    /// # Errors
    /// When it can't be read, or isn't UTF-8.
    pub fn stdin_text(&mut self) -> Result<String, CliError> {
        let mut text = String::new();
        match self.stdin.read_to_string(&mut text) {
            Ok(_) => Ok(text),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                Err(CommandError::NotText(e).into())
            }
            Err(e) => Err(CommandError::Input(e).into()),
        }
    }
}

/// The project the command acts in: `--project`, then the current repo's mapping, then
/// `MUSTER_PROJECT`. A command that needs one and finds none fails.
///
/// # Errors
/// When no source names a project, or asking the server for the mapping fails.
pub fn project(ctx: &Context, host: &Host<'_>) -> Result<ProjectKey, CliError> {
    ctx.project(|| repo::mapped(ctx, host, Timestamp::now()))
}

/// The project, or none when no source names one: a command the API lets span every
/// project (`ready`, `list`, `search`, a claim with no id) then does.
///
/// A source that is present but wrong is still an error.
///
/// # Errors
/// As [`project`], except that finding none is not one.
pub fn optional_project(ctx: &Context, host: &Host<'_>) -> Result<Option<ProjectKey>, CliError> {
    match project(ctx, host) {
        Ok(key) => Ok(Some(key)),
        Err(CliError::Config(ConfigError::NoProject)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `/tasks/{id}` and the like.
pub fn task_path(id: &muster_core::TaskId, rest: &str) -> String {
    format!("/tasks/{id}{rest}")
}

/// A read with a query of owned pairs.
///
/// # Errors
/// What the request fails with.
pub fn get<T: DeserializeOwned>(
    ctx: &Context,
    path: &str,
    query: &[(&'static str, String)],
) -> Result<T, CliError> {
    let pairs: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
    Ok(ctx.client.read(path, &pairs)?)
}

/// A write with a JSON body.
///
/// # Errors
/// What the request fails with.
pub fn post<B: Serialize, T: DeserializeOwned>(
    ctx: &Context,
    path: &str,
    body: &B,
) -> Result<T, CliError> {
    Ok(ctx.client.write(Method::Post, path, body)?)
}

/// The claim token a command needs, or the bad-input error that says so. The command
/// line already filled it from `MUSTER_TOKEN` where that applies (`cli.rs`), so a `None`
/// here is a token that was neither given nor the environment's for this task.
///
/// # Errors
/// [`CommandError::NoToken`] for `None`.
pub fn require_token(
    token: Option<&ClaimToken>,
    verb: &'static str,
) -> Result<ClaimToken, CliError> {
    token
        .cloned()
        .ok_or_else(|| CommandError::NoToken { verb }.into())
}

#[cfg(test)]
mod tests {
    use muster_api::{ClaimResponse, NoteView, TaskDetail, TaskView};
    use muster_core::{ClaimToken, ExitCode};
    use muster_testkit::proxy::Request;

    use super::testing::{Env, Rig};
    use super::*;

    fn host_with<R>(stdin: &[u8], f: impl FnOnce(&mut Host<'_>) -> R) -> (R, Vec<u8>) {
        let mut input = stdin;
        let mut output = Vec::new();
        let dir = std::env::temp_dir();
        let r = f(&mut Host {
            stdin: &mut input,
            stdout: &mut output,
            stderr: &mut io::sink(),
            dir: &dir,
            cache: None,
        });
        (r, output)
    }

    #[test]
    fn a_dash_reads_standard_input_and_anything_else_is_the_text() {
        let (r, _) = host_with(b"from stdin\n", |h| h.text(Some("-")));
        assert_eq!(r.unwrap().as_deref(), Some("from stdin\n"));
        let (r, _) = host_with(b"unread", |h| h.text(Some("literal")));
        assert_eq!(r.unwrap().as_deref(), Some("literal"));
        let (r, _) = host_with(b"unread", |h| h.text(None));
        assert_eq!(r.unwrap(), None);
    }

    #[test]
    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the lifetime in `Host<'_>` rules out the method path"
    )]
    fn standard_input_that_isnt_utf8_is_bad_input() {
        let (r, _) = host_with(&[0xff, 0xfe, b'x'], |h| h.stdin_text());
        let e = r.unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        assert!(
            e.problem().detail().contains("UTF-8"),
            "{}",
            e.problem().detail()
        );
    }

    /// A writer that fails the way a closed pipe does.
    struct Closed(io::ErrorKind);

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(self.0.into())
        }
    }

    fn emit_to(kind: io::ErrorKind, how: Output) -> Result<(), CliError> {
        let mut input = &b""[..];
        let mut output = Closed(kind);
        let dir = std::env::temp_dir();
        let mut host = Host {
            stdin: &mut input,
            stdout: &mut output,
            stderr: &mut io::sink(),
            dir: &dir,
            cache: None,
        };
        host.emit(how, &1, |out| writeln!(out, "one"))?;
        host.flush()
    }

    #[test]
    fn a_reader_that_went_away_is_not_an_error_and_a_broken_output_is_internal() {
        for how in [Output::Human, Output::Json] {
            emit_to(io::ErrorKind::BrokenPipe, how).unwrap();
            let e = emit_to(io::ErrorKind::PermissionDenied, how).unwrap_err();
            assert_eq!(e.exit_code(), ExitCode::Internal);
        }
    }

    #[test]
    fn a_command_is_given_the_cache_directory_its_environment_names() {
        let rig = Rig::new();
        assert_eq!(rig.context().cache_dir(), Some(rig.cache()));
    }

    #[test]
    fn json_is_one_compact_line_ending_in_a_newline() {
        let (r, out) = host_with(b"", |h| {
            h.emit(Output::Json, &serde_json::json!({"a": [1, 2]}), |_| Ok(()))
        });
        r.unwrap();
        assert_eq!(out, b"{\"a\":[1,2]}\n");
    }

    // ---- the repo mapping, end to end ----------------------------------------------

    fn mapped_rig() -> Rig {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.add_project("web");
        rig.init_repo(Some("git@github.com:aacruzgon/uwb.git"));
        rig.run(&["project", "map", "uwb"]).out();
        rig
    }

    fn created_in(rig: &Rig, env: &Env) -> String {
        let t: TaskView = rig.run_in(&["--json", "create", "t"], "", env).json();
        t.id.to_string()
    }

    #[test]
    fn the_repos_mapping_names_the_project_and_beats_muster_project() {
        let rig = mapped_rig();
        let web = Env {
            project: Some("web".to_owned()),
            ..Env::default()
        };
        assert_eq!(created_in(&rig, &Env::default()), "uwb-1");
        assert_eq!(created_in(&rig, &web), "uwb-2");
        // `--project` beats the mapping.
        let t: TaskView = rig
            .run(&["--json", "--project", "web", "create", "t"])
            .json();
        assert_eq!(t.id.to_string(), "web-1");
    }

    #[test]
    fn a_repo_is_found_through_another_spelling_of_its_remote_and_by_its_path() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.init_repo(Some("https://github.com/aacruzgon/uwb"));
        rig.run(&["project", "map", "uwb", "--path"]).out();
        // The path maps it, though the remote maps nothing.
        assert_eq!(created_in(&rig, &Env::default()), "uwb-1");
        rig.run(&["project", "add", "web", "--name", "Web"]).out();
        let mapped_by_other_spelling = Rig::new();
        mapped_by_other_spelling.add_project("web");
        mapped_by_other_spelling.init_repo(Some("https://github.com/aacruzgon/web.git"));
        mapped_by_other_spelling
            .run(&["project", "map", "web"])
            .out();
        let ssh = std::process::Command::new("git")
            .arg("-C")
            .arg(mapped_by_other_spelling.work())
            .args([
                "remote",
                "set-url",
                "origin",
                "git@github.com:aacruzgon/web",
            ])
            .status()
            .unwrap();
        assert!(ssh.success());
        assert_eq!(
            created_in(&mapped_by_other_spelling, &Env::default()),
            "web-1"
        );
    }

    #[test]
    fn a_remote_is_the_address_git_rewrites_it_to() {
        // `gh:` is this machine's shorthand; the mapping and the lookup both see the
        // address it stands for, which the other machine spells in full.
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.init_repo(Some("gh:aacruzgon/uwb"));
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(rig.work())
            .args(["config", "url.git@github.com:.insteadOf", "gh:"])
            .status()
            .unwrap();
        assert!(git.success());
        let p: muster_api::ProjectView = rig.run(&["--json", "project", "map", "uwb"]).json();
        assert_eq!(
            p.repos,
            [muster_api::RepoView::Remote {
                url: "git@github.com:aacruzgon/uwb".parse().unwrap()
            }]
        );
        let other = Rig::new();
        other.add_project("uwb");
        other.init_repo(Some("https://github.com/aacruzgon/uwb.git"));
        other.run(&["project", "map", "uwb"]).out();
        rig.point_at_server_of(&other);
        assert_eq!(created_in(&rig, &Env::default()), "uwb-1");
    }

    #[test]
    fn a_remote_matches_whatever_the_case_and_an_ssh_host_alias_never_does() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.init_repo(Some("git@GitHub.com:AACruzgon/UWB.git"));
        rig.run(&["project", "map", "uwb"]).out();
        let other = Rig::new();
        other.add_project("uwb");
        other.init_repo(Some("https://github.com/aacruzgon/uwb"));
        other.run(&["project", "map", "uwb"]).out();
        // Mapped on this server as `AACruzgon/UWB`, looked up as `aacruzgon/uwb`.
        rig.point_at_server_of(&other);
        assert_eq!(created_in(&rig, &Env::default()), "uwb-1");
        // An alias names no host: the remote maps nothing, so no project is found.
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(rig.work())
            .args([
                "remote",
                "set-url",
                "origin",
                "git@github-work:aacruzgon/uwb",
            ])
            .status()
            .unwrap();
        assert!(git.success());
        assert_eq!(rig.run(&["create", "t"]).code(), ExitCode::BadInput);
        // The path maps it instead.
        rig.run(&["project", "map", "uwb", "--path"]).out();
        assert_eq!(created_in(&rig, &Env::default()), "uwb-2");
    }

    #[test]
    fn a_directory_nothing_maps_falls_through_to_the_environment_and_then_fails() {
        let rig = Rig::new();
        rig.add_project("uwb");
        rig.init_repo(Some("git@github.com:aacruzgon/unmapped.git"));
        let env = Env {
            project: Some("uwb".to_owned()),
            ..Env::default()
        };
        assert_eq!(created_in(&rig, &env), "uwb-1");
        assert_eq!(rig.run(&["create", "t"]).code(), ExitCode::BadInput);
    }

    #[test]
    fn the_project_list_is_cached_for_60_seconds_and_forgotten_by_a_write() {
        let rig = mapped_rig();
        let cache = rig.cache().join(repo::cache_file(rig.context().server()));
        // `project map` forgot the cache; the first lookup writes it.
        assert!(!cache.exists());
        assert_eq!(created_in(&rig, &Env::default()), "uwb-1");
        assert!(cache.is_file());
        // A fresh cache is believed, even over what the server would say now.
        let swap = |fetched: jiff::Timestamp, key: &str| {
            let text = std::fs::read_to_string(&cache).unwrap();
            let mut cached: serde_json::Value = serde_json::from_str(&text).unwrap();
            cached["fetched_at"] = serde_json::json!(fetched.to_string());
            for p in cached["projects"].as_array_mut().unwrap() {
                if p["key"] == "uwb" {
                    p["key"] = serde_json::json!(key);
                }
            }
            std::fs::write(&cache, cached.to_string()).unwrap();
        };
        let ago = |secs: i64| jiff::Timestamp::now() - jiff::SignedDuration::from_secs(secs);
        swap(ago(10), "web");
        assert_eq!(created_in(&rig, &Env::default()), "web-1");
        // A stale one is fetched again, and the server's answer is the one used.
        swap(ago(120), "ml");
        assert_eq!(created_in(&rig, &Env::default()), "uwb-2");
        // `project add` and `project map` throw it away.
        assert!(cache.is_file());
        rig.run(&["project", "add", "ml", "--name", "ML"]).out();
        assert!(!cache.exists());
        assert_eq!(created_in(&rig, &Env::default()), "uwb-3");
        assert!(cache.is_file());
        rig.run(&["project", "map", "web", "--path"]).out();
        assert!(!cache.exists());
        // `project list` always asks, and keeps the answer.
        rig.run(&["project", "list"]).out();
        assert!(cache.is_file());
    }

    #[test]
    fn a_cli_pointed_at_another_server_never_reads_the_first_ones_cache() {
        // This machine's repo maps to `uwb` on the first server, and the same remote to
        // `web` on the second.
        let rig = mapped_rig();
        assert_eq!(created_in(&rig, &Env::default()), "uwb-1");
        let other = Rig::new();
        other.add_project("web");
        other.init_repo(Some("git@github.com:aacruzgon/uwb.git"));
        other.run(&["project", "map", "web"]).out();
        // Within the 60 s, `config.toml` now names the second server: its own mapping
        // answers, not the first server's cached list.
        rig.point_at_server_of(&other);
        assert_eq!(created_in(&rig, &Env::default()), "web-1");
        let files = std::fs::read_dir(rig.cache()).unwrap().count();
        assert_eq!(files, 2, "one cache file per server");
    }

    #[test]
    fn nothing_is_asked_of_git_when_no_project_maps_a_repo() {
        // Without a mapped repo anywhere, the lookup ends at the project list.
        let rig = Rig::new();
        rig.add_project("uwb");
        let env = Env {
            project: Some("uwb".to_owned()),
            ..Env::default()
        };
        assert_eq!(created_in(&rig, &env), "uwb-1");
    }

    // ---- the claim token ---------------------------------------------------------------

    fn rig_with_two_workers() -> (Rig, ClaimToken, ClaimToken) {
        let rig = Rig::new();
        rig.add_project("uwb");
        for t in ["mine", "unheld", "theirs"] {
            rig.create("uwb", t);
        }
        let mine = rig.claim_as("w-1", &"uwb-1".parse().unwrap()).token;
        let theirs = rig.claim_as("w-2", &"uwb-3".parse().unwrap()).token;
        (rig, mine, theirs)
    }

    #[test]
    fn a_workers_token_is_for_its_own_task_only_whatever_it_closes_or_blocks() {
        let (rig, mine, _) = rig_with_two_workers();
        let env = Env::worker("uwb-1", mine.expose());
        let run = |args: &[&str]| rig.run_in(args, "", &env);
        // Another task nobody holds: closed or blocked on its own terms, with no token sent.
        let blocked = run(&[
            "--agent", "w-1", "block", "uwb-2", "--on", "person", "--reason", "r",
        ]);
        assert_eq!(blocked.code(), ExitCode::Ok, "{:?}", blocked.result);
        // Another worker's task: that task's own answer, "already claimed", never "lease lost".
        let close = run(&["--agent", "w-1", "close", "uwb-3", "--outcome", "wontfix"]);
        assert_eq!(close.code(), ExitCode::AlreadyClaimed);
        let block = run(&[
            "--agent", "w-1", "block", "uwb-3", "--on", "person", "--reason", "r",
        ]);
        assert_eq!(block.code(), ExitCode::AlreadyClaimed);
        // Renew and release have no token for another task, so they never run.
        let e = crate::cli::Cli::parse_with_claim(
            ["muster", "renew", "uwb-3"],
            &crate::config::EnvClaim::new(env.task.clone(), env.token.clone()),
        );
        assert!(e.is_err());
        // Its own task is judged by its token.
        let own = run(&["--agent", "w-1", "renew", "uwb-1"]);
        assert_eq!(own.code(), ExitCode::Ok);
    }

    #[test]
    fn an_explicit_token_is_sent_for_any_task_and_the_server_judges_it() {
        let (rig, mine, theirs) = rig_with_two_workers();
        let wrong = rig.run(&[
            "--agent",
            "w-1",
            "close",
            "uwb-3",
            "--token",
            mine.expose(),
            "--outcome",
            "wontfix",
        ]);
        assert_eq!(wrong.code(), ExitCode::LeaseLost);
        let right = rig.run(&[
            "--agent",
            "w-2",
            "close",
            "uwb-3",
            "--token",
            theirs.expose(),
            "--outcome",
            "wontfix",
        ]);
        assert_eq!(right.code(), ExitCode::Ok);
    }

    #[test]
    fn the_token_is_printed_by_claim_and_by_nothing_else() {
        let rig = Rig::new();
        rig.add_project("uwb");
        let id = rig.create("uwb", "t");
        rig.create("uwb", "u");
        let claim: ClaimResponse = rig
            .run(&["--json", "--agent", "w-1", "claim", "uwb-1"])
            .json();
        let token = claim.token.expose().to_owned();
        let env = Env::worker("uwb-1", &token);
        for json in [false, true] {
            let flag = if json { "--json" } else { "--project=uwb" };
            for args in [
                vec![flag, "show", "uwb-1", "--notes", "--events"],
                vec![flag, "list"],
                vec![flag, "ready"],
                vec![flag, "--agent", "w-1", "renew", "uwb-1"],
                vec![flag, "--agent", "w-1", "release", "uwb-1", "--note", "n"],
            ] {
                let out = rig.run_in(&args, "", &env);
                assert!(!out.stdout.contains(&token), "{args:?}: {}", out.stdout);
                if let Err(e) = &out.result {
                    assert!(!e.problem().detail().contains(&token), "{args:?}");
                }
            }
            if !json {
                // Released: the next claim is a new token.
                rig.claim_as("w-1", &id);
            }
        }
        // And a refusal quotes no token either.
        let refused = rig.run(&["--agent", "w-9", "close", "uwb-1"]);
        assert!(!refused.problem().detail().contains(&token));
    }

    // ---- retries and an unreachable server ---------------------------------------------

    #[test]
    fn a_write_whose_answer_was_lost_is_sent_again_under_its_key_and_applied_once() {
        let rig = Rig::behind_proxy();
        rig.add_project("uwb");
        rig.create("uwb", "t");
        let note = |text: &str| rig.run_in(&["--json", "note", "uwb-1"], text, &Env::default());
        note("aaaa").out();
        let (records, connections) = (rig.store.request_count(), rig.proxy().connections());
        // The proxy cuts the connection when the server's answer to the note arrives, before
        // any of it reaches the CLI, which sends the note again.
        rig.proxy()
            .lose_answer(Request::containing("POST /v1/tasks/uwb-1/notes "));
        let sent = note("bbbb");
        let written: NoteView = sent.json();
        // The first attempt was applied: the server answered it, and the CLI never saw that.
        let lost = rig.proxy().lost_answers();
        assert_eq!(lost.len(), 1, "one answer was lost");
        assert!(
            lost[0].starts_with(b"HTTP/1.1 201 "),
            "{}",
            String::from_utf8_lossy(&lost[0])
        );
        assert_eq!(rig.proxy().cuts(), 1, "only the first attempt was cut");
        assert!(
            rig.proxy().connections() >= connections + 2,
            "it was sent again"
        );
        // The retry was a replay under the same key: one idempotency record and one note for
        // both attempts, and the answer is the first attempt's note.
        assert_eq!(rig.store.request_count(), records + 1);
        let notes = rig
            .run(&["--json", "show", "uwb-1", "--notes"])
            .json::<TaskDetail>()
            .notes
            .unwrap();
        let bodies: Vec<&str> = notes.iter().map(|n| n.body.as_str()).collect();
        assert_eq!(bodies, ["aaaa", "bbbb"]);
        assert_eq!(written.body, "bbbb");
        assert_eq!(written.created_at, notes[1].created_at);
    }

    #[test]
    fn a_silent_server_is_exit_6_and_prints_nothing() {
        let rig = Rig::behind_proxy();
        rig.add_project("uwb");
        rig.create("uwb", "t");
        rig.proxy().drop_traffic();
        let out = rig.run(&["--agent", "w-1", "claim", "uwb-1"]);
        assert_eq!(out.code(), ExitCode::Unreachable);
        assert_eq!(out.stdout, "");
    }
}
