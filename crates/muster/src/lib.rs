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
//! - `helper` is the process that keeps a connection to the server open between commands, and
//!   the CLI's side of it.
//! - [`error`] is the one error type, and the one place it becomes an exit code.
//!
//! The CLI is synchronous and owns no runtime: it starts in under 20 ms (N9).

pub mod cli;
pub mod client;
pub mod commands;
pub mod config;
pub mod error;
#[cfg(unix)]
mod helper;
mod token_fd;

use std::ffi::OsString;

use muster_api::Problem;
use muster_core::ExitCode;

use crate::cli::{Cli, parse_error_exit};
use crate::commands::Output;
use crate::commands::shared::format::under;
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
        .then(|| Problem::new(code, refusal(&e.render().to_string())).ok())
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

/// What clap's refusal says, on one line. Its text is `error: <what>`, the lines that
/// go with it (the arguments that are missing), a blank line, then tips and usage.
fn refusal(text: &str) -> String {
    let what: Vec<&str> = text
        .lines()
        .take_while(|line| !line.trim().is_empty())
        .map(str::trim)
        .collect();
    let what = what.join(" ");
    what.strip_prefix("error: ").unwrap_or(&what).to_owned()
}

/// Prints a problem on stderr: the object on one line, or `muster: <detail>` with what a
/// terminal would act on written out and its later lines indented, since a detail may repeat what
/// somebody wrote.
fn print_problem(problem: &Problem, output: Output) {
    // Nothing to do if stderr itself is gone.
    let _ = write_problem(&mut std::io::stderr().lock(), problem, output);
}

fn write_problem(
    out: &mut dyn std::io::Write,
    problem: &Problem,
    output: Output,
) -> std::io::Result<()> {
    match output {
        Output::Json => {
            serde_json::to_writer(&mut *out, problem)?;
            writeln!(out)
        }
        Output::Human => writeln!(out, "muster: {}", under(problem.detail(), "        ")),
    }
}

#[cfg(test)]
mod tests {
    use muster_api::Problem;
    use muster_core::ExitCode;

    use super::{Output, refusal, write_problem};

    /// A problem may repeat what an agent wrote. `--json` gives it as it is, for a program.
    #[test]
    fn hidden_characters_in_a_problem_are_written_out() {
        let detail = "no task \u{1b}[2Ja\u{202e}b\u{9b}c\n\tnext";
        let problem = Problem::new(ExitCode::NotFound, detail).unwrap();
        let printed = |output| {
            let mut out = Vec::new();
            write_problem(&mut out, &problem, output).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            printed(Output::Human),
            "muster: no task \\u{1b}[2Ja\\u{202e}b\\u{9b}c\n        \tnext\n"
        );
        let json: serde_json::Value = serde_json::from_str(&printed(Output::Json)).unwrap();
        assert_eq!(json["detail"], detail);
    }

    #[test]
    fn a_refusal_keeps_what_clap_says_is_missing_and_drops_the_usage() {
        let text = "error: the following required arguments were not provided:\n  <ID>\n\n\
                    Usage: muster show <ID>\n\nFor more information, try '--help'.\n";
        assert_eq!(
            refusal(text),
            "the following required arguments were not provided: <ID>"
        );
        let text = "error: unexpected argument '--frob' found\n\n  tip: a similar argument \
                    exists: '--json'\n\nUsage: muster --json <COMMAND>\n";
        assert_eq!(refusal(text), "unexpected argument '--frob' found");
    }
}
