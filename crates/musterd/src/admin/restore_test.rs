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
//! **A stopped test leaves no server.** Its `SIGTERM` (the backup job's), `SIGINT` and
//! `SIGHUP` stop the server before the command ends with exit 1; a `SIGINT` or `SIGHUP`
//! inherited as ignored (`nohup`) stays ignored. `SIGKILL` can't be caught: the parent-death
//! signal ends the server on Linux (`ThrowawayServer::start`), and nothing does on macOS.

use std::fs::File;
use std::future::{Future, pending};
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::pin::pin;
use std::process::Stdio;

use rustix::process::{Pid, Signal as Sent, kill_process};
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
/// for, so `nohup` keeps working. `SIGTERM` always is: the backup job stops with it.
async fn stop_signal() -> io::Result<impl Future<Output = &'static str>> {
    // Both are asked about before any handler is installed.
    let (int_ignored, hup_ignored) =
        tokio::try_join!(inherited_ignored(Sent::INT), inherited_ignored(Sent::HUP))?;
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
    Ok(async move {
        tokio::select! {
            () = received(&mut terminate) => "SIGTERM",
            () = received(&mut interrupt) => "SIGINT",
            () = received(&mut hangup) => "SIGHUP",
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
/// this sends a short-lived child the signal and sees whether it dies of it. Ask before any
/// handler is installed: a handled signal reaches the child at its default. A child that
/// lives through it ends by itself, a second later.
async fn inherited_ignored(signal: Sent) -> io::Result<bool> {
    let mut child = Command::new("/bin/sleep")
        .arg("1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let pid = child
        .id()
        .and_then(|id| Pid::from_raw(i32::try_from(id).ok()?))
        .ok_or_else(|| io::Error::other("the probe has no process id"))?;
    kill_process(pid, signal)?;
    Ok(child.wait().await?.signal() != Some(signal.as_raw()))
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
