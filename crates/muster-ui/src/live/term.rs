//! The pane: raw mode and the alternate screen, its size in cells and pixels, and the
//! one thread that reads it (the spike's rule: exactly one stdin reader, so no reply is
//! ever raced for).

use std::io::{self, Read as _, Write as _};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Instant;

use rustix::termios::{self, OptionalActions, Termios};

/// The pane's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PaneSize {
    /// Columns.
    pub(crate) cols: u16,
    /// Rows.
    pub(crate) rows: u16,
    /// Width in pixels; 0 when the terminal doesn't say.
    pub(crate) width_px: u16,
    /// Height in pixels; 0 when the terminal doesn't say.
    pub(crate) height_px: u16,
}

impl PaneSize {
    /// A new pane's size before its first resize: the server's default, 80 × 24 cells
    /// of 640 × 384 px (docs/spikes/ui-kitty-pane.md, "A new pane starts at 80×24").
    pub(crate) fn is_default(self) -> bool {
        (self.cols, self.rows, self.width_px, self.height_px) == (80, 24, 640, 384)
    }
}

/// The pane's size now.
pub(crate) fn size() -> io::Result<PaneSize> {
    let ws = termios::tcgetwinsize(io::stdout())?;
    Ok(PaneSize {
        cols: ws.ws_col,
        rows: ws.ws_row,
        width_px: ws.ws_xpixel,
        height_px: ws.ws_ypixel,
    })
}

/// The pane in raw mode on its alternate screen, until dropped: dropping it, on a quit
/// or a panic, gives the pane back as it was.
#[derive(Debug)]
pub(crate) struct Pane {
    saved: Termios,
}

impl Pane {
    /// Takes the pane: raw mode, the alternate screen, no cursor, no line wrap.
    ///
    /// # Errors
    /// When standard input or output isn't a terminal, or raw mode can't be set.
    pub(crate) fn enter() -> io::Result<Self> {
        let stdin = io::stdin();
        if !termios::isatty(&stdin) || !termios::isatty(io::stdout()) {
            return Err(io::Error::other(
                "muster-ui needs a terminal; `muster-ui render` draws a PNG without one",
            ));
        }
        let saved = termios::tcgetattr(&stdin)?;
        let mut raw = saved.clone();
        raw.make_raw();
        termios::tcsetattr(&stdin, OptionalActions::Now, &raw)?;
        let mut out = io::stdout().lock();
        out.write_all(b"\x1b[?1049h\x1b[?25l\x1b[?7l\x1b[2J")?;
        out.flush()?;
        Ok(Self { saved })
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        // Nothing more can be done if the pane is already gone.
        let _ = out.write_all(b"\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
        let _ = termios::tcsetattr(io::stdin(), OptionalActions::Now, &self.saved);
    }
}

/// What the pane sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Input {
    /// A key, as its character.
    Key(char),
    /// Escape on its own.
    Escape,
    /// Ctrl-C.
    Interrupt,
    /// The reply to `CSI 6n`: the frame before it was parsed.
    CursorReport,
    /// A kitty graphics reply: whether it said `OK`.
    Graphics {
        /// Whether the terminal accepted.
        ok: bool,
    },
    /// The reply to DA1: every query sent before it has been answered.
    Attributes,
    /// The reply to OSC 11: the background's luminance, 0 to 1.
    Background(f64),
}

/// Starts the reader: one thread owns standard input, parses what arrives and sends it
/// on, stamped with when it arrived.
pub(crate) fn reader() -> Receiver<(Instant, Input)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut stdin = io::stdin();
        let mut buf = [0_u8; 4096];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            let n = match stdin.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            let at = Instant::now();
            pending.extend_from_slice(&buf[..n]);
            let (inputs, used) = parse(&pending, true);
            pending.drain(..used);
            for input in inputs {
                if tx.send((at, input)).is_err() {
                    return;
                }
            }
        }
    });
    rx
}

/// Parses `bytes` into inputs, and returns them with how many bytes they used. An
/// unfinished sequence at the end is left for the next read, except a lone ESC that
/// ends a read (`at_end`), which is the Escape key.
pub(crate) fn parse(bytes: &[u8], at_end: bool) -> (Vec<Input>, usize) {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b != 0x1b {
            match b {
                0x03 => out.push(Input::Interrupt),
                0x20..=0x7e => out.push(Input::Key(char::from(b))),
                0x0d => out.push(Input::Key('\r')),
                _ => {}
            }
            i += 1;
            continue;
        }
        let Some(&kind) = bytes.get(i + 1) else {
            if at_end {
                out.push(Input::Escape);
                i += 1;
            }
            break;
        };
        match kind {
            b'[' => {
                let Some(end) = bytes[i + 2..]
                    .iter()
                    .position(|c| (0x40..=0x7e).contains(c))
                else {
                    break;
                };
                let body = &bytes[i + 2..i + 2 + end];
                match bytes[i + 2 + end] {
                    b'R' => out.push(Input::CursorReport),
                    b'c' if body.starts_with(b"?") => out.push(Input::Attributes),
                    _ => {}
                }
                i += 3 + end;
            }
            b'_' | b']' => {
                // APC or OSC, ended by ST (ESC \) or, for OSC, BEL.
                let rest = &bytes[i + 2..];
                let st = rest.windows(2).position(|w| w == b"\x1b\\");
                let bel = (kind == b']')
                    .then(|| rest.iter().position(|c| *c == 0x07))
                    .flatten();
                let (end, len) = match (st, bel) {
                    (Some(s), Some(b)) if b < s => (b, 1),
                    (Some(s), _) => (s, 2),
                    (None, Some(b)) => (b, 1),
                    (None, None) => break,
                };
                let body = &rest[..end];
                if kind == b'_' && body.starts_with(b"G") {
                    let ok = body.windows(3).any(|w| w == b";OK");
                    out.push(Input::Graphics { ok });
                } else if kind == b']'
                    && let Some(l) = background(body)
                {
                    out.push(Input::Background(l));
                }
                i += 2 + end + len;
            }
            _ => {
                // ESC then a key: Alt+key. The ESC is dropped, the key kept, so Alt+5
                // is 5 and doesn't quit the view.
                i += 1;
            }
        }
    }
    (out, i)
}

/// The luminance in an OSC 11 reply, `11;rgb:RRRR/GGGG/BBBB`.
fn background(body: &[u8]) -> Option<f64> {
    let text = std::str::from_utf8(body).ok()?;
    let rgb = text.strip_prefix("11;rgb:")?;
    let mut parts = rgb.split('/').map(|p| {
        let v = u32::from_str_radix(p, 16).ok()?;
        let digits = u32::try_from(p.len()).ok()?;
        let max = 16_u32.checked_pow(digits)?.checked_sub(1)?;
        Some(f64::from(v) / f64::from(max))
    });
    let (r, g, b) = (parts.next()??, parts.next()??, parts.next()??);
    Some(0.2126 * r + 0.7152 * g + 0.0722 * b)
}

#[cfg(test)]
mod tests {
    use super::{Input, parse};

    #[test]
    fn keys_replies_and_a_lone_escape_are_told_apart() {
        let bytes =
            b"5\x1b[12;40R\x1b_Gi=1;OK\x1b\\\x1b[?62;22c\x1b]11;rgb:1616/1717/1b1b\x07q\x1b";
        let (inputs, used) = parse(bytes, true);
        assert_eq!(used, bytes.len());
        assert_eq!(inputs[0], Input::Key('5'));
        assert_eq!(inputs[1], Input::CursorReport);
        assert_eq!(inputs[2], Input::Graphics { ok: true });
        assert_eq!(inputs[3], Input::Attributes);
        assert!(matches!(inputs[4], Input::Background(l) if l < 0.2));
        assert_eq!(inputs[5], Input::Key('q'));
        assert_eq!(inputs[6], Input::Escape);
    }

    #[test]
    fn alt_and_a_key_is_the_key_not_escape() {
        let (inputs, used) = parse(b"\x1b5\x1bq", true);
        assert_eq!(used, 4);
        assert_eq!(inputs, vec![Input::Key('5'), Input::Key('q')]);
    }

    #[test]
    fn an_unfinished_reply_waits_for_the_rest() {
        let (inputs, used) = parse(b"\x1b[12;4", true);
        assert_eq!(inputs, []);
        assert_eq!(used, 0);
        let (inputs, _) = parse(b"\x1b_Gi=1;ENOENT:no\x1b\\", true);
        assert_eq!(inputs, vec![Input::Graphics { ok: false }]);
    }
}
