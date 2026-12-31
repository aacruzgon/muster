//! The push adapters (docs/notices.md, "Push adapters"): `rex`, which runs
//! `rex-agent tell <the agent itself> "<notices>"`, and `webhook:<name>`, which posts to a
//! webhook `musterd.toml` defines, in its format (`muster`, `slack`, `discord`, `ntfy`),
//! after its kind and urgency filters and its quiet hours. R4.
//!
//! A push is one recipient's batch. It has [`PUSH_TIMEOUT`]; a push that fails or times out
//! is logged and counted (`muster_pushes_total`), and its notices, in the inbox, stay owed
//! their push: the notifier's retry pushes them again later, no sooner than the time
//! [`Pusher::hold_off`] set for their recipient. A webhook answer of 429 from a provider
//! format pauses that webhook's name for the time the provider asks ([`Pauses`]); a batch the
//! pause skips is counted `paused` and logged once. Logs name a webhook as `webhook:<name>` and never hold its URL, its secret or
//! the provider's answer (docs/security.md, "Webhook destinations"). A failed `rex` push's log
//! says why, from `rex-agent`'s standard error ([`rex_failure`]).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use jiff::Timestamp;
use jiff::civil::Time;
use muster_api::NoticeBatch;
use muster_core::{
    AgentId, BlockedOn, EventVerb, HealthLevel, HistoryEntry, Notice, NoticeKind, PushTarget,
    WebhookName, snapshot_blocked_on, summary,
};
use sha2::Sha256;
use tokio::time::Instant;

use crate::config::{QuietHours, WebhookConfig, WebhookDelivery, WebhookUrgency};
use crate::metrics::Metrics;

/// How long one push may take (docs/notices.md, "How a push goes").
pub const PUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a webhook name pauses after a provider's 429 that names no valid delay.
pub const DEFAULT_PAUSE: Duration = Duration::from_secs(60);

/// The most notice lines a provider message shows, before its `and N more` line.
pub const MAX_LINES: usize = 10;

/// The header that carries a `muster` webhook's signature.
pub const SIGNATURE_HEADER: &str = "Muster-Signature";

/// One notice on its way to a push: the notice, and whether a webhook counts it urgent,
/// which the notifier works out from the notice and its source event when it writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    /// The notice, as written.
    pub notice: Notice,
    /// Whether it is urgent ([`urgent`]).
    pub urgent: bool,
}

/// Whether a webhook counts a notice urgent (docs/notices.md, "Webhook filters and quiet
/// hours"): `health` entering `fail`, `blocked` on a person (from its source event's
/// `after`), `lease_expiring`, `decision`, and the `step` of a breach. Everything else, an
/// unknown kind included, is normal. `source` is the event the notice came from.
pub fn urgent(notice: &Notice, source: Option<&HistoryEntry>) -> bool {
    match notice.kind {
        NoticeKind::LeaseExpiring | NoticeKind::Decision => true,
        NoticeKind::Step => source.is_some_and(|event| event.verb == EventVerb::StepBreached),
        NoticeKind::Health => notice
            .health
            .as_ref()
            .is_some_and(|h| h.level == HealthLevel::Fail),
        NoticeKind::Blocked => {
            source.and_then(|event| snapshot_blocked_on(event.after.as_ref()))
                == Some(BlockedOn::Person)
        }
        _ => false,
    }
}

/// Whether `health` entering `fail` is what this is: one of the notices quiet hours may let
/// through.
fn health_fail(notice: &Notice) -> bool {
    notice.kind == NoticeKind::Health
        && notice
            .health
            .as_ref()
            .is_some_and(|h| h.level == HealthLevel::Fail)
}

/// Whether a notice is allowed through quiet hours by one of `quiet`'s exceptions.
fn quiet_allowed(quiet: &QuietHours, notice: &Notice) -> bool {
    (quiet.allow_health_fail() && health_fail(notice))
        || (quiet.allow_decision() && notice.kind == NoticeKind::Decision)
}

/// Whether `at` falls in the quiet window, by the wall-clock time in its zone: from `start`
/// inclusive to `end` exclusive, across midnight when `start > end`. A repeated local minute
/// of a daylight-saving change is judged by its wall-clock time both times; a skipped one
/// never occurs.
pub fn is_quiet(quiet: &QuietHours, at: Timestamp) -> bool {
    let local: Time = quiet.timezone().to_datetime(at).time();
    let (start, end) = (quiet.start(), quiet.end());
    if start < end {
        start <= local && local < end
    } else {
        local >= start || local < end
    }
}

/// Whether a webhook pushes a notice (docs/notices.md, "Webhook filters and quiet hours"):
/// its kind is allowed, its urgency is enough, and neither its creation nor `now` (the
/// dispatch) is in quiet hours, unless `quiet` lets `health` entering `fail` or `decision`
/// through.
pub fn eligible(webhook: &WebhookConfig, item: &Outgoing, now: Timestamp) -> bool {
    if !webhook.allows_kind(item.notice.kind) {
        return false;
    }
    if webhook.min_urgency() == WebhookUrgency::Urgent && !item.urgent {
        return false;
    }
    match webhook.quiet() {
        None => true,
        Some(quiet) => {
            let in_quiet = is_quiet(quiet, item.notice.created_at) || is_quiet(quiet, now);
            !in_quiet || quiet_allowed(quiet, &item.notice)
        }
    }
}

// ---- Rendering ----------------------------------------------------------------------

/// Text with each run of whitespace made one space and every other control character
/// removed, trimmed.
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = true;
        } else if !c.is_control() {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    out
}

/// The `rex` line of a notice: `[muster #1843] uwb-17: the lease ends in 4m`.
pub fn rex_line(notice: &Notice) -> String {
    clean(&format!("[muster #{}] {}", notice.number, summary(notice)))
}

/// A provider format's line's head and summary: `[muster #1843] lease_expiring` and
/// `uwb-17: the lease ends in 4m`. A `health` summary already starts with `health`, so its
/// head names no kind.
fn line_parts(notice: &Notice) -> (String, String) {
    let head = if notice.kind == NoticeKind::Health {
        format!("[muster #{}]", notice.number)
    } else {
        format!("[muster #{}] {}", notice.number, notice.kind)
    };
    (head, clean(&summary(notice)))
}

/// How a provider measures and escapes its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    /// 4,000 Unicode characters, `&`, `<` and `>` escaped as entities.
    Slack,
    /// 2,000 UTF-16 code units.
    Discord,
    /// 4,096 UTF-8 bytes.
    Ntfy,
}

impl Provider {
    fn escape(self, text: &str) -> String {
        match self {
            Self::Slack => text
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;"),
            Self::Discord | Self::Ntfy => text.to_owned(),
        }
    }

    fn fits(self, text: &str) -> bool {
        match self {
            Self::Slack => text.chars().count() <= 4_000,
            Self::Discord => text.encode_utf16().count() <= 2_000,
            Self::Ntfy => text.len() <= 4_096,
        }
    }
}

/// A provider message: urgent notices first, then normal ones, each group by increasing
/// number; at most [`MAX_LINES`] lines and an `and N more` line for those left out; the
/// longest prefix of whole lines that fits the provider's cap with its footer, and if even
/// the first line doesn't fit, that line with its summary shortened at a character boundary
/// and ended with `…`. Escaping, newlines and the footer count toward the cap.
fn render(provider: Provider, items: &[&Outgoing]) -> String {
    let mut order: Vec<&Outgoing> = items.to_vec();
    order.sort_by_key(|item| (!item.urgent, item.notice.number));
    let lines: Vec<String> = order
        .iter()
        .map(|item| {
            let (head, summary) = line_parts(&item.notice);
            provider.escape(&format!("{head} {summary}"))
        })
        .collect();
    let total = lines.len();
    let with_footer = |body: String, shown: usize| {
        if shown < total {
            format!("{body}\nand {} more", total - shown)
        } else {
            body
        }
    };
    for shown in (1..=total.min(MAX_LINES)).rev() {
        let text = with_footer(lines[..shown].join("\n"), shown);
        if provider.fits(&text) {
            return text;
        }
    }
    // Not even the first line fits: shorten its summary.
    let Some(first) = order.first() else {
        return String::new();
    };
    let (head, summary) = line_parts(&first.notice);
    let chars: Vec<char> = summary.chars().collect();
    let mut keep = chars.len();
    loop {
        let short: String = chars[..keep].iter().collect();
        let line = provider.escape(&format!("{head} {short}…"));
        let text = with_footer(line, 1);
        if provider.fits(&text) || keep == 0 {
            return text;
        }
        keep -= 1;
    }
}

/// The `muster` format's body: the recipient's batch as `GET /v1/inbox` shows its notices,
/// in batch order.
pub fn muster_body(agent: &AgentId, items: &[&Outgoing]) -> Vec<u8> {
    let batch = NoticeBatch {
        agent: agent.clone(),
        notices: items
            .iter()
            .map(|item| crate::inbox::view(&item.notice))
            .collect(),
    };
    serde_json::to_vec(&batch).unwrap_or_default()
}

/// `sha256=` and the lowercase hexadecimal HMAC-SHA256 of `body` under `secret`'s UTF-8
/// bytes: the `Muster-Signature` of a `muster` webhook's body.
pub fn sign(secret: &str, body: &[u8]) -> String {
    // HMAC takes a key of any length.
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes())
        .unwrap_or_else(|_| unreachable!("HMAC takes any key length"));
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// What a webhook is sent: its body and headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The body's bytes.
    pub body: Vec<u8>,
    /// The headers, `Content-Type` first.
    pub headers: Vec<(&'static str, String)>,
}

/// The request a webhook gets for one recipient's eligible notices, in batch order.
pub fn request(webhook: &WebhookConfig, agent: &AgentId, items: &[&Outgoing]) -> Request {
    let json = |value: serde_json::Value| serde_json::to_vec(&value).unwrap_or_default();
    match webhook.delivery() {
        WebhookDelivery::Muster { secret } => {
            let body = muster_body(agent, items);
            let signature = sign(secret.expose(), &body);
            Request {
                body,
                headers: vec![
                    ("Content-Type", "application/json".to_owned()),
                    (SIGNATURE_HEADER, signature),
                ],
            }
        }
        WebhookDelivery::Slack => Request {
            body: json(serde_json::json!({
                "text": render(Provider::Slack, items),
                "mrkdwn": false,
            })),
            headers: vec![("Content-Type", "application/json".to_owned())],
        },
        WebhookDelivery::Discord => Request {
            body: json(serde_json::json!({
                "content": render(Provider::Discord, items),
                "allowed_mentions": {"parse": []},
            })),
            headers: vec![("Content-Type", "application/json".to_owned())],
        },
        WebhookDelivery::Ntfy { click } => {
            let urgent = items.iter().any(|item| item.urgent);
            let mut headers = vec![
                ("Content-Type", "text/plain; charset=utf-8".to_owned()),
                ("Title", "Muster notices".to_owned()),
                ("Priority", if urgent { "4" } else { "3" }.to_owned()),
                (
                    "Tags",
                    if urgent { "muster,warning" } else { "muster" }.to_owned(),
                ),
            ];
            if let Some(click) = click {
                headers.push(("Click", click.expose().to_owned()));
            }
            Request {
                body: render(Provider::Ntfy, items).into_bytes(),
                headers,
            }
        }
    }
}

// ---- Rate-limit pauses --------------------------------------------------------------

/// The pauses that providers' 429 answers put on webhook names: in memory, per name, each
/// until the latest deadline any answer set.
#[derive(Debug, Default)]
pub struct Pauses(Mutex<BTreeMap<WebhookName, Instant>>);

impl Pauses {
    /// Pauses `name` until `until`, or keeps a later pause it already has.
    pub fn pause(&self, name: &WebhookName, until: Instant) {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let at = map.entry(name.clone()).or_insert(until);
        *at = (*at).max(until);
    }

    /// Whether `name` is paused at `now`.
    pub fn paused(&self, name: &WebhookName, now: Instant) -> bool {
        self.until(name, now).is_some()
    }

    /// When `name`'s pause ends, if it is paused at `now`.
    pub fn until(&self, name: &WebhookName, now: Instant) -> Option<Instant> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .copied()
            .filter(|until| now < *until)
    }
}

/// A delay in seconds, as `Retry-After` or Discord's `retry_after` gives it: a positive
/// finite number, fractional allowed.
fn seconds(text: &str) -> Option<Duration> {
    let secs: f64 = text.trim().parse().ok()?;
    (secs.is_finite() && secs > 0.0 && secs < 86_400.0).then(|| Duration::from_secs_f64(secs))
}

/// How long a provider's 429 asks to wait: `Retry-After`, and for Discord also the body's
/// `retry_after`, the longer when both are valid; [`DEFAULT_PAUSE`] when neither is.
pub fn retry_delay(retry_after: Option<&str>, discord_body: Option<&[u8]>) -> Duration {
    let header = retry_after.and_then(seconds);
    let body = discord_body
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
        .and_then(|v| v.get("retry_after").cloned())
        .and_then(|v| match v {
            serde_json::Value::Number(n) => seconds(&n.to_string()),
            serde_json::Value::String(s) => seconds(&s),
            _ => None,
        });
    match (header, body) {
        (Some(a), Some(b)) => a.max(b),
        (Some(d), None) | (None, Some(d)) => d,
        (None, None) => DEFAULT_PAUSE,
    }
}

// ---- Why a rex push failed ---------------------------------------------------------

/// How long a failed `rex` push waits past `rex-agent`'s exit for the rest of its standard
/// error.
pub const STDERR_GRACE: Duration = Duration::from_secs(1);

/// The most of `rex-agent`'s standard error kept, from its end.
const STDERR_TAIL: usize = 4096;

/// The most characters of a failed push's `reason` in the log.
pub const REASON_MOST: usize = 300;

/// Reads `pipe` to its end, keeping the last [`STDERR_TAIL`] bytes in `tail`.
async fn stderr_tail(mut pipe: tokio::process::ChildStderr, tail: Arc<Mutex<Vec<u8>>>) {
    use tokio::io::AsyncReadExt as _;
    let mut chunk = [0_u8; 1024];
    while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
        let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
        tail.extend_from_slice(chunk.get(..n).unwrap_or_default());
        let excess = tail.len().saturating_sub(STDERR_TAIL);
        tail.drain(..excess);
    }
}

/// Why a `rex-agent tell` failed, for the log: the last line of its standard error that has
/// text, made one line and at most [`REASON_MOST`] characters, such as `rex-agent: can't reach
/// w1 on mac: Bad owner or permissions on /etc/ssh/ssh_config.d/20-systemd-ssh-proxy.conf`;
/// how it exited when it wrote nothing.
pub fn rex_failure(status: std::process::ExitStatus, stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .map(clean)
        .rfind(|line| !line.is_empty())
        .map_or_else(
            || format!("rex-agent exited with {status}"),
            |line| clip(&line),
        )
}

/// `text` cut to [`REASON_MOST`] characters, with `…` when it was longer.
fn clip(text: &str) -> String {
    if text.chars().count() <= REASON_MOST {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(REASON_MOST - 1).collect();
    out.push('…');
    out
}

// ---- Pushing ------------------------------------------------------------------------

/// How one recipient's batch ended, as `muster_pushes_total` counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// Delivered: a `rex-agent tell` that exited 0, or a 2xx answer.
    Ok,
    /// Refused or broken: any other answer, a 429 among them, an unknown webhook, or a
    /// request that couldn't be made.
    Failed,
    /// No answer within [`PUSH_TIMEOUT`].
    Timeout,
    /// Skipped: its webhook's name is paused after a 429.
    Paused,
    /// Nothing to send: every notice was filtered out or in quiet hours. Not counted.
    Filtered,
}

impl Outcome {
    /// The `result` label, or none for a batch the counter doesn't count.
    pub const fn label(self) -> Option<&'static str> {
        match self {
            Self::Ok => Some("ok"),
            Self::Failed => Some("failed"),
            Self::Timeout => Some("timeout"),
            Self::Paused => Some("paused"),
            Self::Filtered => None,
        }
    }
}

/// The `target` label for a push target, `rex` or `webhook:<name>`: a bounded set, the names
/// of the targets agents chose, each kept once for the process's life.
fn target_label(target: &PushTarget) -> &'static str {
    static LABELS: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    let text = target.to_string();
    let mut labels = LABELS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(label) = labels.get(text.as_str()) {
        return label;
    }
    let label: &'static str = Box::leak(text.into_boxed_str());
    labels.insert(label);
    label
}

/// Whether a push is its notices' first, or repeats one that didn't go: the retry of owed
/// pushes (#314) tries a push that failed again after 1 minute, 15 minutes, 4 hours and 18
/// hours by default, and counting each of those failures in a machine's run of `rex` failures
/// would bridge the hour-long gaps between a sleeping Mac's sparse pushes that keep that run
/// from warning (docs/operations.md, "Quiet failures").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attempt {
    /// None of the batch's notices has had a push that didn't go.
    First,
    /// At least one of them has.
    Repeat,
}

/// The push adapters, shared by every push the notifier makes.
#[derive(Debug)]
pub struct Pusher {
    client: reqwest::Client,
    webhooks: BTreeMap<WebhookName, WebhookConfig>,
    pauses: Pauses,
    /// When each recipient with a push that didn't go may have its owed pushes tried again.
    retry_at: Mutex<BTreeMap<AgentId, Instant>>,
    rex_program: OsString,
    timeout: Duration,
    /// [`STDERR_GRACE`], but for a test that needs it longer or shorter.
    stderr_grace: Duration,
}

/// Why the HTTP client couldn't be built.
#[derive(Debug, thiserror::Error)]
#[error("can't build the webhook HTTP client")]
pub struct ClientError(#[source] reqwest::Error);

impl Pusher {
    /// The adapters for these webhooks: an HTTP client over rustls that checks certificates
    /// against the platform's store and follows no redirect, and `rex_program` for `rex`.
    ///
    /// # Errors
    /// When the HTTP client can't be built.
    pub fn new(
        webhooks: BTreeMap<WebhookName, WebhookConfig>,
        rex_program: OsString,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(ClientError)?;
        Ok(Self {
            client,
            webhooks,
            pauses: Pauses::default(),
            retry_at: Mutex::new(BTreeMap::new()),
            rex_program,
            timeout,
            stderr_grace: STDERR_GRACE,
        })
    }

    /// When a push to `target` may go again, if a provider's 429 paused it at `now`.
    pub fn paused_until(&self, target: &PushTarget, now: Instant) -> Option<Instant> {
        match target {
            PushTarget::Webhook(name) => self.pauses.until(name, now),
            _ => None,
        }
    }

    /// Pauses `name` until `until`, as a provider's 429 would.
    #[cfg(test)]
    pub(crate) fn pause(&self, name: &WebhookName, until: Instant) {
        self.pauses.pause(name, until);
    }

    /// Holds `agent`'s owed pushes back until `until`, or keeps a later time it already has.
    pub fn hold_off(&self, agent: &AgentId, until: Instant) {
        let mut map = self.retry_at.lock().unwrap_or_else(PoisonError::into_inner);
        let at = map.entry(agent.clone()).or_insert(until);
        *at = (*at).max(until);
    }

    /// Whether `agent`'s owed pushes may be tried again at `now`.
    pub fn may_retry(&self, agent: &AgentId, now: Instant) -> bool {
        self.retry_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(agent)
            .is_none_or(|until| *until <= now)
    }

    /// `agent` owes no push now, or a push to it was just delivered: it is held back no longer.
    pub fn owes_none(&self, agent: &AgentId) {
        self.retry_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(agent);
    }

    /// Forgets the times of every recipient but `owing`, the ones that still owe a push, so
    /// the map holds no more recipients than the store owes pushes to.
    pub fn keep_only(&self, owing: &BTreeSet<AgentId>) {
        self.retry_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|agent, _| owing.contains(agent));
    }

    /// Pushes one recipient's batch to its target, counts the outcome in `metrics` and logs
    /// one that isn't `ok`. A `rex` push's outcome goes into its machine's run of failures
    /// (`muster doctor`'s `push_failures`), except a failure of an [`Attempt::Repeat`]: that
    /// outage was counted when the batch first failed.
    pub(crate) async fn push(
        &self,
        metrics: &Metrics,
        agent: &AgentId,
        target: &PushTarget,
        items: &[Outgoing],
        now: Timestamp,
        attempt: Attempt,
    ) -> Outcome {
        let (outcome, reason) = match target {
            PushTarget::Rex => {
                let (outcome, reason) = self.rex(agent, items).await;
                if attempt == Attempt::First || outcome == Outcome::Ok {
                    metrics.rex().record(
                        agent.machine(),
                        outcome,
                        reason.as_deref(),
                        std::time::Instant::now(),
                    );
                }
                (outcome, reason)
            }
            PushTarget::Webhook(name) => (self.webhook(name, agent, items, now).await, None),
            // A target added later pushes nothing until it is built.
            _ => (Outcome::Failed, None),
        };
        let label = target_label(target);
        if let Some(result) = outcome.label() {
            metrics.pushed(label, result);
        }
        match outcome {
            Outcome::Ok | Outcome::Filtered => {}
            Outcome::Paused => tracing::warn!(
                target = label,
                %agent,
                reason = "paused after the provider's 429",
                "a push was skipped; its notices stay in the inbox"
            ),
            Outcome::Failed | Outcome::Timeout => tracing::warn!(
                target = label,
                %agent,
                result = outcome.label(),
                reason = reason.as_deref(),
                "a push failed; its notices stay in the inbox"
            ),
        }
        outcome
    }

    /// `rex-agent tell <agent> "<one line per notice>"`, and for one that failed, why: the
    /// last line it wrote to standard error, which names the cause (an SSH refusal, no session
    /// of that name), or how it exited ([`rex_failure`]). Its standard error is read to the end
    /// beside the push, so a full pipe never holds it up; a failure waits at most
    /// [`STDERR_GRACE`] past the exit for the rest, since something it started may hold the
    /// pipe open, and takes what was read by then.
    async fn rex(&self, agent: &AgentId, items: &[Outgoing]) -> (Outcome, Option<String>) {
        if items.is_empty() {
            return (Outcome::Filtered, None);
        }
        let text = items
            .iter()
            .map(|item| rex_line(&item.notice))
            .collect::<Vec<_>>()
            .join("\n");
        let mut command = tokio::process::Command::new(&self.rex_program);
        command
            .arg("tell")
            .arg(agent.to_string())
            .arg(text)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                tracing::debug!(%agent, %error, "can't run rex-agent");
                return (
                    Outcome::Failed,
                    Some(clip(&format!("can't run rex-agent: {error}"))),
                );
            }
        };
        let tail = Arc::new(Mutex::new(Vec::new()));
        let reading = child
            .stderr
            .take()
            .map(|pipe| tokio::spawn(stderr_tail(pipe, Arc::clone(&tail))));
        let status = match tokio::time::timeout(self.timeout, child.wait()).await {
            Ok(Ok(status)) if status.success() => return (Outcome::Ok, None),
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                tracing::debug!(%agent, %error, "can't wait for rex-agent");
                return (
                    Outcome::Failed,
                    Some(clip(&format!("can't wait for rex-agent: {error}"))),
                );
            }
            Err(_) => return (Outcome::Timeout, None),
        };
        if let Some(reading) = reading {
            let _ = tokio::time::timeout(self.stderr_grace, reading).await;
        }
        let tail = std::mem::take(&mut *tail.lock().unwrap_or_else(PoisonError::into_inner));
        tracing::debug!(%agent, ?status, "rex-agent tell failed");
        (Outcome::Failed, Some(rex_failure(status, &tail)))
    }

    async fn webhook(
        &self,
        name: &WebhookName,
        agent: &AgentId,
        items: &[Outgoing],
        now: Timestamp,
    ) -> Outcome {
        let Some(webhook) = self.webhooks.get(name) else {
            tracing::debug!(webhook = %name, "no webhook of that name is configured");
            return Outcome::Failed;
        };
        let eligible: Vec<&Outgoing> = items
            .iter()
            .filter(|item| eligible(webhook, item, now))
            .collect();
        if eligible.is_empty() {
            return Outcome::Filtered;
        }
        let provider = !matches!(webhook.delivery(), WebhookDelivery::Muster { .. });
        if provider && self.pauses.paused(name, Instant::now()) {
            return Outcome::Paused;
        }
        let Request { body, headers } = request(webhook, agent, &eligible);
        let mut post = self.client.post(webhook.url().expose()).body(body);
        for (header, value) in headers {
            post = post.header(header, value);
        }
        match post.send().await {
            Ok(answer) if answer.status().is_success() => Outcome::Ok,
            Ok(answer) if answer.status() == reqwest::StatusCode::TOO_MANY_REQUESTS => {
                tracing::warn!(target = %PushTarget::Webhook(name.clone()), status = 429, "rate limited");
                if provider {
                    let retry_after = answer
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let discord = matches!(webhook.delivery(), WebhookDelivery::Discord);
                    let body = if discord {
                        answer.bytes().await.ok()
                    } else {
                        None
                    };
                    let delay = retry_delay(retry_after.as_deref(), body.as_deref());
                    self.pauses.pause(name, Instant::now() + delay);
                }
                Outcome::Failed
            }
            Ok(answer) => {
                tracing::debug!(webhook = %name, status = answer.status().as_u16(), "refused");
                Outcome::Failed
            }
            Err(error) if error.is_timeout() => Outcome::Timeout,
            Err(error) => {
                // The error's text can hold the URL: only its kind is logged.
                tracing::debug!(
                    webhook = %name,
                    connect = error.is_connect(),
                    redirect = error.is_redirect(),
                    "the request failed"
                );
                Outcome::Failed
            }
        }
    }
}

#[cfg(test)]
mod tests;
