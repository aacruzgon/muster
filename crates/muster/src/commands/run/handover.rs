//! What `muster run` does when the server refuses its own CLI's version, as it does once a
//! deploy raises the minimum while a long run is going: `musterd` then refuses every request
//! this process makes, so it makes them through the `muster` now installed where its own
//! program was, which the deploy replaced. The claim's token goes in that program's
//! environment, as it does in the command's, and a report on its standard input.

use core::sync::atomic::{AtomicBool, Ordering};
use std::io::{self, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use muster_api::{ClaimResponse, Problem};
use muster_core::ExitCode;

use super::{LAUNCHER, say};
use crate::commands::Context;
use crate::error::CliError;

/// The installed `muster`, and whether this run has had to turn to it.
pub(super) struct Handover {
    /// Where this process's program was when it started, which is where a deploy puts the
    /// new one. None, and there is nothing to turn to.
    program: Option<PathBuf>,
    run_id: String,
    refused: AtomicBool,
}

/// Why the installed `muster` didn't do what was asked, when it gave no problem of its own.
#[derive(Debug, thiserror::Error)]
enum HandoverError {
    #[error("can't run {}", program.display())]
    Start {
        program: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{} failed: {said}", program.display())]
    Failed { program: PathBuf, said: String },
}

impl Handover {
    pub(super) fn new(run_id: &str) -> Self {
        Self {
            // Asked now: once the file is replaced, the system no longer names it.
            program: std::env::current_exe().ok(),
            run_id: run_id.to_owned(),
            refused: AtomicBool::new(false),
        }
    }

    /// Makes one of the run's requests: `own`, with this process's client, or once the
    /// server has refused this CLI's version, `theirs`, which asks the installed `muster`.
    pub(super) fn request<T>(
        &self,
        own: impl FnOnce() -> Result<T, CliError>,
        theirs: impl FnOnce(&Self) -> Result<T, CliError>,
    ) -> Result<T, CliError> {
        if !self.refused.load(Ordering::Relaxed) {
            match own() {
                Err(e) if e.exit_code() == ExitCode::VersionMismatch => {
                    let Some(program) = &self.program else {
                        return Err(e);
                    };
                    self.refused.store(true, Ordering::Relaxed);
                    say(format_args!(
                        "{}; asking {} instead",
                        e.problem().detail(),
                        program.display()
                    ));
                }
                other => return other,
            }
        }
        theirs(self)
    }

    /// Runs the installed `muster` as this run's agent, holding its claim, with `arguments`
    /// and `input` on its standard input: what it wrote on its standard output, or the
    /// problem it ended with.
    pub(super) fn muster(
        &self,
        ctx: &Context,
        claimed: &ClaimResponse,
        arguments: &[&str],
        input: &str,
    ) -> Result<Vec<u8>, CliError> {
        let program = self.program.clone().unwrap_or_else(|| "muster".into());
        let start = |source| {
            CliError::command(
                ExitCode::Internal,
                HandoverError::Start {
                    program: program.clone(),
                    source,
                },
            )
        };
        let mut command = Command::new(&program);
        // `--json`, so that what it fails with comes back as the problem it was.
        command
            .args(["--json", "--agent", ctx.agent().name()])
            .args(arguments)
            .env("MUSTER_TASK", claimed.task.to_string())
            .env("MUSTER_TOKEN", claimed.token.expose())
            // As for the command `muster run` starts: one claim token, this run's.
            .env_remove("MUSTER_TOKEN_FD")
            .env("MUSTER_LAUNCHER", LAUNCHER)
            .env("MUSTER_RUN", &self.run_id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Out of the terminal's group: a Ctrl-C meant for the command, or for this
            // process, which drops it, doesn't end the write that records the exit.
            .process_group(0);
        let mut child = command.spawn().map_err(start)?;
        if let Some(mut stdin) = child.stdin.take() {
            // A child that stops reading says why, or its exit status does.
            let _ = stdin.write_all(input.as_bytes());
        }
        let out = child.wait_with_output().map_err(start)?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.trim();
        if let Some(problem) = said
            .lines()
            .next_back()
            .and_then(|line| serde_json::from_str::<Problem>(line).ok())
        {
            return Err(crate::client::ClientError::Server(problem).into());
        }
        Err(CliError::command(
            ExitCode::Internal,
            HandoverError::Failed {
                program,
                said: if said.is_empty() {
                    out.status.to_string()
                } else {
                    said.to_owned()
                },
            },
        ))
    }
}
