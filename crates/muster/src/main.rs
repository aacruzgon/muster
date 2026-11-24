//! `muster`: the CLI (docs/cli-and-api.md). This declares the whole command surface;
//! Phase 1 implements it against `musterd`. Administration is `musterd admin`, on
//! the PC: this CLI never links SurrealDB.

use core::num::NonZeroU32;
use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use muster_core::{AgentId, IdError, Lease, Machine, TaskId};

/// The agent name an `--agent` or `MUSTER_AGENT` gives, checked against the naming
/// rule; the machine comes from `config.toml`.
fn agent_name(s: &str) -> Result<String, IdError> {
    let any: Machine = "m".parse()?;
    AgentId::new(any, s).map(|_| s.to_owned())
}

/// Muster: a shared task queue for coding agents.
#[derive(Debug, Parser)]
#[command(name = "muster", version)]
struct Cli {
    /// Print one JSON document on stdout, and problem details on stderr.
    #[arg(long, global = true)]
    json: bool,
    /// The project; otherwise the current repo's mapping, then `MUSTER_PROJECT`,
    /// read in that order by the CLI itself.
    #[arg(long, global = true)]
    project: Option<String>,
    /// This agent's name on this machine, such as `w-build-3`; `rex-agent` sets
    /// `MUSTER_AGENT` for every worker. With neither, the agent is `<machine>:human`.
    #[arg(long, global = true, env = "MUSTER_AGENT", value_parser = agent_name)]
    agent: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Ready tasks, by priority then age. Epics are never ready.
    Ready(ReadyArgs),
    /// One task with its links, claim, notes and history.
    Show {
        /// The task, such as `uwb-17`.
        id: TaskId,
        /// Include its events.
        #[arg(long)]
        events: bool,
        /// Include its notes.
        #[arg(long)]
        notes: bool,
    },
    /// Filtered task list.
    List {
        /// Only these statuses.
        #[arg(long, value_enum)]
        status: Vec<StatusArg>,
        /// Only tasks this agent holds.
        #[arg(long)]
        mine: bool,
        /// Only tasks with these labels.
        #[arg(long)]
        label: Vec<String>,
    },
    /// Full-text search over titles, bodies and notes.
    Search {
        /// The words to find.
        text: String,
        /// At most this many.
        #[arg(long, default_value = "20")]
        limit: NonZeroU32,
    },
    /// What blocks a task and what it blocks, as a tree.
    Graph {
        /// The task.
        id: TaskId,
        /// How many hops.
        #[arg(long, default_value = "3")]
        depth: NonZeroU32,
    },
    /// Create a task.
    Create(CreateArgs),
    /// Change a task's fields.
    Edit(EditArgs),
    /// Add an edge between tasks.
    Link(LinkArgs),
    /// Remove an edge between tasks.
    Unlink(LinkArgs),
    /// Claim a task, or the top ready task; prints the claim token.
    Claim {
        /// The task; the top ready task when absent.
        id: Option<TaskId>,
        /// The lease, 1s to 24h; 15m when absent.
        #[arg(long)]
        lease: Option<Lease>,
    },
    /// Extend a lease, or revive an expired one.
    Renew {
        #[command(flatten)]
        token: TokenArgs,
        /// The lease, 1s to 24h; 15m when absent.
        #[arg(long)]
        lease: Option<Lease>,
    },
    /// Give a task back to ready.
    Release {
        #[command(flatten)]
        token: TokenArgs,
        /// A note to leave; `-` reads it from stdin.
        #[arg(long)]
        note: Option<String>,
    },
    /// Close a task.
    Close {
        /// The task.
        id: TaskId,
        #[command(flatten)]
        holder: HolderArgs,
        /// How it ends.
        #[arg(long, value_enum, default_value_t = OutcomeArg::Done)]
        outcome: OutcomeArg,
        /// The report; `-` reads it from stdin.
        #[arg(long)]
        report: Option<String>,
    },
    /// Block a task on something Muster can't see; a claim on it ends.
    Block {
        /// The task.
        id: TaskId,
        #[command(flatten)]
        holder: HolderArgs,
        /// What it waits on.
        #[arg(long, value_enum)]
        on: BlockedOnArg,
        /// Why.
        #[arg(long)]
        reason: String,
    },
    /// Unblock a task.
    Unblock {
        /// The task.
        id: TaskId,
    },
    /// Reopen a closed task.
    Reopen {
        /// The task.
        id: TaskId,
        /// Why; kept as a note.
        #[arg(long)]
        why: String,
    },
    /// Hide an open task from ready until a date, or clear that.
    #[command(group(ArgGroup::new("when").required(true).args(["until", "clear"])))]
    Defer {
        /// The task.
        id: TaskId,
        /// Until when (RFC 3339 or a date).
        #[arg(long)]
        until: Option<String>,
        /// Clear the deferral.
        #[arg(long)]
        clear: bool,
    },
    /// Attach a note; the body is read from stdin.
    Note {
        /// The task.
        id: TaskId,
        /// What it records.
        #[arg(long, value_enum, default_value_t = NoteKindArg::Progress)]
        kind: NoteKindArg,
    },
    /// Subscribe a `rex-agent` address to notices, or remove its subscription.
    Watch {
        /// The address to tell, such as `mac:alancruz-ad`.
        #[arg(long)]
        notify: AgentId,
        /// The notices wanted; ready, blocked, closed and expired when absent.
        #[arg(long, value_enum)]
        notice: Vec<NoticeArg>,
        /// When the subscription lapses (RFC 3339 or a date); never when absent.
        #[arg(long)]
        until: Option<String>,
        /// Remove the subscription instead.
        #[arg(long, conflicts_with_all = ["notice", "until"])]
        off: bool,
    },
    /// Manage projects and the repo-to-project mapping.
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Import tasks from JSONL.
    Import {
        /// The file.
        file: PathBuf,
        /// The file's format.
        #[arg(long, value_enum, default_value_t = ImportFormat::Muster)]
        from: ImportFormat,
    },
    /// Export tasks as JSONL.
    Export,
    /// Server reachability and versions.
    Status,
    /// Health checks: versions, clock skew, stale claims, backups.
    Doctor,
    /// Print the JSON Schema of a command's `--json` output.
    Schema {
        /// The output's name, such as `task`.
        name: String,
    },
}

#[derive(Debug, Args)]
struct ReadyArgs {
    /// Only tasks with these labels.
    #[arg(long)]
    label: Vec<String>,
    /// At most this many.
    #[arg(long, default_value = "20")]
    limit: NonZeroU32,
}

#[derive(Debug, Args)]
struct CreateArgs {
    /// The title.
    title: String,
    /// The brief; `-` reads it from stdin.
    #[arg(long)]
    body: Option<String>,
    /// The kind.
    #[arg(long, value_enum, default_value_t = KindArg::Task)]
    kind: KindArg,
    /// The priority, 0 (urgent) to 4.
    #[arg(short = 'p', long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(0..=4))]
    priority: u8,
    /// Labels.
    #[arg(long)]
    label: Vec<String>,
    /// Acceptance criteria, one per flag.
    #[arg(long)]
    acceptance: Vec<String>,
    /// Files the work is expected to touch, as hints.
    #[arg(long)]
    file: Vec<String>,
    /// Tasks the new one blocks.
    #[arg(long)]
    blocks: Vec<TaskId>,
    /// The parent epic.
    #[arg(long)]
    parent: Option<TaskId>,
}

#[derive(Debug, Args)]
struct EditArgs {
    /// The task.
    id: TaskId,
    /// A new title.
    #[arg(long)]
    title: Option<String>,
    /// A new brief; `-` reads it from stdin.
    #[arg(long)]
    body: Option<String>,
    /// A new priority.
    #[arg(short = 'p', long, value_parser = clap::value_parser!(u8).range(0..=4))]
    priority: Option<u8>,
    /// `+label` adds, `-label` removes.
    #[arg(long, allow_hyphen_values = true)]
    label: Vec<String>,
    /// Edit even while another agent holds the task.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct LinkArgs {
    /// The edge's start.
    from: TaskId,
    /// The edge's kind.
    #[arg(value_enum)]
    kind: LinkKindArg,
    /// The edge's end; never the same task.
    to: TaskId,
}

#[derive(Debug, Args)]
struct TokenArgs {
    /// The task.
    id: TaskId,
    /// The claim token; `rex-agent` sets `MUSTER_TOKEN` for its workers.
    #[arg(long, env = "MUSTER_TOKEN")]
    token: String,
}

/// The claim token while you hold the task, or `--force` to act on a task another
/// agent holds.
///
/// `MUSTER_TOKEN` isn't read by clap here: clap counts a value from the environment
/// as given, so `--force` would conflict with the token `rex-agent` sets for every
/// worker. [`HolderArgs::with_env_token`] reads it instead, and only without `--force`.
#[derive(Debug, Args)]
struct HolderArgs {
    /// The claim token, while you hold the task; `MUSTER_TOKEN` when absent, which
    /// `rex-agent` sets for its workers.
    #[arg(long)]
    token: Option<String>,
    /// Act on a task another agent holds, without its token: its claim ends as
    /// released, and the holder gets "lease lost" (exit 4). Closes with any outcome.
    /// Refused with `--token`; a `MUSTER_TOKEN` in the environment is ignored.
    #[arg(long, conflicts_with = "token")]
    force: bool,
}

impl HolderArgs {
    /// Fills the token from `MUSTER_TOKEN` (`env`) when neither `--token` nor
    /// `--force` was given. Under `--force` the environment's token is ignored: it is
    /// the calling worker's claim on its own task, not on the one being forced.
    fn with_env_token(mut self, env: Option<String>) -> Self {
        if !self.force && self.token.is_none() {
            self.token = env;
        }
        self
    }
}

impl Cli {
    /// The command line with `MUSTER_TOKEN` (`env`) applied where clap doesn't read
    /// it ([`HolderArgs`]).
    fn with_env_token(mut self, env: Option<String>) -> Self {
        self.command = match self.command {
            Command::Close {
                id,
                holder,
                outcome,
                report,
            } => Command::Close {
                id,
                holder: holder.with_env_token(env),
                outcome,
                report,
            },
            Command::Block {
                id,
                holder,
                on,
                reason,
            } => Command::Block {
                id,
                holder: holder.with_env_token(env),
                on,
                reason,
            },
            other => other,
        };
        self
    }
}

#[derive(Debug, Subcommand)]
enum ProjectCommand {
    /// Create a project.
    Add {
        /// Its key and task-id prefix, such as `uwb`.
        key: String,
        /// A readable name.
        #[arg(long)]
        name: String,
    },
    /// List projects.
    List,
    /// Map the current repository to a project: by its `origin` remote, or by its
    /// path on this machine.
    Map {
        /// The project's key.
        key: String,
        /// Map this checkout's path on this machine instead of its remote.
        #[arg(long)]
        path: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum StatusArg {
    Open,
    #[value(name = "in_progress")]
    InProgress,
    Blocked,
    Closed,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum KindArg {
    Task,
    Bug,
    Epic,
    Chore,
    Question,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutcomeArg {
    Done,
    Wontfix,
    Duplicate,
    Superseded,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum BlockedOnArg {
    Person,
    Task,
    External,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum NoteKindArg {
    Progress,
    Finding,
    Question,
    Report,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum NoticeArg {
    Ready,
    Blocked,
    Closed,
    Expired,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum LinkKindArg {
    Blocks,
    #[value(name = "parent_of")]
    ParentOf,
    #[value(name = "relates_to")]
    RelatesTo,
    Duplicates,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ImportFormat {
    Muster,
    Beads,
}

/// The exit code for a command line clap stops at. clap's own code for a usage error
/// is 2, which is Muster's "not found", so every refusal is bad input (exit 1) instead;
/// `--help` and `--version` are done (exit 0).
fn parse_error_exit(e: &clap::Error) -> muster_core::ExitCode {
    use clap::error::ErrorKind;
    match e.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => muster_core::ExitCode::Ok,
        _ => muster_core::ExitCode::BadInput,
    }
}

fn main() -> std::process::ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli.with_env_token(std::env::var("MUSTER_TOKEN").ok()),
        Err(e) => {
            let _ = e.print();
            return std::process::ExitCode::from(parse_error_exit(&e).code());
        }
    };
    eprintln!(
        "muster: {:?} isn't built yet; see docs/roadmap.md",
        cli.command
    );
    std::process::ExitCode::from(muster_core::ExitCode::BadInput.code())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parses(args: &[&str]) -> bool {
        Cli::try_parse_from(std::iter::once("muster").chain(args.iter().copied())).is_ok()
    }

    #[test]
    fn the_command_surface_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn muster_project_is_read_after_the_repo_mapping_not_by_clap() {
        let cmd = Cli::command();
        let project = cmd
            .get_arguments()
            .find(|a| a.get_id() == "project")
            .unwrap();
        assert_eq!(project.get_env(), None);
    }

    #[test]
    fn the_agent_name_comes_from_the_flag_or_muster_agent() {
        let cmd = Cli::command();
        let agent = cmd.get_arguments().find(|a| a.get_id() == "agent").unwrap();
        assert_eq!(agent.get_env(), Some(std::ffi::OsStr::new("MUSTER_AGENT")));
        assert!(parses(&["--agent", "w-build-3", "ready"]));
        assert!(!parses(&["--agent", "-bad", "ready"]));
    }

    #[test]
    fn values_have_their_wire_spelling() {
        assert!(parses(&["list", "--status", "in_progress"]));
        assert!(!parses(&["list", "--status", "in-progress"]));
        assert!(parses(&["link", "uwb-1", "parent_of", "uwb-2"]));
        assert!(parses(&["note", "uwb-1", "--kind", "report"]));
    }

    #[test]
    fn ids_leases_and_numbers_are_parsed_at_the_boundary() {
        assert!(!parses(&["show", "uwb-017"]));
        assert!(!parses(&["claim", "uwb-1", "--lease", "0s"]));
        assert!(parses(&["claim", "uwb-1", "--lease", "15m"]));
        assert!(!parses(&["graph", "uwb-1", "--depth", "0"]));
        assert!(!parses(&["create", "t", "-p", "5"]));
    }

    #[test]
    fn a_command_line_that_doesnt_parse_is_bad_input_not_not_found() {
        let refused = |args: &[&str]| {
            let e = Cli::try_parse_from(std::iter::once("muster").chain(args.iter().copied()))
                .unwrap_err();
            parse_error_exit(&e)
        };
        for args in [
            &["show", "uwb-017"][..],
            &["claim", "uwb-1", "--lease", "0s"],
            &["frobnicate"],
            &[],
        ] {
            assert_eq!(refused(args), muster_core::ExitCode::BadInput, "{args:?}");
        }
        assert_eq!(refused(&["--help"]), muster_core::ExitCode::Ok);
        assert_eq!(refused(&["--version"]), muster_core::ExitCode::Ok);
    }

    #[test]
    fn muster_token_fills_a_missing_token_except_under_force() {
        let holder = |args: &[&str], env: Option<&str>| {
            let cli = Cli::try_parse_from(std::iter::once("muster").chain(args.iter().copied()))
                .unwrap()
                .with_env_token(env.map(str::to_owned));
            match cli.command {
                Command::Block { holder, .. } | Command::Close { holder, .. } => {
                    (holder.token, holder.force)
                }
                other => panic!("{other:?}"),
            }
        };
        let block = ["block", "uwb-1", "--on", "person", "--reason", "r"];
        let forced = [
            "block", "uwb-1", "--force", "--on", "person", "--reason", "r",
        ];
        let explicit = ["close", "uwb-1", "--token", "mine"];
        assert_eq!(holder(&block, Some("env")), (Some("env".to_owned()), false));
        assert_eq!(holder(&block, None), (None, false));
        assert_eq!(holder(&forced, Some("env")), (None, true));
        assert_eq!(
            holder(&explicit, Some("env")),
            (Some("mine".to_owned()), false)
        );
        // clap itself must not read MUSTER_TOKEN for these, or `--force` conflicts.
        let cmd = Cli::command();
        let block_cmd = cmd.find_subcommand("block").unwrap();
        let token = block_cmd
            .get_arguments()
            .find(|a| a.get_id() == "token")
            .unwrap();
        assert_eq!(token.get_env(), None);
    }

    #[test]
    fn force_and_a_token_exclude_each_other_and_defer_needs_a_choice() {
        assert!(parses(&[
            "block", "uwb-1", "--force", "--on", "person", "--reason", "hung"
        ]));
        assert!(!parses(&[
            "close",
            "uwb-1",
            "--force",
            "--token",
            "x",
            "--outcome",
            "wontfix"
        ]));
        assert!(parses(&["defer", "uwb-1", "--clear"]));
        assert!(!parses(&["defer", "uwb-1"]));
    }
}
