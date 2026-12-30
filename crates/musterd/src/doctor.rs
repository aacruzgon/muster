//! `GET /v1/doctor` and the server's health checks (docs/operations.md), which the health
//! timer ([`crate::health`]) runs too.

use core::time::Duration;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io;
use std::path::Path;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use jiff::{SignedDuration, Timestamp};
use muster_api::{CheckLevel, CheckResult, DoctorCheck, DoctorReport};
use muster_core::doctor::{
    BACKUP_FAIL_AGE, BACKUP_WARN_AGE, COMPACTION_WARN_AGE, DRILL_FAIL_AGE, MACHINES_HEARD_WITHIN,
    MEMORY_FAIL_PERCENT, MEMORY_WARN_PERCENT, NOTIFIER_LAG_P95_FAIL, NOTIFIER_LAG_P95_WARN,
    NOTIFIER_LAG_P99_WARN, P7_COPY_WARN_AGE, READ_LATENCY_P95, READ_LATENCY_P99,
    REPORTERS_SEEN_WITHIN, WRITE_LATENCY_P95, WRITE_LATENCY_P99,
};
use muster_core::{
    Agent, AgentId, ClockCheck, INBOX_PAGE, LeasePolicy, MachineSample, MachineState, NoticeKind,
    ProcedureDef, Subscription, assess_machine, subscribers,
};
use muster_store::{AgentScope, LiveRun, RunFilter, Store, StoreError, StoreResult, UnreadInbox};
use tokio::time::{error::Elapsed, timeout};

use crate::AppState;
use crate::config::{Config, HealthConfig};
use crate::metrics::{Counter, Hour, RexFailures, Timing};

pub(crate) mod host;
mod receipt;

const MIN_REQUESTS: u64 = 100;
/// The notices in the hour below which the notifier's p95 and p99 aren't judged.
const MIN_NOTICES_P95: u64 = 20;
const MIN_NOTICES_P99: u64 = 100;
const CURSOR_WARN_AGE: Duration = Duration::from_secs(30);
const CURSOR_FAIL_AGE: Duration = Duration::from_mins(5);
/// An agent without a push target, seen within this, is expected to read its inbox.
const UNREAD_SEEN_WITHIN: SignedDuration = SignedDuration::from_hours(1);
/// The batches in the hour below which a webhook's failures aren't judged.
const MIN_BATCHES: u64 = 10;
const MIN_REX_FAILURES: u64 = 5;
const MIN_REX_SPAN: Duration = Duration::from_hours(1);
/// The reads run together. Leave room for the round trip inside the CLI's 2.5 s
/// attempt even when every read stalls. The readiness probe keeps its shorter limit.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// Budget for `unread_inboxes` on the background health timer, which runs every 60 s and
/// isn't inside the CLI's 2.5 s attempt. Longer than `SurrealStore`'s 2 s transaction
/// deadline so a slow read on a loaded host can finish (or record its own store deadline
/// hit) instead of being clipped at 1 s.
pub(crate) const HEALTH_UNREAD_TIMEOUT: Duration = Duration::from_secs(5);

/// The authenticated doctor endpoint.
pub fn router<S: Store + 'static>() -> Router<AppState<S>> {
    Router::new().route("/v1/doctor", get(report::<S>))
}

async fn report<S: Store>(State(state): State<AppState<S>>) -> Json<DoctorReport> {
    Json(DoctorReport {
        checks: checks(&state, read_unread(&state), Audience::Doctor).await,
    })
}

type TimedRead<T> = Result<StoreResult<T>, Elapsed>;

fn no_answer(action: &str) -> String {
    format!(
        "could not {action}: no answer within {} s",
        READ_TIMEOUT.as_secs()
    )
}

/// The unread inboxes as one read found them, which `muster_inbox_unread` and
/// `unread_inboxes` both show.
pub(crate) type Unread = TimedRead<Option<Vec<UnreadInbox>>>;

/// Reads the unread inboxes, waiting at most [`READ_TIMEOUT`].
pub(crate) async fn read_unread<S: Store>(state: &AppState<S>) -> Unread {
    read_unread_within(state, READ_TIMEOUT).await
}

/// Reads the unread inboxes, waiting at most `budget`.
pub(crate) async fn read_unread_within<S: Store>(state: &AppState<S>, budget: Duration) -> Unread {
    timeout(budget, state.store().unread_inboxes()).await
}

fn store_timeout(error: &muster_store::StoreError) -> Option<muster_store::TransactionTimedOut> {
    match error {
        muster_store::StoreError::Unavailable(source) => source
            .downcast_ref::<muster_store::TransactionTimedOut>()
            .copied(),
        _ => None,
    }
}

/// Health notices can leave the server by webhook. Keep command output in doctor.
#[derive(Clone, Copy)]
pub(crate) enum Audience {
    Doctor,
    Health,
}

/// Runs the server's checks now: those this host has, in the order they are listed.
/// `unread` is the caller's [`read_unread`], so the health timer reads the inboxes once a
/// pass.
pub(crate) async fn checks<S: Store>(
    state: &AppState<S>,
    unread: impl Future<Output = Unread>,
    audience: Audience,
) -> Vec<CheckResult> {
    let now = state.now();
    let store = state.store();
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
        unread,
        subscriptions,
        machines,
        reporters,
    ) = tokio::join!(
        timeout(crate::READYZ_TIMEOUT, store.status()),
        host::surreal_sync(state.config()),
        timeout(READ_TIMEOUT, Box::pin(store.live_schema_drift())),
        timeout(
            READ_TIMEOUT,
            Box::pin(store.stale_claims(now - state.config().leases.lease))
        ),
        timeout(READ_TIMEOUT, store.push_backlog(now - GAVE_UP_WINDOW)),
        timeout(READ_TIMEOUT, crate::reaper::read_clock_apart(state)),
        host::backups(state.config()),
        p7_section(state.config(), now),
        host::memory(state.config()),
        host::restarts(now),
        host::lingering(),
        tailscale_keys(state.config()),
        host::disk_available(),
        unread,
        timeout(READ_TIMEOUT, store.subscriptions(now)),
        timeout(
            READ_TIMEOUT,
            store.machine_samples(now - MACHINES_HEARD_WITHIN)
        ),
        timeout(
            READ_TIMEOUT,
            Box::pin(read_reporting(store, &state.config().health.reporters, now))
        ),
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
    checks.extend(linger.map(lingering_check));
    checks.push(clock_check(&clock));
    checks.extend(keys.as_deref().map(tailscale_check));
    checks.push(conflict_check(&hour));
    checks.extend(latencies(&hour));
    checks.extend(notifier_lag_checks(&hour));
    checks.push(cursor_check(state.metrics().commits().behind(now)));
    checks.extend(unread_check(unread, now, audience));
    checks.push(reaper_check(
        now,
        state.started.get().copied().unwrap_or(now),
        state.metrics().reaper_last_success(),
        &state.config().leases,
    ));
    checks.push(deadline_check(&hour));
    checks.extend(memory_check(&memory));
    checks.extend(restart_check(&restarts, now));
    checks.push(push_failures_check(
        &hour,
        &mut state.metrics().rex(),
        std::time::Instant::now(),
        audience,
    ));
    checks.push(health_watch_check(subscriptions, now));
    checks.push(machine_pressure_check(machines, now));
    checks.extend(reporters_check(
        reporters,
        &state.config().health.reporters,
        now,
    ));
    checks
}

fn lingering_check(enabled: bool) -> CheckResult {
    let (level, detail) = if enabled {
        (CheckLevel::Ok, "systemd user lingering is enabled")
    } else {
        (CheckLevel::Fail, "systemd user lingering is disabled")
    };
    check(DoctorCheck::Lingering, level, detail)
}

fn database_checks(
    db: TimedRead<muster_store::DatabaseStatus>,
    sync: Option<host::SurrealSync>,
    definitions: TimedRead<Option<Vec<muster_store::schema::SchemaDifference>>>,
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
        Ok(Ok(Some(differences))) if differences.is_empty() => checks.push(check(
            DoctorCheck::SchemaDefinitions,
            CheckLevel::Ok,
            "live definitions match the expected schema",
        )),
        Ok(Ok(Some(differences))) => checks.push(check(
            DoctorCheck::SchemaDefinitions,
            CheckLevel::Fail,
            differences
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        )),
        Ok(Err(error)) => checks.push(check(
            DoctorCheck::SchemaDefinitions,
            CheckLevel::Fail,
            format!("could not read schema definitions: {error}"),
        )),
        Err(_) => checks.push(check(
            DoctorCheck::SchemaDefinitions,
            CheckLevel::Fail,
            no_answer("read schema definitions"),
        )),
        Ok(Ok(None)) => {}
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

fn clock_check(clock: &TimedRead<(Timestamp, crate::reaper::GuardReading)>) -> CheckResult {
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

fn stale_claims_check(result: TimedRead<Option<Vec<muster_core::TaskId>>>) -> Option<CheckResult> {
    let (level, detail) = match result {
        Ok(Ok(Some(tasks))) if tasks.is_empty() => (CheckLevel::Ok, "no stale claims".to_owned()),
        Ok(Ok(Some(tasks))) => {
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
        Ok(Ok(None)) => return None,
        Ok(Err(error)) => (
            CheckLevel::Fail,
            format!("could not read stale claims: {error}"),
        ),
        Err(_) => (CheckLevel::Fail, no_answer("read stale claims")),
    };
    Some(check(DoctorCheck::StaleClaims, level, detail))
}

/// How far back `pending_pushes` counts the pushes given up.
const GAVE_UP_WINDOW: SignedDuration = SignedDuration::from_hours(24);

/// `pending_pushes`: `warn` when the notifier gave a push up in the last 24 hours, after five
/// tries or a day (docs/notices.md, "Delivery guarantees"), or when the notifier couldn't read
/// the owed pushes (`unread`, the failed reads since its last sweep that read them all), which
/// then wait for the next sweep; the pushes still owed are in the detail.
fn pending_pushes_check(result: TimedRead<muster_store::PushBacklog>, unread: u64) -> CheckResult {
    let (level, detail) = match result {
        Ok(Ok(mut backlog)) if unread > 0 => {
            let reads = if unread == 1 { "read" } else { "reads" };
            let wait = if backlog.pending == 1 {
                "waits"
            } else {
                "wait"
            };
            (
                CheckLevel::Warn,
                format!(
                    "the owed pushes couldn't be read ({unread} failed {reads}); \
                     {} owed {wait} for the next sweep; {}",
                    pushes(backlog.pending),
                    given_up_detail(&mut backlog)
                ),
            )
        }
        Ok(Ok(backlog)) if backlog.gave_up.is_empty() => (
            CheckLevel::Ok,
            format!(
                "{} owed; none given up in the last 24 h",
                pushes(backlog.pending)
            ),
        ),
        Ok(Ok(mut backlog)) => (
            CheckLevel::Warn,
            format!(
                "{}. By default the notifier gives up after 5 tries or a day. \
                 Notices stay in the inbox. {} owed",
                given_up_detail(&mut backlog),
                pushes(backlog.pending)
            ),
        ),
        Ok(Err(error)) => (
            CheckLevel::Fail,
            format!("could not read the owed pushes: {error}"),
        ),
        Err(_) => (CheckLevel::Fail, no_answer("read the owed pushes")),
    };
    check(DoctorCheck::PendingPushes, level, detail)
}

fn given_up_detail(backlog: &mut muster_store::PushBacklog) -> String {
    let total = pushes(backlog.gave_up_count());
    let Some(latest) = backlog.gave_up.iter().map(|group| group.latest).max() else {
        return format!("{total} given up in the last 24 h");
    };
    backlog
        .gave_up
        .sort_unstable_by(|a, b| b.count.cmp(&a.count).then_with(|| a.agent.cmp(&b.agent)));
    let (shown, rest) = backlog.gave_up.split_at(backlog.gave_up.len().min(3));
    let mut recipients = shown
        .iter()
        .map(|group| format!("{} ({})", group.agent, group.count))
        .collect::<Vec<_>>();
    if !rest.is_empty() {
        let n = rest.len();
        let noun = if n == 1 { "recipient" } else { "recipients" };
        let missed = pushes(rest.iter().map(|group| group.count).sum());
        recipients.push(format!("and {n} more {noun} ({missed})"));
    }
    format!(
        "{total} given up in the last 24 h, the latest at {} UTC; most for {}",
        latest.strftime("%Y-%m-%d %H:%M"),
        recipients.join(", ")
    )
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

/// Non-negative whole milliseconds of `d`, or `None` when `d` is negative or overflows `u64`.
fn duration_ms(d: SignedDuration) -> Option<u64> {
    if d.is_negative() {
        return None;
    }
    u64::try_from(d.as_millis()).ok()
}

/// [`duration_ms`] of one of the doctor's constant thresholds, none of which comes from config.
fn constant_ms(threshold: SignedDuration) -> u64 {
    duration_ms(threshold).expect("doctor threshold is non-negative and fits in u64 ms")
}

fn latencies(hour: &Hour) -> [CheckResult; 4] {
    [
        latency(
            hour,
            DoctorCheck::ReadLatency,
            ["ready", "show"],
            95,
            READ_LATENCY_P95,
        ),
        latency(
            hour,
            DoctorCheck::ReadLatencyP99,
            ["ready", "show"],
            99,
            READ_LATENCY_P99,
        ),
        latency(
            hour,
            DoctorCheck::WriteLatency,
            ["claim", "close"],
            95,
            WRITE_LATENCY_P95,
        ),
        latency(
            hour,
            DoctorCheck::WriteLatencyP99,
            ["claim", "close"],
            99,
            WRITE_LATENCY_P99,
        ),
    ]
}

fn latency(
    hour: &Hour,
    name: DoctorCheck,
    commands: [&'static str; 2],
    percentile: u8,
    threshold: SignedDuration,
) -> CheckResult {
    let threshold_ms = constant_ms(threshold);
    let mut level = CheckLevel::Ok;
    let details = commands.map(|command| {
        let histogram = hour.counts.timings.get(&Timing::Request(command));
        let n = histogram.map_or(0, |histogram| histogram.count);
        let Some(histogram) = histogram.filter(|_| n >= MIN_REQUESTS) else {
            return format!("{command}: too few requests to judge p{percentile} ({n})");
        };
        if u128::from(histogram.within_ms(threshold_ms)) * 100
            < u128::from(n) * u128::from(percentile)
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

/// `notifier_lag` and `notifier_lag_p99`: the hour's lag from commit to inbox, judged
/// exactly at the buckets' edges. p95 warns over 15 s and fails over 60 s with at least 20
/// notices; p99 warns over 60 s with at least 100.
fn notifier_lag_checks(hour: &Hour) -> [CheckResult; 2] {
    let lag = &hour.counts.lag;
    let n = lag.count;
    // Whether the percentile is within `ms`: that share of the notices were.
    let within = |percentile: u8, ms| {
        u128::from(lag.within_ms(ms)) * 100 >= u128::from(n) * u128::from(percentile)
    };
    let judge = |name, percentile: u8, minimum, level: &dyn Fn() -> CheckLevel| {
        let (level, found) = if n < minimum {
            (
                CheckLevel::Ok,
                format!("too few notices to judge p{percentile} ({n})"),
            )
        } else {
            let seconds = lag.percentile_ms(percentile) / 1_000.0;
            (
                level(),
                format!("p{percentile} {seconds:.0} s ({n} notices)"),
            )
        };
        check(name, level, format!("{found} ({})", hour.coverage()))
    };
    let p95_warn_ms = constant_ms(NOTIFIER_LAG_P95_WARN);
    let p95_fail_ms = constant_ms(NOTIFIER_LAG_P95_FAIL);
    let p99_warn_ms = constant_ms(NOTIFIER_LAG_P99_WARN);
    [
        judge(DoctorCheck::NotifierLag, 95, MIN_NOTICES_P95, &|| {
            if !within(95, p95_fail_ms) {
                CheckLevel::Fail
            } else if !within(95, p95_warn_ms) {
                CheckLevel::Warn
            } else {
                CheckLevel::Ok
            }
        }),
        judge(DoctorCheck::NotifierLagP99, 99, MIN_NOTICES_P99, &|| {
            if within(99, p99_warn_ms) {
                CheckLevel::Ok
            } else {
                CheckLevel::Warn
            }
        }),
    ]
}

/// `notifier_cursor`: how long the oldest commit the saved cursor hasn't passed has waited.
fn cursor_check(behind: Duration) -> CheckResult {
    let level = if behind > CURSOR_FAIL_AGE {
        CheckLevel::Fail
    } else if behind > CURSOR_WARN_AGE {
        CheckLevel::Warn
    } else {
        CheckLevel::Ok
    };
    let detail = if behind.is_zero() {
        "no commit is waiting for the saved cursor".to_owned()
    } else {
        format!(
            "the oldest commit the saved cursor hasn't passed has waited {} s",
            behind.as_secs()
        )
    };
    check(DoctorCheck::NotifierCursor, level, detail)
}

/// `unread_inboxes`: `warn` when an agent with no push target, seen in the last hour, has
/// more unread notices than one `muster inbox` answer holds. An agent with a push target is
/// told by push and may never read its inbox. Not run on a store without agent records.
///
/// A timed-out count on a busy host isn't the failure this check exists to catch: `muster
/// doctor` warns that the inboxes weren't counted in time (exiting 0), and the health timer
/// leaves the check out of that pass so its remembered level and recent passes stay unchanged
/// instead of flapping into an urgent `fail` notice.
fn unread_check(result: Unread, now: Timestamp, audience: Audience) -> Option<CheckResult> {
    // More unread than this is more than one `muster inbox` answer holds.
    let most = u64::from(INBOX_PAGE);
    let (level, detail) = match result {
        Ok(Ok(Some(inboxes))) => {
            let mut deep: Vec<_> = inboxes
                .into_iter()
                .filter(|i| {
                    i.push.is_none()
                        && i.unread > most
                        && now.duration_since(i.last_seen) <= UNREAD_SEEN_WITHIN
                })
                .collect();
            deep.sort_by(|a, b| b.unread.cmp(&a.unread).then_with(|| a.agent.cmp(&b.agent)));
            if deep.is_empty() {
                (
                    CheckLevel::Ok,
                    format!(
                        "no agent without a push target, seen in the last hour, has over \
                         {most} unread notices"
                    ),
                )
            } else {
                let first = deep
                    .iter()
                    .take(10)
                    .map(|i| format!("{} ({})", i.agent, i.unread))
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    CheckLevel::Warn,
                    format!(
                        "{} with no push target and over {most} unread notices \
                         (up to 10 shown): {first}",
                        if deep.len() == 1 {
                            "1 agent".to_owned()
                        } else {
                            format!("{} agents", deep.len())
                        }
                    ),
                )
            }
        }
        Ok(Ok(None)) => return None,
        Ok(Err(error)) => {
            if let Some(timed_out) = store_timeout(&error) {
                match audience {
                    Audience::Health => return None,
                    Audience::Doctor => (
                        CheckLevel::Warn,
                        format!("unread inboxes were not counted: {timed_out}"),
                    ),
                }
            } else {
                (
                    CheckLevel::Fail,
                    format!("could not count the unread inboxes: {error}"),
                )
            }
        }
        Err(_) => match audience {
            Audience::Health => return None,
            Audience::Doctor => (
                CheckLevel::Warn,
                format!(
                    "unread inboxes were not counted: no answer within {} s",
                    READ_TIMEOUT.as_secs()
                ),
            ),
        },
    };
    Some(check(DoctorCheck::UnreadInboxes, level, detail))
}

/// One level for both adapters so the health timer observes the check once per pass.
fn push_failures_check(
    hour: &Hour,
    rex: &mut RexFailures,
    now: std::time::Instant,
    audience: Audience,
) -> CheckResult {
    let mut failing = Vec::new();
    if let Some(webhooks) = failing_webhooks(hour) {
        failing.push(format!("{webhooks} ({})", hour.coverage()));
    }
    for (machine, streak) in rex.active(now) {
        if streak.attempts < MIN_REX_FAILURES || streak.span() < MIN_REX_SPAN {
            continue;
        }
        let why = match audience {
            Audience::Doctor => format!("latest failure: {}", streak.reason),
            Audience::Health => "run muster doctor for the latest reason".to_owned(),
        };
        failing.push(format!(
            "rex to {machine}: all {} batches failed over {} min, {why}",
            streak.attempts,
            streak.span().as_secs() / 60,
        ));
    }
    if failing.is_empty() {
        check(
            DoctorCheck::PushFailures,
            CheckLevel::Ok,
            format!(
                "no webhook with 10 or more batches missed over 10% of them ({}); \
                 no sustained rex failures",
                hour.coverage()
            ),
        )
    } else {
        check(
            DoctorCheck::PushFailures,
            CheckLevel::Warn,
            failing.join("; "),
        )
    }
}

/// Webhooks with at least 10 batches and over 10% failed, timed out or paused.
fn failing_webhooks(hour: &Hour) -> Option<String> {
    // Each webhook's batches that didn't arrive, of all its batches.
    let mut webhooks: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
    for (key, count) in &hour.counts.counters {
        let Counter::Push(target, result) = *key else {
            continue;
        };
        if !target.starts_with("webhook:") {
            continue;
        }
        let (missed, all) = webhooks.entry(target).or_default();
        *all += count;
        if matches!(result, "failed" | "timeout" | "paused") {
            *missed += count;
        }
    }
    let failing: Vec<_> = webhooks
        .iter()
        .filter(|(_, (missed, all))| {
            *all >= MIN_BATCHES && u128::from(*missed) * 10 > u128::from(*all)
        })
        .map(|(target, (missed, all))| {
            format!("{target}: {missed} of {all} batches failed, timed out or were paused")
        })
        .collect();
    (!failing.is_empty()).then(|| failing.join("; "))
}

/// `health_watch`: `warn` when no live subscription names `health`, so a change of level
/// would tell no one.
fn health_watch_check(result: TimedRead<Vec<Subscription>>, now: Timestamp) -> CheckResult {
    let (level, detail) = match result {
        Ok(Ok(subscriptions)) => {
            match subscribers(&subscriptions, None, NoticeKind::Health, now).len() {
                0 => (
                    CheckLevel::Warn,
                    "no subscription names health, so a change of level tells no one: \
                     run muster watch --notice health"
                        .to_owned(),
                ),
                1 => (CheckLevel::Ok, "1 agent hears of health".to_owned()),
                n => (CheckLevel::Ok, format!("{n} agents hear of health")),
            }
        }
        Ok(Err(error)) => (
            CheckLevel::Fail,
            format!("could not read the subscriptions: {error}"),
        ),
        Err(_) => (CheckLevel::Fail, no_answer("read the subscriptions")),
    };
    check(DoctorCheck::HealthWatch, level, detail)
}

/// `machine_pressure`: `warn` while a machine's samples show a strain for the last 10 minutes
/// ([`assess_machine`]); `ok` otherwise, naming the machines too quiet to judge.
pub(crate) fn machine_pressure_check(
    result: TimedRead<Vec<MachineSample>>,
    now: Timestamp,
) -> CheckResult {
    let samples = match result {
        Ok(Ok(samples)) => samples,
        Ok(Err(error)) => {
            return check(
                DoctorCheck::MachinePressure,
                CheckLevel::Fail,
                format!("could not read the machines' samples: {error}"),
            );
        }
        Err(_) => {
            return check(
                DoctorCheck::MachinePressure,
                CheckLevel::Fail,
                no_answer("read the machines' samples"),
            );
        }
    };
    let mut by_machine: BTreeMap<String, Vec<MachineSample>> = BTreeMap::new();
    for sample in samples {
        by_machine
            .entry(sample.machine.to_string())
            .or_default()
            .push(sample);
    }
    if by_machine.is_empty() {
        return check(
            DoctorCheck::MachinePressure,
            CheckLevel::Ok,
            format!(
                "no machine reported its load in the last {} min: muster host report --every \
                 {:#} runs the reporter",
                MACHINES_HEARD_WITHIN.as_mins(),
                MachineSample::EVERY,
            ),
        );
    }
    let sustained_mins = MachineState::SUSTAINED.as_mins();
    let mut pressed = Vec::new();
    let mut quiet = Vec::new();
    let mut calm = 0_usize;
    for (machine, samples) in &by_machine {
        match assess_machine(samples, now) {
            MachineState::Pressed(strains) => {
                let named: Vec<&str> = strains.iter().map(|s| s.as_str()).collect();
                pressed.push(format!("{machine}: {} strained", named.join(", ")));
            }
            MachineState::Silent { last: Some(last) } => quiet.push(format!(
                "{machine} silent for {} min",
                now.duration_since(last).as_mins()
            )),
            MachineState::TooFew { samples } => {
                quiet.push(format!(
                    "{machine} has {samples} samples in {sustained_mins} min"
                ));
            }
            // Calm: no sample has no last, and a state a newer core adds isn't pressure.
            _ => calm += 1,
        }
    }
    if !pressed.is_empty() {
        let pressed = format!("{} for {sustained_mins} min", pressed.join("; "));
        let detail: Vec<String> = core::iter::once(pressed).chain(quiet).collect();
        return check(
            DoctorCheck::MachinePressure,
            CheckLevel::Warn,
            detail.join("; "),
        );
    }
    let calm = match calm {
        0 => None,
        1 => Some("1 machine with no sustained pressure".to_owned()),
        n => Some(format!("{n} machines with no sustained pressure")),
    };
    let quiet = (!quiet.is_empty()).then(|| format!("not judged: {}", quiet.join("; ")));
    let detail: Vec<String> = calm.into_iter().chain(quiet).collect();
    check(
        DoctorCheck::MachinePressure,
        CheckLevel::Ok,
        detail.join("; "),
    )
}

/// What `reporters` is judged by.
#[derive(Debug, Default)]
struct Reporting {
    /// The runs that have waited over [`REPORTERS_SEEN_WITHIN`] at a step that names `checks`,
    /// the longest first.
    waiting: Vec<LiveRun>,
    /// The agents not retired. Read only when a run waits.
    agents: Vec<Agent>,
}

/// Reads what [`reporters_check`] needs: nothing with no reporter to watch for.
async fn read_reporting<S: Store>(
    store: &S,
    reporters: &[AgentId],
    now: Timestamp,
) -> StoreResult<Reporting> {
    let mut found = Reporting::default();
    if reporters.is_empty() {
        return Ok(found);
    }
    // A run names its step, and the definition it pinned says whether that names checks. Few
    // definitions are in use at once, so each is read once.
    let mut naming = BTreeMap::new();
    for run in store.list_runs(&RunFilter::default()).await? {
        if !waits_too_long(run.since, now) {
            continue;
        }
        let pinned = (run.task.project.clone(), run.name.clone(), run.version);
        let steps = match naming.entry(pinned) {
            Entry::Occupied(read) => read.into_mut(),
            Entry::Vacant(unread) => {
                let (project, name, version) = unread.key();
                let steps = match store.get_procedure(project, name, Some(*version)).await {
                    Ok(found) => names_checks(found.definition),
                    Err(StoreError::NotFound(_)) => Vec::new(),
                    Err(error) => return Err(error),
                };
                unread.insert(steps)
            }
        };
        if steps.contains(&run.step) {
            found.waiting.push(run);
        }
    }
    if !found.waiting.is_empty() {
        found.agents = store.agents(AgentScope::NotRetired).await?;
    }
    Ok(found)
}

/// Whether a run at its step since `since` has waited over [`REPORTERS_SEEN_WITHIN`].
fn waits_too_long(since: Timestamp, now: Timestamp) -> bool {
    now.duration_since(since) > REPORTERS_SEEN_WITHIN
}

/// The steps of a definition that name the checks they wait for.
fn names_checks(definition: ProcedureDef) -> Vec<String> {
    let steps = definition.step.into_iter();
    steps
        .filter(|step| step.checks.is_some())
        .map(|step| step.name)
        .collect()
}

/// `reporters`: `warn` when a run has waited over 15 minutes at a step that names `checks` and
/// none of `[health] reporters` was seen in that time (docs/ci-events.md, "When it goes
/// wrong"). Quiet while no run waits, so a reporter on a machine that sleeps warns nobody. Not
/// listed with no reporter to watch for.
fn reporters_check(
    result: TimedRead<Reporting>,
    reporters: &[AgentId],
    now: Timestamp,
) -> Option<CheckResult> {
    if reporters.is_empty() {
        return None;
    }
    let mins = REPORTERS_SEEN_WITHIN.as_mins();
    let (level, detail) = match result {
        Ok(Ok(found)) if found.waiting.is_empty() => (
            CheckLevel::Ok,
            format!("no run has waited over {mins} min at a step that names checks"),
        ),
        Ok(Ok(Reporting { waiting, agents })) => {
            let mut seen = false;
            let named: Vec<String> = reporters
                .iter()
                .map(|id| match agents.iter().find(|agent| agent.id == *id) {
                    Some(agent) => {
                        let ago = now.duration_since(agent.last_seen);
                        seen |= ago <= REPORTERS_SEEN_WITHIN;
                        format!("{id} last seen {} min ago", ago.as_mins().max(0))
                    }
                    None => format!("{id} never seen, or not for 30 days"),
                })
                .collect();
            let first: Vec<String> = waiting
                .iter()
                .take(10)
                .map(|run| format!("{} at {}", run.task, run.step))
                .collect();
            let runs = match waiting.len() {
                1 => "1 run has".to_owned(),
                n => format!("{n} runs have"),
            };
            let level = if seen {
                CheckLevel::Ok
            } else {
                CheckLevel::Warn
            };
            (
                level,
                format!(
                    "{}; {runs} waited over {mins} min for checks (up to 10 shown): {}",
                    named.join(", "),
                    first.join(", ")
                ),
            )
        }
        Ok(Err(error)) => (
            CheckLevel::Fail,
            format!("could not read the runs that wait for a reporter: {error}"),
        ),
        Err(_) => (
            CheckLevel::Fail,
            no_answer("read the runs that wait for a reporter"),
        ),
    };
    Some(check(DoctorCheck::Reporters, level, detail))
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

/// `reaper`: the age of the last successful pass, or of the start before the first one.
/// `warn` over four reaper intervals, `fail` over `[leases] warn_before`, since
/// `lease_expiring` notices are then going unsent.
fn reaper_check(
    now: Timestamp,
    started: Timestamp,
    last: Option<Timestamp>,
    leases: &LeasePolicy,
) -> CheckResult {
    let age = now
        .duration_since(last.unwrap_or(started))
        .max(SignedDuration::ZERO);
    let level = if age > leases.warn_before() {
        CheckLevel::Fail
    } else if age > leases.reaper_interval.saturating_mul(4) {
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
            if used > u128::from(limit) * u128::from(MEMORY_FAIL_PERCENT) {
                level = CheckLevel::Fail;
            } else if used > u128::from(limit) * u128::from(MEMORY_WARN_PERCENT)
                && level != CheckLevel::Fail
            {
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

/// The backup checks, plus `compaction` when `compaction.json` exists in the export
/// directory. A host whose backups can't be read has none to report, unless
/// `[health] backups_expected` says it should, and then `hourly_export` and `restore_test`
/// fail.
fn backup_section(
    backups: Result<host::Backups, host::BackupsError>,
    health: &HealthConfig,
    now: Timestamp,
) -> Vec<CheckResult> {
    match backups {
        Ok(backups) => {
            let mut results: Vec<CheckResult> = backup_checks(&backups, now).into();
            if let Some(compaction) = backups.compaction.as_ref() {
                results.push(compaction_check(compaction, now));
            }
            results
        }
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

/// Strips any `user:pass@` userinfo from URLs inside a text string before reporting it.
fn redact_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_end) = rest.find("://") {
        let after_scheme = scheme_end + 3;
        out.push_str(&rest[..after_scheme]);
        let tail = &rest[after_scheme..];
        let auth_end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>' | ')'))
            .unwrap_or(tail.len());
        let authority = &tail[..auth_end];
        if let Some(at) = authority.rfind('@') {
            out.push_str("<redacted>@");
            out.push_str(&authority[at + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &tail[auth_end..];
    }
    out.push_str(rest);
    out
}

/// `compaction`: the last monthly `ALTER TABLE task/note COMPACT` run from `compaction.json`
/// in the export directory. Warns (never fails) when no compaction has succeeded yet, when the
/// latest attempt failed, was skipped, or was stopped, when the last success is older than
/// [`COMPACTION_WARN_AGE`], or when the receipt is unreadable; unlisted until a receipt exists.
fn compaction_check(receipt: &io::Result<host::CompactionReceipt>, now: Timestamp) -> CheckResult {
    match receipt {
        Ok(receipt) => {
            let mut level = CheckLevel::Ok;
            let mut detail = if let Some(at) = receipt.time {
                let stale = now.duration_since(at) > COMPACTION_WARN_AGE;
                if stale {
                    level = CheckLevel::Warn;
                }
                let mut extras = Vec::new();
                if !receipt.tables.is_empty() {
                    extras.push(receipt.tables.join(", "));
                }
                if let Some(secs) = receipt
                    .duration_seconds
                    .filter(|secs| secs.is_finite() && *secs >= 0.0)
                {
                    extras.push(format!("took {secs:.1} s"));
                }
                let suffix = if extras.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", extras.join("; "))
                };
                let stale_note = if stale {
                    format!("; over {} days old", COMPACTION_WARN_AGE.as_hours() / 24)
                } else {
                    String::new()
                };
                format!("last table compaction was at {at}{suffix}{stale_note}")
            } else {
                level = CheckLevel::Warn;
                "no table compaction has succeeded yet".to_owned()
            };
            if let Some(attempt) = receipt.last_attempt.as_ref() {
                level = CheckLevel::Warn;
                let outcome = match attempt.status {
                    host::CompactionAttemptStatus::Failed => "failed",
                    host::CompactionAttemptStatus::Skipped => "was skipped",
                    host::CompactionAttemptStatus::Stopped => "was stopped",
                };
                let reason = attempt
                    .detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(redact_url_userinfo);
                if let Some(reason) = reason {
                    detail = format!(
                        "{detail}; the attempt at {} {outcome}: {reason}",
                        attempt.time
                    );
                } else {
                    detail = format!("{detail}; the attempt at {} {outcome}", attempt.time);
                }
            }
            check(DoctorCheck::Compaction, level, detail)
        }
        Err(error) => check(
            DoctorCheck::Compaction,
            CheckLevel::Warn,
            format!("can't read compaction receipt: {error}"),
        ),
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
        let detail = format!("an external copy receipt is expected on this host, but {missing}");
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
            let detail = format!(
                "can't read the external copy receipt {}: {error}",
                path.display()
            );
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
            "the receipt records no verified external copy",
        ),
        Some(copy) => check(
            DoctorCheck::P7Copy,
            if now.duration_since(copy.time) > P7_COPY_WARN_AGE {
                CheckLevel::Warn
            } else {
                CheckLevel::Ok
            },
            format!("the last verified external copy was at {}", copy.time),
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
