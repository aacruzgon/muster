//! The admin socket, `$XDG_RUNTIME_DIR/musterd/admin.sock`, between `musterd admin` and the
//! running server (docs/cli-and-api.md, "Administration").
//!
//! **Who may use it.** The socket and its lock file are mode 600 in a directory of mode
//! 700, so only the user `musterd` runs as (and root) can connect. Nothing else
//! authenticates a request.
//!
//! **The protocol** is one JSON line each way: a request ([`Request`]), then a reply
//! ([`Reply`]), and the connection closes. The two ends are the same binary, so it has no
//! version of its own: a `musterd admin` newer than the running server gets a refusal for a
//! request that server doesn't know.
//!
//! `musterd`, `migrate`, `verify`, `expire-all --direct` and both `archive-events --direct`
//! subcommands share one exclusive lock on `admin.sock.lock`. The server holds it from
//! before binding through socket cleanup. The commands hold it for their work and refuse a
//! held lock even if the socket is missing or its accept queue is full. A server waits for
//! the holder to finish. Once it has the lock, either a server or a command refuses a socket that is
//! still in use. Only the server removes stale sockets.

use std::convert::Infallible;
use std::fs::{self, DirBuilder, File, Permissions, TryLockError};
use std::io;
use std::num::NonZeroU32;
use std::os::unix::fs::{
    DirBuilderExt, FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use muster_core::{AgentId, EventId, ExitCode, HistoryEntry, Machine, TaskId};
use muster_store::{ArchivableEvents, ExpiredLease, Store, StoreError};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::{sleep, timeout};

use crate::admin::env::Env;
use crate::admin::tokens::{self, MachineToken};
use crate::auth::MachineTokens;
use crate::{AppState, ClockState};

/// The directory under `$XDG_RUNTIME_DIR` (the unit's `RuntimeDirectory=musterd`).
const DIRECTORY: &str = "musterd";
/// The socket's name in that directory.
const NAME: &str = "admin.sock";

/// The longest request: a command and a machine's name.
pub(crate) const MAX_REQUEST: u64 = 4096;
/// The longest batch of events `archive-events select` answers; one event longer than that
/// goes alone.
const REPLY_BATCH: u64 = 16 * 1024 * 1024;
/// The most JSON one event may be for `archive-events select` to answer it, whatever the store's
/// own limit: a longer one is refused by name ([`StoreError::EventTooLarge`]). The store reads
/// an event of up to about 60 MiB, and JSON writes a quote or a newline as two bytes but a
/// control character as six: 58 MB of those, 348 MB of JSON beside the event itself, got
/// `musterd` killed at its unit's `MemoryMax=368M` (GitHub #530).
const MAX_EVENT: u64 = 128 * 1024 * 1024;
/// The longest reply `musterd admin` reads: `expire-all` names every claim it ended, and one
/// archivable event can be longer than [`REPLY_BATCH`], up to [`MAX_EVENT`] and the reply's
/// envelope.
const MAX_REPLY: u64 = MAX_EVENT + 1024 * 1024;
/// How long the server waits for a request, and then for its reply to be taken, so a client
/// that stops talking can't hold the socket.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `musterd admin` waits for a reply: far above `expire-all`'s store deadline.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a server retries taking the admin socket lock.
const HELD_RETRY: Duration = Duration::from_secs(1);
/// The pause after a failed `accept`, such as one for want of file descriptors.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// The socket under the runtime directory `runtime_dir`.
pub(crate) fn socket_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(DIRECTORY).join(NAME)
}

/// What `musterd admin` asks the running server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    /// `expire-all`.
    ExpireAll {},
    /// `token rotate`.
    RotateToken {
        /// The machine.
        machine: Machine,
    },
    /// `archive-events select`.
    ArchivableEvents {
        /// The most events to answer; fewer if they don't fit in one reply.
        limit: NonZeroU32,
        /// The task to go on from, as the reply before named it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<TaskId>,
    },
    /// `archive-events delete`.
    DeleteArchivedEvents {
        /// Events already written to an archive.
        ids: Vec<EventId>,
    },
}

/// What the server answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Reply {
    /// The claims `expire-all` ended, in task id order.
    Expired {
        /// Each claim's task and holder.
        claims: Vec<ExpiredClaim>,
    },
    /// `expire-all` failed after it had ended some claims, which stay ended.
    Stopped {
        /// The claims it ended, in task id order.
        claims: Vec<ExpiredClaim>,
        /// The exit code `musterd admin` ends in.
        code: ExitCode,
        /// Why it stopped.
        message: String,
    },
    /// The machine's new token. It is nowhere else: the server keeps only its hash.
    Rotated {
        /// The token. Its `Debug` doesn't print it.
        token: MachineToken,
    },
    /// Archivable events selected at `musterd`'s clock.
    ArchivableEvents {
        /// The cut-off (`now - 365d`) from `musterd`'s clock.
        cutoff: Timestamp,
        /// The archivable events, ordered by `at`, then `id`.
        events: Vec<HistoryEntry>,
        /// Whether there may be more than these.
        has_more: bool,
        /// The task to ask for the rest from; none starts over.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<TaskId>,
    },
    /// Archived events deleted at `musterd`'s clock.
    ArchivedEventsDeleted {
        /// How many events were deleted.
        deleted: u64,
    },
    /// The request was refused or failed.
    Failed {
        /// The exit code `musterd admin` ends in.
        code: ExitCode,
        /// Why.
        message: String,
    },
}

/// A claim that `expire-all` ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpiredClaim {
    /// The task, now open again.
    pub(crate) task: TaskId,
    /// Who held it.
    pub(crate) holder: AgentId,
}

impl From<ExpiredLease> for ExpiredClaim {
    fn from(lease: ExpiredLease) -> Self {
        Self {
            task: lease.task,
            holder: lease.holder,
        }
    }
}

/// Why the socket couldn't be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum SocketError {
    /// There is no runtime directory to look for the socket in.
    #[error("the admin socket needs an absolute XDG_RUNTIME_DIR or HOME")]
    NoRuntimeDir,
    /// Nothing listens on the socket.
    #[error("musterd isn't running: nothing answers on {}", .path.display())]
    NotRunning {
        /// The socket.
        path: PathBuf,
        /// What the connection failed with.
        #[source]
        source: io::Error,
    },
    /// Checking the lock or connecting failed in a way that leaves the server's state unknown.
    #[error("can't tell whether the socket at {} is in use", .path.display())]
    Unknown {
        /// The socket.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// The server couldn't set the socket up.
    #[error("can't set up the socket at {}", .path.display())]
    Setup {
        /// The socket.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// Something that isn't a socket is where the socket goes, and is left alone.
    #[error("{} exists and isn't a socket", .0.display())]
    NotASocket(PathBuf),
    /// Another process holds the exclusive lock.
    #[error(
        "the admin socket lock for {} is held: stop `musterd` first, the one that answers on that socket, or wait for the other admin command to finish; if that is the live `musterd` and yours is a scratch server, leave it running and see docs/testing.md, \"A scratch server by hand\"",
        .0.display()
    )]
    LockHeld(PathBuf),
    /// An existing socket has a listener even though the lock was free.
    #[error(
        "the socket {} is still in use even though its lock was free",
        .0.display()
    )]
    SocketInUse(PathBuf),
    /// Its API socket directory must belong to the server user and have mode 0700.
    #[error("API socket directory {} must be owned by the server user with mode 0700", .0.display())]
    ApiDirectory(PathBuf),
    /// A server already owns the API socket's lock.
    #[error("the API socket lock for {} is held", .0.display())]
    ApiLockHeld(PathBuf),
    /// The request or the reply couldn't be sent or received.
    #[error("the exchange on the admin socket {} failed", .path.display())]
    Exchange {
        /// The socket.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: io::Error,
    },
    /// The server closed the connection without a whole reply.
    #[error("musterd closed the connection without answering")]
    NoReply,
    /// The server accepted the connection and didn't answer in time.
    #[error("musterd didn't answer within {} s", REPLY_TIMEOUT.as_secs())]
    TimedOut,
    /// The reply isn't one this binary knows.
    #[error("musterd's reply can't be read")]
    Malformed(#[source] serde_json::Error),
    /// The reply answers another request.
    #[error("musterd answered another request than the one sent")]
    Mismatched,
}

impl SocketError {
    /// The exit code an admin command ends in.
    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::NotRunning { .. } | Self::Exchange { .. } | Self::NoReply | Self::TimedOut => {
                ExitCode::Unreachable
            }
            Self::Malformed(_) | Self::Mismatched => ExitCode::Internal,
            Self::NoRuntimeDir
            | Self::Unknown { .. }
            | Self::Setup { .. }
            | Self::NotASocket(_)
            | Self::LockHeld(_)
            | Self::SocketInUse(_)
            | Self::ApiDirectory(_)
            | Self::ApiLockHeld(_) => ExitCode::BadInput,
        }
    }
}

/// Whether a process holds the admin socket lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    /// A server or admin command holds the lock, regardless of the state of the socket.
    Running,
    /// The lock is free or has never been created.
    Stopped,
}

/// Checks the lock path before opening it so a misplaced directory, symlink or FIFO
/// can't masquerade as the lock file.
fn lock_file_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(found) if found.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the admin lock isn't a regular file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Checks for a running server without connecting to its socket or creating a lock file.
///
/// # Errors
/// [`SocketError::Unknown`] when the lock can't be checked, and
/// [`SocketError::NotASocket`] when the server is stopped and a non-socket occupies `path`.
pub(crate) fn probe(path: &Path) -> Result<Probe, SocketError> {
    let unknown = |source| SocketError::Unknown {
        path: path.to_owned(),
        source,
    };
    let lock_path = path.with_added_extension("lock");
    if lock_file_exists(&lock_path).map_err(unknown)? {
        let lock = File::open(lock_path).map_err(unknown)?;
        // Shared probes don't mistake each other for the server's exclusive lock.
        match lock.try_lock_shared() {
            Ok(()) => lock.unlock().map_err(unknown)?,
            Err(TryLockError::WouldBlock) => return Ok(Probe::Running),
            Err(TryLockError::Error(source)) => return Err(unknown(source)),
        }
    }
    socket_file_exists(path)?;
    Ok(Probe::Stopped)
}

/// Checks the socket path without following symlinks or opening a connection.
fn socket_file_exists(path: &Path) -> Result<bool, SocketError> {
    match fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => Ok(true),
        Ok(_) => Err(SocketError::NotASocket(path.to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(SocketError::Unknown {
            path: path.to_owned(),
            source,
        }),
    }
}

/// Checks whether an existing socket is stale. Callers hold the lock throughout the check.
fn stale_socket_exists(path: &Path) -> Result<bool, SocketError> {
    if !socket_file_exists(path)? {
        return Ok(false);
    }
    let unknown = |source| SocketError::Unknown {
        path: path.to_owned(),
        source,
    };
    let in_use = || SocketError::SocketInUse(path.to_owned());
    let client = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)
        .map_err(unknown)?;
    client.set_nonblocking(true).map_err(unknown)?;
    let address = socket2::SockAddr::unix(path).map_err(unknown)?;
    match client.connect(&address) {
        Ok(()) => return Err(in_use()),
        Err(error) => match error.kind() {
            io::ErrorKind::NotFound => return Ok(false),
            io::ErrorKind::WouldBlock => return Err(in_use()),
            io::ErrorKind::ConnectionRefused => {}
            _ => return Err(unknown(error)),
        },
    }
    // macOS can refuse a stream connect when the accept queue is full. A datagram
    // connect checks for an attached peer before rejecting the mismatched socket type,
    // without using the stream's queue. Only an absent peer gets ConnectionRefused here.
    let client = UnixDatagram::unbound().map_err(unknown)?;
    match client.connect(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Ok(true),
        _ => Err(in_use()),
    }
}

/// The socket under the environment's runtime directory.
pub(crate) fn path_in(env: &Env) -> Result<PathBuf, SocketError> {
    env.runtime_dir
        .as_deref()
        .map(socket_path)
        .ok_or(SocketError::NoRuntimeDir)
}

// ---- The server ---------------------------------------------------------------------

/// The socket file of a running server, removed when it is dropped, unless another file has
/// taken its place.
#[derive(Debug)]
struct SocketFile {
    path: PathBuf,
    identity: (u64, u64),
}

impl SocketFile {
    fn identity(path: &Path) -> io::Result<(u64, u64)> {
        let metadata = fs::symlink_metadata(path)?;
        Ok((metadata.dev(), metadata.ino()))
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if Self::identity(&self.path).is_ok_and(|now| now == self.identity) {
            // A file left behind is harmless: nothing listens on it, and the next start
            // replaces it.
            fs::remove_file(&self.path).ok();
        }
    }
}

/// The exclusive lock, released explicitly in case a fork inherited the open file
/// description and hasn't reached close-on-exec yet.
#[derive(Debug)]
pub(crate) struct SocketLock(File);

impl Drop for SocketLock {
    fn drop(&mut self) {
        self.0.set_len(0).ok();
        self.0.unlock().ok();
    }
}

/// The holder's byte in the lock file is for logging only. The OS lock decides ownership.
#[derive(Clone, Copy)]
#[repr(u8)]
enum LockHolder {
    Server = b'S',
    Admin = b'A',
    Api = b'H',
}

/// Takes the exclusive lock before touching the socket. The server waits if it is held.
async fn claim(path: &Path, holder: LockHolder) -> Result<SocketLock, SocketError> {
    let setup = |source| SocketError::Setup {
        path: path.to_owned(),
        source,
    };
    if let Some(directory) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
            .map_err(setup)?;
        if matches!(holder, LockHolder::Api) {
            let metadata = fs::symlink_metadata(directory).map_err(setup)?;
            if !metadata.is_dir()
                || metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.mode() & 0o777 != 0o700
            {
                return Err(SocketError::ApiDirectory(directory.to_owned()));
            }
        } else {
            fs::set_permissions(directory, Permissions::from_mode(0o700)).map_err(setup)?;
        }
    }
    let lock_path = path.with_added_extension("lock");
    lock_file_exists(&lock_path).map_err(setup)?;
    // Never unlink the lock file. A waiter may already have it open, and unlinking it
    // would let a new server open and lock a different inode at the same path.
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)
        .map_err(setup)?;
    let mut warned = false;
    loop {
        match lock.try_lock() {
            Ok(()) => {
                let lock = SocketLock(lock);
                lock.0
                    .set_permissions(Permissions::from_mode(0o600))
                    .map_err(setup)?;
                lock.0.write_all_at(&[holder as u8], 0).map_err(setup)?;
                return Ok(lock);
            }
            Err(TryLockError::WouldBlock) if matches!(holder, LockHolder::Admin) => {
                return Err(SocketError::LockHeld(path.to_owned()));
            }
            Err(TryLockError::WouldBlock) if matches!(holder, LockHolder::Api) => {
                return Err(SocketError::ApiLockHeld(path.to_owned()));
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(source)) => return Err(setup(source)),
        }
        if !warned {
            let mut marker = [0];
            let admin =
                lock.read_exact_at(&mut marker, 0).is_ok() && marker[0] == LockHolder::Admin as u8;
            tracing::warn!(
                socket = %path.display(),
                "{}",
                if admin {
                    "the admin socket lock is held by an admin command; waiting to take it"
                } else {
                    "the admin socket lock is held; waiting to take it"
                }
            );
            warned = true;
        }
        sleep(HELD_RETRY).await;
    }
}

/// Takes the lock for a direct admin command, refusing a held lock or a socket in use.
///
/// A server started with other surroundings (cron, `sudo -u` or `su` without
/// `XDG_RUNTIME_DIR`, or by hand with it) keeps its socket in another candidate runtime
/// directory, so a held lock or a live socket in any of them refuses too.
pub(crate) async fn lock_for_admin(env: &Env) -> Result<SocketLock, SocketError> {
    let path = path_in(env)?;
    let lock = claim(&path, LockHolder::Admin).await?;
    stale_socket_exists(&path)?;
    for other in &env.other_runtime_dirs {
        let other = socket_path(other);
        if probe(&other)? == Probe::Running {
            return Err(SocketError::LockHeld(other));
        }
        stale_socket_exists(&other)?;
    }
    Ok(lock)
}

/// A bound admin socket, holding its listener, socket file and exclusive lock.
#[derive(Debug)]
pub(crate) struct BoundSocket {
    // Fields drop in declaration order. Unlink while the listener is still open so a
    // new server can't replace the socket between the old guard's check and unlink.
    _file: SocketFile,
    listener: UnixListener,
    // A new server may bind only after the socket file and listener are gone.
    _lock: SocketLock,
}

/// Binds the admin socket at `path`, replacing a stale socket and waiting while another
/// process holds the lock. Refuses a live socket once it has the lock.
///
/// # Errors
/// When the socket can't be set up or `path` holds a live socket or another kind of file.
pub(crate) async fn bind(path: &Path) -> Result<BoundSocket, SocketError> {
    let bound = bind_claimed(path, claim(path, LockHolder::Server).await?)?;
    tracing::info!(socket = %path.display(), "admin socket listening");
    Ok(bound)
}

/// Binds the HTTP API socket in its private directory. A live socket or lock is fatal.
pub(crate) async fn bind_api(path: &Path) -> Result<BoundSocket, SocketError> {
    let bound = bind_claimed(path, claim(path, LockHolder::Api).await?)?;
    tracing::info!(socket = %path.display(), "API socket listening");
    Ok(bound)
}

fn bind_claimed(path: &Path, lock: SocketLock) -> Result<BoundSocket, SocketError> {
    let setup = |source| SocketError::Setup {
        path: path.to_owned(),
        source,
    };
    if stale_socket_exists(path)? {
        fs::remove_file(path).map_err(setup)?;
    }
    let listener = UnixListener::bind(path).map_err(setup)?;
    let file = SocketFile {
        identity: SocketFile::identity(path).map_err(setup)?,
        path: path.to_owned(),
    };
    // The directory already keeps others out between the bind and this.
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(setup)?;
    Ok(BoundSocket {
        _file: file,
        listener,
        _lock: lock,
    })
}

#[cfg(test)]
#[tokio::test]
async fn peer_check_api_socket_creates_a_private_directory_and_refuses_an_open_one() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let parent = temp.path().join("api");
    let path = parent.join("http.sock");
    let bound = bind_api(&path).await.unwrap();
    assert_eq!(fs::metadata(&parent).unwrap().mode() & 0o777, 0o700);
    assert!(matches!(
        bind_api(&path).await,
        Err(SocketError::ApiLockHeld(_))
    ));
    drop(bound);

    fs::set_permissions(&parent, Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        bind_api(&path).await,
        Err(SocketError::ApiDirectory(directory)) if directory == parent
    ));
    assert_eq!(fs::metadata(&parent).unwrap().mode() & 0o777, 0o755);
    assert!(!path.exists());
}

#[cfg(test)]
#[tokio::test]
async fn peer_check_api_socket_refuses_a_live_socket_without_its_lock() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(temp.path(), Permissions::from_mode(0o700)).unwrap();
    let path = temp.path().join("http.sock");
    let live = UnixListener::bind(&path).unwrap();
    let inode = fs::symlink_metadata(&path).unwrap().ino();

    assert!(
        matches!(bind_api(&path).await, Err(SocketError::SocketInUse(socket)) if socket == path)
    );
    assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), inode);
    live.accept().await.unwrap();
}

#[cfg(test)]
#[tokio::test]
async fn peer_check_api_socket_refuses_a_symlinked_directory() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let real = temp.path().join("real");
    DirBuilder::new().mode(0o700).create(&real).unwrap();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(matches!(
        bind_api(&link.join("http.sock")).await,
        Err(SocketError::ApiDirectory(directory)) if directory == link
    ));
    // Refused before the lock or the socket is created through the link.
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
}

impl axum::serve::Listener for BoundSocket {
    type Io = UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        axum::serve::Listener::accept(&mut self.listener).await
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

impl BoundSocket {
    /// Serves the socket while `musterd` is still starting (connecting to SurrealDB or
    /// checking the schema). Probes still see the socket as running; valid requests get
    /// exit 6 ("starting") and malformed ones still get exit 1. Never returns.
    pub(crate) async fn serve_starting(&mut self) -> Infallible {
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => handle_starting(stream).await,
                Err(error) => {
                    tracing::warn!(%error, "can't accept an admin connection");
                    sleep(ACCEPT_RETRY).await;
                }
            }
        }
    }

    /// Serves full admin requests on the bound socket until dropped, which removes the
    /// socket file. Requests are served one at a time, so two rotations never write the
    /// token file at once. Never returns.
    pub(crate) async fn serve<S: Store + 'static>(
        self,
        state: AppState<S>,
        tokens: Arc<MachineTokens>,
    ) -> Infallible {
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => handle(stream, &state, &tokens).await,
                Err(error) => {
                    tracing::warn!(%error, "can't accept an admin connection");
                    sleep(ACCEPT_RETRY).await;
                }
            }
        }
    }
}

/// Reads one request line from `stream`. Returns `None` for a probe (EOF with no bytes) or
/// a transport/timeout failure, `Some(Err(reply))` for a malformed or oversized request,
/// and `Some(Ok(request))` for a valid request.
async fn read_request(stream: &mut BufReader<UnixStream>) -> Option<Result<Request, Reply>> {
    let mut line = Vec::new();
    let read = timeout(
        CLIENT_TIMEOUT,
        stream.take(MAX_REQUEST).read_until(b'\n', &mut line),
    )
    .await;
    match read {
        Ok(Ok(_)) if line.is_empty() => return None,
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, "can't read an admin request");
            return None;
        }
        Err(_) => {
            tracing::warn!("an admin client sent no whole request in time");
            return None;
        }
    }
    if line.ends_with(b"\n") {
        match serde_json::from_slice::<Request>(&line) {
            Ok(request) => Some(Ok(request)),
            Err(error) => Some(Err(refused(format!("not an admin request: {error}")))),
        }
    } else {
        Some(Err(refused(format!(
            "a request is one line of at most {MAX_REQUEST} bytes"
        ))))
    }
}

/// One connection while `musterd` is still starting: a valid request is answered
/// "starting" (exit 6) and a malformed request is refused with exit 1.
async fn handle_starting(stream: UnixStream) {
    let mut stream = BufReader::new(stream);
    let Some(parsed) = read_request(&mut stream).await else {
        return;
    };
    let reply = match parsed {
        Ok(
            Request::ExpireAll {}
            | Request::RotateToken { .. }
            | Request::ArchivableEvents { .. }
            | Request::DeleteArchivedEvents { .. },
        ) => Reply::Failed {
            code: ExitCode::Unreachable,
            message: "musterd is still starting; the database isn't ready yet".to_owned(),
        },
        Err(reply) => reply,
    };
    if let Err(error) = send(stream.get_mut(), &reply).await {
        tracing::warn!(%error, "can't send an admin reply");
    }
}

/// One connection: one request, one reply. An empty connection gets no reply.
async fn handle<S: Store + 'static>(
    stream: UnixStream,
    state: &AppState<S>,
    tokens: &MachineTokens,
) {
    let mut stream = BufReader::new(stream);
    let Some(parsed) = read_request(&mut stream).await else {
        return;
    };
    let reply = match parsed {
        Ok(request) => answer(request, state, tokens).await,
        Err(reply) => reply,
    };
    if let Err(error) = send(stream.get_mut(), &reply).await {
        tracing::warn!(%error, "can't send an admin reply");
    }
}

fn refused(message: String) -> Reply {
    tracing::warn!(reason = message, "refused an admin request");
    Reply::Failed {
        code: ExitCode::BadInput,
        message,
    }
}

async fn send(stream: &mut UnixStream, reply: &Reply) -> io::Result<()> {
    let mut line = serde_json::to_vec(reply)?;
    line.push(b'\n');
    timeout(CLIENT_TIMEOUT, async {
        stream.write_all(&line).await?;
        stream.shutdown().await
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

/// Carries a request out. Nothing here logs a token.
async fn answer<S: Store + 'static>(
    request: Request,
    state: &AppState<S>,
    tokens: &MachineTokens,
) -> Reply {
    match request {
        Request::ExpireAll {} => expire_all(state).await,
        Request::RotateToken { machine } => {
            match tokens::rotate(&state.config().machine_tokens, tokens, &machine) {
                Ok(token) => {
                    tracing::info!(%machine, "rotated a machine token");
                    Reply::Rotated { token }
                }
                Err(error) => failed(error.exit_code(), &error),
            }
        }
        Request::ArchivableEvents { limit, from } => {
            archivable_events(state, from.as_ref(), limit).await
        }
        Request::DeleteArchivedEvents { ids } => delete_archived_events(state, &ids).await,
    }
}

/// `archive-events select` on the running server, by `musterd`'s clock, which the clock
/// guard must trust as it must for a write: the cut-off comes from it.
async fn archivable_events<S: Store + 'static>(
    state: &AppState<S>,
    from: Option<&TaskId>,
    limit: NonZeroU32,
) -> Reply {
    if state.vitals().clock() == ClockState::BehindFeed {
        return Reply::Failed {
            code: ExitCode::Busy,
            message: "the clock is behind the change feed; archiving is refused".to_owned(),
        };
    }
    let store = state.store();
    match store.archivable_events(state.now(), from, limit).await {
        Ok(batch) => {
            let batch = match fit_reply(batch) {
                Ok(fitted) => fitted,
                Err(error) => return failed(error.exit_code(), &error),
            };
            tracing::info!(
                events = batch.events.len(),
                cutoff = %batch.cutoff,
                has_more = batch.has_more,
                "selected archivable events"
            );
            Reply::ArchivableEvents {
                cutoff: batch.cutoff,
                events: batch.events,
                has_more: batch.has_more,
                next: batch.next,
            }
        }
        Err(error) => failed(error.exit_code(), &error),
    }
}

/// The first of `batch`'s events that fit in [`REPLY_BATCH`], and where the rest start: at the
/// first task of those left out, since a batch is in the order of its events' times and the next
/// one goes by task. The first event is there up to [`MAX_EVENT`], or the job would never get past
/// it; a longer one is [`StoreError::EventTooLarge`].
fn fit_reply(mut batch: ArchivableEvents) -> Result<ArchivableEvents, StoreError> {
    // The reply's envelope (`{"archivable_events":{"cutoff":...}}`) is far below this.
    const ENVELOPE: u64 = 1024;
    let mut used = ENVELOPE;
    let mut fits = 0;
    for event in &batch.events {
        let bytes = json_len(event);
        used = used.saturating_add(bytes).saturating_add(1);
        if fits != 0 && used > REPLY_BATCH {
            break;
        }
        if bytes > MAX_EVENT {
            let id = event.id.clone();
            return Err(StoreError::EventTooLarge { id, bytes });
        }
        fits += 1;
    }
    let left = batch.events[fits..].iter();
    // An event of no task is less than any: the next batch then starts over.
    if let Some(first) = left.map(|event| event.task.as_ref().map(|t| &t.id)).min() {
        batch.next = first.cloned();
        batch.has_more = true;
    }
    batch.events.truncate(fits);
    Ok(batch)
}

/// How long `event` is as JSON, counted without holding it.
fn json_len(event: &HistoryEntry) -> u64 {
    struct Count(u64);
    impl io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
            self.0 = self.0.saturating_add(len);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, event).map_or(u64::MAX, |()| count.0)
}

/// `archive-events delete` on the running server: computes one cut-off from `musterd`'s clock
/// before deleting and respects the clock guard.
async fn delete_archived_events<S: Store + 'static>(state: &AppState<S>, ids: &[EventId]) -> Reply {
    if state.vitals().clock() == ClockState::BehindFeed {
        return Reply::Failed {
            code: ExitCode::Busy,
            message: "the clock is behind the change feed; writes are refused".to_owned(),
        };
    }
    match state.store().delete_archived_events(state.now(), ids).await {
        Ok(deleted) => {
            tracing::info!(deleted, requested = ids.len(), "deleted archived events");
            Reply::ArchivedEventsDeleted { deleted }
        }
        Err(error) => failed(error.exit_code(), &error),
    }
}

/// `expire-all` on the running server: a write, so the clock guard refuses it as it refuses
/// the API's writes.
async fn expire_all<S: Store + 'static>(state: &AppState<S>) -> Reply {
    if state.vitals().clock() == ClockState::BehindFeed {
        return Reply::Failed {
            code: ExitCode::Busy,
            message: "the clock is behind the change feed; writes are refused".to_owned(),
        };
    }
    match state.store().expire_all(state.now()).await {
        Ok(ended) => {
            tracing::info!(claims = ended.len(), "expired every claim");
            Reply::Expired {
                claims: ended.into_iter().map(ExpiredClaim::from).collect(),
            }
        }
        Err(StoreError::ExpireAllStopped { ended, source }) => Reply::Stopped {
            code: source.exit_code(),
            message: logged(&*source),
            claims: ended.into_iter().map(ExpiredClaim::from).collect(),
        },
        Err(error) => failed(error.exit_code(), &error),
    }
}

/// The reply for a request that failed, with why ([`logged`]).
fn failed(code: ExitCode, error: &(dyn std::error::Error + 'static)) -> Reply {
    Reply::Failed {
        code,
        message: logged(error),
    }
}

/// The error and its causes, which are also logged.
fn logged(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        message.push_str(": ");
        message.push_str(&next.to_string());
        cause = next.source();
    }
    tracing::error!(error = message, "an admin request failed");
    message
}

// ---- The client ---------------------------------------------------------------------

/// Sends `request` to the server listening on `path` and reads its reply.
///
/// # Errors
/// [`SocketError::NotRunning`] when the socket is unreachable and the lock is free.
pub(crate) async fn ask(path: &Path, request: &Request) -> Result<Reply, SocketError> {
    let stream = UnixStream::connect(path)
        .await
        .map_err(|source| connect_error(path, source))?;
    timeout(REPLY_TIMEOUT, exchange(stream, path, request))
        .await
        .map_err(|_| SocketError::TimedOut)?
}

fn connect_error(socket: &Path, source: io::Error) -> SocketError {
    let path = socket.to_owned();
    match source.kind() {
        // macOS also returns ConnectionRefused when the accept queue is full.
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => match probe(socket) {
            Ok(Probe::Stopped) => SocketError::NotRunning { path, source },
            Ok(Probe::Running) => SocketError::Exchange { path, source },
            Err(error) => error,
        },
        // The listener closed with our connection queued, or its queue is full on Linux.
        io::ErrorKind::ConnectionReset | io::ErrorKind::WouldBlock => {
            SocketError::Exchange { path, source }
        }
        _ => SocketError::Unknown { path, source },
    }
}

async fn exchange(
    mut stream: UnixStream,
    path: &Path,
    request: &Request,
) -> Result<Reply, SocketError> {
    let failed = |source| SocketError::Exchange {
        path: path.to_owned(),
        source,
    };
    let mut line = serde_json::to_vec(request).map_err(SocketError::Malformed)?;
    line.push(b'\n');
    stream.write_all(&line).await.map_err(failed)?;
    let mut reply = Vec::new();
    BufReader::new(stream)
        .take(MAX_REPLY)
        .read_until(b'\n', &mut reply)
        .await
        .map_err(failed)?;
    if !reply.ends_with(b"\n") {
        return Err(SocketError::NoReply);
    }
    serde_json::from_slice(&reply).map_err(SocketError::Malformed)
}

#[cfg(test)]
mod tests {
    use std::fs::{File, TryLockError};

    use jiff::Timestamp;
    use muster_core::HistoryEntry;
    use muster_store::{ArchivableEvents, StoreError};

    use super::{LockHolder, bind, claim, socket_path};

    /// An event whose body is `text` `n` times.
    fn event_of(text: &str, n: usize) -> muster_core::HistoryEntry {
        serde_json::from_value(serde_json::json!({
            "id": format!("e{n}"),
            "task": null,
            "actor": {"system": "admin"},
            "verb": "expired",
            "before": null,
            "after": {"body": text.repeat(n)},
            "at": "2024-01-01T00:00:00Z",
        }))
        .unwrap()
    }

    /// What [`super::fit_reply`] leaves of a batch of `events`, the last there is.
    fn fitted(events: Vec<HistoryEntry>) -> Result<(Vec<HistoryEntry>, bool), StoreError> {
        let batch = ArchivableEvents {
            cutoff: Timestamp::UNIX_EPOCH,
            events,
            has_more: false,
            next: None,
        };
        super::fit_reply(batch).map(|batch| (batch.events, batch.has_more))
    }

    /// `archive-events select` answers only the events that fit in one reply, and says more
    /// are left; an event longer than that goes alone, never an empty page.
    #[test]
    fn an_archive_reply_keeps_to_the_reply_limit() {
        let event = |n: usize| event_of("x", n);
        let six = 6 * 1024 * 1024;
        let (events, more) = fitted(vec![event(six), event(six), event(six)]).unwrap();
        assert_eq!((events.len(), more), (2, true));
        let (events, more) = fitted(vec![event(10), event(10)]).unwrap();
        assert_eq!((events.len(), more), (2, false));
        assert_eq!(fitted(Vec::new()).unwrap(), (Vec::new(), false));
        let large = event(17 * 1024 * 1024);
        let (events, more) = fitted(vec![large.clone(), event(10)]).unwrap();
        assert_eq!((events, more), (vec![large], true));
    }

    /// The batch after one cut short starts at the first task of the events left out, whose times
    /// needn't be in the tasks' order, and not where the store would have gone on.
    #[test]
    fn a_reply_cut_short_goes_on_from_the_first_task_it_left_out() {
        let of = |task: Option<u32>| {
            let mut event = event_of("x", 9 * 1024 * 1024);
            event.task = task.map(|n| muster_core::EventTask {
                id: format!("uwb-{n}").parse().unwrap(),
                position: serde_json::from_value(serde_json::json!({"task_rev": 1, "seq": 0}))
                    .unwrap(),
            });
            event
        };
        let next = |tasks: [Option<u32>; 3]| {
            let batch = ArchivableEvents {
                cutoff: Timestamp::UNIX_EPOCH,
                events: tasks.map(of).to_vec(),
                has_more: true,
                next: Some("uwb-9".parse().unwrap()),
            };
            let batch = super::fit_reply(batch).unwrap();
            assert_eq!((batch.events.len(), batch.has_more), (1, true));
            batch.next.map(|task| task.to_string())
        };
        assert_eq!(next([Some(1), Some(7), Some(3)]).unwrap(), "uwb-3");
        assert_eq!(next([Some(1), Some(7), None]), None);
    }

    /// An event whose JSON is over [`super::MAX_EVENT`] is refused by name before `musterd`
    /// writes that JSON out, which its unit's memory can't hold (GitHub #530); the events before
    /// it are answered first, and text that JSON at most doubles always fits.
    #[test]
    fn an_event_too_long_as_json_is_refused_by_name() {
        let controls = event_of("\u{1}", 22 * 1024 * 1024);
        let written = u64::try_from(serde_json::to_vec(&controls).unwrap().len()).unwrap();
        assert!(written > super::MAX_EVENT);
        let small = event_of("x", 10);
        let (events, more) = fitted(vec![small.clone(), controls.clone()]).unwrap();
        assert_eq!((events, more), (vec![small], true));
        match fitted(vec![controls]) {
            Err(StoreError::EventTooLarge { id, bytes }) => {
                assert_eq!((id.as_str(), bytes), ("e23068672", written));
            }
            other => panic!("not refused: {:?}", other.map(|(events, _)| events.len())),
        }
        let newlines = event_of("\n", 60 * 1024 * 1024);
        let (events, _) = fitted(vec![newlines]).unwrap();
        assert_eq!(events.len(), 1);
    }

    /// The store ends a slow selection before `musterd admin` stops waiting for the reply, so
    /// that the job's error is the store's.
    #[test]
    fn a_selection_ends_before_its_client_gives_up() {
        assert!(
            muster_store::ARCHIVE_SELECT_TIMEOUT + super::CLIENT_TIMEOUT < super::REPLY_TIMEOUT
        );
    }

    /// So does the delete, which has two such transactions: the check of every id and the one
    /// batch that a request's ids come to (about 170 of SurrealDB's own, in `MAX_REQUEST`).
    #[test]
    fn a_delete_ends_before_its_client_gives_up() {
        assert!(
            2 * muster_store::ARCHIVE_DELETE_TIMEOUT + super::CLIENT_TIMEOUT < super::REPLY_TIMEOUT
        );
    }

    #[tokio::test]
    async fn dropping_the_guard_unlocks_even_with_a_duplicate_descriptor() {
        let directory = tempfile::tempdir().unwrap();
        let path = socket_path(directory.path());
        let lock = claim(&path, LockHolder::Server).await.unwrap();
        // Like a descriptor inherited across fork, a clone shares the open file description.
        let inherited = lock.0.try_clone().unwrap();
        let independent = File::open(path.with_added_extension("lock")).unwrap();
        assert!(matches!(
            independent.try_lock_shared(),
            Err(TryLockError::WouldBlock)
        ));

        drop(lock);
        independent.try_lock_shared().unwrap();
        drop(inherited);
    }

    /// A server waiting for the lock must never get it while the old socket file is still
    /// there: it would then replace that file, and the old server's cleanup could unlink
    /// the new server's socket. A blocked waiter looks the moment it gets the lock.
    #[tokio::test]
    async fn the_lock_is_released_only_after_the_socket_file_is_gone() {
        let directory = tempfile::tempdir().unwrap();
        let path = socket_path(directory.path());
        for _ in 0..200 {
            let bound = bind(&path).await.unwrap();
            assert!(path.exists());
            let waiter = File::open(path.with_added_extension("lock")).unwrap();
            // The waiter is shut out until the server lets go.
            assert!(matches!(waiter.try_lock(), Err(TryLockError::WouldBlock)));
            let (started, start) = std::sync::mpsc::channel();
            let socket = path.clone();
            let observer = std::thread::spawn(move || {
                started.send(()).unwrap();
                waiter.lock().unwrap();
                std::fs::symlink_metadata(&socket).is_ok()
            });
            start.recv().unwrap();
            drop(bound);
            assert!(
                !observer.join().unwrap(),
                "the lock was free while the socket file remained"
            );
        }
    }
}
