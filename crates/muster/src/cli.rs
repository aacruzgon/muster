//! The command line: every command, flag and argument of `muster`
//! (docs/cli-and-api.md), and how the environment's claim fills the claim token.
//!
//! This declares the whole surface, so the command tasks only fill in
//! [`crate::commands`]: each command's arguments are here, and none of them is
//! changed by building the command.

use core::num::NonZeroU32;
use core::time::Duration;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use clap::builder::TypedValueParser;
use clap::{ArgGroup, Args, CommandFactory as _, Parser, Subcommand, ValueEnum};
use muster_core::{
    AgentId, ClaimToken, DecisionAddressee, ExitCode, IdError, InboxWait, Lease, Machine,
    PROJECT_GRAPH_MAX_HOPS, ProjectKey, PushTarget, SearchText, TaskId,
};

use crate::commands::report::comments::AgentLogin;
use crate::commands::report::github::Repository;
use crate::config::EnvClaim;

/// The agent name an `--agent` or `MUSTER_AGENT` gives, checked against the naming
/// rule; the machine comes from `config.toml`.
fn agent_name(s: &str) -> Result<String, IdError> {
    let any: Machine = "m".parse()?;
    AgentId::new(any, s).map(|_| s.to_owned())
}

/// A claim token on the command line. Its error doesn't repeat the text, which may be
/// a real token with a typo: clap's own error for a value parser's failure quotes the
/// value, so this parser builds the error itself.
#[derive(Debug, Clone, Copy)]
struct ClaimTokenParser;

impl TypedValueParser for ClaimTokenParser {
    type Value = ClaimToken;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<ClaimToken, clap::Error> {
        value
            .to_str()
            .and_then(|s| ClaimToken::from_hex(s).ok())
            .ok_or_else(|| {
                let name = arg.and_then(clap::Arg::get_long).unwrap_or("token");
                cmd.clone().error(
                    clap::error::ErrorKind::InvalidValue,
                    format!("the value of --{name} isn't a claim token (64 lowercase hex digits)"),
                )
            })
    }
}

/// A `--token-fd` or `--token-socket` value: a descriptor's number, which
/// [`crate::token_fd`] judges.
fn fd_number(s: &str) -> Result<i32, String> {
    s.parse::<i32>()
        .ok()
        .filter(|fd| *fd >= 0)
        .ok_or_else(|| "a file descriptor's number, such as 3".to_owned())
}

/// The claim token read from `--token-fd`'s or `--token-socket`'s descriptor, `None`
/// with neither, or the bad-input error that says why there is none. The text doesn't
/// repeat what was read.
fn token_from_descriptor(
    token_fd: Option<i32>,
    token_socket: Option<i32>,
) -> Result<Option<ClaimToken>, clap::Error> {
    let (flag, read) = match (token_fd, token_socket) {
        (Some(fd), _) => ("--token-fd", crate::token_fd::read_fd(fd)),
        (None, Some(m)) => ("--token-socket", crate::token_fd::read_socket(m)),
        (None, None) => return Ok(None),
    };
    read.map(Some).map_err(|e| {
        Cli::command().error(clap::error::ErrorKind::InvalidValue, format!("{flag}: {e}"))
    })
}

/// Muster: a shared task queue for coding agents.
#[derive(Debug, Parser)]
#[command(name = "muster", version)]
pub struct Cli {
    /// The flags every command takes.
    #[command(flatten)]
    pub globals: Globals,
    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

/// The global flags: `--json`, `--project` and `--agent`.
#[derive(Debug, Args)]
pub struct Globals {
    /// Print one JSON document on stdout, and problem details on stderr.
    #[arg(long, global = true)]
    pub json: bool,
    /// The project; otherwise the current repo's mapping, then `MUSTER_PROJECT`,
    /// read in that order by the CLI itself.
    #[arg(long, global = true)]
    pub project: Option<ProjectKey>,
    /// This agent's name on this machine, such as `w-build-3`; otherwise `MUSTER_AGENT`,
    /// which `rex-agent` sets for every worker, read by the CLI itself. With neither, the
    /// agent is `<machine>:human`.
    #[arg(long, global = true, value_parser = agent_name)]
    pub agent: Option<String>,
}

/// A `muster` command.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Ready tasks, by priority then age. Epics are never ready.
    Ready(ReadyArgs),
    /// One task with its links, claim, notes and history.
    Show(ShowArgs),
    /// Filtered task list.
    List(ListArgs),
    /// Full-text search over titles, bodies and notes, or find similar titles.
    Search(SearchArgs),
    /// What blocks a task and what it blocks, as a tree.
    Graph(GraphArgs),
    /// Where the project is: its phases in order, what is in flight, what is next and where the
    /// plan and the work disagree. Its subcommands change the plan.
    Roadmap(RoadmapArgs),
    /// Create a task.
    Create(CreateArgs),
    /// Change a task's fields.
    Edit(EditArgs),
    /// Add an edge between tasks.
    Link(LinkArgs),
    /// Remove an edge between tasks.
    Unlink(LinkArgs),
    /// Claim a task, or the top ready task; prints the claim token, or with
    /// `--token-socket` writes it to a socket.
    Claim(ClaimArgs),
    /// Claim a task, run a command with the claim, and record how it exits.
    Run(RunArgs),
    /// Extend a lease, or revive an expired one.
    Renew(RenewArgs),
    /// Give a task back to ready.
    Release(ReleaseArgs),
    /// Close a task.
    Close(CloseArgs),
    /// Block a task on something Muster can't see; a claim on it ends.
    Block(BlockArgs),
    /// Unblock a task.
    Unblock(UnblockArgs),
    /// Reopen a closed task.
    Reopen(ReopenArgs),
    /// Hide an open task from ready until a date, or clear that.
    Defer(DeferArgs),
    /// Attach a note; the body is `--body`, or read from stdin.
    Note(NoteArgs),
    /// Subscribe the calling agent to a project's notices, remove that subscription, or show
    /// its subscriptions.
    Watch(WatchArgs),
    /// The calling agent's unread notices, oldest first; then they count as read.
    Inbox(InboxArgs),
    /// Set where the calling agent's notices are pushed, clear it, or show it.
    Push(PushArgs),
    /// The agents Muster has recorded, every machine's, with the tasks each holds.
    Agents(AgentsArgs),
    /// A project's procedures, and the runs its tasks follow.
    #[command(subcommand)]
    Procedure(ProcedureCommand),
    /// Report a step of a task's run: a pass, a failure, a new head or a retry.
    #[command(subcommand)]
    Step(StepCommand),
    /// Raise a question on a task, or answer one.
    #[command(subcommand)]
    Decision(DecisionCommand),
    /// Report what happens elsewhere to the runs that wait for it.
    #[command(subcommand)]
    Report(ReportCommand),
    /// Manage projects and the repo-to-project mapping.
    #[command(subcommand)]
    Project(ProjectCommand),
    /// This machine's load, reported to the server, and every machine's.
    #[command(subcommand)]
    Host(HostCommand),
    /// Create projects from a Muster JSONL export, or one from a Beads file or a Markdown plan
    /// (up to 16 MiB, a plan 1 MiB, and 10,000 tasks).
    #[command(defer(|cmd| cmd.mut_arg("project", |arg| {
        arg.help("The project to create, required with --from beads or markdown. Refused for a Muster export because the file names the projects")
    })))]
    Import(ImportArgs),
    /// Export the whole database as JSONL, or with --project one project, to import elsewhere.
    // Wait until clap has copied the global flag onto this subcommand.
    #[command(defer(|cmd| cmd.mut_arg("project", |arg| {
        arg.help("Write only this project. The repo mapping and MUSTER_PROJECT never narrow an export")
    })))]
    Export(ExportArgs),
    /// Server reachability and versions.
    Status,
    /// Health checks: versions, clock skew, stale claims, backups.
    Doctor,
    /// Print the JSON Schema of a command's `--json` output.
    Schema(SchemaArgs),
    /// Keep a connection to the server open for other `muster` commands, until none has used it
    /// for a while. Commands start it by themselves; it needn't be run by hand.
    Helper(HelperArgs),
}

/// `muster helper`.
#[derive(Debug, Args)]
pub struct HelperArgs {
    /// Exit once no command has used the helper for this long, such as `30s`; 10m when absent.
    #[arg(long, value_name = "TIME", value_parser = idle_time)]
    pub idle: Option<Duration>,
    /// Don't reuse a connection to the server that no command has used for this long; 6m when
    /// absent.
    #[arg(long, value_name = "TIME", value_parser = idle_time)]
    pub connection_idle: Option<Duration>,
    /// Print a line on stderr for each request: its method and path, how it ended, whether the
    /// connection was new or reused, and the time it took.
    #[arg(long)]
    pub verbose: bool,
}

/// A time above zero and up to a day, such as `90s`.
fn idle_time(s: &str) -> Result<Duration, String> {
    s.parse::<jiff::SignedDuration>()
        .ok()
        .and_then(|time| Duration::try_from(time).ok())
        .filter(|time| !time.is_zero() && *time <= Duration::from_hours(24))
        .ok_or_else(|| "a time from 1ms to 24h, such as 30s".to_owned())
}

/// `muster ready`.
#[derive(Debug, Args)]
pub struct ReadyArgs {
    /// Only tasks with these labels.
    #[arg(long)]
    pub label: Vec<String>,
    /// At most this many.
    #[arg(long, default_value = "20")]
    pub limit: NonZeroU32,
}

/// `muster show`.
#[derive(Debug, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a flag of the command line"
)]
pub struct ShowArgs {
    /// The task, such as `uwb-17`.
    pub id: TaskId,
    /// Include its events.
    #[arg(long)]
    pub events: bool,
    /// Include its notes.
    #[arg(long)]
    pub notes: bool,
    /// With `--notes`, give the text of what people from outside wrote on the pull request,
    /// each line quoted and hidden characters written out. Only for a person, in their own
    /// shell: it is untrusted, and refused to agents.
    #[arg(long, requires = "notes")]
    pub outside: bool,
    /// Print instead the brief a worker is started with: the task, its last notes and
    /// how to finish it, as Markdown (`rex-agent spawn --task` hands it to the worker); not with `--json`.
    #[arg(long, conflicts_with_all = ["events", "notes", "outside"])]
    pub brief: bool,
}

/// `muster list`.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only these statuses.
    #[arg(long, value_enum)]
    pub status: Vec<StatusArg>,
    /// Only tasks this agent holds.
    #[arg(long)]
    pub mine: bool,
    /// Only tasks with these labels.
    #[arg(long)]
    pub label: Vec<String>,
    /// Give one page of at most this many, and where the next starts; without this and
    /// `--after`, every page is read and listed.
    #[arg(long)]
    pub limit: Option<NonZeroU32>,
    /// Start after this task: the `next` of the page before.
    #[arg(long)]
    pub after: Option<TaskId>,
}

/// `muster search`.
#[derive(Debug, Args)]
pub struct SearchArgs {
    /// The words to find, or a title with --similar; empty or blank text is refused (exit 1).
    pub text: SearchText,
    /// Find similar task titles in one project. The server needs a search index.
    #[arg(long)]
    pub similar: bool,
    /// Return up to this many hits (1 to 500, with at most 50 hits for --similar).
    #[arg(long, default_value = "20")]
    pub limit: NonZeroU32,
}

/// `muster graph`.
#[derive(Debug, Args)]
pub struct GraphArgs {
    /// The task.
    pub id: TaskId,
    /// How many hops.
    #[arg(long, default_value = "3")]
    pub depth: NonZeroU32,
}

/// `muster roadmap`.
#[derive(Debug, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a flag of the command line"
)]
pub struct RoadmapArgs {
    /// Change the plan instead of showing it. None of the other arguments goes with it.
    #[command(subcommand)]
    pub change: Option<RoadmapCommand>,
    /// Only this phase, epic or task, with every open task under it.
    pub id: Option<TaskId>,
    /// Every project's roadmap, an entry each, as without a project to show. A server with one
    /// project shows that one's, except with `--json`.
    #[arg(long, conflicts_with_all = ["id", "closed", "drift", "markdown", "at", "since"])]
    pub all: bool,
    /// Show every phase in full, with its closed tasks.
    #[arg(long, conflicts_with_all = ["drift", "markdown"])]
    pub closed: bool,
    /// List where the plan and the work disagree, and what to do about each.
    #[arg(long, conflicts_with_all = ["id", "markdown"])]
    pub drift: bool,
    /// Show the plan as it was then (RFC 3339 or a date, which is its start in UTC), at most 365
    /// days ago. Who was working on what isn't known of then.
    #[arg(long, value_name = "TIME", conflicts_with = "markdown")]
    pub at: Option<String>,
    /// List what was added, moved, replaced, dropped and done since then, under each phase with its
    /// counts.
    #[arg(long, value_name = "TIME", conflicts_with_all = ["at", "closed", "drift", "markdown"])]
    pub since: Option<String>,
    /// Print the plan as Markdown for a file: phases, gates, titles, ids and counts, with no
    /// agent, machine, note or report in it; not with `--json`.
    #[arg(long, conflicts_with = "id")]
    pub markdown: bool,
    /// Write that Markdown into this file instead, between the lines
    /// `<!-- muster roadmap: begin -->` and `<!-- muster roadmap: end -->`.
    #[arg(long, value_name = "FILE", requires = "markdown")]
    pub into: Option<PathBuf>,
}

/// A change to a project's plan: all of it in one write, or none.
#[derive(Debug, Subcommand)]
pub enum RoadmapCommand {
    /// Start the project's roadmap: name its root epic, and put epics under it as phases.
    Init(RoadmapInitArgs),
    /// Move a task or an epic to another place in the plan.
    Place(RoadmapPlaceArgs),
    /// Put tasks that exist in place of others, which are closed: a split or a merge. What waited
    /// for the old ones waits for the new ones.
    Replace(RoadmapReplaceArgs),
    /// Make several changes at once, from a file.
    Apply(RoadmapApplyArgs),
}

/// `muster roadmap init`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("root").required(true).args(["title", "epic"])))]
pub struct RoadmapInitArgs {
    /// The title of a new epic, created as the root.
    pub title: Option<String>,
    /// Name this epic as the root instead. Naming the present one adopts more epics.
    #[arg(long, value_name = "ID")]
    pub epic: Option<TaskId>,
    /// Put these epics under it, in this order; every epic under nothing when no id is given. An
    /// open one without acceptance criteria is given one.
    #[arg(long, value_name = "ID", num_args = 0..)]
    pub adopt: Option<Vec<TaskId>>,
    /// Why, for the event of each task that moves.
    #[arg(long, default_value = "started the roadmap")]
    pub reason: String,
    /// Print what would change, and write nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// `muster roadmap place`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("to").required(true).args(["under", "before", "after", "out"])))]
pub struct RoadmapPlaceArgs {
    /// The task or epic.
    pub id: TaskId,
    /// To the end of this epic.
    #[arg(long, value_name = "EPIC")]
    pub under: Option<TaskId>,
    /// Just before this task, under what that is under.
    #[arg(long, value_name = "TASK")]
    pub before: Option<TaskId>,
    /// Just after this task.
    #[arg(long, value_name = "TASK")]
    pub after: Option<TaskId>,
    /// Out of the epic it is under.
    #[arg(long)]
    pub out: bool,
    /// Why, for the event of each task that moves.
    #[arg(long)]
    pub reason: String,
    /// Print what would change, and write nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// `muster roadmap replace`.
#[derive(Debug, Args)]
pub struct RoadmapReplaceArgs {
    /// The tasks to replace, which are closed as superseded.
    #[arg(required = true, value_name = "OLD")]
    pub old: Vec<TaskId>,
    /// The tasks that take their place, which exist already.
    #[arg(long, required = true, num_args = 1.., value_name = "NEW")]
    pub with: Vec<TaskId>,
    /// Why, for the event of each task and the report of each one replaced.
    #[arg(long)]
    pub reason: String,
    /// Print what would change, and write nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// `muster roadmap apply`.
#[derive(Debug, Args)]
pub struct RoadmapApplyArgs {
    /// The changes as JSON, `{"reason": "...", "changes": [...]}`; `-` reads them from stdin.
    pub file: PathBuf,
    /// Print what would change, and write nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// `muster create`.
#[derive(Debug, Args)]
pub struct CreateArgs {
    /// The title.
    pub title: String,
    /// The brief; `-` reads it from stdin.
    #[arg(long)]
    pub body: Option<String>,
    /// The kind.
    #[arg(long, value_enum, default_value_t = KindArg::Task)]
    pub kind: KindArg,
    /// The priority, 0 (urgent) to 4.
    #[arg(short = 'p', long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(0..=4))]
    pub priority: u8,
    /// Labels.
    #[arg(long)]
    pub label: Vec<String>,
    /// Acceptance criteria, one per flag.
    #[arg(long)]
    pub acceptance: Vec<String>,
    /// Files the work is expected to touch, as hints.
    #[arg(long)]
    pub file: Vec<String>,
    /// Tasks the new one blocks.
    #[arg(long)]
    pub blocks: Vec<TaskId>,
    /// The parent epic.
    #[arg(long)]
    pub parent: Option<TaskId>,
    /// Start a run of the project's procedure of this name, in the same write: a start
    /// that is refused creates no task.
    #[arg(long, value_name = "NAME")]
    pub procedure: Option<String>,
    /// The run's start evidence, one `KEY=VALUE` per flag, typed by the procedure's
    /// definition.
    #[arg(long, value_name = "KEY=VALUE", requires = "procedure")]
    pub evidence: Vec<EvidenceArg>,
}

/// One `--evidence KEY=VALUE`. The value is everything after the first `=`, and its type
/// (`int`, `sha`, `text` or `task`) is the definition's, which the command reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceArg {
    /// The field's name.
    pub key: String,
    /// Its value, as given.
    pub value: String,
}

impl core::str::FromStr for EvidenceArg {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once('=') {
            Some((key, value)) if !key.is_empty() => Ok(Self {
                key: key.to_owned(),
                value: value.to_owned(),
            }),
            _ => Err("evidence is KEY=VALUE, such as pr=17".to_owned()),
        }
    }
}

/// `muster procedure`.
#[derive(Debug, Subcommand)]
pub enum ProcedureCommand {
    /// Define the next version of a procedure in the project, from a TOML file; a task
    /// step's `body` names a file, read and sent inline.
    Define(ProcedureDefineArgs),
    /// The project's procedures, the latest version of each; with `--runs`, the live runs.
    List(ProcedureListArgs),
    /// One of the project's procedures: its latest version, or `--version`'s.
    Show(ProcedureShowArgs),
    /// Start a run of the project's procedure on a task that has no live run.
    Start(ProcedureStartArgs),
    /// End a task's live run as detached, and leave the task as it is.
    Detach(ProcedureDetachArgs),
    /// Exit 0 if you could pass STEP of the task's run now, every earlier gate passed for its
    /// head; exit 1 with the reason otherwise. It writes nothing.
    Gate(ProcedureGateArgs),
}

/// `muster procedure define`.
#[derive(Debug, Args)]
pub struct ProcedureDefineArgs {
    /// The definition, a TOML file.
    pub file: PathBuf,
}

/// `muster procedure list`.
#[derive(Debug, Args)]
pub struct ProcedureListArgs {
    /// List the live runs instead, every project's when none is found.
    #[arg(long)]
    pub runs: bool,
    /// Only the runs at this step.
    #[arg(long, requires = "runs")]
    pub step: Option<String>,
}

/// `muster procedure show`.
#[derive(Debug, Args)]
pub struct ProcedureShowArgs {
    /// The procedure's name.
    pub name: String,
    /// This version, such as the one a run pins; the latest when absent.
    #[arg(long, value_name = "N")]
    pub version: Option<NonZeroU32>,
}

/// `muster procedure start`.
#[derive(Debug, Args)]
pub struct ProcedureStartArgs {
    /// The task.
    pub id: TaskId,
    /// The procedure's name, in the task's project.
    pub name: String,
    /// Start evidence, one `KEY=VALUE` per flag.
    #[arg(long, value_name = "KEY=VALUE")]
    pub evidence: Vec<EvidenceArg>,
}

/// `muster procedure detach`.
#[derive(Debug, Args)]
pub struct ProcedureDetachArgs {
    /// The task.
    pub id: TaskId,
    /// Why; `-` reads it from stdin.
    #[arg(long)]
    pub reason: String,
}

/// `muster procedure gate`.
#[derive(Debug, Args)]
pub struct ProcedureGateArgs {
    /// The task.
    pub id: TaskId,
    /// The step to ask about, such as `merge`.
    pub step: String,
}

/// `muster step`.
#[derive(Debug, Subcommand)]
pub enum StepCommand {
    /// Pass the step the run is at, with its evidence, and a `work` step's report.
    Pass(StepPassArgs),
    /// Fail the step the run is at: the run goes back to the step's `on_fail`.
    Fail(StepFailArgs),
    /// Report the run's new head; a run past `on_new_head` goes back there.
    Head(StepHeadArgs),
    /// Enter the run's current step again as a new round: a `task` step makes a new task.
    Retry(StepRetryArgs),
}

/// The claim token a step report sends: the task's own claim, or the claim on a task that
/// serves its run, one a `task` step created.
///
/// `MUSTER_TOKEN` isn't read by clap: the command sends it when `MUSTER_TASK` names this
/// task or a task that serves it, void rounds' included, and never under `--force`. `Cli::parse_with_claim`
/// reads `--token-fd`'s or `--token-socket`'s descriptor into [`StepTokenArgs::token`].
#[derive(Debug, Args)]
pub struct StepTokenArgs {
    /// The claim token; when absent, `MUSTER_TOKEN` if `MUSTER_TASK` names this task or a
    /// task that serves it (one its run's `task` step created).
    #[arg(long, value_parser = ClaimTokenParser)]
    pub token: Option<ClaimToken>,
    /// Read the claim token from inherited file descriptor FD (3 or above), as for `close`.
    /// Refused with `--token`.
    #[arg(long, value_name = "FD", conflicts_with = "token", value_parser = fd_number)]
    pub token_fd: Option<i32>,
    /// Get the claim token over a socket, as for `close`. Refused with `--token` or
    /// `--token-fd`.
    #[arg(long, value_name = "FD", conflicts_with_all = ["token", "token_fd"],
          value_parser = fd_number)]
    pub token_socket: Option<i32>,
}

/// `muster step pass`.
#[derive(Debug, Args)]
pub struct StepPassArgs {
    /// The task following the run.
    pub id: TaskId,
    /// The step the run is at.
    pub step: String,
    /// The claim token.
    #[command(flatten)]
    pub token: StepTokenArgs,
    /// The step's evidence, one `KEY=VALUE` per flag, typed by the run's definition.
    #[arg(long, value_name = "KEY=VALUE")]
    pub evidence: Vec<EvidenceArg>,
    /// A `work` step's report, which the run's end closes the task with; `-` reads it
    /// from stdin.
    #[arg(long)]
    pub report: Option<String>,
    /// Pass a `work` step without the claim token, as for a dead worker's task. Refused
    /// with a token flag; a `MUSTER_TOKEN` in the environment is ignored.
    #[arg(long, conflicts_with_all = ["token", "token_fd", "token_socket"])]
    pub force: bool,
}

/// `muster step fail`.
#[derive(Debug, Args)]
pub struct StepFailArgs {
    /// The task following the run.
    pub id: TaskId,
    /// The step the run is at.
    pub step: String,
    /// The claim token.
    #[command(flatten)]
    pub token: StepTokenArgs,
    /// Fields of a pass, of which only the head is used.
    #[arg(long, value_name = "KEY=VALUE")]
    pub evidence: Vec<EvidenceArg>,
    /// Why it failed; `-` reads it from stdin.
    #[arg(long)]
    pub reason: String,
}

/// `muster step head`.
#[derive(Debug, Args)]
pub struct StepHeadArgs {
    /// The task following the run.
    pub id: TaskId,
    /// The new head: 40 or 64 lowercase hex digits.
    #[arg(long)]
    pub head: String,
    /// The claim token, which makes its holder an author of the head.
    #[command(flatten)]
    pub token: StepTokenArgs,
    /// Go back to a head the run has seen before, as for a branch reset to an earlier
    /// commit. Refused with a token flag.
    #[arg(long, conflicts_with_all = ["token", "token_fd", "token_socket"])]
    pub force: bool,
}

/// `muster step retry`.
#[derive(Debug, Args)]
pub struct StepRetryArgs {
    /// The task following the run.
    pub id: TaskId,
    /// The step the run is at.
    pub step: String,
}

/// `muster decision`.
#[derive(Debug, Subcommand)]
pub enum DecisionCommand {
    /// Raise a question on a task, for a person or a named agent to answer.
    Raise(DecisionRaiseArgs),
    /// Answer a question raised on a task.
    Answer(DecisionAnswerArgs),
}

/// `muster decision raise`.
#[derive(Debug, Args)]
pub struct DecisionRaiseArgs {
    /// The task.
    pub id: TaskId,
    /// The question; `-` reads it from stdin.
    #[arg(long)]
    pub question: String,
    /// Who must answer: `person` (the default), or an agent as `MACHINE:NAME`.
    #[arg(long, value_name = "ADDRESSEE", value_parser = addressee)]
    pub to: Option<DecisionAddressee>,
    /// A possible answer, one per flag: at most 10, none empty.
    #[arg(long)]
    pub option: Vec<String>,
}

/// `muster decision answer`.
#[derive(Debug, Args)]
pub struct DecisionAnswerArgs {
    /// The task.
    pub id: TaskId,
    /// The decision's number on the task.
    pub n: NonZeroU32,
    /// The answer; `-` reads it from stdin.
    #[arg(long)]
    pub answer: String,
    /// Fail the `decision` step the run waits at, in the same write: the run goes back to
    /// its `on_fail`.
    #[arg(long)]
    pub send_back: bool,
}

/// A `--to`: `person`, or an agent's full id.
fn addressee(s: &str) -> Result<DecisionAddressee, String> {
    DecisionAddressee::try_from(s.to_owned())
        .map_err(|_| "`person`, or an agent as MACHINE:NAME, such as mac:orch".to_owned())
}

/// `muster edit`.
#[derive(Debug, Args)]
pub struct EditArgs {
    /// The task.
    pub id: TaskId,
    /// A new title.
    #[arg(long)]
    pub title: Option<String>,
    /// A new brief; `-` reads it from stdin.
    #[arg(long)]
    pub body: Option<String>,
    /// A new priority.
    #[arg(short = 'p', long, value_parser = clap::value_parser!(u8).range(0..=4))]
    pub priority: Option<u8>,
    /// `+label` adds, `-label` removes.
    #[arg(long, allow_hyphen_values = true)]
    pub label: Vec<String>,
    /// New acceptance criteria, one per flag, in place of all it has: for a phase of a roadmap,
    /// its gate.
    #[arg(long)]
    pub acceptance: Vec<String>,
    /// Take all its acceptance criteria away: a phase of a roadmap is then a standing one, with no
    /// gate to pass.
    #[arg(long, conflicts_with = "acceptance")]
    pub clear_acceptance: bool,
    /// Edit even while another agent holds the task.
    #[arg(long)]
    pub force: bool,
}

/// `muster link` and `muster unlink`.
#[derive(Debug, Args)]
pub struct LinkArgs {
    /// The edge's start.
    pub from: TaskId,
    /// The edge's kind.
    #[arg(value_enum)]
    pub kind: LinkKindArg,
    /// The edge's end; never the same task.
    pub to: TaskId,
}

/// `muster claim`.
#[derive(Debug, Args)]
pub struct ClaimArgs {
    /// The task; the top ready task when absent.
    pub id: Option<TaskId>,
    /// The lease, 1s to 24h; 15m when absent.
    #[arg(long)]
    pub lease: Option<Lease>,
    /// Write the claim token to a socket made after this process hid itself, never on
    /// standard output: send one end of a new socket pair over inherited Unix socket FD
    /// (3 or above), the CLI's end of the caller's socket pair, before the claim is made,
    /// and write the token into the other (docs/cli-and-api.md). The output then shows
    /// `<on socket>` for the token.
    #[arg(long, value_name = "FD", value_parser = fd_number)]
    pub token_socket: Option<i32>,
    /// The socket `--token-socket` handed over, which `Cli::parse_with_claim` makes.
    #[arg(skip)]
    pub(crate) token_out: Option<crate::token_fd::TokenSocket>,
}

/// `muster run`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("which").required(true).args(["task", "next"])))]
pub struct RunArgs {
    /// Claim this task.
    #[arg(long)]
    pub task: Option<TaskId>,
    /// Claim the top ready task of the project, found as for `claim`.
    #[arg(long)]
    pub next: bool,
    /// The lease, 1s to 24h; 15m when absent. It is renewed every third of it.
    #[arg(long)]
    pub lease: Option<Lease>,
    /// Close the task as done when the command exits 0; without it, it is released.
    #[arg(long)]
    pub close_on_success: bool,
    /// Block the task on a person when the command exits with this code, 1 to 255.
    #[arg(long, value_name = "CODE", value_parser = clap::value_parser!(u8).range(1..))]
    pub block_on: Option<u8>,
    /// The command to run and its arguments, after `--`; it isn't run through a shell.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub command: Vec<OsString>,
}

/// The task and claim token of `renew` and `release`, which always need a token.
///
/// `MUSTER_TOKEN` isn't read by clap: `Cli::parse_with_claim` reads it, and only for
/// the task `MUSTER_TASK` names ([`EnvClaim`]). It also reads `--token-fd`'s or
/// `--token-socket`'s descriptor into [`TokenArgs::token`].
#[derive(Debug, Args)]
pub struct TokenArgs {
    /// The task.
    pub id: TaskId,
    /// The claim token; when absent, `MUSTER_TOKEN` if `MUSTER_TASK` names this task,
    /// as `rex-agent` sets both for a worker spawned from a task.
    #[arg(long, value_parser = ClaimTokenParser)]
    pub token: Option<ClaimToken>,
    /// Read the claim token from inherited file descriptor FD (3 or above), an
    /// anonymous pipe the caller wrote it into, up to its first newline, and close it:
    /// the token is then in neither the command line nor the environment. Refused with
    /// `--token`.
    #[arg(long, value_name = "FD", conflicts_with = "token", value_parser = fd_number)]
    pub token_fd: Option<i32>,
    /// Get the claim token over a socket made after this process hid itself: send one
    /// end of a new socket pair over inherited Unix socket FD (3 or above), the CLI's
    /// end of the caller's socket pair, and read the token the caller writes into it
    /// (docs/cli-and-api.md). Refused with `--token` or `--token-fd`.
    #[arg(long, value_name = "FD", conflicts_with_all = ["token", "token_fd"],
          value_parser = fd_number)]
    pub token_socket: Option<i32>,
}

/// `muster renew`.
#[derive(Debug, Args)]
pub struct RenewArgs {
    /// The task and its token.
    #[command(flatten)]
    pub token: TokenArgs,
    /// The lease, 1s to 24h; 15m when absent.
    #[arg(long)]
    pub lease: Option<Lease>,
}

/// `muster release`.
#[derive(Debug, Args)]
pub struct ReleaseArgs {
    /// The task and its token.
    #[command(flatten)]
    pub token: TokenArgs,
    /// A note to leave; `-` reads it from stdin.
    #[arg(long)]
    pub note: Option<String>,
    /// The note's kind; `rex-agent close` leaves the worker's last report as a `report`.
    #[arg(long, value_enum, default_value_t = NoteKindArg::Progress, requires = "note")]
    pub note_kind: NoteKindArg,
}

/// The claim token while you hold the task, or `--force` to act on a task another
/// agent holds.
///
/// `MUSTER_TOKEN` isn't read by clap here: clap counts a value from the environment
/// as given, so `--force` would conflict with the token `rex-agent` sets for every
/// worker. `Cli::parse_with_claim` reads it instead, only without `--force` and only
/// for the task `MUSTER_TASK` names ([`EnvClaim`]). It also reads `--token-fd`'s or
/// `--token-socket`'s descriptor into [`HolderArgs::token`].
#[derive(Debug, Args)]
pub struct HolderArgs {
    /// The claim token, while you hold the task; when absent, `MUSTER_TOKEN` if
    /// `MUSTER_TASK` names this task, as `rex-agent` sets both for its workers.
    #[arg(long, value_parser = ClaimTokenParser)]
    pub token: Option<ClaimToken>,
    /// Read the claim token from inherited file descriptor FD (3 or above), an
    /// anonymous pipe the caller wrote it into, up to its first newline, and close it:
    /// the token is then in neither the command line nor the environment. Refused with
    /// `--token`.
    #[arg(long, value_name = "FD", conflicts_with = "token", value_parser = fd_number)]
    pub token_fd: Option<i32>,
    /// Get the claim token over a socket made after this process hid itself: send one
    /// end of a new socket pair over inherited Unix socket FD (3 or above), the CLI's
    /// end of the caller's socket pair, and read the token the caller writes into it
    /// (docs/cli-and-api.md). Refused with `--token` or `--token-fd`.
    #[arg(long, value_name = "FD", conflicts_with_all = ["token", "token_fd"],
          value_parser = fd_number)]
    pub token_socket: Option<i32>,
    /// Act on a task another agent holds, without its token: its claim ends as
    /// released, and the holder gets "lease lost" (exit 4). Refused with `--token`,
    /// `--token-fd` or `--token-socket`; a `MUSTER_TOKEN` in the environment is ignored.
    #[arg(long, conflicts_with_all = ["token", "token_fd", "token_socket"])]
    pub force: bool,
}

impl HolderArgs {
    /// Fills the token from `env`, the environment's token for this task, when
    /// neither `--token` nor `--force` was given. Under `--force` the environment's
    /// token is ignored: it is the calling worker's claim on its own task, not on the
    /// one being forced.
    fn with_env_token(mut self, env: Option<ClaimToken>) -> Self {
        if !self.force && self.token.is_none() {
            self.token = env;
        }
        self
    }
}

/// `muster close`.
#[derive(Debug, Args)]
pub struct CloseArgs {
    /// The task.
    pub id: TaskId,
    /// The claim token, or `--force`.
    #[command(flatten)]
    pub holder: HolderArgs,
    /// How it ends. `done` needs the claim token or `--force`, which also closes a task
    /// nobody holds as `done`.
    #[arg(long, value_enum, default_value_t = OutcomeArg::Done,
          default_value_if("duplicate_of", clap::builder::ArgPredicate::IsPresent, "duplicate"))]
    pub outcome: OutcomeArg,
    /// Link to TASK and close as duplicate in one transaction. Only `duplicate` is
    /// allowed as an explicit outcome.
    #[arg(long, value_name = "TASK")]
    pub duplicate_of: Option<TaskId>,
    /// The report; `-` reads it from stdin.
    #[arg(long)]
    pub report: Option<String>,
}

/// `muster block`.
#[derive(Debug, Args)]
pub struct BlockArgs {
    /// The task.
    pub id: TaskId,
    /// The claim token, or `--force`.
    #[command(flatten)]
    pub holder: HolderArgs,
    /// What it waits on.
    #[arg(long, value_enum)]
    pub on: BlockedOnArg,
    /// Why.
    #[arg(long)]
    pub reason: String,
}

/// `muster unblock`.
#[derive(Debug, Args)]
pub struct UnblockArgs {
    /// The task.
    pub id: TaskId,
}

/// `muster reopen`.
#[derive(Debug, Args)]
pub struct ReopenArgs {
    /// The task.
    pub id: TaskId,
    /// Why; kept as a note.
    #[arg(long)]
    pub why: String,
}

/// `muster defer`.
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("when").required(true).args(["until", "clear"])))]
pub struct DeferArgs {
    /// The task.
    pub id: TaskId,
    /// Until when (RFC 3339 or a date).
    #[arg(long)]
    pub until: Option<String>,
    /// Clear the deferral.
    #[arg(long)]
    pub clear: bool,
}

/// `muster note`.
#[derive(Debug, Args)]
pub struct NoteArgs {
    /// The task.
    pub id: TaskId,
    /// What it records.
    #[arg(long, value_enum, default_value_t = NoteKindArg::Progress)]
    pub kind: NoteKindArg,
    /// The note; read from stdin when absent or `-`. As an argument it needs no pipe, so a
    /// sandbox rule that lets a plain `muster ...` command out covers it.
    #[arg(long)]
    pub body: Option<String>,
}

/// `muster watch`: the calling agent's subscription to the project found as for `ready`,
/// or to every project when none is.
#[derive(Debug, Args)]
pub struct WatchArgs {
    /// The notices wanted; ready, blocked, closed and expired when absent. `claimed` and
    /// `health` only when named. A claim's holder is told the rest with no subscription.
    #[arg(long, value_enum)]
    pub notice: Vec<NoticeArg>,
    /// When the subscription lapses (RFC 3339 or a date); never when absent.
    #[arg(long)]
    pub until: Option<String>,
    /// Add the notices to the subscription there is, if any, instead of replacing it: its
    /// kinds and when it lapses are kept, even those set at the same moment.
    #[arg(long, conflicts_with_all = ["until", "off", "show"])]
    pub add: bool,
    /// Remove the subscription instead.
    #[arg(long, conflicts_with_all = ["notice", "until"])]
    pub off: bool,
    /// Show the calling agent's subscriptions, every project's, and change nothing.
    #[arg(long, conflicts_with_all = ["notice", "until", "off"])]
    pub show: bool,
}

/// `muster inbox`.
#[derive(Debug, Args)]
pub struct InboxArgs {
    /// With no unread notice, wait up to this long for the first one, such as `30s`; at
    /// most `60s`.
    #[arg(long, value_name = "DURATION")]
    pub wait: Option<InboxWait>,
    /// Show the notices and leave the read position where it was.
    #[arg(long)]
    pub peek: bool,
}

/// `muster report`.
#[derive(Debug, Subcommand)]
pub enum ReportCommand {
    /// Wait for GitHub's results on the pull requests of the project's runs, and report them to
    /// the steps that name the checks. Runs until it is stopped.
    Github(ReportGithubArgs),
}

/// `muster report github`.
#[derive(Debug, Args)]
pub struct ReportGithubArgs {
    /// The repository on GitHub; otherwise the one that the project maps.
    #[arg(long, value_name = "OWNER/NAME")]
    pub repo: Option<Repository>,
    /// A file with the GitHub token to read with, for your eyes only (mode 600); otherwise `gh`
    /// uses its own sign-in.
    #[arg(long, value_name = "FILE")]
    pub token_file: Option<PathBuf>,
    /// Relay what people write on the pull requests to their tasks, if it was written or edited
    /// since this time; otherwise nothing is relayed.
    #[arg(long, value_name = "TIME")]
    pub comments_since: Option<jiff::Timestamp>,
    /// An account that agents post from, such as `muster-agent[bot]`, whose comments are left
    /// out. Once for each.
    #[arg(
        long = "agent-login",
        value_name = "LOGIN",
        requires = "comments_since"
    )]
    pub agent_logins: Vec<AgentLogin>,
    /// Read once, report, print what was found, and exit. A new head or a merge conflict takes
    /// a second read, 30 seconds later.
    #[arg(long)]
    pub once: bool,
    /// Read once, print what would be reported, report nothing, and exit.
    #[arg(long)]
    pub dry_run: bool,
}

/// `muster agents`.
#[derive(Debug, Args)]
pub struct AgentsArgs {
    /// List the agents marked retired too (unseen for 30 days).
    #[arg(long)]
    pub retired: bool,
}

/// `muster push`.
#[derive(Debug, Args)]
pub struct PushArgs {
    /// `rex`, or `webhook:NAME` for a webhook `musterd.toml` defines.
    #[arg(
        value_name = "rex|webhook:NAME",
        required_unless_present_any = ["off", "show"],
        conflicts_with = "off"
    )]
    pub target: Option<PushTarget>,
    /// Clear the push target, so notices only wait in the inbox.
    #[arg(long)]
    pub off: bool,
    /// Show the push target and change nothing.
    #[arg(long, conflicts_with_all = ["target", "off"])]
    pub show: bool,
    /// Set the target only if there is none; one already set is left as it is, and shown.
    #[arg(long, requires = "target", conflicts_with_all = ["off", "show"])]
    pub if_unset: bool,
}

/// `muster project`.
#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Create a project.
    Add {
        /// Its key and task-id prefix, such as `uwb`.
        key: ProjectKey,
        /// A readable name.
        #[arg(long)]
        name: String,
    },
    /// List projects.
    List,
    /// The project's work that is claimed, ready or waiting on a person, and what is near it:
    /// what each task holds up, the most first, and how much of each epic is closed.
    Graph {
        /// The project's key.
        key: ProjectKey,
        /// Start from the tasks of this display status instead; repeat for each.
        #[arg(long, value_enum)]
        frontier: Vec<DisplayArg>,
        /// How many `blocks` links away from those to go, either way.
        #[arg(long, default_value_t = 2,
              value_parser = clap::value_parser!(u8).range(0..=i64::from(PROJECT_GRAPH_MAX_HOPS)))]
        hops: u8,
    },
    /// Map the current repository to a project: by its `origin` remote, or by its
    /// path on this machine.
    Map {
        /// The project's key.
        key: ProjectKey,
        /// Map this checkout's path on this machine instead of its remote.
        #[arg(long)]
        path: bool,
    },
}

/// `muster host`.
#[derive(Debug, Subcommand)]
pub enum HostCommand {
    /// Send this machine's CPU, memory, swap, disk and GPU figures (numbers only), as
    /// `<machine>:muster-host` unless `--agent` names another.
    Report {
        /// Report again after each interval, from `10s` to `1h`, such as `1m`, until
        /// stopped; a failed report is told on stderr and tried at the next.
        #[arg(long, value_parser = crate::commands::host::every_from)]
        every: Option<jiff::SignedDuration>,
        /// Report the free space of the filesystem holding this path; the home
        /// directory's when absent.
        #[arg(long, value_name = "PATH", conflicts_with = "reading")]
        disk: Option<PathBuf>,
        /// Send this reading instead of reading this machine: a JSON `MachineReport`
        /// (`muster schema host-report` shows the answer's), from a file or `-` for
        /// standard input. For a reporter of your own.
        #[arg(long, value_name = "FILE|-", conflicts_with = "every")]
        reading: Option<String>,
    },
    /// Every machine's samples of the last six hours, newest figures first on each line.
    List {
        /// Only samples the server received at or after this instant, RFC 3339.
        #[arg(long)]
        since: Option<jiff::Timestamp>,
    },
}

/// `muster import`.
#[derive(Debug, Args)]
pub struct ImportArgs {
    /// The file.
    pub file: PathBuf,
    /// The file's format.
    #[arg(long, value_enum, default_value_t = ImportFormat::Muster)]
    pub from: ImportFormat,
}

/// `muster export`.
#[derive(Debug, Args)]
pub struct ExportArgs {
    /// Export without procedure definitions, with a warning, if the server is too old to send
    /// them. Otherwise that is refused and nothing is written.
    #[arg(long)]
    pub allow_missing_procedures: bool,
}

/// `muster schema`.
#[derive(Debug, Args)]
pub struct SchemaArgs {
    /// The output's name, such as `task`.
    pub name: String,
}

/// A task status, as `--status` spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StatusArg {
    /// Waiting to be claimed.
    Open,
    /// Claimed.
    #[value(name = "in_progress")]
    InProgress,
    /// Waiting on something Muster can't see.
    Blocked,
    /// Finished.
    Closed,
}

/// An open task's display status, as `--frontier` spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DisplayArg {
    /// Claimed.
    Claimed,
    /// Blocked on a person.
    #[value(name = "on_person")]
    OnPerson,
    /// Ready to be claimed.
    Ready,
    /// Open, and not ready.
    Waiting,
    /// Deferred to a later time.
    Deferred,
    /// Blocked on a task or something external.
    Blocked,
}

/// A task kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum KindArg {
    /// A task.
    Task,
    /// A bug.
    Bug,
    /// An epic.
    Epic,
    /// A chore.
    Chore,
    /// A question.
    Question,
}

/// How a task was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutcomeArg {
    /// Done.
    Done,
    /// Won't be fixed.
    Wontfix,
    /// A duplicate of another task.
    Duplicate,
    /// Superseded by another task.
    Superseded,
}

/// What a blocked task waits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BlockedOnArg {
    /// A person.
    Person,
    /// Another task.
    Task,
    /// Something outside.
    External,
}

/// A note's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum NoteKindArg {
    /// Progress.
    Progress,
    /// A finding.
    Finding,
    /// A question.
    Question,
    /// A report.
    Report,
}

/// A notice a subscription asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum NoticeArg {
    /// A task became ready.
    Ready,
    /// A task was blocked.
    Blocked,
    /// A task was closed.
    Closed,
    /// A claim expired.
    Expired,
    /// A task was claimed. Only when named.
    Claimed,
    /// A server check of `muster doctor` changed level, whatever the subscription's
    /// project. Only when named.
    Health,
    /// A task's procedure run moved or ended. Only when named.
    Step,
    /// A decision addressed to `person` waits for its answer. Only when named.
    Decision,
    /// The project's roadmap changed. Only when named. No server sends it yet, and it is
    /// refused until one does.
    Plan,
    /// Somebody commented on the task's pull request. Only when named. No server sends it
    /// yet, and it is refused until one does.
    Comment,
}

/// An edge's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LinkKindArg {
    /// The start blocks the end.
    Blocks,
    /// The start is the end's parent.
    #[value(name = "parent_of")]
    ParentOf,
    /// The two are related.
    #[value(name = "relates_to")]
    RelatesTo,
    /// The start duplicates the end.
    Duplicates,
}

/// An import file's format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ImportFormat {
    /// Muster's own export.
    Muster,
    /// A Beads `issues.jsonl`, from `bd export`.
    Beads,
    /// A plan in Markdown: checklists, or numbered steps, under headings.
    Markdown,
}

impl Cli {
    /// Parses a command line, then reads `--token-fd`'s or `--token-socket`'s
    /// descriptor, or fills in the environment's claim ([`EnvClaim`]) where clap doesn't
    /// read it: `close` and `block` ([`HolderArgs`]), `renew` and `release`
    /// ([`TokenArgs`]). For `claim --token-socket` it hands the token's socket over
    /// ([`ClaimArgs::token_socket`]), so that is done before the claim's connection.
    ///
    /// An explicit `--token`, `--token-fd` or `--token-socket` wins: the environment
    /// isn't looked at. Two of them together are refused by clap.
    ///
    /// # Errors
    /// What clap refuses, a descriptor that gives no claim token, an empty or malformed
    /// `MUSTER_TOKEN` for the task it is going to be sent for, and a `renew` or
    /// `release` left without a token: none of the three flags, nor a `MUSTER_TOKEN` for
    /// this task. A `claim --token-socket` whose socket can't be handed over.
    pub fn parse_with_claim(
        args: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
        env: &EnvClaim,
    ) -> Result<Self, clap::Error> {
        Self::try_parse_from(args)?.with_env_claim(env)
    }

    /// Whether the claim token came, or is to go, over a descriptor (`--token-fd`,
    /// `--token-socket`), which hides it from the user's other processes.
    pub(crate) fn token_by_descriptor(&self) -> bool {
        let (fd, socket) = match &self.command {
            Command::Close(a) => (a.holder.token_fd, a.holder.token_socket),
            Command::Block(a) => (a.holder.token_fd, a.holder.token_socket),
            Command::Renew(a) => (a.token.token_fd, a.token.token_socket),
            Command::Release(a) => (a.token.token_fd, a.token.token_socket),
            Command::Claim(a) => (None, a.token_socket),
            Command::Step(
                StepCommand::Pass(StepPassArgs { token, .. })
                | StepCommand::Fail(StepFailArgs { token, .. })
                | StepCommand::Head(StepHeadArgs { token, .. }),
            ) => (token.token_fd, token.token_socket),
            _ => (None, None),
        };
        fd.or(socket).is_some()
    }

    fn with_env_claim(mut self, env: &EnvClaim) -> Result<Self, clap::Error> {
        let from_env = |id: &TaskId| {
            env.token_for(id)
                .map_err(|e| Self::command().error(clap::error::ErrorKind::InvalidValue, e))
        };
        self.command = match self.command {
            Command::Close(mut a) => {
                if let Some(t) = token_from_descriptor(a.holder.token_fd, a.holder.token_socket)? {
                    a.holder.token = Some(t);
                } else if !a.holder.force && a.holder.token.is_none() {
                    a.holder = a.holder.with_env_token(from_env(&a.id)?);
                }
                Command::Close(a)
            }
            Command::Block(mut a) => {
                if let Some(t) = token_from_descriptor(a.holder.token_fd, a.holder.token_socket)? {
                    a.holder.token = Some(t);
                } else if !a.holder.force && a.holder.token.is_none() {
                    a.holder = a.holder.with_env_token(from_env(&a.id)?);
                }
                Command::Block(a)
            }
            Command::Step(mut step) => {
                // Only the descriptors here: which task's claim `MUSTER_TOKEN` is for, this
                // task's or the one its run awaits, the command finds out from the run.
                if let StepCommand::Pass(StepPassArgs { token, .. })
                | StepCommand::Fail(StepFailArgs { token, .. })
                | StepCommand::Head(StepHeadArgs { token, .. }) = &mut step
                    && let Some(t) = token_from_descriptor(token.token_fd, token.token_socket)?
                {
                    token.token = Some(t);
                }
                Command::Step(step)
            }
            Command::Renew(mut a) => {
                a.token.with_env_token(env, "renew")?;
                Command::Renew(a)
            }
            Command::Release(mut a) => {
                a.token.with_env_token(env, "release")?;
                Command::Release(a)
            }
            Command::Claim(mut a) => {
                if let Some(m) = a.token_socket {
                    // Here, before any connection is made: the claim's answer, which
                    // carries the token, comes over a connection this hidden process opens.
                    let socket = crate::token_fd::open_socket(m).map_err(|e| {
                        Self::command().error(
                            clap::error::ErrorKind::InvalidValue,
                            format!("--token-socket: {e}"),
                        )
                    })?;
                    a.token_out = Some(socket);
                }
                Command::Claim(a)
            }
            other => other,
        };
        Ok(self)
    }
}

impl TokenArgs {
    /// Reads the token from `--token-fd`'s or `--token-socket`'s descriptor, or fills it
    /// from the environment's claim when none of the three flags was given.
    ///
    /// # Errors
    /// When there is still no token, since `verb` needs one, the descriptor gives none,
    /// or the environment's is empty or malformed.
    fn with_env_token(&mut self, env: &EnvClaim, verb: &str) -> Result<(), clap::Error> {
        if let Some(t) = token_from_descriptor(self.token_fd, self.token_socket)? {
            self.token = Some(t);
        } else if self.token.is_none() {
            self.token = env
                .token_for(&self.id)
                .map_err(|e| Cli::command().error(clap::error::ErrorKind::InvalidValue, e))?;
        }
        if self.token.is_none() {
            return Err(Cli::command().error(
                clap::error::ErrorKind::MissingRequiredArgument,
                format!(
                    "`{verb} {id}` needs a claim token: `--token`, `--token-fd` or \
                     `--token-socket`, or `MUSTER_TOKEN` with `MUSTER_TASK` set to `{id}`",
                    id = self.id
                ),
            ));
        }
        Ok(())
    }
}

/// The exit code for a command line clap stops at. clap's own code for a usage error
/// is 2, which is Muster's "not found", so every refusal is bad input (exit 1) instead;
/// `--help` and `--version` are done (exit 0).
pub fn parse_error_exit(e: &clap::Error) -> ExitCode {
    use clap::error::ErrorKind;
    match e.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => ExitCode::Ok,
        _ => ExitCode::BadInput,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn parses(args: &[&str]) -> bool {
        Cli::try_parse_from(std::iter::once("muster").chain(args.iter().copied())).is_ok()
    }

    /// No argument of any command reads the environment through clap: it would make
    /// every in-process parse, and so every test of a command, depend on the caller's
    /// own `MUSTER_*` variables (#207). `Environment` reads them instead.
    #[test]
    fn no_argument_reads_the_environment_through_clap() {
        fn walk(cmd: &clap::Command, leaks: &mut Vec<String>) {
            for arg in cmd.get_arguments() {
                if let Some(var) = arg.get_env() {
                    leaks.push(format!("{} {}: {var:?}", cmd.get_name(), arg.get_id()));
                }
            }
            for sub in cmd.get_subcommands() {
                walk(sub, leaks);
            }
        }
        let mut leaks = Vec::new();
        walk(&Cli::command(), &mut leaks);
        assert!(leaks.is_empty(), "{leaks:?}");
    }

    #[test]
    fn the_command_surface_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn import_help_explains_why_project_is_refused() {
        let help = Cli::try_parse_from(["muster", "import", "--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = help.to_string();
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("--project <PROJECT> The project to create, required with --from beads")
                && words.contains("Refused for a Muster export because the file names"),
            "{text}"
        );
    }

    #[test]
    fn export_help_says_that_only_the_flag_narrows_it() {
        let help = Cli::try_parse_from(["muster", "export", "--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = help.to_string();
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("--project <PROJECT> Write only this project."),
            "{text}"
        );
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
        // `MUSTER_AGENT` is read into `Environment`, never by clap: a clap env fallback
        // would make every in-process parse depend on the caller's environment (#207).
        assert_eq!(agent.get_env(), None);
        assert!(parses(&["--agent", "w-build-3", "ready"]));
        assert!(!parses(&["--agent", "-bad", "ready"]));
    }

    #[test]
    fn watch_subscribes_the_calling_agent_to_subscriber_kinds_only() {
        assert!(parses(&["watch"]));
        assert!(parses(&[
            "watch", "--notice", "claimed", "--notice", "health"
        ]));
        assert!(parses(&[
            "watch",
            "--notice",
            "ready",
            "--until",
            "2027-01-01"
        ]));
        assert!(parses(&["watch", "--off"]));
        assert!(parses(&["watch", "--add"]));
        assert!(parses(&["watch", "--add", "--notice", "step"]));
        // Adding keeps the subscription's end, so it can't be given one.
        for with in [&["--off"][..], &["--show"], &["--until", "2027-01-01"]] {
            let mut args = vec!["watch", "--add"];
            args.extend_from_slice(with);
            assert!(!parses(&args), "{with:?}");
        }
        // No address: the subscription is the caller's.
        assert!(!parses(&["watch", "--notify", "mac:orch-ad"]));
        // A claim's holder is told these with no subscription.
        for holder in ["lease_expiring", "taken_back", "note_added"] {
            assert!(!parses(&["watch", "--notice", holder]), "{holder}");
        }
        assert!(!parses(&["watch", "--off", "--notice", "ready"]));
        assert!(parses(&["watch", "--show"]));
        for with in [
            &["--off"][..],
            &["--notice", "ready"],
            &["--until", "2027-01-01"],
        ] {
            let mut args = vec!["watch", "--show"];
            args.extend_from_slice(with);
            assert!(!parses(&args), "{with:?}");
        }
    }

    #[test]
    fn roadmap_shows_the_plan_or_changes_it() {
        for shows in [
            &["roadmap"][..],
            &["roadmap", "app-3"],
            &["roadmap", "app-3", "--closed"],
            &["roadmap", "--all"],
            &["roadmap", "--drift"],
            &["roadmap", "--markdown", "--into", "docs/the-plan.md"],
            // A global flag may stand anywhere, before the subcommand too.
            &["roadmap", "--json", "--project", "app", "init", "App"],
            &["roadmap", "init", "App", "--adopt"],
            &["roadmap", "init", "App", "--adopt", "app-2", "app-3"],
            &["roadmap", "init", "--epic", "app-1", "--adopt", "app-2"],
            &["roadmap", "place", "app-1", "--out", "--reason", "r"],
            &[
                "roadmap",
                "replace",
                "app-1",
                "app-2",
                "--with",
                "app-3",
                "app-4",
                "--reason",
                "r",
                "--dry-run",
            ],
            &["roadmap", "apply", "-", "--dry-run"],
        ] {
            assert!(parses(shows), "{shows:?}");
        }
        for refused in [
            &["roadmap", "--all", "app-3"][..],
            &["roadmap", "--all", "--drift"],
            &["roadmap", "--into", "f.md"],
            &["roadmap", "init"],
            &["roadmap", "init", "App", "--epic", "app-1"],
            // A change says why, and a place says one where.
            &["roadmap", "place", "app-1", "--out"],
            &["roadmap", "place", "app-1", "--reason", "r"],
            &[
                "roadmap", "place", "app-1", "--out", "--under", "app-2", "--reason", "r",
            ],
            &["roadmap", "replace", "app-1", "--reason", "r"],
            &["roadmap", "apply"],
        ] {
            assert!(!parses(refused), "{refused:?}");
        }
        let init = |args: &[&str]| {
            let words = ["muster", "roadmap", "init", "App"].iter().chain(args);
            match Cli::try_parse_from(words).unwrap().command {
                Command::Roadmap(RoadmapArgs {
                    change: Some(RoadmapCommand::Init(init)),
                    ..
                }) => init.adopt.map(|ids| ids.len()),
                other => panic!("not roadmap init: {other:?}"),
            }
        };
        assert_eq!(init(&[]), None);
        assert_eq!(init(&["--adopt"]), Some(0));
        assert_eq!(init(&["--adopt", "app-2", "app-3"]), Some(2));
    }

    #[test]
    fn inbox_waits_at_most_a_minute_and_push_takes_a_target_or_off() {
        assert!(parses(&["inbox"]));
        assert!(parses(&["inbox", "--peek", "--wait", "30s"]));
        assert!(parses(&["inbox", "--wait", "60s"]));
        assert!(!parses(&["inbox", "--wait", "61s"]));
        assert!(!parses(&["inbox", "--wait", "soon"]));
        let Command::Inbox(args) = Cli::try_parse_from(["muster", "inbox", "--wait", "1m"])
            .unwrap()
            .command
        else {
            panic!("not inbox");
        };
        assert_eq!(args.wait.map(InboxWait::get), Some(InboxWait::MAX));
        assert!(!args.peek);

        assert!(parses(&["push", "rex"]));
        assert!(parses(&["push", "webhook:ops"]));
        assert!(parses(&["push", "--off"]));
        assert!(!parses(&["push"]));
        assert!(!parses(&["push", "rex", "--off"]));
        assert!(parses(&["push", "--show"]));
        assert!(!parses(&["push", "--show", "rex"]));
        assert!(!parses(&["push", "--show", "--off"]));
        assert!(parses(&["push", "rex", "--if-unset"]));
        assert!(parses(&["push", "--if-unset", "webhook:ops"]));
        assert!(!parses(&["push", "--if-unset"]));
        assert!(!parses(&["push", "--if-unset", "--off"]));
        assert!(!parses(&["push", "--if-unset", "--show"]));
        assert!(!parses(&["push", "slack"]));
        assert!(!parses(&["push", "webhook:a b"]));
        let Command::Push(args) = Cli::try_parse_from(["muster", "push", "webhook:ops"])
            .unwrap()
            .command
        else {
            panic!("not push");
        };
        assert_eq!(
            args.target.map(|t| t.to_string()).as_deref(),
            Some("webhook:ops")
        );
    }

    #[test]
    fn run_takes_one_of_a_task_or_next_and_a_command_after_two_dashes() {
        assert!(parses(&["run", "--task", "uwb-1", "--", "claude"]));
        assert!(parses(&["run", "--next", "--", "claude"]));
        assert!(!parses(&["run", "--", "claude"]));
        assert!(!parses(&[
            "run", "--task", "uwb-1", "--next", "--", "claude"
        ]));
        assert!(!parses(&["run", "--next"]));
        assert!(!parses(&["run", "--next", "--"]));
        assert!(!parses(&["run", "--next", "claude"]));
        assert!(parses(&["run", "--next", "--block-on", "255", "--", "x"]));
        for code in ["0", "256", "-1"] {
            assert!(
                !parses(&["run", "--next", "--block-on", code, "--", "x"]),
                "{code}"
            );
        }
        // What follows `--` is the command's, flags that are `muster`'s included.
        let cli = Cli::try_parse_from([
            "muster", "run", "--next", "--", "sh", "-c", "x", "--json", "--next",
        ])
        .unwrap();
        assert!(!cli.globals.json);
        let Command::Run(args) = cli.command else {
            panic!("not run");
        };
        assert_eq!(args.command, ["sh", "-c", "x", "--json", "--next"]);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "every procedure, step and decision command line, one assertion each"
    )]
    fn the_procedure_commands_take_what_the_design_names_and_refuse_the_rest() {
        assert!(parses(&["procedure", "define", "pr.toml"]));
        assert!(parses(&["procedure", "list"]));
        assert!(parses(&["procedure", "list", "--runs", "--step", "ci"]));
        // `--step` filters runs only.
        assert!(!parses(&["procedure", "list", "--step", "ci"]));
        assert!(parses(&["procedure", "show", "pr", "--version", "2"]));
        assert!(!parses(&["procedure", "show", "pr", "--version", "0"]));
        assert!(parses(&[
            "procedure",
            "start",
            "uwb-1",
            "pr",
            "--evidence",
            "issue=303"
        ]));
        assert!(!parses(&[
            "procedure",
            "start",
            "uwb-1",
            "pr",
            "--evidence",
            "issue"
        ]));
        assert!(!parses(&["procedure", "detach", "uwb-1"]));
        assert!(parses(&["procedure", "gate", "uwb-1", "merge"]));
        // `--evidence` starts a run, so it needs the procedure.
        assert!(parses(&[
            "create",
            "t",
            "--procedure",
            "pr",
            "--evidence",
            "issue=1"
        ]));
        assert!(!parses(&["create", "t", "--evidence", "issue=1"]));
        assert!(parses(&[
            "step", "pass", "uwb-1", "build", "--force", "--report", "-"
        ]));
        assert!(!parses(&[
            "step", "pass", "uwb-1", "build", "--force", "--token", TOKEN
        ]));
        assert!(!parses(&[
            "step",
            "pass",
            "uwb-1",
            "build",
            "--force",
            "--token-fd",
            "3"
        ]));
        // A failure needs its reason, and is never forced.
        assert!(!parses(&["step", "fail", "uwb-1", "ci"]));
        assert!(!parses(&[
            "step", "fail", "uwb-1", "ci", "--reason", "r", "--force"
        ]));
        assert!(parses(&[
            "step", "head", "uwb-1", "--head", "abc", "--force"
        ]));
        assert!(!parses(&["step", "head", "uwb-1"]));
        assert!(!parses(&[
            "step", "retry", "uwb-1", "audit", "--token", TOKEN
        ]));
        assert!(parses(&[
            "decision",
            "raise",
            "uwb-1",
            "--question",
            "-",
            "--option",
            "a"
        ]));
        assert!(parses(&[
            "decision",
            "raise",
            "uwb-1",
            "--question",
            "q",
            "--to",
            "person"
        ]));
        assert!(parses(&[
            "decision",
            "raise",
            "uwb-1",
            "--question",
            "q",
            "--to",
            "mac:orch"
        ]));
        // An agent is named in full: a bare name could be another machine's agent.
        assert!(!parses(&[
            "decision",
            "raise",
            "uwb-1",
            "--question",
            "q",
            "--to",
            "orch"
        ]));
        assert!(parses(&[
            "decision",
            "answer",
            "uwb-1",
            "1",
            "--answer",
            "-",
            "--send-back"
        ]));
        assert!(!parses(&[
            "decision", "answer", "uwb-1", "0", "--answer", "a"
        ]));
    }

    #[test]
    fn a_step_report_reads_its_token_descriptor_and_leaves_muster_token_to_the_command() {
        let step = |args: &[&str], env: &EnvClaim| match with_env(args, env).unwrap().command {
            Command::Step(
                StepCommand::Pass(StepPassArgs { token, .. })
                | StepCommand::Fail(StepFailArgs { token, .. })
                | StepCommand::Head(StepHeadArgs { token, .. }),
            ) => token.token.map(|t| t.expose().to_owned()),
            other => panic!("{other:?}"),
        };
        // Whose claim `MUSTER_TOKEN` is, the command finds out from the run.
        assert_eq!(
            step(&["step", "pass", "uwb-1", "build"], &env_for_uwb_1()),
            None
        );
        #[cfg(unix)]
        for args in [
            &["step", "pass", "uwb-1", "build"][..],
            &["step", "fail", "uwb-1", "ci", "--reason", "r"],
            &["step", "head", "uwb-1", "--head", "abc"],
        ] {
            let fd = pipe_with(&format!("{OTHER}\n")).to_string();
            let mut args = args.to_vec();
            args.extend(["--token-fd", &fd]);
            assert_eq!(
                step(&args, &env_for_uwb_1()),
                Some(OTHER.to_owned()),
                "{args:?}"
            );
        }
    }

    #[test]
    fn values_have_their_wire_spelling() {
        assert!(parses(&["list", "--status", "in_progress"]));
        assert!(!parses(&["list", "--status", "in-progress"]));
        assert!(parses(&["link", "uwb-1", "parent_of", "uwb-2"]));
        assert!(parses(&["note", "uwb-1", "--kind", "report"]));
    }

    #[test]
    fn a_plan_is_of_one_date_or_since_one() {
        let parses_with = |args: &[&str]| parses(&[&["roadmap"], args].concat());
        assert!(parses_with(&["app-3", "--closed", "--at", "2026-12-01"]));
        assert!(parses_with(&["--drift", "--at", "2026-12-01"]));
        assert!(parses_with(&["app-3", "--since", "2026-12-01"]));
        for other in [
            "--at=2026-12-01",
            "--closed",
            "--drift",
            "--markdown",
            "--all",
        ] {
            assert!(!parses_with(&["--since", "2026-12-01", other]), "{other}");
        }
        for other in ["--markdown", "--all"] {
            assert!(!parses_with(&["--at", "2026-12-01", other]), "{other}");
        }
    }

    #[test]
    fn an_edit_gives_criteria_or_clears_them() {
        let clear = ["edit", "uwb-1", "--clear-acceptance"];
        assert!(parses(&clear));
        assert!(!parses(&[&clear[..], &["--acceptance", "a"]].concat()));
    }

    #[test]
    fn ids_leases_and_numbers_are_parsed_at_the_boundary() {
        assert!(!parses(&["show", "uwb-017"]));
        assert!(!parses(&["claim", "uwb-1", "--lease", "0s"]));
        assert!(parses(&["claim", "uwb-1", "--lease", "15m"]));
        assert!(!parses(&["graph", "uwb-1", "--depth", "0"]));
        assert!(parses(&["project", "graph", "uwb", "--hops", "0"]));
        assert!(parses(&[
            "project",
            "graph",
            "uwb",
            "--frontier",
            "on_person"
        ]));
        assert!(!parses(&["project", "graph", "uwb", "--hops", "7"]));
        assert!(!parses(&[
            "project",
            "graph",
            "uwb",
            "--frontier",
            "closed"
        ]));
        assert!(!parses(&["create", "t", "-p", "5"]));
        assert!(!parses(&["ready", "--project", "Bad"]));
        assert!(parses(&["project", "add", "uwb", "--name", "UWB"]));
        assert!(!parses(&["project", "add", "Bad", "--name", "UWB"]));
        assert!(parses(&["project", "map", "uwb"]));
        assert!(!parses(&["project", "map", "1x", "--path"]));
    }

    #[test]
    fn a_lease_outside_one_second_to_a_day_is_refused_even_when_a_duration_parses() {
        // jiff's `SignedDuration` accepts `-5m`; `muster_core::Lease` doesn't.
        for lease in ["-5m", "-1s", "0s", "500ms", "24h1s", "25h", "2d"] {
            assert!(!parses(&["claim", "uwb-1", "--lease", lease]), "{lease}");
            assert!(
                !parses(&["renew", "uwb-1", "--token", TOKEN, "--lease", lease]),
                "{lease}"
            );
        }
        for lease in ["1s", "15m", "24h"] {
            assert!(parses(&["claim", "uwb-1", "--lease", lease]), "{lease}");
        }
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
            &["search", ""],
            &["search", "   "],
            &["close", "uwb-1", "--token", "short"],
        ] {
            assert_eq!(refused(args), ExitCode::BadInput, "{args:?}");
        }
        assert!(parses(&["search", "relay"]));
        assert_eq!(refused(&["--help"]), ExitCode::Ok);
        assert_eq!(refused(&["--version"]), ExitCode::Ok);
    }

    fn env(task: Option<&str>, token: Option<&str>) -> EnvClaim {
        EnvClaim::new(task.map(str::to_owned), token.map(str::to_owned))
    }

    /// The environment `rex-agent` gives a worker spawned from `uwb-1`.
    fn env_for_uwb_1() -> EnvClaim {
        env(Some("uwb-1"), Some(TOKEN))
    }

    fn with_env(args: &[&str], env: &EnvClaim) -> Result<Cli, clap::Error> {
        Cli::parse_with_claim(std::iter::once("muster").chain(args.iter().copied()), env)
    }

    /// The token a `close` or `block` is going to send, and whether it forces.
    fn holder(args: &[&str], env: &EnvClaim) -> (Option<String>, bool) {
        let h = match with_env(args, env).unwrap().command {
            Command::Block(BlockArgs { holder, .. }) | Command::Close(CloseArgs { holder, .. }) => {
                holder
            }
            other => panic!("{other:?}"),
        };
        (h.token.map(|t| t.expose().to_owned()), h.force)
    }

    #[test]
    fn muster_token_fills_a_missing_token_for_muster_task_except_under_force() {
        let e = env_for_uwb_1();
        let block = |id| ["block", id, "--on", "person", "--reason", "r"];
        let forced = [
            "block", "uwb-1", "--force", "--on", "person", "--reason", "r",
        ];
        let explicit = ["close", "uwb-2", "--token", OTHER];
        let some = |t: &str| Some(t.to_owned());
        assert_eq!(holder(&block("uwb-1"), &e), (some(TOKEN), false));
        assert_eq!(holder(&block("uwb-2"), &e), (None, false));
        assert_eq!(holder(&block("uwb-1"), &EnvClaim::default()), (None, false));
        assert_eq!(
            holder(&block("uwb-1"), &env(None, Some(TOKEN))),
            (None, false)
        );
        assert_eq!(
            holder(&block("uwb-1"), &env(Some("uwb-01"), Some(TOKEN))),
            (None, false)
        );
        assert_eq!(holder(&forced, &e), (None, true));
        // An explicit token is sent as given, for any task, and the environment's isn't.
        assert_eq!(holder(&explicit, &e), (some(OTHER), false));
        assert_eq!(
            holder(&["close", "uwb-1", "--token", OTHER], &e),
            (some(OTHER), false)
        );
    }

    #[test]
    fn closing_another_task_as_a_duplicate_sends_no_token() {
        let args = ["close", "uwb-2", "--outcome", "duplicate"];
        assert_eq!(holder(&args, &env_for_uwb_1()), (None, false));
    }

    #[test]
    fn clap_itself_never_reads_muster_token() {
        // Or `--force` would conflict with it, and it would go to every task.
        let cmd = Cli::command();
        for verb in ["block", "close", "renew", "release"] {
            let token = cmd
                .find_subcommand(verb)
                .unwrap()
                .get_arguments()
                .find(|a| a.get_id() == "token")
                .unwrap();
            assert_eq!(token.get_env(), None, "{verb}");
        }
    }

    #[test]
    fn an_empty_muster_token_for_its_task_is_refused_not_sent() {
        for (args, empty) in [
            (&["close", "uwb-1"][..], env(Some("uwb-1"), Some(""))),
            (
                &["block", "uwb-1", "--on", "task", "--reason", "r"],
                env(Some("uwb-1"), Some("")),
            ),
            (&["renew", "uwb-1"], env(Some("uwb-1"), Some(""))),
            (&["release", "uwb-1"], env(Some("uwb-1"), Some(""))),
        ] {
            let e = with_env(args, &empty).unwrap_err();
            assert_eq!(parse_error_exit(&e), ExitCode::BadInput, "{args:?}");
            assert!(
                e.to_string().contains("MUSTER_TOKEN is empty"),
                "{args:?}: {e}"
            );
        }
        // It names no claim on another task, and `--force` and `--token` set it aside.
        let empty = env(Some("uwb-1"), Some(""));
        assert_eq!(holder(&["close", "uwb-2"], &empty), (None, false));
        assert_eq!(holder(&["close", "uwb-1", "--force"], &empty), (None, true));
        assert_eq!(
            holder(&["close", "uwb-1", "--token", OTHER], &empty),
            (Some(OTHER.to_owned()), false)
        );
    }

    #[test]
    fn a_malformed_muster_token_is_refused_without_repeating_it() {
        let secret = format!("{TOKEN}x");
        let e = with_env(&["close", "uwb-1"], &env(Some("uwb-1"), Some(&secret))).unwrap_err();
        assert_eq!(parse_error_exit(&e), ExitCode::BadInput);
        assert!(!e.to_string().contains(&secret), "{e}");
        assert!(e.to_string().contains("isn't a claim token"), "{e}");
    }

    #[test]
    fn a_malformed_token_flag_is_refused_without_repeating_it() {
        // One digit off a real token is nearly the secret itself.
        let near = format!("{}Z", &TOKEN[..63]);
        for args in [
            &["close", "uwb-1", "--token", &near][..],
            &[
                "block", "uwb-1", "--token", &near, "--on", "task", "--reason", "r",
            ],
            &["renew", "uwb-1", "--token", &near],
            &["release", "uwb-1", "--token", &near],
        ] {
            let e = Cli::try_parse_from(std::iter::once("muster").chain(args.iter().copied()))
                .unwrap_err();
            assert_eq!(parse_error_exit(&e), ExitCode::BadInput, "{args:?}");
            let text = e.render().to_string();
            assert!(!text.contains(&near), "{args:?}: {text}");
            assert!(text.contains("--token"), "{args:?}: {text}");
            assert!(text.contains("isn't a claim token"), "{args:?}: {text}");
        }
    }

    #[test]
    fn a_claim_token_in_a_debug_print_is_redacted() {
        let cli = with_env(&["close", "uwb-1"], &env_for_uwb_1()).unwrap();
        let printed = format!("{cli:?}");
        assert!(!printed.contains(TOKEN), "{printed}");
        assert!(printed.contains("ClaimToken(..)"), "{printed}");
    }

    #[test]
    fn renew_and_release_need_a_token_for_their_own_task() {
        let token = |args: &[&str]| match with_env(args, &env_for_uwb_1()).map(|c| c.command) {
            Ok(
                Command::Renew(RenewArgs { token, .. })
                | Command::Release(ReleaseArgs { token, .. }),
            ) => Ok(token.token.map(|t| t.expose().to_owned())),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(parse_error_exit(&e)),
        };
        for verb in ["renew", "release"] {
            assert_eq!(token(&[verb, "uwb-1"]), Ok(Some(TOKEN.to_owned())));
            assert_eq!(token(&[verb, "uwb-2"]), Err(ExitCode::BadInput));
            assert_eq!(
                token(&[verb, "uwb-2", "--token", OTHER]),
                Ok(Some(OTHER.to_owned()))
            );
        }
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
            TOKEN,
            "--outcome",
            "wontfix"
        ]));
        assert!(parses(&["defer", "uwb-1", "--clear"]));
        assert!(!parses(&["defer", "uwb-1"]));
    }

    /// A pipe holding `text`, its write end closed, and its read end handed over as an
    /// inherited descriptor is: owned by nothing in this process, for the parse to close.
    #[cfg(unix)]
    fn pipe_with(text: &str) -> i32 {
        use std::io::Write as _;
        use std::os::fd::IntoRawFd as _;
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(text.as_bytes()).unwrap();
        reader.into_raw_fd()
    }

    /// The token a `renew`, `release`, `close` or `block` is going to send.
    fn sent(args: &[&str], env: &EnvClaim) -> Result<Option<String>, clap::Error> {
        let token = match with_env(args, env)?.command {
            Command::Renew(RenewArgs { token, .. })
            | Command::Release(ReleaseArgs { token, .. }) => token.token,
            Command::Block(BlockArgs { holder, .. }) | Command::Close(CloseArgs { holder, .. }) => {
                holder.token
            }
            other => panic!("{other:?}"),
        };
        Ok(token.map(|t| t.expose().to_owned()))
    }

    fn holder_writes(id: &str) -> [Vec<&str>; 4] {
        [
            vec!["renew", id],
            vec!["release", id],
            vec!["close", id],
            vec!["block", id, "--on", "person", "--reason", "r"],
        ]
    }

    #[cfg(unix)]
    #[test]
    fn token_fd_reads_the_token_from_a_pipe_for_every_holder_write() {
        for args in holder_writes("uwb-1") {
            let fd = pipe_with(&format!("{OTHER}\n")).to_string();
            let mut args = args.clone();
            args.extend(["--token-fd", &fd]);
            assert_eq!(
                sent(&args, &EnvClaim::default()).unwrap(),
                Some(OTHER.to_owned()),
                "{args:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn token_socket_reads_the_token_for_every_holder_write() {
        for args in holder_writes("uwb-1") {
            let (m, caller) = crate::token_fd::tests::socket_caller(&format!("{OTHER}\n"));
            let m = m.to_string();
            let mut args = args.clone();
            args.extend(["--token-socket", &m]);
            assert_eq!(
                sent(&args, &EnvClaim::default()).unwrap(),
                Some(OTHER.to_owned()),
                "{args:?}"
            );
            assert!(caller.join().unwrap(), "{args:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_descriptor_flag_wins_over_muster_token() {
        for args in holder_writes("uwb-1") {
            let fd = pipe_with(OTHER).to_string();
            let mut by_fd = args.clone();
            by_fd.extend(["--token-fd", &fd]);
            assert_eq!(
                sent(&by_fd, &env_for_uwb_1()).unwrap(),
                Some(OTHER.to_owned()),
                "{by_fd:?}"
            );
            let (m, caller) = crate::token_fd::tests::socket_caller(OTHER);
            let m = m.to_string();
            let mut by_socket = args.clone();
            by_socket.extend(["--token-socket", &m]);
            assert_eq!(
                sent(&by_socket, &env_for_uwb_1()).unwrap(),
                Some(OTHER.to_owned()),
                "{by_socket:?}"
            );
            assert!(caller.join().unwrap());
        }
        // And over a `MUSTER_TOKEN` that would be refused: it isn't looked at.
        let fd = pipe_with(OTHER).to_string();
        assert_eq!(
            sent(
                &["close", "uwb-1", "--token-fd", &fd],
                &env(Some("uwb-1"), Some(""))
            )
            .unwrap(),
            Some(OTHER.to_owned())
        );
    }

    #[test]
    fn the_token_flags_exclude_each_other_and_force_excludes_them_all() {
        // Refused by clap before any descriptor is read.
        for (one, two) in [
            (["--token", TOKEN], ["--token-fd", "3"]),
            (["--token", TOKEN], ["--token-socket", "3"]),
            (["--token-fd", "3"], ["--token-socket", "4"]),
        ] {
            for args in holder_writes("uwb-1") {
                let mut args = args.clone();
                args.extend(one);
                args.extend(two);
                let e = with_env(&args, &EnvClaim::default()).unwrap_err();
                assert_eq!(
                    e.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{args:?}"
                );
                assert_eq!(parse_error_exit(&e), ExitCode::BadInput);
            }
        }
        for verb in ["close", "block"] {
            for flag in ["--token-fd", "--token-socket"] {
                let mut args = holder_writes("uwb-1")
                    .into_iter()
                    .find(|a| a[0] == verb)
                    .unwrap();
                args.extend(["--force", flag, "3"]);
                let e = with_env(&args, &EnvClaim::default()).unwrap_err();
                assert_eq!(
                    e.kind(),
                    clap::error::ErrorKind::ArgumentConflict,
                    "{args:?}"
                );
            }
        }
        // `--ready-fd` is gone: `--token-socket` replaced it.
        assert!(!parses(&[
            "renew",
            "uwb-1",
            "--token-fd",
            "3",
            "--ready-fd",
            "4"
        ]));
    }

    #[test]
    fn a_descriptor_that_isnt_a_number_or_is_a_standard_one_is_refused() {
        for flag in ["--token-fd", "--token-socket"] {
            for bad in ["abc", "-1", "", "3.0", "99999999999"] {
                let e = with_env(&["renew", "uwb-1", flag, bad], &EnvClaim::default()).unwrap_err();
                assert_eq!(parse_error_exit(&e), ExitCode::BadInput, "{flag} {bad:?}");
            }
            // 0, 1 and 2 are the command's own streams: refused, never read, never closed.
            for (fd, name) in [("0", "input"), ("1", "output"), ("2", "error")] {
                for args in holder_writes("uwb-1") {
                    let mut args = args.clone();
                    args.extend([flag, fd]);
                    let e = with_env(&args, &env_for_uwb_1()).unwrap_err();
                    assert_eq!(parse_error_exit(&e), ExitCode::BadInput, "{args:?}");
                    let text = e.to_string();
                    assert!(text.contains(flag), "{text}");
                    assert!(text.contains(&format!("standard {name}")), "{text}");
                    // No fall back to the environment's token.
                    assert!(!text.contains(TOKEN), "{text}");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_or_over_long_or_malformed_pipe_is_refused_without_a_fallback() {
        let long = "a".repeat(crate::token_fd::MAX_LEN + 1);
        for (text, says) in [
            ("", "gave no token"),
            ("\n", "gave no token"),
            (long.as_str(), "bytes before a newline"),
            ("abc\n", "isn't a claim token"),
        ] {
            for args in holder_writes("uwb-1") {
                let fd = pipe_with(text).to_string();
                let mut args = args.clone();
                args.extend(["--token-fd", &fd]);
                // `MUSTER_TOKEN` is this task's, and isn't used instead.
                let e = with_env(&args, &env_for_uwb_1()).unwrap_err();
                assert_eq!(parse_error_exit(&e), ExitCode::BadInput, "{args:?}");
                let msg = e.to_string();
                assert!(msg.contains("--token-fd") && msg.contains(says), "{msg}");
                assert!(!msg.contains(TOKEN), "{msg}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_caller_that_writes_no_token_is_refused_without_a_fallback() {
        for (text, says) in [("", "gave no token"), ("abc\n", "isn't a claim token")] {
            let (m, caller) = crate::token_fd::tests::socket_caller(text);
            let m = m.to_string();
            let e =
                with_env(&["renew", "uwb-1", "--token-socket", &m], &env_for_uwb_1()).unwrap_err();
            assert!(caller.join().unwrap());
            assert_eq!(parse_error_exit(&e), ExitCode::BadInput);
            let msg = e.to_string();
            assert!(
                msg.contains("--token-socket") && msg.contains(says),
                "{msg}"
            );
            assert!(!msg.contains(TOKEN), "{msg}");
        }
    }

    /// Every command that takes a descriptor flag is one that never uses the helper.
    #[test]
    fn a_token_by_descriptor_is_seen_on_every_command_that_takes_one() {
        fn taking(command: &clap::Command, path: &str, found: &mut Vec<String>) {
            for sub in command.get_subcommands() {
                let path = format!("{path} {}", sub.get_name());
                for id in ["token_fd", "token_socket"] {
                    if sub.get_arguments().any(|a| a.get_id() == id) {
                        found.push(format!("{path} --{}", id.replace('_', "-")));
                    }
                }
                taking(sub, &path, found);
            }
        }
        let mut takers = Vec::new();
        taking(&Cli::command(), "muster", &mut takers);
        let more = |path: &str| match path {
            "muster block" => "uwb-1 --on person --reason r",
            "muster step pass" => "uwb-1 build",
            "muster step fail" => "uwb-1 build --reason r",
            "muster step head" => "uwb-1 --head 0123456789012345678901234567890123456789",
            _ => "uwb-1",
        };
        for taker in &takers {
            let (path, flag) = taker.rsplit_once(' ').unwrap();
            let line = format!("{path} {}", more(path));
            let by_descriptor = |line: &str| {
                Cli::try_parse_from(line.split(' '))
                    .unwrap_or_else(|e| panic!("{line}: {e}"))
                    .token_by_descriptor()
            };
            assert!(by_descriptor(&format!("{line} {flag} 3")), "{taker}");
            assert!(!by_descriptor(&line), "{line}");
        }
        assert!(takers.len() >= 15, "{takers:?}");
    }

    #[test]
    fn clap_itself_never_reads_the_descriptor_flags_from_the_environment() {
        let cmd = Cli::command();
        for verb in ["block", "close", "renew", "release"] {
            for id in ["token_fd", "token_socket"] {
                let arg = cmd
                    .find_subcommand(verb)
                    .unwrap()
                    .get_arguments()
                    .find(|a| a.get_id() == id)
                    .unwrap();
                assert_eq!(arg.get_env(), None, "{verb} {id}");
            }
        }
    }
}
