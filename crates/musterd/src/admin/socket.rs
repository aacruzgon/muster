//! The admin socket, `$XDG_RUNTIME_DIR/musterd/admin.sock`, between `musterd admin` and the
//! running server (docs/cli-and-api.md, "Administration").
//!
//! **Who may use it.** The socket is mode 600 in a directory of mode 700, so only the user
//! `musterd` runs as (and root) can connect. Nothing else authenticates a request.
//!
//! **The protocol** is one JSON line each way: a request ([`Request`]), then a reply
//! ([`Reply`]), and the connection closes. The two ends are the same binary, so it has no
//! version of its own: a `musterd admin` newer than the running server gets a refusal for a
//! request that server doesn't know.
//!
//! **"Running" means the socket accepts a connection** ([`probe`]), answered or not, so a
//! server that hangs still counts: `migrate` and `expire-all --direct` refuse. So does a
//! connection reset by a listener closing mid-connect, or refused for a full accept queue
//! on Linux. A socket file that nothing listens on, left by a server that was killed,
//! doesn't.

use std::convert::Infallible;
use std::fs::{self, DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use muster_core::{AgentId, ExitCode, Machine, TaskId};
use muster_store::Store;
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
/// The longest reply `musterd admin` reads: `expire-all` names every claim it ended.
const MAX_REPLY: u64 = 16 * 1024 * 1024;
/// How long the server waits for a request, and then for its reply to be taken, so a client
/// that stops talking can't hold the socket.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long `musterd admin` waits for a reply: far above `expire-all`'s store deadline.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a server that found the socket held by another process looks again.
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
}

/// What the server answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Reply {
    /// The claims `expire-all` ended, in task id order.
    Expired {
        /// Each claim's task and holder.
        claims: Vec<ExpiredClaim>,
    },
    /// The machine's new token. It is nowhere else: the server keeps only its hash.
    Rotated {
        /// The token. Its `Debug` doesn't print it.
        token: MachineToken,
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

/// Why the socket couldn't be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum SocketError {
    /// There is no runtime directory to look for the socket in.
    #[error(
        "XDG_RUNTIME_DIR isn't set to an absolute path, so musterd's admin socket can't be found"
    )]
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
    /// The connection failed in a way that doesn't say whether a server is there.
    #[error("can't tell whether musterd listens on {}", .path.display())]
    Unknown {
        /// The socket.
        path: PathBuf,
        /// What the connection failed with.
        #[source]
        source: io::Error,
    },
    /// The server couldn't set the socket up.
    #[error("can't set up the admin socket at {}", .path.display())]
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
            | Self::NotASocket(_) => ExitCode::BadInput,
        }
    }
}

/// Whether something listens on a socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    /// A connection was accepted, or failed in a way that shows a listener was there
    /// ([`listener_was_there`]).
    Answers,
    /// There is no socket, or nothing listens on it.
    Silent,
}

/// Whether a connection to `path` shows that no server is there, rather than leaving it
/// open.
fn nothing_listens(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// Whether a connect failure still proves a listener was bound at `path`:
///
/// - `ConnectionReset` (`ECONNRESET`): the listener closed before accepting a connection
///   that `connect()` already queued (tokio's `UnixStream::connect` surfaces the kernel's
///   `SO_ERROR` after `poll_write_ready`).
/// - `WouldBlock` (`EAGAIN` on Linux): the listener's accept backlog is full (for example,
///   a hung server that stopped accepting).
///
/// Neither happens when nothing listens (`NotFound`/`ConnectionRefused`), on a non-socket
/// (caught before connecting), or on a permission failure (`PermissionDenied`). macOS
/// refuses a connect to a full accept queue with `ECONNREFUSED`, so there a hung server
/// whose queue has filled reads as [`Probe::Silent`].
fn listener_was_there(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::WouldBlock
    )
}

/// Whether something listens on `path`.
///
/// Checks the file type before connecting: a regular file, directory or symlink at `path`
/// fails with [`SocketError::NotASocket`] on every platform (on macOS `connect()` on a
/// non-socket fails with an error [`nothing_listens`] doesn't match, rather than
/// `ECONNREFUSED`).
///
/// A peer reset mid-connect (`ECONNRESET`) or full accept backlog (`WouldBlock`) counts as
/// [`Probe::Answers`]: both prove a listener was bound there, so commands that require
/// `musterd` stopped keep refusing with "stop `musterd` first" and [`claim`] waits for the
/// stopping server instead of failing startup.
///
/// # Errors
/// [`SocketError::NotASocket`] when `path` exists and isn't a Unix socket;
/// [`SocketError::Unknown`] when reading metadata or connecting fails in a way that doesn't
/// say, such as a permission refused: a caller that needs `musterd` stopped must not read
/// that as stopped.
pub(crate) async fn probe(path: &Path) -> Result<Probe, SocketError> {
    match fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => {}
        Ok(_) => return Err(SocketError::NotASocket(path.to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Probe::Silent),
        Err(source) => {
            return Err(SocketError::Unknown {
                path: path.to_owned(),
                source,
            });
        }
    }
    match UnixStream::connect(path).await {
        Ok(_) => Ok(Probe::Answers),
        Err(error) if listener_was_there(&error) => Ok(Probe::Answers),
        Err(error) if nothing_listens(&error) => Ok(Probe::Silent),
        Err(source) => Err(SocketError::Unknown {
            path: path.to_owned(),
            source,
        }),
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

/// Binds the socket at `path`, mode 600 in a directory of mode 700, replacing a socket that
/// nothing listens on. While another process listens there, it waits, looking again every
/// second: a live server's socket is never taken from it.
async fn claim(path: &Path) -> Result<(UnixListener, SocketFile), SocketError> {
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
        fs::set_permissions(directory, Permissions::from_mode(0o700)).map_err(setup)?;
    }
    let mut warned = false;
    while probe(path).await? == Probe::Answers {
        if !warned {
            tracing::warn!(
                socket = %path.display(),
                "another process listens on the admin socket; waiting for it to stop"
            );
            warned = true;
        }
        sleep(HELD_RETRY).await;
    }
    match fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => match fs::remove_file(path) {
            Ok(()) => {}
            // A stopping server's `SocketFile` removed it since the metadata was read.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(setup(error)),
        },
        Ok(_) => return Err(SocketError::NotASocket(path.to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(setup(error)),
    }
    let listener = UnixListener::bind(path).map_err(setup)?;
    // The directory already keeps others out between the bind and this.
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(setup)?;
    let file = SocketFile {
        identity: SocketFile::identity(path).map_err(setup)?,
        path: path.to_owned(),
    };
    Ok((listener, file))
}

/// A bound admin socket, holding both the listener and the [`SocketFile`] guard that
/// removes the socket on drop unless another file has taken its place.
#[derive(Debug)]
pub(crate) struct BoundSocket {
    // Fields drop in declaration order. Unlink while the listener is still open so a
    // new server can't replace the socket between the old guard's check and unlink.
    _file: SocketFile,
    listener: UnixListener,
}

/// Binds the admin socket at `path`, replacing a stale socket and waiting while another
/// live process holds it.
///
/// # Errors
/// When the socket can't be set up or a non-socket file sits at `path`.
pub(crate) async fn bind(path: &Path) -> Result<BoundSocket, SocketError> {
    let (listener, file) = claim(path).await?;
    tracing::info!(socket = %path.display(), "admin socket listening");
    Ok(BoundSocket {
        listener,
        _file: file,
    })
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

/// Serves the admin socket at `path` until the future is dropped, which removes the socket.
/// Requests are served one at a time, so two rotations never write the token file at once.
///
/// # Errors
/// When the socket can't be set up. Once it listens, it returns only by being dropped.
#[cfg(test)]
pub(crate) async fn serve<S: Store + 'static>(
    path: &Path,
    state: AppState<S>,
    tokens: Arc<MachineTokens>,
) -> Result<(), SocketError> {
    let bound = bind(path).await?;
    match bound.serve(state, tokens).await {}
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

/// One connection while `musterd` is still starting: a probe gets nothing and sees the
/// socket as running; a valid request is answered "starting" (exit 6); a malformed request
/// is still refused with exit 1.
async fn handle_starting(stream: UnixStream) {
    let mut stream = BufReader::new(stream);
    let Some(parsed) = read_request(&mut stream).await else {
        return;
    };
    let reply = match parsed {
        Ok(Request::ExpireAll {} | Request::RotateToken { .. }) => Reply::Failed {
            code: ExitCode::Unreachable,
            message: "musterd is still starting; the database isn't ready yet".to_owned(),
        },
        Err(reply) => reply,
    };
    if let Err(error) = send(stream.get_mut(), &reply).await {
        tracing::warn!(%error, "can't send an admin reply");
    }
}

/// One connection: one request, one reply. A connection that closes without sending
/// anything is a [`probe`], and gets none.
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
                claims: ended
                    .into_iter()
                    .map(|lease| ExpiredClaim {
                        task: lease.task,
                        holder: lease.holder,
                    })
                    .collect(),
            }
        }
        Err(error) => failed(error.exit_code(), &error),
    }
}

/// The reply for a request that failed, with the error and its causes, which are also
/// logged.
fn failed(code: ExitCode, error: &(dyn std::error::Error + 'static)) -> Reply {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        message.push_str(": ");
        message.push_str(&next.to_string());
        cause = next.source();
    }
    tracing::error!(error = message, "an admin request failed");
    Reply::Failed { code, message }
}

// ---- The client ---------------------------------------------------------------------

/// Sends `request` to the server listening on `path` and reads its reply.
///
/// # Errors
/// [`SocketError::NotRunning`] when nothing listens there; the other variants when the
/// exchange fails.
pub(crate) async fn ask(path: &Path, request: &Request) -> Result<Reply, SocketError> {
    let stream = UnixStream::connect(path).await.map_err(|source| {
        let path = path.to_owned();
        if nothing_listens(&source) {
            SocketError::NotRunning { path, source }
        } else if listener_was_there(&source) {
            SocketError::Exchange { path, source }
        } else {
            SocketError::Unknown { path, source }
        }
    })?;
    timeout(REPLY_TIMEOUT, exchange(stream, path, request))
        .await
        .map_err(|_| SocketError::TimedOut)?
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
