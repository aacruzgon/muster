//! The fault proxy: a small TCP proxy between a client and a server (usually a
//! [`ScratchServer`](crate::surreal::ScratchServer)) that delays, drops and cuts connections on
//! command (docs/testing.md, "Fault injection").
//!
//! A [`FaultProxy`] listens on a free loopback port and forwards each connection to its
//! upstream. The controls take effect during a run, on connections already open as well as new
//! ones:
//!
//! - [`FaultProxy::delay`]: every chunk of traffic, in both directions, waits that long, or until
//!   the delay is removed.
//! - [`FaultProxy::drop_traffic`]: forwarding stops. What the endpoints send piles up, in the
//!   proxy and the sockets' buffers, and nothing arrives until [`FaultProxy::forward`]; the
//!   connections stay open, so both sides see a silent peer, not a closed one.
//! - [`FaultProxy::cut_all`]: every connection is closed now.
//! - [`FaultProxy::lose_answer`]: the answer to one request is lost. The connection that sends
//!   the [`Request`] is cut when the server's answer to it arrives, before any of it is
//!   forwarded: the server finished the request, and the client never hears of it. This is the
//!   lost answer of docs/testing.md, by construction, whatever else the connection sends.
//! - [`FaultProxy::cut_after`]: the connection that sends the [`Request`] is closed as soon as
//!   the request has been forwarded in full, and nothing it sends after it is: a byte cut keyed
//!   on the request, so what else the connection sends can't move it.
//! - [`FaultProxy::cut_short`]: the same, but the request's last byte is kept back, so the
//!   server never has all of it.
//! - [`FaultProxy::cut_next_after`]: the next connection to send data is closed after `bytes`
//!   bytes of what its client sends, counted from the first byte it sends once armed. Those
//!   bytes reach the server and nothing after them does; the client is closed at once, so a
//!   write that was sent in full gets no answer, and a write cut short is never whole.
//! - [`FaultProxy::disarm`]: an armed cut, of either kind, that hasn't fired never will.
//! - [`FaultProxy::start_gated`]: stops a matching request before its last bytes go through,
//!   until the test releases it. A cut on the same chunk takes priority.
//!
//! An armed cut fires once, on one connection. A cut decides before it forwards: the
//! connection is marked cut before the last bytes of a [`FaultProxy::cut_next_after`] reach the
//! server, and a [`FaultProxy::lose_answer`] knows its request before it forwards it, so an
//! answer the server sends quickly is never forwarded ahead of the cut. Every wait that a cut
//! can end polls the cut first.
//!
//! A cut closes the client's side immediately and keeps the server's side open for a short
//! grace (300 ms, or what [`FaultProxy::cut_grace`] sets), discarding what the server says, so
//! a server that was handed a whole request can finish it: the client loses the answer, not the
//! write. Only within the grace: SurrealDB 4.0.1 cancels a request still running when its
//! WebSocket closes, so a write that takes longer is not committed (measured in T1's audit: a
//! request that took 250 ms committed, one that took 400 ms did not). That matters to
//! [`FaultProxy::cut_after`] and [`FaultProxy::cut_next_after`] only: an answer lost by
//! [`FaultProxy::lose_answer`] was already sent.
//!
//! The proxy and its connections stop when the handle is dropped.

mod wire;

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, sleep, timeout};

use wire::{Frame, Frames, rpc_fields};

/// How long a cut keeps the server's side of the connection open, unless
/// [`FaultProxy::cut_grace`] sets another.
const CUT_GRACE: Duration = Duration::from_millis(300);
/// The size of the buffer each direction reads into.
const CHUNK: usize = 16 * 1024;
/// How many of the last bytes a client sent are kept, so a [`Request::containing`] needle
/// split across two reads is still found. Longer needles are refused.
const WINDOW: usize = 1024;

/// The request a [`FaultProxy::lose_answer`], a [`FaultProxy::cut_after`] or a
/// [`FaultProxy::cut_short`] targets: the first one a connection sends after the arming that
/// matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request(Target);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Containing(Vec<u8>),
    SurrealRpc {
        method: String,
        /// Bytes the request's frame must carry, as well.
        text: Option<Vec<u8>>,
    },
}

impl Request {
    /// A request of a protocol that answers one request at a time on a connection, as HTTP/1.1
    /// does, whose bytes contain `needle`: its request line, say
    /// `POST /v1/tasks/uwb-1/notes`. Its answer is the next bytes the server sends on that
    /// connection, so the needle must be in the request before the server can answer it (the
    /// head of an HTTP request, not the end of its body).
    ///
    /// # Panics
    ///
    /// When `needle` is empty or longer than 1 KiB.
    pub fn containing(needle: impl AsRef<[u8]>) -> Self {
        let needle = needle.as_ref().to_vec();
        assert!(
            !needle.is_empty() && needle.len() <= WINDOW,
            "a needle of 1 to {WINDOW} bytes"
        );
        Self(Target::Containing(needle))
    }

    /// A SurrealDB RPC over WebSocket whose method is `method`: `commit`, say, for the commit
    /// of a client-side transaction. Its answer is the server's message carrying the same
    /// `id`; what the server sends before it, such as the answer to the SDK's own `ping`,
    /// is forwarded.
    pub fn surreal_rpc(method: &str) -> Self {
        Self(Target::SurrealRpc {
            method: method.to_owned(),
            text: None,
        })
    }

    /// A SurrealDB `query` RPC whose frame carries `text`, a part of its query as written: a
    /// migration's request, say, told apart from the reads the runner sends around it. The
    /// text must lie in the first 4 KiB of the frame.
    ///
    /// # Panics
    ///
    /// When `text` is empty or longer than 1 KiB.
    pub fn surreal_query(text: &str) -> Self {
        assert!(
            !text.is_empty() && text.len() <= WINDOW,
            "a text of 1 to {WINDOW} bytes"
        );
        Self(Target::SurrealRpc {
            method: "query".to_owned(),
            text: Some(text.as_bytes().to_vec()),
        })
    }
}

/// What the controls set, watched by every connection.
#[derive(Debug, Clone, Copy)]
struct Control {
    delay: Duration,
    dropping: bool,
    /// Bumped by `cut_all`; a connection that started in an earlier epoch is cut.
    epoch: u64,
    /// How long a cut keeps the server's side of the connection open.
    cut_grace: Duration,
}

/// An armed cut, waiting for a connection to claim it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Cut {
    AfterBytes(usize),
    Answer(Target),
    AfterRequest(Target),
    /// Before the request's last byte.
    ShortOf(Target),
}

/// The armed cut, and the serial of the latest arming or disarming: a connection that claimed a
/// cut fires it only while its serial is the latest.
#[derive(Debug, Default)]
struct Arming {
    serial: u64,
    armed: Option<Cut>,
}

#[derive(Debug)]
struct Shared {
    upstream: SocketAddr,
    control: watch::Sender<Control>,
    arming: Mutex<Arming>,
    connections: AtomicU64,
    bytes_from_client: AtomicU64,
    bytes_from_server: AtomicU64,
    cuts: AtomicU64,
    lost: Mutex<Vec<Vec<u8>>>,
    gate: Option<Arc<RequestGate>>,
}

/// Holds matching requests before forwarding their last bytes. Each matching chunk consumes
/// one permit. Use separate connections to hold several requests independently.
#[derive(Debug)]
pub struct RequestGate {
    target: Target,
    permits: Semaphore,
    arrived: AtomicU64,
    forwarded: AtomicU64,
}

impl RequestGate {
    /// Allows this many held chunks through.
    pub fn release(&self, count: usize) {
        self.permits.add_permits(count);
    }

    /// Matching chunks received from clients, including chunks still held.
    pub fn arrived(&self) -> u64 {
        self.arrived.load(Ordering::SeqCst)
    }

    /// Matching chunks written in full to the upstream socket.
    pub fn forwarded(&self) -> u64 {
        self.forwarded.load(Ordering::SeqCst)
    }

    async fn wait(&self) {
        self.arrived.fetch_add(1, Ordering::SeqCst);
        self.permits
            .acquire()
            .await
            .expect("gate never closes")
            .forget();
    }
}

impl Shared {
    fn arming(&self) -> std::sync::MutexGuard<'_, Arming> {
        self.arming.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn arm(&self, cut: Option<Cut>) {
        let mut arming = self.arming();
        arming.serial += 1;
        arming.armed = cut;
    }
}

/// A fault-injecting TCP proxy. Dropping the handle stops it and closes every connection.
#[derive(Debug)]
pub struct FaultProxy {
    addr: SocketAddr,
    shared: Arc<Shared>,
    accept: JoinHandle<()>,
}

impl FaultProxy {
    /// Starts a proxy on a free loopback port, forwarding to `upstream`.
    ///
    /// # Errors
    ///
    /// When the port can't be bound.
    pub async fn start(upstream: SocketAddr) -> io::Result<Self> {
        Self::bind(upstream, None).await
    }

    /// Starts a proxy that holds chunks matching `request` until the test releases them.
    ///
    /// # Errors
    ///
    /// When the port can't be bound.
    pub async fn start_gated(
        upstream: SocketAddr,
        request: Request,
    ) -> io::Result<(Self, Arc<RequestGate>)> {
        let gate = Arc::new(RequestGate {
            target: request.0,
            permits: Semaphore::new(0),
            arrived: AtomicU64::new(0),
            forwarded: AtomicU64::new(0),
        });
        let proxy = Self::bind(upstream, Some(Arc::clone(&gate))).await?;
        Ok((proxy, gate))
    }

    async fn bind(upstream: SocketAddr, gate: Option<Arc<RequestGate>>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let (control, _) = watch::channel(Control {
            delay: Duration::ZERO,
            dropping: false,
            epoch: 0,
            cut_grace: CUT_GRACE,
        });
        let shared = Arc::new(Shared {
            upstream,
            control,
            arming: Mutex::new(Arming::default()),
            connections: AtomicU64::new(0),
            bytes_from_client: AtomicU64::new(0),
            bytes_from_server: AtomicU64::new(0),
            cuts: AtomicU64::new(0),
            lost: Mutex::new(Vec::new()),
            gate,
        });
        let accept = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Ok(Self {
            addr,
            shared,
            accept,
        })
    }

    /// The proxy's address: what the client connects to.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The address as `host:port`, the form the SDK's `Ws` engine takes.
    pub fn address(&self) -> String {
        self.addr.to_string()
    }

    /// Delays every chunk, both ways, by `by`. `Duration::ZERO` removes the delay. A chunk that
    /// already waits goes by the new delay, counted from when it came.
    pub fn delay(&self, by: Duration) {
        self.shared.control.send_modify(|c| c.delay = by);
    }

    /// Stops forwarding, in both directions, on every connection, until [`FaultProxy::forward`].
    pub fn drop_traffic(&self) {
        self.shared.control.send_modify(|c| c.dropping = true);
    }

    /// Forwards normally again: ends [`FaultProxy::drop_traffic`] and removes the delay.
    /// Traffic held meanwhile is delivered. An armed cut stays armed.
    pub fn forward(&self) {
        self.shared.control.send_modify(|c| {
            c.dropping = false;
            c.delay = Duration::ZERO;
        });
    }

    /// Sets how long a cut keeps the server's side of its connection open, in place of 300 ms,
    /// for the cuts made from now on. A test whose request must finish within the grace sets one
    /// that a loaded machine can't outrun.
    pub fn cut_grace(&self, grace: Duration) {
        self.shared.control.send_modify(|c| c.cut_grace = grace);
    }

    /// Closes every connection open now. Later connections work normally.
    pub fn cut_all(&self) {
        self.shared.control.send_modify(|c| c.epoch += 1);
    }

    /// Arms a lost answer: the first connection to send `request` (a new one, or one already
    /// open) is cut when the server's answer to it arrives, before any of the answer is
    /// forwarded. The answer is kept, for [`FaultProxy::lost_answers`]. Arming again replaces
    /// an armed cut that hasn't fired.
    pub fn lose_answer(&self, request: Request) {
        self.shared.arm(Some(Cut::Answer(request.0)));
    }

    /// Arms a cut after a request: the first connection to send `request` (a new one, or one
    /// already open) is closed as soon as all of it has been forwarded, before anything it
    /// sends after it. For a [`Request::surreal_rpc`] or a [`Request::surreal_query`] that is
    /// the end of its frame; for a [`Request::containing`], the needle's last byte. The server
    /// is handed the whole request and keeps its side for the grace; the client gets no
    /// answer. Arming again replaces an armed cut that hasn't fired.
    pub fn cut_after(&self, request: Request) {
        self.shared.arm(Some(Cut::AfterRequest(request.0)));
    }

    /// Arms a cut inside a request: as [`FaultProxy::cut_after`], but the request's last byte
    /// is never forwarded, so the server is left with a request that isn't whole, whatever else
    /// the connection sends before it.
    pub fn cut_short(&self, request: Request) {
        self.shared.arm(Some(Cut::ShortOf(request.0)));
    }

    /// Arms one cut: the next connection to send data (a new one, or one already open) is
    /// closed once `bytes` bytes of what it sends have been forwarded. `0` cuts it before any
    /// of it is forwarded. Arming again replaces an armed cut that hasn't fired.
    pub fn cut_next_after(&self, bytes: usize) {
        self.shared.arm(Some(Cut::AfterBytes(bytes)));
    }

    /// Disarms the armed cut, and one a connection has claimed and not fired yet: nothing is
    /// cut until the next arming. How a test makes sure its retry goes through.
    pub fn disarm(&self) {
        self.shared.arm(None);
    }

    /// Whether a cut is armed and no connection has claimed it yet.
    pub fn cut_is_armed(&self) -> bool {
        self.shared.arming().armed.is_some()
    }

    /// The answers [`FaultProxy::lose_answer`] has lost, oldest first: what the server had
    /// sent of each when the connection was cut. For [`Request::containing`] that is the first
    /// read of the answer (an HTTP status line and what came with it); for
    /// [`Request::surreal_rpc`], the answer's frame as far as it had come.
    pub fn lost_answers(&self) -> Vec<Vec<u8>> {
        self.shared
            .lost
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Connections accepted so far.
    pub fn connections(&self) -> u64 {
        self.shared.connections.load(Ordering::SeqCst)
    }

    /// Bytes read from clients so far, forwarded or not.
    pub fn bytes_from_client(&self) -> u64 {
        self.shared.bytes_from_client.load(Ordering::SeqCst)
    }

    /// Bytes read from the server so far, forwarded or not.
    pub fn bytes_from_server(&self) -> u64 {
        self.shared.bytes_from_server.load(Ordering::SeqCst)
    }

    /// Connections the proxy has cut, by [`FaultProxy::cut_all`] or an armed cut.
    pub fn cuts(&self) -> u64 {
        self.shared.cuts.load(Ordering::SeqCst)
    }
}

impl Drop for FaultProxy {
    fn drop(&mut self) {
        // Aborting the accept loop drops its `JoinSet`, which aborts every connection task.
        self.accept.abort();
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((client, _)) = accepted else { continue };
                shared.connections.fetch_add(1, Ordering::SeqCst);
                connections.spawn(serve(client, Arc::clone(&shared)));
            }
            // Reap finished connections so the set doesn't grow.
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    ClientToServer,
    ServerToClient,
}

/// The answer a connection waits for, once it has sent the request of a claimed
/// [`FaultProxy::lose_answer`]: written by the client's direction before it forwards the
/// request, read by the server's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Awaited {
    serial: u64,
    /// The RPC id of the answer; `None` for the next bytes the server sends.
    id: Option<i64>,
}

async fn serve(client: TcpStream, shared: Arc<Shared>) {
    let Ok(server) = TcpStream::connect(shared.upstream).await else {
        return; // the client sees the connection close
    };
    let (client_read, client_write) = client.into_split();
    let (server_read, server_write) = server.into_split();
    let mut control = shared.control.subscribe();
    let born = control.borrow().epoch;
    let (cut_tx, cut_rx) = watch::channel(false);
    let awaited = Mutex::new(None);

    let up = pump_up(
        client_read,
        server_write,
        &shared,
        &awaited,
        &cut_tx,
        cut_rx.clone(),
    );
    let down = pump_down(
        server_read,
        client_write,
        &shared,
        &awaited,
        &cut_tx,
        cut_rx,
    );
    let both = async { tokio::join!(up, down) };
    tokio::pin!(both);
    tokio::select! {
        biased;
        () = cut_after_epoch(&mut control, born) => {
            if !*cut_tx.borrow() {
                shared.cuts.fetch_add(1, Ordering::SeqCst);
            }
            cut_tx.send_replace(true);
            both.await;
        }
        _ = &mut both => {}
    }
}

/// Completes when `cut_all` has been called since `born`.
async fn cut_after_epoch(control: &mut watch::Receiver<Control>, born: u64) {
    // Fails only if the proxy handle's sender is gone, and then everything is stopping.
    control.wait_for(|c| c.epoch != born).await.ok();
}

async fn cut_signalled(cut: &mut watch::Receiver<bool>) {
    cut.wait_for(|c| *c).await.ok();
}

/// Waits while forwarding is stopped, then for the delay, by the controls as they are while it
/// waits: a delay removed is over at once. A chunk left to wait out a delay that is gone would
/// hold up everything behind it.
async fn forwarding_delay(control: &mut watch::Receiver<Control>) {
    // When the chunk came, or forwarding last went on: what the delay counts from.
    let mut since = Instant::now();
    loop {
        let Control {
            delay, dropping, ..
        } = *control.borrow_and_update();
        // `changed` fails only if the proxy is gone, and then everything is stopping.
        if dropping {
            if control.changed().await.is_err() {
                return;
            }
            since = Instant::now();
        } else {
            let left = delay.saturating_sub(since.elapsed());
            if left.is_zero() {
                return;
            }
            tokio::select! {
                () = sleep(left) => return,
                changed = control.changed() => if changed.is_err() {
                    return;
                },
            }
        }
    }
}

fn count(counter: &AtomicU64, len: usize) {
    counter.fetch_add(u64::try_from(len).unwrap_or(u64::MAX), Ordering::SeqCst);
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What to do with a chunk of `len` bytes a client sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Plan {
    /// How many of its bytes to forward.
    forward: usize,
    /// Whether the connection is cut after forwarding them.
    cut: bool,
    /// Whether this chunk completes a request the gate holds.
    held: bool,
}

/// What the client's direction of one connection knows: the byte cut it claimed, the frames
/// and the last bytes it has sent.
#[derive(Debug)]
struct Upstream {
    /// A claimed [`FaultProxy::cut_next_after`]: its serial, and the bytes left to forward.
    victim: Option<(u64, usize)>,
    frames: Frames,
    /// The last bytes sent, up to [`WINDOW`].
    window: Vec<u8>,
    /// How many bytes came before the chunk being planned.
    fed: u64,
}

impl Upstream {
    fn new() -> Self {
        Self {
            victim: None,
            frames: Frames::new(),
            window: Vec::new(),
            fed: 0,
        }
    }

    /// Plans a chunk from the client: applies a claimed byte cut, or claims an armed cut the
    /// chunk matches. A [`FaultProxy::lose_answer`] it claims is written to `awaited` here,
    /// before the chunk is forwarded.
    fn plan(
        &mut self,
        arming: &mut Arming,
        awaited: &Mutex<Option<Awaited>>,
        chunk: &[u8],
        gate: Option<&RequestGate>,
    ) -> Plan {
        let frames = self.frames.feed(chunk);
        let seen = self.window.len();
        self.window.extend_from_slice(chunk);
        let window = std::mem::take(&mut self.window);
        let mut plan = self.decide(arming, awaited, chunk.len(), &frames, &window, seen);
        plan.held = !plan.cut
            && gate.is_some_and(|gate| self.find(&gate.target, &frames, &window, seen).is_some());
        self.window = window;
        let drop = self.window.len().saturating_sub(WINDOW);
        self.window.drain(..drop);
        self.fed += chunk.len() as u64;
        plan
    }

    fn decide(
        &mut self,
        arming: &mut Arming,
        awaited: &Mutex<Option<Awaited>>,
        len: usize,
        frames: &[Frame],
        window: &[u8],
        seen: usize,
    ) -> Plan {
        let all = Plan {
            forward: len,
            cut: false,
            held: false,
        };
        if self
            .victim
            .is_some_and(|(serial, _)| serial != arming.serial)
        {
            self.victim = None; // disarmed, or replaced by another arming
        }
        if self.victim.is_none() {
            let claimed = match &arming.armed {
                None => return all,
                Some(Cut::AfterBytes(n)) => {
                    self.victim = Some((arming.serial, *n));
                    true
                }
                Some(Cut::Answer(target)) => {
                    let found = self.find(target, frames, window, seen);
                    if let Some(found) = found {
                        *lock(awaited) = Some(Awaited {
                            serial: arming.serial,
                            id: found.id,
                        });
                    }
                    found.is_some()
                }
                Some(cut @ (Cut::AfterRequest(target) | Cut::ShortOf(target))) => {
                    let Some(found) = self.find(target, frames, window, seen) else {
                        return all;
                    };
                    let kept_back = usize::from(matches!(cut, Cut::ShortOf(_)));
                    arming.armed = None;
                    return Plan {
                        forward: found.through.min(len).saturating_sub(kept_back),
                        cut: true,
                        held: false,
                    };
                }
            };
            if claimed {
                arming.armed = None;
            }
        }
        match &mut self.victim {
            None => all,
            Some((_, left)) => {
                let forward = (*left).min(len);
                *left -= forward;
                Plan {
                    forward,
                    cut: *left == 0,
                    held: false,
                }
            }
        }
    }
}

/// A targeted request found in a chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Found {
    /// How many bytes of the chunk, from its start, run to the request's end.
    through: usize,
    /// The RPC id of the request; `None` for a [`Request::containing`].
    id: Option<i64>,
}

impl Upstream {
    /// The first request matching `target` that ends in the chunk being planned. `window` is
    /// the bytes kept from before it (`seen` of them) and the chunk; `frames` are the frames
    /// the chunk completed.
    fn find(&self, target: &Target, frames: &[Frame], window: &[u8], seen: usize) -> Option<Found> {
        match target {
            Target::Containing(needle) => {
                // Only a match that ends in this chunk: one wholly in earlier bytes was sent
                // before the arming.
                let from = seen.saturating_sub(needle.len() - 1);
                let at = window[from..]
                    .windows(needle.len())
                    .position(|w| w == needle)?;
                Some(Found {
                    through: from + at + needle.len() - seen,
                    id: None,
                })
            }
            Target::SurrealRpc { method, text } => frames.iter().find_map(|f| {
                let (Some(id), Some(m)) = rpc_fields(&f.payload) else {
                    return None;
                };
                let carries = text.as_ref().is_none_or(|t| contains(&f.payload, t));
                (m == *method && carries).then(|| Found {
                    through: usize::try_from(f.end.saturating_sub(self.fed)).unwrap_or(usize::MAX),
                    id: Some(id),
                })
            }),
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Copies the client's bytes to the server until either side ends or the connection is cut.
async fn pump_up(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    shared: &Shared,
    awaited: &Mutex<Option<Awaited>>,
    cut_tx: &watch::Sender<bool>,
    mut cut: watch::Receiver<bool>,
) {
    let mut control = shared.control.subscribe();
    let mut buffer = vec![0_u8; CHUNK];
    let mut upstream = Upstream::new();
    loop {
        let read = tokio::select! {
            biased;
            () = cut_signalled(&mut cut) => break,
            read = from.read(&mut buffer) => read,
        };
        let len = match read {
            Ok(len) if len > 0 => len,
            // End of stream, or an error: pass the close on and finish this direction.
            _ => {
                to.shutdown().await.ok();
                return;
            }
        };
        count(&shared.bytes_from_client, len);
        let plan = upstream.plan(
            &mut shared.arming(),
            awaited,
            &buffer[..len],
            shared.gate.as_deref(),
        );
        let gate = shared.gate.as_deref().filter(|_| plan.held);
        if plan.cut {
            // Marked cut before the last bytes go, so the server's quick answer to them is
            // never forwarded; they are sent whatever the cut says.
            shared.cuts.fetch_add(1, Ordering::SeqCst);
            cut_tx.send_replace(true);
            forwarding_delay(&mut control).await;
            to.write_all(&buffer[..plan.forward]).await.ok();
            break;
        }
        let sent = tokio::select! {
            biased;
            () = cut_signalled(&mut cut) => break,
            sent = forward_up(&mut to, &mut control, gate, &buffer[..plan.forward]) => sent,
        };
        if sent.is_err() {
            return;
        }
    }
    close_cut(from, to, Side::ClientToServer, shared).await;
}

async fn forward_up(
    to: &mut OwnedWriteHalf,
    control: &mut watch::Receiver<Control>,
    gate: Option<&RequestGate>,
    bytes: &[u8],
) -> io::Result<()> {
    if let Some(gate) = gate {
        gate.wait().await;
    }
    forwarding_delay(control).await;
    to.write_all(bytes).await?;
    if let Some(gate) = gate {
        gate.forwarded.fetch_add(1, Ordering::SeqCst);
    }
    Ok(())
}

/// What to do with the server's bytes, read so far and not yet forwarded.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Forward this many of them, and keep the rest until more arrive.
    Forward(usize),
    /// Forward this many, then cut: the rest begins the awaited answer.
    CutAfter(usize),
}

/// The server's bytes held at `held_from` in the stream, judged against the awaited answer.
/// `frames` are the frames the latest read completed.
fn judge(awaited: Option<Awaited>, held_from: u64, held: usize, frames: &[Frame]) -> Verdict {
    let offset = |at: u64| usize::try_from(at.saturating_sub(held_from)).unwrap_or(held);
    match awaited {
        None => Verdict::Forward(held),
        Some(Awaited { id: None, .. }) => Verdict::CutAfter(0),
        Some(Awaited { id: Some(id), .. }) => {
            if let Some(answer) = frames.iter().find(|f| rpc_fields(&f.payload).0 == Some(id)) {
                return Verdict::CutAfter(offset(answer.start).min(held));
            }
            // Whole frames go on; a frame still arriving waits, since it may be the answer.
            Verdict::Forward(frames.last().map_or(0, |f| offset(f.end).min(held)))
        }
    }
}

/// Copies the server's bytes to the client until either side ends or the connection is cut,
/// and cuts it when the answer a lost-answer cut awaits arrives.
async fn pump_down(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    shared: &Shared,
    awaited: &Mutex<Option<Awaited>>,
    cut_tx: &watch::Sender<bool>,
    mut cut: watch::Receiver<bool>,
) {
    let mut control = shared.control.subscribe();
    let mut buffer = vec![0_u8; CHUNK];
    let mut frames = Frames::new();
    // Read and not yet forwarded, from offset `held_from` of the stream.
    let mut held: Vec<u8> = Vec::new();
    let mut held_from = 0_u64;
    loop {
        let read = tokio::select! {
            biased;
            () = cut_signalled(&mut cut) => break,
            read = from.read(&mut buffer) => read,
        };
        let len = match read {
            Ok(len) if len > 0 => len,
            _ => {
                to.shutdown().await.ok();
                return;
            }
        };
        count(&shared.bytes_from_server, len);
        let done = frames.feed(&buffer[..len]);
        held.extend_from_slice(&buffer[..len]);
        let waiting = {
            // The arming's lock first, as the client's direction takes them.
            let serial = shared.arming().serial;
            let mut awaited = lock(awaited);
            if awaited.is_some_and(|a| a.serial != serial) {
                *awaited = None; // disarmed
            }
            *awaited
        };
        let verdict = judge(waiting, held_from, held.len(), &done);
        let forward = match verdict {
            Verdict::Forward(n) | Verdict::CutAfter(n) => n,
        };
        if let Verdict::CutAfter(n) = verdict {
            // Cut before any of the answer is forwarded; what came before it still goes.
            shared.cuts.fetch_add(1, Ordering::SeqCst);
            lock(&shared.lost).push(held[n..].to_vec());
            cut_tx.send_replace(true);
            to.write_all(&held[..n]).await.ok();
            break;
        }
        let sent = tokio::select! {
            biased;
            () = cut_signalled(&mut cut) => break,
            sent = async {
                forwarding_delay(&mut control).await;
                to.write_all(&held[..forward]).await
            } => sent,
        };
        if sent.is_err() {
            return;
        }
        held.drain(..forward);
        held_from += forward as u64;
    }
    close_cut(from, to, Side::ServerToClient, shared).await;
}

/// TEMPORARY: which mistake `close_cut` makes; 0 for none. Each test runs in its own process.
pub static PLANT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The end of a cut connection: the client's side closes now; the server's stays open for the
/// grace, with what it says discarded.
async fn close_cut(mut from: OwnedReadHalf, to: OwnedWriteHalf, side: Side, shared: &Shared) {
    let grace = shared.control.borrow().cut_grace;
    let plant = PLANT.load(Ordering::SeqCst);
    match side {
        Side::ClientToServer => {
            drop(from); // the client's read side
            if plant == 1 {
                std::future::pending::<()>().await; // never closes the server's side
            }
            sleep(if plant == 3 { CUT_GRACE } else { grace }).await; // 3: ignores the set grace
            drop(to);
        }
        Side::ServerToClient => {
            // 4: the client's write side is held until the server's side is done with.
            let _held = (plant == 4).then_some(to);
            let mut sink = vec![0_u8; CHUNK];
            let grace = if plant == 2 { Duration::MAX } else { grace }; // 2: no end to the drain
            timeout(grace, async {
                while let Ok(len) = from.read(&mut sink).await {
                    if len == 0 {
                        break;
                    }
                    count(&shared.bytes_from_server, len);
                }
            })
            .await
            .ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::wire::Frame;
    use super::{
        Arming, Awaited, CUT_GRACE, Control, Cut, Plan, Request, Target, Upstream, Verdict,
        forwarding_delay, judge,
    };
    use std::pin::{Pin, pin};
    use std::sync::Mutex;
    use std::task::{Context, Waker};
    use std::time::Duration;
    use tokio::sync::watch;

    const HOUR: Duration = Duration::from_secs(3600);

    /// The controls, with an hour's delay set.
    fn an_hours_delay() -> (watch::Sender<Control>, watch::Receiver<Control>) {
        watch::channel(Control {
            delay: HOUR,
            dropping: false,
            epoch: 0,
            cut_grace: CUT_GRACE,
        })
    }

    /// Polls a chunk's wait once: whether it is over.
    fn over(wait: Pin<&mut impl Future<Output = ()>>) -> bool {
        wait.poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
    }

    #[tokio::test]
    async fn a_chunk_that_waits_goes_when_the_delay_is_removed() {
        let (controls, mut seen) = an_hours_delay();
        let mut wait = pin!(forwarding_delay(&mut seen));
        assert!(!over(wait.as_mut()), "it waits");
        controls.send_modify(|c| c.epoch += 1);
        assert!(!over(wait.as_mut()), "another control leaves the delay");
        controls.send_modify(|c| c.delay = Duration::ZERO);
        assert!(over(wait.as_mut()), "the delay is gone");
    }

    #[tokio::test]
    async fn a_chunk_that_waits_is_held_when_forwarding_stops() {
        let (controls, mut seen) = an_hours_delay();
        let mut wait = pin!(forwarding_delay(&mut seen));
        assert!(!over(wait.as_mut()), "it waits");
        controls.send_modify(|c| {
            c.dropping = true;
            c.delay = Duration::ZERO;
        });
        assert!(!over(wait.as_mut()), "forwarding has stopped");
        controls.send_modify(|c| c.dropping = false);
        assert!(over(wait.as_mut()), "forwarding goes on");
    }

    fn armed(cut: Cut) -> Arming {
        Arming {
            serial: 1,
            armed: Some(cut),
        }
    }

    fn plan(arming: &mut Arming, up: &mut Upstream, chunk: &[u8]) -> Plan {
        up.plan(arming, &Mutex::new(None), chunk, None)
    }

    const fn forward(n: usize, cut: bool) -> Plan {
        Plan {
            forward: n,
            cut,
            held: false,
        }
    }

    #[test]
    fn nothing_armed_forwards_everything() {
        let mut a = Arming::default();
        assert_eq!(
            plan(&mut a, &mut Upstream::new(), &[0; 100]),
            forward(100, false)
        );
    }

    #[test]
    fn an_armed_cut_forwards_exactly_n_bytes_across_chunks_then_cuts() {
        let mut a = armed(Cut::AfterBytes(10));
        let mut up = Upstream::new();
        assert_eq!(plan(&mut a, &mut up, &[0; 4]), forward(4, false));
        assert_eq!(plan(&mut a, &mut up, &[0; 4]), forward(4, false));
        assert_eq!(plan(&mut a, &mut up, &[0; 4]), forward(2, true));
        assert!(a.armed.is_none(), "the cut is claimed once");
    }

    #[test]
    fn a_cut_on_a_chunk_boundary_fires_with_that_chunk() {
        let mut a = armed(Cut::AfterBytes(8));
        assert_eq!(
            plan(&mut a, &mut Upstream::new(), &[0; 8]),
            forward(8, true)
        );
    }

    #[test]
    fn zero_cuts_before_forwarding_anything() {
        let mut a = armed(Cut::AfterBytes(0));
        assert_eq!(
            plan(&mut a, &mut Upstream::new(), &[0; 5]),
            forward(0, true)
        );
    }

    #[test]
    fn only_one_connection_claims_an_armed_cut() {
        let mut a = armed(Cut::AfterBytes(3));
        let (mut first, mut second) = (Upstream::new(), Upstream::new());
        assert_eq!(plan(&mut a, &mut first, &[0; 5]), forward(3, true));
        assert_eq!(plan(&mut a, &mut second, &[0; 5]), forward(5, false));
    }

    #[test]
    fn a_disarmed_byte_cut_that_was_claimed_never_fires() {
        let mut a = armed(Cut::AfterBytes(10));
        let mut up = Upstream::new();
        assert_eq!(plan(&mut a, &mut up, &[0; 4]), forward(4, false));
        a.serial += 1; // disarm
        a.armed = None;
        assert_eq!(plan(&mut a, &mut up, &[0; 8]), forward(8, false));
    }

    #[test]
    fn a_needle_split_across_reads_is_claimed_before_the_chunk_that_ends_it_is_sent() {
        let Request(target) = Request::containing("POST /v1");
        let mut a = armed(Cut::Answer(target));
        let mut up = Upstream::new();
        let awaited = Mutex::new(None);
        let first = b"GET / HTTP/1.1\r\n\r\nPOS";
        assert_eq!(
            up.plan(&mut a, &awaited, first, None),
            forward(first.len(), false)
        );
        assert_eq!(*awaited.lock().unwrap(), None);
        assert_eq!(
            up.plan(&mut a, &awaited, b"T /v1/x HTTP/1.1", None),
            forward(16, false)
        );
        assert_eq!(
            *awaited.lock().unwrap(),
            Some(Awaited {
                serial: 1,
                id: None
            })
        );
        assert!(a.armed.is_none(), "claimed");
    }

    #[test]
    fn a_needle_sent_before_the_arming_is_not_matched_again() {
        let mut a = Arming::default();
        let mut up = Upstream::new();
        let awaited = Mutex::new(None);
        up.plan(&mut a, &awaited, b"POST /v1", None);
        let Request(target) = Request::containing("POST /v1");
        a = armed(Cut::Answer(target));
        up.plan(&mut a, &awaited, b" more", None);
        assert_eq!(*awaited.lock().unwrap(), None);
        assert!(a.armed.is_some());
    }

    #[test]
    fn surreal_rpc_targets_are_their_own() {
        assert_eq!(
            Request::surreal_rpc("commit"),
            Request(Target::SurrealRpc {
                method: "commit".to_owned(),
                text: None
            })
        );
    }

    /// A client's binary frame of `payload`, masked with a zero mask, so its bytes read as
    /// they are.
    fn client_frame(payload: &[u8]) -> Vec<u8> {
        let mut f = vec![
            0x82,
            0x80 | u8::try_from(payload.len()).unwrap(),
            0,
            0,
            0,
            0,
        ];
        f.extend_from_slice(payload);
        f
    }

    /// `{"id": id, "method": method, "params": [text]}` in CBOR.
    fn rpc(id: u8, method: &str, text: &str) -> Vec<u8> {
        let mut m = vec![0xa3, 0x62, b'i', b'd', 0x18, id, 0x66];
        m.extend_from_slice(b"method");
        m.push(0x60 | u8::try_from(method.len()).unwrap());
        m.extend_from_slice(method.as_bytes());
        m.push(0x66);
        m.extend_from_slice(b"params");
        m.extend_from_slice(&[0x81, 0x78, u8::try_from(text.len()).unwrap()]);
        m.extend_from_slice(text.as_bytes());
        m
    }

    const UPGRADE: &[u8] = b"GET /rpc HTTP/1.1\r\nUpgrade: websocket\r\n\r\n";

    #[test]
    fn a_cut_after_an_rpc_forwards_through_its_frame_and_nothing_after() {
        let Request(target) = Request::surreal_query("CREATE probe");
        let mut a = armed(Cut::AfterRequest(target));
        let mut up = Upstream::new();
        // The upgrade, then a read, a ping and the query in one chunk with a commit after it.
        let read = client_frame(&rpc(1, "query", "SELECT * FROM probe"));
        let ping = client_frame(&rpc(2, "health", ""));
        let query = client_frame(&rpc(3, "query", "SLEEP 1s; CREATE probe"));
        let commit = client_frame(&rpc(4, "commit", ""));
        assert_eq!(
            plan(&mut a, &mut up, UPGRADE),
            forward(UPGRADE.len(), false)
        );
        let mut chunk = read.clone();
        chunk.extend(&ping);
        assert_eq!(plan(&mut a, &mut up, &chunk), forward(chunk.len(), false));
        assert!(
            a.armed.is_some(),
            "neither the read nor the ping is the query"
        );
        let mut chunk = query.clone();
        chunk.extend(&commit);
        // Split anywhere inside the query: the chunk that ends it is cut at its end.
        let (head, tail) = chunk.split_at(5);
        assert_eq!(plan(&mut a, &mut up, head), forward(5, false));
        assert_eq!(plan(&mut a, &mut up, tail), forward(query.len() - 5, true));
        assert!(a.armed.is_none(), "claimed");
    }

    #[test]
    fn a_cut_short_keeps_back_the_requests_last_byte() {
        let commit = client_frame(&rpc(2, "commit", ""));
        // Split anywhere inside the request, its last byte alone in a chunk included.
        for split in 1..commit.len() {
            let Request(target) = Request::surreal_rpc("commit");
            let mut a = armed(Cut::ShortOf(target));
            let mut up = Upstream::new();
            let mut before = UPGRADE.to_vec();
            before.extend(client_frame(&rpc(1, "health", "")));
            assert_eq!(plan(&mut a, &mut up, &before), forward(before.len(), false));
            assert!(a.armed.is_some(), "a ping isn't the request");
            let (head, tail) = commit.split_at(split);
            assert_eq!(plan(&mut a, &mut up, head), forward(split, false));
            let mut rest = tail.to_vec();
            rest.extend(client_frame(&rpc(3, "health", "")));
            assert_eq!(plan(&mut a, &mut up, &rest), forward(tail.len() - 1, true));
            assert!(a.armed.is_none(), "claimed");
        }
    }

    #[test]
    fn a_cut_after_a_needle_forwards_through_its_last_byte() {
        let Request(target) = Request::containing("POST /v1");
        let mut a = armed(Cut::AfterRequest(target));
        let mut up = Upstream::new();
        let first = b"GET / x\r\n\r\nPOS";
        assert_eq!(plan(&mut a, &mut up, first), forward(first.len(), false));
        assert_eq!(plan(&mut a, &mut up, b"T /v1/x HTTP/1.1"), forward(5, true));
    }

    fn frame(start: u64, end: u64, id: u8) -> Frame {
        // {"id": id}
        Frame {
            start,
            end,
            payload: vec![0xa1, 0x62, b'i', b'd', 0x18, id],
        }
    }

    #[test]
    fn the_server_side_cuts_at_the_awaited_answer_and_not_before() {
        let next = Some(Awaited {
            serial: 1,
            id: None,
        });
        let rpc = Some(Awaited {
            serial: 1,
            id: Some(40),
        });
        // Nothing awaited: everything goes.
        assert_eq!(judge(None, 0, 10, &[]), Verdict::Forward(10));
        // The next bytes are the answer: none goes.
        assert_eq!(judge(next, 0, 10, &[]), Verdict::CutAfter(0));
        // An RPC answer: earlier frames go, the answer's frame and after don't.
        assert_eq!(
            judge(rpc, 100, 30, &[frame(100, 110, 39), frame(110, 125, 40)]),
            Verdict::CutAfter(10)
        );
        // Another answer goes; a frame still arriving waits.
        assert_eq!(
            judge(rpc, 100, 30, &[frame(100, 110, 39)]),
            Verdict::Forward(10)
        );
        assert_eq!(judge(rpc, 100, 30, &[]), Verdict::Forward(0));
    }
}
