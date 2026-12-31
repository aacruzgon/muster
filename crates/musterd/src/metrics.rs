//! Process-lifetime Prometheus metrics and the minute snapshots used by doctor.

use core::fmt::Write as _;
use core::time::Duration;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use jiff::Timestamp;
use muster_api::{
    INBOX_UNREAD_OTHER_LABEL, INBOX_UNREAD_SERIES_LIMIT, Method as ApiMethod, OPERATIONS,
};
use muster_core::{ExitCode, Machine, RenewMode};
use muster_store::UnreadInbox;
use muster_store::telemetry::{StoreEvent, with_observer};
use tokio::time::MissedTickBehavior;

use crate::notifier::Waiting;
use crate::push::Outcome;
use crate::{AppState, doctor::host};

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);
const SNAPSHOTS: usize = 61;

const BUCKET_MS: [u64; 17] = [
    5, 10, 20, 30, 40, 50, 60, 75, 100, 125, 150, 200, 250, 500, 1_000, 2_500, 5_000,
];

/// The buckets of `muster_notifier_lag_seconds`, with edges at the 15 s and 60 s its checks
/// judge (docs/operations.md, "Quiet failures").
const LAG_BUCKET_MS: [u64; 11] = [
    1_000, 2_500, 5_000, 7_500, 10_000, 15_000, 20_000, 30_000, 60_000, 120_000, 300_000,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Counter {
    Request(&'static str, &'static str),
    Conflict(&'static str),
    Retry(&'static str),
    Deadline(&'static str),
    Renewal(&'static str),
    Expiry,
    /// A notice written into an inbox, by kind (R4).
    Notice(&'static str),
    /// A recipient batch's push outcome, by target (`rex`, `webhook:<name>`) and result (R4).
    Push(&'static str, &'static str),
    /// What a create's lookup of similar tasks came to (docs/duplicate-tasks.md).
    Similar(&'static str),
    /// A write call, counted once however often it is retried.
    Write,
    /// A write attempt that ended in a commit conflict.
    WriteConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Timing {
    Request(&'static str),
    Store(&'static str),
}

/// Counts in finite buckets, plus a total including observations above the last edge. The
/// default has the request latency's buckets.
#[derive(Debug, Clone)]
pub(crate) struct Histogram {
    /// The buckets' upper edges, in milliseconds.
    edges: &'static [u64],
    buckets: Vec<u64>,
    pub(crate) count: u64,
    sum: f64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self::with_edges(&BUCKET_MS)
    }
}

impl Histogram {
    fn with_edges(edges: &'static [u64]) -> Self {
        Self {
            edges,
            buckets: vec![0; edges.len()],
            count: 0,
            sum: 0.0,
        }
    }

    /// An empty histogram of the notifier's lag.
    pub(crate) fn lag() -> Self {
        Self::with_edges(&LAG_BUCKET_MS)
    }

    pub(crate) fn record(&mut self, elapsed: Duration) {
        let bin = self
            .edges
            .partition_point(|&edge| Duration::from_millis(edge) < elapsed);
        if let Some(count) = self.buckets.get_mut(bin) {
            *count += 1;
        }
        self.count += 1;
        self.sum += elapsed.as_secs_f64();
    }

    fn subtract(&mut self, old: &Self) {
        for (count, old_count) in self.buckets.iter_mut().zip(&old.buckets) {
            *count -= old_count;
        }
        self.count -= old.count;
        self.sum -= old.sum;
    }

    pub(crate) fn within_ms(&self, threshold: u64) -> u64 {
        self.cumulative()
            .take_while(|&(edge, _)| edge <= threshold)
            .last()
            .map_or(0, |(_, count)| count)
    }

    fn cumulative(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        let mut count = 0;
        self.edges
            .iter()
            .copied()
            .zip(self.buckets.iter().copied())
            .map(move |(edge, n)| {
                count += n;
                (edge, count)
            })
    }

    /// Prometheus's linear interpolation for a classic histogram. Ranks above all finite
    /// buckets use the upper edge of the last finite bucket.
    #[expect(
        clippy::cast_precision_loss,
        reason = "interpolation only, never the threshold decision"
    )]
    pub(crate) fn percentile_ms(&self, percentile: u8) -> f64 {
        let rank = self.count as f64 * f64::from(percentile) / 100.0;
        let mut lower_edge = 0;
        let mut before = 0;
        for (edge, count) in self.cumulative() {
            if rank <= count as f64 && count > before {
                let fraction = (rank - before as f64) / (count - before) as f64;
                return lower_edge as f64 + fraction * (edge - lower_edge) as f64;
            }
            lower_edge = edge;
            before = count;
        }
        lower_edge as f64
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Counts {
    pub(crate) counters: BTreeMap<Counter, u64>,
    pub(crate) timings: BTreeMap<Timing, Histogram>,
    /// From a commit's versionstamp to its notice written (`muster_notifier_lag_seconds`).
    pub(crate) lag: Histogram,
}

impl Default for Counts {
    fn default() -> Self {
        Self {
            counters: BTreeMap::new(),
            timings: BTreeMap::new(),
            lag: Histogram::lag(),
        }
    }
}

impl Counts {
    fn subtract(&mut self, old: &Self) {
        for (key, count) in &mut self.counters {
            *count -= old.counters.get(key).copied().unwrap_or_default();
        }
        for (key, histogram) in &mut self.timings {
            if let Some(old) = old.timings.get(key) {
                histogram.subtract(old);
            }
        }
        self.lag.subtract(&old.lag);
    }

    fn increment(&mut self, key: Counter, by: u64) {
        *self.counters.entry(key).or_default() += by;
    }
}

#[derive(Debug)]
pub(crate) struct Hour {
    pub(crate) counts: Counts,
    pub(crate) elapsed: Duration,
    pub(crate) since_start: bool,
}

impl Hour {
    pub(crate) fn coverage(&self) -> String {
        if self.since_start {
            format!(
                "over the last {} min, since musterd started",
                self.elapsed.as_secs() / 60
            )
        } else if self.elapsed < HOUR {
            format!("over the last {} sampled min", self.elapsed.as_secs() / 60)
        } else {
            "over the last hour".to_owned()
        }
    }
}

#[derive(Debug)]
struct History {
    current: Counts,
    minutes: VecDeque<(Instant, Counts)>,
    reaper_last_success: Option<Timestamp>,
}

impl History {
    fn sample(&mut self, now: Instant) {
        if self
            .minutes
            .back()
            .is_some_and(|(last, _)| now.duration_since(*last) < MINUTE)
        {
            return;
        }
        while self.minutes.len() == SNAPSHOTS
            || self
                .minutes
                .front()
                .is_some_and(|(at, _)| now.duration_since(*at) > HOUR)
        {
            self.minutes.pop_front();
        }
        self.minutes.push_back((now, self.current.clone()));
    }

    fn hour(&self, started: Instant) -> Hour {
        let (end, current) = self.minutes.back().expect("start snapshot");
        let (start, previous) = self.minutes.front().expect("start snapshot");
        let mut counts = current.clone();
        counts.subtract(previous);
        let elapsed = end.duration_since(*start);
        Hour {
            counts,
            elapsed,
            since_start: *start == started && elapsed < HOUR,
        }
    }
}

/// The gauges that need a read, as the health timer's last pass found them, so a scrape
/// makes no store read (docs/operations.md, "The health timer").
#[derive(Debug, Default)]
pub(crate) struct Gauges {
    /// The inboxes with unread notices, empty when every one is read; none when they
    /// couldn't be read.
    pub(crate) unread: Option<Vec<UnreadInbox>>,
    /// Each process's memory.
    pub(crate) memory: Vec<host::Memory>,
    /// The backups' ages, where this host can read them.
    pub(crate) backups: Option<host::Backups>,
}

/// Consecutive failed Rex batches by destination, across all its agents. The public
/// counter has only one `rex` label and the minute snapshots can't measure a full streak.
#[derive(Debug, Default)]
pub(crate) struct RexFailures(BTreeMap<Machine, Streak>);

#[derive(Debug)]
pub(crate) struct Streak {
    first: Instant,
    last: Instant,
    pub(crate) attempts: u64,
    pub(crate) reason: String,
}

impl Streak {
    pub(crate) fn span(&self) -> Duration {
        self.last.duration_since(self.first)
    }
}

impl RexFailures {
    /// Record in completion order, taking the time under the same lock as the update.
    pub(crate) fn record(
        &mut self,
        machine: &Machine,
        outcome: Outcome,
        reason: Option<&str>,
        at: Instant,
    ) {
        let reason = match outcome {
            Outcome::Ok => {
                self.0.remove(machine);
                return;
            }
            Outcome::Failed => reason.unwrap_or("rex-agent failed"),
            Outcome::Timeout => "rex-agent timed out",
            Outcome::Filtered | Outcome::Paused => return,
        };
        let streak = self.0.entry(machine.clone()).or_insert_with(|| Streak {
            first: at,
            last: at,
            attempts: 0,
            reason: String::new(),
        });
        if at.duration_since(streak.last) > HOUR {
            streak.first = at;
            streak.attempts = 0;
        }
        streak.attempts += 1;
        streak.last = at;
        reason.clone_into(&mut streak.reason);
    }

    /// Forget an idle destination even when there is no further push.
    pub(crate) fn active(&mut self, now: Instant) -> impl Iterator<Item = (&Machine, &Streak)> {
        self.0
            .retain(|_, streak| now.duration_since(streak.last) <= HOUR);
        self.0.iter()
    }
}

#[derive(Debug)]
pub(crate) struct Metrics {
    started: Instant,
    history: Mutex<History>,
    gauges: Mutex<Gauges>,
    rex: Mutex<RexFailures>,
    /// The commits the notifier's saved cursor hasn't passed.
    commits: Waiting,
}

impl Metrics {
    pub(crate) fn new() -> Self {
        Self::starting_at(Instant::now())
    }

    pub(crate) fn starting_at(started: Instant) -> Self {
        Self {
            started,
            gauges: Mutex::new(Gauges::default()),
            rex: Mutex::default(),
            commits: Waiting::default(),
            history: Mutex::new(History {
                current: Counts::default(),
                minutes: VecDeque::from([(started, Counts::default())]),
                reaper_last_success: None,
            }),
        }
    }

    fn history(&self) -> MutexGuard<'_, History> {
        self.history.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a snapshot without waiting for the sampler's next minute.
    #[cfg(test)]
    pub(crate) fn sample(&self, at: Instant) {
        self.history().sample(at);
    }

    pub(crate) fn hour(&self) -> Hour {
        self.history().hour(self.started)
    }

    pub(crate) fn reaper_last_success(&self) -> Option<Timestamp> {
        self.history().reaper_last_success
    }

    pub(crate) fn reaper_succeeded(&self, now: Timestamp) {
        self.history().reaper_last_success = Some(now);
    }

    /// The commits the notifier's saved cursor hasn't passed
    /// (`muster_notifier_cursor_behind_seconds`).
    pub(crate) fn commits(&self) -> &Waiting {
        &self.commits
    }

    pub(crate) fn rex(&self) -> MutexGuard<'_, RexFailures> {
        self.rex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn gauges(&self) -> MutexGuard<'_, Gauges> {
        self.gauges.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces the gauges with what a pass of the health timer read.
    pub(crate) fn set_gauges(&self, gauges: Gauges) {
        *self.gauges() = gauges;
    }

    /// Records the lag of `notices` notices that one write put in their inboxes.
    pub(crate) fn notice_lag(&self, lag: Duration, notices: usize) {
        let mut locked = self.history();
        for _ in 0..notices {
            locked.current.lag.record(lag);
        }
    }

    /// The search call already completed. Count the shared deadline once without
    /// recording another transaction or one timeout for each cancelled read.
    pub(crate) fn search_reads_timed_out(&self) {
        self.history()
            .current
            .increment(Counter::Deadline("search"), 1);
    }

    pub(crate) fn store_event(&self, event: StoreEvent) {
        if let StoreEvent::FeedCommit { sent } = event {
            self.commits.committed(sent);
            return;
        }
        let mut locked = self.history();
        let current = &mut locked.current;
        match event {
            StoreEvent::Call {
                operation,
                duration,
                deadline,
            } => {
                current
                    .timings
                    .entry(Timing::Store(operation))
                    .or_default()
                    .record(duration);
                if deadline {
                    current.increment(Counter::Deadline(operation), 1);
                }
            }
            StoreEvent::WriteAttempt { conflicted, first } => {
                if first {
                    current.increment(Counter::Write, 1);
                }
                if conflicted {
                    current.increment(Counter::WriteConflict, 1);
                }
            }
            StoreEvent::Conflict(operation) => current.increment(Counter::Conflict(operation), 1),
            StoreEvent::Retry(operation) => current.increment(Counter::Retry(operation), 1),
            StoreEvent::Renewal(RenewMode::Extended) => {
                current.increment(Counter::Renewal("extended"), 1);
            }
            StoreEvent::Renewal(RenewMode::Revived) => {
                current.increment(Counter::Renewal("revived"), 1);
            }
            StoreEvent::Expired(count) => current.increment(Counter::Expiry, count),
            _ => {}
        }
    }

    /// Counts notices written into inboxes (`muster_notices_total`).
    pub(crate) fn notices_written(&self, kinds: impl IntoIterator<Item = &'static str>) {
        let mut locked = self.history();
        for kind in kinds {
            locked.current.increment(Counter::Notice(kind), 1);
        }
    }

    /// Counts what a create's lookup of similar tasks came to
    /// (`muster_similar_lookups_total`).
    pub(crate) fn similar_lookup(&self, result: &'static str) {
        self.history()
            .current
            .increment(Counter::Similar(result), 1);
    }

    /// Counts one recipient batch's push outcome (`muster_pushes_total`).
    pub(crate) fn pushed(&self, target: &'static str, result: &'static str) {
        self.history()
            .current
            .increment(Counter::Push(target, result), 1);
    }

    /// The count of one counter since the start, for tests.
    #[cfg(test)]
    pub(crate) fn count(&self, key: Counter) -> u64 {
        self.history()
            .current
            .counters
            .get(&key)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) async fn observe_store<T>(self: &Arc<Self>, work: impl Future<Output = T>) -> T {
        let metrics = Arc::clone(self);
        with_observer(Arc::new(move |event| metrics.store_event(event)), work).await
    }

    fn request(&self, command: &'static str, result: &'static str, elapsed: Option<Duration>) {
        let mut locked = self.history();
        let current = &mut locked.current;
        current.increment(Counter::Request(command, result), 1);
        if let Some(elapsed) = elapsed {
            current
                .timings
                .entry(Timing::Request(command))
                .or_default()
                .record(elapsed);
        }
    }
}

/// Takes a process-lifetime snapshot each minute, without catching up by inventing samples.
pub(crate) async fn sample(metrics: Arc<Metrics>) {
    let mut timer = tokio::time::interval_at(
        tokio::time::Instant::from_std(metrics.started + MINUTE),
        MINUTE,
    );
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let at = timer.tick().await.into_std();
        metrics.history().sample(at);
    }
}

fn operation(request: &Request) -> (&'static str, bool) {
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);
    let path = path.and_then(|path| path.strip_prefix("/v1"));
    let method = match *request.method() {
        Method::GET | Method::HEAD => ApiMethod::Get,
        Method::POST => ApiMethod::Post,
        Method::PATCH => ApiMethod::Patch,
        Method::DELETE => ApiMethod::Delete,
        _ => return ("other", true),
    };
    let Some(op) = OPERATIONS
        .iter()
        .find(|op| Some(op.path) == path && op.method == method)
    else {
        return ("other", true);
    };
    let long_poll = op.path == "/inbox"
        && request.uri().query().is_some()
        && axum::extract::Query::<Vec<(String, String)>>::try_from_uri(request.uri())
            .is_ok_and(|query| query.iter().any(|(key, _)| key == "wait"));
    (op.command, op.path != "/stream" && !long_poll)
}

fn result_label(response: &Response) -> &'static str {
    match response.extensions().get::<ExitCode>() {
        Some(ExitCode::BadInput) => "1",
        Some(ExitCode::NotFound) => "2",
        Some(ExitCode::AlreadyClaimed) => "3",
        Some(ExitCode::LeaseLost) => "4",
        Some(ExitCode::Busy) => "5",
        Some(ExitCode::Unreachable) => "6",
        Some(ExitCode::VersionMismatch) => "7",
        Some(ExitCode::Unauthorized) => "8",
        Some(ExitCode::Internal) => "9",
        _ if response.status().is_success() => "ok",
        _ => "9",
    }
}

/// Measures every request around the peer and token checks as well as the handler.
pub(crate) async fn layer(
    State(metrics): State<Arc<Metrics>>,
    request: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let (command, timed) = operation(&request);
    let response = metrics.observe_store(next.run(request)).await;
    metrics.request(
        command,
        result_label(&response),
        timed.then(|| start.elapsed()),
    );
    response
}

/// The machine-token protected Prometheus endpoint.
pub fn router<S: Send + Sync + 'static>() -> Router<AppState<S>> {
    Router::new().route("/metrics", get(scrape::<S>))
}

async fn scrape<S>(State(state): State<AppState<S>>) -> impl IntoResponse {
    let behind = state.metrics().commits().behind(state.now());
    let (counts, reaper_at) = {
        let history = state.metrics().history();
        (history.current.clone(), history.reaper_last_success)
    };
    let mut text = String::new();
    write_counts(&mut text, &counts);
    gauge(
        &mut text,
        "muster_notifier_cursor_behind_seconds",
        "",
        behind.as_secs_f64(),
    );
    if let Some(at) = reaper_at {
        gauge(
            &mut text,
            "muster_reaper_last_success_timestamp_seconds",
            "",
            at.as_second(),
        );
    }
    write_gauges(&mut text, &state.metrics().gauges());
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
}

fn write_gauges(text: &mut String, gauges: &Gauges) {
    if let Some(unread) = &gauges.unread {
        write_unread(text, unread);
    }
    write_memory(text, &gauges.memory);
    if let Some(backups) = &gauges.backups {
        if let Some(at) = backups.last_export {
            gauge(
                text,
                "muster_backup_last_export_timestamp_seconds",
                "",
                at.as_second(),
            );
        }
        if let Some(at) = backups.last_pass {
            gauge(
                text,
                "muster_backup_last_restore_test_timestamp_seconds",
                "",
                at.as_second(),
            );
        }
    }
}

/// `muster_inbox_unread`: the [`INBOX_UNREAD_SERIES_LIMIT`] deepest inboxes by name, and
/// the rest summed under [`INBOX_UNREAD_OTHER_LABEL`], which no agent id can be, since every
/// id has a `:`; `muster_inbox_unread_other_inboxes` counts the inboxes in that sum. With
/// every inbox read both are 0, so that "none unread" isn't taken for "not read".
fn write_unread(text: &mut String, inboxes: &[UnreadInbox]) {
    let name = "muster_inbox_unread";
    let mut deepest: Vec<&UnreadInbox> = inboxes.iter().collect();
    deepest.sort_by(|a, b| b.unread.cmp(&a.unread).then_with(|| a.agent.cmp(&b.agent)));
    let _ = writeln!(text, "# TYPE {name} gauge");
    for inbox in deepest.iter().take(INBOX_UNREAD_SERIES_LIMIT) {
        let _ = writeln!(text, "{name}{{agent=\"{}\"}} {}", inbox.agent, inbox.unread);
    }
    let rest = deepest.get(INBOX_UNREAD_SERIES_LIMIT..).unwrap_or_default();
    if inboxes.is_empty() || !rest.is_empty() {
        let sum: u64 = rest.iter().map(|inbox| inbox.unread).sum();
        let _ = writeln!(text, "{name}{{agent=\"{INBOX_UNREAD_OTHER_LABEL}\"}} {sum}");
        gauge(text, "muster_inbox_unread_other_inboxes", "", rest.len());
    }
}

fn write_counts(text: &mut String, counts: &Counts) {
    let mut previous = "";
    for (key, count) in &counts.counters {
        let (name, labels) = match *key {
            Counter::Request(command, result) => (
                "muster_requests_total",
                format!(r#"{{command="{command}",result="{result}"}}"#),
            ),
            Counter::Conflict(op) => ("muster_store_conflicts_total", operation_label(op)),
            Counter::Retry(op) => ("muster_store_retries_total", operation_label(op)),
            Counter::Deadline(op) => ("muster_store_deadline_exceeded_total", operation_label(op)),
            Counter::Renewal(result) => (
                "muster_lease_renewals_total",
                format!(r#"{{result="{result}"}}"#),
            ),
            Counter::Expiry => ("muster_lease_expiries_total", String::new()),
            Counter::Notice(kind) => ("muster_notices_total", format!(r#"{{kind="{kind}"}}"#)),
            Counter::Push(target, result) => (
                "muster_pushes_total",
                format!(r#"{{target="{target}",result="{result}"}}"#),
            ),
            Counter::Similar(result) => (
                "muster_similar_lookups_total",
                format!(r#"{{result="{result}"}}"#),
            ),
            Counter::Write | Counter::WriteConflict => continue,
        };
        if name != previous {
            let _ = writeln!(text, "# TYPE {name} counter");
            previous = name;
        }
        let _ = writeln!(text, "{name}{labels} {count}");
    }

    let mut previous = "";
    for (key, histogram) in &counts.timings {
        let (name, label) = match *key {
            Timing::Request(command) => (
                "muster_request_duration_seconds",
                format!(r#"command="{command}""#),
            ),
            Timing::Store(op) => (
                "muster_transaction_duration_seconds",
                format!(r#"operation="{op}""#),
            ),
        };
        if name != previous {
            let _ = writeln!(text, "# TYPE {name} histogram");
            previous = name;
        }
        write_histogram(text, name, &label, histogram);
    }

    let lag = "muster_notifier_lag_seconds";
    let _ = writeln!(text, "# TYPE {lag} histogram");
    write_histogram(text, lag, "", &counts.lag);
}

/// One histogram's samples, with `label` (none when empty) on each.
fn write_histogram(text: &mut String, name: &str, label: &str, histogram: &Histogram) {
    let (before_le, alone) = if label.is_empty() {
        (String::new(), String::new())
    } else {
        (format!("{label},"), format!("{{{label}}}"))
    };
    for (ms, count) in histogram.cumulative() {
        let seconds = Duration::from_millis(ms).as_secs_f64();
        let _ = writeln!(text, "{name}_bucket{{{before_le}le=\"{seconds}\"}} {count}");
    }
    let _ = writeln!(
        text,
        "{name}_bucket{{{before_le}le=\"+Inf\"}} {}",
        histogram.count
    );
    let _ = writeln!(text, "{name}_sum{alone} {}", histogram.sum);
    let _ = writeln!(text, "{name}_count{alone} {}", histogram.count);
}

fn operation_label(operation: &str) -> String {
    format!(r#"{{operation="{operation}"}}"#)
}

fn gauge(text: &mut String, name: &str, labels: &str, value: impl core::fmt::Display) {
    let _ = writeln!(text, "# TYPE {name} gauge");
    let _ = writeln!(text, "{name}{labels} {value}");
}

fn write_memory(text: &mut String, memory: &[host::Memory]) {
    let working_set = "muster_memory_working_set_bytes";
    let limit = "muster_memory_limit_bytes";
    if !memory.is_empty() {
        let _ = writeln!(text, "# TYPE {working_set} gauge");
    }
    for sample in memory {
        let _ = writeln!(
            text,
            "{working_set}{{process=\"{}\"}} {}",
            sample.process, sample.working_set
        );
    }
    if memory.iter().any(|sample| sample.limit.is_some()) {
        let _ = writeln!(text, "# TYPE {limit} gauge");
    }
    for sample in memory {
        if let Some(bytes) = sample.limit {
            let _ = writeln!(text, "{limit}{{process=\"{}\"}} {bytes}", sample.process);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_subtract_the_sixtieth_previous_minute_and_reset_on_restart() {
        let start = Instant::now();
        let metrics = Metrics::starting_at(start);
        for minute in 1..=65 {
            metrics.request("ready", "ok", Some(Duration::from_millis(50)));
            metrics.history().sample(start + MINUTE * minute);
        }
        assert_eq!(metrics.history().minutes.len(), SNAPSHOTS);
        assert_eq!(metrics.hour().elapsed, HOUR);
        assert_eq!(
            metrics.hour().counts.timings[&Timing::Request("ready")].count,
            60
        );
        assert_eq!(
            metrics.hour().counts.counters[&Counter::Request("ready", "ok")],
            60
        );
        assert_eq!(
            metrics.history().current.timings[&Timing::Request("ready")].count,
            65
        );

        let restarted_at = start + MINUTE * 65;
        let restarted = Metrics::starting_at(restarted_at);
        assert!(restarted.hour().counts.counters.is_empty());
        restarted.request("close", "ok", Some(Duration::from_millis(100)));
        restarted.history().sample(restarted_at + MINUTE * 12);
        let hour = restarted.hour();
        assert_eq!(hour.elapsed, MINUTE * 12);
        assert_eq!(
            hour.coverage(),
            "over the last 12 min, since musterd started"
        );
        assert_eq!(hour.counts.timings[&Timing::Request("close")].count, 1);
        assert!(!hour.counts.timings.contains_key(&Timing::Request("ready")));
    }

    #[tokio::test]
    async fn a_scrape_shows_the_notifiers_metrics_and_the_50_deepest_inboxes() {
        let config = crate::config::Config::parse(
            r#"
bind = "100.64.0.1:7070"
allowed_peers = ["host-b"]
machine_tokens = "/tmp/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
"#,
            std::path::Path::new("musterd.toml"),
            None,
        )
        .unwrap();
        let state = AppState::new(Arc::new(()), config);
        state.metrics().notice_lag(Duration::from_secs(12), 2);
        state.metrics().similar_lookup("slow");
        state.metrics().set_gauges(Gauges {
            unread: Some(
                (0..53)
                    .map(|i| UnreadInbox {
                        agent: format!("mac:w{i:02}").parse().unwrap(),
                        unread: 100 - i,
                        push: None,
                        last_seen: Timestamp::UNIX_EPOCH,
                    })
                    .collect(),
            ),
            ..Gauges::default()
        });
        let response = scrape(State(state)).await.into_response();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let output = String::from_utf8(body.to_vec()).unwrap();
        for expected in [
            "# TYPE muster_similar_lookups_total counter",
            r#"muster_similar_lookups_total{result="slow"} 1"#,
            "# TYPE muster_notifier_lag_seconds histogram",
            r#"muster_notifier_lag_seconds_bucket{le="10"} 0"#,
            r#"muster_notifier_lag_seconds_bucket{le="15"} 2"#,
            r#"muster_notifier_lag_seconds_bucket{le="300"} 2"#,
            r#"muster_notifier_lag_seconds_bucket{le="+Inf"} 2"#,
            "muster_notifier_lag_seconds_sum 24",
            "muster_notifier_lag_seconds_count 2",
            "muster_notifier_cursor_behind_seconds 0",
            r#"muster_inbox_unread{agent="mac:w00"} 100"#,
            r#"muster_inbox_unread{agent="mac:w49"} 51"#,
            // The three past the 50 deepest: 50, 49 and 48.
            r#"muster_inbox_unread{agent="other"} 147"#,
            "muster_inbox_unread_other_inboxes 3",
        ] {
            assert!(
                output.lines().any(|line| line == expected),
                "{expected}\n{output}"
            );
        }
        let series = output
            .lines()
            .filter(|line| line.starts_with("muster_inbox_unread{"));
        assert_eq!(series.count(), INBOX_UNREAD_SERIES_LIMIT + 1);
    }

    /// Every inbox read is a count, 0; inboxes that couldn't be read are no count at all
    /// (GitHub #533).
    #[test]
    fn no_unread_notice_is_exported_as_zero_and_no_read_as_nothing() {
        let unread = |unread| {
            let mut text = String::new();
            let gauges = Gauges {
                unread,
                ..Gauges::default()
            };
            write_gauges(&mut text, &gauges);
            let of = |l: &&str| l.starts_with("muster_inbox_unread");
            text.lines()
                .filter(of)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            unread(Some(Vec::new())),
            [
                r#"muster_inbox_unread{agent="other"} 0"#,
                "muster_inbox_unread_other_inboxes 0"
            ]
        );
        assert_eq!(unread(None), Vec::<String>::new());
        // With an inbox to name there is no such row.
        let one = UnreadInbox {
            agent: "mac:w1".parse().unwrap(),
            unread: 3,
            push: None,
            last_seen: Timestamp::UNIX_EPOCH,
        };
        assert_eq!(
            unread(Some(vec![one])),
            [r#"muster_inbox_unread{agent="mac:w1"} 3"#]
        );
    }

    #[test]
    fn histogram_buckets_have_exact_edges_for_every_doctor_threshold() {
        use muster_core::doctor::{
            NOTIFIER_LAG_P95_FAIL, NOTIFIER_LAG_P95_WARN, NOTIFIER_LAG_P99_WARN, READ_LATENCY_P95,
            READ_LATENCY_P99, WRITE_LATENCY_P95, WRITE_LATENCY_P99,
        };

        for threshold in [
            READ_LATENCY_P95,
            READ_LATENCY_P99,
            WRITE_LATENCY_P95,
            WRITE_LATENCY_P99,
        ] {
            let ms = u64::try_from(threshold.as_millis()).unwrap();
            assert!(
                BUCKET_MS.contains(&ms),
                "BUCKET_MS is missing latency threshold {ms} ms"
            );
        }
        for threshold in [
            NOTIFIER_LAG_P95_WARN,
            NOTIFIER_LAG_P95_FAIL,
            NOTIFIER_LAG_P99_WARN,
        ] {
            let ms = u64::try_from(threshold.as_millis()).unwrap();
            assert!(
                LAG_BUCKET_MS.contains(&ms),
                "LAG_BUCKET_MS is missing notifier lag threshold {ms} ms"
            );
        }
    }

    #[test]
    fn exposition_has_cumulative_buckets_and_no_limit_for_an_unbounded_cgroup() {
        let metrics = Metrics::new();
        for elapsed in [50, 100, 200, 250, 6_000] {
            metrics.request("claim", "ok", Some(Duration::from_millis(elapsed)));
        }
        metrics.store_event(StoreEvent::Conflict("claim"));
        metrics.store_event(StoreEvent::Retry("claim"));
        metrics.store_event(StoreEvent::Call {
            operation: "close",
            duration: Duration::from_secs(2),
            deadline: true,
        });
        metrics.store_event(StoreEvent::Renewal(RenewMode::Extended));
        metrics.store_event(StoreEvent::Renewal(RenewMode::Revived));
        metrics.store_event(StoreEvent::Expired(2));
        let mut output = String::new();
        write_counts(&mut output, &metrics.history().current);
        write_memory(
            &mut output,
            &[host::Memory {
                process: "musterd",
                working_set: 120,
                limit: None,
            }],
        );
        for expected in [
            r#"muster_requests_total{command="claim",result="ok"} 5"#,
            r#"muster_request_duration_seconds_bucket{command="claim",le="0.05"} 1"#,
            r#"muster_request_duration_seconds_bucket{command="claim",le="0.1"} 2"#,
            r#"muster_request_duration_seconds_bucket{command="claim",le="0.2"} 3"#,
            r#"muster_request_duration_seconds_bucket{command="claim",le="0.25"} 4"#,
            r#"muster_request_duration_seconds_bucket{command="claim",le="+Inf"} 5"#,
            r#"muster_request_duration_seconds_count{command="claim"} 5"#,
            r#"muster_store_conflicts_total{operation="claim"} 1"#,
            r#"muster_store_retries_total{operation="claim"} 1"#,
            r#"muster_store_deadline_exceeded_total{operation="close"} 1"#,
            r#"muster_transaction_duration_seconds_count{operation="close"} 1"#,
            r#"muster_lease_renewals_total{result="extended"} 1"#,
            r#"muster_lease_renewals_total{result="revived"} 1"#,
            "muster_lease_expiries_total 2",
            r#"muster_memory_working_set_bytes{process="musterd"} 120"#,
        ] {
            assert!(
                output.lines().any(|line| line == expected),
                "{expected}\n{output}"
            );
        }
        assert!(!output.contains("muster_memory_limit_bytes"));
    }
}
