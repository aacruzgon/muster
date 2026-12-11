//! The live view in a pane: the screens drawn as terminal text with kitty images for
//! the marks, redrawn only on change, at most one frame in flight
//! (docs/spikes/ui-kitty-pane.md, "The chosen design").

mod cells;
mod kitty;
mod term;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::io::Write as _;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use muster::client::Client;
use ratatui_core::buffer::Buffer;

use self::kitty::Images;
pub use self::kitty::Medium;
use self::term::{Input, Pane, PaneSize};
use crate::canvas::{Canvas, Frame, Pixels};
use crate::graphic::{self, CellSize};
use crate::model::Model;
use crate::screens::{self, Screen};
use crate::snapshot::Snapshot;
use crate::theme::{Ink, Mode, Theme};

/// Where the live view's answers come from.
#[derive(Debug)]
pub enum Source {
    /// A running `musterd`, read every `every`.
    Server {
        /// The client, reading as the human.
        client: Client,
        /// How often to read.
        every: Duration,
    },
    /// A snapshot file: a still view, for review.
    File(Snapshot),
}

/// Whether to draw images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Graphics {
    /// When the terminal answers the graphics query.
    Auto,
    /// Never: the text forms only.
    Off,
}

/// How the live view starts.
#[derive(Debug)]
pub struct Options {
    /// The first screen.
    pub screen: Screen,
    /// The theme, or none to follow the terminal's background.
    pub mode: Option<Mode>,
    /// Whether to draw images.
    pub images: Graphics,
    /// How image bytes reach the terminal, or none to choose by host.
    pub medium: Option<Medium>,
    /// The time zone of the clock.
    pub tz: TimeZone,
}

/// How long to wait for the pane's replies to the start-up queries.
const PROBE_WAIT: Duration = Duration::from_millis(500);

/// How long a new pane may keep the server's default size before it is believed.
const FIRST_SIZE_WAIT: Duration = Duration::from_secs(1);

/// How long a frame may wait for the pane to parse the one before it.
const ACK_WAIT: Duration = Duration::from_secs(2);

/// How often the loop wakes with nothing to do: the clock and the ages tick each second.
const TICK: Duration = Duration::from_millis(250);

/// Runs the live view until `q`, Escape or Ctrl-C.
///
/// # Errors
/// When the pane can't be taken or written.
pub fn run(source: Source, options: Options) -> anyhow::Result<()> {
    let pane = Pane::enter()?;
    let inputs = term::reader();
    let mut view = View::start(source, options, &inputs)?;
    let result = view.run(&inputs);
    // An error leaves the same way a quit does: our images deleted, then the pane given
    // back. The temporary files go when `view` drops, on a panic too.
    view.close();
    drop(view);
    drop(pane);
    result
}

/// What the loop keeps between frames.
#[derive(Debug)]
struct View {
    screen: Screen,
    text_form: bool,
    graphics: bool,
    theme: Theme,
    tz: TimeZone,
    snapshot: Snapshot,
    fresh: Option<Receiver<Snapshot>>,
    read_now: Option<mpsc::Sender<()>>,
    size: PaneSize,
    shown: Option<Buffer>,
    images: Images,
    in_flight: Option<Instant>,
    note: Option<(String, Instant)>,
    drawn_second: i64,
}

impl View {
    fn start(
        source: Source,
        options: Options,
        inputs: &Receiver<(Instant, Input)>,
    ) -> anyhow::Result<Self> {
        let mut out = std::io::stdout().lock();
        let ask_background = options.mode.is_none();
        let mut probe = String::from(kitty::PROBE);
        if ask_background {
            probe.insert_str(0, "\x1b]11;?\x1b\\");
        }
        out.write_all(probe.as_bytes())?;
        out.flush()?;
        drop(out);
        let mut graphics = false;
        let mut background = None;
        let deadline = Instant::now() + PROBE_WAIT;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match inputs.recv_timeout(left) {
                Ok((_, Input::Graphics { ok })) => graphics = ok,
                Ok((_, Input::Background(l))) => background = Some(l),
                Ok((_, Input::Attributes)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let mode = options.mode.unwrap_or(match background {
            Some(l) if l < 0.5 => Mode::Dark,
            _ => Mode::Light,
        });
        // A new pane reports the server's default size until its first resize.
        let started = Instant::now();
        let mut size = term::size()?;
        while size.is_default() && started.elapsed() < FIRST_SIZE_WAIT {
            thread::sleep(Duration::from_millis(50));
            size = term::size()?;
        }
        let remote = std::env::var_os("SSH_CONNECTION").is_some();
        let medium = options.medium.unwrap_or(if remote {
            Medium::Inline
        } else {
            Medium::TempFile
        });
        let now = Timestamp::now();
        let (snapshot, fresh, read_now) = match source {
            Source::File(s) => (s, None, None),
            Source::Server { client, every } => {
                let (tx, rx) = mpsc::channel();
                let (ask_tx, ask_rx) = mpsc::channel();
                thread::spawn(move || reads(&client, every, &tx, &ask_rx));
                (Snapshot::empty(now), Some(rx), Some(ask_tx))
            }
        };
        Ok(Self {
            screen: options.screen,
            text_form: false,
            graphics: graphics && options.images == Graphics::Auto,
            theme: Theme::new(mode),
            tz: options.tz,
            snapshot,
            fresh,
            read_now,
            size,
            shown: None,
            images: Images::new(medium),
            in_flight: None,
            note: None,
            drawn_second: 0,
        })
    }

    fn run(&mut self, inputs: &Receiver<(Instant, Input)>) -> anyhow::Result<()> {
        let mut dirty = true;
        loop {
            match inputs.recv_timeout(TICK) {
                Ok((_, input)) => match input {
                    Input::Key('q') | Input::Escape | Input::Interrupt => break,
                    Input::CursorReport => self.in_flight = None,
                    Input::Key(k) => dirty |= self.key(k),
                    // Only failures are answered: the pane refused an image, so the
                    // marks fall back to their text forms rather than leave holes.
                    Input::Graphics { ok: false } if self.graphics => {
                        self.graphics = false;
                        self.shown = None;
                        self.note = Some((
                            "the pane refused an image: text forms".to_owned(),
                            Instant::now(),
                        ));
                        dirty = true;
                    }
                    Input::Graphics { .. } | Input::Attributes | Input::Background(_) => {}
                },
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if let Some(rx) = &self.fresh {
                while let Ok(next) = rx.try_recv() {
                    self.snapshot = self.snapshot.followed_by(next);
                    dirty = true;
                }
            }
            let size = term::size()?;
            if size != self.size {
                self.size = size;
                self.shown = None;
                dirty = true;
            }
            let second = Timestamp::now().as_second();
            if second != self.drawn_second {
                dirty = true;
            }
            if self
                .note
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(3))
            {
                self.note = None;
                dirty = true;
            }
            if self.in_flight.is_some_and(|at| at.elapsed() > ACK_WAIT) {
                self.in_flight = None;
            }
            if dirty && self.in_flight.is_none() {
                self.frame()?;
                self.drawn_second = second;
                dirty = false;
            }
        }
        Ok(())
    }

    /// Deletes our images from the pane. A pane that can't be written any more has
    /// nothing left to delete them from.
    fn close(&mut self) {
        let mut out = String::new();
        self.images.clear(&mut out);
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }

    /// Acts on a key; true when the screen changes.
    fn key(&mut self, k: char) -> bool {
        match k {
            '1' => self.screen = Screen::Overview,
            '5' => self.screen = Screen::Health,
            't' => self.text_form = !self.text_form,
            'r' => {
                if let Some(tx) = &self.read_now {
                    // The reader is gone only when the loop is ending.
                    let _ = tx.send(());
                }
                self.note = Some(("reading now".to_owned(), Instant::now()));
            }
            '2' | '3' | '4' | '6' => {
                self.note = Some((
                    "that view comes later (Phase 4); 1 and 5 are built".to_owned(),
                    Instant::now(),
                ));
            }
            _ => return false,
        }
        self.shown = None;
        true
    }

    /// Draws one frame: the changed cells, then the changed images, in one
    /// synchronized update, then `CSI 6n` to learn when the pane has parsed it.
    fn frame(&mut self) -> anyhow::Result<()> {
        let size = self.size;
        let cell = (size.width_px > 0 && size.cols > 0 && size.rows > 0).then(|| CellSize {
            width: size.width_px / size.cols,
            height: size.height_px / size.rows,
        });
        let pixels = match cell {
            Some(_) if self.graphics && !self.text_form && size.cols >= 60 => Pixels::Drawn,
            _ => Pixels::TextOnly,
        };
        let screen = match (self.screen, self.text_form) {
            (Screen::Overview, true) => Screen::Narrow,
            (s, _) => s,
        };
        // A snapshot file is a still view, shown at its own time; the server's answers
        // are shown against the clock, so their ages keep counting.
        let now = if self.fresh.is_some() {
            Timestamp::now()
        } else {
            self.snapshot.taken_at
        };
        let model = Model::new(&self.snapshot, now, self.tz.clone());
        let mut canvas = Canvas::new(size.cols, size.rows, self.theme, pixels);
        screens::draw(screen, &model, &mut canvas);
        if let Some((note, _)) = &self.note {
            let y = size.rows.saturating_sub(1);
            let x = canvas
                .width()
                .saturating_sub(u16::try_from(note.len()).unwrap_or(0) + 14);
            canvas.text(
                x,
                y,
                note,
                crate::canvas::Pen::new(Ink::Warn).on(Ink::Panel),
            );
        }
        let frame = canvas.finish();

        let mut out = String::from("\x1b[?2026h");
        if self.shown.is_none() {
            self.images.clear(&mut out);
            out.push_str("\x1b[0m\x1b[2J");
        }
        cells::draw(&mut out, self.shown.as_ref(), &frame.cells);
        if let Some(cell) = cell {
            self.marks(&mut out, &frame, cell)?;
        } else {
            self.images.clear(&mut out);
        }
        out.push_str("\x1b[?2026l\x1b[6n");
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(out.as_bytes())?;
        stdout.flush()?;
        self.in_flight = Some(Instant::now());
        self.shown = Some(frame.cells);
        Ok(())
    }

    /// The marks as images: each re-sent only when its content or place changed.
    fn marks(&mut self, out: &mut String, frame: &Frame, cell: CellSize) -> anyhow::Result<()> {
        let mut keep = Vec::with_capacity(frame.marks.len());
        for mark in &frame.marks {
            let a = mark.area;
            let slot = (a.x, a.y, a.width, a.height);
            let w = a.width.saturating_mul(cell.width);
            let h = a.height.saturating_mul(cell.height);
            let mut hasher = DefaultHasher::new();
            format!("{:?}{:?}{w}x{h}{:?}", mark.graphic, mark.bg, frame.theme).hash(&mut hasher);
            let hash = hasher.finish();
            keep.push(slot);
            if !self.images.shows(slot, hash) {
                let rgba = graphic::render(frame.theme, &mark.graphic, mark.bg, w, h, cell);
                self.images.show(out, slot, hash, &rgba, w, h)?;
            }
        }
        self.images.retain(out, &keep);
        Ok(())
    }
}

/// The reader thread: a snapshot every `every`, or at once when asked, sent to the
/// loop. GET requests only. A failed read sends the last answers marked stale.
fn reads(client: &Client, every: Duration, tx: &mpsc::Sender<Snapshot>, ask: &Receiver<()>) {
    let mut last = Snapshot::empty(Timestamp::now());
    loop {
        let now = Timestamp::now();
        let next = match Snapshot::fetch(client, now) {
            Ok(s) => s,
            Err(e) => {
                let mut stale = last.clone().failed(now, e.to_string());
                stale.samples.clear();
                stale
            }
        };
        if next.failure.is_none() {
            last = next.clone();
            last.samples.clear();
        }
        if tx.send(next).is_err() {
            return;
        }
        match ask.recv_timeout(every) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::tz::TimeZone;
    use serde_json::Value;

    use crate::canvas::{Canvas, Pixels};
    use crate::model::Model;
    use crate::screens::{self, Screen};
    use crate::snapshot::Snapshot;
    use crate::theme::{Mode, Theme};

    /// Escapes a hostile task, note, check or metric could carry: OSC 52 (write the
    /// clipboard), OSC 0 (the title), a kitty graphics APC, DCS, CSI as ESC [ and as
    /// the C1 byte, a clear screen, a cursor move, BEL, CR, LF and backspace.
    const HOSTILE: &str = "x\x1b]52;c;ZXZpbA==\x07\x1b]0;owned\x1b\\\x1b_Ga=d,d=A\x1b\\\x1bP+q\x1b\\\u{9b}2J\x1b[2J\x1b[1;1Hy\r\n\x08\u{7f}z";

    fn hostile_snapshot() -> Snapshot {
        let text = include_str!("../../tests/fixtures/needs-you.json");
        let mut s: Value = serde_json::from_str(text).unwrap();
        for t in s["tasks"].as_array_mut().unwrap() {
            t["title"] = Value::from(HOSTILE);
            if let Some(b) = t.get_mut("blocked").and_then(Value::as_object_mut) {
                b.insert("reason".to_owned(), Value::from(HOSTILE));
            }
        }
        for d in s["details"].as_array_mut().unwrap() {
            d["task"]["title"] = Value::from(HOSTILE);
            for n in d["notes"].as_array_mut().into_iter().flatten() {
                n["body"] = Value::from(HOSTILE);
            }
        }
        for c in s["doctor"]["checks"].as_array_mut().unwrap() {
            c["detail"] = Value::from(HOSTILE);
        }
        s["doctor"]["checks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"check": HOSTILE, "level": "warn", "detail": HOSTILE}));
        let metrics = s["metrics"].as_str().unwrap().to_owned();
        let label = HOSTILE.replace(['"', '\\', '\n'], "");
        s["metrics"] = Value::from(format!(
            "{metrics}\nmuster_memory_working_set_bytes{{process=\"{label}\"}} 5\nmuster_notices_total{{kind=\"{label}\"}} 2\n"
        ));
        s["failure"] = Value::from(HOSTILE);
        serde_json::from_value(s).unwrap()
    }

    /// Every escape in `out` is one the writer makes itself: CSI with digits and `;`,
    /// ending in `H` (a move) or `m` (a style), or the synchronized-output pair.
    fn only_our_escapes(out: &str) {
        for (i, _) in out.match_indices('\x1b') {
            let rest = &out[i + 1..];
            let body = rest
                .strip_prefix('[')
                .unwrap_or_else(|| panic!("a non-CSI escape at byte {i}: {:?}", &out[i..i + 12]));
            let end = body
                .find(|c: char| !(c.is_ascii_digit() || c == ';' || c == '?'))
                .unwrap();
            assert!(
                matches!(&body[end..=end], "H" | "m" | "h" | "l"),
                "a foreign CSI at byte {i}: {:?}",
                &out[i..(i + 12).min(out.len())]
            );
        }
        for c in out.chars() {
            assert!(
                c == '\x1b' || !c.is_control(),
                "a control character {c:?} reached the pane"
            );
        }
    }

    #[test]
    fn hostile_text_from_the_server_never_reaches_the_pane_as_an_escape() {
        let s = hostile_snapshot();
        for now in [s.taken_at, s.taken_at + jiff::SignedDuration::from_mins(5)] {
            let model = Model::new(&s, now, TimeZone::UTC);
            for screen in [Screen::Overview, Screen::Health, Screen::Narrow] {
                for (cols, rows, pixels) in [
                    (200, 60, Pixels::Drawn),
                    (120, 50, Pixels::TextOnly),
                    (50, 80, Pixels::TextOnly),
                ] {
                    let mut canvas = Canvas::new(cols, rows, Theme::new(Mode::Dark), pixels);
                    screens::draw(screen, &model, &mut canvas);
                    let frame = canvas.finish();
                    let mut out = String::new();
                    super::cells::draw(&mut out, None, &frame.cells);
                    only_our_escapes(&out);
                    // The text is there, its escapes gone: what an attacker wrote is
                    // shown, not obeyed.
                    let shown: String = (0..rows)
                        .flat_map(|y| (0..cols).map(move |x| (x, y)))
                        .map(|p| frame.cells[p].symbol().to_owned())
                        .collect();
                    assert!(!shown.contains('\x1b'));
                    if screen == Screen::Overview && cols == 200 {
                        assert!(shown.contains("x]52;c;"), "the hostile title isn't drawn");
                    }
                }
            }
        }
    }
}
