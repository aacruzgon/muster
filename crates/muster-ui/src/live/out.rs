//! The view's writes to the pane, which tell a slow pane from one that has stopped
//! reading.
//!
//! They go through a handle of our own to the terminal, opened non-blocking (standard
//! output itself is shared with the shell, so it is left as it is), so no write sleeps
//! holding the terminal. A slow pane, a large frame over a thin link say, is waited for
//! as long as it takes. Once the view is asked to end, one that takes nothing for
//! [`STALL`] is given up on: what it hasn't taken is thrown away, which makes room for
//! the reset of the pane's modes even where nothing is read.

use std::fs::{File, OpenOptions};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::termios::{self, QueueSelector};

/// How long a pane may take nothing, once the view is asked to end, before it is given
/// up on.
pub(crate) const STALL: Duration = Duration::from_secs(1);

/// The most bytes one write offers. It only bounds a write where the handle had to be a
/// blocking one, so that its progress is still seen.
const CHUNK: usize = 1024;

/// How long one wait for room lasts before the write is tried again.
const POLL: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 10_000_000,
};

/// What goes ahead of the modes' reset after a cut write: the end of an escape left half
/// sent, and of a synchronized update left open.
const CUT: &str = "\x1b\\\x1b[?2026l";

/// When the view was first asked to end.
static ASKED: OnceLock<Instant> = OnceLock::new();
/// When the pane last took some bytes.
static MOVED: Mutex<Option<Instant>> = Mutex::new(None);
/// The pane was given up on.
static STUCK: AtomicBool = AtomicBool::new(false);
/// The process is ending without the view: it must write nothing more.
static ABANDONED: AtomicBool = AtomicBool::new(false);

/// The terminal standard output is, opened again for this process alone and set
/// non-blocking. Where it can't be (a terminal that is another user's, say), a duplicate
/// of standard output, which blocks: then only the process's own end (`abandon`) gets
/// past a stalled pane.
fn handle() -> io::Result<&'static File> {
    static HANDLE: OnceLock<Option<File>> = OnceLock::new();
    HANDLE
        .get_or_init(|| {
            own()
                .ok()
                .or_else(|| rustix::io::dup(io::stdout()).ok().map(File::from))
        })
        .as_ref()
        .ok_or_else(|| io::Error::other("the pane can't be written"))
}

fn own() -> io::Result<File> {
    let name = termios::ttyname(io::stdout(), Vec::new())?;
    let file = OpenOptions::new().write(true).open(std::ffi::OsStr::new(
        name.to_str().map_err(io::Error::other)?,
    ))?;
    rustix::io::ioctl_fionbio(&file, true)?;
    Ok(file)
}

/// Writes all of `bytes`, waiting for room. `give_up`, told when the pane last took some,
/// says when to stop waiting. `last` marks the writes that may follow [`abandon`].
fn put(mut bytes: &[u8], give_up: impl Fn(Instant) -> bool, last: bool) -> io::Result<()> {
    let to = handle()?;
    let mut moved = Instant::now();
    while !bytes.is_empty() {
        if !last && ABANDONED.load(Ordering::SeqCst) {
            // The process is ending: nothing may follow the pane's reset.
            loop {
                thread::park();
            }
        }
        match rustix::io::write(to, &bytes[..bytes.len().min(CHUNK)]) {
            Ok(n) if n > 0 => {
                bytes = &bytes[n..];
                moved = Instant::now();
                *MOVED.lock().unwrap_or_else(PoisonError::into_inner) = Some(moved);
            }
            Ok(_) | Err(Errno::AGAIN) => {
                if give_up(moved) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the pane takes nothing",
                    ));
                }
                // An interrupted or failed wait only means the write is tried again.
                let _ = poll(&mut [PollFd::new(to, PollFlags::OUT)], Some(&POLL));
            }
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Writes `text` to the pane, however long it takes while the pane takes it.
///
/// # Errors
/// When the pane can't be written, or was given up on: the view was asked to end and it
/// took nothing for [`STALL`]. Every later call then fails at once.
pub(crate) fn write(text: &str) -> io::Result<()> {
    if stuck() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the pane takes nothing",
        ));
    }
    let wrote = put(
        text.as_bytes(),
        |moved| {
            ASKED
                .get()
                .is_some_and(|asked| moved.max(*asked).elapsed() >= STALL)
        },
        false,
    );
    if matches!(&wrote, Err(e) if e.kind() == io::ErrorKind::TimedOut) {
        STUCK.store(true, Ordering::SeqCst);
    }
    wrote
}

/// Notes that the view was asked to end.
pub(crate) fn ask() {
    let _ = ASKED.set(Instant::now());
}

/// Whether the pane was given up on.
pub(crate) fn stuck() -> bool {
    STUCK.load(Ordering::SeqCst)
}

/// How long since the view was asked to end or the pane last took bytes, whichever is
/// later.
pub(crate) fn still() -> Duration {
    let moved = *MOVED.lock().unwrap_or_else(PoisonError::into_inner);
    let asked = ASKED.get().copied();
    moved
        .max(asked)
        .map_or(Duration::ZERO, |last| last.elapsed())
}

/// Writes `leave`, which resets the pane's modes. After a write that was cut or a pane
/// given up on, what it hasn't taken is dropped first, to make room.
pub(crate) fn restore(leave: &str) {
    if write(leave).is_err() {
        reset(leave);
    }
}

/// Drops what the pane hasn't taken, then writes [`CUT`] and `leave`, giving up after
/// [`STALL`] without progress.
fn reset(leave: &str) {
    if let Ok(to) = handle() {
        let _ = termios::tcflush(to, QueueSelector::OFlush);
    }
    let text = format!("{CUT}{leave}");
    let _ = put(text.as_bytes(), |moved| moved.elapsed() >= STALL, true);
}

/// Resets the pane's modes while the view's own thread is held up, which writes nothing
/// after this. Waited for on another thread, and not for long where the handle blocks.
pub(crate) fn abandon(leave: &'static str) {
    ABANDONED.store(true, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        reset(leave);
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(STALL);
}
