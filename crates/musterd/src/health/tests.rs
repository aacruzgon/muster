//! The health timer over T0's `MemStore`, with the notifier writing what it sends.

use core::num::NonZeroU32;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use muster_api::{CheckLevel, CheckResult, DoctorCheck};
use muster_core::{
    AgentId, AgentKind, HealthLevel, INBOX_PAGE, NewNotice, Notice, NoticeKind, NoticeNumber,
    ProjectKey, Subscription,
};
use muster_store::{AgentReport, InboxQuery, RequestHash, Store, StoredResponse, WriteContext};
use muster_testkit::mem::{MemClock, MemStore};
use tokio::task::JoinHandle;

use super::Watch;
use crate::config::Config;
use crate::notifier::tests::{Hooked, NoticeFault, UnreadFault};
use crate::{AppState, doctor, notifier};

fn config() -> Config {
    Config::parse(
        r#"
bind = "100.99.23.103:7070"
allowed_peers = ["alans-macbook-pro"]
machine_tokens = "/tmp/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
notifier_batch = "PT0.2S"
"#,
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

fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

struct Fx {
    mem: Arc<MemStore>,
    store: Arc<Hooked>,
    clock: MemClock,
    state: AppState<Hooked>,
    keys: u8,
    notifier: JoinHandle<anyhow::Result<()>>,
    _dir: tempfile::TempDir,
}

impl Drop for Fx {
    fn drop(&mut self) {
        self.notifier.abort();
    }
}

impl Fx {
    fn new() -> Self {
        let start: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
        let clock = MemClock::new(start);
        let mem = Arc::new(MemStore::new(clock.clone()));
        let store = Arc::new(Hooked::new(Arc::clone(&mem)));
        let now = clock.clone();
        let state =
            AppState::new(Arc::clone(&store), config()).with_clock(Arc::new(move || now.now()));
        let dir = tempfile::tempdir().unwrap();
        state.notices().set_cursor_path(dir.path().join("cursor"));
        let notifier = tokio::spawn(notifier::run(state.clone()));
        Self {
            mem,
            store,
            clock,
            state,
            keys: 0,
            notifier,
            _dir: dir,
        }
    }

    fn ctx(&mut self, who: &str) -> WriteContext {
        self.keys += 1;
        WriteContext {
            agent: agent(who),
            idempotency: format!("key-{}", self.keys).parse().unwrap(),
            request_hash: RequestHash([self.keys; 32]),
            now: self.clock.now(),
        }
    }

    /// `muster watch --notice health`, for `project` or every project.
    async fn watch_health(&mut self, who: &str, project: Option<&str>) {
        let project: Option<ProjectKey> = project.map(|p| p.parse().unwrap());
        if let Some(key) = &project {
            let ctx = self.ctx(who);
            let _ = self
                .mem
                .create_project(&ctx, key.clone(), "a project".parse().unwrap(), &rsp)
                .await
                .unwrap();
        }
        let ctx = self.ctx(who);
        let subscription = Subscription {
            agent: agent(who),
            project,
            notices: [NoticeKind::Health].into(),
            expires_at: None,
        };
        let _ = self.mem.subscribe(&ctx, subscription, &rsp).await.unwrap();
    }

    /// Records `who` as a recently seen agent with no push target and `count` unread notices.
    async fn seed_unread_backlog(&self, who: &str, count: usize) -> Vec<Notice> {
        let who_id = agent(who);
        self.mem
            .touch_agent(
                AgentReport {
                    agent: &who_id,
                    kind: AgentKind::Other,
                    model: None,
                    launcher: None,
                    run: None,
                    orchestrator: None,
                },
                self.clock.now(),
            )
            .await
            .unwrap();
        let notices: Vec<NewNotice> = (0..count)
            .map(|i| NewNotice {
                agent: who_id.clone(),
                kind: NoticeKind::Ready,
                task: Some("uwb-1".parse().unwrap()),
                event: None,
                source: format!("backlog-{i}"),
                created_at: self.clock.now(),
                detail: None,
                health: None,
            })
            .collect();
        self.mem.write_notices(notices).await.unwrap()
    }

    async fn checks(&self) -> Vec<CheckResult> {
        doctor::checks(
            &self.state,
            doctor::read_unread(&self.state),
            doctor::Audience::Health,
        )
        .await
    }

    /// Two passes that both found `checks`: enough for any change to be told.
    async fn held(&self, watch: &mut Watch, checks: &[(DoctorCheck, CheckLevel)]) {
        self.pass(watch, checks).await;
        self.pass(watch, checks).await;
    }

    /// A pass a minute later that found `checks`.
    async fn pass(&self, watch: &mut Watch, checks: &[(DoctorCheck, CheckLevel)]) {
        self.clock.advance(SignedDuration::from_secs(60)).unwrap();
        let results: Vec<CheckResult> = checks
            .iter()
            .map(|&(check, level)| CheckResult {
                check: check.into(),
                level,
                detail: format!("found {level:?}"),
            })
            .collect();
        watch.observe(&results, self.clock.now());
        watch.send(&self.state).await;
    }

    async fn inbox(&self, who: &str) -> Vec<Notice> {
        self.mem
            .inbox(&InboxQuery {
                agent: agent(who),
                after: Some(NoticeNumber::NONE),
                limit: NonZeroU32::new(100).unwrap(),
            })
            .await
            .unwrap()
            .notices
    }

    /// Each `health` notice in `who`'s inbox: its check, its new level and the one it left.
    async fn changes(&self, who: &str) -> Vec<(String, HealthLevel, HealthLevel)> {
        self.inbox(who)
            .await
            .into_iter()
            .map(|n| {
                assert_eq!(n.kind, NoticeKind::Health);
                assert_eq!(n.task, None);
                let change = n.health.unwrap();
                (change.check, change.level, change.was)
            })
            .collect()
    }
}

fn lag(level: HealthLevel, was: HealthLevel) -> (String, HealthLevel, HealthLevel) {
    ("notifier_lag".to_owned(), level, was)
}

/// A pass a minute later for each level of `notifier_lag` in turn.
async fn lag_passes(fx: &Fx, watch: &mut Watch, levels: &[CheckLevel]) {
    for &level in levels {
        fx.pass(watch, &[(DoctorCheck::NotifierLag, level)]).await;
    }
}

#[tokio::test]
async fn each_change_of_level_is_told_once_recovery_included() {
    use CheckLevel::{Fail, Ok, Warn};
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    let mut watch = Watch::default();
    lag_passes(&fx, &mut watch, &[Ok, Warn]).await;
    assert_eq!(fx.changes("mac:op").await, [], "one pass is not enough");
    lag_passes(&fx, &mut watch, &[Warn, Warn, Fail, Fail, Ok, Ok, Ok]).await;
    assert_eq!(
        fx.changes("mac:op").await,
        [
            lag(HealthLevel::Warn, HealthLevel::Ok),
            lag(HealthLevel::Fail, HealthLevel::Warn),
            lag(HealthLevel::Ok, HealthLevel::Fail),
        ]
    );
}

/// What `mac:op` is told when `notifier_lag` is found at `levels`, a pass a minute.
async fn told_of(levels: &[CheckLevel]) -> Vec<(String, HealthLevel, HealthLevel)> {
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    lag_passes(&fx, &mut Watch::default(), levels).await;
    fx.changes("mac:op").await
}

#[tokio::test]
async fn a_check_flapping_between_warn_and_ok_is_told_of_the_warn_once() {
    use CheckLevel::{Ok, Warn};
    let warned = [lag(HealthLevel::Warn, HealthLevel::Ok)];
    assert_eq!(told_of(&[Warn, Ok]).await, [], "one warn so far");
    assert_eq!(told_of(&[Warn, Ok, Warn]).await, warned);
    let flapping = [Warn, Ok, Warn, Ok, Warn, Ok, Warn, Ok, Warn, Ok];
    assert_eq!(told_of(&flapping).await, warned);
}

/// It is never `ok`, so it is told of the `warn` both passes reached, then of the `fail`
/// that two of three found, and of nothing more. Each notice's detail is from a pass that
/// found the level it tells of.
#[tokio::test]
async fn a_check_flapping_between_warn_and_fail_is_told_of_each_once() {
    use CheckLevel::{Fail, Warn};
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    let mut watch = Watch::default();
    lag_passes(&fx, &mut watch, &[Warn, Fail]).await;
    assert_eq!(
        fx.changes("mac:op").await,
        [lag(HealthLevel::Warn, HealthLevel::Ok)]
    );
    lag_passes(
        &fx,
        &mut watch,
        &[Warn, Fail, Warn, Fail, Warn, Fail, Warn, Fail],
    )
    .await;
    assert_eq!(
        fx.changes("mac:op").await,
        [
            lag(HealthLevel::Warn, HealthLevel::Ok),
            lag(HealthLevel::Fail, HealthLevel::Warn),
        ]
    );
    let details: Vec<_> = fx
        .inbox("mac:op")
        .await
        .into_iter()
        .map(|n| n.health.unwrap().detail)
        .collect();
    assert_eq!(details, ["found Warn", "found Fail"]);
}

#[tokio::test]
async fn one_pass_that_is_off_tells_no_one() {
    use CheckLevel::{Fail, Ok, Warn};
    // A spike on an `ok` check, the first pass after a start included, and two spikes with
    // two good passes between them.
    assert_eq!(told_of(&[Fail, Ok, Ok]).await, []);
    assert_eq!(told_of(&[Ok, Ok, Warn, Ok, Ok, Fail, Ok, Ok]).await, []);
    // A spike, or a dip, on a check told of as `warn`.
    assert_eq!(
        told_of(&[Warn, Warn, Fail, Warn, Warn, Ok, Warn, Warn]).await,
        [lag(HealthLevel::Warn, HealthLevel::Ok)]
    );
}

/// A better level takes two passes in a row at it or better: a check flapping between
/// `warn` and `ok` after a `fail` has got as far as `warn`.
#[tokio::test]
async fn a_recovery_is_told_once_two_passes_in_a_row_find_it() {
    use CheckLevel::{Fail, Ok, Warn};
    let failed = lag(HealthLevel::Fail, HealthLevel::Ok);
    assert_eq!(
        told_of(&[Fail, Fail, Ok, Fail, Ok, Fail]).await,
        std::slice::from_ref(&failed)
    );
    assert_eq!(
        told_of(&[Fail, Fail, Ok, Ok, Ok]).await,
        [failed.clone(), lag(HealthLevel::Ok, HealthLevel::Fail)]
    );
    assert_eq!(
        told_of(&[Fail, Fail, Warn, Ok, Warn, Ok, Ok]).await,
        [
            failed,
            lag(HealthLevel::Warn, HealthLevel::Fail),
            lag(HealthLevel::Ok, HealthLevel::Warn),
        ]
    );
}

/// A host may not be able to run a check at some pass. That pass counts neither for the
/// level nor against it, and the check isn't forgotten.
#[tokio::test]
async fn a_pass_that_doesnt_run_a_check_leaves_its_passes_as_they_were() {
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    let mut watch = Watch::default();
    lag_passes(&fx, &mut watch, &[CheckLevel::Warn]).await;
    fx.held(&mut watch, &[]).await;
    lag_passes(&fx, &mut watch, &[CheckLevel::Warn]).await;
    assert_eq!(
        fx.changes("mac:op").await,
        [lag(HealthLevel::Warn, HealthLevel::Ok)]
    );
}

#[tokio::test]
async fn a_restart_tells_of_each_check_that_isnt_ok_once() {
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    let checks = [
        (DoctorCheck::NotifierLag, CheckLevel::Warn),
        (DoctorCheck::Reaper, CheckLevel::Ok),
    ];
    let mut before = Watch::default();
    fx.held(&mut before, &checks).await;
    assert_eq!(fx.changes("mac:op").await.len(), 1);
    // `musterd` starts again and remembers no level.
    let mut after = Watch::default();
    fx.held(&mut after, &checks).await;
    fx.held(&mut after, &checks).await;
    assert_eq!(
        fx.changes("mac:op").await,
        [
            lag(HealthLevel::Warn, HealthLevel::Ok),
            lag(HealthLevel::Warn, HealthLevel::Ok),
        ]
    );
    // And one that is flapping is told of again, at the third pass.
    let mut flapping = Watch::default();
    lag_passes(&fx, &mut flapping, &[CheckLevel::Warn, CheckLevel::Ok]).await;
    assert_eq!(fx.changes("mac:op").await.len(), 2);
    lag_passes(&fx, &mut flapping, &[CheckLevel::Warn]).await;
    assert_eq!(fx.changes("mac:op").await.len(), 3);
}

#[tokio::test]
async fn an_agent_with_two_subscriptions_naming_health_is_told_once() {
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    fx.watch_health("mac:op", Some("uwb")).await;
    fx.watch_health("mac:other", Some("web")).await;
    let mut watch = Watch::default();
    fx.held(&mut watch, &[(DoctorCheck::NotifierLag, CheckLevel::Warn)])
        .await;
    assert_eq!(fx.changes("mac:op").await.len(), 1);
    assert_eq!(fx.changes("mac:other").await.len(), 1);
}

/// A change the store refuses is kept and written by a later pass. A write that commits and
/// loses its answer is tried again too, and adds nothing.
#[tokio::test]
async fn a_change_that_cant_be_written_is_written_later_and_once() {
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    fx.store
        .notice_faults
        .lock()
        .unwrap()
        .extend([NoticeFault::Refused, NoticeFault::AnswerLost]);
    let mut watch = Watch::default();
    let warn = [(DoctorCheck::NotifierLag, CheckLevel::Warn)];

    fx.held(&mut watch, &warn).await;
    assert_eq!(fx.changes("mac:op").await, [], "refused");
    assert_eq!(watch.unsent.len(), 1);

    fx.pass(&mut watch, &warn).await;
    assert_eq!(fx.changes("mac:op").await.len(), 1, "written, answer lost");
    assert_eq!(watch.unsent.len(), 1);

    fx.pass(&mut watch, &warn).await;
    assert_eq!(
        fx.changes("mac:op").await,
        [lag(HealthLevel::Warn, HealthLevel::Ok)]
    );
    assert!(watch.unsent.is_empty());
}

/// A check that flaps while nothing can be written is one change to write, not one a
/// minute, and is written once the store answers.
#[tokio::test]
async fn a_check_flapping_while_nothing_can_be_written_keeps_one_change() {
    use CheckLevel::{Ok, Warn};
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    fx.store
        .notice_faults
        .lock()
        .unwrap()
        .extend([NoticeFault::Refused; 5]);
    let mut watch = Watch::default();
    lag_passes(&fx, &mut watch, &[Warn, Ok, Warn, Ok, Warn, Ok, Warn]).await;
    assert_eq!(watch.unsent.len(), 1);
    assert_eq!(fx.changes("mac:op").await, []);
    lag_passes(&fx, &mut watch, &[Ok]).await;
    assert_eq!(
        fx.changes("mac:op").await,
        [lag(HealthLevel::Warn, HealthLevel::Ok)]
    );
}

#[test]
fn past_200_unwritten_changes_the_oldest_are_dropped() {
    let start: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
    let at = |pass: i64| start + SignedDuration::from_mins(pass);
    let mut watch = Watch::default();
    // Two passes at each level in turn: a change every second pass, 210 of them.
    for pass in 0..420 {
        let level = if pass % 4 < 2 {
            CheckLevel::Warn
        } else {
            CheckLevel::Ok
        };
        let result = CheckResult {
            check: DoctorCheck::NotifierLag.into(),
            level,
            detail: String::new(),
        };
        watch.observe(&[result], at(pass));
    }
    assert_eq!(watch.unsent.len(), 200);
    assert_eq!(watch.unsent.front().map(|(_, at)| *at), Some(at(21)));
    assert_eq!(watch.unsent.back().map(|(_, at)| *at), Some(at(419)));
}

#[tokio::test]
async fn a_pass_reads_the_unread_inboxes_once() {
    let fx = Fx::new();
    Watch::default().pass(&fx.state).await;
    let reads = fx
        .store
        .unread_reads
        .load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(reads, 1);
}

/// A pass that found no unread notice says so, and one that couldn't read the inboxes takes
/// the count back rather than leave an old one, or none, looking like it.
#[tokio::test]
async fn a_pass_tells_no_unread_notice_from_inboxes_it_couldnt_read() {
    let fx = Fx::new();
    Watch::default().pass(&fx.state).await;
    let counted = |fx: &Fx| fx.state.metrics().gauges().unread.as_ref().map(Vec::len);
    assert_eq!(counted(&fx), Some(0));
    super::refresh_gauges(&fx.state, &Ok(Err(muster_store::StoreError::Busy))).await;
    assert_eq!(counted(&fx), None);
}

/// The timer keeps one history per check name, so a check listed twice in one pass would
/// count as two passes.
#[tokio::test]
async fn each_check_is_listed_once_in_a_pass() {
    let fx = Fx::new();
    let checks = fx.checks().await;
    let mut names: Vec<_> = checks.iter().map(super::wire_name).collect();
    let listed = names.len();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), listed, "{checks:?}");
}

/// A fresh server runs the notifier's checks, and warns only that no one hears of health;
/// once someone asks to, the passes after tell them of the recovery.
#[tokio::test]
async fn a_fresh_server_runs_the_new_checks() {
    let mut fx = Fx::new();
    let checks = fx.checks().await;
    for (name, level) in [
        (DoctorCheck::NotifierLag, CheckLevel::Ok),
        (DoctorCheck::NotifierLagP99, CheckLevel::Ok),
        (DoctorCheck::NotifierCursor, CheckLevel::Ok),
        (DoctorCheck::UnreadInboxes, CheckLevel::Ok),
        (DoctorCheck::PushFailures, CheckLevel::Ok),
        (DoctorCheck::HealthWatch, CheckLevel::Warn),
    ] {
        let found = checks.iter().find(|c| c.check == name);
        assert_eq!(found.map(|c| c.level), Some(level), "{name:?}: {found:?}");
    }

    let mut watch = Watch::default();
    watch.pass(&fx.state).await;
    watch.pass(&fx.state).await;
    fx.watch_health("mac:op", None).await;
    watch.pass(&fx.state).await;
    watch.pass(&fx.state).await;
    let told = fx.changes("mac:op").await;
    assert!(
        told.contains(&(
            "health_watch".to_owned(),
            HealthLevel::Ok,
            HealthLevel::Warn
        )),
        "{told:?}"
    );
}

/// A sustained Rex outage changes the same check in doctor and on the timer. The
/// command's diagnostic stays out of the notice, which may be pushed to a webhook.
#[tokio::test]
async fn rex_outage_and_recovery_reach_health_subscribers_without_stderr() {
    use std::time::{Duration, Instant};

    use crate::push::Outcome;

    let mut fx = Fx::new();
    fx.watch_health("debian:op", None).await;
    let mac = "mac".parse().unwrap();
    let start = Instant::now().checked_sub(Duration::from_hours(1)).unwrap();
    for minutes in [0, 15, 30, 45, 60] {
        fx.state.metrics().rex().record(
            &mac,
            Outcome::Failed,
            Some("SSH refused"),
            start + Duration::from_mins(minutes),
        );
    }
    let checks = doctor::checks(
        &fx.state,
        doctor::read_unread(&fx.state),
        doctor::Audience::Doctor,
    )
    .await;
    let result = checks
        .iter()
        .find(|c| c.check == DoctorCheck::PushFailures)
        .unwrap();
    assert_eq!(result.level, CheckLevel::Warn);
    assert!(result.detail.contains("SSH refused"));

    let mut watch = Watch::default();
    watch.pass(&fx.state).await;
    watch.pass(&fx.state).await;
    fx.state
        .metrics()
        .rex()
        .record(&mac, Outcome::Ok, None, Instant::now());
    fx.clock.advance(SignedDuration::from_mins(1)).unwrap();
    watch.pass(&fx.state).await;
    watch.pass(&fx.state).await;
    let changes: Vec<_> = fx
        .inbox("debian:op")
        .await
        .into_iter()
        .filter_map(|n| n.health)
        .filter(|h| h.check == "push_failures")
        .collect();
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(changes[0].level, HealthLevel::Warn);
    assert!(changes[0].detail.contains("rex to mac: all 5"));
    assert!(!changes[0].detail.contains("SSH refused"));
    assert_eq!(changes[1].level, HealthLevel::Ok);
}

/// An injected slow `unread_inboxes` read that misses the health timer's budget (or hits
/// the store's transaction deadline) leaves the check unmeasured instead of sending a
/// `fail` notice.
#[tokio::test(start_paused = true)]
async fn a_slow_unread_inboxes_read_produces_no_health_notice() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let mut fx = Fx::new();
    fx.watch_health("mac:human", None).await;
    // Seed a real backlog so a non-timed-out read would produce a `warn` notice: this
    // proves the injected delay actually tripped the timeout rather than returning ok.
    let _ = fx
        .seed_unread_backlog("mac:worker", usize::try_from(INBOX_PAGE).unwrap() + 1)
        .await;
    *fx.store.unread_delay.lock().unwrap() = doctor::HEALTH_UNREAD_TIMEOUT + Duration::from_secs(1);

    let started = tokio::time::Instant::now();
    let mut watch = Watch::default();
    for _ in 0..3 {
        fx.clock.advance(SignedDuration::from_mins(1)).unwrap();
        watch.pass(&fx.state).await;
    }
    assert_eq!(fx.store.unread_reads.load(Ordering::Relaxed), 3);
    assert!(
        started.elapsed() >= doctor::HEALTH_UNREAD_TIMEOUT * 3,
        "timeout must have elapsed on each pass: {:?}",
        started.elapsed()
    );
    let unread_notices: Vec<_> = fx
        .changes("mac:human")
        .await
        .into_iter()
        .filter(|(check, _, _)| check == "unread_inboxes")
        .collect();
    assert_eq!(unread_notices, [], "timeout must not notify");

    // Store-level TransactionTimedOut is treated the same way.
    *fx.store.unread_delay.lock().unwrap() = Duration::ZERO;
    *fx.store.unread_fault.lock().unwrap() = Some(UnreadFault::TimedOut);
    for _ in 0..3 {
        fx.clock.advance(SignedDuration::from_mins(1)).unwrap();
        watch.pass(&fx.state).await;
    }
    assert_eq!(fx.store.unread_reads.load(Ordering::Relaxed), 6);
    let unread_notices: Vec<_> = fx
        .changes("mac:human")
        .await
        .into_iter()
        .filter(|(check, _, _)| check == "unread_inboxes")
        .collect();
    assert_eq!(unread_notices, [], "store deadline timeout must not notify");
}

/// A read slower than `/v1/doctor`'s 1 s budget but within the health timer's 5 s budget
/// still completes on the health timer and detects a real unread backlog, while
/// `muster doctor` reports `warn` rather than `fail`.
#[tokio::test(start_paused = true)]
async fn a_slow_unread_read_within_health_budget_still_detects_a_backlog() {
    use std::time::Duration;

    let mut fx = Fx::new();
    fx.watch_health("mac:human", None).await;
    let _ = fx
        .seed_unread_backlog("mac:worker", usize::try_from(INBOX_PAGE).unwrap() + 1)
        .await;
    *fx.store.unread_delay.lock().unwrap() = Duration::from_millis(1_500);

    // `/v1/doctor` keeps its 1 s budget and warns instead of failing when it expires.
    let doctor_checks = doctor::checks(
        &fx.state,
        doctor::read_unread(&fx.state),
        doctor::Audience::Doctor,
    )
    .await;
    let unread_doctor = doctor_checks
        .iter()
        .find(|c| c.check == DoctorCheck::UnreadInboxes)
        .unwrap();
    assert_eq!(unread_doctor.level, CheckLevel::Warn);
    assert!(
        unread_doctor.detail.contains("not counted"),
        "{}",
        unread_doctor.detail
    );

    // The health timer waits up to 5 s, reads the backlog, and notifies `warn`.
    let mut watch = Watch::default();
    watch.pass(&fx.state).await;
    fx.clock.advance(SignedDuration::from_mins(1)).unwrap();
    watch.pass(&fx.state).await;

    let unread_notices: Vec<_> = fx
        .changes("mac:human")
        .await
        .into_iter()
        .filter(|(check, _, _)| check == "unread_inboxes")
        .collect();
    assert_eq!(
        unread_notices,
        [(
            "unread_inboxes".to_owned(),
            HealthLevel::Warn,
            HealthLevel::Ok
        )]
    );
}

/// A real unread backlog still notifies `warn`, stays `warn` across timed-out passes, and
/// recovers to `ok` once the agent reads its inbox.
#[tokio::test(start_paused = true)]
async fn a_real_unread_backlog_warns_survives_timeouts_and_recovers() {
    let mut fx = Fx::new();
    fx.watch_health("mac:human", None).await;
    let written = fx
        .seed_unread_backlog("mac:worker", usize::try_from(INBOX_PAGE).unwrap() + 1)
        .await;

    let mut watch = Watch::default();
    watch.pass(&fx.state).await;
    fx.clock.advance(SignedDuration::from_mins(1)).unwrap();
    watch.pass(&fx.state).await;

    // Timed-out passes neither fail nor clear the existing `warn`.
    *fx.store.unread_fault.lock().unwrap() = Some(UnreadFault::TimedOut);
    for _ in 0..2 {
        fx.clock.advance(SignedDuration::from_mins(1)).unwrap();
        watch.pass(&fx.state).await;
    }
    let told: Vec<_> = fx
        .changes("mac:human")
        .await
        .into_iter()
        .filter(|(check, _, _)| check == "unread_inboxes")
        .map(|(_, level, _)| level)
        .collect();
    assert_eq!(told, [HealthLevel::Warn], "a timeout is not a recovery");
    *fx.store.unread_fault.lock().unwrap() = None;

    // Once the agent reads its inbox, two measured passes report recovery.
    let last = written.last().unwrap().number;
    let ctx = fx.ctx("mac:worker");
    let _ = fx.mem.mark_inbox_read(&ctx, last, &rsp).await.unwrap();
    for _ in 0..2 {
        fx.clock.advance(SignedDuration::from_mins(1)).unwrap();
        watch.pass(&fx.state).await;
    }

    let unread_notices: Vec<_> = fx
        .changes("mac:human")
        .await
        .into_iter()
        .filter(|(check, _, _)| check == "unread_inboxes")
        .collect();
    assert_eq!(
        unread_notices,
        [
            (
                "unread_inboxes".to_owned(),
                HealthLevel::Warn,
                HealthLevel::Ok
            ),
            (
                "unread_inboxes".to_owned(),
                HealthLevel::Ok,
                HealthLevel::Warn
            ),
        ]
    );
}

/// A non-timeout store error on `unread_inboxes` still notifies `fail`.
#[tokio::test]
async fn a_non_timeout_unread_error_still_fails_in_health() {
    let mut fx = Fx::new();
    fx.watch_health("mac:human", None).await;
    *fx.store.unread_fault.lock().unwrap() = Some(UnreadFault::Unavailable);

    let mut watch = Watch::default();
    watch.pass(&fx.state).await;
    fx.clock.advance(SignedDuration::from_mins(1)).unwrap();
    watch.pass(&fx.state).await;

    let unread_notices: Vec<_> = fx
        .changes("mac:human")
        .await
        .into_iter()
        .filter(|(check, _, _)| check == "unread_inboxes")
        .collect();
    assert_eq!(
        unread_notices,
        [(
            "unread_inboxes".to_owned(),
            HealthLevel::Fail,
            HealthLevel::Ok
        )]
    );
}
