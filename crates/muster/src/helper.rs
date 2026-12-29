//! `muster helper`: a process that keeps a connection to `musterd` open between commands, so a
//! command needn't open its own (docs/cli-and-api.md, "The connection helper"; docs/security.md,
//! "The helper's socket"; ADR 0011).
//!
//! - **One per user and machine.** Its socket and lock are in a directory only the user can
//!   open, `~/.local/state/muster/helper` ([`Place`]). The process that holds the lock is the
//!   helper; any other ends at once.
//! - **A command starts it** when it finds none, detached, and makes its own request over its own
//!   connection without waiting ([`relay`]).
//! - **It sends one attempt, once** ([`process`]). The CLI makes the request, headers and
//!   idempotency key included, decides on every retry, keeps the deadlines and reads the answer.
//!   The helper adds nothing to it, and keeps nothing of it.
//! - **It says when it begins to write** the request to the server ([`ipc`]). An attempt that
//!   ends before that never reached the server, so the CLI makes it over its own connection. One
//!   that ends after may have been applied, and the CLI treats it as it does a lost answer of its
//!   own.
//! - **It forwards only to the server `config.toml` names**, and only under `/v1`, so a process
//!   that can open the socket but has no network can't reach anything else through it.
//!
//! The times and counts below are provisional: they are to be settled by measuring on Wi-Fi,
//! Tailscale and a slow link (#110). Each is here once.

mod ipc;
mod process;
mod relay;
mod upstream;

use core::time::Duration;
use std::fs::{self, DirBuilder, File, TryLockError};
use std::io::{self, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _,
    PermissionsExt as _,
};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use muster_core::ExitCode;

pub(crate) use self::process::run;
pub(crate) use self::relay::Relay;
use crate::config::Environment;

/// How long the helper stays with no command using it. Provisional.
const IDLE_EXIT: Duration = Duration::from_mins(10);

/// How long after its last request a connection to the server may still be used. An older one is
/// closed at the next request, not when the time comes. Provisional: a little over the 5 minutes
/// between a worker's renewals, so that one of those finds it open.
const CONNECTION_IDLE: Duration = Duration::from_mins(6);

/// TCP keep-alive on a kept connection: the first probe after this long without traffic, then
/// one every [`PROBE_EVERY`], and the connection is dead after [`PROBES`] unanswered. So a
/// connection the network dropped is found while it is idle, not by the next command.
/// Provisional.
const PROBE_AFTER: Duration = Duration::from_secs(30);
/// See [`PROBE_AFTER`]. Provisional.
const PROBE_EVERY: Duration = Duration::from_secs(5);
/// See [`PROBE_AFTER`]. Provisional.
const PROBES: u32 = 3;

/// The most connections to the server kept open with no request on them. Provisional.
const MAX_IDLE_CONNECTIONS: usize = 8;

/// The most commands served at once. One more is turned away, and uses its own connection.
/// Provisional.
const MAX_CALLS: usize = 32;

/// How long a command waits for the helper to take its call before it uses its own connection.
/// Provisional.
const HANDSHAKE: Duration = Duration::from_millis(100);

/// No command starts a helper this soon after the last one started: one that fails as it
/// starts isn't started again by every command.
const START_PAUSE: Duration = Duration::from_secs(5);

/// The largest request body sent through the helper; a larger one goes directly. Above the
/// 4 MiB `musterd` takes of anything but an import, which always goes directly.
const MAX_BODY: usize = 8 * 1024 * 1024;

/// Where the helper's socket and lock are.
#[derive(Debug, Clone)]
struct Place {
    dir: PathBuf,
}

/// What a command finds at the helper's [`Place`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    /// A socket that only this user can open.
    Socket,
    /// No socket, so no helper.
    Nothing,
    /// Something that isn't as the helper makes it, or can't be looked at.
    Unsafe,
}

/// Why `muster helper` can't run.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
enum HelperError {
    /// No directory to put the socket in.
    #[error("no state directory: HOME and XDG_STATE_HOME are unset or relative")]
    NoStateDir,
    /// There is no server to forward to.
    #[error("no server to connect to")]
    Config(#[source] crate::config::ConfigError),
    /// The directory isn't one that only this user can open.
    #[error("{} must be a directory of yours with mode 0700, and not a symbolic link", .0.display())]
    Directory(PathBuf),
    /// The lock isn't a file that only this user can open.
    #[error("{} must be a regular file of yours with mode 0600", .0.display())]
    Lock(PathBuf),
    /// Something other than a socket is where the socket goes. It is left alone.
    #[error("{} exists and isn't a socket of yours", .0.display())]
    NotASocket(PathBuf),
    /// Another helper holds the lock.
    #[error("a helper is already running ({} is locked)", .0.display())]
    Running(PathBuf),
    /// Another process answers on the socket, though the lock is free.
    #[error("{} is in use, though its lock is free", .0.display())]
    InUse(PathBuf),
    /// The operating system refused a step of the set-up.
    #[error("can't set up {}", path.display())]
    Setup {
        /// The file or directory.
        path: PathBuf,
        /// What it said.
        #[source]
        source: io::Error,
    },
    /// The process couldn't hide its memory, which holds tokens, from the user's others.
    #[error("the helper can't hide its memory")]
    NotHidden(#[source] crate::token_fd::TokenFdError),
    /// Waiting for commands failed.
    #[error("waiting for a command failed")]
    Wait(#[source] nix::errno::Errno),
}

impl HelperError {
    /// The exit code `muster helper` ends in.
    const fn exit_code(&self) -> ExitCode {
        match self {
            Self::Wait(_) | Self::NotHidden(_) => ExitCode::Internal,
            _ => ExitCode::BadInput,
        }
    }
}

/// Whether `found` is this user's and has exactly these permission bits.
fn is_private(found: &fs::Metadata, mode: u32) -> bool {
    found.uid() == nix::unistd::geteuid().as_raw() && found.mode() & 0o777 == mode
}

/// Whether `found` is a file as the helper makes its lock.
fn is_private_file(found: &fs::Metadata) -> bool {
    found.is_file() && is_private(found, 0o600)
}

/// Whether the process at the other end of `stream` is this user's.
fn is_same_user(stream: &UnixStream) -> bool {
    #[cfg(target_os = "linux")]
    let peer = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .map(|peer| peer.uid());
    #[cfg(not(target_os = "linux"))]
    let peer = nix::unistd::getpeereid(stream).map(|(user, _)| user.as_raw());
    peer.is_ok_and(|user| user == nix::unistd::geteuid().as_raw())
}

impl Place {
    /// The place `env` gives, if it gives a state directory.
    fn of(env: &Environment) -> Option<Self> {
        env.state_dir().map(|state| Self {
            dir: state.join("helper"),
        })
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("helper.sock")
    }

    fn lock(&self) -> PathBuf {
        self.dir.join("helper.lock")
    }

    /// Whether the directory is a real one that only this user can open; an error when it
    /// can't be looked at.
    fn directory_is_private(&self) -> io::Result<bool> {
        fs::symlink_metadata(&self.dir).map(|found| found.is_dir() && is_private(&found, 0o700))
    }

    /// Looks for the helper's socket, following no symbolic link.
    fn find(&self) -> Found {
        let missing = |e: io::Error| match e.kind() {
            io::ErrorKind::NotFound => Found::Nothing,
            _ => Found::Unsafe,
        };
        match self.directory_is_private() {
            Ok(true) => {}
            Ok(false) => return Found::Unsafe,
            Err(e) => return missing(e),
        }
        match fs::symlink_metadata(self.socket()) {
            Ok(found) if found.file_type().is_socket() && is_private(&found, 0o600) => {
                Found::Socket
            }
            Ok(_) => Found::Unsafe,
            Err(e) => missing(e),
        }
    }

    /// Whether a helper is to be started, by what its lock says. Not when the lock isn't one the
    /// helper would take: each would fail as it starts, without a mark for the next command to
    /// find. And not when another started within [`START_PAUSE`]: the helper writes its lock as
    /// it starts, and at no other time.
    fn may_start(&self) -> bool {
        let lock = match fs::symlink_metadata(self.lock()) {
            Ok(lock) => lock,
            Err(e) => return e.kind() == io::ErrorKind::NotFound,
        };
        let lately = lock
            .modified()
            .ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .is_some_and(|ago| ago < START_PAUSE);
        is_private_file(&lock) && !lately
    }

    /// Makes the directory if it isn't there, and takes the exclusive lock, which holds this
    /// process's id. The lock file is never removed: a process that had it open would then
    /// lock another file than the next one makes.
    fn take_lock(&self) -> Result<File, HelperError> {
        let setup = |path: &Path| {
            let path = path.to_owned();
            move |source| HelperError::Setup { path, source }
        };
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
            .map_err(setup(&self.dir))?;
        if !self.directory_is_private().map_err(setup(&self.dir))? {
            return Err(HelperError::Directory(self.dir.clone()));
        }
        let path = self.lock();
        let mut lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&path)
            .map_err(setup(&path))?;
        let found = lock.metadata().map_err(setup(&path))?;
        if !is_private_file(&found) {
            return Err(HelperError::Lock(path));
        }
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(HelperError::Running(path)),
            Err(TryLockError::Error(source)) => return Err(HelperError::Setup { path, source }),
        }
        lock.set_len(0)
            .and_then(|()| writeln!(lock, "{}", std::process::id()))
            .map_err(setup(&path))?;
        Ok(lock)
    }

    /// Listens on the socket, in place of one a dead helper left. Only the holder of the lock
    /// may.
    fn listen(&self, _lock: &File) -> Result<(UnixListener, SocketFile), HelperError> {
        let path = self.socket();
        let setup = |source| HelperError::Setup {
            path: path.clone(),
            source,
        };
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(setup(e)),
            Ok(found)
                if found.file_type().is_socket()
                    && found.uid() == nix::unistd::geteuid().as_raw() =>
            {
                // A stream connection can be refused by a live listener whose queue is full
                // (macOS). A datagram one is refused only when nobody is there; a live
                // listener gives another error, being of another type.
                let nobody = UnixDatagram::unbound()
                    .and_then(|probe| probe.connect(&path))
                    .is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused);
                if !nobody {
                    return Err(HelperError::InUse(path));
                }
                fs::remove_file(&path).map_err(setup)?;
            }
            Ok(_) => return Err(HelperError::NotASocket(path)),
        }
        let listener = UnixListener::bind(&path).map_err(setup)?;
        // Until this, the directory's mode alone keeps others out, and a command that looks
        // finds a mode it refuses.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(setup)?;
        let file = SocketFile::made(path.clone()).map_err(setup)?;
        listener.set_nonblocking(true).map_err(setup)?;
        Ok((listener, file))
    }
}

/// The socket's file, removed when dropped unless another has taken its place.
#[derive(Debug)]
struct SocketFile {
    path: PathBuf,
    made: (u64, u64),
}

impl SocketFile {
    fn made(path: PathBuf) -> io::Result<Self> {
        let made = Self::identity(&path)?;
        Ok(Self { path, made })
    }

    fn identity(path: &Path) -> io::Result<(u64, u64)> {
        fs::symlink_metadata(path).map(|found| (found.dev(), found.ino()))
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if Self::identity(&self.path).is_ok_and(|now| now == self.made) {
            // One left behind is harmless: nobody answers on it, and the next helper replaces it.
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests;
