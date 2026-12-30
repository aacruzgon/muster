//! The helper's connections to the server: ureq's pool, over a TCP transport that sends
//! keep-alive probes, and that tells the CLI before it writes a request.

use core::cell::{Cell, RefCell};
use core::time::Duration;
use std::io::{self, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::time::{Instant, SystemTime};

use socket2::{SockRef, TcpKeepalive};
use ureq::Error;
use ureq::tls::RootCerts;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, RustlsConnector, Transport,
};

use super::ipc;
use super::{MAX_IDLE_CONNECTIONS, PROBE_AFTER, PROBE_EVERY, PROBES};
use crate::client::agent_config;
use crate::client::unix_http::{io_error, remaining};

/// A connection idle for this much longer by the wall clock than by the machine's running time
/// has been through a sleep, and isn't used again.
const SLEPT: Duration = Duration::from_secs(5);

/// The connections kept to one server.
#[derive(Debug)]
pub(super) struct Upstream {
    /// How long after its last request one may still be used.
    idle: Duration,
    kept: Option<Kept>,
}

#[derive(Debug)]
struct Kept {
    origin: String,
    agent: ureq::Agent,
    used: (Instant, SystemTime),
}

impl Upstream {
    pub(super) const fn new(idle: Duration) -> Self {
        Self { idle, kept: None }
    }

    /// The agent for `origin`, with the connections kept to it. Those to another server are
    /// closed, and so are all of them after the machine slept.
    pub(super) fn agent(&mut self, origin: &str) -> ureq::Agent {
        let now = (Instant::now(), SystemTime::now());
        if let Some(kept) = &mut self.kept
            && kept.origin == origin
            && !slept(kept.used, now)
        {
            kept.used = now;
            return kept.agent.clone();
        }
        let agent = connecting(self.idle, RootCerts::PlatformVerifier);
        self.kept = Some(Kept {
            origin: origin.to_owned(),
            agent: agent.clone(),
            used: now,
        });
        agent
    }

    /// Closes the connections no request is on: after a failure, the others may have gone the
    /// same way.
    pub(super) fn forget(&mut self) {
        self.kept = None;
    }
}

/// An agent that uses no connection idle for longer than `idle`, and checks an HTTPS server's
/// certificate against `roots`: the system's, but for a test's own CA.
fn connecting(idle: Duration, roots: RootCerts) -> ureq::Agent {
    let config = agent_config(roots)
        .max_idle_connections(MAX_IDLE_CONNECTIONS)
        .max_idle_connections_per_host(MAX_IDLE_CONNECTIONS)
        .max_idle_age(idle)
        .build();
    let connector = Tcp.chain(RustlsConnector::default()).chain(Announce);
    ureq::Agent::with_parts(config, connector, DefaultResolver::default())
}

/// Whether the machine slept between the two moments. The monotonic clock stands still
/// meanwhile, on macOS and on Linux.
fn slept(then: (Instant, SystemTime), now: (Instant, SystemTime)) -> bool {
    let ran = now.0.saturating_duration_since(then.0);
    now.1
        .duration_since(then.1)
        .is_ok_and(|passed| passed > ran + SLEPT)
}

thread_local! {
    /// The command this thread makes an attempt for, until it is told of the first write.
    static COMMAND: RefCell<Option<UnixStream>> = const { RefCell::new(None) };
    /// Whether the attempt opened a connection.
    static OPENED: Cell<bool> = const { Cell::new(false) };
    /// Whether the command was gone when it was to be told.
    static ABANDONED: Cell<bool> = const { Cell::new(false) };
}

/// Starts an attempt on this thread for the command at the other end of `command`.
pub(super) fn begin(command: UnixStream) {
    COMMAND.set(Some(command));
    OPENED.set(false);
    ABANDONED.set(false);
}

/// What the attempt begun last on this thread did.
pub(super) struct Did {
    /// It wrote to the server, or tried to.
    pub(super) write: bool,
    /// It opened a connection, rather than use one it had.
    pub(super) open: bool,
    /// It wrote nothing because the command had hung up.
    pub(super) abandoned: bool,
}

/// Ends the attempt.
pub(super) fn end() -> Did {
    Did {
        write: COMMAND.take().is_none(),
        open: OPENED.get(),
        abandoned: ABANDONED.get(),
    }
}

/// Opens TCP connections that send keep-alive probes.
#[derive(Debug)]
struct Tcp;

impl Connector for Tcp {
    type Out = TcpTransport;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        _: Option<()>,
    ) -> Result<Option<TcpTransport>, Error> {
        OPENED.set(true);
        let deadline = remaining(details.timeout)?.map(|left| Instant::now() + left);
        let mut last = Error::ConnectionFailed;
        for (i, address) in details.addrs.iter().enumerate() {
            // Each address but the last gets half of what is left, so that one that doesn't
            // answer leaves time for the next.
            let share = if i + 1 < details.addrs.len() { 2 } else { 1 };
            match open(address, deadline.map(|at| left(at) / share)) {
                Ok(stream) => {
                    let config = details.config;
                    return Ok(Some(TcpTransport {
                        stream,
                        buffers: LazyBuffers::new(
                            config.input_buffer_size(),
                            config.output_buffer_size(),
                        ),
                    }));
                }
                Err(e) => last = io_error(e, details.timeout),
            }
        }
        Err(last)
    }
}

/// What is left until `at`; never zero, which isn't a time a connection can be given.
fn left(at: Instant) -> Duration {
    at.saturating_duration_since(Instant::now())
        .max(Duration::from_millis(2))
}

fn open(address: &SocketAddr, within: Option<Duration>) -> io::Result<TcpStream> {
    let stream = match within {
        Some(within) => TcpStream::connect_timeout(address, within)?,
        None => TcpStream::connect(address)?,
    };
    stream.set_nodelay(true)?;
    SockRef::from(&stream).set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(PROBE_AFTER)
            .with_interval(PROBE_EVERY)
            .with_retries(PROBES),
    )?;
    Ok(stream)
}

#[derive(Debug)]
struct TcpTransport {
    stream: TcpStream,
    buffers: LazyBuffers,
}

/// `set`, but for macOS's refusal of a timeout once the peer has closed (EINVAL): the read or
/// write that follows says what became of the connection.
fn tolerant(set: io::Result<()>) -> io::Result<()> {
    match set {
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
        other => other,
    }
}

impl Transport for TcpTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let timeout = timeout.for_write();
        tolerant(self.stream.set_write_timeout(remaining(timeout)?))?;
        self.stream
            .write_all(&self.buffers.output()[..amount])
            .map_err(|e| io_error(e, timeout))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let timeout = timeout.for_read();
        tolerant(self.stream.set_read_timeout(remaining(timeout)?))?;
        let read = self
            .stream
            .read(self.buffers.input_append_buf())
            .map_err(|e| io_error(e, timeout))?;
        self.buffers.input_appended(read);
        Ok(read > 0)
    }

    /// Whether the server has neither closed the connection nor sent anything unasked.
    fn is_open(&mut self) -> bool {
        let quiet = self.stream.set_nonblocking(true).is_ok()
            && matches!(
                self.stream.peek(&mut [0]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock
            );
        self.stream.set_nonblocking(false).is_ok() && quiet
    }
}

/// The last connector of the chain, TLS included, so that a handshake isn't taken for the
/// request: it tells the command before the first byte of its request is written.
#[derive(Debug)]
struct Announce;

impl<In: Transport> Connector<In> for Announce {
    type Out = Announced<In>;

    fn connect(
        &self,
        _: &ConnectionDetails<'_>,
        chained: Option<In>,
    ) -> Result<Option<Announced<In>>, Error> {
        Ok(chained.map(Announced))
    }
}

#[derive(Debug)]
struct Announced<T>(T);

impl<T: Transport> Transport for Announced<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        COMMAND.with_borrow_mut(|command| {
            let Some(mut told) = command.as_ref() else {
                return Ok(());
            };
            // A command that is gone makes its attempt some other way, or not at all: nothing
            // is sent for it.
            told.write_all(&[ipc::WRITING])
                .inspect_err(|_| ABANDONED.set(true))?;
            *command = None;
            Ok::<_, io::Error>(())
        })?;
        self.0.transmit_output(amount, timeout)
    }

    fn maybe_await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.0.maybe_await_input(timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.0.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::client::{Limits, send_once};

    /// An HTTPS server for `127.0.0.1` that answers every request on a connection, the roots
    /// that trust it, and how many requests it has read.
    fn https() -> (String, RootCerts, Arc<AtomicUsize>) {
        let mut params = rcgen::CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let ca = rcgen::CertifiedIssuer::self_signed(params, key).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        // The post-quantum hybrid alone, so the handshake fails if the CLI stops offering it.
        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key.into())
            .unwrap();
        let config = Arc::new(config);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("https://{}", listener.local_addr().unwrap());
        let read = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&read);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let connection = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
                let count = Arc::clone(&count);
                // One each, since a kept connection doesn't end.
                std::thread::spawn(move || {
                    let mut stream = BufReader::new(rustls::StreamOwned::new(connection, stream));
                    let mut line = String::new();
                    while stream.read_line(&mut line).is_ok_and(|n| n > 0) {
                        if line == "\r\n" {
                            count.fetch_add(1, Ordering::SeqCst);
                            let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                            stream.get_mut().write_all(answer).unwrap();
                        }
                        line.clear();
                    }
                });
            }
        });
        let ca = ureq::tls::Certificate::from_der(ca.der()).to_owned();
        (origin, RootCerts::new_with_certs(&[ca]), read)
    }

    #[test]
    fn https_is_kept_open_and_an_untrusted_certificate_gets_no_request() {
        let (origin, trusted, read) = https();
        let limits = Limits {
            whole: Duration::from_secs(20),
            connect: Duration::from_secs(20),
        };
        let attempt = |agent: &ureq::Agent| {
            let (command, mut told) = UnixStream::pair().unwrap();
            begin(command);
            let request = ureq::http::Request::builder().uri(format!("{origin}/v1/status"));
            let sent = send_once(agent, request, None, limits);
            let did = end();
            let mut said = Vec::new();
            told.set_nonblocking(true).unwrap();
            let _ = told.read_to_end(&mut said);
            (sent, did, said)
        };
        let agent = connecting(Duration::from_mins(1), trusted);
        for new in [true, false] {
            let (sent, did, said) = attempt(&agent);
            assert_eq!(sent.unwrap().into_body(), b"ok");
            assert!(did.write);
            assert_eq!(did.open, new);
            assert_eq!(said, [ipc::WRITING], "once, and not for the handshake");
        }
        // Another CA's roots, not the system's: a system with none fails before it sees a
        // certificate.
        let (_, other, _) = https();
        let (sent, did, said) = attempt(&connecting(Duration::from_mins(1), other));
        let error = sent.unwrap_err();
        let cause = match &error {
            Error::Io(e) => e.get_ref().and_then(|e| e.downcast_ref()),
            _ => None,
        };
        assert!(
            matches!(cause, Some(rustls::Error::InvalidCertificate(_))),
            "{error:?}"
        );
        assert!(did.open && !did.write && said.is_empty());
        assert_eq!(read.load(Ordering::SeqCst), 2);
        // What the helper itself uses checks too, against the system's.
        let own = Upstream::new(Duration::from_mins(1)).agent(&origin);
        let tls = own.config().tls_config();
        assert!(matches!(tls.root_certs(), RootCerts::PlatformVerifier));
        assert!(!tls.disable_verification());
    }

    /// The kept connections' own settings, which no test can wait for.
    #[test]
    fn connections_are_kept_and_probed_as_the_constants_say() {
        let idle = Duration::from_secs(77);
        let agent = Upstream::new(idle).agent("http://127.0.0.1:1");
        let config = agent.config();
        assert_eq!(config.max_idle_age(), idle);
        assert_eq!(config.max_idle_connections(), MAX_IDLE_CONNECTIONS);
        assert_eq!(config.max_idle_connections_per_host(), MAX_IDLE_CONNECTIONS);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = open(&listener.local_addr().unwrap(), None).unwrap();
        let socket = SockRef::from(&stream);
        assert!(socket.keepalive().unwrap());
        assert_eq!(socket.tcp_keepalive_time().unwrap(), PROBE_AFTER);
        assert_eq!(socket.tcp_keepalive_interval().unwrap(), PROBE_EVERY);
        assert_eq!(socket.tcp_keepalive_retries().unwrap(), PROBES);
    }

    /// Nothing is sent for a command that has gone: it may have sent its request some other way.
    #[test]
    fn a_command_that_is_gone_has_nothing_sent_for_it() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/status", listener.local_addr().unwrap());
        let agent = Upstream::new(Duration::from_mins(1)).agent("");
        let (command, told) = UnixStream::pair().unwrap();
        drop(told);
        begin(command);
        let request = ureq::http::Request::builder().uri(url);
        let limits = Limits {
            whole: Duration::from_secs(20),
            connect: Duration::from_secs(20),
        };
        // Accepted and never answered: only a request that was sent would wait for that.
        assert!(send_once(&agent, request, None, limits).is_err());
        let did = end();
        assert!(did.abandoned && !did.write);
        let mut got = Vec::new();
        listener.accept().unwrap().0.read_to_end(&mut got).unwrap();
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn connections_from_before_a_sleep_are_not_used() {
        let mut upstream = Upstream::new(Duration::from_mins(1));
        let _ = upstream.agent("http://192.0.2.1:1");
        // Only an agent made after this has it, and so none of the connections kept before.
        upstream.idle = Duration::from_mins(2);
        let mut idle = || {
            let agent = upstream.agent("http://192.0.2.1:1");
            let used = &mut upstream.kept.as_mut().unwrap().used;
            used.1 -= SLEPT * 2;
            agent.config().max_idle_age()
        };
        assert_eq!(idle(), Duration::from_mins(1), "awake: the same one");
        assert_eq!(idle(), Duration::from_mins(2), "slept: another");
    }

    #[test]
    fn a_sleep_is_time_the_wall_clock_counts_and_the_other_doesnt() {
        let then = (Instant::now(), SystemTime::now());
        let after = |ran: u64, passed: u64| {
            (
                then.0 + Duration::from_secs(ran),
                then.1 + Duration::from_secs(passed),
            )
        };
        assert!(!slept(then, after(300, 300)));
        assert!(!slept(then, after(300, 304)));
        assert!(slept(then, after(1, 300)));
        // A clock set back is no sleep.
        assert!(!slept((then.0, after(0, 300).1), then));
    }
}
