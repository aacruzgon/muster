//! The stream's catch-up from an old `Last-Event-ID`, against T0's `MemStore`, and a commit
//! that becomes visible late, against the notifier tests' `Hooked` store.

use core::num::NonZeroU32;
use std::collections::BTreeSet;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use muster_core::{Priority, TaskKind, Title};
use muster_store::{NewTask, RequestHash, StoredResponse, WriteContext};
use muster_testkit::mem::{MemClock, MemStore};
use std::sync::atomic::Ordering;

use super::*;
use crate::config::Config;
use crate::notifier::tests::Hooked;

fn config() -> Config {
    Config::parse(
        r#"
bind = "100.99.23.103:7070"
allowed_peers = ["alans-macbook-pro"]
machine_tokens = "/tmp/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
"#,
        std::path::Path::new("musterd.toml"),
        None,
    )
    .unwrap()
}

fn rsp<T: core::fmt::Debug>(t: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".into(),
        body: format!("{t:?}").into_bytes(),
    }
}

fn ctx(clock: &MemClock, n: u64) -> WriteContext {
    clock.advance(SignedDuration::from_millis(1)).unwrap();
    let mut hash = [0_u8; 32];
    hash[..8].copy_from_slice(&n.to_be_bytes());
    WriteContext {
        agent: "mac:orch".parse().unwrap(),
        idempotency: format!("key-{n}").parse().unwrap(),
        request_hash: RequestHash(hash),
        now: clock.now(),
    }
}

fn new_task() -> NewTask {
    NewTask {
        project: "uwb".parse().unwrap(),
        title: Title::new("a task").unwrap(),
        body: String::new(),
        kind: TaskKind::Task,
        priority: Priority::DEFAULT,
        labels: BTreeSet::new(),
        acceptance: Vec::new(),
        files: Vec::new(),
        blocks: Vec::new(),
        parent: None,
    }
}

/// A store with the project `uwb`, on a clock at noon.
async fn store() -> (MemClock, Arc<MemStore>) {
    let start: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
    let clock = MemClock::new(start);
    let mem = Arc::new(MemStore::new(clock.clone()));
    let _ = mem
        .create_project(
            &ctx(&clock, 0),
            "uwb".parse().unwrap(),
            "uwb".parse().unwrap(),
            &rsp,
        )
        .await
        .unwrap();
    (clock, mem)
}

/// The cursor of the last event in the feed.
async fn last_cursor(mem: &MemStore) -> Cursor {
    let feed = mem
        .changes_since(Versionstamp::ZERO, NonZeroU32::new(1000).unwrap())
        .await
        .unwrap();
    let last = feed.last().unwrap();
    Cursor {
        stamp: last.versionstamp,
        index: last.entries.len() - 1,
    }
}

/// Reads until the stream has caught up and read the overlap `polls` times more, and
/// returns the cursors of the items it sent, in order.
async fn drain<S: Store + 'static>(follow: &mut Follow<S>, polls: usize) -> Vec<String> {
    let mut sent = Vec::new();
    let mut left = polls;
    loop {
        follow.read().await.unwrap();
        // An `Event` shows its fields only as SSE text; its `id:` line is the cursor.
        for event in follow.ready.drain(..) {
            let text = format!("{event:?}");
            let id = text.split("id: ").nth(1).unwrap();
            sent.push(id.split(['\n', '\\', '"']).next().unwrap().to_owned());
        }
        if follow.feed.catching_up().is_none() {
            if left == 0 {
                return sent;
            }
            left -= 1;
        }
    }
}

/// A `Last-Event-ID` at the start of a long feed is caught up one page of change sets per
/// read, never the feed at once, and every event after it is sent once.
#[tokio::test]
async fn an_old_cursor_is_caught_up_a_page_at_a_time() {
    let (clock, mem) = store().await;
    let _ = mem
        .create_task(&ctx(&clock, 1), new_task(), &rsp)
        .await
        .unwrap();
    // The first task's last event, the cursor the client has.
    let resume = last_cursor(&mem).await;
    for n in 2..=250 {
        let _ = mem
            .create_task(&ctx(&clock, n), new_task(), &rsp)
            .await
            .unwrap();
    }
    let feed = mem
        .changes_since(Versionstamp::ZERO, NonZeroU32::new(1000).unwrap())
        .await
        .unwrap();
    assert!(feed.len() > 200, "{}", feed.len());
    let page = usize::try_from(PAGE.get()).unwrap();
    // Every event after the cursor: all but the first task's.
    let total: usize = feed[1..].iter().map(|set| set.entries.len()).sum();
    let largest_page: usize = feed
        .chunks(page)
        .map(|sets| sets.iter().map(|set| set.entries.len()).sum())
        .max()
        .unwrap();
    let state = AppState::new(Arc::clone(&mem), config()).with_clock(Arc::new(move || clock.now()));
    let mut follow = Follow::new(state, Some(resume));
    let mut sent = 0;
    let mut reads = 0;
    loop {
        follow.read().await.unwrap();
        reads += 1;
        assert!(follow.ready.len() <= largest_page, "{}", follow.ready.len());
        sent += follow.ready.len();
        follow.ready.clear();
        if follow.feed.catching_up().is_none() {
            break;
        }
    }
    assert_eq!(reads, feed.len().div_ceil(page));
    assert_eq!(sent, total);
    assert_eq!(
        follow.feed.newest(),
        feed.last().map(|set| set.versionstamp)
    );
    // Caught up, the next read starts at the overlap and sends nothing again.
    follow.read().await.unwrap();
    assert!(follow.ready.is_empty(), "{}", follow.ready.len());
}

/// A commit that becomes visible only after a full page has passed it, early in a backlog
/// of seven seconds of full pages after a `Last-Event-ID`, is still sent, once, as every
/// other event after the cursor is (GitHub #259): the catch-up goes back to the overlap once
/// it is `CATCH_UP_SPAN` past the newest stamp read and finds it there. (A catch-up that
/// went on through full pages to the end read the overlap only before its last page, five
/// seconds past the late commit, and never sent it.)
#[tokio::test]
async fn a_commit_visible_late_in_a_catch_up_is_still_sent() {
    let (clock, mem) = store().await;
    for n in 1..=20 {
        let _ = mem
            .create_task(&ctx(&clock, n), new_task(), &rsp)
            .await
            .unwrap();
    }
    let resume = last_cursor(&mem).await;
    // The backlog: 700 commits 10 ms apart.
    for n in 21..=720 {
        clock.advance(SignedDuration::from_millis(9)).unwrap();
        let _ = mem
            .create_task(&ctx(&clock, n), new_task(), &rsp)
            .await
            .unwrap();
    }
    let backlog = mem
        .changes_since(resume.stamp.next().unwrap(), NonZeroU32::new(1000).unwrap())
        .await
        .unwrap();
    assert_eq!(backlog.len(), 700);
    let mut wanted: Vec<String> = Vec::new();
    for set in &backlog {
        for index in 0..set.entries.len() {
            wanted.push(
                Cursor {
                    stamp: set.versionstamp,
                    index,
                }
                .text(),
            );
        }
    }
    // The 30th commit is visible only once a full page has passed it.
    let hooked = Arc::new(Hooked::new(Arc::clone(&mem)));
    *hooked.hidden.lock().unwrap() = Some(backlog[29].versionstamp);
    let state =
        AppState::new(Arc::clone(&hooked), config()).with_clock(Arc::new(move || clock.now()));
    let mut follow = Follow::new(state, Some(resume));
    let mut sent = drain(&mut follow, 2).await;
    assert!(
        hooked.passed_hidden.load(Ordering::SeqCst),
        "a full page passed the commit before it was visible"
    );
    let unique: BTreeSet<&String> = sent.iter().collect();
    assert_eq!(unique.len(), sent.len(), "an event sent twice");
    // The overlap before the cursor is sent again, as it is to any resumed stream.
    sent.retain(|cursor| Cursor::parse(cursor).unwrap().stamp > resume.stamp);
    sent.sort();
    wanted.sort();
    assert_eq!(
        sent, wanted,
        "every event after the cursor, the late one too"
    );
}

/// With no `Last-Event-ID` the stream starts at the clock, and its readings of the overlap
/// never go back before that: the commits just before it aren't sent, though they lie
/// within the overlap before the first commit after it.
#[tokio::test]
async fn a_stream_from_the_clock_sends_nothing_from_before_it() {
    let (clock, mem) = store().await;
    for n in 1..=5 {
        let _ = mem
            .create_task(&ctx(&clock, n), new_task(), &rsp)
            .await
            .unwrap();
    }
    clock.advance(SignedDuration::from_millis(100)).unwrap();
    let reader = clock.clone();
    let state =
        AppState::new(Arc::clone(&mem), config()).with_clock(Arc::new(move || reader.now()));
    let mut follow = Follow::new(state, None);
    assert_eq!(drain(&mut follow, 0).await, Vec::<String>::new());
    let _ = mem
        .create_task(&ctx(&clock, 6), new_task(), &rsp)
        .await
        .unwrap();
    let after = last_cursor(&mem).await;
    let sent = drain(&mut follow, 2).await;
    assert_ne!(sent, Vec::<String>::new());
    assert!(
        sent.iter()
            .all(|cursor| Cursor::parse(cursor).unwrap().stamp == after.stamp),
        "only the commit after the start: {sent:?}"
    );
}

/// A resumed stream reads from the overlap before its `Last-Event-ID`, never from the cursor
/// itself and never from before the overlap: a commit stamped within `OVERLAP` before the
/// cursor, which may not have been visible when the client's last read returned the cursor,
/// is sent, as is everything after the cursor; one stamped further back is not.
#[tokio::test]
async fn a_resumed_stream_reads_the_overlap_before_its_cursor() {
    let (clock, mem) = store().await;
    let _ = mem
        .create_task(&ctx(&clock, 1), new_task(), &rsp)
        .await
        .unwrap();
    let before_overlap = last_cursor(&mem).await;
    clock.advance(SignedDuration::from_secs(10)).unwrap();
    let _ = mem
        .create_task(&ctx(&clock, 2), new_task(), &rsp)
        .await
        .unwrap();
    let in_overlap = last_cursor(&mem).await;
    clock.advance(SignedDuration::from_secs(2)).unwrap();
    let _ = mem
        .create_task(&ctx(&clock, 3), new_task(), &rsp)
        .await
        .unwrap();
    let resume = last_cursor(&mem).await;
    clock.advance(SignedDuration::from_secs(1)).unwrap();
    let _ = mem
        .create_task(&ctx(&clock, 4), new_task(), &rsp)
        .await
        .unwrap();
    let after = last_cursor(&mem).await;
    assert!(resume.stamp.saturating_sub(OVERLAP) > before_overlap.stamp);
    assert!(resume.stamp.saturating_sub(OVERLAP) <= in_overlap.stamp);
    let feed = mem
        .changes_since(Versionstamp::ZERO, NonZeroU32::new(1000).unwrap())
        .await
        .unwrap();
    let mut wanted: Vec<String> = feed
        .iter()
        .filter(|set| [in_overlap.stamp, after.stamp].contains(&set.versionstamp))
        .flat_map(|set| {
            (0..set.entries.len()).map(|index| {
                Cursor {
                    stamp: set.versionstamp,
                    index,
                }
                .text()
            })
        })
        .collect();
    let reader = clock.clone();
    let state =
        AppState::new(Arc::clone(&mem), config()).with_clock(Arc::new(move || reader.now()));
    let mut follow = Follow::new(state, Some(resume));
    let mut sent = drain(&mut follow, 1).await;
    sent.sort();
    wanted.sort();
    assert_eq!(
        sent, wanted,
        "the commit in the overlap before the cursor and the one after it"
    );
}

/// Each stream and the clock guard read the change feed through the feed's store, the
/// notifier's connection in `musterd serve`, never the requests', and each with paging of its
/// own, kept from one read to the next: a reply past the SDK's limit resets the connection it
/// came on, and one reader's pages of small commits mustn't size another's of large ones
/// (GitHub #459).
#[tokio::test]
async fn each_reader_of_the_feed_has_its_own_paging_on_the_feeds_store() {
    let (clock, mem) = store().await;
    let _ = mem
        .create_task(&ctx(&clock, 1), new_task(), &rsp)
        .await
        .unwrap();
    let resume = last_cursor(&mem).await;
    let feed = Arc::new(Hooked::new(Arc::clone(&mem)));
    let requests = Arc::new(Hooked::new(Arc::new(MemStore::new(clock.clone()))));
    let now = clock.clone();
    let state = AppState::new(Arc::clone(&requests), config())
        .with_clock(Arc::new(move || now.now()))
        .with_feed_store(Arc::clone(&feed));
    let taken = || {
        core::mem::take(
            &mut *feed
                .pagings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    };
    let one = |pagings: Vec<u64>| {
        let first = *pagings.first().expect("a read of the feed's store");
        assert!(pagings.iter().all(|&p| p == first), "{pagings:?}");
        first
    };
    let mut first = Follow::new(state.clone(), Some(resume));
    let mut second = Follow::new(state.clone(), Some(resume));
    first.read().await.unwrap();
    first.read().await.unwrap();
    let a = one(taken());
    second.read().await.unwrap();
    let b = one(taken());
    let _ = crate::reaper::check_clock(&state).await.unwrap();
    let _ = crate::reaper::check_clock(&state).await.unwrap();
    let guard = one(taken());
    let _ = crate::doctor::checks(
        &state,
        crate::doctor::read_unread(&state),
        crate::doctor::Audience::Doctor,
    )
    .await;
    let doctor = one(taken());
    first.read().await.unwrap();
    assert_eq!(one(taken()), a, "a stream keeps its paging");
    assert_ne!(a, b, "each stream has its own");
    assert!(guard != a && guard != b, "and the clock guard its own");
    assert!(
        ![a, b, guard].contains(&doctor),
        "and doctor's clock check, which runs beside the guard's"
    );
    assert_eq!(
        requests.feed_reads(),
        0,
        "no read of the feed on the requests' store"
    );
}

/// A read cut short isn't the feed's end: the stream's next goes on past its last change
/// set, never back over the overlap (GitHub #527).
#[tokio::test]
async fn a_stream_goes_on_past_a_read_cut_short() {
    let (clock, mem) = store().await;
    let _ = mem
        .create_task(&ctx(&clock, 1), new_task(), &rsp)
        .await
        .unwrap();
    let resume = last_cursor(&mem).await;
    for n in 2..=4 {
        let _ = mem
            .create_task(&ctx(&clock, n), new_task(), &rsp)
            .await
            .unwrap();
    }
    let newest = last_cursor(&mem).await.stamp;
    let feed = Arc::new(Hooked::new(Arc::clone(&mem)));
    feed.cut_reads_at.store(1, Ordering::SeqCst);
    let now = clock.clone();
    let state = AppState::new(feed, config()).with_clock(Arc::new(move || now.now()));
    let mut follow = Follow::new(state, Some(resume));
    // The overlap before the cursor holds the project's commit and the first task's: one
    // read each.
    for _ in 0..5 {
        follow.read().await.unwrap();
    }
    assert_eq!(follow.feed.newest(), Some(newest));
    assert_eq!(follow.ready.len(), 3, "each commit after the cursor, once");
}
