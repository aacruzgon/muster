//! The stream's catch-up from an old `Last-Event-ID`, against T0's `MemStore`.

use core::num::NonZeroU32;
use std::collections::BTreeSet;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use muster_core::{Priority, TaskKind, Title};
use muster_store::{NewTask, RequestHash, StoredResponse, WriteContext};
use muster_testkit::mem::{MemClock, MemStore};

use super::*;
use crate::config::Config;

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

/// A `Last-Event-ID` older than the whole feed is caught up one page of change sets per
/// read, never the feed at once, and every event after it is sent once.
#[tokio::test]
async fn an_old_cursor_is_caught_up_a_page_at_a_time() {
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
    for n in 1..=250 {
        let new = NewTask {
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
        };
        let _ = mem.create_task(&ctx(&clock, n), new, &rsp).await.unwrap();
    }
    let feed = mem
        .changes_since(Versionstamp::ZERO, NonZeroU32::new(1000).unwrap())
        .await
        .unwrap();
    assert!(feed.len() > 200, "{}", feed.len());
    let page = usize::try_from(PAGE.get()).unwrap();
    let total: usize = feed.iter().map(|set| set.entries.len()).sum();
    let largest_page: usize = feed
        .chunks(page)
        .map(|sets| sets.iter().map(|set| set.entries.len()).sum())
        .max()
        .unwrap();
    let state = AppState::new(Arc::clone(&mem), config()).with_clock(Arc::new(move || clock.now()));
    let mut follow = Follow {
        state,
        first: Versionstamp::ZERO,
        catching_up: None,
        newest: None,
        sent: BTreeSet::new(),
        resume: Some(Cursor {
            stamp: Versionstamp::ZERO,
            index: 0,
        }),
        ready: VecDeque::new(),
        started: false,
    };
    let mut sent = 0;
    let mut reads = 0;
    loop {
        follow.read().await.unwrap();
        reads += 1;
        assert!(follow.ready.len() <= largest_page, "{}", follow.ready.len());
        sent += follow.ready.len();
        follow.ready.clear();
        if follow.catching_up.is_none() {
            break;
        }
    }
    assert_eq!(reads, feed.len().div_ceil(page));
    assert_eq!(sent, total);
    assert_eq!(follow.newest, feed.last().map(|set| set.versionstamp));
    // Caught up, the next read starts at the overlap and sends nothing again.
    follow.read().await.unwrap();
    assert!(follow.ready.is_empty(), "{}", follow.ready.len());
}
