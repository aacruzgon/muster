//! The reaper and the clock guard against T0's `MemStore`, with a clock controlled by the
//! tests.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use muster_core::{
    ClaimToken, ClockCheck, Lease, Priority, Status, TaskId, TaskKind, Title, Versionstamp,
};
use muster_store::{
    ClaimGranted, ClaimRequest, ClaimTarget, NewTask, RequestHash, Store, StoredResponse,
    TaskFilter, WriteContext, Written,
};
use muster_testkit::mem::{MemClock, MemStore};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;

use super::{ReaperPass, check_clock, read_clock, reap, run};
use crate::config::Config;
use crate::notifier::tests::Hooked;
use crate::{AppState, ClockState};

fn t0() -> Timestamp {
    "2026-11-24T00:00:00Z".parse().unwrap()
}

fn ms(n: i64) -> SignedDuration {
    SignedDuration::from_millis(n)
}

/// The production configuration, with the reaper every `reaper_interval`.
fn config(reaper_interval: &str) -> Config {
    Config::parse(
        &format!(
            r#"
bind = "100.99.23.103:7070"
allowed_peers = ["alans-macbook-pro", "acruzdebian"]
machine_tokens = "/home/acruzgon/.local/state/musterd/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"

[leases]
reaper_interval = "{reaper_interval}"
"#
        ),
        std::path::Path::new("musterd.toml"),
        None,
    )
    .unwrap()
}

fn rsp<T: std::fmt::Debug>(t: &T) -> StoredResponse {
    StoredResponse {
        status: 200,
        content_type: "text/plain".into(),
        body: format!("{t:?}").into_bytes(),
    }
}

/// A server's state over a `MemStore` with one project, `pj`, and the clock it shares.
struct Fixture {
    store: Arc<MemStore>,
    clock: MemClock,
    state: AppState<MemStore>,
    keys: u64,
}

impl Fixture {
    async fn new(reaper_interval: &str) -> Self {
        let clock = MemClock::new(t0());
        let store = Arc::new(MemStore::new(clock.clone()));
        let now = clock.clone();
        let state = AppState::new(Arc::clone(&store), config(reaper_interval))
            .with_clock(Arc::new(move || now.now()));
        let mut fx = Self {
            store,
            clock,
            state,
            keys: 0,
        };
        let ctx = fx.ctx("mac:orch");
        let _ = fx
            .store
            .create_project(
                &ctx,
                "pj".parse().unwrap(),
                "Project".parse().unwrap(),
                &rsp,
            )
            .await
            .unwrap();
        fx.tick();
        fx
    }

    /// Moves the clock on by `by`.
    fn advance(&self, by: SignedDuration) {
        self.clock.advance(by).unwrap();
    }

    /// Moves the clock on a millisecond, past the last write's stamp.
    fn tick(&self) {
        self.advance(ms(1));
    }

    fn with_clock_samples<const N: usize>(&self, samples: [Timestamp; N]) -> AppState<MemStore> {
        let samples = Mutex::new(samples.into_iter());
        self.state.clone().with_clock(Arc::new(move || {
            samples
                .lock()
                .unwrap()
                .next()
                .expect("unexpected clock sample")
        }))
    }

    fn ctx(&mut self, agent: &str) -> WriteContext {
        self.keys += 1;
        let mut hash = [0_u8; 32];
        hash[..8].copy_from_slice(&self.keys.to_be_bytes());
        WriteContext {
            agent: agent.parse().unwrap(),
            idempotency: format!("key-{}", self.keys).parse().unwrap(),
            request_hash: RequestHash(hash),
            now: self.clock.now(),
        }
    }

    async fn task(&mut self) -> TaskId {
        let ctx = self.ctx("mac:orch");
        let new = NewTask {
            project: "pj".parse().unwrap(),
            title: Title::new("a task").unwrap(),
            body: String::new(),
            kind: TaskKind::Task,
            priority: Priority::DEFAULT,
            labels: std::collections::BTreeSet::new(),
            acceptance: Vec::new(),
            files: Vec::new(),
            blocks: Vec::new(),
            parent: None,
        };
        let Written::Fresh(task) = self.store.create_task(&ctx, new, &rsp).await.unwrap() else {
            panic!("a fresh task");
        };
        self.tick();
        task.id.clone()
    }

    /// `agent` claims `task` for `lease`; the clock then moves on a millisecond.
    async fn claim(&mut self, agent: &str, task: &TaskId, lease: SignedDuration) -> ClaimGranted {
        let ctx = self.ctx(agent);
        let request = ClaimRequest {
            target: ClaimTarget::Task(task.clone()),
            lease: Lease::new(lease).unwrap(),
        };
        let Written::Fresh(granted) = self.store.claim(&ctx, request, &rsp).await.unwrap() else {
            panic!("a fresh claim");
        };
        self.tick();
        granted
    }

    async fn renew(
        &mut self,
        agent: &str,
        task: &TaskId,
        token: &ClaimToken,
        lease: SignedDuration,
    ) {
        let ctx = self.ctx(agent);
        let _ = self
            .store
            .renew(&ctx, task, token, Lease::new(lease).unwrap(), &rsp)
            .await
            .unwrap();
        self.tick();
    }

    async fn status(&self, task: &TaskId) -> Status {
        self.store.task(task).await.unwrap().status()
    }
}

// ---- The clock guard ----------------------------------------------------------------

#[tokio::test]
async fn an_empty_feed_is_passed_by_any_clock_after_the_epoch() {
    let clock = MemClock::new(t0());
    let store = Arc::new(MemStore::new(clock.clone()));
    let state = AppState::new(store, config("PT30S")).with_clock(Arc::new(move || clock.now()));
    state.vitals().set_clock(ClockState::BehindFeed);
    assert_eq!(check_clock(&state).await.unwrap().check, ClockCheck::Ahead);
    assert_eq!(state.vitals().clock(), ClockState::InStep);
}

#[tokio::test]
async fn a_clock_in_step_is_ahead_once_it_moves_past_the_last_write() {
    let fx = Fixture::new("PT30S").await;
    // `Fixture::new` moved the clock on a millisecond past its write.
    assert_eq!(
        check_clock(&fx.state).await.unwrap().check,
        ClockCheck::Ahead
    );
    assert_eq!(fx.state.vitals().clock(), ClockState::InStep);
}

#[tokio::test]
async fn a_write_in_the_clocks_own_millisecond_is_passed_on_recheck() {
    let mut fx = Fixture::new("PT30S").await;
    let _ = fx.task().await;
    let commit = fx.clock.now() - ms(1);
    let state = fx.with_clock_samples([commit, commit, commit + ms(1)]);
    let (now, reading) = read_clock(&state, state.guard_paging()).await.unwrap();
    assert_eq!(
        reading.newest.map(Versionstamp::unix_millis),
        u64::try_from(commit.as_millisecond()).ok()
    );
    assert_eq!(now, commit + ms(1));
    assert_eq!(reading.check, ClockCheck::Ahead);
}

#[tokio::test]
async fn a_write_in_the_clocks_own_millisecond_keeps_the_vitals_in_step() {
    let mut fx = Fixture::new("PT30S").await;
    let _ = fx.task().await;
    let commit = fx.clock.now() - ms(1);
    let vitals = Arc::clone(fx.state.vitals());
    let samples = AtomicU32::new(0);
    let state = fx.state.with_clock(Arc::new(move || {
        assert_eq!(vitals.clock(), ClockState::InStep);
        match samples.fetch_add(1, Ordering::Relaxed) {
            0 | 1 => commit,
            2 => commit + ms(1),
            _ => panic!("unexpected clock sample"),
        }
    }));
    assert_eq!(check_clock(&state).await.unwrap().check, ClockCheck::Ahead);
    assert_eq!(state.vitals().clock(), ClockState::InStep);
}

#[tokio::test]
async fn a_clock_that_steps_back_during_the_read_and_stays_behind_refuses_writes() {
    let mut fx = Fixture::new("PT30S").await;
    let _ = fx.task().await;
    let commit = fx.clock.now() - ms(1);
    let state = fx.with_clock_samples([commit, commit - ms(1), commit - ms(2)]);
    assert_eq!(
        check_clock(&state).await.unwrap().check,
        ClockCheck::Behind { by: ms(3) }
    );
    assert_eq!(state.vitals().clock(), ClockState::BehindFeed);
}

#[tokio::test]
async fn the_recheck_waits_at_least_as_long_as_the_clock_needs() {
    // The stamp in the clock's millisecond needs 1 ms; one a millisecond past it needs 2,
    // the most the guard waits. Only the lower bound is checked: a timer never fires early.
    let mut fx = Fixture::new("PT30S").await;
    let _ = fx.task().await;
    let commit = fx.clock.now() - ms(1);
    for (behind, needs) in [(ms(0), 1), (ms(1), 2)] {
        let state = fx.with_clock_samples([commit, commit - behind, commit + ms(1)]);
        let started = std::time::Instant::now();
        let reading = check_clock(&state).await.unwrap();
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(needs), "{waited:?}");
        assert_eq!(reading.check, ClockCheck::Ahead);
        assert_eq!(state.vitals().clock(), ClockState::InStep);
    }
}

#[tokio::test]
async fn a_stamp_past_the_recheck_window_is_judged_without_waiting() {
    // The stamp is 2 ms past the clock, so the clock needs 3 ms: more than the guard waits.
    // A recheck would take a third sample, which `with_clock_samples` doesn't have.
    let mut fx = Fixture::new("PT30S").await;
    let _ = fx.task().await;
    let commit = fx.clock.now() - ms(1);
    let state = fx.with_clock_samples([commit, commit - ms(2)]);
    assert_eq!(
        check_clock(&state).await.unwrap().check,
        ClockCheck::Behind { by: ms(3) }
    );
    assert_eq!(state.vitals().clock(), ClockState::BehindFeed);
}

#[tokio::test]
async fn a_clock_stepped_back_is_behind_until_it_passes_the_newest_stamp() {
    let mut fx = Fixture::new("PT30S").await;
    let _ = fx.task().await;
    let newest = fx.clock.now() - ms(1);
    // A step back of 10 seconds.
    fx.clock.set(newest - SignedDuration::from_secs(10));
    assert_eq!(
        check_clock(&fx.state).await.unwrap().check,
        ClockCheck::Behind {
            by: SignedDuration::from_secs(10) + ms(1)
        }
    );
    assert_eq!(fx.state.vitals().clock(), ClockState::BehindFeed);
    // Still behind on the newest stamp's own millisecond...
    fx.clock.set(newest);
    assert!(matches!(
        check_clock(&fx.state).await.unwrap().check,
        ClockCheck::Behind { .. }
    ));
    assert_eq!(fx.state.vitals().clock(), ClockState::BehindFeed);
    // ...and in step a millisecond later.
    fx.tick();
    assert_eq!(
        check_clock(&fx.state).await.unwrap().check,
        ClockCheck::Ahead
    );
    assert_eq!(fx.state.vitals().clock(), ClockState::InStep);
}

#[tokio::test]
async fn the_guard_judges_by_the_newest_stamp_past_many_pages() {
    // 250 commits a millisecond apart, more than two of the guard's pages, then the clock
    // back before all of them: the lag it reports is to the last one.
    let mut fx = Fixture::new("PT30S").await;
    let start = fx.clock.now();
    for _ in 0..250 {
        let _ = fx.task().await;
    }
    let newest = fx.clock.now() - ms(1);
    fx.clock.set(start - SignedDuration::from_secs(1));
    let by = newest.duration_since(fx.clock.now()) + ms(1);
    let reading = check_clock(&fx.state).await.unwrap();
    assert_eq!(reading.check, ClockCheck::Behind { by });
    // It read to the end of the feed: the lag is the whole wait.
    assert!(!reading.lag_is_lower_bound);
}

#[tokio::test]
async fn past_the_guards_last_page_the_lag_is_a_lower_bound() {
    // More commits past the clock than the guard reads (10 pages of 100): still behind, and
    // the lag it found is to the last stamp it reached, so it says that it is a lower bound.
    let mut fx = Fixture::new("PT30S").await;
    let start = fx.clock.now();
    for _ in 0..1_050 {
        let _ = fx.task().await;
    }
    let newest = fx.clock.now() - ms(1);
    fx.clock.set(start - SignedDuration::from_secs(1));
    let reading = check_clock(&fx.state).await.unwrap();
    let ClockCheck::Behind { by } = reading.check else {
        panic!("behind, not {reading:?}");
    };
    assert!(reading.lag_is_lower_bound, "{reading:?}");
    assert!(by < newest.duration_since(fx.clock.now()) + ms(1), "{by}");
    assert_eq!(fx.state.vitals().clock(), ClockState::BehindFeed);

    // If the last stamp read is close enough to retry, newer stamps are still unseen.
    let last_read = start + ms(999);
    let state = fx.with_clock_samples([fx.clock.now(), last_read]);
    let reading = check_clock(&state).await.unwrap();
    assert!(reading.lag_is_lower_bound);
    assert_eq!(reading.check, ClockCheck::Behind { by: ms(1) });
}

#[tokio::test]
async fn a_commit_made_while_the_guard_reads_is_judged_by_the_clock_after_the_read() {
    // The clock reads the millisecond of a commit when the guard starts, and has moved on a
    // millisecond by the time its read is done, as a commit landing during the read would
    // leave it. Judged by the clock before the read, that commit would count as the clock
    // being behind; judged by the clock after it, the clock is in step.
    let mut fx = Fixture::new("PT30S").await;
    let _ = fx.task().await;
    let commit = fx.clock.now() - ms(1);
    let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let seen = Arc::clone(&calls);
    let state = fx.state.clone().with_clock(Arc::new(move || {
        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            commit
        } else {
            commit + ms(1)
        }
    }));
    state.vitals().set_clock(ClockState::BehindFeed);
    let reading = check_clock(&state).await.unwrap();
    assert_eq!(reading.check, ClockCheck::Ahead, "{reading:?}");
    // The read did find the commit: the clock's first reading was its millisecond.
    assert_eq!(
        reading.newest.map(muster_core::Versionstamp::unix_millis),
        u64::try_from(commit.as_millisecond()).ok()
    );
    assert_eq!(state.vitals().clock(), ClockState::InStep);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

// ---- The reaper ---------------------------------------------------------------------

#[tokio::test]
async fn a_lease_ends_at_its_lease_until_and_not_a_millisecond_before() {
    let mut fx = Fixture::new("PT30S").await;
    let task = fx.task().await;
    let granted = fx
        .claim("mac:a", &task, SignedDuration::from_secs(60))
        .await;

    fx.clock.set(granted.lease_until - ms(1));
    assert_eq!(reap(&fx.state).await.unwrap(), ReaperPass::Expired(vec![]));
    assert_eq!(fx.status(&task).await, Status::InProgress);

    fx.clock.set(granted.lease_until);
    let ReaperPass::Expired(expired) = reap(&fx.state).await.unwrap() else {
        panic!("the pass ran");
    };
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].task, task);
    assert_eq!(expired[0].holder.to_string(), "mac:a");
    assert_eq!(fx.status(&task).await, Status::Open);
    // Ended once: the next pass finds nothing.
    fx.tick();
    assert_eq!(reap(&fx.state).await.unwrap(), ReaperPass::Expired(vec![]));
}

#[tokio::test]
async fn a_renewed_lease_is_kept() {
    let mut fx = Fixture::new("PT30S").await;
    let task = fx.task().await;
    let granted = fx
        .claim("mac:a", &task, SignedDuration::from_secs(60))
        .await;
    fx.clock
        .set(granted.lease_until - SignedDuration::from_secs(1));
    fx.renew(
        "mac:a",
        &task,
        &granted.token,
        SignedDuration::from_secs(60),
    )
    .await;
    fx.clock
        .set(granted.lease_until + SignedDuration::from_secs(1));
    assert_eq!(reap(&fx.state).await.unwrap(), ReaperPass::Expired(vec![]));
    assert_eq!(fx.status(&task).await, Status::InProgress);
}

#[tokio::test]
async fn the_reaper_is_held_while_the_clock_is_behind_the_feed() {
    let mut fx = Fixture::new("PT30S").await;
    let task = fx.task().await;
    let granted = fx.claim("mac:a", &task, SignedDuration::from_secs(1)).await;
    fx.clock
        .set(granted.lease_until + SignedDuration::from_secs(5));
    fx.state.vitals().set_clock(ClockState::BehindFeed);
    assert_eq!(reap(&fx.state).await.unwrap(), ReaperPass::Held);
    // The lease ran out, and nothing was written.
    assert_eq!(fx.status(&task).await, Status::InProgress);
    // A held pass isn't a successful one, for the doctor's reaper check.
    assert_eq!(fx.state.metrics().reaper_last_success(), None);
    fx.state.vitals().set_clock(ClockState::InStep);
    let ReaperPass::Expired(expired) = reap(&fx.state).await.unwrap() else {
        panic!("the pass ran");
    };
    assert_eq!(expired.len(), 1);
    assert_eq!(fx.status(&task).await, Status::Open);
    assert_eq!(
        fx.state.metrics().reaper_last_success(),
        Some(fx.state.now())
    );
}

// ---- The loop -----------------------------------------------------------------------

/// Waits up to `within` of tokio's clock for `done`, polling every 10 ms. The loop's tests run
/// with that clock paused, so it moves only while the loop waits, however loaded the machine:
/// `within` can be short enough to fail a loop that waits longer than its interval.
async fn eventually(within: Duration, mut done: impl AsyncFnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if done().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    done().await
}

#[tokio::test(start_paused = true)]
async fn the_loop_reaps_on_its_interval_once_the_guard_has_read_the_clock() {
    let mut fx = Fixture::new("PT0.02S").await;
    let task = fx.task().await;
    let granted = fx.claim("mac:a", &task, SignedDuration::from_secs(1)).await;
    fx.clock.set(granted.lease_until);
    let reaper = tokio::spawn(run(fx.state.clone()));
    assert!(
        eventually(Duration::from_millis(500), async || fx.status(&task).await
            == Status::Open)
        .await
    );
    assert_eq!(fx.state.vitals().clock(), ClockState::InStep);
    // A second lease runs out while it runs: a later pass ends it.
    let other = fx.task().await;
    let granted = fx
        .claim("mac:b", &other, SignedDuration::from_secs(1))
        .await;
    fx.clock.set(granted.lease_until);
    assert!(
        eventually(Duration::from_millis(500), async || fx.status(&other).await
            == Status::Open)
        .await
    );
    assert!(!reaper.is_finished());
    reaper.abort();
}

#[tokio::test(start_paused = true)]
async fn the_loop_refuses_writes_from_its_start_until_the_clock_passes_the_feed() {
    let mut fx = Fixture::new("PT0.02S").await;
    let task = fx.task().await;
    let granted = fx.claim("mac:a", &task, SignedDuration::from_secs(1)).await;
    let newest = fx.clock.now() - ms(1);
    // A step back to before the claim's own commit.
    fx.clock.set(newest - ms(5));
    let reaper = tokio::spawn(run(fx.state.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fx.state.vitals().clock(), ClockState::BehindFeed);
    // The clock passes the feed, and the lease's end: the next reading lets writes on,
    // and the reaper ends the lease.
    fx.clock.set(granted.lease_until);
    assert!(
        eventually(Duration::from_secs(3), async || fx.state.vitals().clock()
            == ClockState::InStep)
        .await
    );
    assert!(
        eventually(Duration::from_millis(500), async || fx.status(&task).await
            == Status::Open)
        .await
    );
    reaper.abort();
}

#[tokio::test]
async fn the_loop_refuses_an_interval_it_cant_wait_on() {
    // `Config` refuses a zero or negative interval from a file; one built in code is caught
    // here, as an error that stops the server, not a loop that spins.
    let fx = Fixture::new("PT30S").await;
    let mut config = config("PT30S");
    config.leases.reaper_interval = SignedDuration::ZERO;
    let state = AppState::new(Arc::clone(&fx.store), config);
    let ended = tokio::time::timeout(Duration::from_secs(60), run(state))
        .await
        .expect("it returns at once");
    assert!(ended.is_err());
}

// ---- The property: the reaper never ends a live lease -------------------------------

/// One random step.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// An agent claims a task, for one of [`LEASES`].
    Claim {
        agent: usize,
        task: usize,
        lease: usize,
    },
    /// A holder renews, for one of [`LEASES`].
    Renew { task: usize, lease: usize },
    /// The clock moves on by one of [`TICKS`] milliseconds.
    Advance(usize),
    /// The clock steps back by one of [`TICKS`] milliseconds, and the guard reads it.
    Back(usize),
    /// The guard reads the clock.
    Guard,
    /// The reaper runs a pass.
    Reap,
}

const AGENTS: [&str; 3] = ["mac:a", "mac:b", "debian:c"];
const TASKS: usize = 4;
/// Lease lengths, in seconds.
const LEASES: [i64; 4] = [1, 2, 5, 60];
/// Clock moves, in milliseconds: around a second, the shortest lease, and a minute. A
/// claim moves the clock on 1 ms after it, so 998 more is 1 ms before a 1-second lease ends
/// and 999 is its end.
const TICKS: [i64; 12] = [
    1, 2, 998, 999, 1_000, 1_001, 1_998, 1_999, 2_000, 4_999, 5_000, 60_000,
];

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => (0..AGENTS.len(), 0..TASKS, 0..LEASES.len())
            .prop_map(|(agent, task, lease)| Step::Claim { agent, task, lease }),
        2 => (0..TASKS, 0..LEASES.len()).prop_map(|(task, lease)| Step::Renew { task, lease }),
        3 => (0..TICKS.len()).prop_map(Step::Advance),
        1 => (0..TICKS.len()).prop_map(Step::Back),
        1 => Just(Step::Guard),
        3 => Just(Step::Reap),
    ]
}

/// What the store holds of a task's claim, read before a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Held {
    holder: String,
    token: ClaimToken,
    lease_until: Timestamp,
}

async fn claims(store: &MemStore) -> BTreeMap<TaskId, Held> {
    store
        .tasks(&TaskFilter::default())
        .await
        .unwrap()
        .into_iter()
        .filter_map(|task| {
            let claim = task.claim()?;
            Some((
                task.id.clone(),
                Held {
                    holder: claim.agent.to_string(),
                    token: claim.token.clone(),
                    lease_until: claim.lease_until,
                },
            ))
        })
        .collect()
}

async fn simulate(steps: Vec<Step>) {
    let mut fx = Fixture::new("PT30S").await;
    let mut tasks = Vec::new();
    for _ in 0..TASKS {
        tasks.push(fx.task().await);
    }
    let mut tokens: BTreeMap<usize, (usize, ClaimToken)> = BTreeMap::new();
    for step in steps {
        match step {
            Step::Claim { agent, task, lease } => {
                let ctx = fx.ctx(AGENTS[agent]);
                let request = ClaimRequest {
                    target: ClaimTarget::Task(tasks[task].clone()),
                    lease: Lease::new(SignedDuration::from_secs(LEASES[lease])).unwrap(),
                };
                if let Ok(Written::Fresh(granted)) = fx.store.claim(&ctx, request, &rsp).await {
                    tokens.insert(task, (agent, granted.token));
                }
                fx.tick();
            }
            Step::Renew { task, lease } => {
                if let Some((agent, token)) = tokens.get(&task).cloned() {
                    let ctx = fx.ctx(AGENTS[agent]);
                    let lease = Lease::new(SignedDuration::from_secs(LEASES[lease])).unwrap();
                    let _ = fx
                        .store
                        .renew(&ctx, &tasks[task], &token, lease, &rsp)
                        .await;
                    fx.tick();
                }
            }
            Step::Advance(n) => fx.advance(ms(TICKS[n])),
            Step::Back(n) => {
                fx.advance(ms(-TICKS[n]));
                let _ = check_clock(&fx.state).await.unwrap();
            }
            Step::Guard => {
                let _ = check_clock(&fx.state).await.unwrap();
            }
            Step::Reap => {
                let now = fx.clock.now();
                let before = claims(&fx.store).await;
                let behind = fx.state.vitals().clock() == ClockState::BehindFeed;
                let pass = reap(&fx.state).await.unwrap();
                let after = claims(&fx.store).await;
                match pass {
                    ReaperPass::Held => {
                        assert!(behind, "held only while the clock is behind");
                        assert_eq!(before, after, "a held pass writes nothing");
                    }
                    ReaperPass::Expired(expired) => {
                        assert!(!behind, "a pass while the clock is behind");
                        for lease in &expired {
                            let held = &before[&lease.task];
                            assert!(
                                held.lease_until <= now,
                                "ended a live lease: {held:?} at {now}"
                            );
                            assert_eq!(held.holder, lease.holder.to_string());
                        }
                        for (task, held) in &before {
                            let ended = expired.iter().any(|lease| lease.task == *task);
                            if held.lease_until > now {
                                // Live: kept, with the same holder, token and lease.
                                assert_eq!(after.get(task), Some(held), "{task} at {now}");
                            } else {
                                // Run out: ended by this pass.
                                assert!(ended, "{task} ran out at {now} and was kept");
                                assert_eq!(after.get(task), None);
                            }
                        }
                    }
                }
                fx.tick();
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        rng_seed: RngSeed::Fixed(0x7265_6170_6572_0d03),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Random claims, renewals, clock moves (forward and back), guard readings and passes:
    /// a pass ends exactly the leases that ran out by its clock, never a live one, and a
    /// pass the guard holds writes nothing.
    #[test]
    fn the_reaper_never_ends_a_live_lease(steps in prop::collection::vec(step(), 1..60)) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(simulate(steps));
    }
}

/// A read cut short isn't the feed's end: the clock guard reads on past it, to the newest
/// stamp, rather than judge the clock by the change sets it got (GitHub #527).
#[tokio::test]
async fn the_clock_guard_reads_on_past_a_read_cut_short() {
    let mut fx = Fixture::new("PT30S").await;
    for _ in 0..3 {
        let _ = fx.task().await;
    }
    let newest = fx
        .store
        .changes_since(Versionstamp::ZERO, NonZeroU32::new(1000).unwrap())
        .await
        .unwrap()
        .last()
        .unwrap()
        .versionstamp;
    let feed = Arc::new(Hooked::new(Arc::clone(&fx.store)));
    feed.cut_reads_at.store(1, Ordering::SeqCst);
    // The clock before every commit, so the guard's read holds them all.
    let state = AppState::new(feed, config("PT30S")).with_clock(Arc::new(t0));
    let (_, reading) = read_clock(&state, state.guard_paging()).await.unwrap();
    assert_eq!(reading.newest, Some(newest));
    assert!(!reading.lag_is_lower_bound);
}
