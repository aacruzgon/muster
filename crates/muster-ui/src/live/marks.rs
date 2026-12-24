//! The one thing the UI writes: your own inbox's read position, `POST /v1/inbox/read` as
//! `<machine>:human`, when you mark notices read. The write has a thread of its own, so the
//! loop doesn't wait on it, and nothing on screen changes until the server has answered: a
//! failed one changes nothing.

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use jiff::Timestamp;
use muster::client::{Client, ClientError};
use muster_api::{InboxPosition, MarkReadBody, Method};
use muster_core::NoticeNumber;

/// Your read position as the server answered it, or why it didn't, in words.
pub(crate) type Marked = Result<NoticeNumber, String>;

/// The writes asked for and their answers.
#[derive(Debug, Default)]
pub(crate) struct Marks {
    /// Asks for one and answers; none with no server to write to.
    writer: Option<Writer>,
    /// How many are still to be answered.
    pending: usize,
    /// The furthest answer, and when it came: what a poll begun before it doesn't know.
    moved: Option<(NoticeNumber, Timestamp)>,
}

#[derive(Debug)]
struct Writer {
    ask: Sender<NoticeNumber>,
    answers: Receiver<Marked>,
    thread: JoinHandle<()>,
}

impl Marks {
    /// Starts the thread, which writes as `client`: you.
    pub(crate) fn start(client: Client) -> Self {
        Self::with(move |through| {
            client
                .write::<_, InboxPosition>(Method::Post, "/inbox/read", &MarkReadBody { through })
                .map(|position| position.read)
                .map_err(|e| match e {
                    ClientError::Server(problem) => problem.detail().to_owned(),
                    e => e.to_string(),
                })
        })
    }

    /// Starts the thread with `write` to move the position.
    pub(crate) fn with(mut write: impl FnMut(NoticeNumber) -> Marked + Send + 'static) -> Self {
        let (ask, asked) = mpsc::channel();
        let (tx, answers) = mpsc::channel();
        let thread = thread::spawn(move || {
            while let Ok(through) = asked.recv() {
                if tx.send(write(through)).is_err() {
                    return;
                }
            }
        });
        Self {
            writer: Some(Writer {
                ask,
                answers,
                thread,
            }),
            ..Self::default()
        }
    }

    /// Asks for the position to move through `through`; false with no server to ask.
    pub(crate) fn ask(&mut self, through: NoticeNumber) -> bool {
        let asked = self
            .writer
            .as_ref()
            .is_some_and(|w| w.ask.send(through).is_ok());
        self.pending += usize::from(asked);
        asked
    }

    /// Whether an answer is still to come.
    pub(crate) const fn waiting(&self) -> bool {
        self.pending > 0
    }

    /// The next answer, if one has come by `now`.
    pub(crate) fn answer(&mut self, now: Timestamp) -> Option<Marked> {
        let marked = self.writer.as_ref()?.answers.try_recv().ok()?;
        self.pending = self.pending.saturating_sub(1);
        if let Ok(read) = marked {
            let furthest = self.moved.map_or(read, |(before, _)| before.max(read));
            self.moved = Some((furthest, now));
        }
        Some(marked)
    }

    /// The position that an answer read at `at` may not know of yet; none once it was read
    /// after the last move, when the server's own word stands.
    pub(crate) fn unknown_to(&self, at: Timestamp) -> Option<NoticeNumber> {
        self.moved
            .filter(|(_, answered)| at <= *answered)
            .map(|(read, _)| read)
    }
}

impl Drop for Marks {
    /// Waits for the writes asked for: a `q` right after a mark doesn't lose it. The client
    /// gives each up after its own deadline.
    fn drop(&mut self) {
        if let Some(Writer { ask, thread, .. }) = self.writer.take() {
            drop(ask);
            if self.pending > 0 {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::{Marks, NoticeNumber, Timestamp};

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).expect("a time")
    }

    /// The next answer, waited for.
    pub(super) fn answered(marks: &mut Marks, now: Timestamp) -> super::Marked {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(marked) = marks.answer(now) {
                return marked;
            }
            assert!(Instant::now() < end, "no answer");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_poll_begun_before_the_answer_doesnt_know_of_the_move_and_a_later_one_does() {
        let mut marks = Marks::with(Ok);
        assert_eq!(marks.unknown_to(at(5)), None);
        assert!(marks.ask(NoticeNumber::new(7)));
        assert!(marks.waiting());
        assert_eq!(answered(&mut marks, at(10)), Ok(NoticeNumber::new(7)));
        assert!(!marks.waiting());
        assert_eq!(marks.unknown_to(at(9)), Some(NoticeNumber::new(7)));
        assert_eq!(marks.unknown_to(at(11)), None);
        // An older number answered later doesn't take it back.
        marks.ask(NoticeNumber::new(3));
        let _ = answered(&mut marks, at(20));
        assert_eq!(marks.unknown_to(at(19)), Some(NoticeNumber::new(7)));
    }

    #[test]
    fn a_failed_write_moves_nothing() {
        let mut marks = Marks::with(|_| Err("busy".to_owned()));
        marks.ask(NoticeNumber::new(7));
        assert_eq!(answered(&mut marks, at(10)), Err("busy".to_owned()));
        assert!(!marks.waiting());
        assert_eq!(marks.unknown_to(at(1)), None);
        // With no server there is no one to ask.
        assert!(!Marks::default().ask(NoticeNumber::new(7)));
    }

    #[test]
    fn a_write_asked_for_is_made_before_the_view_is_gone() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&written);
        let mut marks = Marks::with(move |n| {
            std::thread::sleep(Duration::from_millis(100));
            kept.lock().expect("not poisoned").push(n.get());
            Ok(n)
        });
        marks.ask(NoticeNumber::new(7));
        marks.ask(NoticeNumber::new(9));
        drop(marks);
        assert_eq!(*written.lock().expect("not poisoned"), [7, 9]);
    }
}
