//! The event streams: one `gh event listen` for each of a few pull requests (docs/ci-events.md,
//! "Events and the sweep").
//!
//! Whatever a child prints, on either output, is a reason to read, and nothing more: a thread
//! reads its pipe and sends a [`Wake`]. A child that ends is started again, later each time. Every
//! child is ended through its own handle, so it can be no other process.

use std::collections::BTreeMap;
use std::io::{self, PipeReader, Read as _};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use super::Wake;

/// How many pull requests have a stream at once: each child holds 27 MiB, and the server's host
/// is short of memory.
pub(super) const AT_MOST: usize = 4;

/// How long after a child ended the next one is started, by how many ended since one that lasted.
const AGAIN_AFTER: [Duration; 5] = [
    Duration::from_mins(1),
    Duration::from_mins(2),
    Duration::from_mins(4),
    Duration::from_mins(8),
    Duration::from_mins(15),
];

/// How long a child has to run to count as one that lasted.
const LASTED: Duration = Duration::from_mins(5);

/// The most of a child's output that is kept, for the log to say why it ended.
const TAIL: usize = 4096;

/// Starts a pull request's child, its outputs in one pipe.
type Spawn<'a> = Box<dyn Fn(u64) -> io::Result<(Child, PipeReader)> + 'a>;

/// The children, by their pull requests.
pub(super) struct Streams<'a> {
    spawn: Spawn<'a>,
    wakes: Sender<Wake>,
    streams: BTreeMap<u64, Stream>,
    /// Counts the children, so that the end of one that was replaced isn't taken for its
    /// successor's.
    started: u64,
}

impl core::fmt::Debug for Streams<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Streams")
            .field("pulls", &self.streams.keys())
            .finish_non_exhaustive()
    }
}

/// One pull request's stream, between two children too.
#[derive(Default)]
struct Stream {
    running: Option<Running>,
    /// How many children ended in a row without having lasted.
    failed: usize,
    /// When to start the next child, while none runs.
    again: Duration,
    /// Whether the log was told that this pull request's stream ends early.
    told: bool,
}

struct Running {
    child: Child,
    number: u64,
    since: Duration,
    heard: Arc<Heard>,
}

/// What the thread that reads a child has heard.
#[derive(Default)]
struct Heard {
    /// Whether anything at all.
    ever: AtomicBool,
    /// Whether there is a [`Wake::Event`] that nobody has taken yet: one is enough.
    told: AtomicBool,
    tail: Mutex<Vec<u8>>,
}

/// What became of a child, for the log.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Ended {
    pub(super) pull: u64,
    pub(super) status: Option<i32>,
    /// The end of its output.
    pub(super) output: Vec<u8>,
    /// How long until the next.
    pub(super) again: Duration,
}

impl<'a> Streams<'a> {
    pub(super) fn new(spawn: Spawn<'a>, wakes: Sender<Wake>) -> Self {
        Self {
            spawn,
            wakes,
            streams: BTreeMap::new(),
            started: 0,
        }
    }

    /// Whether the pull request has a child that has said something, so that events come.
    pub(super) fn live(&self, pull: u64) -> bool {
        self.streams
            .get(&pull)
            .and_then(|s| s.running.as_ref())
            .is_some_and(|r| r.heard.ever.load(Ordering::Relaxed))
    }

    /// Makes `wanted` the pull requests that have a stream. Ends the others' children, and
    /// returns those pull requests.
    pub(super) fn want(&mut self, wanted: &[u64], now: Duration) -> Vec<u64> {
        let dropped: Vec<u64> = self
            .streams
            .keys()
            .copied()
            .filter(|pull| !wanted.contains(pull))
            .collect();
        for pull in &dropped {
            if let Some(stream) = self.streams.remove(pull) {
                stream.end();
            }
        }
        for pull in wanted {
            self.streams.entry(*pull).or_insert_with(|| Stream {
                again: now,
                ..Stream::default()
            });
        }
        dropped
    }

    /// Starts the children whose time has come. Returns those that couldn't be started.
    pub(super) fn tend(&mut self, now: Duration) -> Vec<(u64, io::Error)> {
        let mut failed = Vec::new();
        for (pull, stream) in &mut self.streams {
            if stream.running.is_some() || stream.again > now {
                continue;
            }
            match (self.spawn)(*pull) {
                Ok((child, output)) => {
                    self.started += 1;
                    let heard = Arc::new(Heard::default());
                    listen(
                        output,
                        *pull,
                        self.started,
                        Arc::clone(&heard),
                        self.wakes.clone(),
                    );
                    stream.running = Some(Running {
                        child,
                        number: self.started,
                        since: now,
                        heard,
                    });
                }
                Err(e) => {
                    stream.later(now);
                    failed.push((*pull, e));
                }
            }
        }
        failed
    }

    /// When the next child is due, if one is.
    pub(super) fn next(&self) -> Option<Duration> {
        self.streams
            .values()
            .filter(|s| s.running.is_none())
            .map(|s| s.again)
            .min()
    }

    /// The [`Wake::Event`] of the pull request was taken: the next output sends another.
    pub(super) fn taken(&self, pull: u64) {
        if let Some(running) = self.streams.get(&pull).and_then(|s| s.running.as_ref()) {
            running.heard.told.store(false, Ordering::SeqCst);
        }
    }

    /// The child `number` of the pull request has closed its output. What to log of it: the
    /// first early end of a pull request's stream, and every end of one that had lasted.
    pub(super) fn ended(&mut self, pull: u64, number: u64, now: Duration) -> Option<Ended> {
        let stream = self.streams.get_mut(&pull)?;
        let mut running = stream.running.take_if(|r| r.number == number)?;
        let status = exited(&mut running.child);
        let lasted = now.saturating_sub(running.since) >= LASTED;
        if lasted {
            stream.failed = 0;
            stream.told = false;
        }
        let again = stream.later(now);
        let tell = !std::mem::replace(&mut stream.told, !lasted);
        let output = running
            .heard
            .tail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        tell.then_some(Ended {
            pull,
            status,
            output,
            again,
        })
    }

    /// Ends every child and starts all of them again at the next [`Self::tend`]: after the
    /// machine slept, a connection may be dead without anybody having noticed.
    pub(super) fn restart(&mut self, now: Duration) {
        for stream in self.streams.values_mut() {
            std::mem::take(stream).end();
            stream.again = now;
        }
    }
}

impl Drop for Streams<'_> {
    fn drop(&mut self) {
        for (_, stream) in std::mem::take(&mut self.streams) {
            stream.end();
        }
    }
}

impl Stream {
    /// Puts the next child off, further each time, and says by how much.
    fn later(&mut self, now: Duration) -> Duration {
        let wait = AGAIN_AFTER[self.failed.min(AGAIN_AFTER.len() - 1)];
        self.failed += 1;
        self.again = now + wait;
        wait
    }

    fn end(self) {
        if let Some(mut running) = self.running {
            let _ = running.child.kill();
            let _ = running.child.wait();
        }
    }
}

/// The exit status of a child that has closed its output, so has ended or is about to. One that
/// goes on without it is ended, and has none.
fn exited(child: &mut Child) -> Option<i32> {
    for _ in 0..50 {
        if let Ok(Some(status)) = child.try_wait() {
            return status.code();
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    child.wait().ok().and_then(|status| status.code())
}

/// Reads a child's output on a thread of its own until it ends.
fn listen(mut output: PipeReader, pull: u64, number: u64, heard: Arc<Heard>, wakes: Sender<Wake>) {
    thread::spawn(move || {
        let mut buffer = [0; 4096];
        loop {
            match output.read(&mut buffer) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut tail = heard.tail.lock().unwrap_or_else(PoisonError::into_inner);
                    tail.extend_from_slice(&buffer[..n]);
                    let over = tail.len().saturating_sub(TAIL);
                    tail.drain(..over);
                    drop(tail);
                    heard.ever.store(true, Ordering::Relaxed);
                    if !heard.told.swap(true, Ordering::SeqCst)
                        && wakes.send(Wake::Event { pull }).is_err()
                    {
                        break;
                    }
                }
            }
        }
        // Nobody listens once the reporter has ended.
        let _ = wakes.send(Wake::Ended { pull, number });
    });
}

#[cfg(test)]
mod tests;
