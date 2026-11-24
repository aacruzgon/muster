//! The CLI's one error type, and the one place it becomes an exit code and a problem
//! object (docs/development/rust-style.md, rule 14; docs/cli-and-api.md, "Output and
//! exit codes").

use core::error::Error;
use core::fmt::Write as _;

use muster_api::Problem;
use muster_core::ExitCode;

use crate::client::ClientError;
use crate::config::ConfigError;

/// Anything that ends a command in a non-zero exit code.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// The settings can't be read or are refused.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The request failed, or the server refused it.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The command is declared but its task hasn't landed (docs/roadmap.md).
    #[error("{command} isn't built yet; see docs/roadmap.md")]
    NotBuilt {
        /// The command.
        command: &'static str,
    },
    /// A command's own failure, with the exit code it ends in. Commands use
    /// [`CliError::command`] to wrap their own error types.
    #[error("the command failed")]
    Command {
        /// The exit code.
        code: ExitCode,
        /// What went wrong.
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

impl CliError {
    /// A command's own error, ending in `code`.
    ///
    /// `code` is never [`ExitCode::Ok`]: an error that ends in 0 is a bug, so it is
    /// reported as an internal error instead.
    pub fn command(code: ExitCode, source: impl Error + Send + Sync + 'static) -> Self {
        let code = if code == ExitCode::Ok {
            ExitCode::Internal
        } else {
            code
        };
        Self::Command {
            code,
            source: Box::new(source),
        }
    }

    /// The error as the problem object the CLI prints: the server's own, as it sent
    /// it, or one made from what went wrong here.
    ///
    /// # Panics
    /// Never: a local error's exit code is never 0, the one code that has no problem.
    pub fn problem(&self) -> Problem {
        if let Self::Client(ClientError::Server(p)) = self {
            return p.clone();
        }
        let code = self.local_code();
        let mut detail = String::new();
        // The chain, outermost first, so a source's text follows the error's.
        let mut cause: Option<&dyn Error> = match self {
            Self::Command { source, .. } => Some(&**source),
            _ => Some(self),
        };
        while let Some(e) = cause {
            if !detail.is_empty() {
                detail.push_str(": ");
            }
            let _ = write!(detail, "{e}");
            cause = e.source();
        }
        // Not `Ok`: `local_code` never answers it, and `Problem::new` refuses it.
        Problem::new(code, detail).unwrap_or_else(|_| {
            Problem::new(ExitCode::Internal, "an error ended in exit code 0")
                .expect("exit code 9 is a problem")
        })
    }

    /// The exit code the process ends in.
    pub fn exit_code(&self) -> ExitCode {
        self.problem().code()
    }

    fn local_code(&self) -> ExitCode {
        match self {
            Self::Config(e) => e.exit_code(),
            Self::Client(e) => e.exit_code(),
            Self::NotBuilt { .. } => ExitCode::BadInput,
            Self::Command { code, .. } => *code,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("disk on fire")]
    struct Outer(#[source] Inner);

    #[derive(Debug, thiserror::Error)]
    #[error("no water")]
    struct Inner;

    #[test]
    fn a_commands_own_error_keeps_its_code_and_its_whole_chain() {
        let e = CliError::command(ExitCode::BadInput, Outer(Inner));
        let p = e.problem();
        assert_eq!(p.code(), ExitCode::BadInput);
        assert_eq!(p.detail(), "disk on fire: no water");
        assert_eq!(e.exit_code(), ExitCode::BadInput);
    }

    #[test]
    fn an_error_that_would_end_in_exit_code_0_ends_in_9() {
        let e = CliError::command(ExitCode::Ok, Inner);
        assert_eq!(e.exit_code(), ExitCode::Internal);
    }

    #[test]
    fn a_command_that_isnt_built_is_refused_as_bad_input() {
        let e = CliError::NotBuilt { command: "ready" };
        assert_eq!(e.exit_code(), ExitCode::BadInput);
        assert_eq!(
            e.problem().detail(),
            "ready isn't built yet; see docs/roadmap.md"
        );
    }
}
