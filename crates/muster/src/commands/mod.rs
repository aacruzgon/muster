//! The commands: one module per command, each holding its `run`.
//!
//! This file declares them all and routes to them, so the tasks that build the commands
//! (docs/roadmap.md: C2, C3, and the later tasks that own `watch`, `inbox`, `push`,
//! `export` and `doctor`) each edit only their own module, and [`shared`] for code several of them
//! use. A command gets the [`Context`]: the
//! client, who is acting, how to print ([`Output`]) and the project's sources. Its arguments are the
//! ones [`crate::cli`] declares.

use muster_core::{AgentId, ProjectKey};

use crate::cli::{Cli, Command, Globals};
use crate::client::Client;
use crate::config::{EnvClaim, Environment, ServerUrl, Settings, agent_id, resolve_project};
use crate::error::CliError;

pub mod agents;
pub mod block;
pub mod claim;
pub mod close;
pub mod create;
pub mod decision;
pub mod defer;
pub mod doctor;
pub mod edit;
pub mod export;
pub mod graph;
pub mod host;
pub mod import;
pub mod inbox;
pub mod link;
pub mod list;
pub mod note;
pub mod procedure;
pub mod project;
pub mod push;
pub mod ready;
pub mod release;
pub mod renew;
pub mod reopen;
pub mod report;
pub mod roadmap;
pub mod run;
pub mod schema;
pub mod search;
pub mod shared;
pub mod show;
pub mod status;
pub mod step;
pub mod unblock;
pub mod unlink;
pub mod watch;

/// How a command prints its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// For a person: lines of text.
    Human,
    /// `--json`: one JSON document on stdout, one line.
    Json,
}

/// What a command that talks to `musterd` is given.
#[derive(Debug)]
pub struct Context {
    /// The client of `musterd`, acting as [`Context::agent`].
    pub client: Client,
    /// How the answer is printed: `--json` makes it one JSON document on stdout.
    pub output: Output,
    server: ServerUrl,
    project: Option<ProjectKey>,
    environment: Environment,
}

impl Context {
    /// Reads the settings and builds the client. Nothing is sent yet, so a command
    /// that fails on its own arguments never waits for the network.
    ///
    /// # Errors
    /// When `config.toml` or the token file can't be used ([`crate::config`]).
    pub fn load(globals: &Globals, environment: &Environment) -> Result<Self, CliError> {
        let settings = Settings::load(environment)?;
        let name = globals.agent.as_deref().or(environment.agent.as_deref());
        let identity =
            agent_id(settings.machine, name).map_err(crate::config::ConfigError::BadAgent)?;
        let kind = crate::config::agent_kind(&identity, environment)?;
        let launch = crate::config::Launch::from_env(environment)?;
        let helper = environment.helper_mode(settings.helper)?;
        #[cfg(unix)]
        let helper = crate::helper::Relay::to(&settings.server, helper, environment);
        #[cfg(not(unix))]
        let _ = helper;
        let client = Client::new(settings.server.clone(), settings.token, identity, kind)
            .with_launch(launch);
        #[cfg(unix)]
        let client = client.with_helper(helper);
        Ok(Self {
            server: settings.server,
            client,
            output: if globals.json {
                Output::Json
            } else {
                Output::Human
            },
            project: globals.project.clone(),
            environment: environment.clone(),
        })
    }

    /// The home directory, from the environment this invocation was given.
    pub fn home(&self) -> Option<&std::path::Path> {
        self.environment.home.as_deref()
    }

    /// The directory of what the CLI keeps between runs, from the environment this
    /// invocation was given; none, and nothing is cached.
    pub fn cache_dir(&self) -> Option<std::path::PathBuf> {
        self.environment.cache_dir()
    }

    /// `MUSTER_TASK` and `MUSTER_TOKEN`, as this invocation was given them.
    pub const fn env_claim(&self) -> &EnvClaim {
        &self.environment.claim
    }

    /// The agent this invocation acts as: `<machine>:<name>`.
    pub const fn agent(&self) -> &AgentId {
        self.client.agent()
    }

    /// The server the client talks to, as `config.toml` names it: what keys anything
    /// the CLI keeps between runs, such as the project cache.
    pub const fn server(&self) -> &ServerUrl {
        &self.server
    }

    /// The project, in the documented order: `--project`, then the current repo's
    /// mapping, then `MUSTER_PROJECT`. A command that needs a project and finds none
    /// fails; it never guesses.
    ///
    /// `mapped` is the repo-mapping step: it looks the current repository up (by its
    /// `origin` remote, then its path on this machine) and is called only when
    /// `--project` is absent.
    ///
    /// # Errors
    /// When no source names a project, one that is present isn't a project key, or
    /// `mapped` fails.
    pub fn project(
        &self,
        mapped: impl FnOnce() -> Result<Option<ProjectKey>, CliError>,
    ) -> Result<ProjectKey, CliError> {
        resolve_project(self.project.as_ref(), mapped, &self.environment)
    }
}

/// Runs the command `cli` names.
///
/// # Errors
/// What the command fails with.
pub fn run(cli: &Cli, environment: &Environment) -> Result<(), CliError> {
    // Each arm loads the settings itself: `schema` is answered from this binary alone,
    // so it needs none.
    let ctx = || {
        let ctx = Context::load(&cli.globals, environment)?;
        #[cfg(unix)]
        if cli.token_by_descriptor() {
            // The caller keeps the claim token from its user's other processes, any of which
            // could stand where the helper does.
            return Ok(Context {
                client: ctx.client.with_helper(None),
                ..ctx
            });
        }
        Ok::<_, CliError>(ctx)
    };
    match &cli.command {
        Command::Ready(a) => ready::run(&ctx()?, a),
        Command::Show(a) => show::run(&ctx()?, a),
        Command::List(a) => list::run(&ctx()?, a),
        Command::Search(a) => search::run(&ctx()?, a),
        Command::Graph(a) => graph::run(&ctx()?, a),
        Command::Roadmap(a) => roadmap::run(&ctx()?, a),
        Command::Create(a) => create::run(&ctx()?, a),
        Command::Edit(a) => edit::run(&ctx()?, a),
        Command::Link(a) => link::run(&ctx()?, a),
        Command::Unlink(a) => unlink::run(&ctx()?, a),
        Command::Claim(a) => claim::run(&ctx()?, a),
        Command::Run(a) => {
            // `muster run` reads a busy task history again by itself, five times.
            let mut ctx = ctx()?;
            ctx.client = ctx.client.with_busy_retries(0);
            run::run(ctx, a)
        }
        Command::Renew(a) => renew::run(&ctx()?, a),
        Command::Release(a) => release::run(&ctx()?, a),
        Command::Close(a) => close::run(&ctx()?, a),
        Command::Block(a) => block::run(&ctx()?, a),
        Command::Unblock(a) => unblock::run(&ctx()?, a),
        Command::Reopen(a) => reopen::run(&ctx()?, a),
        Command::Defer(a) => defer::run(&ctx()?, a),
        Command::Note(a) => note::run(&ctx()?, a),
        Command::Watch(a) => watch::run(&ctx()?, a),
        Command::Inbox(a) => inbox::run(&ctx()?, a),
        Command::Push(a) => push::run(&ctx()?, a),
        Command::Agents(a) => agents::run(&ctx()?, a),
        Command::Host(a) => host::run(
            &Context::load(&cli.globals, &host::environment(&cli.command, environment))?,
            a,
        ),
        Command::Procedure(a) => procedure::run(&ctx()?, a),
        Command::Step(a) => step::run(&ctx()?, a),
        Command::Decision(a) => decision::run(&ctx()?, a),
        Command::Report(a) => report::run(ctx()?, a),
        Command::Project(a) => project::run(&ctx()?, a),
        Command::Import(a) => import::run(&ctx()?, a),
        Command::Export(a) => export::run(&ctx()?, a),
        Command::Status => status::run(&ctx()?),
        Command::Doctor => doctor::run(&ctx()?),
        Command::Schema(a) => schema::run(a),
        #[cfg(unix)]
        Command::Helper(a) => crate::helper::run(environment, a),
        #[cfg(not(unix))]
        Command::Helper(_) => Err(CliError::NotBuilt { command: "helper" }),
    }
}
