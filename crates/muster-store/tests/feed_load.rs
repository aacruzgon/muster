//! The change feed under load (docs/testing.md, "The concurrency tests in detail"): spike
//! P0.4's load test (`spikes/p0-4/p04.py load`), ported to the real store against a real
//! `surreal start` (4.0.1) on `surrealkv:`.
//!
//! - **Writers**, each on a connection of its own and in a project of its own, write through
//!   the store as fast as they can and log every attempt, with when it was sent and answered:
//!   a create (one event), a create that blocks the writer's first task (three events about two
//!   tasks in one commit), or an edit of one hot task, which the writers contend for.
//! - A **follower** runs the notifier's loop (ADR 0004): each poll reads from the overlap,
//!   5 seconds in stamp space, before the newest stamp it has seen, drops the stamps it has
//!   delivered, and keeps that set to the overlap.
//! - A **watchdog** re-reads a longer window and records each commit that became visible below
//!   a stamp already seen, how far below, and every commit's time from its stamp to its first
//!   sight.
//! - An **audit** then reads the whole feed again and checks it against the writers' logs and
//!   the follower: every committed write is there, whole, in one commit, and delivered; nothing
//!   is delivered twice, lost or invented; stamps follow the order of the commits.
//!
//! A short run per commit: 8 writers for 5 seconds. Nightly, longer and wider through
//! `MUSTER_FEED_LOAD_SECONDS` and `MUSTER_FEED_LOAD_WRITERS` (P0.4 ran 60 s with 8 and 32).
//!
//! It skips, with a message, when there is no `surreal` binary, unless
//! `MUSTER_REQUIRE_SURREAL=1`, and then it fails.

#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/s6.rs"]
mod s6;

use core::num::NonZeroU32;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    EditGuard, EventVerb, HistoryEntry, Priority, ProjectKey, ProjectName, TaskId, TaskKind, Title,
    Versionstamp,
};
use muster_store::{ChangeSet, NewTask, Store, StoreError, SurrealStore, TaskPatch};
use runtime::run;
use s6::{ctx, fresh, response, setup, store_on};

/// The notifier's overlap (ADR 0004; `[notifier] overlap`, 5 s by default).
const OVERLAP: SignedDuration = SignedDuration::from_secs(5);
/// The watchdog's window behind the newest stamp: past the overlap, so a commit later than the
/// overlap would be seen to be late rather than go unnoticed.
const WATCHED: SignedDuration = SignedDuration::from_secs(8);
const PAGE: NonZeroU32 = NonZeroU32::new(100).expect("not zero");
const FEW: NonZeroU32 = NonZeroU32::new(1000).expect("not zero");

fn setting(name: &str, otherwise: u64) -> u64 {
    std::env::var(name)
        .ok()
        .map_or(otherwise, |v| v.parse().expect("a number"))
}

fn new_task(project: &ProjectKey, title: String) -> NewTask {
    NewTask {
        project: project.clone(),
        title: Title::new(title).unwrap(),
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

/// Creates a project and its first task, which its writer's creates may block.
async fn project(store: &SurrealStore, key: &str) -> TaskId {
    let project: ProjectKey = key.parse().unwrap();
    let name = ProjectName::new(key).unwrap();
    let _ = fresh(
        store
            .create_project(&ctx(), project.clone(), name, &response)
            .await
            .unwrap(),
    );
    let first = new_task(&project, format!("the first of {key}"));
    fresh(store.create_task(&ctx(), first, &response).await.unwrap()).id
}

/// An event's place: its task, the revision its commit gave it, and its place in the commit.
type Place = (TaskId, u32, u16);

fn place(entry: &HistoryEntry) -> Place {
    let task = entry
        .task
        .as_ref()
        .expect("every write's events name a task");
    (
        task.id.clone(),
        task.position.task_rev.get(),
        task.position.seq,
    )
}

/// How an attempt ended.
#[derive(Debug)]
enum Outcome {
    /// Answered: the events the commit wrote that the answer determines, and how many it wrote.
    Committed { places: Vec<Place>, events: usize },
    /// A conflict outlasted the retries: nothing was written.
    Busy,
    /// No answer in time: it may or may not have committed.
    Unknown,
}

#[derive(Debug)]
struct Attempt {
    writer: usize,
    sent: Instant,
    answered: Instant,
    outcome: Outcome,
}

/// One writer, until `until`: creates in `anchor`'s project, and edits of `hot`.
async fn write(
    store: SurrealStore,
    writer: usize,
    anchor: TaskId,
    hot: TaskId,
    until: Instant,
) -> Vec<Attempt> {
    let mut log = Vec::new();
    let mut random = fastrand::Rng::with_seed(0x5_6008 + u64::try_from(writer).unwrap());
    let mut n = 0;
    while Instant::now() < until {
        n += 1;
        let kind = random.u32(0..10);
        let sent = Instant::now();
        let new = |blocks: Vec<TaskId>| NewTask {
            blocks,
            ..new_task(&anchor.project, format!("w{writer} {n}"))
        };
        let result = if kind < 6 {
            store
                .create_task(&ctx(), new(Vec::new()), &response)
                .await
                .map(|w| (vec![(fresh(w).id, 1, 0)], 1))
        } else if kind < 8 {
            // `created` and `linked` about the new task, and `linked` about the anchor.
            store
                .create_task(&ctx(), new(vec![anchor.clone()]), &response)
                .await
                .map(|w| {
                    let id = fresh(w).id;
                    (vec![(id.clone(), 1, 0), (id, 1, 1)], 3)
                })
        } else {
            let patch = TaskPatch {
                title: Some(Title::new(format!("hot w{writer} {n}")).unwrap()),
                ..TaskPatch::default()
            };
            store
                .edit_task(&ctx(), &hot, patch, EditGuard::RespectClaim, &response)
                .await
                .map(|w| (vec![(hot.clone(), fresh(w).rev.get(), 0)], 1))
        };
        let outcome = match result {
            Ok((places, events)) => Outcome::Committed { places, events },
            Err(StoreError::Busy) => Outcome::Busy,
            Err(StoreError::Unavailable(_)) => Outcome::Unknown,
            Err(e) => panic!("writer {writer}, attempt {n}: {e:?}"),
        };
        log.push(Attempt {
            writer,
            sent,
            answered: Instant::now(),
            outcome,
        });
    }
    log
}

/// What the follower delivered, and what it dropped as delivered already.
#[derive(Debug, Default)]
struct Delivered {
    sets: Vec<ChangeSet>,
    /// Reads of a change set it had delivered, which the overlap re-reads.
    dropped: u64,
    failed_reads: u64,
}

/// Pages from `since` to the end of the feed, each change set to `each`; `false` when a read
/// failed. Within one poll, across its pages, stamps strictly rise: a change set read twice is
/// one the next poll's overlap reads again, never one a page repeats.
async fn poll(
    store: &SurrealStore,
    mut since: Versionstamp,
    page: NonZeroU32,
    mut each: impl FnMut(ChangeSet),
) -> bool {
    let mut last: Option<Versionstamp> = None;
    loop {
        let found = match store.changes_since(since, page).await {
            Ok(found) => found,
            // Under load a read may outlast its bound; the next poll reads it again.
            Err(StoreError::Unavailable(_)) => return false,
            Err(e) => panic!("{e:?}"),
        };
        let full = found.len() >= usize::try_from(page.get()).unwrap();
        let next = found.last().and_then(|c| c.versionstamp.next());
        for set in found {
            assert!(
                last.is_none_or(|l| set.versionstamp > l),
                "a poll read {:?} again, after {last:?}",
                set.versionstamp
            );
            last = Some(set.versionstamp);
            each(set);
        }
        match next.filter(|_| full) {
            Some(next) => since = next,
            None => return true,
        }
    }
}

/// The notifier's loop, until `done`, then once more.
async fn follow(store: SurrealStore, done: Arc<AtomicBool>) -> Delivered {
    let mut out = Delivered::default();
    let mut newest: Option<Versionstamp> = None;
    // The stamps delivered that a later poll can read again.
    let mut seen = BTreeSet::new();
    loop {
        let last_pass = done.load(Ordering::SeqCst);
        let since = newest.map_or(Versionstamp::ZERO, |v| v.saturating_sub(OVERLAP));
        let read = poll(&store, since, PAGE, |set| {
            let stamp = set.versionstamp;
            if seen.insert(stamp) {
                newest = Some(newest.map_or(stamp, |n| n.max(stamp)));
                out.sets.push(set);
            } else {
                out.dropped += 1;
            }
        })
        .await;
        if let Some(newest) = newest {
            let floor = newest.saturating_sub(OVERLAP);
            seen = seen.split_off(&floor);
        }
        if !read {
            out.failed_reads += 1;
        } else if last_pass {
            return out;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// What the watchdog saw.
#[derive(Debug, Default)]
struct Watched {
    /// Commits that first appeared below a stamp already seen: how far below, in milliseconds.
    late: Vec<u64>,
    /// Each commit's milliseconds from its stamp to its first sight.
    ages: Vec<i64>,
}

async fn watch(store: SurrealStore, done: Arc<AtomicBool>) -> Watched {
    let mut out = Watched::default();
    let mut newest: Option<Versionstamp> = None;
    let mut seen = BTreeSet::new();
    while !done.load(Ordering::SeqCst) {
        let since = newest.map_or(Versionstamp::ZERO, |v| v.saturating_sub(WATCHED));
        let before = newest;
        poll(&store, since, FEW, |set| {
            let stamp = set.versionstamp;
            if seen.insert(stamp) {
                if let Some(before) = before.filter(|b| stamp < *b) {
                    out.late.push(before.unix_millis() - stamp.unix_millis());
                }
                let millis = i64::try_from(stamp.unix_millis()).unwrap();
                out.ages.push(Timestamp::now().as_millisecond() - millis);
                newest = Some(newest.map_or(stamp, |n| n.max(stamp)));
            }
        })
        .await;
        if let Some(newest) = newest {
            seen = seen.split_off(&newest.saturating_sub(WATCHED));
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    out
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one load run and its audit, check by check"
)]
fn every_committed_change_is_delivered_once_under_concurrent_writers() {
    let seconds = setting("MUSTER_FEED_LOAD_SECONDS", 5);
    let writers = usize::try_from(setting("MUSTER_FEED_LOAD_WRITERS", 8)).unwrap();
    run(move || async move {
        let Some((server, store)) = setup().await else {
            return;
        };
        let hot = project(&store, "hot").await;
        let mut anchors = Vec::new();
        for writer in 0..writers {
            anchors.push(project(&store, &format!("w{writer}")).await);
        }
        // The setup's commits: each project's first task.
        let setup_commits = 1 + writers;

        let done = Arc::new(AtomicBool::new(false));
        let follower = tokio::spawn(follow(store_on(&server).await, Arc::clone(&done)));
        let watchdog = tokio::spawn(watch(store_on(&server).await, Arc::clone(&done)));
        let mut connections = Vec::new();
        for _ in 0..writers {
            connections.push(store_on(&server).await);
        }
        let until = Instant::now() + Duration::from_secs(seconds);
        let mut writing = tokio::task::JoinSet::new();
        for (writer, (store, anchor)) in connections.into_iter().zip(anchors.clone()).enumerate() {
            writing.spawn(write(store, writer, anchor, hot.clone(), until));
        }
        let log: Vec<Attempt> = writing.join_all().await.into_iter().flatten().collect();
        // Every writer has its last answer, so every commit is visible to the last pass.
        done.store(true, Ordering::SeqCst);
        let delivered = follower.await.unwrap();
        let watched = watchdog.await.unwrap();

        // --- The audit: the whole feed again, from the start. ---
        let mut feed = Vec::new();
        assert!(
            poll(&store, Versionstamp::ZERO, FEW, |set| feed.push(set)).await,
            "the audit's read"
        );
        assert!(
            feed.windows(2)
                .all(|w| w[0].versionstamp < w[1].versionstamp),
            "stamps strictly increase as read"
        );

        // The follower delivered every change set, each once, as the feed holds it.
        let mut got: BTreeMap<Versionstamp, &ChangeSet> = BTreeMap::new();
        for set in &delivered.sets {
            assert!(
                got.insert(set.versionstamp, set).is_none(),
                "delivered twice: {set:?}"
            );
        }
        let lost: Vec<&ChangeSet> = feed
            .iter()
            .filter(|set| !got.contains_key(&set.versionstamp))
            .collect();
        assert!(lost.is_empty(), "never delivered: {lost:#?}");
        assert_eq!(got.len(), feed.len(), "delivered what isn't in the feed");
        for set in &feed {
            assert_eq!(got[&set.versionstamp], set);
        }

        // Where each event is.
        let mut at: BTreeMap<Place, usize> = BTreeMap::new();
        for (i, set) in feed.iter().enumerate() {
            for entry in &set.entries {
                assert!(at.insert(place(entry), i).is_none(), "an event twice");
            }
        }
        // Every committed write is one commit, whole, with nothing else in it.
        let mut commits: Vec<(&Attempt, usize)> = Vec::new();
        let (mut busy, mut unknown) = (0, 0);
        for attempt in &log {
            match &attempt.outcome {
                Outcome::Committed { places, events } => {
                    let found: BTreeSet<usize> = places
                        .iter()
                        .map(|p| {
                            *at.get(p)
                                .unwrap_or_else(|| panic!("a committed event is lost: {p:?}"))
                        })
                        .collect();
                    assert_eq!(found.len(), 1, "split over commits: {attempt:?}");
                    let i = *found.first().unwrap();
                    assert_eq!(feed[i].entries.len(), *events, "{attempt:?}");
                    if *events == 3 {
                        let other = &feed[i].entries[2];
                        assert_eq!(other.verb, EventVerb::Linked);
                        assert_eq!(place(other).0, anchors[attempt.writer]);
                    }
                    commits.push((attempt, i));
                }
                Outcome::Busy => busy += 1,
                Outcome::Unknown => unknown += 1,
            }
        }
        let claimed: BTreeSet<usize> = commits.iter().map(|(_, i)| *i).collect();
        assert_eq!(claimed.len(), commits.len(), "two writes in one commit");
        // The rest of the feed: the setup's creates, and writes whose answer never came.
        let others = feed.len() - commits.len();
        assert!(
            (setup_commits..=setup_commits + unknown).contains(&others),
            "{others} commits no writer was answered for, with {unknown} unanswered writes"
        );

        // A commit answered before another was sent has the lower stamp: the feed's order is
        // the order of the commits, each writer's own included.
        commits.sort_by_key(|(_, i)| core::cmp::Reverse(*i));
        let mut first_answer_above: Option<Instant> = None;
        for (attempt, i) in &commits {
            if let Some(answered) = first_answer_above {
                assert!(
                    answered >= attempt.sent,
                    "a commit answered before this one was sent is above it: {attempt:?} at {i}"
                );
            }
            first_answer_above =
                Some(first_answer_above.map_or(attempt.answered, |a| a.min(attempt.answered)));
        }
        // The hot task's revisions rise in the feed's order, so no commit was reordered.
        let revisions: Vec<u32> = feed
            .iter()
            .flat_map(|set| &set.entries)
            .map(place)
            .filter(|(task, _, _)| *task == hot)
            .map(|(_, rev, _)| rev)
            .collect();
        assert!(revisions.windows(2).all(|w| w[0] < w[1]), "{revisions:?}");

        // The writers really overlapped: commits of different writers were in flight at once.
        let mut sent: Vec<&Attempt> = log.iter().collect();
        sent.sort_by_key(|a| a.sent);
        let overlapping = sent
            .windows(2)
            .filter(|w| w[0].writer != w[1].writer && w[1].sent < w[0].answered)
            .count();
        assert!(
            overlapping > log.len() / 4,
            "{overlapping} of {} attempts overlapped",
            log.len()
        );
        assert!(commits.len() >= 50, "only {} commits", commits.len());

        let mut ages = watched.ages.clone();
        ages.sort_unstable();
        let latest = watched.late.iter().max().copied().unwrap_or(0);
        eprintln!(
            "feed load: {writers} writers for {seconds} s: {} attempts ({} committed, {busy} \
             busy, {unknown} unanswered), {} change sets; the follower dropped {} re-read, \
             failed {} reads; the watchdog saw {} late stamps, at most {latest} ms below; stamp \
             to first sight: median {:?} ms, worst {:?} ms",
            log.len(),
            commits.len(),
            feed.len(),
            delivered.dropped,
            delivered.failed_reads,
            watched.late.len(),
            ages.get(ages.len() / 2),
            ages.last(),
        );
        // A commit later than the overlap would have been skipped; none came near it.
        assert!(
            u128::from(latest) < OVERLAP.unsigned_abs().as_millis(),
            "a commit {latest} ms late, past the overlap"
        );
    });
}
