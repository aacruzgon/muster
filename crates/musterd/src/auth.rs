//! Who may talk to `musterd` (docs/security.md, "Who can reach what").
//!
//! Two checks guard every request, in this order:
//!
//! 1. **The Tailscale peer**, in `tailscale` mode. `musterd` asks the local Tailscale daemon who the connecting
//!    address is ([`WhoIs`]) and accepts only a node whose `Node.ComputedName` is in
//!    `allowed_peers` **and** whose `Node.User` is the owner's user ID. A node the daemon
//!    doesn't know is refused (exit 8), not mistaken for a slow daemon (exit 6). The owner
//!    is the user of the node `musterd` itself runs on, which the daemon reports for the
//!    bind address. On Linux ([`SocketWhoIs`]) every request is checked with no cache: a
//!    known peer's answer takes about half a millisecond (spike P0.8). On macOS
//!    ([`CliWhoIs`]) spawning `tailscale` costs 29–40 ms, so successful answers are cached
//!    per peer IP for [`CliWhoIs::DEFAULT_CACHE_TTL`] (5 s, bounded); failures and unknown
//!    peers are never cached.
//! 2. **The machine token** (everything but `/healthz` and `/readyz`). The bearer token's
//!    SHA-256 is compared in constant time with the hashes in the token file, and names the
//!    machine. The `Muster-Agent` header's machine must be that machine.
//!
//! # The token file
//!
//! `~/.local/state/musterd/machine-tokens.toml` holds one lowercase-hex SHA-256 per machine,
//! of the bearer token's text as the CLI sends it:
//!
//! ```toml
//! [machines]
//! mac = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
//! debian = "60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752"
//! ```
//!
//! [`MachineTokens`] is shared and swappable ([`MachineTokens::replace`]), so `token rotate`
//! (D5) changes a hash in memory, and the old token stops working at once.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use muster_api::{
    HEADER_AGENT, HEADER_AGENT_KIND, HEADER_AGENT_LAUNCHER, HEADER_AGENT_MODEL,
    HEADER_AGENT_ORCHESTRATOR, HEADER_AGENT_PASSIVE, HEADER_AGENT_RUN, MAX_AGENT_LAUNCHER_LEN,
    MAX_AGENT_MODEL_LEN, MAX_AGENT_RUN_LEN,
};
use muster_core::{AgentId, AgentKind, ExitCode, Machine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::ApiError;

use crate::config::{Config, PeerCheck};

/// The paths that need no machine token: the health checks (docs/cli-and-api.md, "The HTTP
/// API"). They still come from an allowed peer.
pub const OPEN_PATHS: [&str; 2] = ["/healthz", "/readyz"];

/// How long a `WhoIs` question may take before the daemon counts as unreachable (exit 6).
/// A known peer's answer takes about 0.5 ms and a refusal about 365 ms (spike P0.8), and
/// the CLI waits 2.5 s for an answer (docs/concurrency.md, "Retries and timeouts"), so the server
/// stops waiting before the client has gone.
const WHOIS_TIMEOUT: Duration = Duration::from_secs(2);

/// The `LocalAPI`'s answer is a few kilobytes; more than this is not a `WhoIs` answer.
const WHOIS_MAX_BYTES: usize = 256 * 1024;

// ---- Machine tokens -----------------------------------------------------------------

/// The SHA-256 of a machine token. The server stores only these.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TokenHash([u8; 32]);

impl TokenHash {
    /// The hash of a token's text.
    pub fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }
}

impl fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TokenHash({})", hex::encode(self.0))
    }
}

impl fmt::Display for TokenHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

/// Text that isn't a token hash: 64 hexadecimal digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a token hash is 64 hexadecimal digits")]
pub struct BadTokenHash;

impl TryFrom<String> for TokenHash {
    type Error = BadTokenHash;
    fn try_from(text: String) -> Result<Self, BadTokenHash> {
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(&text, &mut bytes).map_err(|_| BadTokenHash)?;
        Ok(Self(bytes))
    }
}

impl From<TokenHash> for String {
    fn from(hash: TokenHash) -> Self {
        hash.to_string()
    }
}

/// The token file's text: a `[machines]` table of hashes.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenFile {
    machines: BTreeMap<Machine, TokenHash>,
}

/// Why the token file can't be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TokenFileError {
    /// The file couldn't be read.
    #[error("can't read {}", .path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: std::io::Error,
    },
    /// The file isn't a `[machines]` table of 64-digit hashes.
    #[error("invalid machine-token file")]
    Parse(#[from] toml::de::Error),
    /// `musterd` names server-generated events and may never authenticate a client.
    #[error("machine name musterd is reserved for the server")]
    ReservedMachine,
    /// The hashes couldn't be written as TOML.
    #[error("can't write the machine-token file")]
    Write(#[from] toml::ser::Error),
}

/// The machines' token hashes, shared by every request and replaceable while running.
#[derive(Debug, Default)]
pub struct MachineTokens {
    hashes: RwLock<BTreeMap<Machine, TokenHash>>,
}

impl MachineTokens {
    /// A set of hashes.
    pub fn new(hashes: impl IntoIterator<Item = (Machine, TokenHash)>) -> Self {
        Self {
            hashes: RwLock::new(hashes.into_iter().collect()),
        }
    }

    /// Reads the hashes from the text of a token file.
    ///
    /// # Errors
    /// When the text isn't a valid token file.
    pub fn parse(text: &str) -> Result<Self, TokenFileError> {
        let file: TokenFile = toml::from_str(text)?;
        if file
            .machines
            .keys()
            .any(|machine| machine.as_str() == "musterd")
        {
            return Err(TokenFileError::ReservedMachine);
        }
        Ok(Self::new(file.machines))
    }

    /// Reads the token file at `path`.
    ///
    /// # Errors
    /// When the file can't be read or isn't a valid token file.
    pub fn load(path: &Path) -> Result<Self, TokenFileError> {
        let text = std::fs::read_to_string(path).map_err(|source| TokenFileError::Read {
            path: path.to_owned(),
            source,
        })?;
        Self::parse(&text)
    }

    /// The token file's text, for `token rotate` to write.
    ///
    /// # Errors
    /// Never in practice; TOML can write any set of hashes.
    pub fn to_toml(&self) -> Result<String, TokenFileError> {
        let machines = self.read().clone();
        Ok(toml::to_string(&TokenFile { machines })?)
    }

    /// Sets a machine's hash, adding the machine if it is new. The machine's old token
    /// stops working at once.
    pub fn replace(&self, machine: Machine, hash: TokenHash) {
        self.write().insert(machine, hash);
    }

    /// The machines that have a hash.
    pub fn machines(&self) -> Vec<Machine> {
        self.read().keys().cloned().collect()
    }

    /// The machine whose token this is, if any. The presented token is hashed and compared
    /// with every machine's hash in constant time, with no early exit, so the time taken
    /// says nothing about which hash came closest.
    pub fn verify(&self, presented: &str) -> Option<Machine> {
        let presented = TokenHash::of(presented);
        let mut found = None;
        for (machine, hash) in self.read().iter() {
            if bool::from(hash.0.ct_eq(&presented.0)) {
                found = Some(machine.clone());
            }
        }
        found
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<Machine, TokenHash>> {
        // A panic while the lock was held can't leave the map half-written: inserts are
        // single calls. The data is good.
        self.hashes.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<Machine, TokenHash>> {
        self.hashes.write().unwrap_or_else(PoisonError::into_inner)
    }
}

// ---- Tailscale `WhoIs` ----------------------------------------------------------------

/// A Tailscale user ID: `Node.User`, which the control server sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UserId(pub i64);

/// What the Tailscale daemon says about a peer: the two fields `musterd` decides on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// `Node.ComputedName`, the short node name (`acruzdebian`).
    pub computed_name: String,
    /// `Node.User`, the node's owner, when the answer has one.
    pub user: Option<UserId>,
}

/// Why a `WhoIs` question wasn't answered with a peer.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WhoIsError {
    /// The daemon doesn't know the address (HTTP 404, or `peer not found` from the CLI):
    /// a refusal, not a failure.
    #[error("the daemon doesn't know the address")]
    UnknownPeer,
    /// The daemon couldn't be asked, didn't answer in time, or answered with an error.
    #[error("the Tailscale daemon is unreachable")]
    Unreachable(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The daemon's answer isn't a `WhoIs` answer.
    #[error("the Tailscale daemon's answer isn't a WhoIs answer")]
    Malformed(#[source] serde_json::Error),
}

/// Asks the local Tailscale daemon who a connecting address is. Implementations are
/// [`SocketWhoIs`] (Linux, the `LocalAPI` socket), [`CliWhoIs`] (macOS, the `tailscale`
/// client) and, for tests, [`FixedPeers`].
pub trait WhoIs: Send + Sync {
    /// The node that holds `peer`'s address.
    fn whois(
        &self,
        peer: SocketAddr,
    ) -> impl std::future::Future<Output = Result<Peer, WhoIsError>> + Send;
}

/// The parts of a `WhoIs` answer `musterd` reads. Other fields are ignored: the daemon owns
/// the shape.
#[derive(Debug, Deserialize)]
struct WhoIsAnswer {
    #[serde(rename = "Node")]
    node: WhoIsNode,
}

#[derive(Debug, Deserialize)]
struct WhoIsNode {
    #[serde(rename = "ComputedName")]
    computed_name: String,
    #[serde(rename = "User", default)]
    user: Option<UserId>,
}

/// Reads a `WhoIs` answer's JSON.
fn parse_whois(body: &[u8]) -> Result<Peer, WhoIsError> {
    let answer: WhoIsAnswer = serde_json::from_slice(body).map_err(WhoIsError::Malformed)?;
    Ok(Peer {
        computed_name: answer.node.computed_name,
        user: answer.node.user,
    })
}

fn unreachable_because(cause: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> WhoIsError {
    WhoIsError::Unreachable(cause.into())
}

/// The Tailscale daemon answered with an HTTP status that is neither 200 nor 404.
#[derive(Debug, thiserror::Error)]
#[error("the daemon answered HTTP {0}")]
struct DaemonStatus(u16);

/// A question that took longer than [`WHOIS_TIMEOUT`].
#[derive(Debug, thiserror::Error)]
#[error("no answer within {} s", WHOIS_TIMEOUT.as_secs())]
struct TimedOut;

/// `WhoIs` over the `LocalAPI` Unix socket, `/var/run/tailscale/tailscaled.sock`:
/// `GET /localapi/v0/whois?addr=<ip>:<port>` with `Host: local-tailscaled.sock` (with
/// `Host: localhost` the daemon answers 403). The socket is `srw-rw-rw-`, so any local
/// account can ask (docs/security.md).
#[derive(Debug, Clone)]
#[cfg(unix)]
pub struct SocketWhoIs {
    socket: PathBuf,
}

#[cfg(unix)]
impl SocketWhoIs {
    /// Where `tailscaled` keeps the `LocalAPI` socket on Linux.
    pub const DEFAULT_SOCKET: &'static str = "/var/run/tailscale/tailscaled.sock";

    /// Asks the daemon at `socket`.
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    async fn ask(&self, peer: SocketAddr) -> Result<Peer, WhoIsError> {
        let path = format!("/localapi/v0/whois?addr={peer}");
        parse_whois(&self.get(&path, WHOIS_MAX_BYTES).await?)
    }

    pub(crate) async fn get(
        &self,
        path: &str,
        max_bytes: usize,
    ) -> Result<hyper::body::Bytes, WhoIsError> {
        use http_body_util::{BodyExt, Empty, Limited};
        use hyper::body::Bytes;
        use hyper::{Request, StatusCode};
        use hyper_util::rt::TokioIo;

        let stream = tokio::net::UnixStream::connect(&self.socket)
            .await
            .map_err(unreachable_because)?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(unreachable_because)?;
        // The connection ends when `sender` is dropped, or on an error that the request
        // below reports.
        let driver = tokio::spawn(connection);

        let request = Request::builder()
            .uri(path)
            .header(hyper::header::HOST, "local-tailscaled.sock")
            .body(Empty::<Bytes>::new())
            .map_err(unreachable_because)?;
        let response = sender
            .send_request(request)
            .await
            .map_err(unreachable_because)?;
        let status = response.status();
        let outcome = match status {
            StatusCode::OK => Limited::new(response.into_body(), max_bytes)
                .collect()
                .await
                .map_err(unreachable_because)
                .map(http_body_util::Collected::to_bytes),
            // A 404 is a refusal, not a slow daemon (spike P0.8).
            StatusCode::NOT_FOUND => Err(WhoIsError::UnknownPeer),
            other => Err(unreachable_because(DaemonStatus(other.as_u16()))),
        };
        drop(sender);
        driver.abort();
        outcome
    }
}

#[cfg(unix)]
impl WhoIs for SocketWhoIs {
    async fn whois(&self, peer: SocketAddr) -> Result<Peer, WhoIsError> {
        tokio::time::timeout(WHOIS_TIMEOUT, self.ask(peer))
            .await
            .unwrap_or_else(|_| Err(unreachable_because(TimedOut)))
    }
}

#[derive(Debug)]
struct CachedPeer {
    peer: Peer,
    expires_at: Instant,
}

#[derive(Debug)]
struct PeerCache {
    ttl: Duration,
    capacity: usize,
    entries: BTreeMap<IpAddr, CachedPeer>,
}

impl PeerCache {
    fn new(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            capacity,
            entries: BTreeMap::new(),
        }
    }

    fn get(&mut self, ip: IpAddr, now: Instant) -> Option<Peer> {
        if self.ttl.is_zero() || self.capacity == 0 {
            return None;
        }
        match self.entries.get(&ip) {
            Some(entry) if entry.expires_at > now => Some(entry.peer.clone()),
            Some(_) => {
                self.entries.remove(&ip);
                None
            }
            None => None,
        }
    }

    fn insert(&mut self, ip: IpAddr, peer: Peer, now: Instant) {
        if self.ttl.is_zero() || self.capacity == 0 {
            return;
        }
        let Some(expires_at) = now.checked_add(self.ttl) else {
            return;
        };
        if !self.entries.contains_key(&ip) && self.entries.len() >= self.capacity {
            self.entries.retain(|_, entry| entry.expires_at > now);
            if self.entries.len() >= self.capacity
                && let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.expires_at)
                    .map(|(key, _)| *key)
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(ip, CachedPeer { peer, expires_at });
    }
}

/// `WhoIs` through the local client, `tailscale whois --json <ip>`: the Mac's Tailscale app
/// serves its local API on a TCP port with a same-user token, not on a socket any user can
/// read (docs/topology.md, "When something is down").
///
/// Running the client costs 29–40 ms per call, so successful answers are cached by peer IP
/// for [`Self::DEFAULT_CACHE_TTL`] (bounded to [`Self::DEFAULT_CACHE_CAPACITY`] entries).
/// Failures and [`WhoIsError::UnknownPeer`] are never cached (docs/security.md, "Who can
/// reach what").
#[derive(Debug, Clone)]
pub struct CliWhoIs {
    program: PathBuf,
    cache: Arc<Mutex<PeerCache>>,
}

impl CliWhoIs {
    /// How long a successful `tailscale whois` answer is kept per peer address.
    pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(5);

    /// Maximum number of peer addresses kept in the cache at once.
    pub const DEFAULT_CACHE_CAPACITY: usize = 256;

    /// Runs `program` (a `tailscale` binary), caching successful answers for
    /// [`Self::DEFAULT_CACHE_TTL`] up to [`Self::DEFAULT_CACHE_CAPACITY`] peers.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self::with_cache(
            program,
            Self::DEFAULT_CACHE_TTL,
            Self::DEFAULT_CACHE_CAPACITY,
        )
    }

    /// Runs `program` with an explicit cache TTL and maximum entry count. A zero TTL or
    /// zero capacity disables caching.
    pub fn with_cache(program: impl Into<PathBuf>, ttl: Duration, capacity: usize) -> Self {
        Self {
            program: program.into(),
            cache: Arc::new(Mutex::new(PeerCache::new(ttl, capacity))),
        }
    }

    async fn ask(&self, peer: SocketAddr) -> Result<Peer, WhoIsError> {
        let output = tokio::process::Command::new(&self.program)
            .args(["whois", "--json"])
            .arg(peer.ip().to_string())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(unreachable_because)?;
        if output.status.success() {
            return parse_whois(&output.stdout);
        }
        // The client exits 1 with `peer not found` for an address no node holds (P0.8).
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("peer not found") {
            Err(WhoIsError::UnknownPeer)
        } else {
            Err(unreachable_because(format!(
                "`tailscale whois` failed: {}",
                stderr.trim()
            )))
        }
    }
}

impl WhoIs for CliWhoIs {
    async fn whois(&self, peer: SocketAddr) -> Result<Peer, WhoIsError> {
        self.whois_at(peer, Instant::now).await
    }
}

impl CliWhoIs {
    /// [`WhoIs::whois`] with the cache's clock given, so tests can step it. The lock is
    /// never held across the client's run: a slow answer for one peer doesn't hold up the
    /// others.
    async fn whois_at(
        &self,
        peer: SocketAddr,
        now: impl Fn() -> Instant,
    ) -> Result<Peer, WhoIsError> {
        let ip = peer.ip();
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(ip, now())
        {
            return Ok(cached);
        }
        let outcome = tokio::time::timeout(WHOIS_TIMEOUT, self.ask(peer))
            .await
            .unwrap_or_else(|_| Err(unreachable_because(TimedOut)));
        if let Ok(found) = &outcome {
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(ip, found.clone(), now());
        }
        outcome
    }
}

/// The `WhoIs` this platform uses: the `LocalAPI` socket on Linux.
#[cfg(target_os = "linux")]
pub type LocalWhoIs = SocketWhoIs;
/// The `WhoIs` this platform uses: the local client everywhere but Linux.
#[cfg(not(target_os = "linux"))]
pub type LocalWhoIs = CliWhoIs;

/// The platform's `WhoIs`, asking where the Tailscale daemon is normally found.
#[cfg(target_os = "linux")]
pub fn local_whois() -> LocalWhoIs {
    SocketWhoIs::new(SocketWhoIs::DEFAULT_SOCKET)
}

/// The platform's `WhoIs`, asking where the Tailscale daemon is normally found.
#[cfg(not(target_os = "linux"))]
pub fn local_whois() -> LocalWhoIs {
    CliWhoIs::new("tailscale")
}

/// A `WhoIs` with fixed answers by address, for tests (also `musterd`'s own and C2's): an
/// address with no entry is one the daemon doesn't know.
#[derive(Debug, Clone, Default)]
pub struct FixedPeers {
    peers: BTreeMap<IpAddr, Result<Peer, FixedFailure>>,
}

/// A failure a [`FixedPeers`] entry can simulate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FixedFailure {
    /// The daemon can't be reached.
    Unreachable,
}

impl FixedPeers {
    /// No peers: every address is unknown.
    pub fn new() -> Self {
        Self::default()
    }

    /// An address held by a node of this name and owner.
    #[must_use]
    pub fn with(mut self, ip: IpAddr, computed_name: &str, user: Option<UserId>) -> Self {
        self.peers.insert(
            ip,
            Ok(Peer {
                computed_name: computed_name.to_owned(),
                user,
            }),
        );
        self
    }

    /// An address whose lookup fails the way an unreachable daemon does.
    #[must_use]
    pub fn failing(mut self, ip: IpAddr) -> Self {
        self.peers.insert(ip, Err(FixedFailure::Unreachable));
        self
    }
}

impl WhoIs for FixedPeers {
    #[expect(
        clippy::unused_async_trait_impl,
        reason = "a fixed answer, with nothing to await"
    )]
    async fn whois(&self, peer: SocketAddr) -> Result<Peer, WhoIsError> {
        match self.peers.get(&peer.ip()) {
            Some(Ok(found)) => Ok(found.clone()),
            Some(Err(FixedFailure::Unreachable)) => Err(unreachable_because("simulated failure")),
            None => Err(WhoIsError::UnknownPeer),
        }
    }
}

// ---- The decision -------------------------------------------------------------------

/// Why a request was refused or couldn't be judged.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AuthError {
    /// The request didn't come over a connection with a known peer address.
    #[error("no peer address")]
    NoPeerAddress,
    /// The peer's node isn't allowed: its name isn't listed, or its owner isn't the owner.
    #[error("peer {name:?} isn't allowed")]
    PeerRefused {
        /// The node's `ComputedName`.
        name: String,
    },
    /// The daemon doesn't know the peer's address.
    #[error("unknown peer")]
    UnknownPeer,
    /// The daemon couldn't tell who the peer or the server's own node is.
    #[error(transparent)]
    WhoIs(WhoIsError),
    /// The daemon doesn't know the server's own address, or its answer for it has no
    /// owner, so there is no owner to compare peers with.
    #[error("the server's own node has no owner")]
    NoOwner,
    /// No `Authorization: Bearer` header.
    #[error("missing bearer token")]
    MissingToken,
    /// An `Authorization` header that isn't `Bearer <token>`.
    #[error("malformed Authorization header")]
    MalformedAuthorization,
    /// A token no machine has.
    #[error("unknown machine token")]
    UnknownToken,
    /// A `/v1` request without a `Muster-Agent` header.
    #[error("missing {HEADER_AGENT} header")]
    MissingAgent,
    /// An agent header that doesn't parse: `Muster-Agent` isn't `machine:name`, or the
    /// kind isn't `claude`, `codex`, `agy`, `human` or `other`.
    #[error("malformed {0} header")]
    MalformedHeader(&'static str),
    /// `Muster-Agent-Passive` on a request that isn't a read: only a `GET` (or `HEAD`)
    /// may leave its agent unrecorded.
    #[error("{HEADER_AGENT_PASSIVE} on a request that isn't a read")]
    PassiveWrite,
    /// The agent's machine isn't the token's.
    #[error("agent {agent} isn't on the token's machine {token_machine}")]
    AgentMachineMismatch {
        /// The agent the header names.
        agent: AgentId,
        /// The machine the token belongs to.
        token_machine: Machine,
    },
}

impl AuthError {
    /// The exit code the error ends in: 8 for a refusal, 6 when the daemon can't be asked,
    /// 1 for a header that doesn't parse.
    pub const fn exit_code(&self) -> ExitCode {
        match self {
            Self::WhoIs(WhoIsError::Unreachable(_) | WhoIsError::Malformed(_)) | Self::NoOwner => {
                ExitCode::Unreachable
            }
            Self::MissingAgent | Self::MalformedHeader(_) | Self::PassiveWrite => {
                ExitCode::BadInput
            }
            Self::NoPeerAddress
            | Self::PeerRefused { .. }
            | Self::UnknownPeer
            | Self::WhoIs(WhoIsError::UnknownPeer)
            | Self::MissingToken
            | Self::MalformedAuthorization
            | Self::UnknownToken
            | Self::AgentMachineMismatch { .. } => ExitCode::Unauthorized,
        }
    }
}

impl From<AuthError> for ApiError {
    /// What a client is told. Refusals say no more than that: not which name or token was
    /// wrong, and not what the daemon said.
    fn from(e: AuthError) -> Self {
        let detail = match &e {
            AuthError::NoPeerAddress
            | AuthError::PeerRefused { .. }
            | AuthError::UnknownPeer
            | AuthError::WhoIs(WhoIsError::UnknownPeer) => "this node isn't allowed to use Muster",
            AuthError::MissingToken | AuthError::MalformedAuthorization => {
                "a machine token is required: Authorization: Bearer <token>"
            }
            AuthError::UnknownToken => "the machine token isn't valid",
            AuthError::AgentMachineMismatch { .. } => {
                "the agent's machine isn't the token's machine"
            }
            AuthError::WhoIs(_) | AuthError::NoOwner => "can't ask Tailscale who this node is",
            AuthError::MissingAgent => "the Muster-Agent header is required",
            AuthError::MalformedHeader(_) => "a Muster-Agent header is malformed",
            AuthError::PassiveWrite => "Muster-Agent-Passive is honoured only on a GET",
        };
        Self::new(e.exit_code(), detail)
    }
}

/// A request that passed both checks, put in the request's extensions for handlers and, on
/// the response, for the access log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// The machine whose token the request carried; none on an open path.
    pub machine: Option<Machine>,
    /// The agent the request names (`Muster-Agent`); its machine is `machine`. Always set
    /// on a `/v1` request.
    pub agent: Option<AgentId>,
    /// `Muster-Agent-Kind`.
    pub kind: Option<AgentKind>,
    /// `Muster-Agent-Model`.
    pub model: Option<String>,
    /// `Muster-Agent-Launcher`, what started the agent.
    pub launcher: Option<String>,
    /// `Muster-Agent-Run`, the launcher's id for the agent's run.
    pub run: Option<String>,
    /// `Muster-Agent-Orchestrator`, the agent that orchestrates this one; on any machine.
    pub orchestrator: Option<AgentId>,
    /// `Muster-Agent-Passive: true` on a read: the agent isn't recorded, so its record,
    /// `last_seen` included, stays as it was. Only a `GET` or `HEAD` may be passive.
    pub passive: bool,
}

/// The machine token check and, in Tailscale mode, the peer check.
#[derive(Debug)]
pub struct Auth<W> {
    tailscale: Option<TailscaleAuth<W>>,
    tokens: Arc<MachineTokens>,
}

impl<W: WhoIs> Auth<W> {
    /// The checks for a Tailscale server on `own_address` (its bind address), which
    /// accepts the nodes named in `allowed_peers` and the machines in `tokens`.
    pub fn new(
        whois: W,
        allowed_peers: &[String],
        own_address: SocketAddrV4,
        tokens: Arc<MachineTokens>,
    ) -> Self {
        Self {
            tailscale: Some(TailscaleAuth {
                whois,
                allowed_peers: allowed_peers.iter().cloned().collect(),
                own_address: SocketAddr::V4(own_address),
                owner: tokio::sync::OnceCell::new(),
            }),
            tokens,
        }
    }

    /// The checks for the configured listeners.
    pub fn for_config(whois: W, config: &Config, tokens: Arc<MachineTokens>) -> Self {
        match &config.peer_check {
            PeerCheck::Tailscale {
                bind,
                allowed_peers,
            } => Self::new(whois, allowed_peers, *bind, tokens),
            PeerCheck::Local { .. } | PeerCheck::Token { .. } => Self {
                tailscale: None,
                tokens,
            },
        }
    }

    /// The machine tokens, so `token rotate` can swap a hash.
    pub fn tokens(&self) -> &Arc<MachineTokens> {
        &self.tokens
    }

    /// In Tailscale mode, accepts a peer only if its node is allowed and owned by the owner.
    ///
    /// # Errors
    /// [`AuthError::PeerRefused`] or [`AuthError::UnknownPeer`] for a refusal;
    /// [`AuthError::WhoIs`] and [`AuthError::NoOwner`] when the daemon can't tell.
    pub async fn check_peer(&self, peer: SocketAddr) -> Result<(), AuthError> {
        match &self.tailscale {
            Some(tailscale) => tailscale.check_peer(peer).await,
            None => Ok(()),
        }
    }

    /// The machine a request's bearer token belongs to.
    ///
    /// # Errors
    /// When the header is missing or malformed, or the token is no machine's.
    pub fn check_token(&self, headers: &HeaderMap) -> Result<Machine, AuthError> {
        let value = headers
            .get(header::AUTHORIZATION)
            .ok_or(AuthError::MissingToken)?
            .to_str()
            .map_err(|_| AuthError::MalformedAuthorization)?;
        let token = bearer(value).ok_or(AuthError::MalformedAuthorization)?;
        self.tokens.verify(token).ok_or(AuthError::UnknownToken)
    }
}

#[derive(Debug)]
struct TailscaleAuth<W> {
    whois: W,
    allowed_peers: BTreeSet<String>,
    own_address: SocketAddr,
    owner: tokio::sync::OnceCell<UserId>,
}

impl<W: WhoIs> TailscaleAuth<W> {
    /// The owner's user ID: the user of this server's own node, asked once. A failed
    /// lookup isn't kept, so the next request asks again.
    async fn owner(&self) -> Result<UserId, AuthError> {
        self.owner
            .get_or_try_init(|| async {
                // The daemon not knowing the server's own address is the server's
                // misconfiguration (a bind that isn't this node's), not a refusal of the
                // caller.
                let own = self
                    .whois
                    .whois(self.own_address)
                    .await
                    .map_err(|e| match e {
                        WhoIsError::UnknownPeer => AuthError::NoOwner,
                        other => AuthError::WhoIs(other),
                    })?;
                own.user.ok_or(AuthError::NoOwner)
            })
            .await
            .copied()
    }

    async fn check_peer(&self, peer: SocketAddr) -> Result<(), AuthError> {
        let node = match self.whois.whois(peer).await {
            Ok(node) => node,
            Err(WhoIsError::UnknownPeer) => return Err(AuthError::UnknownPeer),
            Err(other) => return Err(AuthError::WhoIs(other)),
        };
        let owner = self.owner().await?;
        if self.allowed_peers.contains(&node.computed_name) && node.user == Some(owner) {
            Ok(())
        } else {
            Err(AuthError::PeerRefused {
                name: node.computed_name,
            })
        }
    }
}

/// The token in an `Authorization: Bearer <token>` value; the scheme is case-insensitive
/// (RFC 9110).
fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim_matches(' ');
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() && !token.contains(' '))
        .then_some(token)
}

/// What a `/v1` request says about its agent.
fn caller(
    headers: &HeaderMap,
    machine: &Machine,
    agent_required: bool,
) -> Result<Caller, AuthError> {
    let text = |name: &'static str| -> Result<Option<&str>, AuthError> {
        headers
            .get(name)
            .map(|value| value.to_str().map_err(|_| AuthError::MalformedHeader(name)))
            .transpose()
    };
    // Free text that is stored with the agent: longer than its bound, it is refused, not cut.
    let bounded = |name: &'static str, max: usize| -> Result<Option<String>, AuthError> {
        match text(name)? {
            Some(value) if value.len() > max => Err(AuthError::MalformedHeader(name)),
            value => Ok(value.map(str::to_owned)),
        }
    };
    let agent = match text(HEADER_AGENT)? {
        Some(text) => {
            let agent: AgentId = text
                .parse()
                .map_err(|_| AuthError::MalformedHeader(HEADER_AGENT))?;
            if agent.machine() != machine {
                return Err(AuthError::AgentMachineMismatch {
                    agent,
                    token_machine: machine.clone(),
                });
            }
            Some(agent)
        }
        None if agent_required => return Err(AuthError::MissingAgent),
        None => None,
    };
    let kind = text(HEADER_AGENT_KIND)?
        .map(|text| {
            serde_json::from_value(serde_json::Value::String(text.to_owned()))
                .map_err(|_| AuthError::MalformedHeader(HEADER_AGENT_KIND))
        })
        .transpose()?;
    let orchestrator = text(HEADER_AGENT_ORCHESTRATOR)?
        .map(|text| {
            text.parse()
                .map_err(|_| AuthError::MalformedHeader(HEADER_AGENT_ORCHESTRATOR))
        })
        .transpose()?;
    Ok(Caller {
        machine: Some(machine.clone()),
        agent,
        kind,
        model: bounded(HEADER_AGENT_MODEL, MAX_AGENT_MODEL_LEN)?,
        launcher: bounded(HEADER_AGENT_LAUNCHER, MAX_AGENT_LAUNCHER_LEN)?,
        run: bounded(HEADER_AGENT_RUN, MAX_AGENT_RUN_LEN)?,
        orchestrator,
        passive: false,
    })
}

/// Whether a request is a passive read (`Muster-Agent-Passive`, GitHub #218): `true` on a
/// `GET` or `HEAD` leaves its agent unrecorded, so a view can read as `<machine>:human`
/// without making the human look present. Absent, it is an ordinary request.
///
/// # Errors
/// [`AuthError::MalformedHeader`] for a value other than `true`;
/// [`AuthError::PassiveWrite`] on any other method, since nothing that writes may skip
/// recording its agent.
fn passive(headers: &HeaderMap, method: &Method) -> Result<bool, AuthError> {
    let Some(value) = headers.get(HEADER_AGENT_PASSIVE) else {
        return Ok(false);
    };
    if value.as_bytes() != b"true" {
        return Err(AuthError::MalformedHeader(HEADER_AGENT_PASSIVE));
    }
    if *method == Method::GET || *method == Method::HEAD {
        Ok(true)
    } else {
        Err(AuthError::PassiveWrite)
    }
}

/// The authentication middleware: the peer check on every request, then, off the
/// [`OPEN_PATHS`], the machine token and the agent header. A request that passes carries a
/// [`Caller`] in its extensions (and so does its response, for the access log).
pub async fn authenticate<W: WhoIs + 'static>(
    State(auth): State<Arc<Auth<W>>>,
    mut request: Request,
    next: Next,
) -> Response {
    let open = OPEN_PATHS.contains(&request.uri().path());
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    // The request isn't borrowed across the one `await`: its body isn't `Sync`.
    let peer_verdict = match peer {
        Some(peer) => auth.check_peer(peer).await,
        None if auth.tailscale.is_none() => Ok(()),
        None => Err(AuthError::NoPeerAddress),
    };
    let verdict = peer_verdict.and_then(|()| {
        if open {
            return Ok(Caller {
                machine: None,
                agent: None,
                kind: None,
                model: None,
                launcher: None,
                run: None,
                orchestrator: None,
                passive: false,
            });
        }
        let machine = auth.check_token(request.headers())?;
        let in_v1 = request.uri().path().starts_with("/v1/");
        let mut caller = caller(request.headers(), &machine, in_v1)?;
        caller.passive = passive(request.headers(), request.method())?;
        Ok(caller)
    });
    match verdict {
        Ok(caller) => {
            request.extensions_mut().insert(caller.clone());
            let mut response = next.run(request).await;
            response.extensions_mut().insert(caller);
            response
        }
        Err(refused) => {
            tracing::info!(error = %refused, "request refused");
            ApiError::from(refused).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed};
    use std::net::Ipv4Addr;

    fn machine(name: &str) -> Machine {
        name.parse().unwrap()
    }

    fn tokens() -> MachineTokens {
        MachineTokens::new([
            (machine("mac"), TokenHash::of("mac-token")),
            (machine("debian"), TokenHash::of("debian-token")),
        ])
    }

    // ---- tokens ----

    #[test]
    fn a_token_names_its_machine_and_nothing_else_is_accepted() {
        let t = tokens();
        assert_eq!(t.verify("mac-token"), Some(machine("mac")));
        assert_eq!(t.verify("debian-token"), Some(machine("debian")));
        for wrong in [
            "",
            "mac-toke",
            "mac-token ",
            "MAC-TOKEN",
            "mac-tokenx",
            "debian",
        ] {
            assert_eq!(t.verify(wrong), None, "{wrong:?}");
        }
        // A stored hash isn't itself a token.
        assert_eq!(t.verify(&TokenHash::of("mac-token").to_string()), None);
        assert_eq!(MachineTokens::default().verify("mac-token"), None);
    }

    #[test]
    fn replacing_a_hash_stops_the_old_token_at_once() {
        let t = tokens();
        t.replace(machine("mac"), TokenHash::of("rotated"));
        assert_eq!(t.verify("mac-token"), None);
        assert_eq!(t.verify("rotated"), Some(machine("mac")));
        assert_eq!(t.verify("debian-token"), Some(machine("debian")));
        t.replace(machine("laptop"), TokenHash::of("new"));
        assert_eq!(t.verify("new"), Some(machine("laptop")));
        assert_eq!(t.machines().len(), 3);
    }

    #[test]
    fn the_token_file_reads_hashes_and_writes_them_back() {
        let text = format!(
            "[machines]\nmac = \"{}\"\ndebian = \"{}\"\n",
            TokenHash::of("mac-token"),
            TokenHash::of("debian-token")
        );
        let t = MachineTokens::parse(&text).unwrap();
        assert_eq!(t.verify("mac-token"), Some(machine("mac")));
        let written = t.to_toml().unwrap();
        let again = MachineTokens::parse(&written).unwrap();
        assert_eq!(again.verify("debian-token"), Some(machine("debian")));
        assert_eq!(again.machines(), t.machines());
        // The file holds hashes: the token's text is nowhere in it.
        assert!(!written.contains("mac-token"));
    }

    #[test]
    fn the_known_sha256_of_a_token_is_what_the_file_holds() {
        // SHA-256("test"), so the file format is checked against an outside value.
        assert_eq!(
            TokenHash::of("test").to_string(),
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        );
    }

    #[test]
    fn a_bad_token_file_is_refused() {
        let good = TokenHash::of("x").to_string();
        for (why, text) in [
            ("not toml", "machines = ".to_owned()),
            (
                "an unknown key",
                format!("[machines]\nmac = \"{good}\"\n[extra]\n"),
            ),
            ("a short hash", "[machines]\nmac = \"abcd\"\n".to_owned()),
            (
                "a non-hex hash",
                format!("[machines]\nmac = \"{}\"\n", "z".repeat(64)),
            ),
            (
                "a bad machine name",
                format!("[machines]\n\"Mac Book\" = \"{good}\"\n"),
            ),
            (
                "a table that isn't machines",
                format!("[tokens]\nmac = \"{good}\"\n"),
            ),
        ] {
            assert!(
                matches!(MachineTokens::parse(&text), Err(TokenFileError::Parse(_))),
                "{why}"
            );
        }
        // An empty file is a valid file of no machines: nothing then authenticates.
        assert_eq!(MachineTokens::parse("[machines]\n").unwrap().machines(), []);
    }

    #[test]
    fn the_token_file_is_read_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-tokens.toml");
        std::fs::write(&path, tokens().to_toml().unwrap()).unwrap();
        assert_eq!(
            MachineTokens::load(&path).unwrap().verify("debian-token"),
            Some(machine("debian"))
        );
        let err = MachineTokens::load(&dir.path().join("absent.toml")).unwrap_err();
        assert!(matches!(err, TokenFileError::Read { .. }));
    }

    #[test]
    fn the_reserved_server_machine_refuses_the_entire_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine-tokens.toml");
        let text = format!(
            "[machines]\nmac = \"{}\"\nmusterd = \"{}\"\n",
            TokenHash::of("mac-token"),
            TokenHash::of("server-token")
        );
        std::fs::write(&path, &text).unwrap();
        for error in [
            MachineTokens::parse(&text).unwrap_err(),
            MachineTokens::load(&path).unwrap_err(),
        ] {
            assert!(matches!(error, TokenFileError::ReservedMachine), "{error}");
            assert_eq!(
                error.to_string(),
                "machine name musterd is reserved for the server"
            );
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 512,
            rng_algorithm: RngAlgorithm::ChaCha,
            rng_seed: RngSeed::Fixed(0x00D1),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// For any text: it verifies as a machine exactly when it is that machine's token.
        #[test]
        fn only_a_machines_own_token_verifies(candidate in "\\PC{0,40}") {
            let t = tokens();
            let expected = match candidate.as_str() {
                "mac-token" => Some(machine("mac")),
                "debian-token" => Some(machine("debian")),
                _ => None,
            };
            prop_assert_eq!(t.verify(&candidate), expected);
        }

        /// For any token and machine: a hash written to the file and read back verifies it.
        #[test]
        fn any_token_survives_the_file(token in "[ -~]{1,64}") {
            let t = MachineTokens::new([(machine("mac"), TokenHash::of(&token))]);
            let back = MachineTokens::parse(&t.to_toml().unwrap()).unwrap();
            prop_assert_eq!(back.verify(&token), Some(machine("mac")));
        }
    }

    // ---- the bearer header ----

    #[test]
    fn the_bearer_header_is_read_strictly() {
        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("bearer abc"), Some("abc"));
        assert_eq!(bearer("BEARER abc"), Some("abc"));
        for bad in [
            "Bearer",
            "Bearer ",
            "Basic abc",
            "abc",
            "Bearer a b",
            "Bearerabc",
            "",
        ] {
            assert_eq!(bearer(bad), None, "{bad:?}");
        }
    }

    // ---- the peer check ----

    const OWNER: UserId = UserId(1001);
    const STRANGER: UserId = UserId(2002);

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(100, 99, 23, last))
    }

    fn peer(last: u8) -> SocketAddr {
        SocketAddr::new(ip(last), 4000)
    }

    fn auth_with(peers: FixedPeers) -> Auth<FixedPeers> {
        Auth::new(
            peers,
            &["alans-macbook-pro".to_owned(), "acruzdebian".to_owned()],
            "100.99.23.103:7070".parse().unwrap(),
            Arc::new(tokens()),
        )
    }

    fn tailnet() -> FixedPeers {
        FixedPeers::new()
            // 103 is the PC, which `musterd` runs on: its owner is the owner.
            .with(ip(103), "acruzdebian", Some(OWNER))
            .with(ip(53), "alans-macbook-pro", Some(OWNER))
    }

    #[tokio::test]
    async fn an_allowed_name_with_the_owner_is_accepted() {
        let auth = auth_with(tailnet());
        auth.check_peer(peer(53)).await.unwrap();
        auth.check_peer(peer(103)).await.unwrap();
    }

    #[tokio::test]
    async fn a_node_is_refused_unless_both_its_name_and_its_owner_match() {
        let peers = tailnet()
            // Right name, someone else's node: a node shared into the tailnet.
            .with(ip(60), "alans-macbook-pro", Some(STRANGER))
            // Right name, no owner in the answer.
            .with(ip(61), "acruzdebian", None)
            // Owner's own node, but not one that is allowed.
            .with(ip(62), "iphone-13-pro-max", Some(OWNER))
            // A node that picked an allowed name with a case or suffix change.
            .with(ip(63), "Acruzdebian", Some(OWNER))
            .with(ip(64), "acruzdebian.tailnet.ts.net.", Some(OWNER));
        let auth = auth_with(peers);
        for last in [60, 61, 62, 63, 64] {
            let err = auth.check_peer(peer(last)).await.unwrap_err();
            assert!(
                matches!(err, AuthError::PeerRefused { .. }),
                "{last}: {err:?}"
            );
            assert_eq!(err.exit_code(), ExitCode::Unauthorized);
        }
    }

    #[tokio::test]
    async fn an_address_the_daemon_doesnt_know_is_refused_not_unreachable() {
        let auth = auth_with(tailnet());
        let err = auth.check_peer(peer(200)).await.unwrap_err();
        assert!(matches!(err, AuthError::UnknownPeer), "{err:?}");
        assert_eq!(err.exit_code(), ExitCode::Unauthorized);
    }

    #[tokio::test]
    async fn a_daemon_that_cant_be_asked_is_exit_6_and_never_a_pass() {
        let auth = auth_with(tailnet().failing(ip(70)));
        let err = auth.check_peer(peer(70)).await.unwrap_err();
        assert!(
            matches!(err, AuthError::WhoIs(WhoIsError::Unreachable(_))),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), ExitCode::Unreachable);

        // The daemon doesn't know the server's own address (a bind that isn't this node's):
        // no owner, so even an allowed peer fails, as the server's fault, not the caller's.
        let blind = auth_with(FixedPeers::new().with(ip(53), "alans-macbook-pro", Some(OWNER)));
        let err = blind.check_peer(peer(53)).await.unwrap_err();
        assert!(matches!(err, AuthError::NoOwner), "{err:?}");
        assert_eq!(err.exit_code(), ExitCode::Unreachable, "{err:?}");
        let broken = auth_with(
            FixedPeers::new()
                .with(ip(53), "alans-macbook-pro", Some(OWNER))
                .failing(ip(103)),
        );
        let err = broken.check_peer(peer(53)).await.unwrap_err();
        assert_eq!(err.exit_code(), ExitCode::Unreachable, "{err:?}");
        // The server's node has no owner in the answer.
        let ownerless = auth_with(
            FixedPeers::new()
                .with(ip(53), "alans-macbook-pro", Some(OWNER))
                .with(ip(103), "acruzdebian", None),
        );
        let err = ownerless.check_peer(peer(53)).await.unwrap_err();
        assert!(matches!(err, AuthError::NoOwner), "{err:?}");
        assert_eq!(err.exit_code(), ExitCode::Unreachable);
    }

    // ---- the token check and the agent ----

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn a_request_without_a_valid_bearer_token_is_refused_with_exit_8() {
        let auth = auth_with(tailnet());
        for (pairs, want) in [
            (vec![], "MissingToken"),
            (
                vec![("authorization", "Basic abc")],
                "MalformedAuthorization",
            ),
            (vec![("authorization", "Bearer")], "MalformedAuthorization"),
            (vec![("authorization", "Bearer nope")], "UnknownToken"),
        ] {
            let err = auth.check_token(&headers(&pairs)).unwrap_err();
            assert!(format!("{err:?}").starts_with(want), "{pairs:?}: {err:?}");
            assert_eq!(err.exit_code(), ExitCode::Unauthorized);
        }
        // Header text that isn't visible ASCII is malformed, not a panic.
        let mut odd = HeaderMap::new();
        odd.insert(
            "authorization",
            HeaderValue::from_bytes(b"Bearer \xff").unwrap(),
        );
        assert!(matches!(
            auth.check_token(&odd),
            Err(AuthError::MalformedAuthorization)
        ));
        assert_eq!(
            auth.check_token(&headers(&[("authorization", "Bearer mac-token")]))
                .unwrap(),
            machine("mac")
        );
    }

    #[test]
    fn the_agents_machine_must_be_the_tokens() {
        let mac = machine("mac");
        let ok = caller(
            &headers(&[
                ("muster-agent", "mac:w-build-3"),
                ("muster-agent-kind", "claude"),
                ("muster-agent-model", "opus"),
                ("muster-agent-launcher", "rex-agent"),
                ("muster-agent-run", "d1"),
                ("muster-agent-orchestrator", "debian:orch"),
            ]),
            &mac,
            true,
        )
        .unwrap();
        assert_eq!(ok.agent, Some("mac:w-build-3".parse().unwrap()));
        assert_eq!(ok.kind, Some(AgentKind::Claude));
        assert_eq!(ok.model.as_deref(), Some("opus"));
        assert_eq!(ok.launcher.as_deref(), Some("rex-agent"));
        assert_eq!(ok.run.as_deref(), Some("d1"));
        // The orchestrator may be on another machine than the token's.
        assert_eq!(ok.orchestrator, Some("debian:orch".parse().unwrap()));
        assert_eq!(ok.machine, Some(mac.clone()));

        let err = caller(&headers(&[("muster-agent", "debian:w1")]), &mac, true).unwrap_err();
        assert!(
            matches!(err, AuthError::AgentMachineMismatch { .. }),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), ExitCode::Unauthorized);
    }

    #[test]
    fn a_missing_or_malformed_agent_header_is_bad_input() {
        let mac = machine("mac");
        let err = caller(&HeaderMap::new(), &mac, true).unwrap_err();
        assert!(matches!(err, AuthError::MissingAgent));
        assert_eq!(err.exit_code(), ExitCode::BadInput);
        // Outside `/v1` (such as `/metrics`) the agent is optional.
        assert_eq!(caller(&HeaderMap::new(), &mac, false).unwrap().agent, None);
        for bad in ["w-build-3", "mac:", ":w1", "mac:w 1", "Mac:w1"] {
            let err = caller(&headers(&[("muster-agent", bad)]), &mac, true).unwrap_err();
            assert!(
                matches!(err, AuthError::MalformedHeader(_)),
                "{bad}: {err:?}"
            );
            assert_eq!(err.exit_code(), ExitCode::BadInput);
        }
        let err = caller(
            &headers(&[("muster-agent", "mac:w1"), ("muster-agent-kind", "robot")]),
            &mac,
            true,
        )
        .unwrap_err();
        assert!(
            matches!(err, AuthError::MalformedHeader("Muster-Agent-Kind")),
            "{err:?}"
        );
        // An orchestrator is an agent's whole id, never a bare name.
        for bad in ["orch", "mac:", "mac:o rch", "Mac:orch", ""] {
            let sent = headers(&[
                ("muster-agent", "mac:w1"),
                ("muster-agent-orchestrator", bad),
            ]);
            let err = caller(&sent, &mac, true).unwrap_err();
            assert!(
                matches!(err, AuthError::MalformedHeader("Muster-Agent-Orchestrator")),
                "{bad:?}: {err:?}"
            );
            assert_eq!(err.exit_code(), ExitCode::BadInput);
        }
    }

    #[test]
    fn a_model_launcher_or_run_past_its_bound_is_bad_input_and_at_it_is_kept() {
        let mac = machine("mac");
        for (header, max) in [
            ("Muster-Agent-Model", MAX_AGENT_MODEL_LEN),
            ("Muster-Agent-Launcher", MAX_AGENT_LAUNCHER_LEN),
            ("Muster-Agent-Run", MAX_AGENT_RUN_LEN),
        ] {
            let at = "r".repeat(max);
            let ok = caller(
                &headers(&[("muster-agent", "mac:w1"), (header, at.as_str())]),
                &mac,
                true,
            )
            .unwrap();
            assert_eq!(
                ok.model.or(ok.launcher).or(ok.run).as_deref(),
                Some(at.as_str()),
                "{header}"
            );
            let over = "r".repeat(max + 1);
            let err = caller(
                &headers(&[("muster-agent", "mac:w1"), (header, over.as_str())]),
                &mac,
                true,
            )
            .unwrap_err();
            assert!(
                matches!(err, AuthError::MalformedHeader(h) if h == header),
                "{header}: {err:?}"
            );
            assert_eq!(err.exit_code(), ExitCode::BadInput);
        }
    }

    #[test]
    fn only_a_read_may_be_passive_and_only_true_says_so() {
        let with = |value: &str| headers(&[("muster-agent-passive", value)]);
        assert!(!passive(&HeaderMap::new(), &Method::GET).unwrap());
        assert!(!passive(&HeaderMap::new(), &Method::POST).unwrap());
        assert!(passive(&with("true"), &Method::GET).unwrap());
        assert!(passive(&with("true"), &Method::HEAD).unwrap());
        for method in [Method::POST, Method::PATCH, Method::DELETE, Method::PUT] {
            let err = passive(&with("true"), &method).unwrap_err();
            assert!(matches!(err, AuthError::PassiveWrite), "{method}: {err:?}");
            assert_eq!(err.exit_code(), ExitCode::BadInput);
        }
        for bad in ["false", "TRUE", "1", "?1", "", "true "] {
            let err = passive(&with(bad), &Method::GET).unwrap_err();
            assert!(
                matches!(err, AuthError::MalformedHeader("Muster-Agent-Passive")),
                "{bad:?}: {err:?}"
            );
        }
    }

    #[test]
    fn refusals_say_no_more_than_that() {
        let refused = ApiError::from(AuthError::PeerRefused {
            name: "evil-node".into(),
        });
        assert!(!refused.problem().detail().contains("evil-node"));
        let unknown = ApiError::from(AuthError::UnknownToken);
        assert_eq!(unknown.problem().code(), ExitCode::Unauthorized);
    }

    // ---- `WhoIs` answers and the `LocalAPI` client ----

    /// The shape of a real answer (spike P0.8), with the values replaced.
    const ANSWER: &str = r#"{
        "Node": {
            "ID": 1, "StableID": "nABC", "Name": "alans-macbook-pro.tail.ts.net.",
            "User": 1001, "Key": "nodekey:00", "Addresses": ["100.120.115.53/32"],
            "Hostinfo": {"OS": "macOS", "Hostname": "Alan’s MacBook Pro"},
            "ComputedName": "alans-macbook-pro", "ComputedNameWithHost": "alans-macbook-pro"
        },
        "UserProfile": {"ID": 1001, "LoginName": "x@example.com"},
        "CapMap": null
    }"#;

    #[test]
    fn a_whois_answer_gives_the_name_and_owner_and_nothing_else_is_needed() {
        let peer = parse_whois(ANSWER.as_bytes()).unwrap();
        assert_eq!(peer.computed_name, "alans-macbook-pro");
        assert_eq!(peer.user, Some(UserId(1001)));

        // A shared node has an empty `Name`; the answer still parses by `ComputedName`.
        let shared = ANSWER.replace("alans-macbook-pro.tail.ts.net.", "");
        assert!(parse_whois(shared.as_bytes()).is_ok());
        let no_user = r#"{"Node": {"ComputedName": "x"}}"#;
        assert_eq!(parse_whois(no_user.as_bytes()).unwrap().user, None);

        for bad in [
            "",
            "{}",
            r#"{"Node": {}}"#,
            "not json",
            r#"{"Node": {"ComputedName": 5}}"#,
        ] {
            assert!(
                matches!(parse_whois(bad.as_bytes()), Err(WhoIsError::Malformed(_))),
                "{bad:?}"
            );
        }
    }

    /// A `LocalAPI` that answers each connection with `respond(request_head)`, on a socket in
    /// `dir`. Returns the heads it saw.
    #[cfg(unix)]
    fn fake_localapi(
        dir: &Path,
        respond: fn(&str) -> String,
    ) -> (PathBuf, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let path = dir.join("tailscaled.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read_exact(&mut byte).await.is_err() {
                        break;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let answer = respond(&head);
                log.lock().unwrap().push(head);
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (path, seen)
    }

    #[cfg(unix)]
    fn http(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_socket_client_sends_the_documented_request_and_reads_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, seen) = fake_localapi(dir.path(), |_| http("200 OK", ANSWER));
        let found = SocketWhoIs::new(socket)
            .whois("100.120.115.53:5555".parse().unwrap())
            .await
            .unwrap();
        assert_eq!(found.computed_name, "alans-macbook-pro");
        assert_eq!(found.user, Some(UserId(1001)));

        let heads = seen.lock().unwrap();
        let head = heads[0].to_lowercase();
        assert!(
            head.starts_with("get /localapi/v0/whois?addr=100.120.115.53:5555 http/1.1\r\n"),
            "{head}"
        );
        // With `Host: localhost` the daemon answers 403 (spike P0.8).
        assert!(
            head.contains("\r\nhost: local-tailscaled.sock\r\n"),
            "{head}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_404_is_a_refusal_and_any_other_failure_is_an_unreachable_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, _) = fake_localapi(dir.path(), |_| {
            http("404 Not Found", "no match for IP:port")
        });
        let whois = SocketWhoIs::new(socket);
        let peer = "203.0.113.7:1".parse().unwrap();
        assert!(matches!(
            whois.whois(peer).await,
            Err(WhoIsError::UnknownPeer)
        ));

        let dir = tempfile::tempdir().unwrap();
        let (socket, _) = fake_localapi(dir.path(), |_| http("403 Forbidden", "forbidden"));
        assert!(matches!(
            SocketWhoIs::new(socket).whois(peer).await,
            Err(WhoIsError::Unreachable(_))
        ));

        let dir = tempfile::tempdir().unwrap();
        let (socket, _) = fake_localapi(dir.path(), |_| http("200 OK", "<html>"));
        assert!(matches!(
            SocketWhoIs::new(socket).whois(peer).await,
            Err(WhoIsError::Malformed(_))
        ));

        // A daemon that accepts the connection and never answers: unreachable once the
        // timeout has passed, and before the CLI's own 2.5 s.
        let dir = tempfile::tempdir().unwrap();
        let silent = dir.path().join("silent.sock");
        let listener = tokio::net::UnixListener::bind(&silent).unwrap();
        let held = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                open.push(stream);
            }
        });
        let started = std::time::Instant::now();
        let asked = SocketWhoIs::new(&silent);
        let err = tokio::time::timeout(Duration::from_secs(60), asked.whois(peer))
            .await
            .expect("it gives up by itself")
            .unwrap_err();
        let waited = started.elapsed();
        assert!(matches!(err, WhoIsError::Unreachable(_)), "{err:?}");
        assert_eq!(WHOIS_TIMEOUT, Duration::from_secs(2));
        assert!(waited >= WHOIS_TIMEOUT, "gave up after {waited:?}");
        held.abort();

        // No daemon at all.
        let gone = SocketWhoIs::new(dir.path().join("absent.sock"));
        assert!(matches!(
            gone.whois(peer).await,
            Err(WhoIsError::Unreachable(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_cli_client_reads_stdout_and_tells_a_refusal_from_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| write_script(dir.path(), name, body);
        let peer: SocketAddr = "100.120.115.53:1".parse().unwrap();
        let ok = script("ok", &format!("cat <<'EOF'\n{ANSWER}\nEOF"));
        assert_eq!(
            CliWhoIs::new(ok).whois(peer).await.unwrap().computed_name,
            "alans-macbook-pro"
        );
        let unknown = script("unknown", "echo 'peer not found' >&2; exit 1");
        assert!(matches!(
            CliWhoIs::new(unknown).whois(peer).await,
            Err(WhoIsError::UnknownPeer)
        ));
        let failing = script("failing", "echo 'daemon is stopped' >&2; exit 1");
        assert!(matches!(
            CliWhoIs::new(failing).whois(peer).await,
            Err(WhoIsError::Unreachable(_))
        ));
        assert!(matches!(
            CliWhoIs::new(dir.path().join("absent")).whois(peer).await,
            Err(WhoIsError::Unreachable(_))
        ));
    }

    #[test]
    fn peer_cache_expires_at_exact_ttl_boundary_and_bounds_size() {
        let ttl = Duration::from_secs(5);
        let t0 = Instant::now();
        let peer_a = Peer {
            computed_name: "node-a".to_owned(),
            user: Some(OWNER),
        };
        let peer_b = Peer {
            computed_name: "node-b".to_owned(),
            user: Some(OWNER),
        };
        let peer_c = Peer {
            computed_name: "node-c".to_owned(),
            user: Some(OWNER),
        };

        let mut cache = PeerCache::new(ttl, 2);
        cache.insert(ip(1), peer_a.clone(), t0);
        // Strictly before expiry is a hit; at the exact expiry instant it is stale.
        assert_eq!(
            cache.get(ip(1), t0 + Duration::from_secs(4)),
            Some(peer_a.clone())
        );
        assert_eq!(cache.get(ip(1), t0 + ttl), None);
        assert!(cache.entries.is_empty(), "expired entry removed on lookup");

        // Capacity eviction drops the oldest entry (earliest expires_at).
        cache.insert(ip(1), peer_a.clone(), t0);
        cache.insert(ip(2), peer_b.clone(), t0 + Duration::from_secs(1));
        cache.insert(ip(3), peer_c.clone(), t0 + Duration::from_secs(2));
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.get(ip(1), t0 + Duration::from_secs(2)), None);
        assert_eq!(
            cache.get(ip(2), t0 + Duration::from_secs(2)),
            Some(peer_b.clone())
        );
        assert_eq!(
            cache.get(ip(3), t0 + Duration::from_secs(2)),
            Some(peer_c.clone())
        );

        // Updating an existing key at capacity does not evict the other live entry. ip(3)
        // is the later of the two to expire, so evicting the soonest would drop ip(2).
        cache.insert(ip(3), peer_c.clone(), t0 + Duration::from_secs(3));
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(
            cache.get(ip(2), t0 + Duration::from_secs(3)),
            Some(peer_b.clone())
        );

        // Expired entries are pruned before evicting a live one: at t0 + 7s, ip(2) (expires
        // at t0 + 6s) is expired while ip(3) (expires at t0 + 8s) is still live.
        cache.insert(ip(1), peer_a.clone(), t0 + Duration::from_secs(7));
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.get(ip(3), t0 + Duration::from_secs(7)), Some(peer_c));
        assert_eq!(
            cache.get(ip(1), t0 + Duration::from_secs(7)),
            Some(peer_a.clone())
        );

        // A full cache of expired entries is emptied, not trimmed by one.
        let mut stale = PeerCache::new(ttl, 3);
        for last in 1..=3 {
            stale.insert(ip(last), peer_a.clone(), t0);
        }
        stale.insert(ip(4), peer_b, t0 + ttl);
        assert_eq!(stale.entries.len(), 1);

        // Zero TTL or zero capacity disables caching.
        let mut no_ttl = PeerCache::new(Duration::ZERO, 8);
        no_ttl.insert(ip(1), peer_a.clone(), t0);
        assert_eq!(no_ttl.get(ip(1), t0), None);
        let mut no_cap = PeerCache::new(ttl, 0);
        no_cap.insert(ip(1), peer_a, t0);
        assert_eq!(no_cap.get(ip(1), t0), None);
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        // Not `std::fs::write`: running the script could then fail with "text file busy".
        muster_testkit::script::write_executable(&path, &format!("#!/bin/sh\n{body}\n"));
        path
    }

    #[cfg(unix)]
    fn call_count(path: &Path) -> usize {
        std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_cli_client_caches_successful_peers_within_ttl() {
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("calls");
        let script = write_script(
            dir.path(),
            "tailscale",
            &format!(
                r#"echo "$3" >> '{count}'
printf '{{"Node": {{"ComputedName": "node-%s", "User": 1001}}}}\n' "$3""#,
                count = count_file.display(),
            ),
        );

        let whois = CliWhoIs::with_cache(&script, Duration::from_secs(60), 16);

        // Repeated requests from one peer (even from different ephemeral ports) hit the cache.
        let p1_a: SocketAddr = "100.120.115.53:1000".parse().unwrap();
        let p1_b: SocketAddr = "100.120.115.53:1001".parse().unwrap();
        let p2: SocketAddr = "100.99.23.103:2000".parse().unwrap();

        assert_eq!(
            whois.whois(p1_a).await.unwrap().computed_name,
            "node-100.120.115.53"
        );
        assert_eq!(
            whois.whois(p1_b).await.unwrap().computed_name,
            "node-100.120.115.53"
        );
        assert_eq!(call_count(&count_file), 1);

        // A second peer causes a second call, and both peers then serve from cache.
        assert_eq!(
            whois.whois(p2).await.unwrap().computed_name,
            "node-100.99.23.103"
        );
        assert_eq!(
            whois.whois(p1_a).await.unwrap().computed_name,
            "node-100.120.115.53"
        );
        assert_eq!(
            whois.whois(p2).await.unwrap().computed_name,
            "node-100.99.23.103"
        );
        assert_eq!(call_count(&count_file), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_cli_client_does_not_cache_unknown_peers_or_errors() {
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("calls");
        let mode_file = dir.path().join("mode");
        std::fs::write(&mode_file, "unknown").unwrap();
        let script = write_script(
            dir.path(),
            "tailscale",
            &format!(
                r#"echo "$3" >> '{count}'
mode="$(cat '{mode}')"
case "$mode" in
  ok)
    printf '{{"Node": {{"ComputedName": "node-%s", "User": 1001}}}}\n' "$3"
    ;;
  unknown)
    echo 'peer not found' >&2
    exit 1
    ;;
  fail)
    echo 'daemon is stopped' >&2
    exit 1
    ;;
  malformed)
    echo 'not json'
    ;;
esac"#,
                count = count_file.display(),
                mode = mode_file.display(),
            ),
        );

        let whois = CliWhoIs::with_cache(&script, Duration::from_secs(60), 16);

        // UnknownPeer is never cached, so a newly joined node is accepted right away.
        let p3: SocketAddr = "100.99.23.200:3000".parse().unwrap();
        assert!(matches!(
            whois.whois(p3).await,
            Err(WhoIsError::UnknownPeer)
        ));
        assert!(matches!(
            whois.whois(p3).await,
            Err(WhoIsError::UnknownPeer)
        ));
        assert_eq!(call_count(&count_file), 2);

        std::fs::write(&mode_file, "ok").unwrap();
        assert_eq!(
            whois.whois(p3).await.unwrap().computed_name,
            "node-100.99.23.200"
        );
        assert_eq!(call_count(&count_file), 3);
        // Once it succeeds, the answer is cached.
        assert_eq!(
            whois.whois(p3).await.unwrap().computed_name,
            "node-100.99.23.200"
        );
        assert_eq!(call_count(&count_file), 3);

        // Unreachable and Malformed errors are never cached either.
        let p4: SocketAddr = "100.99.23.201:3000".parse().unwrap();
        std::fs::write(&mode_file, "fail").unwrap();
        assert!(matches!(
            whois.whois(p4).await,
            Err(WhoIsError::Unreachable(_))
        ));
        assert!(matches!(
            whois.whois(p4).await,
            Err(WhoIsError::Unreachable(_))
        ));
        assert_eq!(call_count(&count_file), 5);

        std::fs::write(&mode_file, "malformed").unwrap();
        assert!(matches!(
            whois.whois(p4).await,
            Err(WhoIsError::Malformed(_))
        ));
        assert!(matches!(
            whois.whois(p4).await,
            Err(WhoIsError::Malformed(_))
        ));
        assert_eq!(call_count(&count_file), 7);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_cli_client_asks_again_at_the_default_ttl_and_keeps_256_peers() {
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("calls");
        let script = write_script(
            dir.path(),
            "tailscale",
            &format!(
                r#"echo x >> '{count}'
n=$(wc -l < '{count}' | tr -d ' ')
printf '{{"Node": {{"ComputedName": "call-%s", "User": 1001}}}}\n' "$n""#,
                count = count_file.display(),
            ),
        );

        // `new`, so the defaults are what is tested; the clock is stepped by hand.
        let whois = CliWhoIs::new(&script);
        let ttl = CliWhoIs::DEFAULT_CACHE_TTL;
        assert_eq!(ttl, Duration::from_secs(5), "docs/security.md says 5 s");
        let t0 = Instant::now();
        let clock = std::cell::Cell::new(t0);
        let now = || clock.get();
        let addr: SocketAddr = "100.120.115.53:1000".parse().unwrap();

        assert_eq!(
            whois.whois_at(addr, now).await.unwrap().computed_name,
            "call-1"
        );
        assert_eq!(call_count(&count_file), 1);
        // Just before the TTL ends, the answer is still the cached one.
        clock.set(t0 + ttl.checked_sub(Duration::from_nanos(1)).unwrap());
        assert_eq!(
            whois.whois_at(addr, now).await.unwrap().computed_name,
            "call-1"
        );
        assert_eq!(call_count(&count_file), 1);
        // At the instant it ends, the client is asked again, and its answer is kept.
        clock.set(t0 + ttl);
        assert_eq!(
            whois.whois_at(addr, now).await.unwrap().computed_name,
            "call-2"
        );
        assert_eq!(call_count(&count_file), 2);
        clock.set(t0 + ttl + Duration::from_secs(1));
        assert_eq!(
            whois.whois_at(addr, now).await.unwrap().computed_name,
            "call-2"
        );
        assert_eq!(call_count(&count_file), 2);

        // The default bound: 257 live peers leave 256 in the cache.
        let mut cache = whois.cache.lock().unwrap();
        for n in 0..=256_u16 {
            let [hi, lo] = n.to_be_bytes();
            let peer = Peer {
                computed_name: format!("node-{n}"),
                user: Some(OWNER),
            };
            cache.insert(IpAddr::from([100, 64, hi, lo]), peer, t0 + ttl);
        }
        assert_eq!(cache.entries.len(), 256);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_cli_client_bounds_its_cache_size() {
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("calls");
        let script = write_script(
            dir.path(),
            "tailscale",
            &format!(
                r#"echo "$3" >> '{count}'
printf '{{"Node": {{"ComputedName": "node-%s", "User": 1001}}}}\n' "$3""#,
                count = count_file.display(),
            ),
        );

        let whois = CliWhoIs::with_cache(&script, Duration::from_secs(60), 2);
        let a: SocketAddr = "100.99.23.1:1000".parse().unwrap();
        let b: SocketAddr = "100.99.23.2:1000".parse().unwrap();
        let c: SocketAddr = "100.99.23.3:1000".parse().unwrap();

        whois.whois(a).await.unwrap();
        whois.whois(b).await.unwrap();
        whois.whois(c).await.unwrap();
        assert_eq!(call_count(&count_file), 3);

        // B and C remain cached; A was evicted.
        whois.whois(b).await.unwrap();
        whois.whois(c).await.unwrap();
        assert_eq!(call_count(&count_file), 3);

        whois.whois(a).await.unwrap();
        assert_eq!(call_count(&count_file), 4);
    }
}
