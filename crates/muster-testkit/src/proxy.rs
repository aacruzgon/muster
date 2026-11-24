//! The fault proxy: a small TCP proxy between a client and a server (usually a
//! [`ScratchServer`](crate::surreal::ScratchServer)) that delays, drops and cuts connections on
//! command (docs/testing.md, "Fault injection").
//!
//! A [`FaultProxy`] listens on a free loopback port and forwards each connection to its
//! upstream. The controls take effect during a run, on connections already open as well as new
//! ones:
//!
//! - [`FaultProxy::delay`]: every chunk of traffic, in both directions, waits that long.
//! - [`FaultProxy::drop_traffic`]: forwarding stops. What the endpoints send piles up, in the
//!   proxy and the sockets' buffers, and nothing arrives until [`FaultProxy::forward`]; the
//!   connections stay open, so both sides see a silent peer, not a closed one.
//! - [`FaultProxy::cut_all`]: every connection is closed now.
//! - [`FaultProxy::cut_next_after`]: the next connection to send data is closed after `bytes`
//!   bytes of what its client sends, counted from the first byte it sends once armed. Those
//!   bytes reach the server and nothing after them does; the client is closed at once, so a
//!   write that was sent in full gets no answer.
//!
//! A cut closes the client's side immediately and keeps the server's side open for a short
//! grace (300 ms), discarding what the server says, so a server that was handed a whole
//! request can finish it: the client loses the answer, not the write. Only within the grace:
//! SurrealDB 4.0.1 cancels a request still running when its WebSocket closes, so a write that
//! takes longer is not committed (measured in T1's audit: a request that took 250 ms
//! committed, one that took 400 ms did not). A test of a lost answer checks that the write
//! committed before it judges the retry.
//!
//! The proxy and its connections stop when the handle is dropped.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};

/// How long a cut keeps the server's side of the connection open.
const CUT_GRACE: Duration = Duration::from_millis(300);
/// The size of the buffer each direction reads into.
const CHUNK: usize = 16 * 1024;

/// What the controls set, watched by every connection.
#[derive(Debug, Clone, Copy)]
struct Control {
    delay: Duration,
    dropping: bool,
    /// Bumped by `cut_all`; a connection that started in an earlier epoch is cut.
    epoch: u64,
}

#[derive(Debug)]
struct Shared {
    upstream: SocketAddr,
    control: watch::Sender<Control>,
    /// The byte count the next sending connection is cut at, once armed.
    armed: Mutex<Option<usize>>,
    connections: AtomicU64,
    bytes_from_client: AtomicU64,
    bytes_from_server: AtomicU64,
    cuts: AtomicU64,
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
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let (control, _) = watch::channel(Control {
            delay: Duration::ZERO,
            dropping: false,
            epoch: 0,
        });
        let shared = Arc::new(Shared {
            upstream,
            control,
            armed: Mutex::new(None),
            connections: AtomicU64::new(0),
            bytes_from_client: AtomicU64::new(0),
            bytes_from_server: AtomicU64::new(0),
            cuts: AtomicU64::new(0),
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

    /// Delays every chunk, both ways, by `by`. `Duration::ZERO` removes the delay.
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

    /// Closes every connection open now. Later connections work normally.
    pub fn cut_all(&self) {
        self.shared.control.send_modify(|c| c.epoch += 1);
    }

    /// Arms one cut: the next connection to send data (a new one, or one already open) is
    /// closed once `bytes` bytes of what it sends have been forwarded. `0` cuts it before any
    /// of it is forwarded. Arming again replaces an armed cut that hasn't fired.
    pub fn cut_next_after(&self, bytes: usize) {
        *self
            .shared
            .armed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(bytes);
    }

    /// Whether a cut is armed and no connection has claimed it yet.
    pub fn cut_is_armed(&self) -> bool {
        self.shared
            .armed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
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

async fn serve(client: TcpStream, shared: Arc<Shared>) {
    let Ok(server) = TcpStream::connect(shared.upstream).await else {
        return; // the client sees the connection close
    };
    let (client_read, client_write) = client.into_split();
    let (server_read, server_write) = server.into_split();
    let mut control = shared.control.subscribe();
    let born = control.borrow().epoch;
    let (cut_tx, cut_rx) = watch::channel(false);

    let up = pump(
        client_read,
        server_write,
        Side::ClientToServer,
        &shared,
        &cut_tx,
        cut_rx.clone(),
    );
    let down = pump(
        server_read,
        client_write,
        Side::ServerToClient,
        &shared,
        &cut_tx,
        cut_rx,
    );
    let both = async { tokio::join!(up, down) };
    tokio::pin!(both);
    tokio::select! {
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

/// Waits while forwarding is stopped, then returns the delay to apply.
async fn forwarding_delay(control: &mut watch::Receiver<Control>) -> Duration {
    match control.wait_for(|c| !c.dropping).await {
        Ok(state) => state.delay,
        Err(_) => Duration::ZERO,
    }
}

fn count(counter: &AtomicU64, len: usize) {
    counter.fetch_add(u64::try_from(len).unwrap_or(u64::MAX), Ordering::SeqCst);
}

/// What to do with a chunk of `len` bytes a client sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Plan {
    /// How many of its bytes to forward.
    forward: usize,
    /// Whether the connection is cut after forwarding them.
    cut: bool,
}

/// Applies an armed cut to `len` bytes from a client. `victim` is the connection's own count of
/// bytes left to forward, set when it claims the armed cut.
fn plan(shared: &Shared, victim: &mut Option<usize>, len: usize) -> Plan {
    if victim.is_none() {
        *victim = shared
            .armed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
    match victim {
        None => Plan {
            forward: len,
            cut: false,
        },
        Some(left) => {
            let forward = (*left).min(len);
            *left -= forward;
            Plan {
                forward,
                cut: *left == 0,
            }
        }
    }
}

/// Copies one direction of one connection until it ends or is cut.
async fn pump(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    side: Side,
    shared: &Shared,
    cut_tx: &watch::Sender<bool>,
    mut cut: watch::Receiver<bool>,
) {
    let mut control = shared.control.subscribe();
    let mut buffer = vec![0_u8; CHUNK];
    let mut victim: Option<usize> = None;
    loop {
        let read = tokio::select! {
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
        let counter = match side {
            Side::ClientToServer => &shared.bytes_from_client,
            Side::ServerToClient => &shared.bytes_from_server,
        };
        count(counter, len);
        let plan = match side {
            Side::ClientToServer => plan(shared, &mut victim, len),
            Side::ServerToClient => Plan {
                forward: len,
                cut: false,
            },
        };
        let sent = tokio::select! {
            () = cut_signalled(&mut cut) => break,
            sent = async {
                let delay = forwarding_delay(&mut control).await;
                if !delay.is_zero() {
                    sleep(delay).await;
                }
                to.write_all(&buffer[..plan.forward]).await
            } => sent,
        };
        if sent.is_err() {
            return;
        }
        if plan.cut {
            shared.cuts.fetch_add(1, Ordering::SeqCst);
            cut_tx.send_replace(true);
            break;
        }
    }
    close_cut(from, to, side, shared).await;
}

/// The end of a cut connection: the client's side closes now; the server's stays open for the
/// grace, with what it says discarded.
async fn close_cut(mut from: OwnedReadHalf, to: OwnedWriteHalf, side: Side, shared: &Shared) {
    match side {
        Side::ClientToServer => {
            drop(from); // the client's read side
            sleep(CUT_GRACE).await;
            drop(to);
        }
        Side::ServerToClient => {
            drop(to); // the client's write side
            let mut sink = vec![0_u8; CHUNK];
            timeout(CUT_GRACE, async {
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
    use super::{Plan, Shared, plan};
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU64;
    use std::time::Duration;
    use tokio::sync::watch;

    fn shared(armed: Option<usize>) -> Shared {
        Shared {
            upstream: SocketAddr::from(([127, 0, 0, 1], 1)),
            control: watch::channel(super::Control {
                delay: Duration::ZERO,
                dropping: false,
                epoch: 0,
            })
            .0,
            armed: Mutex::new(armed),
            connections: AtomicU64::new(0),
            bytes_from_client: AtomicU64::new(0),
            bytes_from_server: AtomicU64::new(0),
            cuts: AtomicU64::new(0),
        }
    }

    #[test]
    fn nothing_armed_forwards_everything() {
        let s = shared(None);
        let mut victim = None;
        assert_eq!(
            plan(&s, &mut victim, 100),
            Plan {
                forward: 100,
                cut: false
            }
        );
    }

    #[test]
    fn an_armed_cut_forwards_exactly_n_bytes_across_chunks_then_cuts() {
        let s = shared(Some(10));
        let mut victim = None;
        assert_eq!(
            plan(&s, &mut victim, 4),
            Plan {
                forward: 4,
                cut: false
            }
        );
        assert_eq!(
            plan(&s, &mut victim, 4),
            Plan {
                forward: 4,
                cut: false
            }
        );
        assert_eq!(
            plan(&s, &mut victim, 4),
            Plan {
                forward: 2,
                cut: true
            }
        );
        assert!(s.armed.lock().unwrap().is_none(), "the cut is claimed once");
    }

    #[test]
    fn a_cut_on_a_chunk_boundary_fires_with_that_chunk() {
        let s = shared(Some(8));
        let mut victim = None;
        assert_eq!(
            plan(&s, &mut victim, 8),
            Plan {
                forward: 8,
                cut: true
            }
        );
    }

    #[test]
    fn zero_cuts_before_forwarding_anything() {
        let s = shared(Some(0));
        let mut victim = None;
        assert_eq!(
            plan(&s, &mut victim, 5),
            Plan {
                forward: 0,
                cut: true
            }
        );
    }

    #[test]
    fn only_one_connection_claims_an_armed_cut() {
        let s = shared(Some(3));
        let (mut first, mut second) = (None, None);
        assert_eq!(
            plan(&s, &mut first, 5),
            Plan {
                forward: 3,
                cut: true
            }
        );
        assert_eq!(
            plan(&s, &mut second, 5),
            Plan {
                forward: 5,
                cut: false
            }
        );
    }
}
