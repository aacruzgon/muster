//! A day ends an owed push even when its recipient cannot retry (#413).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_core::{AgentKind, NewNotice, NoticeKind, NoticeNumber, PushTarget, Versionstamp};
use muster_store::{
    AgentReport, ConnectOptions, Connection, Credentials, Password, PushBacklog, RequestHash,
    Store, SurrealStore, WriteContext, migrate,
};
use muster_testkit::mem::{MemClock, MemStore};
use muster_testkit::surreal::{DATABASE, Login, NAMESPACE, ScratchServer, Storage};
use tokio::time::Instant;

use super::{agent, config, rsp, t0};
use crate::AppState;
use crate::config::RetrySchedule;
use crate::notifier::{Notifier, RETRY_PAGE, Start, list_owed};
use crate::push::{PUSH_TIMEOUT, Pusher};

async fn scratch() -> Option<(ScratchServer, SurrealStore)> {
    let server = ScratchServer::start_or_skip(Storage::SurrealKv).await?;
    let options = |login: &Login| {
        muster_testkit::surreal::patient(ConnectOptions::new(
            format!("ws://{}", server.address()),
            NAMESPACE,
            DATABASE,
            Credentials::Database {
                username: login.username.clone(),
                password: Password::new(login.password.clone()),
            },
        ))
    };
    let admin = Connection::open(&options(server.muster_admin().unwrap()))
        .await
        .unwrap();
    let _ = migrate::migrate(&admin).await.unwrap();
    let store = SurrealStore::open(options(server.musterd().unwrap()))
        .await
        .unwrap();
    Some((server, store))
}

fn notice(source: &str, created_at: Timestamp) -> NewNotice {
    NewNotice {
        agent: agent("mac:w1"),
        kind: NoticeKind::Closed,
        task: Some("uwb-1".parse().unwrap()),
        event: None,
        source: source.into(),
        created_at,
        detail: None,
        health: None,
    }
}

async fn drain<S: Store + 'static>(notifier: &mut Notifier<S>) {
    while let Some(done) = notifier.pushes.running.join_next_with_id().await {
        notifier.push_ended(done.unwrap().0).unwrap();
    }
}

async fn sweep<S: Store + 'static>(notifier: &mut Notifier<S>) {
    let listed = list_owed(notifier.state.clone()).await.unwrap();
    notifier.retry_owed(listed);
    drain(notifier).await;
}

#[derive(Clone, Copy)]
enum Wait {
    Backoff,
    Pause,
    FreshFailures,
}

async fn set_target<S: Store>(store: &S, target: PushTarget) {
    let who = agent("mac:w1");
    let ctx = WriteContext {
        agent: who.clone(),
        idempotency: "set-push".parse().unwrap(),
        request_hash: RequestHash([1; 32]),
        now: t0(),
    };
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
            t0(),
        )
        .await
        .unwrap();
    let _ = store.set_push(&ctx, Some(target), &rsp).await.unwrap();
}

async fn check<S: Store + 'static>(store: S, wait: Wait) {
    let who = agent("mac:w1");
    let name = "team".parse::<muster_core::WebhookName>().unwrap();
    let target = match wait {
        Wait::Pause => PushTarget::Webhook(name.clone()),
        _ => PushTarget::Rex,
    };
    set_target(&store, target.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("rex-agent");
    muster_testkit::script::write_executable(&program, "#!/bin/sh\nexit 1\n");
    let pusher = Arc::new(Pusher::new(BTreeMap::new(), program.into(), PUSH_TIMEOUT).unwrap());
    let clock = MemClock::new(t0() - SignedDuration::from_secs(1));
    let now = clock.clone();
    let state = AppState::new(Arc::new(store), config()).with_clock(Arc::new(move || now.now()));
    let mut notifier = Notifier::new(
        state.clone(),
        Arc::clone(&pusher),
        dir.path().join("cursor"),
        Start::Cursor(Versionstamp::at(t0()).unwrap()),
        Arc::new(RetrySchedule::default()),
    );
    // The clock stepped back between writes. The oldest is not necessarily first.
    let written = state
        .store()
        .write_notices(vec![
            notice("young", clock.now()),
            notice("old", t0() - SignedDuration::from_hours(24)),
        ])
        .await
        .unwrap();
    assert_eq!(written.len(), 2);
    let mut left = vec![(written[0].number, 0)];
    match wait {
        Wait::Backoff => crate::notifier::hold_off(&pusher, &who, &target, 4, &notifier.retry),
        Wait::Pause => pusher.pause(&name, Instant::now() + Duration::from_secs(600)),
        Wait::FreshFailures => {
            for source in ["a", "b", "c"] {
                let deadline = Instant::now() + Duration::from_secs(60);
                assert!(pusher.may_retry(&who, deadline));
                let number = state.store().notice_counter().await.unwrap();
                notifier
                    .deliver(vec![(notice(source, clock.now()), None)], None)
                    .await
                    .unwrap();
                notifier.flush();
                drain(&mut notifier).await;
                // Even at the previous deadline the new failure now holds off retries.
                assert!(!pusher.may_retry(&who, deadline));
                left.push((number, 1));
            }
        }
    }
    sweep(&mut notifier).await;
    assert!(!pusher.may_retry(&who, Instant::now()));
    let pending = u64::try_from(left.len()).unwrap();
    assert_eq!(
        state.store().push_backlog(t0()).await.unwrap(),
        PushBacklog {
            pending: pending + 1,
            gave_up: vec![]
        }
    );
    clock.advance(SignedDuration::from_secs(1)).unwrap();
    sweep(&mut notifier).await;
    assert_eq!(
        state.store().push_backlog(t0()).await.unwrap(),
        PushBacklog {
            pending,
            gave_up: vec![muster_store::GivenUpPushes {
                agent: agent("mac:w1"),
                count: 1,
                latest: t0(),
            }]
        }
    );
    check_remaining(&state, &left, wait).await;
    assert!(!pusher.may_retry(&who, Instant::now()));
}

async fn check_remaining<S: Store>(state: &AppState<S>, left: &[(NoticeNumber, u32)], wait: Wait) {
    let who = agent("mac:w1");
    let owed = state
        .store()
        .pending_pushes(&who, NoticeNumber::NONE, RETRY_PAGE)
        .await
        .unwrap();
    assert_eq!(
        owed.into_iter()
            .map(|p| (p.notice.number, p.tries))
            .collect::<Vec<_>>(),
        left
    );
    let failures = state
        .metrics()
        .rex()
        .active(std::time::Instant::now())
        .map(|(_, streak)| streak.attempts)
        .sum::<u64>();
    assert_eq!(
        failures,
        if matches!(wait, Wait::FreshFailures) {
            3
        } else {
            0
        }
    );
}

#[tokio::test]
async fn during_backoff() {
    check(MemStore::new(MemClock::new(t0())), Wait::Backoff).await;
}

#[tokio::test]
async fn during_backoff_on_surreal() {
    if let Some((_server, store)) = scratch().await {
        check(store, Wait::Backoff).await;
    }
}

#[tokio::test]
async fn during_a_provider_pause() {
    check(MemStore::new(MemClock::new(t0())), Wait::Pause).await;
}

#[tokio::test]
async fn during_a_provider_pause_on_surreal() {
    if let Some((_server, store)) = scratch().await {
        check(store, Wait::Pause).await;
    }
}

#[tokio::test]
async fn while_new_pushes_keep_failing() {
    check(MemStore::new(MemClock::new(t0())), Wait::FreshFailures).await;
}

#[tokio::test]
async fn while_new_pushes_keep_failing_on_surreal() {
    if let Some((_server, store)) = scratch().await {
        check(store, Wait::FreshFailures).await;
    }
}

async fn failing_notifier(fx: &mut super::Fx) -> Notifier<super::Hooked> {
    fx.push_to_rex("mac:w1").await;
    let _ = super::rex_counting(fx, &[1, 2], &[]);
    let settings = fx.state.notices().settings();
    let pusher = Pusher::new(BTreeMap::new(), settings.rex_program, PUSH_TIMEOUT).unwrap();
    Notifier::new(
        fx.state.clone(),
        Arc::new(pusher),
        fx.cursor_path(),
        Start::Cursor(Versionstamp::at(t0()).unwrap()),
        Arc::new(RetrySchedule::default()),
    )
}

/// Both pushes fail. The sweep must check the leftover between them, without taking
/// the held notice from the second push, even if that notice also looks old.
#[tokio::test]
async fn between_a_running_push_and_its_held_batch() {
    let mut fx = super::Fx::new().await;
    let mut notifier = failing_notifier(&mut fx).await;
    let old = t0() - SignedDuration::from_hours(25);
    let _ = fx
        .mem
        .write_notices(vec![notice("leftover", old)])
        .await
        .unwrap();
    for (source, at) in [("running", t0()), ("held", old)] {
        notifier
            .deliver(vec![(notice(source, at), None)], None)
            .await
            .unwrap();
        notifier.flush();
    }
    let who = agent("mac:w1");
    assert!(notifier.pushes.busy.contains_key(&who));
    assert!(notifier.pushes.held.contains_key(&who));
    sweep(&mut notifier).await;
    assert_eq!(
        fx.owed().await,
        [("mac:w1".to_owned(), 2, 1), ("mac:w1".to_owned(), 3, 1)]
    );
    assert_eq!(fx.mem.push_backlog(t0()).await.unwrap().gave_up_count(), 1);
}

/// An old notice on the second page still expires when the first page fails.
/// Nothing else on the second page goes, and a subsequent sweep during the wait
/// needs no page reads once everything owed is young.
#[tokio::test]
async fn past_a_failed_page() {
    let mut fx = super::Fx::new().await;
    let mut notifier = failing_notifier(&mut fx).await;
    let page = (0..crate::notifier::HOLD)
        .map(|n| notice(&format!("n{n}"), t0()))
        .collect();
    let first = fx.mem.write_notices(page).await.unwrap();
    let second = fx
        .mem
        .write_notices(vec![
            notice("old", t0() - SignedDuration::from_hours(25)),
            notice("young", t0()),
        ])
        .await
        .unwrap();
    sweep(&mut notifier).await;
    let mut want: Vec<_> = first
        .iter()
        .map(|n| ("mac:w1".to_owned(), n.number.get(), 1))
        .collect();
    want.push(("mac:w1".to_owned(), second[1].number.get(), 0));
    assert_eq!(fx.all_owed().await, want);
    assert_eq!(fx.mem.push_backlog(t0()).await.unwrap().gave_up_count(), 1);
    let reads = || fx.store.owed_reads.lock().unwrap().len();
    assert_eq!(reads(), 2);
    sweep(&mut notifier).await;
    assert_eq!(reads(), 2);
}
