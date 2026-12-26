//! The cleanup against T0's `MemStore`, with a `MemClock` the test moves.

use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_core::{Agent, AgentId, AgentKind, NewNotice, NoticeKind};
use muster_store::{
    AgentReport, InboxQuery, NOTICE_RETENTION, RequestHash, Store, StoredResponse, WriteContext,
};
use muster_testkit::mem::{MemClock, MemStore};

use super::{Cleaned, CleanupPass, REQUEST_RETENTION, clean, run};
use crate::config::Config;
use crate::{AppState, ClockState};

fn t0() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

fn config() -> Config {
    Config::parse(
        r#"
bind = "100.99.23.103:7070"
allowed_peers = ["alans-macbook-pro", "acruzdebian"]
machine_tokens = "/home/acruzgon/.local/state/musterd/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
"#,
        std::path::Path::new("musterd.toml"),
        None,
    )
    .unwrap()
}

fn rsp<T: std::fmt::Debug>(t: &T) -> StoredResponse {
    StoredResponse {
        status: 201,
        content_type: "text/plain".into(),
        body: format!("{t:?}").into_bytes(),
    }
}

struct Fixture {
    store: Arc<MemStore>,
    clock: MemClock,
    state: AppState<MemStore>,
    keys: u64,
}

impl Fixture {
    fn new() -> Self {
        let clock = MemClock::new(t0());
        let store = Arc::new(MemStore::new(clock.clone()));
        let now = clock.clone();
        let state =
            AppState::new(Arc::clone(&store), config()).with_clock(Arc::new(move || now.now()));
        Self {
            store,
            clock,
            state,
            keys: 0,
        }
    }

    /// Writes one `request` row, now, by creating a project; the clock then moves on a
    /// millisecond.
    async fn request(&mut self) {
        self.keys += 1;
        let ctx = WriteContext {
            agent: "mac:orch".parse().unwrap(),
            idempotency: format!("key-{}", self.keys).parse().unwrap(),
            request_hash: RequestHash([1; 32]),
            now: self.clock.now(),
        };
        let key = format!("p{}", self.keys);
        let _ = self
            .store
            .create_project(&ctx, key.parse().unwrap(), key.parse().unwrap(), &rsp)
            .await
            .unwrap();
        self.clock.advance(SignedDuration::from_millis(1)).unwrap();
    }

    /// `agent` makes a request now.
    async fn seen(&self, agent: &AgentId) {
        let report = AgentReport {
            agent,
            kind: AgentKind::Claude,
            model: None,
            launcher: None,
            run: None,
            orchestrator: None,
        };
        self.store
            .touch_agent(report, self.clock.now())
            .await
            .unwrap();
    }

    fn set(&self, to: Timestamp) {
        self.clock.set(to);
    }

    async fn cleaned(&self) -> Cleaned {
        match clean(&self.state).await.unwrap() {
            CleanupPass::Cleaned(cleaned) => cleaned,
            CleanupPass::Held => panic!("the pass was held"),
        }
    }
}

#[tokio::test]
async fn a_request_row_is_kept_24_hours_by_musterds_clock() {
    let mut fx = Fixture::new();
    fx.request().await;
    let written = t0();
    // Exactly 24 hours: kept.
    fx.set(written + REQUEST_RETENTION);
    let cleaned = fx.cleaned().await;
    assert_eq!(cleaned.requests, 0);
    assert_eq!(cleaned.at, written + REQUEST_RETENTION);
    assert_eq!(fx.store.request_count(), 1);
    // Past it: deleted.
    fx.set(written + REQUEST_RETENTION + SignedDuration::from_millis(1));
    assert_eq!(fx.cleaned().await.requests, 1);
    assert_eq!(fx.store.request_count(), 0);
}

#[tokio::test]
async fn only_the_rows_past_the_retention_are_deleted() {
    let mut fx = Fixture::new();
    fx.request().await;
    fx.request().await;
    fx.set(t0() + SignedDuration::from_hours(12));
    fx.request().await;
    fx.set(t0() + SignedDuration::from_hours(25));
    assert_eq!(fx.cleaned().await.requests, 2);
    assert_eq!(fx.store.request_count(), 1);
}

/// A notice is kept 30 days in its inbox by `musterd`'s clock, then deleted, and a notice
/// written since stays (R4).
#[tokio::test]
async fn a_notice_is_kept_30_days_by_musterds_clock() {
    let fx = Fixture::new();
    let notice = |source: &str, at: Timestamp| NewNotice {
        agent: "mac:w1".parse().unwrap(),
        kind: NoticeKind::Closed,
        task: Some("pj-1".parse().unwrap()),
        event: None,
        source: source.into(),
        created_at: at,
        detail: None,
        health: None,
    };
    let young = t0() + SignedDuration::from_hours(1);
    let _ = fx
        .store
        .write_notices(vec![notice("old", t0()), notice("young", young)])
        .await
        .unwrap();
    let inbox = || async {
        fx.store
            .inbox(&InboxQuery {
                agent: "mac:w1".parse().unwrap(),
                after: None,
                limit: core::num::NonZeroU32::new(100).unwrap(),
            })
            .await
            .unwrap()
            .notices
            .len()
    };
    // Exactly 30 days: kept.
    fx.set(t0() + NOTICE_RETENTION);
    assert_eq!(fx.cleaned().await.notices, 0);
    assert_eq!(inbox().await, 2);
    // Past it: the old one goes, the young one stays.
    fx.set(t0() + NOTICE_RETENTION + SignedDuration::from_millis(1));
    assert_eq!(fx.cleaned().await.notices, 1);
    assert_eq!(inbox().await, 1);
}

/// The compact feed's copies go at 30 days by `musterd`'s clock (GitHub #620). `MemStore` has
/// none, so this checks the cut-off the pass gives the store; the store's test, the delete.
#[tokio::test]
async fn the_feeds_copies_are_purged_at_30_days_by_musterds_clock() {
    let fx = Fixture::new();
    assert_eq!(fx.store.copies_purged_before(), None);
    let thirty_days = SignedDuration::from_hours(30 * 24);
    for hours in [0, 1] {
        let now = t0() + SignedDuration::from_hours(hours);
        fx.set(now);
        let _ = fx.cleaned().await;
        assert_eq!(fx.store.copies_purged_before(), Some(now - thirty_days));
    }
}

#[tokio::test]
async fn an_agent_is_retired_after_30_days_without_a_request() {
    let fx = Fixture::new();
    let idle: AgentId = "mac:w-old".parse().unwrap();
    let busy: AgentId = "mac:w-new".parse().unwrap();
    fx.seen(&idle).await;
    fx.seen(&busy).await;
    fx.set(t0() + SignedDuration::from_hours(24 * 10));
    fx.seen(&busy).await;

    // Exactly 30 days unseen: not yet.
    fx.set(t0() + Agent::RETIRE_AFTER);
    assert_eq!(fx.cleaned().await.retired, Vec::<AgentId>::new());
    fx.set(t0() + Agent::RETIRE_AFTER + SignedDuration::from_millis(1));
    assert_eq!(fx.cleaned().await.retired, vec![idle.clone()]);
    let row = fx.store.agent(&idle).unwrap();
    assert!(row.retired_at.is_some(), "the row stays, marked retired");
    assert!(fx.store.agent(&busy).unwrap().retired_at.is_none());
    // Retired once.
    assert_eq!(fx.cleaned().await.retired, Vec::<AgentId>::new());
}

#[tokio::test]
async fn the_cleanup_is_held_while_the_clock_is_behind_the_feed() {
    let mut fx = Fixture::new();
    fx.request().await;
    let idle: AgentId = "mac:w-old".parse().unwrap();
    fx.seen(&idle).await;
    fx.set(t0() + SignedDuration::from_hours(24 * 40));
    fx.state.vitals().set_clock(ClockState::BehindFeed);
    assert_eq!(clean(&fx.state).await.unwrap(), CleanupPass::Held);
    // Both were due, and nothing was written.
    assert_eq!(fx.store.request_count(), 1);
    assert!(fx.store.agent(&idle).unwrap().retired_at.is_none());
    fx.state.vitals().set_clock(ClockState::InStep);
    let cleaned = fx.cleaned().await;
    assert_eq!((cleaned.requests, cleaned.retired), (1, vec![idle]));
}

#[tokio::test]
async fn the_cutoffs_saturate_at_the_start_of_time() {
    let mut fx = Fixture::new();
    fx.request().await;
    fx.set(Timestamp::MIN);
    let cleaned = fx.cleaned().await;
    assert_eq!((cleaned.requests, cleaned.retired.len()), (0, 0));
}

#[tokio::test]
async fn the_loop_waits_before_its_first_pass_and_never_returns() {
    let mut fx = Fixture::new();
    fx.request().await;
    fx.set(t0() + SignedDuration::from_hours(25));
    // Within its first delay it has done nothing, and it hasn't returned.
    let ended = tokio::time::timeout(Duration::from_millis(100), run(fx.state.clone())).await;
    assert!(ended.is_err());
    assert_eq!(fx.store.request_count(), 1);
}

#[tokio::test]
async fn a_machine_sample_is_kept_six_hours() {
    let fx = Fixture::new();
    let reading = muster_core::MachineReading {
        cpus: 4,
        load: 1.0,
        cpu_pressure: None,
        memory_total_mib: 8_192,
        memory_available_mib: 4_096,
        memory_pressure: None,
        memory_level: None,
        swap_total_mib: 0,
        swap_used_mib: 0,
        disk_total_mib: 100,
        disk_free_mib: 50,
        gpus: Vec::new(),
    };
    for (n, at) in [t0(), t0() + SignedDuration::from_hours(1)]
        .into_iter()
        .enumerate()
    {
        let ctx = WriteContext {
            agent: "debian:muster-host".parse().unwrap(),
            idempotency: format!("sample-{n}").parse().unwrap(),
            request_hash: RequestHash([2; 32]),
            now: at,
        };
        let _ = fx
            .store
            .record_machine_sample(&ctx, reading.clone(), &rsp)
            .await
            .unwrap();
    }
    // Exactly six hours after the first: both kept.
    fx.set(t0() + muster_core::MachineSample::RETENTION);
    assert_eq!(fx.cleaned().await.machine_samples, 0);
    // Past it: the first goes, the second stays.
    fx.set(t0() + muster_core::MachineSample::RETENTION + SignedDuration::from_millis(1));
    assert_eq!(fx.cleaned().await.machine_samples, 1);
    let left = fx.store.machine_samples(Timestamp::MIN).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].at, t0() + SignedDuration::from_hours(1));
}
