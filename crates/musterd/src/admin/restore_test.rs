//! `musterd admin restore-test`: imports a plaintext export into a throwaway in-memory
//! SurrealDB with the `surreal import` CLI, as its root, and runs `verify` on it
//! (docs/backup-and-recovery.md, "How an export is made", step 2).
//!
//! The import needs root: the database is `STRICT`, so the export starts with `DEFINE
//! DATABASE OVERWRITE ... STRICT`, which no database user may run. **An import that exits
//! non-zero fails the test**, whatever it imported: it applies statement by statement and
//! keeps going after a failure, so what it left is partial. The command reads no
//! configuration and signs in to no server but its own, so it runs on the Mac too.

use std::fs::File;
use std::io::Write;
use std::path::Path;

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
    let server = ThrowawayServer::start(&binary).await?;
    let result = import_and_verify(&binary, &server, export, &manifest).await;
    server.stop().await;
    result?.conclude(out)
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
