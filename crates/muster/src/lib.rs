//! The `muster` CLI: a thin client of `musterd`'s `/v1` API (docs/cli-and-api.md).
//!
//! The binary is `main.rs` and nothing else; everything is here so the command tasks
//! and their tests can call it.
//!
//! - [`cli`] declares every command and flag, and fills the claim token from the
//!   environment's claim.
//! - [`config`] reads `config.toml`, the token file and the environment.
//! - [`client`] is the blocking HTTP client: timeouts, retries with idempotency keys,
//!   problems as errors.
//! - [`commands`] has one module per command, and the dispatch to them.
//! - [`error`] is the one error type, and the one place it becomes an exit code.
//!
//! The CLI is synchronous and owns no runtime: it starts in under 20 ms (N9).

pub mod cli;
pub mod client;
pub mod commands;
pub mod config;
pub mod error;

use std::ffi::OsString;
use std::io::Write as _;

use muster_api::Problem;
use muster_core::ExitCode;

use crate::cli::{Cli, parse_error_exit};
use crate::commands::Output;
use crate::config::Environment;

/// Runs `muster` with `args` (the program's name first) in `env`, prints what the
/// command printed or what went wrong, and returns the exit code.
///
/// Errors go to stderr: the problem object on one line with `--json`, else
/// `muster: <detail>`. A command line clap refuses is printed by clap, as a problem
/// object when `--json` is among the arguments.
pub fn run(
    args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    env: &Environment,
) -> ExitCode {
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let output = |json: bool| if json { Output::Json } else { Output::Human };
    let cli = match Cli::parse_with_claim(args.iter().cloned(), &env.claim) {
        Ok(cli) => cli,
        Err(e) => return refuse(&e, output(args.iter().any(|a| a == "--json"))),
    };
    match commands::run(&cli, env) {
        Ok(()) => ExitCode::Ok,
        Err(e) => {
            let problem = e.problem();
            print_problem(&problem, output(cli.globals.json));
            problem.code()
        }
    }
}

/// Reports a command line clap stopped at, and the exit code it ends in.
fn refuse(e: &clap::Error, output: Output) -> ExitCode {
    let code = parse_error_exit(e);
    let problem = (output == Output::Json && code != ExitCode::Ok)
        .then(|| {
            // clap's text is `error: <what>`, a blank line, then usage.
            let text = e.render().to_string();
            let what = text.lines().next().unwrap_or_default();
            let what = what.strip_prefix("error: ").unwrap_or(what);
            Problem::new(code, what).ok()
        })
        .flatten();
    match problem {
        Some(p) => print_problem(&p, Output::Json),
        // clap prints help and version on stdout and refusals on stderr.
        None => {
            let _ = e.print();
        }
    }
    code
}

/// Prints a problem on stderr: the object on one line, or `muster: <detail>`.
fn print_problem(problem: &Problem, output: Output) {
    let mut stderr = std::io::stderr().lock();
    // Nothing to do if stderr itself is gone.
    let _ = match output {
        Output::Json => serde_json::to_writer(&mut stderr, problem)
            .map_err(std::io::Error::from)
            .and_then(|()| writeln!(stderr)),
        Output::Human => writeln!(stderr, "muster: {}", problem.detail()),
    };
}
