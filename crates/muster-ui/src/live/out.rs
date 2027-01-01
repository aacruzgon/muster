//! The view's writes to the pane, which tell a slow pane from one that has stopped
//! reading.
//!
//! They go through a handle of our own to the terminal, opened non-blocking (standard
//! output itself is shared with the shell, so it is left as it is), so no write sleeps
//! holding the terminal. A slow pane, a large frame over a thin link say, is waited for
//! as long as it takes. Once the view is asked to end, one that takes nothing for
//! [`STALL`] is given up on: what it hasn't taken is thrown away, which makes room for
//! the reset of the pane's modes even where nothing is read.
//!
//! One thread's text is written whole before another's: a panic on a background thread
//! resets the pane while the view may be in the middle of a frame.

use std::fs::{File, OpenOptions};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError, TryLockError, mpsc};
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

/// What the writes to a pane go by.
#[derive(Debug)]
struct Out {
    /// When the view was first asked to end.
    asked: OnceLock<Instant>,
    /// When the pane last took some bytes.
    moved: Mutex<Option<Instant>>,
    /// The pane was given up on.
    stuck: AtomicBool,
    /// The process is ending without the view: it must write nothing more.
    abandoned: AtomicBool,
    /// Held by the thread whose text is being written.
    writing: Mutex<()>,
}

/// The pane standard output is.
static PANE: Out = Out::new();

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

impl Out {
    const fn new() -> Self {
        Self {
            asked: OnceLock::new(),
            moved: Mutex::new(None),
            stuck: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            writing: Mutex::new(()),
        }
    }

    fn moved(&self) -> MutexGuard<'_, Option<Instant>> {
        self.moved.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes all of `bytes`, waiting for room. `give_up`, told when the pane last took
    /// some, says when to stop waiting. `last` marks the writes that may follow
    /// [`abandon`].
    fn put(
        &self,
        to: &File,
        mut bytes: &[u8],
        give_up: impl Fn(Instant) -> bool,
        last: bool,
    ) -> io::Result<()> {
        let mut moved = Instant::now();
        while !bytes.is_empty() {
            if !last && self.abandoned.load(Ordering::SeqCst) {
                // The process is ending: nothing may follow the pane's reset.
                loop {
                    thread::park();
                }
            }
            match rustix::io::write(to, &bytes[..bytes.len().min(CHUNK)]) {
                Ok(n) if n > 0 => {
                    bytes = &bytes[n..];
                    moved = Instant::now();
                    *self.moved() = Some(moved);
                }
                Ok(_) | Err(Errno::AGAIN) => {
                    if give_up(moved) {
                        return Err(takes_nothing());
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

    /// This thread's turn to write. It is waited for while the pane takes the write in
    /// progress; after [`STALL`] without that it is done without, so a panic inside a
    /// write doesn't wait for itself.
    fn turn(&self) -> Option<MutexGuard<'_, ()>> {
        let since = Instant::now();
        loop {
            match self.writing.try_lock() {
                Ok(turn) => return Some(turn),
                Err(TryLockError::Poisoned(turn)) => return Some(turn.into_inner()),
                Err(TryLockError::WouldBlock) => {}
            }
            let moved = *self.moved();
            if moved.map_or(since, |m| m.max(since)).elapsed() >= STALL {
                return None;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Writes `text`, giving the pane up once the view is asked to end and it takes
    /// nothing for [`STALL`]. The caller has the turn.
    fn send(&self, to: &File, text: &str) -> io::Result<()> {
        if self.stuck.load(Ordering::SeqCst) {
            return Err(takes_nothing());
        }
        let give_up = |moved: Instant| {
            self.asked
                .get()
                .is_some_and(|asked| moved.max(*asked).elapsed() >= STALL)
        };
        let wrote = self.put(to, text.as_bytes(), give_up, false);
        if matches!(&wrote, Err(e) if e.kind() == io::ErrorKind::TimedOut) {
            self.stuck.store(true, Ordering::SeqCst);
        }
        wrote
    }

    fn write(&self, to: &File, text: &str) -> io::Result<()> {
        let _turn = self.turn();
        self.send(to, text)
    }

    fn restore(&self, to: &File, leave: &str) {
        let _turn = self.turn();
        if self.send(to, leave).is_err() {
            self.reset(to, leave);
        }
    }

    /// [`abandon`], on the pane `to`.
    fn abandon(&'static self, to: &'static File, leave: String) {
        self.abandoned.store(true, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            self.reset(to, &leave);
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(STALL);
    }

    /// Drops what the pane hasn't taken, then writes [`CUT`] and `leave`, giving up
    /// after [`STALL`] without progress.
    fn reset(&self, to: &File, leave: &str) {
        let _ = termios::tcflush(to, QueueSelector::OFlush);
        let text = format!("{CUT}{leave}");
        let _ = self.put(to, text.as_bytes(), |moved| moved.elapsed() >= STALL, true);
    }
}

fn takes_nothing() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the pane takes nothing")
}

/// Writes `text` to the pane, however long it takes while the pane takes it.
///
/// # Errors
/// When the pane can't be written, or was given up on: the view was asked to end and it
/// took nothing for [`STALL`]. Every later call then fails at once.
pub(crate) fn write(text: &str) -> io::Result<()> {
    PANE.write(handle()?, text)
}

/// Notes that the view was asked to end.
pub(crate) fn ask() {
    let _ = PANE.asked.set(Instant::now());
}

/// Whether the pane was given up on.
pub(crate) fn stuck() -> bool {
    PANE.stuck.load(Ordering::SeqCst)
}

/// Whether a thread is in the middle of writing to the pane.
#[cfg(test)]
pub(super) fn writing() -> bool {
    matches!(PANE.writing.try_lock(), Err(TryLockError::WouldBlock))
}

/// How long since the view was asked to end or the pane last took bytes, whichever is
/// later.
pub(crate) fn still() -> Duration {
    let moved = *PANE.moved();
    let asked = PANE.asked.get().copied();
    moved
        .max(asked)
        .map_or(Duration::ZERO, |last| last.elapsed())
}

/// Writes `leave`, which resets the pane's modes. After a write that was cut or a pane
/// given up on, what it hasn't taken is dropped first, to make room.
pub(crate) fn restore(leave: &str) {
    if let Ok(to) = handle() {
        PANE.restore(to, leave);
    }
}

/// Resets the pane's modes while the view's own thread is held up, which writes nothing
/// after this. Waited for on another thread, and not for long where the handle blocks.
pub(crate) fn abandon(leave: String) {
    if let Ok(to) = handle() {
        PANE.abandon(to, leave);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fmt::Write as _;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read as _};
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::{Arc, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{self, OptionalActions};

    use super::{Out, STALL};

    /// A pseudo-terminal in raw mode: the terminal's end, and the view's, non-blocking.
    fn pane() -> (File, File) {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("a pseudo-terminal");
        grantpt(&master).expect("granted");
        unlockpt(&master).expect("unlocked");
        let name = ptsname(&master, Vec::new()).expect("a name");
        let noctty = i32::try_from(OpenptFlags::NOCTTY.bits()).expect("a flag");
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(noctty)
            .open(name.to_str().expect("UTF-8"))
            .expect("the program end");
        let mut raw = termios::tcgetattr(&slave).expect("its modes");
        raw.make_raw();
        termios::tcsetattr(&slave, OptionalActions::Now, &raw).expect("raw");
        rustix::io::ioctl_fionbio(&slave, true).expect("non-blocking");
        (File::from(master), slave)
    }

    /// What the terminal reads until it has `least` bytes and then nothing has come for
    /// half a second, at most 997 bytes each millisecond, telling `began` at the first.
    fn taken(mut master: &File, least: usize, began: Option<&mpsc::Sender<()>>) -> Vec<u8> {
        let end = Instant::now() + Duration::from_secs(60);
        let mut all = Vec::new();
        let mut buf = [0_u8; 997];
        let wait = Timespec {
            tv_sec: 0,
            tv_nsec: 500_000_000,
        };
        loop {
            if poll(&mut [PollFd::new(master, PollFlags::IN)], Some(&wait)) == Ok(0) {
                if all.len() >= least {
                    return all;
                }
                assert!(
                    Instant::now() < end,
                    "only {} of {least} bytes came",
                    all.len()
                );
                continue;
            }
            let n = master.read(&mut buf).expect("read");
            all.extend_from_slice(&buf[..n]);
            if let Some(began) = began {
                let _ = began.send(());
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Writes to the pane until it takes no more, and says how much it took.
    fn fill(to: &File) -> usize {
        let mut filled = 0;
        let wait = Timespec {
            tv_sec: 0,
            tv_nsec: 100_000_000,
        };
        // Room freed as the terminal's end buffers what it was given is filled too.
        while poll(&mut [PollFd::new(to, PollFlags::OUT)], Some(&wait)) != Ok(0) {
            match rustix::io::write(to, &[b'a'; 1024]) {
                Ok(n) => filled += n,
                Err(_) => break,
            }
        }
        filled
    }

    /// Numbers, so a byte lost or out of place shows.
    fn frame() -> String {
        let mut text = String::new();
        for n in 0..40_000 {
            let _ = write!(text, "{n:05} ");
        }
        text
    }

    #[test]
    fn a_slow_pane_gets_every_byte_in_order() {
        let (master, slave) = pane();
        let text = frame();
        let sent = text.clone();
        // In pieces that aren't a whole number of chunks: the pane's buffer then has room
        // for part of one, and takes part.
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(700));
            let out = Out::new();
            for piece in sent.as_bytes().chunks(1500) {
                out.write(&slave, std::str::from_utf8(piece).expect("ASCII"))?;
            }
            Ok::<_, io::Error>(slave)
        });
        let got = taken(&master, text.len(), None);
        assert_eq!(got.len(), text.len());
        assert!(got == text.as_bytes(), "bytes lost or out of place");
        writer.join().expect("no panic").expect("written");
    }

    #[test]
    fn a_full_pane_is_waited_on_not_spun_on() {
        let (_master, slave) = pane();
        let tries = Cell::new(0_u32);
        let began = Instant::now();
        let give_up = |_| {
            tries.set(tries.get() + 1);
            began.elapsed() >= Duration::from_millis(300)
        };
        let wrote = Out::new().put(&slave, frame().as_bytes(), give_up, false);
        assert_eq!(wrote.map_err(|e| e.kind()), Err(io::ErrorKind::TimedOut));
        // A wait of 10 ms each time: some 30 tries, where a spin makes many thousands.
        assert!(tries.get() < 100, "{} tries", tries.get());
    }

    #[test]
    fn a_stalled_pane_is_waited_for_until_the_view_is_asked_to_end() {
        let (_master, slave) = pane();
        let out = Arc::new(Out::new());
        let (done, wrote) = mpsc::channel();
        let writer = Arc::clone(&out);
        thread::spawn(move || {
            let first = writer.write(&slave, &frame()).map_err(|e| e.kind());
            let second = writer.write(&slave, "x").map_err(|e| e.kind());
            let _ = done.send((first, second));
        });
        // Not asked: waited for past any stall.
        assert!(wrote.recv_timeout(STALL + STALL / 2).is_err());
        let asked = Instant::now();
        out.asked.set(asked).expect("first");
        let (first, second) = wrote
            .recv_timeout(Duration::from_secs(20))
            .expect("given up on");
        assert!(asked.elapsed() >= STALL);
        assert_eq!(first, Err(io::ErrorKind::TimedOut));
        assert_eq!(second, Err(io::ErrorKind::TimedOut));
    }

    #[test]
    fn a_reset_drops_what_the_pane_hasnt_taken_and_ends_what_was_cut() {
        let (master, slave) = pane();
        let filled = fill(&slave);
        Out::new().reset(&slave, "LEAVE");
        // The end of a string, the end of a synchronized update, then the reset.
        let reset = b"\x1b\\\x1b[?2026lLEAVE";
        let got = taken(&master, reset.len(), None);
        let kept = got.strip_suffix(reset);
        let tail = String::from_utf8_lossy(&got[got.len().saturating_sub(40)..]);
        // Before them, only what the flush left of the filling: what the terminal's end
        // had already taken in. How much that is, is the system's own affair: some on
        // Linux, and none where the flush empties the whole queue, as macOS does.
        assert!(
            kept.is_some_and(|kept| kept.iter().all(|&b| b == b'a')),
            "{tail:?}"
        );
        assert!(got.len() < filled, "{} of {filled} kept", got.len());
    }

    #[test]
    fn an_abandoned_pane_is_reset_and_written_no_more() {
        let (master, slave) = pane();
        let out: &'static Out = Box::leak(Box::new(Out::new()));
        let slave: &'static File = Box::leak(Box::new(slave));
        out.abandon(slave, "LEAVE".to_owned());
        // The view's thread, should it come to write: it waits for the process to end.
        let view = thread::spawn(move || out.write(slave, "a frame"));
        let reset = b"\x1b\\\x1b[?2026lLEAVE";
        assert_eq!(taken(&master, reset.len(), None), reset);
        assert!(!view.is_finished(), "it went on");
    }

    #[test]
    fn a_reset_from_another_thread_waits_for_the_frame_being_written() {
        let (master, slave) = pane();
        let slave = Arc::new(slave);
        let out = Arc::new(Out::new());
        let text = frame();
        let (writer, to, sent) = (Arc::clone(&out), Arc::clone(&slave), text.clone());
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(700));
            writer.write(&to, &sent)
        });
        let (tell, begun) = mpsc::channel();
        let whole = text.len() + "LEAVE".len();
        let reader = thread::spawn(move || taken(&master, whole, Some(&tell)));
        begun.recv().expect("the frame is on its way");
        out.restore(&slave, "LEAVE");
        writer.join().expect("no panic").expect("written");
        let got = reader.join().expect("no panic");
        assert!(got == format!("{text}LEAVE").as_bytes(), "written into");
    }

    #[test]
    fn a_reset_inside_a_write_doesnt_wait_for_itself() {
        let (master, slave) = pane();
        let (done, restored) = mpsc::channel();
        thread::spawn(move || {
            let out = Out::new();
            let _turn = out.turn();
            out.restore(&slave, "LEAVE");
            let _ = done.send(slave);
        });
        let _slave = restored
            .recv_timeout(Duration::from_secs(20))
            .expect("restored");
        assert_eq!(taken(&master, "LEAVE".len(), None), b"LEAVE");
    }

    /// What the terminal reads until nothing has come for half a second, at most 997
    /// bytes each millisecond, telling `began` at the first.
    fn old_taken(mut master: &File, began: Option<&mpsc::Sender<()>>) -> Vec<u8> {
        let mut all = Vec::new();
        let mut buf = [0_u8; 997];
        let wait = Timespec {
            tv_sec: 0,
            tv_nsec: 500_000_000,
        };
        while poll(&mut [PollFd::new(master, PollFlags::IN)], Some(&wait)) != Ok(0) {
            let n = master.read(&mut buf).expect("read");
            all.extend_from_slice(&buf[..n]);
            if let Some(began) = began {
                let _ = began.send(());
            }
            thread::sleep(Duration::from_millis(1));
        }
        all
    }

    #[test]
    fn old_a_slow_pane_gets_every_byte_in_order() {
        let (master, slave) = pane();
        let text = frame();
        let sent = text.clone();
        // In pieces that aren't a whole number of chunks: the pane's buffer then has room
        // for part of one, and takes part.
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(700));
            let out = Out::new();
            for piece in sent.as_bytes().chunks(1500) {
                out.write(&slave, std::str::from_utf8(piece).expect("ASCII"))?;
            }
            Ok::<_, io::Error>(slave)
        });
        let got = old_taken(&master, None);
        assert_eq!(got.len(), text.len());
        assert!(got == text.as_bytes(), "bytes lost or out of place");
        writer.join().expect("no panic").expect("written");
    }

    #[test]
    fn old_a_reset_from_another_thread_waits_for_the_frame_being_written() {
        let (master, slave) = pane();
        let slave = Arc::new(slave);
        let out = Arc::new(Out::new());
        let text = frame();
        let (writer, to, sent) = (Arc::clone(&out), Arc::clone(&slave), text.clone());
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(700));
            writer.write(&to, &sent)
        });
        let (tell, begun) = mpsc::channel();
        let reader = thread::spawn(move || old_taken(&master, Some(&tell)));
        begun.recv().expect("the frame is on its way");
        out.restore(&slave, "LEAVE");
        writer.join().expect("no panic").expect("written");
        let got = reader.join().expect("no panic");
        assert!(got == format!("{text}LEAVE").as_bytes(), "written into");
    }
}
