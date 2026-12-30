//! The children, with `sh` in the place of `gh`.

use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};

use super::*;

const START: Duration = Duration::from_hours(1);
/// Ends a hang, and proves nothing.
const HANG: Duration = Duration::from_mins(2);

/// Streams whose children run `script`.
fn running(script: &'static str) -> (Streams<'static>, Receiver<Wake>) {
    let (wakes, inbox) = mpsc::channel();
    let spawn = move |_| {
        let (reader, writer) = io::pipe()?;
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .spawn()?;
        Ok((child, reader))
    };
    (Streams::new(Box::new(spawn), wakes), inbox)
}

fn next(inbox: &Receiver<Wake>) -> Wake {
    inbox.recv_timeout(HANG).unwrap()
}

/// Takes the end of the child that runs now, and what it says of it.
fn end(streams: &mut Streams<'_>, inbox: &Receiver<Wake>, now: Duration) -> Option<Ended> {
    loop {
        if let Wake::Ended { pull, number } = next(inbox) {
            return streams.ended(pull, number, now);
        }
    }
}

#[test]
fn output_on_either_stream_is_one_wake_until_it_is_taken() {
    let (mut streams, inbox) = running("echo listening >&2; read x; exec sleep 600");
    assert_eq!(streams.want(&[17], START), Vec::<u64>::new());
    assert_eq!(streams.next(), Some(START));
    let failed = streams.tend(START);
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(next(&inbox), Wake::Event { pull: 17 });
    assert!(streams.live(17));
    assert_eq!(streams.next(), None);
    // Not wanted any more: the child is ended, and its end is no news.
    assert_eq!(streams.want(&[], START), [17]);
    assert!(!streams.live(17));
    assert_eq!(end(&mut streams, &inbox, START), None);
}

#[test]
fn a_child_that_ends_early_is_started_later_each_time_and_told_once() {
    let (mut streams, inbox) = running("echo refused; exit 1");
    streams.want(&[17], START);
    let mut now = START;
    for (round, minutes) in [1, 2, 4, 8, 15, 15].into_iter().enumerate() {
        streams.tend(now);
        let ended = end(&mut streams, &inbox, now);
        let again = Duration::from_mins(minutes);
        assert_eq!(streams.next(), Some(now + again));
        if round == 0 {
            let first = ended.unwrap();
            assert_eq!((first.status, first.again), (Some(1), again));
            assert_eq!(first.output, b"refused\n");
        } else {
            assert_eq!(ended, None);
        }
        // Not a moment sooner.
        streams.tend(now + again.saturating_sub(Duration::from_nanos(1)));
        assert_eq!(streams.next(), Some(now + again));
        now += again;
    }
}

#[test]
fn a_child_that_lasted_starts_the_pauses_anew() {
    let (mut streams, inbox) = running("exit 0");
    streams.want(&[17], START);
    streams.tend(START);
    end(&mut streams, &inbox, START).unwrap();
    let again = START + Duration::from_mins(1);
    streams.tend(again);
    let ended = end(&mut streams, &inbox, again + LASTED).unwrap();
    assert_eq!(ended.again, Duration::from_mins(1));
}

/// The end of a child that was replaced isn't its successor's.
#[test]
fn a_restart_replaces_every_child_at_once() {
    let (mut streams, inbox) = running("echo listening; exec sleep 600");
    streams.want(&[17], START);
    streams.tend(START);
    assert_eq!(next(&inbox), Wake::Event { pull: 17 });
    streams.restart(START);
    assert_eq!(streams.next(), Some(START));
    streams.tend(START);
    assert_eq!(end(&mut streams, &inbox, START), None);
    assert_eq!(streams.next(), None);
}

#[test]
fn a_program_that_isnt_there_is_tried_again_later() {
    let (wakes, _inbox) = mpsc::channel();
    let mut streams = Streams::new(Box::new(|_| Err(io::ErrorKind::NotFound.into())), wakes);
    streams.want(&[17], START);
    let failed = streams.tend(START);
    assert_eq!(failed.len(), 1);
    assert_eq!(streams.next(), Some(START + Duration::from_mins(1)));
}
