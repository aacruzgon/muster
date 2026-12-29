//! What the CLI and the helper say to each other, one attempt to a connection
//! (docs/versioning.md, "The helper's protocol").
//!
//! 1. The CLI: [`Hello`], a line of JSON with the protocol's version. No credential.
//! 2. The helper: [`Welcome`], a line with its own version, whether it takes a call, and what it
//!    can do. These two lines are the same in every version of the protocol.
//! 3. The CLI: [`Call`], a line with the request and its time limits, then the body's bytes.
//! 4. The helper: [`WRITING`], one byte, right before it writes the request to the server; then
//!    one of [`ANSWER`] and an [`Answer`] line and the body, [`FAILED`] and a [`Failure`] line,
//!    or, only when nothing was written, [`DECLINED`].
//!
//! So a connection that ends before [`WRITING`] is an attempt the server never saw. None of these
//! types is `Debug`: a call holds the machine's token, and may hold a claim's.

use core::time::Duration;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Instant;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// This protocol's version. Any change that the other end's older version can't read raises it.
pub(super) const VERSION: u32 = 1;

/// The capability of making one attempt, as this module says.
pub(super) const ATTEMPT: &str = "attempt";

/// The helper is about to write the request to the server.
pub(super) const WRITING: u8 = b'w';
/// The server's answer follows.
pub(super) const ANSWER: u8 = b'a';
/// Why the attempt failed follows.
pub(super) const FAILED: u8 = b'f';
/// The helper didn't make the attempt, or couldn't connect: the CLI is to make it itself.
pub(super) const DECLINED: u8 = b'd';

/// The longest line: ureq takes at most 64 KiB of an answer's headers, and JSON may escape some.
const MAX_LINE: u64 = 512 * 1024;

/// The CLI's first line.
#[derive(Serialize, Deserialize)]
pub(super) struct Hello {
    /// The CLI's [`VERSION`].
    pub(super) muster_helper: u32,
}

/// The helper's first line.
#[derive(Serialize, Deserialize)]
pub(super) struct Welcome {
    /// The helper's [`VERSION`].
    pub(super) muster_helper: u32,
    /// Whether it takes a call on this connection.
    pub(super) ready: bool,
    /// What it can do.
    pub(super) capabilities: Vec<String>,
}

impl Welcome {
    /// Whether this CLI can make an attempt through the helper that said this.
    pub(super) fn takes_an_attempt(&self) -> bool {
        self.muster_helper == VERSION
            && self.ready
            && self.capabilities.iter().any(|can| can == ATTEMPT)
    }
}

/// One attempt at a request.
#[derive(Serialize, Deserialize)]
pub(super) struct Call {
    /// The server, as the CLI's configuration gives it.
    pub(super) origin: String,
    /// The path and query.
    pub(super) path: String,
    pub(super) method: String,
    pub(super) headers: Vec<(String, String)>,
    /// The length of the body that follows, if there is one.
    pub(super) body: Option<usize>,
    /// What the attempt is given, from when the helper has the call.
    pub(super) whole: Duration,
    /// What resolving the server's name is given, and again connecting.
    pub(super) connect: Duration,
}

/// The server's answer, but for its body, which follows.
#[derive(Serialize, Deserialize)]
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: usize,
}

/// A failed attempt, as much of ureq's error as the CLI needs to act on it and report it as if
/// it were its own.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Failure {
    Timeout(Waited),
    /// An I/O error of the operating system's, by its number.
    Os(i32),
    /// The connection ended.
    Disconnected(String),
    /// An answer that isn't HTTP. A retry may do better, as for the errors above.
    Protocol(String),
    BodyTooLarge(u64),
    HeadersTooLarge(usize, usize),
    /// Anything else, which a retry wouldn't change.
    Other(String),
}

/// What ran out of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Waited {
    Resolve,
    Connect,
    Whole,
}

impl From<&ureq::Error> for Failure {
    fn from(error: &ureq::Error) -> Self {
        match error {
            ureq::Error::Timeout(ureq::Timeout::Resolve) => Self::Timeout(Waited::Resolve),
            ureq::Error::Timeout(ureq::Timeout::Connect) => Self::Timeout(Waited::Connect),
            // Only these three are ever set.
            ureq::Error::Timeout(_) => Self::Timeout(Waited::Whole),
            ureq::Error::Io(e) => match e.raw_os_error() {
                Some(number) => Self::Os(number),
                None => Self::Disconnected(e.to_string()),
            },
            ureq::Error::Protocol(e) => Self::Protocol(e.to_string()),
            ureq::Error::BodyExceedsLimit(limit) => Self::BodyTooLarge(*limit),
            ureq::Error::LargeResponseHeader(got, limit) => Self::HeadersTooLarge(*got, *limit),
            other => Self::Other(other.to_string()),
        }
    }
}

impl From<Failure> for ureq::Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Timeout(Waited::Resolve) => Self::Timeout(ureq::Timeout::Resolve),
            Failure::Timeout(Waited::Connect) => Self::Timeout(ureq::Timeout::Connect),
            Failure::Timeout(Waited::Whole) => Self::Timeout(ureq::Timeout::Global),
            Failure::Os(number) => Self::Io(io::Error::from_raw_os_error(number)),
            Failure::Disconnected(text) => {
                Self::Io(io::Error::new(io::ErrorKind::UnexpectedEof, text))
            }
            Failure::Protocol(text) => Self::Io(io::Error::new(io::ErrorKind::InvalidData, text)),
            Failure::BodyTooLarge(limit) => Self::BodyExceedsLimit(limit),
            Failure::HeadersTooLarge(got, limit) => Self::LargeResponseHeader(got, limit),
            Failure::Other(text) => Self::Other(text.into()),
        }
    }
}

/// One end of a connection between the CLI and the helper, whose reads and writes all end by
/// one instant.
pub(super) struct Timed<'a> {
    stream: &'a UnixStream,
    until: Instant,
}

impl<'a> Timed<'a> {
    pub(super) const fn new(stream: &'a UnixStream, until: Instant) -> Self {
        Self { stream, until }
    }

    /// Moves the instant.
    pub(super) const fn until(&mut self, until: Instant) {
        self.until = until;
    }

    fn left(&self) -> io::Result<Option<Duration>> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(Some(left))
    }
}

/// `set`, but for macOS's refusal of a timeout once the peer has closed (EINVAL): nothing waits
/// on such a socket, and what the peer sent is still to be read (#881).
fn tolerant(set: io::Result<()>) -> io::Result<()> {
    match set {
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
        other => other,
    }
}

/// `result`, with the one kind for time that ran out.
fn timed<T>(result: io::Result<T>) -> io::Result<T> {
    result.map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock => io::ErrorKind::TimedOut.into(),
        _ => e,
    })
}

impl Read for Timed<'_> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        tolerant(self.stream.set_read_timeout(self.left()?))?;
        timed(self.stream.read(into))
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        tolerant(self.stream.set_write_timeout(self.left()?))?;
        timed(self.stream.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Sends `tag`, if any, `value` as a line of JSON, and `body`, in as few writes as they take.
pub(super) fn send(
    out: &mut impl Write,
    tag: Option<u8>,
    value: &impl Serialize,
    body: &[u8],
) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(1024 + body.len());
    bytes.extend(tag);
    serde_json::to_writer(&mut bytes, value)?;
    bytes.push(b'\n');
    bytes.extend_from_slice(body);
    out.write_all(&bytes)
}

/// Reads a line of JSON.
///
/// # Errors
/// `UnexpectedEof` when the connection ends within it or it is too long, `InvalidData` when it
/// isn't a `T`.
pub(super) fn receive<T: DeserializeOwned>(input: &mut impl BufRead) -> io::Result<T> {
    let mut line = Vec::new();
    input.take(MAX_LINE).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    serde_json::from_slice(&line).map_err(|_| io::ErrorKind::InvalidData.into())
}

/// Reads a body of `length` bytes.
pub(super) fn receive_body(input: &mut impl Read, length: usize) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let read = input
        .take(u64::try_from(length).map_err(io::Error::other)?)
        .read_to_end(&mut body)?;
    if read == length {
        Ok(body)
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}
