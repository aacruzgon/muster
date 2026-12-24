//! `musterd admin restore-test`: imports a plaintext export into a throwaway in-memory
//! SurrealDB with the `surreal import` CLI, as its root, and runs `verify` on it
//! (docs/backup-and-recovery.md, "How an export is made", step 2).
//!
//! The import needs root: the database is `STRICT`, so the export starts with `DEFINE
//! DATABASE OVERWRITE ... STRICT`, which no database user may run. **An import that exits
//! non-zero fails the test**, whatever it imported: it applies statement by statement and
//! keeps going after a failure, so what it left is partial. The command reads no
//! configuration and signs in to no server but its own, so it runs on the Mac too.
//!
//! **A stopped test leaves no server.** Its `SIGTERM` (the backup job's), `SIGINT`, `SIGHUP`
//! and `SIGQUIT` stop the server before the command ends with exit 1; a `SIGINT` or `SIGHUP`
//! inherited as ignored (`nohup`) stays ignored. `SIGKILL` can't be caught: the parent-death
//! signal ends the server on Linux (`ThrowawayServer::start`), and nothing does on macOS.

use std::fs::File;
use std::future::{Future, pending};
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::pin::pin;
use std::process::Stdio;

use tokio::process::Command;
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::sql::Sql;
use crate::admin::surreal_cli::{self, Login, ThrowawayServer};
use crate::admin::verify::{self, Manifest, Report, VerifyError};
use crate::admin::{DATABASE, NAMESPACE, ROOT_USER};

/// Runs `restore-test`.
pub(crate) async fn run(
    env: &Env,
    export: &Path,
    manifest: &Path,
    out: &mut impl Write,
) -> Result<(), AdminError> {
    // Both files are looked at before a server is started for them.
    let manifest = Manifest::load(manifest).map_err(VerifyError::from)?;
    manifest.check_schema()?;
    File::open(export).map_err(|source| AdminError::Export {
        path: export.to_owned(),
        source,
    })?;
    let binary = surreal_cli::binary(env);
    // Listening before there is a server, so no signal finds it unguarded.
    let mut stopped = pin!(stop_signal().await.map_err(AdminError::Signals)?);
    let server = tokio::select! {
        server = ThrowawayServer::start(&binary) => server?,
        // Dropping the start kills the server it was waiting for.
        signal = &mut stopped => return Err(AdminError::Stopped { signal }),
    };
    let result = tokio::select! {
        result = import_and_verify(&binary, &server, export, &manifest) => result,
        // Dropping the import kills `surreal import`.
        signal = &mut stopped => Err(AdminError::Stopped { signal }),
    };
    server.stop().await;
    result?.conclude(out)
}

/// Listens for the signals that stop the test from this call on, and completes with the
/// name of the first one sent. A `SIGINT` or `SIGHUP` inherited as ignored isn't listened
/// for, so `nohup` keeps working. `SIGTERM` always is: the backup job stops with it. So is
/// `SIGQUIT`: unhandled, it ends this process and, the server being in a process group of
/// its own, on macOS leaves that running. Nor is it asked about, since that sends a shell the
/// signal, which dumps its core and which macOS reports as a crash.
async fn stop_signal() -> io::Result<impl Future<Output = &'static str>> {
    // Both are asked about before any handler is installed.
    let (int_ignored, hup_ignored) = tokio::try_join!(
        inherited_ignored(SignalKind::interrupt(), "INT"),
        inherited_ignored(SignalKind::hangup(), "HUP"),
    )?;
    let listen = |kind: SignalKind, ignored: bool| {
        if ignored {
            Ok(None)
        } else {
            signal(kind).map(Some)
        }
    };
    let mut terminate = listen(SignalKind::terminate(), false)?;
    let mut interrupt = listen(SignalKind::interrupt(), int_ignored)?;
    let mut hangup = listen(SignalKind::hangup(), hup_ignored)?;
    let mut quit = listen(SignalKind::quit(), false)?;
    Ok(async move {
        tokio::select! {
            () = received(&mut terminate) => "SIGTERM",
            () = received(&mut interrupt) => "SIGINT",
            () = received(&mut hangup) => "SIGHUP",
            () = received(&mut quit) => "SIGQUIT",
        }
    })
}

/// Completes when `signal` arrives; never for one that isn't listened for.
async fn received(signal: &mut Option<Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => pending().await,
    }
}

/// Whether this process was started ignoring `signal`, as `nohup` starts it ignoring
/// `SIGHUP`: a handler would undo that. Reading the disposition takes `unsafe`, but a child
/// inherits an ignored signal across `exec` (Rust's `Command` resets only `SIGPIPE`), so
/// this has a shell send itself the signal and sees whether it dies of it. The signal comes
/// before `kill` returns, so nothing here waits or races. Ask before any handler is
/// installed: a handled signal reaches the child at its default. `name` is `signal`'s, as
/// `kill -s` takes it. Never ask about a signal that dumps core.
async fn inherited_ignored(signal: SignalKind, name: &str) -> io::Result<bool> {
    probe(signal, name, || ()).await
}

/// [`inherited_ignored`], calling `started` once the probe runs: a test stalls there.
async fn probe(signal: SignalKind, name: &str, started: impl FnOnce()) -> io::Result<bool> {
    let mut child = Command::new("/bin/sh")
        .args(["-c", &format!("kill -s {name} $$")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    started();
    let status = child.wait().await?;
    if status.signal() == Some(signal.as_raw_value()) {
        Ok(false)
    } else if status.success() {
        Ok(true)
    } else {
        Err(io::Error::other(format!("the SIG{name} probe: {status}")))
    }
}

async fn import_and_verify(
    binary: &Path,
    server: &ThrowawayServer,
    export: &Path,
    manifest: &Manifest,
) -> Result<Report, AdminError> {
    let endpoint = server.endpoint();
    let login = Login::Root {
        password: server.root_password(),
    };
    surreal_cli::import(binary, &endpoint, login, export).await?;
    let sql = Sql::root(&endpoint, ROOT_USER, server.root_password())
        .await?
        .on(NAMESPACE, DATABASE);
    Ok(verify::verify(&sql, manifest).await?)
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn a_stall_after_the_probe_starts_doesnt_change_what_it_reads() {
        // Nothing starts a process ignoring `SIGUSR1`, and it ends a shell that doesn't.
        let stall = || thread::sleep(Duration::from_millis(1500));
        let ignored = probe(SignalKind::user_defined1(), "USR1", stall).await;
        assert!(!ignored.unwrap());
    }

    #[tokio::test]
    async fn a_probe_that_fails_is_an_error_not_an_ignored_signal() {
        let ignored = inherited_ignored(SignalKind::user_defined1(), "NOSUCH").await;
        assert!(ignored.is_err(), "{ignored:?}");
    }
}
