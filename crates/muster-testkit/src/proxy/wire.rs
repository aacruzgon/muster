//! What the proxy reads of the traffic it forwards, to find the request a cut targets and the
//! answer to it: WebSocket frames (RFC 6455), and the `id` and `method` of the CBOR maps
//! SurrealDB's RPC sends in them. It reads only; what it forwards is the bytes it was given.
//!
//! The SDK (4.0.1) sends each RPC request as one binary frame holding a CBOR map with `id` (an
//! integer the SDK picks) and `method` (`begin`, `query`, `commit`, `health`, ...); the server
//! answers each in one binary frame, a map with the same `id` and a `result` or an `error`.
//! Requests on one connection are answered in any order, and the SDK sends a `health` ping
//! of its own every 5 seconds, so an answer is known by its `id`, never by its place.

/// How many bytes of a frame's payload are kept for [`rpc_fields`]. The SDK's maps put `id`
/// and `method` first (their keys sort first), and the answers a test targets are short.
const KEPT: usize = 4096;
/// How many bytes of the HTTP head before the frames are kept, to tell a WebSocket upgrade
/// from plain HTTP.
const HEAD: usize = 8192;
/// How deeply [`skip`] follows nested CBOR items.
const DEPTH: usize = 64;

/// A frame [`Frames::feed`] completed: where it lies in the stream, and its payload, unmasked,
/// up to [`KEPT`] bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Frame {
    /// The offset of its first byte, counted from the connection's first byte this way.
    pub(super) start: u64,
    /// The offset just past its last byte.
    pub(super) end: u64,
    pub(super) payload: Vec<u8>,
}

/// Follows one direction of a connection frame by frame, once its HTTP head has passed. A
/// connection that isn't a WebSocket upgrade, or sends a frame it can't read, is followed no
/// further: it never yields a frame.
#[derive(Debug)]
pub(super) struct Frames {
    /// Bytes fed so far.
    at: u64,
    stage: Stage,
}

#[derive(Debug)]
enum Stage {
    /// The HTTP request or response that opens the connection, up to its blank line.
    Head(Vec<u8>),
    /// A frame's header, as far as it has come.
    Header { start: u64, bytes: Vec<u8> },
    /// A frame's payload: `left` bytes still to come.
    Payload {
        start: u64,
        left: u64,
        mask: Option<[u8; 4]>,
        seen: u64,
        kept: Vec<u8>,
    },
    /// Not a WebSocket, or lost track: followed no further.
    Off,
}

impl Frames {
    pub(super) fn new() -> Self {
        Self {
            at: 0,
            stage: Stage::Head(Vec::new()),
        }
    }

    /// Reads `bytes`, the next ones in this direction, and returns the frames they complete.
    pub(super) fn feed(&mut self, bytes: &[u8]) -> Vec<Frame> {
        let mut done = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let used = self.step(rest, &mut done);
            self.at += used as u64;
            rest = &rest[used..];
        }
        done
    }

    /// Consumes a prefix of `bytes` (at least one byte), and returns how many it consumed.
    fn step(&mut self, bytes: &[u8], done: &mut Vec<Frame>) -> usize {
        match &mut self.stage {
            Stage::Off => bytes.len(),
            Stage::Head(head) => {
                // One byte at a time: the blank line may come split across reads.
                head.push(bytes[0]);
                if head.ends_with(b"\r\n\r\n") {
                    self.stage = if is_upgrade(head) {
                        Stage::Header {
                            start: self.at + 1,
                            bytes: Vec::new(),
                        }
                    } else {
                        Stage::Off
                    };
                } else if head.len() > HEAD {
                    self.stage = Stage::Off;
                }
                1
            }
            Stage::Header {
                start,
                bytes: header,
            } => {
                let start = *start;
                header.push(bytes[0]);
                match parse_header(header) {
                    Header::More => {}
                    Header::Bad => self.stage = Stage::Off,
                    Header::Done { len, mask } => {
                        let end = self.at + 1;
                        if len == 0 {
                            done.push(Frame {
                                start,
                                end,
                                payload: Vec::new(),
                            });
                            self.stage = Stage::Header {
                                start: end,
                                bytes: Vec::new(),
                            };
                        } else {
                            self.stage = Stage::Payload {
                                start,
                                left: len,
                                mask,
                                seen: 0,
                                kept: Vec::new(),
                            };
                        }
                    }
                }
                1
            }
            Stage::Payload {
                start,
                left,
                mask,
                seen,
                kept,
            } => {
                let take = usize::try_from(*left).map_or(bytes.len(), |l| l.min(bytes.len()));
                for &b in &bytes[..take] {
                    if kept.len() < KEPT {
                        let key = mask.map_or(0, |m| m[(*seen % 4) as usize]);
                        kept.push(b ^ key);
                    }
                    *seen += 1;
                }
                *left -= take as u64;
                if *left == 0 {
                    let end = self.at + take as u64;
                    done.push(Frame {
                        start: *start,
                        end,
                        payload: std::mem::take(kept),
                    });
                    self.stage = Stage::Header {
                        start: end,
                        bytes: Vec::new(),
                    };
                }
                take
            }
        }
    }
}

/// Whether an HTTP head asks for, or grants, a WebSocket upgrade.
fn is_upgrade(head: &[u8]) -> bool {
    String::from_utf8_lossy(head)
        .to_ascii_lowercase()
        .contains("upgrade: websocket")
}

enum Header {
    More,
    Bad,
    Done { len: u64, mask: Option<[u8; 4]> },
}

/// A frame header read so far.
fn parse_header(h: &[u8]) -> Header {
    if h.len() < 2 {
        return Header::More;
    }
    let masked = h[1] & 0x80 != 0;
    let (extra, short) = match h[1] & 0x7f {
        126 => (2, None),
        127 => (8, None),
        n => (0, Some(u64::from(n))),
    };
    let need = 2 + extra + if masked { 4 } else { 0 };
    if h.len() < need {
        return Header::More;
    }
    let len = short.unwrap_or_else(|| {
        h[2..2 + extra]
            .iter()
            .fold(0_u64, |n, &b| (n << 8) | u64::from(b))
    });
    if len > 1 << 40 {
        return Header::Bad;
    }
    let mask = masked.then(|| {
        let m = &h[2 + extra..need];
        [m[0], m[1], m[2], m[3]]
    });
    Header::Done { len, mask }
}

/// The `id` and `method` of a CBOR map at the start of `payload`, as far as it reaches.
pub(super) fn rpc_fields(payload: &[u8]) -> (Option<i64>, Option<String>) {
    let mut r = Reader { bytes: payload };
    let (mut id, mut method) = (None, None);
    let Some((5, Some(pairs))) = r.head() else {
        return (id, method);
    };
    for _ in 0..pairs {
        let Some(key) = r.text() else { break };
        let found = match key.as_str() {
            "id" => r.int().map(|n| id = Some(n)),
            "method" => r.text().map(|m| method = Some(m)),
            _ => r.skip(0),
        };
        if found.is_none() || (id.is_some() && method.is_some()) {
            break;
        }
    }
    (id, method)
}

/// Reads CBOR items from the front of a byte string.
struct Reader<'a> {
    bytes: &'a [u8],
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.bytes.len() < n {
            return None;
        }
        let (taken, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Some(taken)
    }

    /// An item's major type and argument; `None` as the argument for an indefinite length.
    fn head(&mut self) -> Option<(u8, Option<u64>)> {
        let first = self.take(1)?[0];
        let (major, info) = (first >> 5, first & 0x1f);
        let arg = match info {
            0..=23 => Some(u64::from(info)),
            24..=27 => {
                let n = 1 << (info - 24);
                Some(
                    self.take(n)?
                        .iter()
                        .fold(0_u64, |a, &b| (a << 8) | u64::from(b)),
                )
            }
            31 => None,
            _ => return None,
        };
        Some((major, arg))
    }

    fn text(&mut self) -> Option<String> {
        match self.head()? {
            (3, Some(len)) => {
                let bytes = self.take(usize::try_from(len).ok()?)?;
                String::from_utf8(bytes.to_vec()).ok()
            }
            _ => None,
        }
    }

    /// An integer, under any tags.
    fn int(&mut self) -> Option<i64> {
        loop {
            match self.head()? {
                (0, Some(n)) => return i64::try_from(n).ok(),
                (1, Some(n)) => return i64::try_from(n).ok().map(|n| -1 - n),
                (6, Some(_)) => {}
                _ => return None,
            }
        }
    }

    /// Skips one item, whatever it holds.
    fn skip(&mut self, depth: usize) -> Option<()> {
        if depth > DEPTH {
            return None;
        }
        match self.head()? {
            (0 | 1, Some(_)) | (7, _) => Some(()),
            (2 | 3, Some(len)) => self.take(usize::try_from(len).ok()?).map(drop),
            (4, Some(n)) => (0..n).try_for_each(|_| self.skip(depth + 1)),
            (5, Some(n)) => (0..n * 2).try_for_each(|_| self.skip(depth + 1)),
            (6, Some(_)) => self.skip(depth + 1),
            // Indefinite: items up to the break byte.
            (2..=5, None) => loop {
                if self.bytes.first() == Some(&0xff) {
                    self.bytes = &self.bytes[1..];
                    return Some(());
                }
                self.skip(depth + 1)?;
            },
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Frame, Frames, rpc_fields};

    /// A WebSocket frame of `payload`, masked with `mask` if given.
    fn frame(payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
        let mut f = vec![0x82];
        let bit = if mask.is_some() { 0x80 } else { 0 };
        match payload.len() {
            n @ 0..=125 => f.push(bit | u8::try_from(n).unwrap()),
            n @ 126..=65535 => {
                f.push(bit | 0x7e);
                f.extend_from_slice(&u16::try_from(n).unwrap().to_be_bytes());
            }
            n => {
                f.push(bit | 0x7f);
                f.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        match mask {
            Some(m) => {
                f.extend_from_slice(&m);
                f.extend(payload.iter().enumerate().map(|(i, b)| b ^ m[i % 4]));
            }
            None => f.extend_from_slice(payload),
        }
        f
    }

    /// `{"id": id, "method": method}` in CBOR, with a third key after them.
    fn request(id: u8, method: &str) -> Vec<u8> {
        let mut m = vec![0xa3, 0x62, b'i', b'd', 0x18, id, 0x66];
        m.extend_from_slice(b"method");
        m.push(0x60 | u8::try_from(method.len()).unwrap());
        m.extend_from_slice(method.as_bytes());
        m.extend_from_slice(&[0x66, b'p', b'a', b'r', b'a', b'm', b's', 0x80]);
        m
    }

    const UPGRADE: &[u8] = b"GET /rpc HTTP/1.1\r\nUpgrade: websocket\r\n\r\n";

    #[test]
    fn frames_after_the_upgrade_are_found_and_unmasked_across_any_split() {
        let one = request(30, "query");
        let two = request(31, "commit");
        let mut stream = UPGRADE.to_vec();
        stream.extend(frame(&one, Some([1, 2, 3, 4])));
        stream.extend(frame(&two, Some([9, 8, 7, 6])));
        let head = UPGRADE.len() as u64;
        // Every way of splitting the stream in two reads gives the same frames.
        for split in 0..=stream.len() {
            let mut f = Frames::new();
            let mut got = f.feed(&stream[..split]);
            got.extend(f.feed(&stream[split..]));
            let first_end = head + 2 + 4 + one.len() as u64;
            assert_eq!(
                got,
                [
                    Frame {
                        start: head,
                        end: first_end,
                        payload: one.clone()
                    },
                    Frame {
                        start: first_end,
                        end: stream.len() as u64,
                        payload: two.clone()
                    }
                ],
                "split at {split}"
            );
        }
    }

    #[test]
    fn long_frames_use_the_extended_lengths() {
        for len in [125, 126, 65535, 65536] {
            let payload = vec![7_u8; len];
            let mut stream =
                b"HTTP/1.1 101 Switching Protocols\r\nupgrade: WebSocket\r\n\r\n".to_vec();
            let start = stream.len() as u64;
            stream.extend(frame(&payload, None));
            let got = Frames::new().feed(&stream);
            assert_eq!(got.len(), 1, "{len}");
            assert_eq!(got[0].start, start);
            assert_eq!(got[0].end, stream.len() as u64);
            assert_eq!(got[0].payload.len(), len.min(super::KEPT));
        }
    }

    #[test]
    fn plain_http_yields_no_frames() {
        let mut stream = b"POST /v1/notes HTTP/1.1\r\nHost: x\r\n\r\n".to_vec();
        stream.extend(frame(&request(1, "commit"), None));
        assert_eq!(Frames::new().feed(&stream), []);
    }

    #[test]
    fn the_id_and_method_are_read_from_the_map() {
        assert_eq!(
            rpc_fields(&request(42, "commit")),
            (Some(42), Some("commit".to_owned()))
        );
        // Keys in another order, a nested value before them, and a tagged id.
        let mut m = vec![0xa3, 0x66];
        m.extend_from_slice(b"result");
        m.extend_from_slice(&[0xa1, 0x61, b'k', 0x9f, 0x01, 0x02, 0xff]);
        m.extend_from_slice(&[0x62, b'i', b'd', 0xc6, 0x19, 0x01, 0x00]);
        m.extend_from_slice(&[0x66]);
        m.extend_from_slice(b"method");
        m.extend_from_slice(&[0x64]);
        m.extend_from_slice(b"ping");
        assert_eq!(rpc_fields(&m), (Some(256), Some("ping".to_owned())));
        // Not a map, or cut short: as much as there is.
        assert_eq!(rpc_fields(&[0x82, 0x01, 0x02]), (None, None));
        assert_eq!(rpc_fields(&request(5, "commit")[..6]), (Some(5), None));
    }
}
