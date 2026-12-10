//! Compression of the API, both ways, and only when the other side asks (docs/cli-and-api.md,
//! "Compression").
//!
//! - **Answers** over 1 KiB are compressed by [`answers`], with zstd, or with gzip for a
//!   client that offers gzip and not zstd. The claim's answer, which carries the claim token,
//!   and `GET /v1/stream` never are.
//! - **Request bodies** may be zstd or gzip. [`refuse_unknown_codings`], inside the
//!   authentication layer, refuses any other encoding (415) before the body is read. A body
//!   is decompressed only when its handler reads it: the handler buffers it as received, and
//!   [`decompress`] stops as soon as the output passes the cap (413), so a decompression bomb
//!   costs a bounded amount of memory, about 20 MiB at the peak (docs/security.md).

use std::io::Read;

use axum::body::Body;
use axum::extract::{MatchedPath, Request};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use muster_api::{OPERATIONS, Problem};
use muster_core::ExitCode;
use tower::ServiceExt as _;
use tower_http::compression::Compression;
use tower_http::compression::predicate::SizeAbove;
use zstd::zstd_safe;

use crate::error::{ApiError, ApiResult};

/// The codings a request body may be in, as a 415's `Accept-Encoding` lists them (RFC 7694).
pub(crate) const REQUEST_CODINGS: &str = "zstd, gzip";

/// The smallest answer that is compressed: one byte over 1 KiB.
const SMALLEST_COMPRESSED: u64 = 1025;

/// The operations whose answer is never compressed: both claims, whose answer carries the
/// claim token, so that no compressed length ever depends on one; and the event stream,
/// whose events must leave as they happen, not when a compressor's buffer fills.
const NEVER_COMPRESSED: [&str; 3] = ["claimTask", "claimNext", "streamEvents"];

/// The largest window a zstd frame may declare, as a power of two: 8 MiB, twice the body cap.
const MAX_WINDOW_LOG: u32 = 23;

/// The first four bytes of a zstd frame (RFC 8878, 3.1.1).
const ZSTD_MAGIC: u32 = 0xFD2F_B528;

/// The first four bytes of a skippable frame, whose last four bits may be anything
/// (RFC 8878, 3.1.2).
const SKIPPABLE_MAGIC: u32 = 0x184D_2A50;

/// A content coding `musterd` takes and gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coding {
    /// `zstd`, which is preferred.
    Zstd,
    /// `gzip`, for a client that has no zstd.
    Gzip,
}

impl Coding {
    const fn name(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Gzip => "gzip",
        }
    }
}

// ---- Answers ------------------------------------------------------------------------

/// Compresses an answer over 1 KiB for a request that offers zstd or gzip. A request that
/// offers neither, and an answer that is never compressed, pass through untouched.
pub(crate) async fn answers(mut request: Request, next: Next) -> Response {
    let coding = if never_compressed(&request) {
        None
    } else {
        offered(request.headers())
    };
    let Some(coding) = coding else {
        return next.run(request).await;
    };
    // `tower-http` ranks codings by their q-values, and Muster prefers zstd whatever they
    // are, so it is shown only the coding chosen.
    request.headers_mut().insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static(coding.name()),
    );
    let compression = Compression::new(next).compress_when(SizeAbove::new(SMALLEST_COMPRESSED));
    match compression.oneshot(request).await {
        Ok(response) => response.map(Body::new),
        Err(never) => match never {},
    }
}

/// Whether the route `request` matched is one of [`NEVER_COMPRESSED`].
fn never_compressed(request: &Request) -> bool {
    request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|matched| matched.as_str().strip_prefix("/v1"))
        .is_some_and(|path| {
            OPERATIONS
                .iter()
                .any(|op| op.path == path && NEVER_COMPRESSED.contains(&op.id))
        })
}

/// The coding to answer in: zstd if `Accept-Encoding` offers it with a q-value above 0, else
/// gzip if it offers that, else none.
fn offered(headers: &HeaderMap) -> Option<Coding> {
    let offers = |coding: Coding| {
        headers
            .get_all(header::ACCEPT_ENCODING)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|item| {
                let mut parts = item.split(';').map(str::trim);
                parts
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case(coding.name()))
                    && parts.all(accepts)
            })
    };
    [Coding::Zstd, Coding::Gzip]
        .into_iter()
        .find(|c| offers(*c))
}

/// Whether a parameter of an `Accept-Encoding` item leaves it offered: all do but a q-value
/// that is 0 or isn't a number.
fn accepts(parameter: &str) -> bool {
    match parameter.split_once('=') {
        Some((name, q)) if name.trim().eq_ignore_ascii_case("q") => {
            q.trim().parse::<f32>().is_ok_and(|q| q > 0.0)
        }
        _ => true,
    }
}

// ---- Request bodies -----------------------------------------------------------------

/// A body over the size `musterd` takes (413).
pub(crate) fn too_large(detail: impl Into<String>) -> ApiError {
    Problem::too_large(detail).into()
}

/// The coding of a request's body: `None` when it has no `Content-Encoding`, or `identity`.
/// `x-gzip` is gzip's old name, which a recipient takes as `gzip` (RFC 9110, 8.4.1.3).
///
/// # Errors
/// `unsupported-encoding` (415) for any other coding, or more than one.
pub(crate) fn request_coding(headers: &HeaderMap) -> ApiResult<Option<Coding>> {
    let mut values = headers.get_all(header::CONTENT_ENCODING).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let name = value
        .to_str()
        .ok()
        .filter(|_| values.next().is_none())
        .map(str::trim);
    match name {
        Some(name) if name.eq_ignore_ascii_case("identity") => Ok(None),
        Some(name) if name.eq_ignore_ascii_case("x-gzip") => Ok(Some(Coding::Gzip)),
        Some(name) => [Coding::Zstd, Coding::Gzip]
            .into_iter()
            .find(|coding| name.eq_ignore_ascii_case(coding.name()))
            .map(Some)
            .ok_or_else(unsupported),
        None => Err(unsupported()),
    }
}

fn unsupported() -> ApiError {
    Problem::unsupported_encoding("a request body is zstd, gzip or not encoded, in one coding")
        .into()
}

/// Refuses a request in a coding `musterd` doesn't take, before anything reads its body. It
/// runs after authentication.
pub(crate) async fn refuse_unknown_codings(request: Request, next: Next) -> ApiResult<Response> {
    request_coding(request.headers())?;
    Ok(next.run(request).await)
}

/// `received`, decompressed, if that is at most `cap` bytes. Nothing received is nothing.
///
/// # Errors
/// `too-large` (413) as soon as the output passes `cap`, or for a zstd frame that declares a
/// window over 8 MiB, before the window is allocated; bad input (422) for bytes that aren't
/// whole `coding` data.
pub(crate) fn decompress(coding: Coding, received: &[u8], cap: usize) -> ApiResult<Vec<u8>> {
    if received.is_empty() {
        return Ok(Vec::new());
    }
    let broken = |_| broken(coding);
    match coding {
        Coding::Zstd => {
            check_frames(received)?;
            let mut decoder = zstd::stream::read::Decoder::with_buffer(received).map_err(broken)?;
            decoder.window_log_max(MAX_WINDOW_LOG).map_err(broken)?;
            read_up_to(decoder, coding, cap)
        }
        Coding::Gzip => read_up_to(flate2::read::MultiGzDecoder::new(received), coding, cap),
    }
}

fn broken(coding: Coding) -> ApiError {
    ApiError::new(
        ExitCode::BadInput,
        format!("the body isn't whole {} data", coding.name()),
    )
}

/// All `decoder` gives, reading one byte past `cap` at most.
fn read_up_to(decoder: impl Read, coding: Coding, cap: usize) -> ApiResult<Vec<u8>> {
    let most = u64::try_from(cap)
        .map_err(|_| ApiError::internal("the body cap doesn't fit 64 bits"))?
        .saturating_add(1);
    let mut out = Vec::new();
    decoder
        .take(most)
        .read_to_end(&mut out)
        .map_err(|_| broken(coding))?;
    if out.len() > cap {
        return Err(too_large(format!(
            "the body is over {cap} bytes once decompressed"
        )));
    }
    Ok(out)
}

/// Checks the header of every frame in `rest` before any of it is decompressed. The decoder's
/// own window limit isn't enough: it skips the check for a frame it can decompress in one pass.
fn check_frames(mut rest: &[u8]) -> ApiResult<()> {
    while !rest.is_empty() {
        let magic = rest
            .first_chunk()
            .map(|bytes| u32::from_le_bytes(*bytes))
            .ok_or_else(|| broken(Coding::Zstd))?;
        if magic == ZSTD_MAGIC {
            if declared_window(rest).is_some_and(|window| window > 1 << MAX_WINDOW_LOG) {
                return Err(too_large("the body's zstd window is over 8 MiB"));
            }
        } else if magic & !0xF != SKIPPABLE_MAGIC {
            return Err(broken(Coding::Zstd));
        }
        rest = zstd_safe::find_frame_compressed_size(rest)
            .ok()
            .and_then(|length| rest.get(length..))
            .ok_or_else(|| broken(Coding::Zstd))?;
    }
    Ok(())
}

/// The window the zstd frame that starts `frame` declares (RFC 8878, 3.1.1.1), if its header
/// is all there.
fn declared_window(frame: &[u8]) -> Option<u64> {
    let (&descriptor, rest) = frame.get(4..)?.split_first()?;
    let single_segment = descriptor & 0x20 != 0;
    if !single_segment {
        // The window descriptor: an exponent from 2^10, and eighths of that power to add.
        let &window = rest.first()?;
        let base = 1_u64 << (10 + (window >> 3));
        return Some(base + base / 8 * u64::from(window & 7));
    }
    // A single segment has no window descriptor: its window is its content size, which
    // follows the dictionary id.
    let dictionary_id = [0, 1, 2, 4][usize::from(descriptor & 3)];
    let length = [1, 2, 4, 8][usize::from(descriptor >> 6)];
    let field = rest.get(dictionary_id..dictionary_id + length)?;
    let mut size = [0; 8];
    size[..length].copy_from_slice(field);
    let size = u64::from_le_bytes(size);
    // A two-byte size counts from 256.
    Some(if length == 2 { size + 256 } else { size })
}

/// zstd frames written by hand, for the tests that need one no encoder would make.
#[cfg(test)]
pub(crate) mod frames {
    use super::ZSTD_MAGIC;

    /// The window descriptor of 128 KiB, the largest block.
    pub(crate) const WINDOW_128_KIB: u8 = 7 << 3;
    /// The window descriptor of 8 MiB, the largest allowed.
    pub(crate) const WINDOW_8_MIB: u8 = 13 << 3;
    /// The window descriptor of 9 MiB, the next size up.
    pub(crate) const WINDOW_9_MIB: u8 = (13 << 3) | 1;
    /// The window descriptor of 16 MiB.
    pub(crate) const WINDOW_16_MIB: u8 = 14 << 3;

    /// A frame that declares `window` and holds `content` in one raw block.
    pub(crate) fn raw(window: u8, content: &[u8]) -> Vec<u8> {
        let mut frame = ZSTD_MAGIC.to_le_bytes().to_vec();
        frame.extend([0, window]);
        frame.extend(block_header(0, content.len(), true));
        frame.extend(content);
        frame
    }

    /// A frame of `blocks` run-length blocks, each four bytes that expand to 128 KiB of
    /// zeros, with a content checksum that is wrong: a decoder that reaches the end of it
    /// refuses it as broken.
    pub(crate) fn bomb(blocks: usize) -> Vec<u8> {
        let mut frame = ZSTD_MAGIC.to_le_bytes().to_vec();
        // The descriptor's checksum flag.
        frame.extend([0x04, WINDOW_128_KIB]);
        for i in 0..blocks {
            frame.extend(block_header(1, 128 << 10, i + 1 == blocks));
            frame.push(0);
        }
        frame.extend([0xde, 0xad, 0xbe, 0xef]);
        frame
    }

    fn block_header(kind: u32, size: usize, last: bool) -> [u8; 3] {
        let header = (u32::try_from(size).unwrap() << 3) | (kind << 1) | u32::from(last);
        let [a, b, c, _] = header.to_le_bytes();
        [a, b, c]
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use axum::Router;
    use axum::extract::Path;
    use axum::http::StatusCode;
    use axum::middleware;
    use axum::routing::get;
    use http_body_util::BodyExt as _;

    use super::*;

    const CAP: usize = 4 << 20;

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn zstd(bytes: &[u8]) -> Vec<u8> {
        zstd::bulk::compress(bytes, 0).unwrap()
    }

    #[track_caller]
    fn status(result: ApiResult<Vec<u8>>) -> u16 {
        result.unwrap_err().problem().status()
    }

    #[test]
    fn zstd_is_chosen_whenever_it_is_offered_and_gzip_only_without_it() {
        let cases: [(&[&str], Option<Coding>); 12] = [
            (&["zstd"], Some(Coding::Zstd)),
            (&["gzip"], Some(Coding::Gzip)),
            (&["gzip, zstd"], Some(Coding::Zstd)),
            (&["gzip;q=1.0, zstd;q=0.001"], Some(Coding::Zstd)),
            (&["gzip", "ZSTD"], Some(Coding::Zstd)),
            (&["gzip, deflate, br"], Some(Coding::Gzip)),
            (&["zstd;q=0, gzip"], Some(Coding::Gzip)),
            (&["zstd; q=0.000, gzip;q=0"], None),
            (&["br, deflate"], None),
            (&["identity"], None),
            (&[""], None),
            (&[], None),
        ];
        for (values, want) in cases {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(header::ACCEPT_ENCODING, value.parse().unwrap());
            }
            assert_eq!(offered(&headers), want, "{values:?}");
        }
    }

    #[test]
    fn a_request_is_zstd_gzip_or_not_encoded_in_one_coding() {
        let read = |values: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(header::CONTENT_ENCODING, value.parse().unwrap());
            }
            request_coding(&headers).map_err(|e| e.problem().status())
        };
        assert_eq!(read(&[]), Ok(None));
        assert_eq!(read(&["identity"]), Ok(None));
        assert_eq!(read(&["zstd"]), Ok(Some(Coding::Zstd)));
        assert_eq!(read(&["GZIP"]), Ok(Some(Coding::Gzip)));
        assert_eq!(read(&["x-gzip"]), Ok(Some(Coding::Gzip)));
        assert_eq!(read(&["X-GZip"]), Ok(Some(Coding::Gzip)));
        for values in [
            &["br"][..],
            &["deflate"],
            &["x-zstd"],
            &["x-gzip, gzip"],
            &[""],
            &["zstd, gzip"],
            &["identity, zstd"],
            &["zstd", "zstd"],
        ] {
            assert_eq!(read(values), Err(415), "{values:?}");
        }
    }

    #[test]
    fn a_body_up_to_the_cap_decompresses_and_one_byte_more_is_too_large() {
        for (coding, compress) in [
            (Coding::Zstd, zstd as fn(&[u8]) -> Vec<u8>),
            (Coding::Gzip, gzip),
        ] {
            let full = vec![b' '; CAP];
            assert_eq!(decompress(coding, &compress(&full), CAP).unwrap(), full);
            let over = vec![b' '; CAP + 1];
            assert_eq!(status(decompress(coding, &compress(&over), CAP)), 413);
        }
    }

    #[test]
    fn a_bomb_is_refused_without_being_decompressed_past_the_cap() {
        // 4 KiB that would expand to 128 MiB.
        let bomb = frames::bomb(1024);
        assert!(bomb.len() < 5 << 10, "{} bytes", bomb.len());
        // Its checksum is wrong, which a decoder learns only at its end: the same frame
        // under the cap is broken. So 413, and not 422, says decompression stopped.
        assert_eq!(status(decompress(Coding::Zstd, &frames::bomb(1), CAP)), 422);
        assert_eq!(status(decompress(Coding::Zstd, &bomb, CAP)), 413);
    }

    #[test]
    fn a_gzip_bomb_is_refused_without_being_decompressed_past_the_cap() {
        let mut bomb = gzip(&vec![0; 8 * CAP]);
        // A wrong CRC in the trailer, which a decoder meets only at the end.
        let crc = bomb.len() - 8;
        bomb[crc] ^= 0xff;
        assert_eq!(status(decompress(Coding::Gzip, &bomb, 16 * CAP)), 422);
        assert_eq!(status(decompress(Coding::Gzip, &bomb, CAP)), 413);
    }

    #[test]
    fn a_zstd_window_over_8_mib_is_refused_whatever_the_frame_holds() {
        let ok = frames::raw(frames::WINDOW_8_MIB, b"{}");
        assert_eq!(decompress(Coding::Zstd, &ok, CAP).unwrap(), b"{}");
        for window in [frames::WINDOW_9_MIB, frames::WINDOW_16_MIB] {
            let frame = frames::raw(window, b"{}");
            assert_eq!(status(decompress(Coding::Zstd, &frame, CAP)), 413);
        }
        // After a good frame, and after a skippable one.
        let mut second = ok.clone();
        second.extend(frames::raw(frames::WINDOW_16_MIB, b"{}"));
        assert_eq!(status(decompress(Coding::Zstd, &second, CAP)), 413);
        let mut skipped = (SKIPPABLE_MAGIC + 3).to_le_bytes().to_vec();
        skipped.extend(2_u32.to_le_bytes());
        skipped.extend(b"??");
        skipped.extend(frames::raw(frames::WINDOW_16_MIB, b"{}"));
        assert_eq!(status(decompress(Coding::Zstd, &skipped, CAP)), 413);
        // With a content size as well, small enough for the decoder to take in one pass.
        let mut sized = ZSTD_MAGIC.to_le_bytes().to_vec();
        sized.extend([0x80, frames::WINDOW_16_MIB]);
        sized.extend(2_u32.to_le_bytes());
        sized.extend([0x11, 0, 0]);
        sized.extend(b"{}");
        assert_eq!(status(decompress(Coding::Zstd, &sized, CAP)), 413);
        // A single segment, whose window is its content size: 16 MiB.
        let mut single = ZSTD_MAGIC.to_le_bytes().to_vec();
        single.push(0xa0);
        single.extend((16_u32 << 20).to_le_bytes());
        assert_eq!(status(decompress(Coding::Zstd, &single, CAP)), 413);
    }

    #[test]
    fn a_single_segments_window_is_its_content_size() {
        let header = |tail: &[u8]| {
            let mut frame = ZSTD_MAGIC.to_le_bytes().to_vec();
            frame.extend(tail);
            declared_window(&frame)
        };
        assert_eq!(header(&[0x20, 200]), Some(200));
        // Two bytes count from 256.
        assert_eq!(header(&[0x60, 1, 0]), Some(257));
        // A dictionary id of two bytes comes first.
        assert_eq!(header(&[0xa2, 7, 7, 0, 0, 0x90, 0]), Some(9 << 20));
        assert_eq!(header(&[0xa0, 1]), None);
        assert_eq!(header(&[]), None);
    }

    #[test]
    fn broken_or_cut_off_data_is_bad_input() {
        for (coding, whole) in [
            (Coding::Zstd, zstd(&[b'a'; 4096])),
            (Coding::Gzip, gzip(&[b'a'; 4096])),
        ] {
            assert_eq!(
                status(decompress(coding, &whole[..whole.len() - 3], CAP)),
                422
            );
            assert_eq!(status(decompress(coding, b"{\"title\":\"x\"}", CAP)), 422);
            let mut trailing = whole.clone();
            trailing.extend(b"junk");
            assert_eq!(status(decompress(coding, &trailing, CAP)), 422);
            assert_eq!(decompress(coding, b"", CAP).unwrap(), b"");
        }
    }

    /// A zstd frame header: `descriptor`, then the window byte if it isn't a single segment,
    /// then `size`'s first bytes as the content size field, then `blocks` run-length blocks
    /// of 128 KiB of zeros, the last one marked last. No checksum.
    fn rle_frame(descriptor: u8, window: u8, size: &[u8], blocks: usize) -> Vec<u8> {
        let mut frame = ZSTD_MAGIC.to_le_bytes().to_vec();
        frame.push(descriptor);
        if descriptor & 0x20 == 0 {
            frame.push(window);
        }
        frame.extend(size);
        for i in 0..blocks {
            let last = u32::from(i + 1 == blocks);
            let header = ((128_u32 << 10) << 3) | (1 << 1) | last;
            frame.extend(&header.to_le_bytes()[..3]);
            frame.push(0);
        }
        frame
    }

    #[test]
    fn the_cap_counts_every_frame_and_every_member_together() {
        // Four frames of 1 MiB each are the cap exactly; five are over it.
        let mib = rle_frame(0, frames::WINDOW_128_KIB, &[], 8);
        assert_eq!(
            decompress(Coding::Zstd, &mib.repeat(4), CAP).unwrap().len(),
            CAP
        );
        assert_eq!(status(decompress(Coding::Zstd, &mib.repeat(5), CAP)), 413);
        // A thousand of them, 1 GiB in 4 KiB a frame, stop at the cap.
        assert_eq!(
            status(decompress(Coding::Zstd, &mib.repeat(1024), CAP)),
            413
        );
        // gzip members, concatenated, are one body, and are capped together.
        let member = gzip(&vec![b'a'; 1 << 20]);
        assert_eq!(
            decompress(Coding::Gzip, &member.repeat(4), CAP).unwrap(),
            vec![b'a'; CAP]
        );
        assert_eq!(
            status(decompress(Coding::Gzip, &member.repeat(1000), CAP)),
            413
        );
    }

    #[test]
    fn a_zstd_frame_that_lies_about_its_size_is_refused() {
        // It holds 1 GiB and says 1 byte, which the decoder notices at the first block, or
        // 2^63, which the cap stops: the window is what the descriptor says either way.
        for (size, want) in [(1_u64, 422), (1 << 63, 413)] {
            let frame = rle_frame(0xc0, frames::WINDOW_128_KIB, &size.to_le_bytes(), 8192);
            assert_eq!(
                status(decompress(Coding::Zstd, &frame, CAP)),
                want,
                "{size}"
            );
        }
        // A single segment that says 1 MiB, so a 1 MiB window, and holds more: broken.
        let single = rle_frame(0xa0, 0, &(1_u32 << 20).to_le_bytes(), 16);
        assert_eq!(status(decompress(Coding::Zstd, &single, CAP)), 422);
        // One that says 9 MiB, over the window allowed, whatever it holds.
        let single = rle_frame(0xa0, 0, &(9_u32 << 20).to_le_bytes(), 1);
        assert_eq!(status(decompress(Coding::Zstd, &single, CAP)), 413);
        // A skippable frame that says it is longer than the body is broken, not waited for.
        let mut skippable = SKIPPABLE_MAGIC.to_le_bytes().to_vec();
        skippable.extend(u32::MAX.to_le_bytes());
        skippable.extend(b"{}");
        assert_eq!(status(decompress(Coding::Zstd, &skippable, CAP)), 422);
    }

    #[tokio::test]
    async fn only_an_answer_over_1_kib_is_compressed() {
        let app = Router::new()
            .route(
                "/{length}",
                get(|Path(length): Path<usize>| async move { "a".repeat(length) }),
            )
            .layer(middleware::from_fn(answers));
        for (length, encoding) in [(1024, None), (1025, Some("zstd"))] {
            let request = Request::get(format!("/{length}"))
                .header(header::ACCEPT_ENCODING, "zstd")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let got = response
                .headers()
                .get(header::CONTENT_ENCODING)
                .map(|v| v.to_str().unwrap().to_owned());
            assert_eq!(got.as_deref(), encoding, "{length}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let plain = match encoding {
                Some(_) => zstd::stream::decode_all(&body[..]).unwrap(),
                None => body.to_vec(),
            };
            assert_eq!(plain, "a".repeat(length).into_bytes());
        }
    }

    /// A claim's real answer is a few hundred bytes, under the threshold anyway, so this
    /// gives each of these routes a long one.
    #[tokio::test]
    async fn a_claim_and_the_stream_are_never_compressed_however_long_the_answer() {
        let long = || async { "a".repeat(4096) };
        let mut app = Router::new().route("/v1/tasks/{id}", get(long));
        let excluded: Vec<&str> = NEVER_COMPRESSED
            .iter()
            .map(|id| OPERATIONS.iter().find(|op| op.id == *id).expect(id).path)
            .collect();
        for path in &excluded {
            app = app.route(&format!("/v1{path}"), get(long));
        }
        let app = app.layer(middleware::from_fn(answers));
        let encoding = async |path: String| {
            let request = Request::get(path)
                .header(header::ACCEPT_ENCODING, "zstd, gzip")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.headers().get(header::CONTENT_ENCODING).cloned()
        };
        assert_eq!(excluded, ["/tasks/{id}/claim", "/claims", "/stream"]);
        for path in excluded {
            let path = format!("/v1{}", path.replace("{id}", "uwb-1"));
            assert_eq!(encoding(path.clone()).await, None, "{path}");
        }
        // A route like them, that isn't one of them, is.
        assert_eq!(
            encoding("/v1/tasks/uwb-1".to_owned()).await.unwrap(),
            "zstd"
        );
    }
}
