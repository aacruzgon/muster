//! Why an admin command failed, and the exit code it ends in (docs/cli-and-api.md, "Output
//! and exit codes"). The codes mean what they mean for `muster`: 1 bad input or a refused
//! rule, 5 busy, 6 something that must be running can't be reached, 9 records that don't add
//! up.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

use muster_core::ExitCode;
use muster_store::StoreError;
use muster_store::migrate::MigrateError;

use crate::PasswordFileError;
use crate::admin::archive::ArchiveIdsError;
use crate::admin::migrate::Earlier;
use crate::admin::socket::SocketError;
use crate::admin::sql::SqlError;
use crate::admin::surreal_cli::SurrealCliError;
use crate::admin::verify::VerifyError;
use crate::config::ConfigError;

/// An admin command's failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum AdminError {
    /// `musterd.toml` can't be used.
    #[error("reading the configuration")]
    Config(#[from] ConfigError),
    /// A password file can't be used.
    #[error(transparent)]
    Password(#[from] PasswordFileError),
    /// The admin socket can't be used, or what it answered.
    #[error(transparent)]
    Socket(#[from] SocketError),
    /// `musterd`, asked over its socket, refused or failed.
    #[error("musterd refused: {message}")]
    Refused {
        /// The exit code it gave.
        code: ExitCode,
        /// Why.
        message: String,
    },
    /// A request to SurrealDB's HTTP API failed.
    #[error(transparent)]
    Sql(#[from] SqlError),
    /// The `surreal` command failed.
    #[error(transparent)]
    Surreal(#[from] SurrealCliError),
    /// A store call failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The clock is behind the change feed, so nothing may be written (ADR 0004).
    #[error("the clock is behind the change feed; writes are refused until it passes it")]
    ClockBehind,
    /// There is no `$HOME` to put the pre-migration export under.
    #[error("HOME isn't set, so there is nowhere to write the export")]
    NoHome,
    /// The handlers of the signals that stop `restore-test` can't be set up.
    #[error("can't listen for stop signals")]
    Signals(#[source] io::Error),
    /// `restore-test` was stopped, and has stopped its throwaway server.
    #[error("stopped by {signal}")]
    Stopped {
        /// The signal, such as `SIGTERM`.
        signal: &'static str,
    },
    /// The export `restore-test` was given can't be read.
    #[error("can't read the export {}", .path.display())]
    Export {
        /// The file.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// The directory for the export can't be made, or the export put in it.
    #[error("can't write the export at {}", .path.display())]
    ExportFile {
        /// The file or directory.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// Old pre-migration exports couldn't be listed or removed; no new export is begun.
    #[error("can't prune pre-migration exports at {}", .path.display())]
    PruneExports {
        /// The directory or old export.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// The schema version can't be read. No export was taken and nothing was changed.
    #[error("can't read the database's schema version; nothing was exported or changed")]
    SchemaVersion(#[source] MigrateError),
    /// A migration run stopped.
    #[error("the migration failed; {}", to_restore(.export, .earlier))]
    Migrate {
        /// The export this run took.
        export: PathBuf,
        /// The earlier exports to go back to, if this run was a rerun.
        earlier: Box<Earlier>,
        /// Why the runner stopped.
        #[source]
        source: MigrateError,
    },
    /// The database can't be checked.
    #[error(transparent)]
    Verify(#[from] VerifyError),
    /// The database failed its checks, which have been printed.
    #[error("verify found {findings} problem(s)")]
    ChecksFailed {
        /// How many checks failed.
        findings: usize,
    },
    /// The file of event ids for `archive-events delete` can't be read, or isn't a JSON array
    /// of event ids.
    #[error(transparent)]
    ArchiveIds(#[from] ArchiveIdsError),
    /// The command's output couldn't be written.
    #[error("can't write the output")]
    Output(#[source] io::Error),
}

impl AdminError {
    /// The exit code the command ends in.
    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::Socket(e) => e.exit_code(),
            Self::Refused { code, .. } => *code,
            Self::Sql(e) => e.exit_code(),
            Self::Store(e) => e.exit_code(),
            Self::ClockBehind => ExitCode::Busy,
            Self::Migrate { source, .. } | Self::SchemaVersion(source) => match source {
                MigrateError::Unavailable(_) => ExitCode::Unreachable,
                _ => ExitCode::BadInput,
            },
            Self::Verify(e) => e.exit_code(),
            Self::ChecksFailed { .. } | Self::Output(_) => ExitCode::Internal,
            Self::Config(_)
            | Self::Password(_)
            | Self::Surreal(_)
            | Self::Signals(_)
            | Self::Stopped { .. }
            | Self::NoHome
            | Self::Export { .. }
            | Self::ExportFile { .. }
            | Self::PruneExports { .. }
            | Self::ArchiveIds(_) => ExitCode::BadInput,
        }
    }
}

/// Which export undoes a failed migration.
fn to_restore(export: &Path, earlier: &Earlier) -> String {
    let export = export.display();
    let mut text = match &earlier.first {
        None => format!("the export taken before it is at {export}"),
        Some(first) => format!(
            "this run's own export is at {export}, and the one from before the first attempt is at \
             {}: restore that one, unless `musterd` ran after it was taken; then restore the \
             first export taken since",
            first.display()
        ),
    };
    if let Some(before) = &earlier.before_restore {
        // Writing into a `String` doesn't fail.
        write!(
            text,
            " (an attempt from before the database was restored left {}, which holds nothing \
             written since)",
            before.display()
        )
        .ok();
    }
    text.push_str(
        "; copy the export you would restore elsewhere before you run `migrate` again, since \
         later runs can delete it",
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_failure_ends_in_its_exit_code() {
        let socket = PathBuf::from("/run/user/1000/musterd/admin.sock");
        let table = [
            (
                AdminError::Socket(SocketError::LockHeld(socket.clone())),
                ExitCode::BadInput,
            ),
            (
                AdminError::Refused {
                    code: ExitCode::Busy,
                    message: "later".to_owned(),
                },
                ExitCode::Busy,
            ),
            (AdminError::Store(StoreError::Busy), ExitCode::Busy),
            (
                AdminError::Store(StoreError::Unavailable("down".into())),
                ExitCode::Unreachable,
            ),
            (
                AdminError::Store(StoreError::ArchiveMarkerLeft),
                ExitCode::Internal,
            ),
            (
                AdminError::Store(StoreError::ArchiveClock),
                ExitCode::Internal,
            ),
            (
                AdminError::Store(StoreError::EventTooLarge {
                    id: muster_core::EventId::new("e1").unwrap(),
                    bytes: 1,
                }),
                ExitCode::Internal,
            ),
            (AdminError::ClockBehind, ExitCode::Busy),
            (
                AdminError::Migrate {
                    export: socket.clone(),
                    earlier: Box::default(),
                    source: MigrateError::BadRecord,
                },
                ExitCode::BadInput,
            ),
            (
                AdminError::Migrate {
                    export: socket,
                    earlier: Box::default(),
                    source: MigrateError::Unavailable("down".into()),
                },
                ExitCode::Unreachable,
            ),
            (AdminError::ChecksFailed { findings: 1 }, ExitCode::Internal),
            (AdminError::NoHome, ExitCode::BadInput),
        ];
        for (error, code) in table {
            assert_eq!(error.exit_code(), code, "{error}");
        }
    }
}
