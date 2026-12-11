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
    clock: MemClock,
    state: AppState<MemStore>,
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
        let now = clock.clone();
        let state =
            AppState::new(Arc::clone(&mem), config()).with_clock(Arc::new(move || now.now()));
        let dir = tempfile::tempdir().unwrap();
        state.notices().set_cursor_path(dir.path().join("cursor"));
        let notifier = tokio::spawn(notifier::run(state.clone()));
        Self {
            mem,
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

#[tokio::test]
async fn each_change_of_level_is_told_once_recovery_included() {
    use CheckLevel::{Fail, Ok, Warn};
    let mut fx = Fx::new();
    fx.watch_health("mac:op", None).await;
    let mut watch = Watch::default();
    for level in [Ok, Warn, Warn, Fail, Ok] {
        fx.pass(&mut watch, &[(DoctorCheck::NotifierLag, level)])
            .await;
    }
    assert_eq!(
        fx.changes("mac:op").await,
        [
            lag(HealthLevel::Warn, HealthLevel::Ok),
            lag(HealthLevel::Fail, HealthLevel::Warn),
            lag(HealthLevel::Ok, HealthLevel::Fail),
        ]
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
    fx.pass(&mut before, &checks).await;
    assert_eq!(fx.changes("mac:op").await.len(), 1);
    // `musterd` starts again and remembers no level.
    let mut after = Watch::default();
    fx.pass(&mut after, &checks).await;
    fx.pass(&mut after, &checks).await;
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
    fx.pass(&mut watch, &[(DoctorCheck::NotifierLag, CheckLevel::Warn)])
        .await;
    assert_eq!(fx.changes("mac:op").await.len(), 1);
    assert_eq!(fx.changes("mac:other").await.len(), 1);
}

/// The timer keeps one level per check name, so a check listed twice in one pass would
/// change level twice on every pass and tell its subscribers each time.
#[tokio::test]
async fn each_check_is_listed_once_in_a_pass() {
    let fx = Fx::new();
    let checks = doctor::checks(&fx.state).await;
    let mut names: Vec<_> = checks.iter().filter_map(super::wire_name).collect();
    let listed = names.len();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), listed, "{checks:?}");
}

/// A fresh server runs the notifier's checks, and warns only that no one hears of health;
/// once someone asks to, the next pass tells them of the recovery.
#[tokio::test]
async fn a_fresh_server_runs_the_new_checks() {
    let mut fx = Fx::new();
    let checks = doctor::checks(&fx.state).await;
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
    fx.watch_health("mac:op", None).await;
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
