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
//! **A stopped test leaves no server.** Its `SIGTERM` (the backup job's), `SIGINT` and `SIGHUP`
//! stop the server before the command ends with exit 1; one inherited as ignored (`nohup`)
//! stays ignored, on Linux. `SIGKILL` can't be caught: there the parent-death signal ends the
//! server on Linux (`ThrowawayServer::start`), and nothing does on macOS.

use std::fs::File;
use std::future::{Future, pending};
use std::io::{self, Write};
use std::path::Path;
use std::pin::pin;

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
    let mut stopped = pin!(stop_signal().map_err(AdminError::Signals)?);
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
/// name of the first one sent.
fn stop_signal() -> io::Result<impl Future<Output = &'static str>> {
    let ignored = ignored_signals();
    let listen = |kind: SignalKind| {
        let bit = u32::try_from(kind.as_raw_value() - 1).unwrap_or(u32::MAX);
        if ignored.checked_shr(bit).is_some_and(|mask| mask & 1 == 1) {
            Ok(None)
        } else {
            signal(kind).map(Some)
        }
    };
    let mut terminate = listen(SignalKind::terminate())?;
    let mut interrupt = listen(SignalKind::interrupt())?;
    let mut hangup = listen(SignalKind::hangup())?;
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

/// The signals this process was started ignoring, a bit each, signal 1 the lowest: a
/// handler would undo that. Linux says in `/proc`; elsewhere finding out takes `unsafe`, so
/// none is taken as ignored.
fn ignored_signals() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let mask = status
                .lines()
                .find_map(|line| line.strip_prefix("SigIgn:"))?;
            u64::from_str_radix(mask.trim(), 16).ok()
        })
        .unwrap_or(0)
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
