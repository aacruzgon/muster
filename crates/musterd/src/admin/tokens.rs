//! Machine-token storage and `token rotate` (docs/security.md, "Who can reach what").
//!
//! The file, `~/.local/state/musterd/machine-tokens.toml` unless `musterd.toml` names another,
//! holds only each machine's token hash and is mode 600. A rotation writes a new file beside
//! it and renames it over the old one, then swaps the hash in the running server's memory,
//! so the old token stops working at once. The token itself goes to the caller and is kept
//! and logged nowhere.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use muster_core::{ExitCode, Machine};
use serde::{Deserialize, Serialize};

use crate::admin::env::Env;
use crate::admin::error::AdminError;
use crate::admin::socket::{self, Reply, Request, SocketError};
use crate::admin::write_line;
use crate::auth::{MachineTokens, TokenFileError, TokenHash};

/// A token is 256 random bits.
const TOKEN_BYTES: usize = 32;

/// A machine's token, as its CLI sends it: 64 lowercase hexadecimal digits. `Debug` never
/// prints it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct MachineToken(String);

impl MachineToken {
    /// A new random token.
    fn generate() -> Result<Self, getrandom::Error> {
        let mut bytes = [0u8; TOKEN_BYTES];
        getrandom::fill(&mut bytes)?;
        Ok(Self(hex::encode(bytes)))
    }

    /// The token's text, for the one place that hands it over.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for MachineToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MachineToken(<redacted>)")
    }
}

/// Reads the machine-token file at `path`, as `musterd` does at its start. A file that
/// doesn't exist is a set with no machines, which lets nothing in: `musterd` must run
/// before `token rotate` can write the first token.
///
/// # Errors
/// When the file exists and can't be read or isn't a valid token file.
pub fn load_machine_tokens(path: &Path) -> Result<MachineTokens, TokenFileError> {
    match MachineTokens::load(path) {
        Err(TokenFileError::Read { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            Ok(MachineTokens::default())
        }
        loaded => loaded,
    }
}

/// Why a token couldn't be rotated. The old token still works after any of them.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum RotateError {
    /// The machine is `musterd`, the machine of the events the server makes itself
    /// (docs/data-model.md), which no client may act as.
    #[error("the machine name {0} is reserved for musterd's own events")]
    Reserved(Machine),
    /// The operating system gave no random bytes.
    #[error("can't make a random token")]
    Random(#[source] getrandom::Error),
    /// The hashes couldn't be put in the file's form.
    #[error("can't prepare the new machine-token file")]
    File(#[from] TokenFileError),
    /// The file couldn't be written.
    #[error("can't write {}", .path.display())]
    Write {
        /// The token file.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
}

impl RotateError {
    /// The exit code `musterd admin` ends in: a reserved name is bad input, and anything
    /// else is the server's own failure.
    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::Reserved(_) => ExitCode::BadInput,
            Self::Random(_) | Self::File(_) | Self::Write { .. } => ExitCode::Internal,
        }
    }
}

/// Gives `machine` a new token: writes the file at `path` with its hash, then swaps the hash
/// in `tokens`. A machine with no token yet is added, but never `musterd`
/// ([`muster_store::SERVER_MACHINE`]). If the file can't be written, `tokens` is left as it
/// was, so the file and the server never disagree.
///
/// It never waits, so a task dropped while it runs can't leave it half done. Two calls on
/// the same file must not overlap; the admin socket serves one request at a time.
pub(crate) fn rotate(
    path: &Path,
    tokens: &MachineTokens,
    machine: &Machine,
) -> Result<MachineToken, RotateError> {
    if machine.as_str() == muster_store::SERVER_MACHINE {
        return Err(RotateError::Reserved(machine.clone()));
    }
    let token = MachineToken::generate().map_err(RotateError::Random)?;
    let hash = TokenHash::of(token.expose());
    let next = MachineTokens::parse(&tokens.to_toml()?)?;
    next.replace(machine.clone(), hash);
    write_private(path, &next.to_toml()?).map_err(|source| RotateError::Write {
        path: path.to_owned(),
        source,
    })?;
    tokens.replace(machine.clone(), hash);
    Ok(token)
}

/// Puts `contents` at `path`, mode 600, all or nothing: a new file beside it, synced and
/// renamed over it. Missing directories are made with mode 700.
fn write_private(path: &Path, contents: &str) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let mut new_name = OsString::from(".");
    new_name.push(name);
    new_name.push(".new");
    let new = directory.join(new_name);
    // Left by a write that was cut off; this one starts over.
    match fs::remove_file(&new) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&new)?;
        // The mode above is cut by the umask; this one isn't.
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        fs::rename(&new, path)
    })();
    if let Err(error) = written {
        fs::remove_file(&new).ok();
        return Err(error);
    }
    // The new file is in place now, so a failure to sync the directory is reported and not
    // returned: the caller would otherwise keep the old hash in memory against the new file.
    if let Err(error) = File::open(directory).and_then(|directory| directory.sync_all()) {
        tracing::warn!(%error, directory = %directory.display(), "can't sync the directory");
    }
    Ok(())
}

/// `musterd admin token rotate`: asks the running server for a new token and prints it, alone
/// on standard output, so it can be redirected into a token file.
pub(crate) async fn command(
    env: &Env,
    machine: &Machine,
    out: &mut impl Write,
    notes: &mut impl Write,
) -> Result<(), AdminError> {
    let path = socket::path_in(env)?;
    let request = Request::RotateToken {
        machine: machine.clone(),
    };
    match socket::ask(&path, &request).await? {
        Reply::Rotated { token } => {
            write_line(out, format_args!("{}", token.expose()))?;
            write_line(
                notes,
                format_args!(
                    "That is the new token of {machine}; the old one no longer works. Save it \
                     on that machine as ~/.config/muster/token, mode 600."
                ),
            )
        }
        Reply::Failed { code, message } => Err(AdminError::Refused { code, message }),
        Reply::Expired { .. } => Err(SocketError::Mismatched.into()),
    }
}
