use std::sync::Arc;

use muster_core::{PushTarget, Versionstamp};
use muster_store::telemetry::StoreEvent;
use muster_store::{RequestHash, StoredResponse, WriteContext};
use muster_testkit::mem::{MemClock, MemStore};

use super::*;
use crate::metrics::{Counts, Histogram, Metrics};

fn time() -> Timestamp {
    "2026-12-09T00:00:00Z".parse().unwrap()
}

#[test]
fn durability_is_judged_by_the_existing_database_check() {
    use host::SurrealSync::{EveryCommit, NotEvery, Repeated, Unpinned};

    let db = muster_store::DatabaseStatus {
        surrealdb_version: "4.0.1".to_owned(),
        schema_version: muster_store::schema::latest(),
    };
    for (sync, level, detail) in [
        (None, CheckLevel::Ok, "SurrealDB 4.0.1 answered a read"),
        (Some(EveryCommit), CheckLevel::Ok, "pins sync=every"),
        (
            Some(Unpinned),
            CheckLevel::Warn,
            "no explicit sync=every pin",
        ),
        (
            Some(Repeated),
            CheckLevel::Warn,
            "needs a single sync=every setting",
        ),
        (
            Some(NotEvery),
            CheckLevel::Fail,
            "so a power loss can lose them",
        ),
    ] {
        let result = database_read_check(&db, sync);
        assert_eq!(result.check, DoctorCheck::Database);
        assert_eq!(result.level, level);
        assert!(result.detail.ends_with(detail), "{}", result.detail);
    }
}

fn hour_with(command: &'static str, fast: u64, slow: u64, edge: u64) -> Hour {
    let mut histogram = Histogram::default();
    for _ in 0..fast {
        histogram.record(Duration::from_millis(edge));
    }
    for _ in 0..slow {
        histogram.record(Duration::from_millis(edge) + Duration::from_nanos(1));
    }
    let mut counts = Counts::default();
    counts.timings.insert(Timing::Request(command), histogram);
    Hour {
        counts,
        elapsed: Duration::from_secs(3600),
        since_start: false,
    }
}

#[test]
fn duration_ms_rejects_negative_and_overflowing_durations() {
    assert_eq!(duration_ms(SignedDuration::from_millis(-1)), None);
    assert_eq!(duration_ms(SignedDuration::from_nanos(-1)), None);
    assert_eq!(duration_ms(SignedDuration::MIN), None);
    assert_eq!(duration_ms(SignedDuration::MAX), None);
    assert_eq!(duration_ms(SignedDuration::ZERO), Some(0));
    assert_eq!(duration_ms(READ_LATENCY_P95), Some(50));
    assert_eq!(duration_ms(NOTIFIER_LAG_P95_FAIL), Some(60_000));
}

#[test]
#[should_panic(expected = "doctor threshold is non-negative and fits in u64 ms")]
fn latency_rejects_a_negative_threshold() {
    let hour = hour_with("ready", 100, 0, 50);
    let _ = latency(
        &hour,
        DoctorCheck::ReadLatency,
        ["ready", "show"],
        95,
        SignedDuration::from_millis(-1),
    );
}

#[test]
fn latency_thresholds_use_exact_bucket_counts() {
    for (index, command, edge, warn_fast, ok_fast, total) in [
        (0, "ready", 50, 949, 950, 1_000),
        (1, "show", 100, 98, 99, 100),
        (2, "claim", 100, 94, 95, 100),
        (3, "close", 200, 98, 99, 100),
    ] {
        let slow = latencies(&hour_with(command, warn_fast, total - warn_fast, edge));
        assert_eq!(slow[index].level, CheckLevel::Warn, "{command} at {edge}ms");
        let fast = latencies(&hour_with(command, ok_fast, total - ok_fast, edge));
        assert_eq!(fast[index].level, CheckLevel::Ok, "{command} at {edge}ms");
    }
}

#[test]
fn each_command_needs_100_samples_and_both_appear_in_the_detail() {
    let below_minimum = latencies(&hour_with("ready", 0, 99, 100));
    let judged = latencies(&hour_with("ready", 0, 100, 100));
    for (index, percentile) in [95, 99].into_iter().enumerate() {
        assert_eq!(below_minimum[index].level, CheckLevel::Ok);
        assert!(below_minimum[index].detail.contains(&format!(
            "ready: too few requests to judge p{percentile} (99)"
        )));
        assert_eq!(judged[index].level, CheckLevel::Warn);
        assert!(
            judged[index]
                .detail
                .contains(&format!("ready p{percentile} "))
        );
        assert!(judged[index].detail.contains("(100 requests)"));
        assert!(judged[index].detail.contains(&format!(
            "show: too few requests to judge p{percentile} (0)"
        )));
    }

    let writes = latencies(&hour_with("close", 100, 0, 20));
    for (index, percentile) in [(2, 95), (3, 99)] {
        assert_eq!(writes[index].level, CheckLevel::Ok);
        assert!(writes[index].detail.contains(&format!(
            "claim: too few requests to judge p{percentile} (0)"
        )));
        assert!(
            writes[index]
                .detail
                .contains(&format!("close p{percentile} 20 ms (100 requests)"))
        );
    }
}

#[test]
fn empty_hour_is_ok_with_zero_for_every_command() {
    let hour = hour_with("ready", 0, 0, 50);
    for (result, (commands, percentile)) in latencies(&hour).iter().zip([
        (["ready", "show"], 95),
        (["ready", "show"], 99),
        (["claim", "close"], 95),
        (["claim", "close"], 99),
    ]) {
        assert_eq!(result.level, CheckLevel::Ok);
        for command in commands {
            assert!(result.detail.contains(&format!(
                "{command}: too few requests to judge p{percentile} (0)"
            )));
        }
    }
    assert_eq!(deadline_check(&hour).level, CheckLevel::Ok);
}

#[test]
fn deadline_warns_on_one_call_and_fails_at_ten_across_operations() {
    let mut hour = hour_with("ready", 0, 0, 50);
    hour.counts.counters.insert(Counter::Deadline("claim"), 1);
    assert_eq!(deadline_check(&hour).level, CheckLevel::Warn);
    hour.counts.counters.insert(Counter::Deadline("ready"), 8);
    assert_eq!(deadline_check(&hour).level, CheckLevel::Warn);
    hour.counts.counters.insert(Counter::Deadline("ready"), 9);
    assert_eq!(deadline_check(&hour).level, CheckLevel::Fail);
}

#[test]
fn reaper_age_starts_at_process_start_then_uses_the_completed_pass() {
    let start = time();
    let leases = LeasePolicy::default();
    for (seconds, level) in [
        (0, CheckLevel::Ok),
        (120, CheckLevel::Ok),
        (121, CheckLevel::Warn),
        (300, CheckLevel::Warn),
        (301, CheckLevel::Fail),
    ] {
        let now = start + SignedDuration::from_secs(seconds);
        let result = reaper_check(now, start, None, &leases);
        assert_eq!(result.level, level, "{seconds} s");
        assert!(result.detail.contains("before the first successful pass"));
        let after_reap = reaper_check(
            now + SignedDuration::from_hours(1),
            start,
            Some(start + SignedDuration::from_hours(1)),
            &leases,
        );
        assert_eq!(after_reap.level, level, "last pass {seconds} s ago");
    }
}

#[test]
fn reaper_fails_past_the_configured_warn_before() {
    let start = time();
    let default = LeasePolicy::default();
    let set = |minutes| LeasePolicy {
        warn_before: Some(SignedDuration::from_mins(minutes)),
        ..default
    };
    // Unset, `warn_before` is one renewal interval, whatever that is.
    let unset = LeasePolicy {
        renew_every: SignedDuration::from_mins(3),
        ..default
    };
    for (leases, limit) in [(set(3), 180), (set(8), 480), (unset, 180)] {
        for (seconds, level) in [(limit, CheckLevel::Warn), (limit + 1, CheckLevel::Fail)] {
            let now = start + SignedDuration::from_secs(seconds);
            let result = reaper_check(now, start, Some(start), &leases);
            assert_eq!(result.level, level, "{seconds} s, limit {limit} s");
        }
    }
}

#[tokio::test]
async fn the_reaper_check_is_judged_by_the_servers_own_leases() {
    let config = Config::parse(
        "bind = \"127.0.0.1:7070\"\nallowed_peers = [\"mac\"]\n\
         machine_tokens = \"/unused\"\ndatabase_url = \"ws://127.0.0.1:1\"\n\
         database_user = \"musterd\"\n[leases]\nwarn_before = \"PT3M\"\n",
        std::path::Path::new("/nonexistent/musterd.toml"),
        None,
    )
    .unwrap();
    let now = time();
    let store = Arc::new(MemStore::new(MemClock::new(now)));
    let state = AppState::new(store, config).with_clock(Arc::new(move || now));
    // Past this `warn_before`, and well within the default's 5 minutes.
    state
        .metrics()
        .reaper_succeeded(now - SignedDuration::from_secs(181));
    let results = checks(&state, read_unread(&state), Audience::Doctor).await;
    let reaper = results
        .iter()
        .find(|result| result.check == DoctorCheck::Reaper)
        .unwrap();
    assert_eq!(reaper.level, CheckLevel::Fail, "{}", reaper.detail);
}

#[test]
fn memory_thresholds_are_strict_and_one_failure_dominates_other_processes() {
    for (used, level) in [
        (800, CheckLevel::Ok),
        (801, CheckLevel::Warn),
        (950, CheckLevel::Warn),
        (951, CheckLevel::Fail),
    ] {
        let memory = [
            host::Memory {
                process: "musterd",
                working_set: used,
                limit: Some(1000),
            },
            host::Memory {
                process: "surrealdb",
                working_set: 10,
                limit: Some(1000),
            },
        ];
        assert_eq!(memory_check(&memory).unwrap().level, level);
    }
}

#[test]
fn restart_warning_is_based_on_the_current_process_start_and_automatic_count() {
    let now = time();
    for (count, minutes, level) in [
        (1, 59, CheckLevel::Warn),
        (1, 60, CheckLevel::Warn),
        (1, 61, CheckLevel::Ok),
        (0, 1, CheckLevel::Ok),
    ] {
        let unit = host::UnitRestart {
            unit: "musterd",
            restarts: count,
            started: now - SignedDuration::from_mins(minutes),
        };
        assert_eq!(
            restart_check(&[(unit, Some(false))], now).unwrap().level,
            level
        );
    }
    let own = host::UnitRestart {
        unit: "musterd",
        restarts: 1,
        started: now,
    };
    let surreal = host::UnitRestart {
        unit: "muster-surreal",
        restarts: 2,
        started: now,
    };
    let check = restart_check(&[(own, Some(true)), (surreal, None)], now).unwrap();
    assert!(check.detail.contains("oom-kill"));
    assert!(check.detail.contains("sudo journalctl -u muster-surreal"));
    assert!(restart_check(&[], now).is_none());
}

#[test]
fn backup_ages_warn_after_two_hours_and_fail_after_six() {
    let now = time();
    for (seconds, level) in [
        (7200, CheckLevel::Ok),
        (7201, CheckLevel::Warn),
        (21600, CheckLevel::Warn),
        (21601, CheckLevel::Fail),
    ] {
        let at = Some(now - SignedDuration::from_secs(seconds));
        let backups = host::Backups {
            last_export: at,
            last_pass: at,
            latest_test: Some(host::Restore::Passed),
            compaction: None,
        };
        for result in backup_checks(&backups, now) {
            assert_eq!(result.level, level);
        }
    }
    let failed = host::Backups {
        last_export: Some(now),
        last_pass: Some(now),
        latest_test: Some(host::Restore::Failed),
        compaction: None,
    };
    assert_eq!(backup_checks(&failed, now)[1].level, CheckLevel::Fail);
    assert_eq!(
        backup_checks(&host::Backups::default(), now)[0].level,
        CheckLevel::Fail
    );
}

#[test]
fn disk_thresholds_are_strict() {
    for (percent, level) in [
        (20, CheckLevel::Ok),
        (19, CheckLevel::Warn),
        (5, CheckLevel::Warn),
        (4, CheckLevel::Fail),
    ] {
        assert_eq!(disk_check(percent).level, level);
    }
}

#[test]
fn conflict_rate_warns_only_above_five_percent() {
    let mut hour = hour_with("ready", 0, 0, 50);
    assert_eq!(conflict_check(&hour).level, CheckLevel::Ok);
    hour.counts.counters.insert(Counter::Write, 100);
    hour.counts.counters.insert(Counter::WriteConflict, 5);
    assert_eq!(conflict_check(&hour).level, CheckLevel::Ok);
    hour.counts.counters.insert(Counter::WriteConflict, 6);
    assert_eq!(conflict_check(&hour).level, CheckLevel::Warn);
}

#[test]
fn conflict_rate_divides_by_writes_and_not_by_their_retries() {
    // 1,000 writes, `conflicted` of which conflict once and succeed on the retry. At 51,
    // that is 5.1% of writes but only 4.85% of the 1,051 attempts.
    for (conflicted, level) in [(50, CheckLevel::Ok), (51, CheckLevel::Warn)] {
        let start = std::time::Instant::now();
        let metrics = Metrics::starting_at(start);
        for write in 0..1_000 {
            let conflicts = write < conflicted;
            metrics.store_event(StoreEvent::WriteAttempt {
                conflicted: conflicts,
                first: true,
            });
            if conflicts {
                metrics.store_event(StoreEvent::WriteAttempt {
                    conflicted: false,
                    first: false,
                });
            }
        }
        metrics.sample(start + Duration::from_secs(60));
        let result = conflict_check(&metrics.hour());
        assert_eq!(result.level, level, "{conflicted} conflicts");
        assert!(
            result
                .detail
                .starts_with(&format!("{conflicted} conflicts in 1000 writes ")),
            "{}",
            result.detail
        );
    }
}

/// A configuration whose `backup.env` is in `directory`, with `health` as its `[health]` table.
fn config_in(directory: &std::path::Path, health: &str) -> crate::config::Config {
    let text = format!(
        "bind = \"127.0.0.1:7070\"\nallowed_peers = [\"mac\"]\n\
         machine_tokens = \"/unused\"\ndatabase_url = \"ws://127.0.0.1:8000\"\n\
         database_user = \"musterd\"\n[health]\n{health}\n"
    );
    crate::config::Config::parse(&text, &directory.join("musterd.toml"), None).unwrap()
}

async fn backup_report(config: &crate::config::Config) -> Vec<CheckResult> {
    backup_section(host::backups(config).await, &config.health, time())
}

#[tokio::test]
async fn a_missing_backup_env_is_silent_unless_backups_are_expected() {
    let dir = tempfile::tempdir().unwrap();
    let env = dir.path().join("backup.env");
    for unset in ["", "backups_expected = false"] {
        assert_eq!(backup_report(&config_in(dir.path(), unset)).await, []);
    }
    let expected = config_in(dir.path(), "backups_expected = true");
    let checks = backup_report(&expected).await;
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].check, DoctorCheck::HourlyExport);
    assert_eq!(checks[1].check, DoctorCheck::RestoreTest);
    for result in checks {
        assert_eq!(result.level, CheckLevel::Fail);
        assert!(
            result.detail.starts_with(&format!(
                "backups are expected on this host, but can't read {}: ",
                env.display()
            )),
            "{}",
            result.detail
        );
    }
}

#[tokio::test]
async fn an_unreadable_backup_env_or_export_directory_fails_when_backups_are_expected() {
    let dir = tempfile::tempdir().unwrap();
    let env = dir.path().join("backup.env");
    let expected = config_in(dir.path(), "backups_expected = true");
    // A directory where the file should be: it exists, and no user can read it as a file.
    std::fs::create_dir(&env).unwrap();
    let checks = backup_report(&expected).await;
    assert_eq!(checks.len(), 2);
    assert!(checks[0].detail.contains(&env.display().to_string()));
    assert_eq!(backup_report(&config_in(dir.path(), "")).await, []);

    // A readable backup.env that names a file as the export directory.
    std::fs::remove_dir(&env).unwrap();
    let exports = dir.path().join("exports");
    std::fs::write(&exports, "not a directory").unwrap();
    std::fs::write(&env, format!("MUSTER_EXPORT_DIR={}\n", exports.display())).unwrap();
    let checks = backup_report(&expected).await;
    assert_eq!(checks.len(), 2);
    for result in checks {
        assert_eq!(result.level, CheckLevel::Fail);
        assert!(
            result.detail.contains(&exports.display().to_string()),
            "{}",
            result.detail
        );
    }
    assert_eq!(backup_report(&config_in(dir.path(), "")).await, []);
}

fn p7(content: &str) -> [CheckResult; 2] {
    let receipt = serde_json::from_str(content).map_err(std::io::Error::from);
    p7_checks(
        (std::path::Path::new("/state/p7-receipt.json"), receipt),
        time(),
    )
}

fn copied_and_passed(ago: SignedDuration) -> [CheckResult; 2] {
    let at = time() - ago;
    p7(&format!(
        r#"{{"copy":{{"time":"{at}"}},"drill":{{"time":"{at}","result":"passed","passed_time":"{at}"}}}}"#
    ))
}

#[test]
fn the_p7_copy_warns_after_26_hours_and_the_drill_fails_after_8_days() {
    let second = SignedDuration::from_secs(1);
    let hours = SignedDuration::from_hours;
    for (ago, copy, drill) in [
        (hours(26), CheckLevel::Ok, CheckLevel::Ok),
        (hours(26) + second, CheckLevel::Warn, CheckLevel::Ok),
        (hours(8 * 24), CheckLevel::Warn, CheckLevel::Ok),
        (hours(8 * 24) + second, CheckLevel::Warn, CheckLevel::Fail),
    ] {
        let [copied, drilled] = copied_and_passed(ago);
        assert_eq!(copied.check, DoctorCheck::P7Copy);
        assert_eq!(drilled.check, DoctorCheck::Drill);
        assert_eq!((copied.level, drilled.level), (copy, drill), "{ago}");
    }
}

#[test]
fn only_a_pass_counts_for_the_drill_and_a_missing_section_is_not_ok() {
    let [copied, drilled] = p7("{}");
    assert_eq!(copied.level, CheckLevel::Warn);
    assert_eq!(
        copied.detail,
        "the receipt records no verified external copy"
    );
    assert_eq!(drilled.level, CheckLevel::Fail);
    assert_eq!(drilled.detail, "no decrypt drill has passed");

    // A drill that failed today, with no pass before it.
    let [_, drilled] = p7(r#"{"drill":{"time":"2026-12-09T00:00:00Z","result":"failed"}}"#);
    assert_eq!(drilled.level, CheckLevel::Fail);
    assert_eq!(
        drilled.detail,
        "no decrypt drill has passed; the drill at 2026-12-09T00:00:00Z failed"
    );

    // A skip refreshes nothing: the level follows the last pass, 3 days then 9 days ago.
    for (passed, level) in [
        ("2026-12-06T00:00:00Z", CheckLevel::Ok),
        ("2026-11-30T00:00:00Z", CheckLevel::Fail),
    ] {
        let [_, drilled] = p7(&format!(
            r#"{{"drill":{{"time":"2026-12-09T00:00:00Z","result":"not_verified","passed_time":"{passed}"}}}}"#
        ));
        assert_eq!(drilled.level, level, "{passed}");
        assert!(
            drilled.detail.ends_with("verified nothing"),
            "{}",
            drilled.detail
        );
    }
}

#[test]
fn a_receipt_that_cant_be_read_is_reported_by_both_checks() {
    let [copied, drilled] = p7("not json");
    assert_eq!(copied.level, CheckLevel::Warn);
    assert_eq!(drilled.level, CheckLevel::Fail);
    for result in [copied, drilled] {
        assert!(
            result
                .detail
                .starts_with("can't read the external copy receipt "),
            "{}",
            result.detail
        );
        assert!(
            result.detail.contains("/state/p7-receipt.json"),
            "{}",
            result.detail
        );
    }
}

#[tokio::test]
async fn p7_expectation_only_changes_the_checks_when_the_receipt_is_missing() {
    let home = tempfile::tempdir().unwrap();
    let text = "bind = \"127.0.0.1:7070\"\nallowed_peers = [\"mac\"]\n\
                machine_tokens = \"/unused\"\n\
                database_url = \"ws://127.0.0.1:8000\"\ndatabase_user = \"musterd\"\n";
    let config = |health, home| {
        Config::parse(
            &format!("{text}\n[health]\n{health}"),
            Path::new("musterd.toml"),
            home,
        )
        .unwrap()
    };
    let optional = config("backups_expected = true", Some(home.path()));
    let expected = config("p7_expected = true", Some(home.path()));
    let state = home.path().join(".local/state/musterd");
    let path = state.join("p7-receipt.json");

    assert!(p7_section(&optional, time()).await.is_none());
    let missing = p7_section(&expected, time()).await.unwrap();
    for (result, name) in missing
        .iter()
        .zip([DoctorCheck::P7Copy, DoctorCheck::Drill])
    {
        assert_eq!(result.check, name);
        assert_eq!(result.level, CheckLevel::Fail);
        assert!(result.detail.contains(path.to_str().unwrap()));
        assert!(
            result
                .detail
                .starts_with("an external copy receipt is expected on this host, "),
            "{}",
            result.detail
        );
    }

    std::fs::create_dir_all(&state).unwrap();
    // (copy age, latest drill age, its result, last pass age) in hours. An existing receipt is
    // judged the same whether or not one is expected: a stale copy still only warns.
    for (copy_hours, drill_hours, result, passed_hours, copy, drill) in [
        (0, 0, "passed", 0, CheckLevel::Ok, CheckLevel::Ok),
        (27, 0, "passed", 0, CheckLevel::Warn, CheckLevel::Ok),
        (
            9 * 24,
            9 * 24,
            "passed",
            9 * 24,
            CheckLevel::Warn,
            CheckLevel::Fail,
        ),
        (0, 0, "failed", 24, CheckLevel::Ok, CheckLevel::Fail),
    ] {
        let ago = |hours| time() - SignedDuration::from_hours(hours);
        let (copied, drilled, passed) = (ago(copy_hours), ago(drill_hours), ago(passed_hours));
        std::fs::write(
            &path,
            format!(r#"{{"copy":{{"time":"{copied}"}},"drill":{{"time":"{drilled}","result":"{result}","passed_time":"{passed}"}}}}"#),
        )
        .unwrap();
        let actual = p7_section(&optional, time()).await.unwrap();
        assert_eq!(actual, p7_section(&expected, time()).await.unwrap());
        assert_eq!(actual[0].level, copy);
        assert_eq!(actual[1].level, drill);
    }

    let no_home = config("p7_expected = true", None);
    assert!(
        p7_section(&no_home, time())
            .await
            .unwrap()
            .iter()
            .all(|result| {
                result.level == CheckLevel::Fail && result.detail.contains("no home directory")
            })
    );
}

#[test]
fn a_failed_drill_fails_at_once_and_one_that_verified_nothing_waits_for_the_8_days() {
    // The latest drill a minute ago, after a pass a day ago: well inside the 8 days.
    let drill = |result: &str| {
        let [_, drilled] = p7(&format!(
            r#"{{"drill":{{"time":"2026-12-08T23:59:00Z","result":"{result}","passed_time":"2026-12-08T00:00:00Z"}}}}"#
        ));
        drilled
    };
    assert_eq!(drill("passed").level, CheckLevel::Ok);
    assert_eq!(drill("not_verified").level, CheckLevel::Ok);
    let failed = drill("failed");
    assert_eq!(failed.level, CheckLevel::Fail);
    assert_eq!(
        failed.detail,
        "the last decrypt drill that passed was at 2026-12-08T00:00:00Z; \
         the drill at 2026-12-08T23:59:00Z failed"
    );
}

#[test]
fn the_tailscale_check_runs_only_in_tailscale_mode() {
    let directory = std::path::Path::new("/unused");
    let tailscale = config_in(directory, "");
    assert_eq!(
        tailscale_peers(&tailscale),
        Some(["mac".to_owned()].as_slice())
    );
    for listeners in [
        "peer_check = \"local\"\nbind = \"127.0.0.1:7070\"",
        "peer_check = \"local\"\nsocket = \"/run/musterd/api.sock\"",
        "peer_check = \"token\"\nbind = \"10.8.0.1:7070\"\nallow_plain_http = true",
    ] {
        let text = format!(
            "{listeners}\nmachine_tokens = \"/unused\"\n\
             database_url = \"ws://127.0.0.1:8000\"\ndatabase_user = \"musterd\"\n"
        );
        let config = Config::parse(&text, &directory.join("musterd.toml"), None).unwrap();
        assert_eq!(tailscale_peers(&config), None, "{listeners}");
    }
}

#[test]
fn pending_pushes_warn_when_one_was_given_up_or_a_read_failed() {
    let backlog = |pending, gave_up| Ok(Ok(muster_store::PushBacklog { pending, gave_up }));
    let none = pending_pushes_check(backlog(0, vec![]), 0);
    assert_eq!(none.check, DoctorCheck::PendingPushes);
    assert_eq!(none.level, CheckLevel::Ok);
    assert_eq!(none.detail, "0 pushes owed; none given up in the last 24 h");
    let owed = pending_pushes_check(backlog(1, vec![]), 0);
    assert_eq!(owed.level, CheckLevel::Ok);
    assert_eq!(owed.detail, "1 push owed; none given up in the last 24 h");
    let one = muster_store::GivenUpPushes {
        agent: "mac:w1".parse().unwrap(),
        count: 1,
        latest: "2026-12-13T06:05:59Z".parse().unwrap(),
    };
    let given_up = pending_pushes_check(backlog(3, vec![one]), 0);
    assert_eq!(given_up.level, CheckLevel::Warn);
    assert_eq!(
        given_up.detail,
        "1 push given up in the last 24 h, the latest at 2026-12-13 06:05 UTC; most for mac:w1 (1). \
         By default the notifier gives up after 5 tries or a day. Notices stay in the inbox. \
         3 pushes owed"
    );
    let unread = pending_pushes_check(backlog(2, vec![]), 3);
    assert_eq!(unread.level, CheckLevel::Warn);
    assert_eq!(
        unread.detail,
        "the owed pushes couldn't be read (3 failed reads); 2 pushes owed wait for the next \
         sweep; 0 pushes given up in the last 24 h"
    );
    let failed = pending_pushes_check(
        Ok(Err(muster_store::StoreError::Unavailable("down".into()))),
        0,
    );
    assert_eq!(failed.level, CheckLevel::Fail);
}

#[test]
fn pending_pushes_include_the_latest_even_outside_the_top_three_during_read_failures() {
    let group = |who: &str, count, latest| muster_store::GivenUpPushes {
        agent: who.parse().unwrap(),
        count,
        latest,
    };
    let backlog = muster_store::PushBacklog {
        pending: 2,
        gave_up: vec![
            group("mac:w3", 2, time()),
            group("mac:w4", 1, time() + SignedDuration::from_mins(5)),
            group("mac:w2", 90, time()),
            group("mac:w1", 2, time()),
        ],
    };
    let result = pending_pushes_check(Ok(Ok(backlog)), 3);
    assert_eq!(result.level, CheckLevel::Warn);
    assert_eq!(
        result.detail,
        "the owed pushes couldn't be read (3 failed reads); 2 pushes owed wait for the next \
         sweep; 95 pushes given up in the last 24 h, the latest at 2026-12-09 00:05 UTC; \
         most for mac:w2 (90), mac:w1 (2), mac:w3 (2), and 1 more recipient (1 push)"
    );
}

#[test]
fn pending_pushes_sum_only_the_recipients_beyond_the_first_three() {
    let group = |who: &str, count| muster_store::GivenUpPushes {
        agent: who.parse().unwrap(),
        count,
        latest: time(),
    };
    let mut backlog = muster_store::PushBacklog {
        pending: 0,
        gave_up: vec![group("mac:w1", 8), group("mac:w2", 5), group("mac:w3", 4)],
    };
    assert_eq!(
        given_up_detail(&mut backlog),
        "17 pushes given up in the last 24 h, the latest at 2026-12-09 00:00 UTC; \
         most for mac:w1 (8), mac:w2 (5), mac:w3 (4)"
    );
    backlog
        .gave_up
        .extend([group("mac:w4", 2), group("mac:w5", 1)]);
    assert_eq!(
        given_up_detail(&mut backlog),
        "20 pushes given up in the last 24 h, the latest at 2026-12-09 00:00 UTC; \
         most for mac:w1 (8), mac:w2 (5), mac:w3 (4), and 2 more recipients (3 pushes)"
    );
}

#[test]
fn pending_pushes_use_the_singular_for_one_failed_read_and_one_owed_push() {
    let backlog = muster_store::PushBacklog {
        pending: 1,
        gave_up: vec![],
    };
    let result = pending_pushes_check(Ok(Ok(backlog)), 1);
    assert_eq!(result.level, CheckLevel::Warn);
    assert_eq!(
        result.detail,
        "the owed pushes couldn't be read (1 failed read); 1 push owed waits for the next \
         sweep; 0 pushes given up in the last 24 h"
    );
}

#[test]
fn pending_pushes_name_three_of_many_tied_recipients_by_agent_and_count_the_rest() {
    let mut backlog = muster_store::PushBacklog {
        pending: 0,
        gave_up: (0..100)
            .rev()
            .map(|n| muster_store::GivenUpPushes {
                agent: format!("mac:w{n:02}").parse().unwrap(),
                count: 1,
                latest: time(),
            })
            .collect(),
    };
    assert_eq!(
        given_up_detail(&mut backlog),
        "100 pushes given up in the last 24 h, the latest at 2026-12-09 00:00 UTC; \
         most for mac:w00 (1), mac:w01 (1), mac:w02 (1), and 97 more recipients (97 pushes)"
    );
}

fn hour_of(counts: Counts) -> Hour {
    Hour {
        counts,
        elapsed: Duration::from_secs(3600),
        since_start: false,
    }
}

/// An hour with `n` notices at each of the `(seconds of lag, n)` given.
fn lags(notices: &[(u64, u64)]) -> Hour {
    let mut counts = Counts::default();
    for &(seconds, n) in notices {
        for _ in 0..n {
            counts.lag.record(Duration::from_secs(seconds));
        }
    }
    hour_of(counts)
}

fn lag_levels(notices: &[(u64, u64)]) -> (CheckLevel, CheckLevel) {
    let [p95, p99] = notifier_lag_checks(&lags(notices));
    (p95.level, p99.level)
}

#[test]
fn notifier_lag_p95_is_judged_from_20_notices() {
    let [p95, p99] = notifier_lag_checks(&lags(&[(600, 19)]));
    assert_eq!(p95.check, DoctorCheck::NotifierLag);
    assert_eq!(p99.check, DoctorCheck::NotifierLagP99);
    assert_eq!((p95.level, p99.level), (CheckLevel::Ok, CheckLevel::Ok));
    assert!(
        p95.detail.starts_with("too few notices to judge p95 (19)"),
        "{}",
        p95.detail
    );
    assert_eq!(lag_levels(&[(600, 20)]).0, CheckLevel::Fail);
    // Exactly at each edge is within it; 95% within is enough.
    assert_eq!(lag_levels(&[(15, 19), (600, 1)]).0, CheckLevel::Ok);
    assert_eq!(lag_levels(&[(15, 18), (16, 2)]).0, CheckLevel::Warn);
    assert_eq!(lag_levels(&[(60, 20)]).0, CheckLevel::Warn);
    assert_eq!(lag_levels(&[(60, 18), (61, 2)]).0, CheckLevel::Fail);
}

#[test]
fn notifier_lag_p99_is_judged_from_100_notices() {
    let [_, p99] = notifier_lag_checks(&lags(&[(600, 99)]));
    assert_eq!(p99.level, CheckLevel::Ok);
    assert!(
        p99.detail.starts_with("too few notices to judge p99 (99)"),
        "{}",
        p99.detail
    );
    assert_eq!(lag_levels(&[(600, 100)]).1, CheckLevel::Warn);
    assert_eq!(
        lag_levels(&[(15, 99), (61, 1)]),
        (CheckLevel::Ok, CheckLevel::Ok)
    );
    assert_eq!(
        lag_levels(&[(15, 98), (61, 2)]),
        (CheckLevel::Ok, CheckLevel::Warn)
    );
}

#[test]
fn an_hour_with_no_notices_is_ok() {
    let [p95, p99] = notifier_lag_checks(&lags(&[]));
    assert_eq!((p95.level, p99.level), (CheckLevel::Ok, CheckLevel::Ok));
    assert!(p95.detail.starts_with("too few notices to judge p95 (0)"));
    assert!(p99.detail.starts_with("too few notices to judge p99 (0)"));
}

fn pushes_of(batches: &[(&'static str, &'static str, u64)]) -> CheckResult {
    let mut counts = Counts::default();
    for &(target, result, n) in batches {
        counts.counters.insert(Counter::Push(target, result), n);
    }
    push_failures_check(
        &hour_of(counts),
        &mut RexFailures::default(),
        std::time::Instant::now(),
        Audience::Doctor,
    )
}

#[test]
fn a_webhooks_failures_are_judged_from_10_batches() {
    const HOOK: &str = "webhook:phone";
    assert_eq!(pushes_of(&[(HOOK, "failed", 9)]).level, CheckLevel::Ok);
    let warned = pushes_of(&[(HOOK, "ok", 8), (HOOK, "failed", 1), (HOOK, "paused", 1)]);
    assert_eq!(warned.check, DoctorCheck::PushFailures);
    assert_eq!(warned.level, CheckLevel::Warn);
    assert!(
        warned.detail.starts_with("webhook:phone: 2 of 10 batches"),
        "{}",
        warned.detail
    );
    // 10% isn't over 10%, and a timeout counts as a failure does.
    let tenth = pushes_of(&[(HOOK, "ok", 9), (HOOK, "failed", 1)]);
    assert_eq!(tenth.level, CheckLevel::Ok);
    let slow = pushes_of(&[(HOOK, "ok", 8), (HOOK, "timeout", 2)]);
    assert_eq!(slow.level, CheckLevel::Warn);
    // Each webhook is judged by its own batches.
    let apart = pushes_of(&[(HOOK, "failed", 9), ("webhook:chat", "ok", 100)]);
    assert_eq!(apart.level, CheckLevel::Ok);
}

#[test]
fn the_aggregate_rex_counter_cannot_identify_a_failing_machine() {
    let rex = pushes_of(&[("rex", "failed", 100), ("rex", "timeout", 100)]);
    assert_eq!(rex.level, CheckLevel::Ok);
}

#[test]
fn rex_needs_five_consecutive_failures_on_one_machine_spanning_an_hour() {
    use crate::push::Outcome::{Failed, Filtered, Ok, Timeout};

    let start = std::time::Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let hour = hour_of(Counts::default());
    let check = |rex: &mut RexFailures, seconds| {
        push_failures_check(&hour, rex, at(seconds), Audience::Doctor)
    };
    let mac = "mac".parse().unwrap();
    let pc = "debian".parse().unwrap();
    let mut rex = RexFailures::default();
    for seconds in [0, 900, 1800, 2700] {
        rex.record(&mac, Failed, Some("first"), at(seconds));
    }
    rex.record(&pc, Timeout, None, at(3599));
    rex.record(&mac, Timeout, None, at(3599));
    // Waiting an extra second doesn't turn five close failures into an hour of failures.
    assert_eq!(check(&mut rex, 3600).level, CheckLevel::Ok);
    rex.record(&pc, Ok, None, at(3600));
    rex.record(&mac, Filtered, None, at(3600));
    rex.record(&mac, Failed, Some("SSH refused"), at(3600));
    let warn = check(&mut rex, 3600);
    assert_eq!(warn.check, DoctorCheck::PushFailures);
    assert_eq!(warn.level, CheckLevel::Warn);
    assert_eq!(
        warn.detail,
        "rex to mac: all 6 batches failed over 60 min, latest failure: SSH refused"
    );
    rex.record(&mac, Ok, None, at(3601));
    rex.record(&mac, Failed, Some("again"), at(3602));
    assert_eq!(check(&mut rex, 3602).level, CheckLevel::Ok);
}

#[test]
fn rex_streaks_expire_after_an_idle_hour_and_share_one_check_with_webhooks() {
    use crate::push::Outcome::{Failed, Timeout};

    let start = std::time::Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let mut rex = RexFailures::default();
    let mac = "mac".parse().unwrap();
    for seconds in [0, 1200, 2400, 3600] {
        rex.record(&mac, Failed, Some("earlier"), at(seconds));
    }
    let hour = hour_of(Counts::default());
    let check = |rex: &mut RexFailures, seconds| {
        push_failures_check(&hour, rex, at(seconds), Audience::Doctor)
    };
    assert_eq!(check(&mut rex, 3600).level, CheckLevel::Ok);
    rex.record(&mac, Timeout, None, at(3600));
    let warn = check(&mut rex, 3600);
    assert_eq!(warn.level, CheckLevel::Warn);
    assert!(warn.detail.contains("latest failure: rex-agent timed out"));
    let mut counts = Counts::default();
    counts
        .counters
        .insert(Counter::Push("webhook:phone", "failed"), 10);
    let both = push_failures_check(&hour_of(counts), &mut rex, at(3600), Audience::Doctor);
    assert_eq!(both.level, CheckLevel::Warn);
    assert!(both.detail.contains("webhook:phone: 10 of 10"));
    assert!(both.detail.contains("rex to mac: all 5"));
    assert_eq!(check(&mut rex, 7200).level, CheckLevel::Warn);
    assert_eq!(check(&mut rex, 7201).level, CheckLevel::Ok);
    // A long gap resets the count even without an intervening doctor's visit.
    for seconds in [7300, 7400, 7500, 7600, 11201] {
        rex.record(&mac, Timeout, None, at(seconds));
    }
    assert_eq!(check(&mut rex, 11201).level, CheckLevel::Ok);
}

/// The idle reset in `RexFailures::record` at its boundary: a failure exactly an hour after the
/// one before continues the streak, one a second later starts it again, and its hour with it.
#[test]
fn a_rex_failure_an_hour_after_the_last_continues_the_streak_and_later_restarts_it() {
    use crate::push::Outcome::Failed;

    let start = std::time::Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let hour = hour_of(Counts::default());
    let mac = "mac".parse().unwrap();
    let mut rex = RexFailures::default();
    for seconds in [0, 3600, 3700, 3800, 3900] {
        rex.record(&mac, Failed, Some("refused"), at(seconds));
    }
    let warn = push_failures_check(&hour, &mut rex, at(3900), Audience::Doctor);
    assert_eq!(warn.level, CheckLevel::Warn, "{}", warn.detail);
    assert!(warn.detail.contains("all 5 batches failed over 65 min"));

    let mut rex = RexFailures::default();
    for seconds in [0, 1, 2, 3, 3604, 3605, 3606, 3607, 3608] {
        rex.record(&mac, Failed, Some("refused"), at(seconds));
    }
    // Five failures since the reset, but over seconds: the hour counts from the reset.
    let ok = push_failures_check(&hour, &mut rex, at(3608), Audience::Doctor);
    assert_eq!(ok.level, CheckLevel::Ok, "{}", ok.detail);
}

/// The sleeping Mac the threshold was chosen for: a burst when it falls asleep, and pushes
/// over an hour apart through the night, never warn however many there are. Pushes that
/// keep coming at least hourly for an hour do, by design.
#[test]
fn a_sleeping_macs_burst_and_sparse_night_pushes_never_warn() {
    use crate::push::Outcome::{Failed, Timeout};

    let start = std::time::Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let hour = hour_of(Counts::default());
    let mac: muster_core::Machine = "mac".parse().unwrap();
    let mut rex = RexFailures::default();
    // 20 batches in its first minute asleep, then one every 61 minutes for 8 hours.
    let night = (0..20).map(|n| n * 3).chain((1..=8).map(|n| 60 + n * 3660));
    for seconds in night {
        rex.record(&mac, Timeout, None, at(seconds));
        let check = push_failures_check(&hour, &mut rex, at(seconds), Audience::Doctor);
        assert_eq!(
            check.level,
            CheckLevel::Ok,
            "at {seconds} s: {}",
            check.detail
        );
    }

    let mut rex = RexFailures::default();
    for minutes in [0, 15, 30, 45, 60] {
        rex.record(&mac, Failed, Some("asleep"), at(minutes * 60));
    }
    let awake_work = push_failures_check(&hour, &mut rex, at(3600), Audience::Doctor);
    assert_eq!(awake_work.level, CheckLevel::Warn);
}

#[test]
fn the_cursor_warns_past_30_s_and_fails_past_5_min() {
    for (seconds, level) in [
        (0, CheckLevel::Ok),
        (30, CheckLevel::Ok),
        (31, CheckLevel::Warn),
        (300, CheckLevel::Warn),
        (301, CheckLevel::Fail),
    ] {
        let result = cursor_check(Duration::from_secs(seconds));
        assert_eq!(result.check, DoctorCheck::NotifierCursor);
        assert_eq!(result.level, level, "{seconds} s");
    }
}

#[test]
fn an_idle_servers_cursor_is_ok_and_so_is_its_first_commit_after_an_hour() {
    let metrics = Metrics::new();
    let waited = |now| cursor_check(metrics.commits().behind(now));
    let first = time();
    metrics.store_event(StoreEvent::FeedCommit { sent: first });
    let delivered = Versionstamp::at(first).unwrap().next().unwrap();
    metrics.commits().saved(delivered);

    // An idle hour: the cursor hasn't moved, and nothing waits for it.
    let later = first + SignedDuration::from_hours(1);
    assert_eq!(metrics.commits().behind(later), Duration::ZERO);
    assert_eq!(waited(later).level, CheckLevel::Ok);

    // The first commit after it has waited only since it was sent.
    metrics.store_event(StoreEvent::FeedCommit { sent: later });
    let batching = waited(later + SignedDuration::from_secs(5));
    assert_eq!(batching.level, CheckLevel::Ok, "{}", batching.detail);
    let stuck = waited(later + SignedDuration::from_secs(31));
    assert_eq!(stuck.level, CheckLevel::Warn);
    metrics
        .commits()
        .saved(Versionstamp::at(later).unwrap().next().unwrap());
    assert_eq!(metrics.commits().behind(later), Duration::ZERO);

    // A commit the notifier passed before the store reported it never waits.
    metrics.store_event(StoreEvent::FeedCommit {
        sent: later - SignedDuration::from_secs(1),
    });
    assert_eq!(metrics.commits().behind(later), Duration::ZERO);
}

/// The saved cursor is the first stamp still to read, so a commit whose versionstamp may be
/// that stamp hasn't been passed: it waits until a later cursor is saved.
#[test]
fn a_commit_sent_at_the_saved_cursors_instant_still_waits() {
    let metrics = Metrics::new();
    let sent = time();
    metrics.commits().saved(Versionstamp::at(sent).unwrap());
    metrics.store_event(StoreEvent::FeedCommit { sent });
    let later = sent + SignedDuration::from_secs(40);
    assert_eq!(metrics.commits().behind(later), Duration::from_secs(40));
    metrics
        .commits()
        .saved(Versionstamp::at(sent).unwrap().next().unwrap());
    assert_eq!(metrics.commits().behind(later), Duration::ZERO);
}

fn inbox_of(unread: u64, push: Option<PushTarget>, seen_ago: SignedDuration) -> UnreadInbox {
    UnreadInbox {
        agent: "mac:w1".parse().unwrap(),
        unread,
        push,
        last_seen: time() - seen_ago,
    }
}

#[test]
fn unread_inboxes_warn_only_for_a_live_agent_with_no_push_target() {
    let recently = SignedDuration::from_mins(60);
    let level = |inbox, audience| {
        unread_check(Ok(Ok(Some(vec![inbox]))), time(), audience)
            .unwrap()
            .level
    };
    for audience in [Audience::Doctor, Audience::Health] {
        assert_eq!(
            level(inbox_of(101, None, recently), audience),
            CheckLevel::Warn
        );
        assert_eq!(
            level(inbox_of(100, None, recently), audience),
            CheckLevel::Ok
        );
        assert_eq!(
            level(inbox_of(500, Some(PushTarget::Rex), recently), audience),
            CheckLevel::Ok
        );
        assert_eq!(
            level(inbox_of(500, None, SignedDuration::from_mins(61)), audience),
            CheckLevel::Ok
        );
        // A store without agent records has no check to run.
        assert_eq!(unread_check(Ok(Ok(None)), time(), audience), None);
    }
}

#[tokio::test]
async fn unread_inboxes_timeout_warns_in_doctor_and_is_unmeasured_in_health() {
    let elapsed = tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
        .await
        .unwrap_err();
    let doctor = unread_check(Err(elapsed), time(), Audience::Doctor).unwrap();
    assert_eq!(doctor.check, DoctorCheck::UnreadInboxes);
    assert_eq!(doctor.level, CheckLevel::Warn);
    assert!(
        doctor.detail.contains("not counted") && doctor.detail.contains("no answer within 1 s"),
        "{}",
        doctor.detail
    );
    let elapsed = tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
        .await
        .unwrap_err();
    assert_eq!(unread_check(Err(elapsed), time(), Audience::Health), None);

    let store_timeout = || {
        Ok(Err(muster_store::StoreError::Unavailable(Box::new(
            muster_store::TransactionTimedOut {
                after: muster_store::TRANSACTION_TIMEOUT,
            },
        ))))
    };
    let doctor_store = unread_check(store_timeout(), time(), Audience::Doctor).unwrap();
    assert_eq!(doctor_store.level, CheckLevel::Warn);
    assert!(
        doctor_store.detail.contains("not counted")
            && doctor_store
                .detail
                .contains("no answer from the database within"),
        "{}",
        doctor_store.detail
    );
    assert_eq!(
        unread_check(store_timeout(), time(), Audience::Health),
        None
    );

    // A real non-timeout store error still fails in both audiences.
    for audience in [Audience::Doctor, Audience::Health] {
        let failed = unread_check(
            Ok(Err(muster_store::StoreError::Unavailable(
                "corrupt row".into(),
            ))),
            time(),
            audience,
        )
        .unwrap();
        assert_eq!(failed.level, CheckLevel::Fail);
        assert!(
            failed.detail.contains("could not count the unread inboxes"),
            "{}",
            failed.detail
        );
    }
}

#[test]
fn health_watch_warns_while_no_live_subscription_names_health() {
    let watching = |kind, expires_at| Subscription {
        agent: "mac:op".parse().unwrap(),
        project: None,
        notices: [kind].into(),
        expires_at,
    };
    let level = |subs| health_watch_check(Ok(Ok(subs)), time()).level;
    assert_eq!(level(Vec::new()), CheckLevel::Warn);
    assert_eq!(
        level(vec![watching(NoticeKind::Ready, None)]),
        CheckLevel::Warn
    );
    assert_eq!(
        level(vec![watching(NoticeKind::Health, Some(time()))]),
        CheckLevel::Warn
    );
    assert_eq!(
        level(vec![watching(NoticeKind::Health, None)]),
        CheckLevel::Ok
    );
}

/// A reading of a machine with 8 CPUs at `load`, its other figures calm.
fn reading(load: f64) -> muster_core::MachineReading {
    muster_core::MachineReading {
        cpus: 8,
        load,
        cpu_pressure: None,
        memory_total_mib: 16_384,
        memory_available_mib: 8_192,
        memory_pressure: None,
        memory_level: None,
        swap_total_mib: 0,
        swap_used_mib: 0,
        disk_total_mib: 1_000,
        disk_free_mib: 500,
        gpus: Vec::new(),
    }
}

/// `machine`'s samples a minute apart, the newest `minutes_ago[i]` minutes before `time()`.
fn samples(machine: &str, minutes_ago: &[i64], load: f64) -> Vec<MachineSample> {
    minutes_ago
        .iter()
        .map(|m| MachineSample {
            machine: machine.parse().unwrap(),
            at: time() - SignedDuration::from_mins(*m),
            reading: reading(load),
        })
        .collect()
}

#[tokio::test]
async fn machine_pressure_warns_on_a_sustained_strain_and_names_the_quiet_machines() {
    let run = |samples: Vec<MachineSample>| machine_pressure_check(Ok(Ok(samples)), time());

    let none = run(Vec::new());
    assert_eq!(none.level, CheckLevel::Ok);
    assert_eq!(
        none.detail,
        "no machine reported its load in the last 60 min: muster host report --every 1m runs \
         the reporter"
    );

    // Two calm machines; a third with too few samples; a fourth silent for 20 minutes.
    let mut all = samples("debian", &[0, 1, 2, 3, 4], 2.0);
    all.extend(samples("mac", &[0, 1, 2, 3, 4, 5], 1.0));
    all.extend(samples("mac2", &[0, 1], 1.0));
    all.extend(samples("pc", &[20, 21, 22, 23, 24], 30.0));
    let calm = run(all.clone());
    assert_eq!(calm.level, CheckLevel::Ok, "{}", calm.detail);
    assert_eq!(
        calm.detail,
        "2 machines with no sustained pressure; not judged: mac2 has 2 samples in 10 min; \
         pc silent for 20 min"
    );

    // debian's load over 1.5 per CPU in each of its five samples: pressure.
    let mut hot = samples("debian", &[0, 1, 2, 3, 4], 12.0);
    hot.extend(samples("mac", &[0, 1, 2, 3, 4], 1.0));
    let warn = run(hot);
    assert_eq!(warn.level, CheckLevel::Warn);
    assert_eq!(warn.detail, "debian: cpu strained for 10 min");

    // One calm sample among the hot ones is no longer sustained.
    let mut mixed = samples("debian", &[0, 1, 3, 4], 12.0);
    mixed.extend(samples("debian", &[2], 2.0));
    assert_eq!(run(mixed).level, CheckLevel::Ok);

    let elapsed = tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
        .await
        .unwrap_err();
    let failed = machine_pressure_check(Err(elapsed), time());
    assert_eq!(failed.level, CheckLevel::Fail);
    assert!(
        failed.detail.contains("no answer within 1 s"),
        "{}",
        failed.detail
    );
}

#[tokio::test]
async fn machine_pressure_reads_samples_within_one_hour() {
    let config = Config::parse(
        "bind = \"127.0.0.1:7070\"\nallowed_peers = [\"mac\"]\n\
         machine_tokens = \"/unused\"\ndatabase_url = \"ws://127.0.0.1:1\"\n\
         database_user = \"musterd\"\n",
        std::path::Path::new("/nonexistent/musterd.toml"),
        None,
    )
    .unwrap();
    let now = time();
    let store = Arc::new(MemStore::new(MemClock::new(now)));
    let rsp = |_: &MachineSample| StoredResponse {
        status: 200,
        content_type: "application/json".into(),
        body: Vec::new(),
    };
    for (n, machine, ago) in [
        (0, "edge", SignedDuration::from_hours(1)),
        (
            1,
            "stale",
            SignedDuration::from_hours(1) + SignedDuration::from_secs(1),
        ),
    ] {
        let ctx = WriteContext {
            agent: format!("{machine}:muster-host").parse().unwrap(),
            idempotency: format!("sample-{n}").parse().unwrap(),
            request_hash: RequestHash([1; 32]),
            now: now - ago,
        };
        let _ = store
            .record_machine_sample(&ctx, reading(1.0), &rsp)
            .await
            .unwrap();
    }
    let state = AppState::new(store, config).with_clock(Arc::new(move || now));
    let results = checks(&state, read_unread(&state), Audience::Doctor).await;
    let pressure = results
        .iter()
        .find(|result| result.check == DoctorCheck::MachinePressure)
        .unwrap();
    assert_eq!(pressure.level, CheckLevel::Ok, "{}", pressure.detail);
    assert!(
        pressure.detail.contains("edge silent for 60 min"),
        "{}",
        pressure.detail
    );
    assert!(!pressure.detail.contains("stale"), "{}", pressure.detail);
}

fn waiting(tasks: u32) -> Vec<LiveRun> {
    let run = |n| LiveRun {
        task: format!("uwb-{n}").parse().unwrap(),
        name: "pr".into(),
        version: core::num::NonZeroU32::MIN,
        step: "ci".into(),
        round: 1,
        since: time() - SignedDuration::from_hours(1),
    };
    (1..=tasks).map(run).collect()
}

fn seen(id: &AgentId, ago: SignedDuration) -> Agent {
    Agent {
        id: id.clone(),
        kind: muster_core::AgentKind::Other,
        model: None,
        launcher: None,
        run: None,
        orchestrator: None,
        first_seen: time() - SignedDuration::from_hours(9),
        last_seen: time() - ago,
        retired_at: None,
    }
}

/// Exactly 15 minutes isn't over 15 minutes.
#[test]
fn a_run_waits_too_long_only_past_15_minutes() {
    let limit = SignedDuration::from_mins(15);
    let instant = SignedDuration::from_nanos(1);
    for (waited, late) in [
        (SignedDuration::ZERO, false),
        (limit - instant, false),
        (limit, false),
        (limit + instant, true),
        // The run's step was entered by a clock that was ahead.
        (-limit - instant, false),
    ] {
        assert_eq!(waits_too_long(time() - waited, time()), late, "{waited:#}");
    }
}

/// One reporter seen in the last 15 minutes is enough, whoever the others are.
#[tokio::test]
async fn reporters_warns_when_runs_wait_and_none_of_them_was_seen() {
    let ids: Vec<AgentId> = ["pc:ci-reporter", "mac:ci-reporter"]
        .map(|id| id.parse().unwrap())
        .into();
    let [pc, mac] = [&ids[0], &ids[1]];
    let judge = |waiting, agents| {
        let found = Reporting { waiting, agents };
        reporters_check(Ok(Ok(found)), &ids, time()).unwrap()
    };
    let limit = SignedDuration::from_mins(15);
    let past = limit + SignedDuration::from_secs(1);
    let long = SignedDuration::from_hours(2);
    for (agents, level) in [
        (vec![], CheckLevel::Warn),
        (vec![seen(pc, past)], CheckLevel::Warn),
        (vec![seen(pc, past), seen(mac, long)], CheckLevel::Warn),
        (vec![seen(pc, limit)], CheckLevel::Ok),
        // Whichever of them it is, the first listed or the last.
        (vec![seen(pc, long), seen(mac, limit)], CheckLevel::Ok),
        (vec![seen(pc, limit), seen(mac, long)], CheckLevel::Ok),
        // Its clock is ahead of the server's last reading.
        (vec![seen(pc, -limit)], CheckLevel::Ok),
        (
            vec![seen(&"pc:other".parse().unwrap(), SignedDuration::ZERO)],
            CheckLevel::Warn,
        ),
    ] {
        let found = judge(waiting(1), agents.clone());
        assert_eq!(found.level, level, "{agents:?}");
        assert_eq!(judge(vec![], agents).level, CheckLevel::Ok, "nothing waits");
    }
    let many = judge(waiting(11), vec![seen(mac, long)]);
    let detail = "pc:ci-reporter never seen, or not for 30 days, \
                  mac:ci-reporter last seen 120 min ago; \
                  11 runs have waited over 15 min for checks (up to 10 shown): uwb-1 at ci,";
    assert!(many.detail.starts_with(detail), "{}", many.detail);
    assert!(many.detail.ends_with("uwb-10 at ci"), "{}", many.detail);

    let broken = StoreError::Unavailable("gone".into());
    let failed = reporters_check(Ok(Err(broken)), &ids, time()).unwrap();
    assert_eq!(failed.level, CheckLevel::Fail);
    let elapsed = timeout(Duration::ZERO, core::future::pending::<()>())
        .await
        .unwrap_err();
    let late = reporters_check(Err(elapsed), &ids, time()).unwrap();
    assert_eq!(late.level, CheckLevel::Fail);
    let none = Reporting {
        waiting: waiting(1),
        agents: vec![],
    };
    assert!(
        reporters_check(Ok(Ok(none)), &[], time()).is_none(),
        "no reporter to watch for"
    );
}

#[tokio::test]
async fn compaction_check_is_unlisted_until_receipt_exists_and_warns_when_stale_or_broken() {
    let dir = tempfile::tempdir().unwrap();
    let exports = dir.path().join("exports");
    std::fs::create_dir(&exports).unwrap();
    std::fs::write(
        dir.path().join("backup.env"),
        format!("MUSTER_EXPORT_DIR={}\n", exports.display()),
    )
    .unwrap();
    let config = config_in(dir.path(), "");

    // Without compaction.json, only hourly_export and restore_test are reported.
    let without = backup_report(&config).await;
    assert_eq!(without.len(), 2);
    assert!(without.iter().all(|c| c.check != DoctorCheck::Compaction));

    // Fresh compaction receipt (at the 45-day boundary) is ok and names time, tables, duration.
    let receipt = exports.join("compaction.json");
    let at_edge = time() - COMPACTION_WARN_AGE;
    std::fs::write(
        &receipt,
        format!(r#"{{"time":"{at_edge}","duration_seconds":62.14,"tables":["task","note"]}}"#),
    )
    .unwrap();
    let checks = backup_report(&config).await;
    let fresh = checks
        .iter()
        .find(|c| c.check == DoctorCheck::Compaction)
        .unwrap();
    assert_eq!(fresh.level, CheckLevel::Ok, "{}", fresh.detail);
    assert!(
        fresh.detail.contains(&at_edge.to_string()),
        "{}",
        fresh.detail
    );
    assert!(fresh.detail.contains("task, note"), "{}", fresh.detail);
    assert!(fresh.detail.contains("took 62.1 s"), "{}", fresh.detail);

    // One second past 45 days warns (never fails).
    let stale_at = at_edge - SignedDuration::from_secs(1);
    std::fs::write(
        &receipt,
        format!(r#"{{"time":"{stale_at}","duration_seconds":12.0,"tables":["task","note"]}}"#),
    )
    .unwrap();
    let checks = backup_report(&config).await;
    let stale = checks
        .iter()
        .find(|c| c.check == DoctorCheck::Compaction)
        .unwrap();
    assert_eq!(stale.level, CheckLevel::Warn, "{}", stale.detail);
    assert!(
        stale.detail.contains("over 45 days old"),
        "{}",
        stale.detail
    );

    // Corrupt receipt warns (never fails).
    std::fs::write(&receipt, "{not json").unwrap();
    let checks = backup_report(&config).await;
    let broken = checks
        .iter()
        .find(|c| c.check == DoctorCheck::Compaction)
        .unwrap();
    assert_eq!(broken.level, CheckLevel::Warn, "{}", broken.detail);
    assert!(
        broken.detail.contains("can't read compaction receipt"),
        "{}",
        broken.detail
    );
}

#[tokio::test]
async fn compaction_check_warns_on_failed_or_skipped_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let exports = dir.path().join("exports");
    std::fs::create_dir(&exports).unwrap();
    std::fs::write(
        dir.path().join("backup.env"),
        format!("MUSTER_EXPORT_DIR={}\n", exports.display()),
    )
    .unwrap();
    let config = config_in(dir.path(), "");
    let receipt = exports.join("compaction.json");
    let at_edge = time() - COMPACTION_WARN_AGE;

    // First compaction run failed (no prior success) warns and names the failure.
    let failed_at = time() - SignedDuration::from_hours(1);
    std::fs::write(
        &receipt,
        format!(
            r#"{{"time":null,"last_attempt":{{"time":"{failed_at}","status":"failed","detail":"cannot reach SurrealDB"}}}}"#
        ),
    )
    .unwrap();
    let checks = backup_report(&config).await;
    let first_failed = checks
        .iter()
        .find(|c| c.check == DoctorCheck::Compaction)
        .unwrap();
    assert_eq!(
        first_failed.level,
        CheckLevel::Warn,
        "{}",
        first_failed.detail
    );
    assert!(
        first_failed
            .detail
            .contains("no table compaction has succeeded yet"),
        "{}",
        first_failed.detail
    );
    assert!(
        first_failed.detail.contains(&format!(
            "the attempt at {failed_at} failed: cannot reach SurrealDB"
        )),
        "{}",
        first_failed.detail
    );

    // Prior successful compaction followed by a skipped attempt warns while preserving
    // the last successful timestamp.
    let skipped_at = time() - SignedDuration::from_mins(5);
    std::fs::write(
        &receipt,
        format!(
            r#"{{"time":"{at_edge}","duration_seconds":62.14,"tables":["task","note"],"last_attempt":{{"time":"{skipped_at}","status":"skipped","detail":"hourly export held .backup.lock for 600s"}}}}"#
        ),
    )
    .unwrap();
    let checks = backup_report(&config).await;
    let later_skipped = checks
        .iter()
        .find(|c| c.check == DoctorCheck::Compaction)
        .unwrap();
    assert_eq!(
        later_skipped.level,
        CheckLevel::Warn,
        "{}",
        later_skipped.detail
    );
    assert!(
        later_skipped.detail.contains(&at_edge.to_string()),
        "{}",
        later_skipped.detail
    );
    assert!(
        later_skipped.detail.contains(&format!(
            "the attempt at {skipped_at} was skipped: hourly export held .backup.lock for 600s"
        )),
        "{}",
        later_skipped.detail
    );
}

#[tokio::test]
async fn compaction_check_handles_stopped_attempt_and_redacts_url_userinfo() {
    let dir = tempfile::tempdir().unwrap();
    let exports = dir.path().join("exports");
    std::fs::create_dir(&exports).unwrap();
    std::fs::write(
        dir.path().join("backup.env"),
        format!("MUSTER_EXPORT_DIR={}\n", exports.display()),
    )
    .unwrap();
    let config = config_in(dir.path(), "");
    let receipt = exports.join("compaction.json");

    // First compaction run stopped by signal still shows up and warns.
    let stopped_at = time() - SignedDuration::from_mins(10);
    std::fs::write(
        &receipt,
        format!(
            r#"{{"time":null,"last_attempt":{{"time":"{stopped_at}","status":"stopped","detail":"signal SIGTERM"}}}}"#
        ),
    )
    .unwrap();
    let checks = backup_report(&config).await;
    let stopped = checks
        .iter()
        .find(|c| c.check == DoctorCheck::Compaction)
        .unwrap();
    assert_eq!(stopped.level, CheckLevel::Warn, "{}", stopped.detail);
    assert!(
        stopped
            .detail
            .contains("no table compaction has succeeded yet"),
        "{}",
        stopped.detail
    );
    assert!(
        stopped.detail.contains(&format!(
            "the attempt at {stopped_at} was stopped: signal SIGTERM"
        )),
        "{}",
        stopped.detail
    );

    // Even if compaction.json holds a URL with userinfo (including `/`, `?`, `#`, or `@` in
    // the password), doctor redacts it.
    std::fs::write(
        &receipt,
        format!(
            r#"{{"time":null,"last_attempt":{{"time":"{stopped_at}","status":"failed","detail":"got 'http://musterd:secret-in-url@127.0.0.1:8000', 'http://musterd:p/slash?q#hash-secret@127.0.0.1:8000' and https://u:p@ss-secret@127.0.0.1:8000/sql (ok: http://127.0.0.1:8000)"}}}}"#
        ),
    )
    .unwrap();
    let checks = backup_report(&config).await;
    let redacted = checks
        .iter()
        .find(|c| c.check == DoctorCheck::Compaction)
        .unwrap();
    assert_eq!(redacted.level, CheckLevel::Warn, "{}", redacted.detail);
    for secret in ["secret-in-url", "slash?q#hash-secret", "p@ss-secret"] {
        assert!(
            !redacted.detail.contains(secret),
            "{secret} leaked in {}",
            redacted.detail
        );
    }
    assert!(
        redacted.detail.contains("http://<redacted>@127.0.0.1:8000"),
        "{}",
        redacted.detail
    );
    assert!(
        redacted
            .detail
            .contains("https://<redacted>@127.0.0.1:8000/sql"),
        "{}",
        redacted.detail
    );
    assert!(
        redacted.detail.contains("(ok: http://127.0.0.1:8000)"),
        "{}",
        redacted.detail
    );
}
