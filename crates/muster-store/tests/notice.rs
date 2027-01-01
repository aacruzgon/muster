//! R4's notice store on SurrealDB, as `musterd` signs in: the inbox, written once and numbered
//! from `counter:notices`, read a page at a time; the read position, which only moves forward;
//! the push target; and the cleanup of notices past their 30 days. The cases are `MemStore`'s
//! (`muster-testkit/tests/mem.rs`), which K11 wrote the contract against.

#[path = "support/answered.rs"]
mod answered;
#[path = "support/runtime.rs"]
mod runtime;
#[path = "support/s6.rs"]
#[expect(dead_code, reason = "each test file uses part of the shared support")]
mod s6;

use core::num::NonZeroU32;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use answered::answered;
use jiff::{SignedDuration, Timestamp};
use muster_core::{
    AgentId, AgentKind, HealthChange, HealthLevel, IdempotencyKey, Lease, NewNotice, NoteKind,
    Notice, NoticeKind, NoticeNumber, NoticeShape, Priority, PushTarget, TaskId, TaskKind, Title,
    Versionstamp,
};
use muster_store::telemetry::{StoreEvent, with_observer};
use muster_store::{
    AgentReport, ClaimRequest, ClaimTarget, InboxQuery, NewTask, PushBacklog, PushSettled,
    RequestHash, Store, StoreError, StoreResult, SurrealStore, UNREAD_COUNTED, WriteContext,
    Written,
};
use runtime::run;
use s6::{fresh, response, setup};

fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

fn id(s: &str) -> TaskId {
    s.parse().unwrap()
}

fn t0() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

/// A notice to `who` about task `task` from `source`.
fn notice(who: &str, kind: NoticeKind, task: &str, source: &str) -> NewNotice {
    NewNotice {
        agent: agent(who),
        kind,
        task: Some(id(task)),
        event: None,
        source: source.into(),
        created_at: t0(),
        detail: None,
        health: None,
    }
}

/// A `health` notice to `who`: no task, and its change.
fn health(who: &str, source: &str) -> NewNotice {
    NewNotice {
        agent: agent(who),
        kind: NoticeKind::Health,
        task: None,
        event: None,
        source: source.into(),
        created_at: t0(),
        detail: None,
        health: Some(HealthChange {
            check: "notifier_lag".into(),
            level: HealthLevel::Warn,
            was: HealthLevel::Ok,
            detail: "p95 22 s (120 notices)".into(),
        }),
    }
}

fn numbers(notices: &[Notice]) -> Vec<u64> {
    notices.iter().map(|n| n.number.get()).collect()
}

fn page(who: &str, after: Option<u64>, limit: u32) -> InboxQuery {
    InboxQuery {
        agent: agent(who),
        after: after.map(NoticeNumber::new),
        limit: NonZeroU32::new(limit).unwrap(),
    }
}

/// A request from `who` with a key of its own.
fn ctx(who: &str) -> WriteContext {
    use core::sync::atomic::{AtomicU32, Ordering};
    static KEYS: AtomicU32 = AtomicU32::new(0);
    let n = KEYS.fetch_add(1, Ordering::Relaxed);
    WriteContext {
        agent: agent(who),
        idempotency: IdempotencyKey::new(format!("r4-{n}")).unwrap(),
        request_hash: RequestHash([4; 32]),
        now: Timestamp::now(),
    }
}

/// Records `who`, as every request does before its handler runs.
async fn seen(store: &SurrealStore, who: &str) {
    let who = agent(who);
    store
        .touch_agent(
            AgentReport {
                agent: &who,
                kind: AgentKind::Claude,
                model: None,
                launcher: None,
                run: None,
                orchestrator: None,
            },
            Timestamp::now(),
        )
        .await
        .unwrap();
}

#[test]
fn notices_are_numbered_in_order_and_written_once() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let first = store
            .write_notices(vec![
                notice(
                    "mac:w1",
                    NoticeKind::LeaseExpiring,
                    "pj-1",
                    "2026-11-24T00:05:00Z",
                ),
                notice("mac:boss", NoticeKind::Ready, "pj-2", "ev1"),
                notice("mac:w1", NoticeKind::NoteAdded, "pj-1", "ev2"),
            ])
            .await
            .unwrap();
        assert_eq!(numbers(&first), [1, 2, 3]);
        assert_eq!(first[1].agent, agent("mac:boss"));
        let again = store
            .write_notices(vec![
                notice(
                    "mac:w1",
                    NoticeKind::LeaseExpiring,
                    "pj-1",
                    "2026-11-24T00:05:00Z",
                ),
                notice("mac:boss", NoticeKind::Ready, "pj-2", "ev1"),
                notice("mac:boss", NoticeKind::Closed, "pj-3", "ev3"),
                notice("mac:boss", NoticeKind::Closed, "pj-3", "ev3"),
                notice("mac:w2", NoticeKind::Ready, "pj-2", "ev1"),
                notice("mac:boss", NoticeKind::Blocked, "pj-2", "ev1"),
                notice("mac:boss", NoticeKind::Ready, "pj-4", "ev1"),
                notice(
                    "mac:w1",
                    NoticeKind::LeaseExpiring,
                    "pj-1",
                    "2026-11-24T00:20:00Z",
                ),
            ])
            .await
            .unwrap();
        assert_eq!(numbers(&again), [4, 5, 6, 7, 8]);
        // A health notice names no task, and is written once all the same, within a write
        // and across them; another source is another notice. It reads back whole.
        let told = store
            .write_notices(vec![
                health("mac:op", "notifier_lag@t1"),
                health("mac:op", "notifier_lag@t1"),
            ])
            .await
            .unwrap();
        assert_eq!(numbers(&told), [9]);
        let told = [
            told,
            store
                .write_notices(vec![
                    health("mac:op", "notifier_lag@t1"),
                    health("mac:op", "notifier_lag@t2"),
                ])
                .await
                .unwrap(),
        ]
        .concat();
        assert_eq!(numbers(&told), [9, 10]);
        let inbox = store.inbox(&page("mac:op", None, 100)).await.unwrap();
        assert_eq!(inbox.notices, told);
        // An empty batch takes no number.
        assert!(
            store.write_notices(vec![]).await.unwrap().is_empty(),
            "expected nothing"
        );
        let next = store
            .write_notices(vec![notice("mac:w1", NoticeKind::TakenBack, "pj-1", "ev9")])
            .await
            .unwrap();
        assert_eq!(numbers(&next), [11]);
        // What was written reads back as it was given, the task and event included.
        let mut with_event = notice("mac:w3", NoticeKind::Closed, "pj-12", "ev-x");
        with_event.event = Some(muster_core::EventId::new("abc123").unwrap());
        let written = store.write_notices(vec![with_event]).await.unwrap();
        let read = store.inbox(&page("mac:w3", None, 100)).await.unwrap();
        assert_eq!(read.notices, written);
    });
}

/// A write of more notices than one request looks up, half of them written before and some
/// given twice: the rest are written once each, numbered in the order given with no gap, and
/// only those to a recipient with a push target are owed a push.
#[test]
fn a_large_write_leaves_out_its_repeats_wherever_they_are() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        for who in ["mac:w1", "mac:w2"] {
            seen(&store, who).await;
        }
        let rex: PushTarget = "rex".parse().unwrap();
        let _ = fresh(
            store
                .set_push(&ctx("mac:w1"), Some(rex), &response)
                .await
                .unwrap(),
        );
        // `mac:w3` has never been seen, so it has no record.
        let who = ["mac:w1", "mac:w2", "mac:w3"];
        let one = |i: usize| notice(who[i % 3], NoticeKind::Closed, "pj-1", &format!("s{i}"));
        let before: Vec<NewNotice> = (0..100).filter(|i| i % 2 == 0).map(one).collect();
        assert_eq!(store.write_notices(before).await.unwrap().len(), 50);
        let all: Vec<NewNotice> = (0..100).chain(40..60).map(one).collect();
        let written = store.write_notices(all.clone()).await.unwrap();
        assert_eq!(numbers(&written), (51..=100).collect::<Vec<u64>>());
        let sources: Vec<String> = written.iter().map(|n| n.source.clone()).collect();
        let odd: Vec<String> = (0..50).map(|i| format!("s{}", 2 * i + 1)).collect();
        assert_eq!(sources, odd);
        // Written again whole, nothing is, and no number is taken.
        assert_eq!(
            numbers(&store.write_notices(all).await.unwrap()),
            [0_u64; 0]
        );
        assert_eq!(store.notice_counter().await.unwrap().get(), 101);
        assert_eq!(owing_now(&store).await, [("mac:w1".to_owned(), 1)]);
    });
}

#[test]
fn a_notice_that_doesnt_fit_its_kind_writes_nothing_of_its_batch() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let mut untasked = notice("mac:w1", NoticeKind::Ready, "pj-1", "ev1");
        untasked.task = None;
        let err = store
            .write_notices(vec![
                notice("mac:w1", NoticeKind::Closed, "pj-1", "ev1"),
                untasked,
            ])
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                StoreError::Notice(NoticeShape::NoTask(NoticeKind::Ready))
            ),
            "{err}"
        );
        let inbox = store.inbox(&page("mac:w1", None, 100)).await.unwrap();
        assert!(inbox.notices.is_empty(), "expected nothing");
        let written = store
            .write_notices(vec![notice("mac:w1", NoticeKind::Closed, "pj-1", "ev1")])
            .await
            .unwrap();
        assert_eq!(numbers(&written), [1]);
    });
}

#[test]
fn an_inbox_is_one_agents_notices_oldest_first_a_page_at_a_time() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let batch = (1..=5)
            .flat_map(|n| {
                [
                    notice("mac:w1", NoticeKind::NoteAdded, "pj-1", &format!("a{n}")),
                    notice("mac:w2", NoticeKind::NoteAdded, "pj-1", &format!("b{n}")),
                ]
            })
            .collect();
        let _ = store.write_notices(batch).await.unwrap();
        let first = store.inbox(&page("mac:w1", None, 2)).await.unwrap();
        assert_eq!(numbers(&first.notices), [1, 3]);
        assert_eq!(first.read, NoticeNumber::NONE);
        assert!(first.more);
        let second = store.inbox(&page("mac:w1", Some(3), 2)).await.unwrap();
        assert_eq!(numbers(&second.notices), [5, 7]);
        assert!(second.more);
        let last = store.inbox(&page("mac:w1", Some(7), 2)).await.unwrap();
        assert_eq!(numbers(&last.notices), [9]);
        assert!(!last.more);
        let exact = store.inbox(&page("mac:w1", Some(5), 2)).await.unwrap();
        assert_eq!(numbers(&exact.notices), [7, 9]);
        assert!(!exact.more);
        // Numbers across digit boundaries stay in number order.
        store
            .raise_notice_counter(NoticeNumber::new(99))
            .await
            .unwrap();
        let _ = store
            .write_notices(vec![
                notice("mac:w1", NoticeKind::Closed, "pj-1", "c1"),
                notice("mac:w1", NoticeKind::Closed, "pj-1", "c2"),
            ])
            .await
            .unwrap();
        let all = store.inbox(&page("mac:w1", None, 100)).await.unwrap();
        assert_eq!(numbers(&all.notices), [1, 3, 5, 7, 9, 99, 100]);
        let stranger = store.inbox(&page("mac:nobody", None, 100)).await.unwrap();
        assert!(stranger.notices.is_empty(), "expected nothing");
        assert_eq!(stranger.read, NoticeNumber::NONE);
        assert!(!stranger.more);
    });
}

/// `after` is any number from 0 (`GET /v1/inbox?after=`), so one past what the database
/// stores as an `int` is an empty page, as in the in-memory store, never an unavailable
/// store (503, which the CLI retries).
#[test]
fn an_inbox_after_a_number_no_notice_can_have_is_empty() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let _ = store
            .write_notices(vec![notice("mac:w1", NoticeKind::Closed, "pj-1", "c1")])
            .await
            .unwrap();
        for after in [
            i64::MAX.unsigned_abs(),
            i64::MAX.unsigned_abs() + 1,
            u64::MAX,
        ] {
            let past = store
                .inbox(&page("mac:w1", Some(after), 100))
                .await
                .unwrap();
            assert!(past.notices.is_empty(), "after {after}: {past:?}");
            assert!(!past.more, "after {after}");
        }
    });
}

#[test]
fn the_read_position_only_moves_forward_and_never_past_what_was_written() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        seen(&store, "mac:w1").await;
        let batch = (1..=4)
            .map(|n| notice("mac:w1", NoticeKind::NoteAdded, "pj-1", &format!("ev{n}")))
            .collect();
        let _ = store.write_notices(batch).await.unwrap();
        let mark = |through: u64| {
            let store = &store;
            async move {
                store
                    .mark_inbox_read(&ctx("mac:w1"), NoticeNumber::new(through), &response)
                    .await
            }
        };
        assert_eq!(fresh(mark(2).await.unwrap()), NoticeNumber::new(2));
        let unread = store.inbox(&page("mac:w1", None, 100)).await.unwrap();
        assert_eq!(unread.read, NoticeNumber::new(2));
        assert_eq!(numbers(&unread.notices), [3, 4]);
        assert_eq!(fresh(mark(1).await.unwrap()), NoticeNumber::new(2));
        assert_eq!(fresh(mark(4).await.unwrap()), NoticeNumber::new(4));
        for beyond in [5, 99] {
            let err = mark(beyond).await.unwrap_err();
            assert!(
                matches!(err, StoreError::NoticeUnwritten(n) if n.get() == beyond),
                "{err}"
            );
            assert_eq!(err.exit_code(), muster_core::ExitCode::BadInput);
        }
        let empty = store.inbox(&page("mac:w1", None, 100)).await.unwrap();
        assert_eq!(empty.read, NoticeNumber::new(4));
        assert!(empty.notices.is_empty(), "expected nothing");
        // The advance is an idempotent write.
        let ctx = ctx("mac:w1");
        let _ = fresh(
            store
                .mark_inbox_read(&ctx, NoticeNumber::new(3), &response)
                .await
                .unwrap(),
        );
        let repeat = store
            .mark_inbox_read(&ctx, NoticeNumber::new(3), &response)
            .await
            .unwrap();
        assert!(matches!(repeat, Written::Replayed(_)));
    });
}

#[test]
fn a_raised_counter_numbers_the_next_notice_and_is_never_lowered() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        seen(&store, "mac:w1").await;
        assert_eq!(store.notice_counter().await.unwrap(), NoticeNumber::FIRST);
        let _ = store
            .write_notices(vec![notice("mac:w1", NoticeKind::Ready, "pj-1", "ev1")])
            .await
            .unwrap();
        assert_eq!(store.notice_counter().await.unwrap(), NoticeNumber::new(2));
        let clock_ms = 1_795_000_000_000;
        store
            .raise_notice_counter(NoticeNumber::new(clock_ms))
            .await
            .unwrap();
        store
            .raise_notice_counter(NoticeNumber::new(5))
            .await
            .unwrap();
        assert_eq!(
            store.notice_counter().await.unwrap(),
            NoticeNumber::new(clock_ms)
        );
        let next = store
            .write_notices(vec![notice("mac:w1", NoticeKind::Ready, "pj-1", "rev:7")])
            .await
            .unwrap();
        assert_eq!(numbers(&next), [clock_ms]);
        let read = fresh(
            store
                .mark_inbox_read(&ctx("mac:w1"), NoticeNumber::new(clock_ms), &response)
                .await
                .unwrap(),
        );
        assert_eq!(read.get(), clock_ms);
    });
}

#[test]
fn an_agent_sets_and_clears_its_own_push_target() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        seen(&store, "mac:w1").await;
        seen(&store, "mac:w2").await;
        let set = |who: &'static str, target: Option<PushTarget>| {
            let store = &store;
            async move { fresh(store.set_push(&ctx(who), target, &response).await.unwrap()) }
        };
        let rex: PushTarget = "rex".parse().unwrap();
        let hook: PushTarget = "webhook:ops".parse().unwrap();
        assert_eq!(store.push_target(&agent("mac:w1")).await.unwrap(), None);
        assert_eq!(set("mac:w1", Some(rex.clone())).await, Some(rex.clone()));
        assert_eq!(set("mac:w2", Some(hook.clone())).await, Some(hook.clone()));
        assert_eq!(
            store.push_target(&agent("mac:w1")).await.unwrap(),
            Some(rex)
        );
        assert_eq!(set("mac:w1", None).await, None);
        assert_eq!(store.push_target(&agent("mac:w1")).await.unwrap(), None);
        assert_eq!(
            store.push_target(&agent("mac:w2")).await.unwrap(),
            Some(hook)
        );
        // An agent the store hasn't seen has none.
        assert_eq!(store.push_target(&agent("mac:nobody")).await.unwrap(), None);
    });
}

/// `set_push_if_unset` sets a target only where there is none, answers the one in force,
/// and changes nothing for an agent the store hasn't seen.
#[test]
fn a_push_target_set_if_unset_keeps_one_already_set() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        seen(&store, "mac:w1").await;
        seen(&store, "mac:orch").await;
        let rex: PushTarget = "rex".parse().unwrap();
        let hook: PushTarget = "webhook:ops".parse().unwrap();
        let if_unset = |who: &'static str, target: PushTarget| {
            let store = &store;
            async move {
                fresh(
                    store
                        .set_push_if_unset(&ctx(who), target, &response)
                        .await
                        .unwrap(),
                )
            }
        };
        assert_eq!(if_unset("mac:w1", rex.clone()).await, Some(rex.clone()));
        assert_eq!(if_unset("mac:w1", hook.clone()).await, Some(rex.clone()));
        let _ = store
            .set_push(&ctx("mac:orch"), Some(hook.clone()), &response)
            .await
            .unwrap();
        assert_eq!(if_unset("mac:orch", rex.clone()).await, Some(hook.clone()));
        assert_eq!(
            store.push_target(&agent("mac:orch")).await.unwrap(),
            Some(hook)
        );
        assert_eq!(
            store.push_target(&agent("mac:w1")).await.unwrap(),
            Some(rex.clone())
        );
        // An agent the store hasn't seen: nothing is set, as for `set_push`.
        assert_eq!(if_unset("mac:nobody", rex).await, None);
        assert_eq!(store.push_target(&agent("mac:nobody")).await.unwrap(), None);
    });
}

/// A conditional set and a plain set of one agent's target at the same moment: the plain
/// set is never overwritten, and the conditional one answers what was in force when it
/// committed: its own target if it went first, the other's if it went second. Some rounds
/// conflict, which shows the two overlapped. A write may be busy, and is then sent again
/// ([`answered()`]).
#[test]
fn a_push_target_set_if_unset_never_overwrites_a_concurrent_set() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let rex: PushTarget = "rex".parse().unwrap();
        let hook: PushTarget = "webhook:ops".parse().unwrap();
        let conflicts = Arc::new(Mutex::new(0_u32));
        let counted = Arc::clone(&conflicts);
        let observer = Arc::new(move |event| {
            if let StoreEvent::Conflict(_) = event {
                *counted.lock().unwrap() += 1;
            }
        });
        let mut answers = BTreeSet::new();
        let mut busy = 0;
        Box::pin(with_observer(observer, async {
            for round in 0..40 {
                let who = format!("mac:race-{round}");
                let who = who.as_str();
                seen(&store, who).await;
                let (first, second) = (ctx(who), ctx(who));
                let ((guarded, guarded_busy), (plain, plain_busy)) = tokio::join!(
                    answered(|| store.set_push_if_unset(&first, rex.clone(), &response)),
                    answered(|| store.set_push(&second, Some(hook.clone()), &response)),
                );
                busy += u32::from(guarded_busy || plain_busy);
                let guarded = fresh(guarded);
                assert_eq!(fresh(plain), Some(hook.clone()));
                assert!(
                    guarded == Some(rex.clone()) || guarded == Some(hook.clone()),
                    "{guarded:?}"
                );
                answers.insert(guarded.map(|t| t.to_string()));
                // Whichever went first, the plain set is what is left.
                assert_eq!(
                    store.push_target(&agent(who)).await.unwrap(),
                    Some(hook.clone()),
                    "round {round}"
                );
            }
        }))
        .await;
        let conflicts = *conflicts.lock().unwrap();
        assert!(conflicts > 0, "the writes never overlapped: {answers:?}");
        eprintln!("two sets of one push target: one was busy in {busy} of 40 races");
    });
}

#[test]
fn notices_older_than_their_retention_are_purged() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let at = |n: NewNotice, t: Timestamp| NewNotice { created_at: t, ..n };
        let old = t0();
        let young = t0() + SignedDuration::from_hours(1);
        let _ = store
            .write_notices(vec![
                at(notice("mac:w1", NoticeKind::Closed, "pj-1", "a"), old),
                at(notice("mac:w1", NoticeKind::Closed, "pj-1", "b"), young),
                at(health("mac:op", "h@1"), old),
            ])
            .await
            .unwrap();
        // The cut-off itself is kept: only notices created before it go.
        assert_eq!(store.purge_notices(old).await.unwrap(), 0);
        assert_eq!(store.purge_notices(young).await.unwrap(), 2);
        let left = store.inbox(&page("mac:w1", None, 100)).await.unwrap();
        assert_eq!(numbers(&left.notices), [2]);
        assert!(
            store
                .inbox(&page("mac:op", None, 100))
                .await
                .unwrap()
                .notices
                .is_empty(),
            "expected nothing"
        );
        // The counter isn't lowered by a purge: numbers are never reused.
        let next = store
            .write_notices(vec![notice("mac:w1", NoticeKind::Closed, "pj-1", "c")])
            .await
            .unwrap();
        assert_eq!(numbers(&next), [4]);
    });
}

/// A page of `who`'s owed pushes after `after`, as (agent, number, tries).
async fn owed_page<S: Store>(
    store: &S,
    who: &str,
    after: u64,
    limit: u32,
) -> Vec<(String, u64, u32)> {
    store
        .pending_pushes(
            &agent(who),
            NoticeNumber::new(after),
            NonZeroU32::new(limit).unwrap(),
        )
        .await
        .unwrap()
        .into_iter()
        .map(|p| (p.notice.agent.to_string(), p.notice.number.get(), p.tries))
        .collect()
}

/// The recipients that owe a push, as (agent, first owed number).
async fn owing_now<S: Store>(store: &S) -> Vec<(String, u64)> {
    store
        .owing_recipients()
        .await
        .unwrap()
        .into_iter()
        .map(|o| (o.agent.to_string(), o.first.get()))
        .collect()
}

/// Each recipient's owed pushes are its own key range: an id that is a prefix of another's
/// never reads the other's, the bound is exclusive, and numbers order as numbers, in the
/// pages and in each recipient's first owed notice.
#[test]
fn a_recipients_owed_pushes_are_its_own_key_range() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        // `mac:w1` is a prefix of the next two ids, and `mac:w`, which has no target, of all.
        let who = ["mac:w1", "mac:w10", "mac:w1-b", "mac:w"];
        let rex: PushTarget = "rex".parse().unwrap();
        for one in who {
            seen(&store, one).await;
        }
        for one in &who[..3] {
            let _ = fresh(
                store
                    .set_push(&ctx(one), Some(rex.clone()), &response)
                    .await
                    .unwrap(),
            );
        }
        // Interleaved: w1 gets 1, 5, 9, 13; w10 2, 6, 10, 14; w1-b 3, 7, 11; w 4, 8, 12.
        let notices: Vec<NewNotice> = (0..14_usize)
            .map(|i| notice(who[i % 4], NoticeKind::Closed, "pj-1", &format!("s{i}")))
            .collect();
        let written = store.write_notices(notices).await.unwrap();
        assert_eq!(numbers(&written), (1..=14).collect::<Vec<u64>>());
        let settle = |one: &'static str, ns: &'static [u64]| {
            let store = &store;
            async move {
                let ns: Vec<NoticeNumber> = ns.iter().copied().map(NoticeNumber::new).collect();
                store
                    .settle_pushes(&agent(one), &ns, PushSettled::Done)
                    .await
                    .unwrap();
            }
        };
        let numbers_of = |one: &str, rows: Vec<(String, u64, u32)>| -> Vec<u64> {
            assert!(rows.iter().all(|(owner, _, _)| owner == one), "{rows:?}");
            rows.into_iter().map(|(_, n, _)| n).collect()
        };
        settle("mac:w1", &[1]).await;
        assert_eq!(
            owing_now(&store).await,
            [
                ("mac:w1".to_owned(), 5),
                ("mac:w1-b".to_owned(), 3),
                ("mac:w10".to_owned(), 2),
            ]
        );
        // Each recipient's pages hold its own notices alone, in number order.
        for (one, after, limit, want) in [
            ("mac:w1", 0, 100, &[5, 9, 13][..]),
            ("mac:w1-b", 0, 100, &[3, 7, 11]),
            ("mac:w10", 0, 100, &[2, 6, 10, 14]),
            ("mac:w", 0, 100, &[]),
            // The bound is exclusive: just before the first owed notice reads it, it doesn't.
            ("mac:w1", 4, 100, &[5, 9, 13]),
            ("mac:w1", 5, 100, &[9, 13]),
            ("mac:w1", 9, 1, &[13]),
            ("mac:w1", 13, 100, &[]),
            ("mac:w10", 9, 100, &[10, 14]),
        ] {
            let got = numbers_of(one, owed_page(&store, one, after, limit).await);
            assert_eq!(got, want, "{one} after {after}");
        }
        // The first owed notice is the lowest by number, not by text: 9 before 13.
        settle("mac:w1", &[5]).await;
        settle("mac:w10", &[2, 6]).await;
        assert_eq!(
            owing_now(&store).await,
            [
                ("mac:w1".to_owned(), 9),
                ("mac:w1-b".to_owned(), 3),
                ("mac:w10".to_owned(), 10),
            ]
        );
    });
}

/// The recipients that owe a push, as (agent, first owed number, earliest owed creation time).
async fn owing_oldest<S: Store>(store: &S) -> Vec<(String, u64, Timestamp)> {
    store
        .owing_recipients()
        .await
        .unwrap()
        .into_iter()
        .map(|o| (o.agent.to_string(), o.first.get(), o.oldest))
        .collect()
}

/// A recipient's earliest owed creation time is the earliest by time, which after a clock
/// step back is not its first owed notice's, and counts only notices still owed: the
/// grouped read's `time::min` over `notice_push`'s entries, as the notifier's sweep reads it.
#[test]
fn the_oldest_owed_notice_is_the_earliest_by_time_among_those_still_owed() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        seen(&store, "mac:w1").await;
        let rex: PushTarget = "rex".parse().unwrap();
        let _ = fresh(
            store
                .set_push(&ctx("mac:w1"), Some(rex), &response)
                .await
                .unwrap(),
        );
        // The clock stepped back after the first: 2 is the oldest, then 3, then 1.
        let at = |source: &str, hours: i64| NewNotice {
            created_at: t0() - SignedDuration::from_hours(hours),
            ..notice("mac:w1", NoticeKind::Closed, "pj-1", source)
        };
        let written = store
            .write_notices(vec![at("a", 0), at("b", 2), at("c", 1)])
            .await
            .unwrap();
        assert_eq!(numbers(&written), [1, 2, 3]);
        let hours_ago = |h: i64| t0() - SignedDuration::from_hours(h);
        let w1 = |first: u64, h: i64| vec![("mac:w1".to_owned(), first, hours_ago(h))];
        let settle = |n: u64| {
            let store = &store;
            async move {
                store
                    .settle_pushes(&agent("mac:w1"), &[NoticeNumber::new(n)], PushSettled::Done)
                    .await
                    .unwrap();
            }
        };
        assert_eq!(owing_oldest(&store).await, w1(1, 2));
        settle(2).await;
        assert_eq!(owing_oldest(&store).await, w1(1, 1));
        settle(1).await;
        assert_eq!(owing_oldest(&store).await, w1(3, 1));
        settle(3).await;
        assert_eq!(owing_oldest(&store).await, []);
    });
}

#[test]
fn a_push_is_owed_until_it_is_settled() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        seen(&store, "mac:w1").await;
        seen(&store, "mac:w2").await;
        seen(&store, "mac:w3").await;
        let rex: PushTarget = "rex".parse().unwrap();
        for who in ["mac:w1", "mac:w3"] {
            let _ = fresh(
                store
                    .set_push(&ctx(who), Some(rex.clone()), &response)
                    .await
                    .unwrap(),
            );
        }
        let written = store
            .write_notices(vec![
                notice("mac:w1", NoticeKind::Closed, "pj-1", "a"),
                notice("mac:w1", NoticeKind::Closed, "pj-1", "b"),
                notice("mac:w2", NoticeKind::Closed, "pj-1", "c"),
                notice("mac:w1", NoticeKind::Closed, "pj-1", "d"),
                notice("mac:w3", NoticeKind::Closed, "pj-1", "e"),
            ])
            .await
            .unwrap();
        assert_eq!(numbers(&written), [1, 2, 3, 4, 5]);
        let w1 = |n: u64, tries: u32| ("mac:w1".to_owned(), n, tries);
        let w3 = |n: u64, tries: u32| ("mac:w3".to_owned(), n, tries);
        // Only the notices of an agent with a push target are owed one; w2 has none. Each
        // recipient that owes one is listed once, in id order, with its first owed notice.
        assert_eq!(
            owing_now(&store).await,
            [("mac:w1".to_owned(), 1), ("mac:w3".to_owned(), 5)]
        );
        assert_eq!(
            owed_page(&store, "mac:w1", 0, 100).await,
            [w1(1, 0), w1(2, 0), w1(4, 0)]
        );
        assert_eq!(owed_page(&store, "mac:w2", 0, 100).await, []);
        assert_eq!(owed_page(&store, "mac:w3", 0, 100).await, [w3(5, 0)]);
        // A page at a time, in number order, after the last one read, and never another
        // recipient's: w3's follows w1's in key order, but not in w1's pages.
        assert_eq!(
            owed_page(&store, "mac:w1", 0, 2).await,
            [w1(1, 0), w1(2, 0)]
        );
        assert_eq!(owed_page(&store, "mac:w1", 2, 2).await, [w1(4, 0)]);
        assert_eq!(owed_page(&store, "mac:w1", 4, 2).await, []);
        // Past every number a notice can have is an empty page, not an error.
        assert_eq!(owed_page(&store, "mac:w1", u64::MAX, 2).await, []);
        let settle = |who: &'static str, ns: &'static [u64], settled: PushSettled| {
            let store = &store;
            async move {
                let ns: Vec<NoticeNumber> = ns.iter().copied().map(NoticeNumber::new).collect();
                store
                    .settle_pushes(&agent(who), &ns, settled)
                    .await
                    .unwrap();
            }
        };
        settle("mac:w1", &[1, 2], PushSettled::Failed).await;
        assert_eq!(
            owed_page(&store, "mac:w1", 0, 100).await,
            [w1(1, 1), w1(2, 1), w1(4, 0)]
        );
        settle("mac:w1", &[1], PushSettled::Done).await;
        let gave_up = t0() + SignedDuration::from_hours(1);
        settle("mac:w1", &[2], PushSettled::GaveUp(gave_up)).await;
        assert_eq!(owed_page(&store, "mac:w1", 0, 100).await, [w1(4, 0)]);
        // A notice no longer owed, one never owed and one that doesn't exist are passed over.
        settle("mac:w1", &[1, 2, 99], PushSettled::Failed).await;
        settle("mac:w2", &[3], PushSettled::GaveUp(gave_up)).await;
        assert_eq!(owed_page(&store, "mac:w1", 0, 100).await, [w1(4, 0)]);
        // A recipient whose owed pushes are all settled owes none.
        settle("mac:w3", &[5], PushSettled::Done).await;
        assert_eq!(owing_now(&store).await, [("mac:w1".to_owned(), 4)]);
        let backlog = store.push_backlog(gave_up).await.unwrap();
        assert_eq!(
            backlog,
            PushBacklog {
                pending: 1,
                gave_up: vec![muster_store::GivenUpPushes {
                    agent: agent("mac:w1"),
                    count: 1,
                    latest: gave_up,
                }]
            }
        );
        let later = store
            .push_backlog(gave_up + SignedDuration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(
            later,
            PushBacklog {
                pending: 1,
                gave_up: vec![]
            }
        );
        // Every notice stays in its inbox whatever its push did.
        let inbox = store.inbox(&page("mac:w1", None, 100)).await.unwrap();
        assert_eq!(numbers(&inbox.notices), [1, 2, 4]);
    });
}

#[test]
fn push_backlog_counts_each_recipient_and_takes_the_latest_time_within_the_window() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        for who in ["mac:w1", "mac:w2"] {
            seen(&store, who).await;
            let _ = fresh(
                store
                    .set_push(&ctx(who), Some(PushTarget::Rex), &response)
                    .await
                    .unwrap(),
            );
        }
        let since = t0() + SignedDuration::from_hours(1);
        let at = |seconds| since + SignedDuration::from_secs(seconds);
        for (who, source, seconds) in [
            ("mac:w1", "a", -1),
            ("mac:w1", "b", 10),
            ("mac:w1", "c", 0),
            ("mac:w2", "d", 20),
        ] {
            let written = store
                .write_notices(vec![notice(who, NoticeKind::Closed, "pj-1", source)])
                .await
                .unwrap();
            store
                .settle_pushes(
                    &agent(who),
                    &[written[0].number],
                    PushSettled::GaveUp(at(seconds)),
                )
                .await
                .unwrap();
        }
        let mut backlog = store.push_backlog(since).await.unwrap();
        assert_eq!(backlog.gave_up_count(), 3);
        backlog.gave_up.sort_by(|a, b| a.agent.cmp(&b.agent));
        let group = |who, count, latest| muster_store::GivenUpPushes {
            agent: agent(who),
            count,
            latest,
        };
        assert_eq!(
            backlog.gave_up,
            [group("mac:w1", 2, at(10)), group("mac:w2", 1, at(20))]
        );
    });
}

#[test]
fn unread_inboxes_are_counted_past_the_read_position_of_agents_not_retired() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        for who in [
            "mac:deep",
            "mac:pushed",
            "mac:read",
            "mac:quiet",
            "mac:gone",
        ] {
            seen(&store, who).await;
        }
        let written = store
            .write_notices(vec![
                notice("mac:deep", NoticeKind::Ready, "uwb-1", "a"),
                notice("mac:deep", NoticeKind::Ready, "uwb-2", "b"),
                notice("mac:deep", NoticeKind::Ready, "uwb-3", "c"),
                notice("mac:pushed", NoticeKind::Ready, "uwb-1", "a"),
                notice("mac:read", NoticeKind::Ready, "uwb-1", "a"),
                health("mac:gone", "x"),
            ])
            .await
            .unwrap();
        let _ = store
            .mark_inbox_read(&ctx("mac:deep"), written[0].number, &response)
            .await
            .unwrap();
        let _ = store
            .mark_inbox_read(&ctx("mac:read"), written[4].number, &response)
            .await
            .unwrap();
        let _ = store
            .set_push(&ctx("mac:pushed"), Some(PushTarget::Rex), &response)
            .await
            .unwrap();

        let unread = store.unread_inboxes().await.unwrap().unwrap();
        let found: Vec<_> = unread
            .iter()
            .map(|i| (i.agent.to_string(), i.unread, i.push.clone()))
            .collect();
        assert_eq!(
            found,
            [
                ("mac:deep".to_owned(), 2, None),
                ("mac:gone".to_owned(), 1, None),
                ("mac:pushed".to_owned(), 1, Some(PushTarget::Rex)),
            ]
        );
        assert!(unread.iter().all(|i| i.last_seen <= Timestamp::now()));

        // Everyone is retired: no inbox is anyone's to read.
        let later = Timestamp::now() + SignedDuration::from_hours(1);
        let _ = store.retire_agents(later).await.unwrap();
        assert_eq!(store.unread_inboxes().await.unwrap().unwrap(), []);
    });
}

/// An inbox no one reads is counted only so far.
#[test]
fn unread_notices_are_counted_up_to_a_limit() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        seen(&store, "mac:deep").await;
        let notices: Vec<_> = (0..UNREAD_COUNTED + 5)
            .map(|i| notice("mac:deep", NoticeKind::Ready, "uwb-1", &i.to_string()))
            .collect();
        for batch in notices.chunks(100) {
            let _ = store.write_notices(batch.to_vec()).await.unwrap();
        }
        let unread = store.unread_inboxes().await.unwrap().unwrap();
        let counts: Vec<_> = unread.iter().map(|i| i.unread).collect();
        assert_eq!(counts, [u64::from(UNREAD_COUNTED)]);
    });
}

/// Many live agents with mostly empty inboxes are counted in one query, returning only
/// non-retired agents with unread notices, ordered by agent id.
#[test]
fn unread_inboxes_counts_many_live_agents_in_order() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        for i in 0..80 {
            seen(&store, &format!("mac:w-{i:03}")).await;
        }
        let written = store
            .write_notices(vec![
                notice("mac:w-070", NoticeKind::Ready, "uwb-1", "a"),
                notice("mac:w-070", NoticeKind::Ready, "uwb-2", "b"),
                notice("mac:w-005", NoticeKind::Ready, "uwb-1", "c"),
                notice("mac:w-042", NoticeKind::Ready, "uwb-1", "d"),
                notice("mac:w-042", NoticeKind::Ready, "uwb-2", "e"),
            ])
            .await
            .unwrap();
        // `w-042` read its first notice, leaving one unread.
        let _ = store
            .mark_inbox_read(&ctx("mac:w-042"), written[3].number, &response)
            .await
            .unwrap();

        let unread = store.unread_inboxes().await.unwrap().unwrap();
        let found: Vec<_> = unread
            .iter()
            .map(|i| (i.agent.to_string(), i.unread))
            .collect();
        assert_eq!(
            found,
            [
                ("mac:w-005".to_owned(), 1),
                ("mac:w-042".to_owned(), 1),
                ("mac:w-070".to_owned(), 2),
            ]
        );
    });
}

/// The commits `work` reported to a table with a change feed, each by the instant just
/// before it was sent.
async fn feed_commits<T>(work: impl Future<Output = T>) -> (Vec<Timestamp>, T) {
    let reported = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&reported);
    let observer = Arc::new(move |event| {
        if let StoreEvent::FeedCommit { sent } = event {
            seen.lock().unwrap().push(sent);
        }
    });
    let value = with_observer(observer, work).await;
    let reported = reported.lock().unwrap().clone();
    (reported, value)
}

/// Runs `work`, which commits once to `task` or `event`: it is reported once, and its
/// versionstamp is at or after the instant reported, so a cursor past that instant has
/// passed the commit and nothing waits on an idle server.
async fn one_commit<T>(store: &SurrealStore, work: impl Future<Output = StoreResult<T>>) -> T {
    let (reported, value) = feed_commits(work).await;
    let value = value.unwrap();
    let [sent] = reported[..] else {
        panic!("one commit, not {reported:?}");
    };
    let since = Versionstamp::at(sent).unwrap();
    let found = store.changes_since(since, NonZeroU32::MAX).await.unwrap();
    assert_eq!(found.len(), 1, "the commit sent at {sent}");
    value
}

/// `musterd` counts a commit as waiting for the notifier only when it wrote `task` or
/// `event`: nothing else moves the cursor past it.
#[test]
fn a_commit_to_a_table_with_no_change_feed_is_never_reported() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        let (quiet, ()) = feed_commits(Box::pin(async {
            seen(&store, "mac:w1").await;
            let _ = store
                .create_project(
                    &ctx("mac:w1"),
                    "web".parse().unwrap(),
                    "web".parse().unwrap(),
                    &response,
                )
                .await
                .unwrap();
            let written = store
                .write_notices(vec![notice("mac:w1", NoticeKind::Ready, "web-1", "a")])
                .await
                .unwrap();
            let _ = store
                .mark_inbox_read(&ctx("mac:w1"), written[0].number, &response)
                .await
                .unwrap();
            let _ = store
                .set_push(&ctx("mac:w1"), Some(PushTarget::Rex), &response)
                .await
                .unwrap();
            let _ = store.purge_requests(Timestamp::now()).await.unwrap();
            let _ = store.purge_notices(Timestamp::now()).await.unwrap();
            // No lease is due, and no claim is held to end.
            assert_eq!(store.expire_leases(Timestamp::now()).await.unwrap(), []);
            assert_eq!(store.expire_all(Timestamp::now()).await.unwrap(), []);
        }))
        .await;
        assert_eq!(quiet, []);
    });
}

#[test]
fn each_commit_to_task_or_event_is_reported_once() {
    run(|| async {
        let Some((_server, store)) = setup().await else {
            return;
        };
        seen(&store, "mac:w1").await;
        let _ = store
            .create_project(
                &ctx("mac:w1"),
                "web".parse().unwrap(),
                "web".parse().unwrap(),
                &response,
            )
            .await
            .unwrap();
        let new = NewTask {
            project: "web".parse().unwrap(),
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
        let create = ctx("mac:w1");
        let created = one_commit(
            &store,
            Box::pin(store.create_task(&create, new.clone(), &response)),
        )
        .await;
        let Written::Fresh(task) = created else {
            panic!("not fresh");
        };
        // The same request again writes nothing.
        let (reported, _) =
            feed_commits(Box::pin(store.create_task(&create, new, &response))).await;
        assert_eq!(reported, []);

        let lease = Lease::new(SignedDuration::from_mins(15)).unwrap();
        let claim = ClaimRequest {
            target: ClaimTarget::Task(task.id.clone()),
            lease,
        };
        let claim_ctx = ctx("mac:w1");
        let granted = one_commit(&store, Box::pin(store.claim(&claim_ctx, claim, &response))).await;
        let Written::Fresh(granted) = granted else {
            panic!("not fresh");
        };
        // A lease extended writes the task and no event, and is in the task's feed.
        let renew = ctx("mac:w1");
        let _ = one_commit(
            &store,
            Box::pin(store.renew(&renew, &task.id, &granted.token, lease, &response)),
        )
        .await;
        let note = ctx("mac:w1");
        let _ = one_commit(
            &store,
            Box::pin(store.add_note(
                &note,
                &task.id,
                NoteKind::Progress,
                "on it".into(),
                None,
                &response,
            )),
        )
        .await;
    });
}
