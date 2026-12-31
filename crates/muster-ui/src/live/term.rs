//! The pane: raw mode and the alternate screen, its size in cells and pixels, and the
//! one thread that reads it (the spike's rule: exactly one stdin reader, so no reply is
//! ever raced for).
//!
//! Ending never waits its turn. A request to end (`q`, Ctrl-C or a signal) is noted in
//! [`Quit`] as it arrives, ahead of whatever input is queued, and the queues are bounded,
//! so a pane that floods the view can't grow them without end (GitHub #707). A view that
//! has taken nothing for [`HELD_WAIT`] loses the input it has no room for, so a quit
//! behind it is still read. A pane that stops reading is given up on by the view's writes
//! ([`super::out`]); if the view is held up elsewhere, [`Quit`] ends the process itself.
//!
//! A panic on another thread than the view's asks the view to end too, and its message is
//! said once the pane is back. It goes by those writes, so line mode never comes back
//! under a reader still at work, and no blocking write holds the terminal.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::cell::Cell;
use std::io::{self, Write as _};
use std::os::fd::AsFd;
use std::panic::PanicHookInfo;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::termios::{self, OptionalActions, Termios};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGWINCH};
use signal_hook::iterator::Signals;

use super::out;
use crate::keys::QUIT;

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
    /// Where the panic hook asks the view to end, once [`Pane::quit`] has made it.
    quit: Arc<OnceLock<Quit>>,
}

impl Pane {
    /// Where a request to end this pane's view is noted. A view that hasn't left when
    /// the pane has taken nothing for [`LEAVE_WAIT`] since one is held up: then `held_up`
    /// is told, the pane is given back and the process ends, without the view.
    pub(crate) fn quit(&self, held_up: impl Fn() + Send + Sync + 'static) -> Quit {
        let saved = self.saved.clone();
        let quit = Quit::new(move |asked, said| {
            held_up();
            leave_anyway(&saved, asked, said);
        });
        let _ = self.quit.set(quit.clone());
        quit
    }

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
        out.write_all(ENTER.as_bytes())?;
        out.flush()?;
        drop(out);
        // A panic's message is printed by the hook, before the pane is dropped: give the
        // pane back first, or the message goes to the alternate screen and is lost.
        let restore = saved.clone();
        let view = thread::current().id();
        let quit = Arc::<OnceLock<Quit>>::default();
        let asked = Arc::clone(&quit);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Where standard error is the pane, said by the view's own writes: a blocking
            // one, on a pane that takes nothing, would hold the terminal and keep every
            // later reset out.
            let to_pane = errors_to_pane();
            let said = if to_pane { report(info) } else { String::new() };
            let on_view = thread::current().id() == view;
            let mut late = false;
            match asked.get() {
                // Another thread's panic: the view ends as on a quit, and says this once
                // the pane is back.
                Some(quit) if !on_view && !panicked_before() => {
                    late = !quit.panicked(&said);
                    if late {
                        // It is back, and what the view had to say is said.
                        let _ = out::write(&said);
                    }
                }
                // The view's own, which ends it here. So does a thread's second one:
                // thrown while the first unwinds, it aborts the process.
                quit => {
                    let earlier = quit.and_then(Quit::said).unwrap_or_default();
                    // Should the process live on, the view still ends.
                    if let Some(quit) = quit.filter(|_| !on_view) {
                        quit.panicked("");
                    }
                    give_back(&restore, &format!("{LEAVE}{earlier}{said}"));
                }
            }
            if !to_pane {
                previous(info);
            }
            // The view has ended well, but this is a failure all the same. A signal it is
            // ending by is still what its sender sees.
            let signalled = || matches!(asked.get().and_then(Quit::asked), Some(Asked::Signal(_)));
            if late && !signalled() {
                signal_hook::low_level::exit(1);
            }
        }));
        Ok(Self { saved, quit })
    }
}

/// What taking the pane writes: the alternate screen, no cursor, no line wrap, and the
/// reports the view follows: the mouse (press, release and motion, as SGR, in pixels
/// where the pane can, mode 1016), focus (1004), the colour scheme (2031) and the size
/// (2048, in-band).
const ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[?7l\x1b[2J\
\x1b[?1000h\x1b[?1003h\x1b[?1006h\x1b[?1016h\x1b[?1004h\x1b[?2031h\x1b[?2048h";

/// What giving the pane back writes: every mode [`ENTER`] set, reset, in reverse.
pub(crate) const LEAVE: &str = "\x1b[?2048l\x1b[?2031l\x1b[?1004l\
\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1000l\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l";

/// Resets the pane's modes, by writing `leave`, then its line discipline, after its input
/// is let go of: left in a read when line mode came back, the reader could keep the
/// process from ending ([`Hold`]). Nothing more can be done if the pane is already gone,
/// so failures are ignored; running it twice is harmless.
fn give_back(saved: &Termios, leave: &str) {
    out::restore(leave);
    // Read until now, so what the pane sent before its reports were off isn't left for
    // the shell.
    INPUT.let_go();
    let _ = termios::tcsetattr(io::stdin(), OptionalActions::Now, saved);
}

/// Whether this thread has panicked before.
fn panicked_before() -> bool {
    thread_local!(static PANICKED: Cell<bool> = const { Cell::new(false) });
    PANICKED.replace(true)
}

/// Whether standard error is the pane itself, rather than sent elsewhere (`2>log`).
fn errors_to_pane() -> bool {
    let errors = termios::ttyname(io::stderr(), Vec::new()).ok();
    errors.is_some_and(|e| termios::ttyname(io::stdout(), Vec::new()).is_ok_and(|o| o == e))
}

/// A panic in words, as Rust's own hook says it, with the backtrace `RUST_BACKTRACE`
/// asks for. Each line ends with a carriage return: the pane may still be raw.
fn report(info: &PanicHookInfo<'_>) -> String {
    let thread = thread::current();
    let name = thread.name().unwrap_or("<unnamed>");
    let mut text = format!("thread '{name}' {info}\n");
    let trace = Backtrace::capture();
    if trace.status() == BacktraceStatus::Captured {
        text = format!("{text}stack backtrace:\n{trace}");
    }
    text.replace('\n', "\r\n")
}

impl Drop for Pane {
    fn drop(&mut self) {
        give_back(&self.saved, LEAVE);
    }
}

/// Gives the pane back and ends the process, with the view held up. The line discipline
/// first, which never blocks; then the modes, and what was `said` by a panic.
fn leave_anyway(saved: &Termios, asked: Asked, said: Option<String>) {
    INPUT.let_go();
    let _ = termios::tcsetattr(io::stdin(), OptionalActions::Now, saved);
    let failed = said.is_some();
    out::abandon(format!("{LEAVE}{}", said.unwrap_or_default()));
    if let Asked::Signal(signal) = asked {
        let _ = signal_hook::low_level::emulate_default_handler(signal);
    }
    signal_hook::low_level::exit(i32::from(failed));
}

/// How many inputs may wait for the view. A pane that sends faster than the view takes
/// them then waits, rather than the view's memory growing.
const QUEUE: usize = 1024;

/// How many reads of the pane, each at most 4 KiB, may wait to be parsed.
const READS: usize = 16;

/// How long the pane takes nothing, once the view is asked to end, before the process
/// ends without the view: longer than the view's own writes wait ([`out::STALL`]), so a
/// view held up by its pane leaves by itself.
const LEAVE_WAIT: Duration = out::STALL.saturating_mul(3);

/// How long a full queue may give the parser no room before the view counts as held up.
const HELD_WAIT: Duration = Duration::from_secs(1);

/// What asked the view to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asked {
    /// `q` or Ctrl-C.
    Key,
    /// SIGTERM, SIGHUP or SIGINT.
    Signal(i32),
    /// A panic on another thread than the view's.
    Panic,
}

/// Whether the view was asked to end, shared by the threads that hear it and the loop,
/// which reads it each turn. Asking starts [`LEAVE_WAIT`], counted again each time the
/// pane takes bytes, after which `or_else` runs.
#[derive(Clone)]
pub(crate) struct Quit {
    /// 0 until asked, [`Quit::KEY`] for a key, [`Quit::PANIC`] for a panic, else the signal.
    asked: Arc<AtomicI32>,
    /// What the panics that asked said, for the pane once it is back.
    said: Arc<Mutex<Said>>,
    or_else: Arc<OrElse>,
}

/// What the panics that asked the view to end said.
#[derive(Debug, Default)]
struct Said {
    /// Some once one has.
    text: Option<String>,
    /// The view has ended and taken it: whoever panics now says it by itself.
    over: bool,
}

/// What ends the process when the view is held up: given what asked, and what a panic said.
type OrElse = dyn Fn(Asked, Option<String>) + Send + Sync;

impl std::fmt::Debug for Quit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Quit").field(&self.asked()).finish()
    }
}

impl Quit {
    const KEY: i32 = -1;
    const PANIC: i32 = -2;

    fn new(or_else: impl Fn(Asked, Option<String>) + Send + Sync + 'static) -> Self {
        Self {
            asked: Arc::default(),
            said: Arc::default(),
            or_else: Arc::new(or_else),
        }
    }

    /// Notes a panic that said `report`, and asks the view to end; false, and nothing noted,
    /// when the view has ended and won't say it.
    fn panicked(&self, report: &str) -> bool {
        let mut said = self.held();
        if said.over {
            return false;
        }
        said.text.get_or_insert_default().push_str(report);
        drop(said);
        self.ask(Asked::Panic);
        true
    }

    fn held(&self) -> MutexGuard<'_, Said> {
        self.said.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the panics that asked the view to end said, taken once; none if none did.
    fn said(&self) -> Option<String> {
        self.held().text.take()
    }

    /// [`Quit::said`] once the view has ended and the pane is back, for the last time.
    pub(crate) fn said_at_last(&self) -> Option<String> {
        let mut said = self.held();
        said.over = true;
        said.text.take()
    }

    /// Notes that the view was asked to end. A signal is kept over a key or a panic, so the
    /// process still ends as its sender expects; a panic is kept over a key.
    fn ask(&self, asked: Asked) {
        let first = match asked {
            Asked::Signal(signal) => self.asked.swap(signal, Ordering::SeqCst) == 0,
            Asked::Key => self
                .asked
                .compare_exchange(0, Self::KEY, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok(),
            Asked::Panic => {
                let first = self
                    .asked
                    .compare_exchange(0, Self::PANIC, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok();
                if !first {
                    let _ = self.asked.compare_exchange(
                        Self::KEY,
                        Self::PANIC,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                }
                first
            }
        };
        if first {
            out::ask();
            let quit = self.clone();
            thread::spawn(move || {
                loop {
                    let still = out::still();
                    if still >= LEAVE_WAIT {
                        break;
                    }
                    thread::sleep(LEAVE_WAIT.saturating_sub(still));
                }
                if let Some(asked) = quit.asked() {
                    (quit.or_else)(asked, quit.said());
                }
            });
        }
    }

    /// What asked the view to end, if anything has.
    pub(crate) fn asked(&self) -> Option<Asked> {
        match self.asked.load(Ordering::SeqCst) {
            0 => None,
            Self::KEY => Some(Asked::Key),
            Self::PANIC => Some(Asked::Panic),
            signal => Some(Asked::Signal(signal)),
        }
    }
}

/// What the pane sent.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Input {
    /// A key, as its character.
    Key(char),
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Home.
    Home,
    /// End.
    End,
    /// Escape on its own.
    Escape,
    /// Ctrl-C.
    Interrupt,
    /// The reply to `CSI 6n`: where the cursor is, 1-based, which says which frame was
    /// parsed.
    CursorReport {
        /// Its row.
        row: u16,
        /// Its column.
        col: u16,
    },
    /// A kitty graphics reply: whether it said `OK`, the image it names, and its
    /// message.
    Graphics {
        /// Whether the terminal accepted.
        ok: bool,
        /// The image id (`i=`), when the reply names one.
        id: Option<u32>,
        /// The terminal's own words, such as `ENOENT:No such file or directory`, with
        /// control characters dropped and cut to [`MESSAGE_MAX`] characters.
        message: String,
    },
    /// The reply to DA1: every query sent before it has been answered.
    Attributes,
    /// The reply to OSC 11: the background's luminance, 0 to 1.
    Background(f64),
    /// A colour-scheme report (mode 2031, `CSI ? 997 ; 1|2 n`): whether it is dark.
    Scheme {
        /// Dark (1) rather than light (2).
        dark: bool,
    },
    /// The pane gained (`CSI I`) or lost (`CSI O`) focus.
    Focus(bool),
    /// A DECRQM reply (`CSI ? mode ; state $ y`): whether `mode` is set.
    Mode {
        /// The mode asked about.
        mode: u16,
        /// Set (1 or 3) rather than reset or unknown.
        set: bool,
    },
    /// The pane's size changed: an in-band report (mode 2048) carries it; SIGWINCH
    /// doesn't, and the size is read.
    Resized(Option<PaneSize>),
    /// A mouse report (SGR, mode 1006 or 1016): the button code, where (1-based, in
    /// cells or pixels by the mode), and whether it was a press or a motion rather
    /// than a release.
    Mouse {
        /// The button code: 0–2 buttons, +32 motion, 64 and 65 the wheel.
        code: u16,
        /// The column or pixel, 1-based.
        x: u16,
        /// The row or pixel, 1-based.
        y: u16,
        /// `M` rather than `m`.
        down: bool,
    },
    /// Up, as an arrow key.
    Up,
    /// Down, as an arrow key.
    Down,
    /// A signal that ends the view: SIGTERM, SIGHUP or SIGINT from outside.
    Signal(i32),
}

/// The most characters of a graphics reply's message kept.
pub(crate) const MESSAGE_MAX: usize = 160;

/// How long an unfinished sequence waits for the rest of its bytes. A reply or a mouse
/// report can arrive in two reads (over SSH, or at a full buffer); an Escape, Alt+`[`
/// or Alt+`]` pressed on its own never gets a rest. After this long it is taken as
/// keys, so a lone ESC is Escape and an `ESC ]` no reply ends doesn't swallow every key
/// after it.
const SEQUENCE_WAIT: Duration = Duration::from_millis(50);

/// How long one wait for input lasts before the reader looks whether to stop.
const READ_WAIT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 50_000_000,
};

/// The reader's hold on the pane's input, which it can be made to let go of.
///
/// It must be out of the input before line mode comes back. Left in a read then, under
/// input that never stops, it waits in the kernel where no signal reaches it, SIGKILL
/// included, and the process can't end: line mode drops what it has no room for, so the
/// kernel is never done taking the input in.
#[derive(Debug)]
struct Hold {
    let_go: AtomicBool,
    /// Held by the reader while it waits for input or reads it.
    reading: Mutex<()>,
}

/// The hold on standard input.
static INPUT: Hold = Hold::new();

impl Hold {
    const fn new() -> Self {
        Self {
            let_go: AtomicBool::new(false),
            reading: Mutex::new(()),
        }
    }

    /// Reads what `from` has into `buf`, waiting for some; none once let go of, or when
    /// there is no more to read.
    fn read(&self, from: impl AsFd, buf: &mut [u8]) -> Option<usize> {
        loop {
            let _reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
            if self.let_go.load(Ordering::SeqCst) {
                return None;
            }
            let mut ready = [PollFd::new(&from, PollFlags::IN)];
            match poll(&mut ready, Some(&READ_WAIT)) {
                Ok(0) | Err(Errno::INTR) => continue,
                Ok(_) => {}
                Err(_) => return None,
            }
            match rustix::io::read(&from, &mut *buf) {
                Err(Errno::INTR | Errno::AGAIN) => {}
                Ok(0) | Err(_) => return None,
                Ok(n) => return Some(n),
            }
        }
    }

    /// Ends the reads, and waits for one in progress: a [`READ_WAIT`] at most, and not
    /// for ever should the reader be stuck already.
    fn let_go(&self) {
        self.let_go.store(true, Ordering::SeqCst);
        let end = Instant::now() + HELD_WAIT;
        while matches!(self.reading.try_lock(), Err(TryLockError::WouldBlock))
            && Instant::now() < end
        {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Starts the reader: one thread owns standard input and passes on what it reads;
/// another parses it and sends the inputs on, stamped with when they arrived. `q`, Ctrl-C
/// and the signals are noted in `quit` as they arrive.
pub(crate) fn reader(quit: Quit) -> Receiver<(Instant, Input)> {
    let (tx, rx) = mpsc::sync_channel(QUEUE);
    signals(tx.clone(), quit.clone());
    let (bytes_tx, bytes_rx) = mpsc::sync_channel::<(Instant, Vec<u8>)>(READS);
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut buf = [0_u8; 4096];
        while let Some(n) = INPUT.read(&stdin, &mut buf) {
            #[cfg(test)]
            tests::fault("reader", &buf[..n]);
            if bytes_tx.send((Instant::now(), buf[..n].to_vec())).is_err() {
                return;
            }
        }
    });
    thread::spawn(move || {
        let mut pending: Vec<u8> = Vec::new();
        // When the unfinished sequence at the head of `pending` began to arrive.
        let mut since = Instant::now();
        // The view is held up: what it has no room for is dropped.
        let mut held = false;
        loop {
            let next = if pending.is_empty() {
                bytes_rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                bytes_rx.recv_timeout(SEQUENCE_WAIT.saturating_sub(since.elapsed()))
            };
            let at = match next {
                Ok((at, bytes)) => {
                    if pending.is_empty() {
                        since = at;
                    }
                    pending.extend_from_slice(&bytes);
                    #[cfg(test)]
                    tests::fault("parser", &pending);
                    at
                }
                Err(RecvTimeoutError::Timeout) => Instant::now(),
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let (inputs, used) = take(&pending, since.elapsed() >= SEQUENCE_WAIT);
            if used > 0 {
                since = at;
            }
            pending.drain(..used);
            // Before any is sent, which may wait for room in the queue.
            if inputs
                .iter()
                .any(|i| matches!(i, Input::Key(QUIT) | Input::Interrupt))
            {
                quit.ask(Asked::Key);
            }
            for input in inputs {
                let Some(now_held) = pass(&tx, (at, input), held, HELD_WAIT) else {
                    return;
                };
                held = now_held;
            }
        }
    });
    rx
}

/// Queues `input` for the view, waiting for room. After `wait` ([`HELD_WAIT`]) without any, or
/// at once while already `held`, it is dropped instead, so what follows it (a `q`) is still
/// read. Returns whether the view is held up, or none when it is gone.
fn pass<T>(tx: &SyncSender<T>, mut input: T, held: bool, wait: Duration) -> Option<bool> {
    let since = Instant::now();
    loop {
        match tx.try_send(input) {
            Ok(()) => return Some(false),
            Err(TrySendError::Disconnected(_)) => return None,
            Err(TrySendError::Full(back)) => input = back,
        }
        if held || since.elapsed() >= wait {
            return Some(true);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Parses `pending` into inputs, and returns them with how many bytes they used. An
/// unfinished sequence at the end waits for its rest, unless it has waited
/// [`SEQUENCE_WAIT`] (`waited`): then its ESC is Escape when alone, and dropped
/// otherwise, so what follows it reads as keys (Alt+`]` then `q` quits).
pub(crate) fn take(pending: &[u8], waited: bool) -> (Vec<Input>, usize) {
    let (mut inputs, mut used) = parse(pending, false);
    // With anything before it read, the unfinished one is newer than what waited.
    if waited && used == 0 && !pending.is_empty() {
        // `parse` stops only at an ESC: Escape when alone, else skipped and the rest
        // read again. A sequence left unfinished there waits its own turn.
        if pending.len() - used == 1 {
            inputs.push(Input::Escape);
            used += 1;
        } else {
            let (more, n) = parse(&pending[used + 1..], false);
            inputs.extend(more);
            used += 1 + n;
        }
    }
    (inputs, used)
}

/// Starts the thread that turns signals into inputs: SIGWINCH into [`Input::Resized`]
/// at once, rather than at the loop's next tick, and SIGTERM, SIGHUP and SIGINT into
/// [`Input::Signal`], so the view leaves as on a quit and gives the pane back. Without
/// it (the handlers can't be set) the size is still read every tick, and a signal ends
/// the process as before. It never waits for room in the queue: a full one wakes the view
/// anyway, which reads `quit` and the pane's size each turn.
fn signals(tx: mpsc::SyncSender<(Instant, Input)>, quit: Quit) {
    let Ok(mut signals) = Signals::new([SIGWINCH, SIGTERM, SIGHUP, SIGINT]) else {
        return;
    };
    thread::spawn(move || {
        for signal in signals.forever() {
            let input = if signal == SIGWINCH {
                Input::Resized(None)
            } else {
                quit.ask(Asked::Signal(signal));
                Input::Signal(signal)
            };
            if let Err(TrySendError::Disconnected(_)) = tx.try_send((Instant::now(), input)) {
                return;
            }
        }
    });
}

/// The longest a sequence may be before it is given up: far more than any reply or report
/// the view asks for, and the most an unfinished one can hold back.
const MAX_SEQUENCE: usize = 4096;

/// Parses `bytes` into inputs, and returns them with how many bytes they used. An
/// unfinished sequence at the end is left for the next read, except a lone ESC at the
/// end when `at_end`, which is the Escape key. A sequence that another ESC interrupts, or
/// longer than [`MAX_SEQUENCE`], never ends: its ESC is dropped and the rest read, but
/// for an interrupted CSI's parameters, which are dropped with it.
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
                let rest = &bytes[i + 2..];
                let Some(end) = rest
                    .iter()
                    .take(MAX_SEQUENCE)
                    .position(|c| (0x40..=0x7e).contains(c) || *c == 0x1b)
                else {
                    if rest.len() < MAX_SEQUENCE {
                        break;
                    }
                    i += 1;
                    continue;
                };
                if rest[end] == 0x1b {
                    // Another ESC came first: the parameters that did arrive are no
                    // keys, and what isn't a parameter (a Ctrl-C) is read.
                    i += 2 + rest[..end]
                        .iter()
                        .take_while(|c| (0x20..=0x3f).contains(*c))
                        .count();
                    continue;
                }
                let body = &bytes[i + 2..i + 2 + end];
                if let Some(input) = csi(body, bytes[i + 2 + end]) {
                    out.push(input);
                }
                i += 3 + end;
            }
            b'_' | b']' => {
                // APC or OSC, ended by ST (ESC \) or, for OSC, BEL.
                let rest = &bytes[i + 2..];
                let stop = rest
                    .iter()
                    .take(MAX_SEQUENCE)
                    .position(|&c| c == 0x1b || (kind == b']' && c == 0x07));
                let len = match stop.map(|end| (rest[end], rest.get(end + 1))) {
                    Some((0x07, _)) => 1,
                    Some((_, Some(b'\\'))) => 2,
                    // The rest of the ST, or of the sequence, is still to come.
                    Some((_, None)) => break,
                    None if rest.len() < MAX_SEQUENCE => break,
                    // Another ESC came first, or it is too long to be one.
                    _ => {
                        i += 1;
                        continue;
                    }
                };
                let end = stop.unwrap_or_default();
                let body = &rest[..end];
                if kind == b'_' && body.starts_with(b"G") {
                    out.push(graphics(&body[1..]));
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

/// The input a CSI sequence means: its parameters and intermediates (`body`) and its
/// final byte.
fn csi(body: &[u8], last: u8) -> Option<Input> {
    let numbers = |text: &[u8]| -> Vec<u16> {
        std::str::from_utf8(text)
            .unwrap_or_default()
            .split(';')
            .map(|n| n.parse().unwrap_or(0))
            .collect()
    };
    match (last, body.first()) {
        (b'R', _) => match numbers(body)[..] {
            [row, col] => Some(Input::CursorReport { row, col }),
            _ => None,
        },
        (b'c', Some(b'?')) => Some(Input::Attributes),
        (b'A', None) => Some(Input::Up),
        (b'B', None) => Some(Input::Down),
        (b'H', None) => Some(Input::Home),
        (b'F', None) => Some(Input::End),
        // The numbered forms: which a pane sends for Home and End is its own choice.
        (b'~', _) => match numbers(body)[..] {
            [1 | 7] => Some(Input::Home),
            [4 | 8] => Some(Input::End),
            [5] => Some(Input::PageUp),
            [6] => Some(Input::PageDown),
            _ => None,
        },
        (b'I', None) => Some(Input::Focus(true)),
        (b'O', None) => Some(Input::Focus(false)),
        (b'M' | b'm', Some(b'<')) => match numbers(&body[1..])[..] {
            [code, x, y] => Some(Input::Mouse {
                code,
                x,
                y,
                down: last == b'M',
            }),
            _ => None,
        },
        (b'n', Some(b'?')) => match numbers(&body[1..])[..] {
            [997, scheme] => Some(Input::Scheme { dark: scheme == 1 }),
            _ => None,
        },
        (b'y', Some(b'?')) => {
            let digits = body[1..].strip_suffix(b"$")?;
            match numbers(digits)[..] {
                [mode, state] => Some(Input::Mode {
                    mode,
                    set: matches!(state, 1 | 3),
                }),
                _ => None,
            }
        }
        (b't', Some(b'4')) => match numbers(body)[..] {
            [48, rows, cols, height_px, width_px] => Some(Input::Resized(Some(PaneSize {
                cols,
                rows,
                width_px,
                height_px,
            }))),
            _ => None,
        },
        _ => None,
    }
}

/// A kitty graphics reply's body after its `G`: `keys;message`, such as
/// `i=31;OK` or `i=1297416193;ENOENT:No such file or directory`.
fn graphics(body: &[u8]) -> Input {
    let text = String::from_utf8_lossy(body);
    let (keys, message) = text.split_once(';').unwrap_or((&text, ""));
    let id = keys
        .split(',')
        .find_map(|kv| kv.strip_prefix("i="))
        .and_then(|n| n.parse().ok());
    Input::Graphics {
        ok: message == "OK",
        id,
        message: message
            .chars()
            .filter(|c| !c.is_control())
            .take(MESSAGE_MAX)
            .collect(),
    }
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
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read as _, Write as _};
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::process::ExitStatusExt as _;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::Path;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use jiff::tz::TimeZone;
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::process::{Pid, Resource, Rlimit, Signal, kill_process, setrlimit};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{self, LocalModes, Winsize};

    use super::{INPUT, Input, LEAVE, parse};
    use crate::live::{Graphics, Options, Source};
    use crate::screens::Screen;
    use crate::theme::{Mode, Style};

    /// The case a child process of these tests runs on a pane of its own.
    const CASE: &str = "MUSTER_UI_TEST_PANE";
    /// The directory where it and the test leave marks for each other.
    const MARKS: &str = "MUSTER_UI_TEST_MARKS";

    /// The input thread a child of these tests has panic, when it reads a `!`.
    const FAULT: &str = "MUSTER_UI_TEST_FAULT";

    pub(super) fn fault(thread: &str, bytes: &[u8]) {
        let asked = std::env::var(FAULT).is_ok_and(|named| named == thread);
        assert!(!(asked && bytes.contains(&b'!')), "the {thread} broke");
    }

    /// The whole view, on a still snapshot.
    fn view() {
        let snapshot = include_str!("../../tests/fixtures/needs-you.json");
        let options = Options {
            screen: Screen::Overview,
            mode: Some(Mode::Dark),
            style: Style::Vivid,
            config: None,
            warning: None,
            images: Graphics::Off,
            medium: None,
            tz: TimeZone::UTC,
            reads: None,
        };
        let snapshot = serde_json::from_str(snapshot).expect("the fixture");
        crate::live::run(Source::File(Box::new(snapshot)), options).expect("the view ran");
    }

    /// Panics while its thread unwinds, which aborts the process.
    struct Bomb;

    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("and broke again");
        }
    }

    /// What runs in the child: the real pane on real standard input and output, in a
    /// process whose panic hook and input are its own. Run with the other tests, it does
    /// nothing.
    #[test]
    fn in_a_pane() {
        let (Ok(case), Some(marks)) = (std::env::var(CASE), std::env::var_os(MARKS)) else {
            return;
        };
        let marks = Path::new(&marks);
        if case == "view" {
            return view();
        }
        let pane = super::Pane::enter().expect("the pane taken");
        match case.as_str() {
            "drop" => {
                let watch = watch_let_go(marks);
                drop(pane);
                finish(watch);
                assert!(!raw(), "the pane is still raw");
            }
            "view panic" => {
                let watch = watch_let_go(marks);
                assert!(catch_unwind(|| panic!("the view broke")).is_err());
                finish(watch);
                assert!(!raw(), "the pane is still raw");
            }
            "held up after a panic" => {
                let _quit = pane.quit(|| {});
                let _watch = watch_let_go(marks);
                assert!(thread::spawn(|| panic!("a worker broke")).join().is_err());
                // The view, held up: the process ends without it.
                thread::sleep(Duration::from_secs(60));
            }
            "aborting panic" => {
                // No core is left of the abort.
                let none = Rlimit {
                    current: Some(0),
                    maximum: Some(0),
                };
                setrlimit(Resource::Core, none).expect("set");
                let _quit = pane.quit(|| {});
                let ended = thread::spawn(|| {
                    let _bomb = Bomb;
                    panic!("a worker broke");
                })
                .join();
                panic!("lived on: {ended:?}");
            }
            "forced exit" => {
                let _watch = watch_let_go(marks);
                pane.quit(|| {}).ask(super::Asked::Key);
                // The view, held up: the process ends without it.
                thread::sleep(Duration::from_secs(60));
            }
            "late panic" => {
                let quit = pane.quit(|| {});
                quit.ask(super::Asked::Key);
                drop(pane);
                assert_eq!(quit.said_at_last(), None);
                // The view has ended: what is left of the process is its last lines.
                let ended = thread::spawn(|| panic!("a worker broke late")).join();
                panic!("lived on: {ended:?}");
            }
            "late panic under a signal" => {
                let quit = pane.quit(|| {});
                quit.ask(super::Asked::Signal(15));
                drop(pane);
                assert_eq!(quit.said_at_last(), None);
                let ended = thread::spawn(|| panic!("a worker broke late")).join();
                assert!(ended.is_err());
                // Where the view would end as the signal does.
                signal_hook::low_level::exit(9);
            }
            "caught panic" => {
                let quit = pane.quit(|| {});
                let worker = thread::spawn(|| {
                    let _ = catch_unwind(|| panic!("a worker broke"));
                    panic!("and broke again");
                });
                assert!(worker.join().is_err());
                // Both are said by then, but the view still ends, as a failure.
                let failed = quit.said().is_some_and(|said| said.is_empty());
                drop(pane);
                signal_hook::low_level::exit(if failed { 7 } else { 1 });
            }
            "stalled panic" => {
                let _inputs = super::reader(pane.quit(|| {}));
                mark(marks, "ready");
                until("never told to go", || marks.join("go").exists());
                let marks = marks.to_owned();
                thread::spawn(move || {
                    until("the panic wrote nothing", super::out::writing);
                    mark(&marks, "writing");
                });
                let ended = catch_unwind(AssertUnwindSafe(move || {
                    let _pane = pane;
                    // Far more than a pane that reads nothing has room for.
                    panic!("{}", "x".repeat(1 << 20));
                }));
                // Straight out: the test harness's own words would wait on the pane.
                signal_hook::low_level::exit(if ended.is_err() { 7 } else { 1 });
            }
            other => panic!("no case {other}"),
        }
    }

    fn raw() -> bool {
        !termios::tcgetattr(io::stdin())
            .expect("the pane's modes")
            .local_modes
            .contains(LocalModes::ICANON)
    }

    /// A pseudo-terminal: the terminal's end, and what opens the program's.
    fn pty() -> (File, impl Fn() -> File) {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("a pseudo-terminal");
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC).expect("set");
        grantpt(&master).expect("granted");
        unlockpt(&master).expect("unlocked");
        let name = ptsname(&master, Vec::new()).expect("a name");
        let noctty = i32::try_from(OpenptFlags::NOCTTY.bits()).expect("a flag");
        let open = move || {
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(noctty)
                .open(name.to_str().expect("UTF-8"))
                .expect("the program end")
        };
        (File::from(master), open)
    }

    fn mark(marks: &Path, name: &str) {
        std::fs::write(marks.join(name), "").expect("marked");
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < end, "{what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Marks, in `let go`, whether the pane was still raw when its input was let go of.
    /// It holds what the input is read under, so whoever lets go waits for it, and is
    /// seen waiting. No reader runs meanwhile.
    fn watch_let_go(marks: &Path) -> (mpsc::Sender<()>, JoinHandle<()>) {
        let seen = marks.join("let go");
        let (held, holding) = mpsc::channel();
        let (over, ended) = mpsc::channel::<()>();
        let watch = thread::spawn(move || {
            let _reading = INPUT.reading.lock().expect("not poisoned");
            held.send(()).expect("awaited");
            while !INPUT.let_go.load(Ordering::SeqCst) {
                if ended.try_recv() == Err(mpsc::TryRecvError::Disconnected) {
                    return;
                }
                thread::sleep(Duration::from_millis(1));
            }
            std::fs::write(seen, if raw() { "raw" } else { "cooked" }).expect("marked");
        });
        holding.recv().expect("held");
        (over, watch)
    }

    fn finish((over, watch): (mpsc::Sender<()>, JoinHandle<()>)) {
        drop(over);
        watch.join().expect("the watch ends");
    }

    /// [`in_a_pane`] running a case, and the test's end of its pane.
    struct InAPane {
        child: Child,
        slave: File,
        /// The pane's end opened once more, for the test to fill without changing how
        /// the child's writes go.
        fill: File,
        marks: tempfile::TempDir,
        /// The terminal's end, for typing.
        keys: File,
        /// What has been read so far.
        out: Arc<Mutex<Vec<u8>>>,
        /// Set while the test reads nothing from the pane.
        stalled: Arc<AtomicBool>,
        /// Set once what reads the pane has seen `stalled`.
        parked: Arc<AtomicBool>,
        over: Arc<AtomicBool>,
        /// Returns the terminal's end, which keeps the pane open.
        reading: Option<JoinHandle<File>>,
    }

    impl InAPane {
        fn start(case: &str, errors: Option<&Path>, env: &[(&str, &str)]) -> Self {
            let (master, open) = pty();
            let (slave, fill) = (open(), open());
            rustix::io::ioctl_fionbio(&fill, true).expect("non-blocking");
            let size = Winsize {
                ws_row: 40,
                ws_col: 120,
                ws_xpixel: 1680,
                ws_ypixel: 1120,
            };
            termios::tcsetwinsize(&slave, size).expect("sized");

            let marks = tempfile::tempdir().expect("a temporary directory");
            let stdio = || Stdio::from(slave.try_clone().expect("cloned"));
            let errors =
                errors.map_or_else(stdio, |path| Stdio::from(File::create(path).expect("made")));
            let child = Command::new(std::env::current_exe().expect("this test"))
                .args(["--exact", "live::term::tests::in_a_pane", "--nocapture"])
                .env(CASE, case)
                .env(MARKS, marks.path())
                .env_remove("RUST_BACKTRACE")
                .envs(env.iter().copied())
                .stdin(stdio())
                .stdout(stdio())
                .stderr(errors)
                .spawn()
                .expect("the child starts");

            let [stalled, parked, over] = <[Arc<AtomicBool>; 3]>::default();
            let keys = master.try_clone().expect("cloned");
            let out = Arc::<Mutex<Vec<u8>>>::default();
            let reading = {
                let mut from = master;
                let out = Arc::clone(&out);
                let [stalled, parked, over] = [&stalled, &parked, &over].map(Arc::clone);
                thread::spawn(move || {
                    let mut buf = [0_u8; 4096];
                    let wait = Timespec {
                        tv_sec: 0,
                        tv_nsec: 50_000_000,
                    };
                    loop {
                        if stalled.load(Ordering::SeqCst) {
                            parked.store(true, Ordering::SeqCst);
                            thread::sleep(Duration::from_millis(5));
                        } else if poll(&mut [PollFd::new(&from, PollFlags::IN)], Some(&wait))
                            != Ok(0)
                        {
                            let n = from.read(&mut buf).expect("read");
                            out.lock()
                                .expect("not poisoned")
                                .extend_from_slice(&buf[..n]);
                        } else if over.load(Ordering::SeqCst) {
                            return from;
                        }
                    }
                })
            };
            Self {
                child,
                slave,
                fill,
                marks,
                keys,
                out,
                stalled,
                parked,
                over,
                reading: Some(reading),
            }
        }

        /// How it ended, everything it wrote, and whether line mode is back.
        fn end(&mut self) -> (ExitStatus, String, bool) {
            let end = Instant::now() + Duration::from_secs(30);
            let status = loop {
                if let Some(status) = self.child.try_wait().expect("waited") {
                    break status;
                }
                assert!(Instant::now() < end, "the child is still running");
                thread::sleep(Duration::from_millis(10));
            };
            self.stalled.store(false, Ordering::SeqCst);
            self.over.store(true, Ordering::SeqCst);
            let _terminal = self.reading.take().expect("once").join().expect("read");
            let out = self.out.lock().expect("not poisoned").clone();
            let cooked = termios::tcgetattr(&self.slave)
                .expect("the pane's modes")
                .local_modes
                .contains(LocalModes::ICANON);
            (status, String::from_utf8_lossy(&out).into_owned(), cooked)
        }

        /// Waits until the view has drawn a frame.
        fn drawn(&self) {
            until("no frame was drawn", || {
                let out = self.out.lock().expect("not poisoned");
                out.windows(8).any(|w| w == b"\x1b[?2026l")
            });
        }

        /// Reads nothing more from the pane, until its [`InAPane::end`].
        fn stall(&self) {
            self.stalled.store(true, Ordering::SeqCst);
            until("the pane is still read", || {
                self.parked.load(Ordering::SeqCst)
            });
        }

        /// What the child saw when the input was let go of, if it was.
        fn let_go(&self) -> Option<String> {
            std::fs::read_to_string(self.marks.path().join("let go")).ok()
        }
    }

    impl Drop for InAPane {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.over.store(true, Ordering::SeqCst);
        }
    }

    /// Nothing reads the keys after the reader or the parser has panicked, so the view
    /// must end by itself: it says why once the pane is back, and ends as a failure.
    ///
    /// `q` and Ctrl-C are typed with the `!` that breaks the thread, while the pane is
    /// certainly raw. After it, line mode may be back already, where Ctrl-C has the terminal
    /// throw away what nothing has read yet: the message, if it was written just then.
    #[test]
    fn the_view_ends_after_an_input_thread_panics() {
        for thread in ["reader", "parser"] {
            let mut pane = InAPane::start("view", None, &[(FAULT, thread)]);
            pane.drawn();
            pane.keys.write_all(b"!q\x03").expect("typed");
            let (status, out, cooked) = pane.end();
            assert_eq!(status.code(), Some(1), "{thread}: {status:?}");
            assert!(cooked, "{thread}: the pane is still raw");
            // The message comes after the last reset of the modes, where it stays.
            let said = out.rsplit_once(LEAVE).map(|(_, after)| after);
            assert!(
                said.is_some_and(|s| s.contains(&format!("the {thread} broke\r"))),
                "{thread}: {said:?}"
            );
        }
    }

    /// Breaks each input thread with `first`, and types `then` once the view has ended but
    /// nothing has read its last words: what is left of them after the modes' reset.
    fn proof_certain(first: &[u8], then: &[u8]) {
        let mut lost = Vec::new();
        for thread in ["reader", "parser"] {
            let mut pane = InAPane::start("view", None, &[(FAULT, thread)]);
            pane.drawn();
            pane.stall();
            pane.keys.write_all(first).expect("typed");
            let end = Instant::now() + Duration::from_secs(30);
            while pane.child.try_wait().expect("waited").is_none() {
                assert!(Instant::now() < end, "the child is still running");
                thread::sleep(Duration::from_millis(10));
            }
            pane.keys.write_all(then).expect("typed");
            let (status, out, cooked) = pane.end();
            let said = out.rsplit_once(LEAVE).map(|(_, after)| after);
            eprintln!("PROOF {thread}: {status:?}, line mode {cooked}, said {said:?}");
            if !said.is_some_and(|s| s.contains(&format!("the {thread} broke\r"))) {
                lost.push(format!("{thread}: {said:?}"));
            }
        }
        assert!(lost.is_empty(), "{lost:?}");
    }

    #[test]
    fn proof_certain_typed_late() {
        proof_certain(b"!", b"q\x03");
    }

    #[test]
    fn proof_certain_typed_late_without_ctrl_c() {
        proof_certain(b"!", b"q");
    }

    #[test]
    fn proof_certain_typed_together() {
        proof_certain(b"!q\x03", b"");
    }

    #[test]
    fn proof_as_it_was() {
        for thread in ["reader", "parser"] {
            let mut pane = InAPane::start("view", None, &[(FAULT, thread)]);
            pane.drawn();
            pane.keys.write_all(b"!").expect("typed");
            thread::sleep(Duration::from_millis(200));
            pane.keys.write_all(b"q\x03").expect("typed");
            let (status, out, _) = pane.end();
            assert_eq!(status.code(), Some(1), "{thread}: {status:?}");
            let said = out.rsplit_once(LEAVE).map(|(_, after)| after);
            assert!(
                said.is_some_and(|s| s.contains(&format!("the {thread} broke\r"))),
                "{thread}: {said:?}"
            );
        }
    }

    #[test]
    fn a_backtrace_is_said_when_it_is_asked_for() {
        for (asked, said) in [("1", true), ("0", false)] {
            let mut pane = InAPane::start("view panic", None, &[("RUST_BACKTRACE", asked)]);
            let (status, out, _) = pane.end();
            assert!(status.success(), "{status:?} {out}");
            assert_eq!(out.contains("stack backtrace:\r\n"), said, "{out}");
        }
    }

    #[test]
    fn a_dropped_pane_lets_go_of_the_input_before_line_mode_comes_back() {
        let mut pane = InAPane::start("drop", None, &[]);
        let (status, out, cooked) = pane.end();
        assert!(status.success() && cooked, "{status:?} {out}");
        assert_eq!(pane.let_go().as_deref(), Some("raw"), "{out}");
    }

    #[test]
    fn the_views_panic_lets_go_of_the_input_and_says_why_on_the_pane() {
        let mut pane = InAPane::start("view panic", None, &[]);
        let (status, out, cooked) = pane.end();
        assert!(status.success() && cooked, "{status:?} {out}");
        assert_eq!(pane.let_go().as_deref(), Some("raw"), "{out}");
        // The pane's modes reset, then the message, on the screen that stays.
        let said = out.split_once(LEAVE).map(|(_, after)| after);
        assert!(
            said.is_some_and(|s| s.contains("panicked at ") && s.contains("the view broke\r\n")),
            "{out}"
        );
    }

    #[test]
    fn a_view_held_up_after_a_panic_is_ended_as_a_failure() {
        let mut pane = InAPane::start("held up after a panic", None, &[]);
        let (status, out, cooked) = pane.end();
        assert_eq!(status.code(), Some(1), "{status:?} {out}");
        assert!(cooked, "the pane is still raw");
        // The hook left line mode to whoever ends the view.
        assert_eq!(pane.let_go().as_deref(), Some("raw"), "{out}");
        let said = out.rsplit_once(LEAVE).map(|(_, after)| after);
        assert!(
            said.is_some_and(|s| s.contains("a worker broke\r")),
            "{out}"
        );
    }

    #[test]
    fn a_panic_that_aborts_still_gives_the_pane_back() {
        let mut pane = InAPane::start("aborting panic", None, &[]);
        let (status, out, cooked) = pane.end();
        assert_eq!(status.signal(), Some(Signal::ABORT.as_raw()), "{out}");
        assert!(cooked, "the pane is still raw");
        let said = out.split_once(LEAVE).map(|(_, after)| after);
        assert!(
            said.is_some_and(|s| s.contains("a worker broke") && s.contains("and broke again")),
            "{out}"
        );
    }

    /// A background thread that panics once the view has ended is heard too: its message is
    /// on the pane, and the process ends as a failure.
    #[test]
    fn a_panic_after_the_view_has_ended_is_said_and_fails() {
        let mut pane = InAPane::start("late panic", None, &[]);
        let (status, out, cooked) = pane.end();
        assert_eq!(status.code(), Some(1), "{status:?} {out}");
        assert!(cooked, "the pane is still raw");
        let said = out.rsplit_once(LEAVE).map(|(_, after)| after);
        assert!(
            said.is_some_and(|s| s.contains("a worker broke late\r")),
            "{out}"
        );

        let dir = tempfile::tempdir().expect("a temporary directory");
        let log = dir.path().join("errors");
        let mut pane = InAPane::start("late panic", Some(&log), &[]);
        let (status, out, _) = pane.end();
        assert_eq!(status.code(), Some(1), "{status:?} {out}");
        let said = std::fs::read_to_string(&log).expect("the errors");
        assert!(said.contains("a worker broke late"), "{said}");
    }

    /// The signal the view is ending by is still what its sender sees.
    #[test]
    fn a_late_panic_leaves_the_end_to_the_signal_that_asked() {
        let mut pane = InAPane::start("late panic under a signal", None, &[]);
        let (status, out, _) = pane.end();
        assert_eq!(status.code(), Some(9), "{status:?} {out}");
        assert!(out.contains("a worker broke late"), "{out}");
    }

    /// A thread that caught its first panic and panics again leaves the process running: the
    /// view must still end, as a failure.
    #[test]
    fn a_second_panic_on_a_thread_that_lives_on_still_ends_the_view() {
        let mut pane = InAPane::start("caught panic", None, &[]);
        let (status, out, cooked) = pane.end();
        assert_eq!(status.code(), Some(7), "{status:?} {out}");
        assert!(cooked, "the pane is still raw");
        let first = out.find("a worker broke").expect("the first is said");
        assert!(out[first..].contains("and broke again"), "{out}");
    }

    /// What asked last isn't always what is kept: a panic over a key, a signal over both.
    #[test]
    fn a_panic_is_kept_over_a_key_and_a_signal_over_either() {
        use super::{Asked, Quit};
        let quit = Quit::new(|_, _| {});
        quit.ask(Asked::Key);
        assert_eq!(quit.asked(), Some(Asked::Key));
        assert!(quit.panicked("broke"));
        assert_eq!(quit.asked(), Some(Asked::Panic));
        quit.ask(Asked::Key);
        assert_eq!(quit.asked(), Some(Asked::Panic));
        quit.ask(Asked::Signal(15));
        assert_eq!(quit.asked(), Some(Asked::Signal(15)));
        assert!(quit.panicked(" twice"));
        assert_eq!(quit.asked(), Some(Asked::Signal(15)));
        assert_eq!(quit.said_at_last().as_deref(), Some("broke twice"));
        assert!(!quit.panicked("late"), "nobody would say it");
        assert_eq!(quit.said(), None);
    }

    #[test]
    fn a_view_ended_without_itself_lets_go_of_the_input_first() {
        let mut pane = InAPane::start("forced exit", None, &[]);
        let (status, out, cooked) = pane.end();
        assert!(status.success() && cooked, "{status:?} {out}");
        assert!(out.ends_with(LEAVE), "{out:?}");
        assert_eq!(pane.let_go().as_deref(), Some("raw"), "{out}");
    }

    #[test]
    fn a_panic_on_a_stalled_pane_still_resets_its_modes() {
        let mut pane = InAPane::start("stalled panic", None, &[]);
        let marks = pane.marks.path().to_owned();
        until("the child never took the pane", || {
            marks.join("ready").exists()
        });
        // Nothing more is read, and what room is left is filled.
        pane.stall();
        let wait = Timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        while poll(&mut [PollFd::new(&pane.fill, PollFlags::OUT)], Some(&wait)) != Ok(0) {
            if rustix::io::write(&pane.fill, &[b'a'; 1024]).is_err() {
                break;
            }
        }
        mark(&marks, "go");
        // Into the message, which waits for the pane until the view is asked to end.
        until("the child never wrote its message", || {
            marks.join("writing").exists()
        });
        kill_process(Pid::from_child(&pane.child), Signal::TERM).expect("signalled");
        // Read again only once it has ended, so what it wrote is what fitted.
        let end = Instant::now() + Duration::from_secs(30);
        while pane.child.try_wait().expect("waited").is_none() {
            assert!(Instant::now() < end, "the child is still running");
            thread::sleep(Duration::from_millis(10));
        }
        let (status, out, cooked) = pane.end();
        let tail = &out[out.len().saturating_sub(200)..];
        assert_eq!(status.code(), Some(7), "{status:?} {tail:?}");
        assert!(cooked, "the pane is still raw");
        assert!(out.ends_with(LEAVE), "{tail:?}");
    }

    #[test]
    fn a_panics_message_goes_where_standard_error_does() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let log = dir.path().join("errors");
        let mut pane = InAPane::start("view panic", Some(&log), &[]);
        let (status, out, cooked) = pane.end();
        assert!(status.success() && cooked, "{status:?} {out}");
        assert!(!out.contains("the view broke"), "{out}");
        let said = std::fs::read_to_string(&log).expect("the errors");
        assert!(said.contains("the view broke"), "{said}");

        let mut pane = InAPane::start("view", Some(&log), &[(FAULT, "reader")]);
        pane.drawn();
        pane.keys.write_all(b"!").expect("typed");
        let (status, out, cooked) = pane.end();
        assert!(status.code() == Some(1) && cooked, "{status:?}");
        assert!(!out.contains("the reader broke"), "{out}");
        let said = std::fs::read_to_string(&log).expect("the errors");
        assert!(said.contains("the reader broke"), "{said}");
    }

    #[test]
    fn keys_replies_and_a_lone_escape_are_told_apart() {
        let bytes =
            b"5\x1b[12;40R\x1b_Gi=1;OK\x1b\\\x1b[?62;22c\x1b]11;rgb:1616/1717/1b1b\x07q\x1b";
        let (inputs, used) = parse(bytes, true);
        assert_eq!(used, bytes.len());
        assert_eq!(inputs[0], Input::Key('5'));
        assert_eq!(inputs[1], Input::CursorReport { row: 12, col: 40 });
        assert_eq!(
            inputs[2],
            Input::Graphics {
                ok: true,
                id: Some(1),
                message: "OK".to_owned()
            }
        );
        assert_eq!(inputs[3], Input::Attributes);
        assert!(matches!(inputs[4], Input::Background(l) if l < 0.2));
        assert_eq!(inputs[5], Input::Key('q'));
        assert_eq!(inputs[6], Input::Escape);
    }

    #[test]
    fn the_page_keys_are_read_in_each_form_a_pane_sends() {
        let bytes = b"\x1b[5~\x1b[6~\x1b[H\x1b[F\x1b[1~\x1b[4~\x1b[7~\x1b[8~\x1b[3~";
        let (inputs, used) = parse(bytes, true);
        assert_eq!(used, bytes.len());
        let (home, end) = (Input::Home, Input::End);
        let ends = [&home, &end, &home, &end, &home, &end].map(Clone::clone);
        assert_eq!(inputs[..2], [Input::PageUp, Input::PageDown]);
        assert_eq!(inputs[2..], ends);
    }

    #[test]
    fn mouse_focus_scheme_mode_and_size_reports_are_read() {
        let bytes = b"\x1b[<35;120;48M\x1b[<0;3;4m\x1b[<64;1;1M\x1b[I\x1b[O\x1b[?997;1n\x1b[?997;2n\x1b[?1016;1$y\x1b[?1016;0$y\x1b[48;40;120;1120;1680t\x1b[A\x1b[B";
        let (inputs, used) = parse(bytes, true);
        assert_eq!(used, bytes.len());
        assert_eq!(
            inputs,
            vec![
                Input::Mouse {
                    code: 35,
                    x: 120,
                    y: 48,
                    down: true
                },
                Input::Mouse {
                    code: 0,
                    x: 3,
                    y: 4,
                    down: false
                },
                Input::Mouse {
                    code: 64,
                    x: 1,
                    y: 1,
                    down: true
                },
                Input::Focus(true),
                Input::Focus(false),
                Input::Scheme { dark: true },
                Input::Scheme { dark: false },
                Input::Mode {
                    mode: 1016,
                    set: true
                },
                Input::Mode {
                    mode: 1016,
                    set: false
                },
                Input::Resized(Some(super::PaneSize {
                    cols: 120,
                    rows: 40,
                    width_px: 1680,
                    height_px: 1120
                })),
                Input::Up,
                Input::Down,
            ]
        );
    }

    #[test]
    fn every_mode_the_pane_sets_is_reset_when_it_is_given_back() {
        for mode in [
            "1000", "1003", "1006", "1016", "1004", "2031", "2048", "1049",
        ] {
            assert!(super::ENTER.contains(&format!("\x1b[?{mode}h")), "{mode}");
            assert!(super::LEAVE.contains(&format!("\x1b[?{mode}l")), "{mode}");
        }
        // The cursor and line wrap the other way round: off while the view runs.
        for mode in ["25", "7"] {
            assert!(super::ENTER.contains(&format!("\x1b[?{mode}l")), "{mode}");
            assert!(super::LEAVE.contains(&format!("\x1b[?{mode}h")), "{mode}");
        }
    }

    #[test]
    fn a_refusal_keeps_its_id_and_the_terminals_words_without_controls() {
        let bytes = b"\x1b_Gi=1297416193,p=1;EBADF:\x07bad\x7f file\x1b\\\x1b_G;OK\x1b\\";
        let (inputs, used) = parse(bytes, true);
        assert_eq!(used, bytes.len());
        assert_eq!(
            inputs,
            vec![
                Input::Graphics {
                    ok: false,
                    id: Some(1_297_416_193),
                    message: "EBADF:bad file".to_owned()
                },
                Input::Graphics {
                    ok: true,
                    id: None,
                    message: "OK".to_owned()
                }
            ]
        );
    }

    #[test]
    fn alt_and_a_key_is_the_key_not_escape() {
        let (inputs, used) = parse(b"\x1b5\x1bq", true);
        assert_eq!(used, 4);
        assert_eq!(inputs, vec![Input::Key('5'), Input::Key('q')]);
    }

    #[test]
    fn an_unfinished_sequence_is_keys_once_it_has_waited() {
        use super::take;
        // A mouse report split after its ESC is still a mouse report, not Escape.
        assert_eq!(take(b"\x1b", false), (vec![], 0));
        assert_eq!(
            take(b"\x1b[<0;3;1M", false),
            (
                vec![Input::Mouse {
                    code: 0,
                    x: 3,
                    y: 1,
                    down: true
                }],
                9
            )
        );
        // Escape on its own, once nothing more came.
        assert_eq!(take(b"\x1b", true), (vec![Input::Escape], 1));
        // Alt+] begins an OSC no reply ends: once it has waited, what follows is keys.
        assert_eq!(take(b"\x1b]q", false), (vec![], 0));
        assert_eq!(
            take(b"\x1b]q", true),
            (vec![Input::Key(']'), Input::Key('q')], 3)
        );
        // Only the sequence that waited is given up; a newer one waits its turn.
        assert_eq!(
            take(b"\x1b]5\x1b[<0;3", true),
            (vec![Input::Key(']'), Input::Key('5')], 3)
        );
    }

    #[test]
    fn a_sequence_that_never_ends_holds_little_back() {
        use super::{MAX_SEQUENCE, take};
        // Another ESC ends it unfinished: a run of them is read as it arrives, and only
        // the last waits.
        for head in [&b"\x1b]x"[..], b"\x1b_x"] {
            let mut bytes = head.repeat(1000);
            bytes.push(b'q');
            let (inputs, used) = take(&bytes, false);
            assert_eq!(used, bytes.len() - head.len() - 1, "{head:?}");
            assert!(inputs.len() >= 999);
            let (inputs, used) = take(&bytes[used..], true);
            assert_eq!(inputs.last(), Some(&Input::Key('q')));
            assert_eq!(used, head.len() + 1);
        }
        // One that goes on and on is given up once it is too long to be a reply.
        assert_eq!(MAX_SEQUENCE, 4096);
        for head in [&b"\x1b]"[..], b"\x1b_", b"\x1b["] {
            let mut bytes = head.to_vec();
            bytes.resize(3 * 4096, b'1');
            let (inputs, used) = take(&bytes, false);
            assert_eq!(used, bytes.len(), "{head:?}");
            assert_ne!(inputs, []);
        }
    }

    #[test]
    fn input_let_go_of_is_read_no_more() {
        use std::io::Write as _;
        use std::sync::{Arc, mpsc};
        use std::thread;
        use std::time::Duration;

        use super::Hold;

        // A real terminal in raw mode, as the pane is: where `poll` wouldn't answer for
        // one, the reader would be left in a read, and `let_go` would give up on it.
        let (mut terminal, open) = pty();
        let mine = open();
        let mut raw = termios::tcgetattr(&mine).unwrap();
        raw.make_raw();
        termios::tcsetattr(&mine, termios::OptionalActions::Now, &raw).unwrap();
        let hold = Arc::new(Hold::new());
        let (tx, read) = mpsc::channel();
        let reader = Arc::clone(&hold);
        let from = mine.try_clone().unwrap();
        let reads = thread::spawn(move || {
            let mut buf = [0_u8; 16];
            while let Some(n) = reader.read(&from, &mut buf) {
                let _ = tx.send(buf[..n].to_vec());
            }
        });
        terminal.write_all(b"a").unwrap();
        let wait = Duration::from_secs(20);
        assert_eq!(read.recv_timeout(wait), Ok(b"a".to_vec()));
        // The reader is back in the input, waiting for more.
        while hold.reading.try_lock().is_ok() {
            assert!(!reads.is_finished());
            thread::yield_now();
        }
        hold.let_go();
        // Out of the input already, not merely told to leave it: a reader still in it takes this.
        terminal.write_all(b"b").unwrap();
        // The reader ends, having taken nothing more.
        assert_eq!(
            read.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn an_esc_ends_an_unfinished_csi() {
        // A report cut short, then a whole one: none of the cut one's bytes are keys.
        let click = Input::Mouse {
            code: 0,
            x: 3,
            y: 1,
            down: true,
        };
        let bytes = b"\x1b[<35;1\x1b[<0;3;1M";
        assert_eq!(parse(bytes, false), (vec![click], bytes.len()));
        // Alt+[, then an arrow.
        let bytes = b"\x1b[\x1b[A";
        assert_eq!(parse(bytes, false), (vec![Input::Up], bytes.len()));
        // What is no part of a CSI is still read, and the last ESC waits for its rest.
        assert_eq!(
            parse(b"\x1b[1;\x03\x1b", false),
            (vec![Input::Interrupt], 5)
        );
    }

    #[test]
    fn a_view_held_up_loses_input_rather_than_the_q_behind_it() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        use super::pass;
        // A wait never run out on the way, and one short enough to sit through.
        let long = Duration::from_secs(120);
        let wait = Duration::from_millis(200);
        let (tx, rx) = mpsc::sync_channel(1);
        assert_eq!(pass(&tx, 1, false, long), Some(false));
        // No room: waited for, then given up, and at once from then on.
        let began = Instant::now();
        assert_eq!(pass(&tx, 2, false, wait), Some(true));
        assert!(began.elapsed() >= wait);
        let began = Instant::now();
        assert_eq!(pass(&tx, 3, true, long), Some(true));
        assert!(began.elapsed() < long / 2);
        // Room again: queued, and the next one is waited for again.
        assert_eq!(rx.recv(), Ok(1));
        assert_eq!(pass(&tx, 4, true, long), Some(false));
        drop(rx);
        assert_eq!(pass(&tx, 5, false, long), None);
    }

    #[test]
    fn an_unfinished_reply_waits_for_the_rest() {
        let (inputs, used) = parse(b"\x1b[12;4", true);
        assert_eq!(inputs, []);
        assert_eq!(used, 0);
        let (inputs, _) = parse(b"\x1b_Gi=1;ENOENT:no\x1b\\", true);
        assert_eq!(
            inputs,
            vec![Input::Graphics {
                ok: false,
                id: Some(1),
                message: "ENOENT:no".to_owned()
            }]
        );
    }
}
