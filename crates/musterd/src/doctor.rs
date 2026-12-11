//! `GET /v1/doctor` and the server's health checks (docs/operations.md).

use core::time::Duration;
use std::io;
use std::path::Path;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use jiff::{SignedDuration, Timestamp};
use muster_api::{CheckLevel, CheckResult, DoctorCheck, DoctorReport};
use muster_core::ClockCheck;
use muster_store::Store;

use crate::AppState;
use crate::config::{Config, HealthConfig};
use crate::metrics::{Counter, Hour, Timing};

pub(crate) mod host;
mod receipt;

const MIN_REQUESTS: u64 = 100;
const DEFAULT_WARN_BEFORE: SignedDuration = SignedDuration::from_mins(5);
const BACKUP_WARN_AGE: SignedDuration = SignedDuration::from_hours(2);
const BACKUP_FAIL_AGE: SignedDuration = SignedDuration::from_hours(6);
const P7_COPY_WARN_AGE: SignedDuration = SignedDuration::from_hours(26);
const DRILL_FAIL_AGE: SignedDuration = SignedDuration::from_hours(8 * 24);

/// The authenticated doctor endpoint.
pub fn router<S: Store + 'static>() -> Router<AppState<S>> {
    Router::new().route("/v1/doctor", get(report::<S>))
}

async fn report<S: Store>(State(state): State<AppState<S>>) -> Json<DoctorReport> {
    let now = state.now();
    let hour = state.metrics().hour();
    let (
        db,
        sync,
        definitions,
        claims,
        owed,
        clock,
        backups,
        p7,
        memory,
        restarts,
        linger,
        keys,
        disk,
    ) = tokio::join!(
        tokio::time::timeout(crate::READYZ_TIMEOUT, state.store().status()),
        host::surreal_sync(state.config()),
        Box::pin(state.store().live_schema_drift()),
        Box::pin(
            state
                .store()
                .stale_claims(now - state.config().leases.lease)
        ),
        tokio::time::timeout(
            Duration::from_secs(2),
            state.store().push_backlog(now - GAVE_UP_WINDOW)
        ),
        tokio::time::timeout(Duration::from_secs(1), crate::reaper::read_clock(&state)),
        host::backups(state.config()),
        p7_section(state.config(), now),
        host::memory(state.config()),
        host::restarts(now),
        host::lingering(),
        tailscale_keys(state.config()),
        host::disk_available(),
    );
    let mut checks = Vec::new();
    database_checks(db, sync, definitions, state.vitals(), &mut checks);
    checks.extend(stale_claims_check(claims));
    checks.push(pending_pushes_check(
        owed,
        state.notices().owed_read_failures(),
    ));
    checks.extend(backup_section(backups, &state.config().health, now));
    if let Some(p7) = p7 {
        checks.extend(p7);
    }
    if let Some(percent) = disk {
        checks.push(disk_check(percent));
    }
    if let Some(enabled) = linger {
        checks.push(if enabled {
            check(
                DoctorCheck::Lingering,
                CheckLevel::Ok,
                "systemd user lingering is enabled",
            )
        } else {
            check(
                DoctorCheck::Lingering,
                CheckLevel::Fail,
                "systemd user lingering is disabled",
            )
        });
    }
    checks.push(clock_check(&clock));
    checks.extend(keys.as_deref().map(tailscale_check));
    checks.push(conflict_check(&hour));
    checks.extend(latencies(&hour));
    checks.push(reaper_check(
        now,
        state.started.get().copied().unwrap_or(now),
        state.metrics().reaper_last_success(),
        state.config().leases.reaper_interval,
    ));
    checks.push(deadline_check(&hour));
    checks.extend(memory_check(&memory));
    checks.extend(restart_check(&restarts, now));
    Json(DoctorReport { checks })
}

fn database_checks(
    db: Result<
        muster_store::StoreResult<muster_store::DatabaseStatus>,
        tokio::time::error::Elapsed,
    >,
    sync: Option<host::SurrealSync>,
    definitions: muster_store::StoreResult<Option<Vec<muster_store::schema::SchemaDifference>>>,
    vitals: &crate::Vitals,
    checks: &mut Vec<CheckResult>,
) {
    match db {
        Ok(Ok(db)) => {
            vitals.set_schema_version(db.schema_version);
            checks.push(database_read_check(&db, sync));
            let expected = muster_store::schema::latest();
            checks.push(check(
                DoctorCheck::Schema,
                if db.schema_version == expected {
                    CheckLevel::Ok
                } else {
                    CheckLevel::Fail
                },
                format!(
                    "schema version {}, expected {}",
                    db.schema_version.0, expected.0
                ),
            ));
        }
        Ok(Err(error)) => checks.push(check(
            DoctorCheck::Database,
            CheckLevel::Fail,
            format!("database read failed: {error}"),
        )),
        Err(_) => checks.push(check(
            DoctorCheck::Database,
            CheckLevel::Fail,
            "database did not answer within 500 ms",
        )),
    }
    match definitions {
        Ok(Some(differences)) if differences.is_empty() => checks.push(check(
            DoctorCheck::SchemaDefinitions,
            CheckLevel::Ok,
            "live definitions match the expected schema",
        )),
        Ok(Some(differences)) => checks.push(check(
            DoctorCheck::SchemaDefinitions,
            CheckLevel::Fail,
            differences
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        )),
        Err(error) => checks.push(check(
            DoctorCheck::SchemaDefinitions,
            CheckLevel::Fail,
            format!("could not read schema definitions: {error}"),
        )),
        Ok(None) => {}
    }
}

fn database_read_check(
    db: &muster_store::DatabaseStatus,
    sync: Option<host::SurrealSync>,
) -> CheckResult {
    use host::SurrealSync::{EveryCommit, NotEvery, Repeated, Unpinned};

    // A mode other than `every` breaks N5 now; a missing or repeated pin is still durable.
    let (level, durability) = match sync {
        Some(EveryCommit) => (CheckLevel::Ok, "; running SurrealKV pins sync=every"),
        Some(Unpinned) => (
            CheckLevel::Warn,
            "; running SurrealKV has no explicit sync=every pin",
        ),
        Some(Repeated) => (
            CheckLevel::Warn,
            "; running SurrealKV needs a single sync=every setting",
        ),
        Some(NotEvery) => (
            CheckLevel::Fail,
            "; running SurrealKV syncs commits other than sync=every, so a power loss can lose them",
        ),
        None => (CheckLevel::Ok, ""),
    };
    check(
        DoctorCheck::Database,
        level,
        format!(
            "SurrealDB {} answered a read{durability}",
            db.surrealdb_version
        ),
    )
}

fn clock_check(
    clock: &Result<
        muster_store::StoreResult<(Timestamp, crate::reaper::GuardReading)>,
        tokio::time::error::Elapsed,
    >,
) -> CheckResult {
    match clock {
        Ok(Ok((_, reading))) => match reading.check {
            ClockCheck::Ahead => check(
                DoctorCheck::ClockFeed,
                CheckLevel::Ok,
                "clock is ahead of the change feed",
            ),
            ClockCheck::Behind { by } => {
                let qualifier = if reading.lag_is_lower_bound {
                    "at least "
                } else {
                    ""
                };
                check(
                    DoctorCheck::ClockFeed,
                    CheckLevel::Fail,
                    format!("clock is {qualifier}{by} behind the change feed; writes are refused"),
                )
            }
            _ => check(
                DoctorCheck::ClockFeed,
                CheckLevel::Fail,
                "unknown change-feed clock verdict",
            ),
        },
        _ => check(
            DoctorCheck::ClockFeed,
            CheckLevel::Fail,
            "could not read the clock against the change feed",
        ),
    }
}

/// The nodes whose Tailscale keys the doctor checks: none outside `tailscale` mode.
fn tailscale_peers(config: &Config) -> Option<&[String]> {
    match &config.peer_check {
        crate::config::PeerCheck::Tailscale { allowed_peers, .. } => Some(allowed_peers),
        crate::config::PeerCheck::Local { .. } | crate::config::PeerCheck::Token { .. } => None,
    }
}

async fn tailscale_keys(config: &Config) -> Option<Vec<(String, Timestamp)>> {
    host::tailscale_keys(tailscale_peers(config)?).await
}

fn tailscale_check(keys: &[(String, Timestamp)]) -> CheckResult {
    if keys.is_empty() {
        return check(
            DoctorCheck::TailscaleKeys,
            CheckLevel::Ok,
            "no configured Tailscale node has an expiring key",
        );
    }
    let detail = keys
        .iter()
        .map(|(name, expires)| format!("{name} key expires {expires}"))
        .collect::<Vec<_>>()
        .join("; ");
    check(DoctorCheck::TailscaleKeys, CheckLevel::Warn, detail)
}

fn check(name: DoctorCheck, level: CheckLevel, detail: impl Into<String>) -> CheckResult {
    CheckResult {
        check: name.into(),
        level,
        detail: detail.into(),
    }
}

fn stale_claims_check(
    result: muster_store::StoreResult<Option<Vec<muster_core::TaskId>>>,
) -> Option<CheckResult> {
    let (level, detail) = match result {
        Ok(Some(tasks)) if tasks.is_empty() => (CheckLevel::Ok, "no stale claims".to_owned()),
        Ok(Some(tasks)) => {
            let first = tasks
                .iter()
                .take(10)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            (
                CheckLevel::Warn,
                format!("{} stale claims (up to 10 shown): {first}", tasks.len()),
            )
        }
        Ok(None) => return None,
        Err(error) => (
            CheckLevel::Fail,
            format!("could not read stale claims: {error}"),
        ),
    };
    Some(check(DoctorCheck::StaleClaims, level, detail))
}

/// How far back `pending_pushes` counts the pushes given up.
const GAVE_UP_WINDOW: SignedDuration = SignedDuration::from_hours(24);

/// `pending_pushes`: `warn` when the notifier gave a push up in the last 24 hours, after five
/// tries or a day (docs/notices.md, "Delivery guarantees"), or when this start couldn't read
/// the owed pushes (`unread`, the failed reads since it started), which then wait for the
/// next start; the pushes still owed are in the detail.
fn pending_pushes_check(
    result: Result<
        muster_store::StoreResult<muster_store::PushBacklog>,
        tokio::time::error::Elapsed,
    >,
    unread: u64,
) -> CheckResult {
    let (level, detail) = match result {
        Ok(Ok(backlog)) if unread > 0 => (
            CheckLevel::Warn,
            format!(
                "the owed pushes couldn't be read at this start ({unread} failed reads); \
                 {} owed wait for the next start; {} given up in the last 24 h",
                pushes(backlog.pending),
                pushes(backlog.gave_up)
            ),
        ),
        Ok(Ok(backlog)) if backlog.gave_up == 0 => (
            CheckLevel::Ok,
            format!(
                "{} owed; none given up in the last 24 h",
                pushes(backlog.pending)
            ),
        ),
        Ok(Ok(backlog)) => (
            CheckLevel::Warn,
            format!(
                "{} given up in the last 24 h, after 5 tries or a day; their notices are in \
                 the inbox; {} owed",
                pushes(backlog.gave_up),
                pushes(backlog.pending)
            ),
        ),
        Ok(Err(error)) => (
            CheckLevel::Fail,
            format!("could not read the owed pushes: {error}"),
        ),
        Err(_) => (
            CheckLevel::Fail,
            "could not read the owed pushes: no answer within 2 s".to_owned(),
        ),
    };
    check(DoctorCheck::PendingPushes, level, detail)
}

fn pushes(n: u64) -> String {
    if n == 1 {
        "1 push".to_owned()
    } else {
        format!("{n} pushes")
    }
}

fn conflict_check(hour: &Hour) -> CheckResult {
    let writes = hour
        .counts
        .counters
        .get(&Counter::Write)
        .copied()
        .unwrap_or_default();
    let conflicts = hour
        .counts
        .counters
        .get(&Counter::WriteConflict)
        .copied()
        .unwrap_or_default();
    let level = if u128::from(conflicts) * 100 > u128::from(writes) * 5 {
        CheckLevel::Warn
    } else {
        CheckLevel::Ok
    };
    check(
        DoctorCheck::ConflictRate,
        level,
        format!(
            "{conflicts} conflicts in {writes} writes {}",
            hour.coverage()
        ),
    )
}

fn latencies(hour: &Hour) -> [CheckResult; 4] {
    [
        latency(hour, DoctorCheck::ReadLatency, ["ready", "show"], 95, 50),
        latency(
            hour,
            DoctorCheck::ReadLatencyP99,
            ["ready", "show"],
            99,
            100,
        ),
        latency(hour, DoctorCheck::WriteLatency, ["claim", "close"], 95, 100),
        latency(
            hour,
            DoctorCheck::WriteLatencyP99,
            ["claim", "close"],
            99,
            200,
        ),
    ]
}

fn latency(
    hour: &Hour,
    name: DoctorCheck,
    commands: [&'static str; 2],
    percentile: u8,
    threshold: u64,
) -> CheckResult {
    let mut level = CheckLevel::Ok;
    let details = commands.map(|command| {
        let histogram = hour.counts.timings.get(&Timing::Request(command));
        let n = histogram.map_or(0, |histogram| histogram.count);
        let Some(histogram) = histogram.filter(|_| n >= MIN_REQUESTS) else {
            return format!("{command}: too few requests to judge p{percentile} ({n})");
        };
        if u128::from(histogram.within_ms(threshold)) * 100 < u128::from(n) * u128::from(percentile)
        {
            level = CheckLevel::Warn;
        }
        let estimate = histogram.percentile_ms(percentile);
        format!("{command} p{percentile} {estimate:.0} ms ({n} requests)")
    });
    check(
        name,
        level,
        format!("{} ({})", details.join("; "), hour.coverage()),
    )
}

fn deadline_check(hour: &Hour) -> CheckResult {
    let hits: u64 = hour
        .counts
        .counters
        .iter()
        .filter_map(|(key, count)| matches!(key, Counter::Deadline(_)).then_some(*count))
        .sum();
    let level = match hits {
        0 => CheckLevel::Ok,
        1..=9 => CheckLevel::Warn,
        _ => CheckLevel::Fail,
    };
    check(
        DoctorCheck::StoreDeadline,
        level,
        format!("{hits} store deadline hits {}", hour.coverage()),
    )
}

fn reaper_check(
    now: Timestamp,
    started: Timestamp,
    last: Option<Timestamp>,
    interval: SignedDuration,
) -> CheckResult {
    let age = now
        .duration_since(last.unwrap_or(started))
        .max(SignedDuration::ZERO);
    let level = if age > DEFAULT_WARN_BEFORE {
        CheckLevel::Fail
    } else if age > interval.saturating_mul(4) {
        CheckLevel::Warn
    } else {
        CheckLevel::Ok
    };
    let since = if last.is_some() {
        "last successful pass"
    } else {
        "musterd started, before the first successful pass"
    };
    check(
        DoctorCheck::Reaper,
        level,
        format!("{} s since {since}", age.as_secs()),
    )
}

fn memory_check(memory: &[host::Memory]) -> Option<CheckResult> {
    let mut level = CheckLevel::Ok;
    let detail: Vec<_> = memory
        .iter()
        .filter_map(|sample| {
            let limit = sample.limit?;
            let used = u128::from(sample.working_set) * 100;
            if used > u128::from(limit) * 95 {
                level = CheckLevel::Fail;
            } else if used > u128::from(limit) * 80 && level != CheckLevel::Fail {
                level = CheckLevel::Warn;
            }
            Some(format!(
                "{} uses {} of {limit} bytes",
                sample.process, sample.working_set
            ))
        })
        .collect();
    (!detail.is_empty()).then(|| check(DoctorCheck::Memory, level, detail.join("; ")))
}

fn restart_check(
    units: &[(host::UnitRestart, Option<bool>)],
    now: Timestamp,
) -> Option<CheckResult> {
    let mut level = CheckLevel::Ok;
    let detail: Vec<_> = units
        .iter()
        .map(|(unit, oom)| {
            if !unit.recent(now) {
                return format!("{} did not restart within the last hour", unit.unit);
            }
            level = CheckLevel::Warn;
            let cause = match (oom, unit.unit) {
                (Some(true), _) => " (oom-kill)",
                (None, "muster-surreal") => {
                    " (see sudo journalctl -u muster-surreal for the cause)"
                }
                _ => "",
            };
            format!(
                "{} automatically restarted at {}{cause}",
                unit.unit, unit.started
            )
        })
        .collect();
    (!detail.is_empty()).then(|| check(DoctorCheck::Restarts, level, detail.join("; ")))
}

/// The two backup checks. A host whose backups can't be read has none to report, unless
/// `[health] backups_expected` says it should, and then both fail.
fn backup_section(
    backups: Result<host::Backups, host::BackupsError>,
    health: &HealthConfig,
    now: Timestamp,
) -> Vec<CheckResult> {
    match backups {
        Ok(backups) => backup_checks(&backups, now).into(),
        Err(error) if health.backups_expected => {
            let cause = core::error::Error::source(&error)
                .map(|source| format!(": {source}"))
                .unwrap_or_default();
            let detail = format!("backups are expected on this host, but {error}{cause}");
            [DoctorCheck::HourlyExport, DoctorCheck::RestoreTest]
                .map(|name| check(name, CheckLevel::Fail, detail.as_str()))
                .into()
        }
        Err(_) => Vec::new(),
    }
}

fn backup_checks(backups: &host::Backups, now: Timestamp) -> [CheckResult; 2] {
    let age_check = |check_name, at: Option<Timestamp>, description| {
        at.map_or_else(
            || {
                check(
                    check_name,
                    CheckLevel::Fail,
                    format!("no {description} found"),
                )
            },
            |at| {
                let age = now.duration_since(at);
                let level = if age > BACKUP_FAIL_AGE {
                    CheckLevel::Fail
                } else if age > BACKUP_WARN_AGE {
                    CheckLevel::Warn
                } else {
                    CheckLevel::Ok
                };
                check(check_name, level, format!("{description} was at {at}"))
            },
        )
    };
    let export = age_check(
        DoctorCheck::HourlyExport,
        backups.last_export,
        "hourly export",
    );
    let restore = if backups.latest_test == Some(host::Restore::Failed) {
        let detail = backups.last_pass.map_or_else(
            || "the last export failed its restore test and no passing test was found".to_owned(),
            |last| format!("the last export failed its restore test; the last pass was at {last}"),
        );
        check(DoctorCheck::RestoreTest, CheckLevel::Fail, detail)
    } else {
        age_check(
            DoctorCheck::RestoreTest,
            backups.last_pass,
            "passed restore test",
        )
    };
    [export, restore]
}

async fn p7_section(config: &Config, now: Timestamp) -> Option<[CheckResult; 2]> {
    let missing = if let Some(path) = config.p7_receipt.as_deref() {
        if let Some(receipt) = receipt::read(path).await {
            return Some(p7_checks((path, receipt), now));
        }
        format!("no receipt at {}", path.display())
    } else {
        "musterd has no home directory for the receipt".to_owned()
    };
    config.health.p7_expected.then(|| {
        let detail = format!("a P7 receipt is expected on this host, but {missing}");
        [DoctorCheck::P7Copy, DoctorCheck::Drill]
            .map(|name| check(name, CheckLevel::Fail, detail.as_str()))
    })
}

/// The P7 copy's age and the weekly drill's, from the receipt. The copy only warns, since
/// the Mac may simply be asleep; a drill that failed, or hasn't passed in time, fails.
fn p7_checks(
    (path, receipt): (&Path, io::Result<receipt::Receipt>),
    now: Timestamp,
) -> [CheckResult; 2] {
    let receipt = match receipt {
        Ok(receipt) => receipt,
        Err(error) => {
            let detail = format!("can't read the P7 receipt {}: {error}", path.display());
            return [
                check(DoctorCheck::P7Copy, CheckLevel::Warn, detail.as_str()),
                check(DoctorCheck::Drill, CheckLevel::Fail, detail),
            ];
        }
    };
    let copy = match receipt.copy {
        None => check(
            DoctorCheck::P7Copy,
            CheckLevel::Warn,
            "the receipt records no verified P7 copy",
        ),
        Some(copy) => check(
            DoctorCheck::P7Copy,
            if now.duration_since(copy.time) > P7_COPY_WARN_AGE {
                CheckLevel::Warn
            } else {
                CheckLevel::Ok
            },
            format!("the last verified P7 copy was at {}", copy.time),
        ),
    };
    [copy, drill_check(receipt.drill.as_ref(), now)]
}

fn drill_check(drill: Option<&receipt::Drill>, now: Timestamp) -> CheckResult {
    let passed = drill.and_then(|drill| drill.passed_time);
    // A drill that failed fails the check at once, as a failed restore test does: the newest
    // backup on the P7 can't be restored. One that verified nothing leaves the 8 days running.
    let failed = drill.is_some_and(|drill| drill.result == receipt::DrillResult::Failed);
    let level = match passed {
        Some(at) if !failed && now.duration_since(at) <= DRILL_FAIL_AGE => CheckLevel::Ok,
        _ => CheckLevel::Fail,
    };
    let mut detail = passed.map_or_else(
        || "no decrypt drill has passed".to_owned(),
        |at| format!("the last decrypt drill that passed was at {at}"),
    );
    // The detail names a later drill that didn't pass.
    if let Some(drill) = drill {
        let outcome = match drill.result {
            receipt::DrillResult::Passed => None,
            receipt::DrillResult::Failed => Some("failed"),
            receipt::DrillResult::NotVerified => Some("verified nothing"),
        };
        if let Some(outcome) = outcome {
            detail = format!("{detail}; the drill at {} {outcome}", drill.time);
        }
    }
    check(DoctorCheck::Drill, level, detail)
}

fn disk_check(percent: u64) -> CheckResult {
    let level = match percent {
        0..=4 => CheckLevel::Fail,
        5..=19 => CheckLevel::Warn,
        _ => CheckLevel::Ok,
    };
    check(
        DoctorCheck::DiskFree,
        level,
        format!("{percent}% disk space available"),
    )
}

#[cfg(test)]
mod tests;
