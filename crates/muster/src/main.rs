//! `muster`: the CLI (docs/cli-and-api.md). This declares the whole command surface;
//! Phase 1 implements it against `musterd`.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Muster: a shared task queue for coding agents.
#[derive(Debug, Parser)]
#[command(name = "muster", version)]
struct Cli {
    /// Print one JSON document on stdout, and problem details on stderr.
    #[arg(long, global = true)]
    json: bool,
    /// The project; otherwise the current repo's mapping, then `MUSTER_PROJECT`.
    #[arg(long, global = true, env = "MUSTER_PROJECT")]
    project: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Ready tasks, by priority then age.
    Ready(ReadyArgs),
    /// One task with its links, claim, notes and history.
    Show {
        /// The task, such as `uwb-17`.
        id: String,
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
    },
    /// What blocks a task and what it blocks, as a tree.
    Graph {
        /// The task.
        id: String,
        /// How many hops.
        #[arg(long, default_value_t = 3)]
        depth: u32,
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
        id: Option<String>,
        /// The lease, such as `15m`.
        #[arg(long)]
        lease: Option<String>,
    },
    /// Extend a lease.
    Renew(TokenArgs),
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
        id: String,
        /// The claim token, needed while the task is claimed.
        #[arg(long, env = "MUSTER_TOKEN")]
        token: Option<String>,
        /// How it ends.
        #[arg(long, value_enum, default_value_t = OutcomeArg::Done)]
        outcome: OutcomeArg,
        /// The report; `-` reads it from stdin.
        #[arg(long)]
        report: Option<String>,
    },
    /// Block a task on something Muster can't see.
    Block {
        /// The task.
        id: String,
        /// The claim token, needed while the task is claimed.
        #[arg(long, env = "MUSTER_TOKEN")]
        token: Option<String>,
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
        id: String,
    },
    /// Reopen a closed task.
    Reopen {
        /// The task.
        id: String,
        /// Why; kept as a note.
        #[arg(long)]
        why: String,
    },
    /// Hide a task from ready until a date.
    Defer {
        /// The task.
        id: String,
        /// Until when (RFC 3339 or a date).
        #[arg(long)]
        until: String,
    },
    /// Attach a note; the body is read from stdin.
    Note {
        /// The task.
        id: String,
        /// What it records.
        #[arg(long, value_enum, default_value_t = NoteKindArg::Progress)]
        kind: NoteKindArg,
    },
    /// Subscribe a `rex-agent` address to task changes.
    Watch {
        /// The address to tell, such as `mac:alancruz-ad`.
        #[arg(long)]
        notify: String,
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
    #[arg(long, default_value_t = 20)]
    limit: u32,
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
    #[arg(short = 'p', long, default_value_t = 2)]
    priority: u8,
    /// Labels.
    #[arg(long)]
    label: Vec<String>,
    /// Tasks the new one blocks.
    #[arg(long)]
    blocks: Vec<String>,
    /// The parent epic.
    #[arg(long)]
    parent: Option<String>,
}

#[derive(Debug, Args)]
struct EditArgs {
    /// The task.
    id: String,
    /// A new title.
    #[arg(long)]
    title: Option<String>,
    /// A new brief; `-` reads it from stdin.
    #[arg(long)]
    body: Option<String>,
    /// A new priority.
    #[arg(short = 'p', long)]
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
    from: String,
    /// The edge's kind.
    #[arg(value_enum)]
    kind: LinkKindArg,
    /// The edge's end.
    to: String,
}

#[derive(Debug, Args)]
struct TokenArgs {
    /// The task.
    id: String,
    /// The claim token.
    #[arg(long, env = "MUSTER_TOKEN")]
    token: String,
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
    /// Map the current repository (its origin remote) to a project.
    Map {
        /// The project's key.
        key: String,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum StatusArg {
    Open,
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
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum LinkKindArg {
    Blocks,
    ParentOf,
    RelatesTo,
    Duplicates,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ImportFormat {
    Muster,
    Beads,
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    eprintln!(
        "muster: {:?} isn't built yet; see docs/roadmap.md",
        cli.command
    );
    std::process::ExitCode::from(muster_core::ExitCode::BadInput.code())
}
