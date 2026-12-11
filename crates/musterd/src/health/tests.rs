//! The health timer over T0's `MemStore`, with the notifier writing what it sends.

use core::num::NonZeroU32;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use muster_api::{CheckLevel, CheckResult, DoctorCheck};
use muster_core::{
    AgentId, HealthLevel, Notice, NoticeKind, NoticeNumber, ProjectKey, Subscription,
};
use muster_store::{InboxQuery, RequestHash, Store, StoredResponse, WriteContext};
use muster_testkit::mem::{MemClock, MemStore};
use tokio::task::JoinHandle;

use super::Watch;
use crate::config::Config;
use crate::notifier::tests::{Hooked, NoticeFault};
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

    async fn checks(&self) -> Vec<CheckResult> {
        doctor::checks(&self.state, doctor::read_unread(&self.state)).await
    }

    /// Two passes that both found `checks`: enough for a level to hold.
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
                detail: "p95 22 s (120 notices)".to_owned(),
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

/// A check that changes level every pass tells no one, in either direction.
#[tokio::test]
async fn a_level_that_doesnt_hold_for_two_passes_is_not_told() {
    use CheckLevel::{Fail, Ok, Warn};
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    let mut watch = Watch::default();
    lag_passes(&fx, &mut watch, &[Warn, Ok, Warn, Ok, Fail, Ok, Warn, Fail]).await;
    assert_eq!(fx.changes("mac:op").await, []);
    // Told of a warn, it hears nothing of a single pass that was ok, or that failed.
    lag_passes(
        &fx,
        &mut watch,
        &[Warn, Warn, Ok, Warn, Fail, Warn, Ok, Warn],
    )
    .await;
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

/// The timer keeps one level per check name, so a check listed twice in one pass would
/// count its two passes in one.
#[tokio::test]
async fn each_check_is_listed_once_in_a_pass() {
    let fx = Fx::new();
    let checks = fx.checks().await;
    let mut names: Vec<_> = checks.iter().filter_map(super::wire_name).collect();
    let listed = names.len();
    names.sort();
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
