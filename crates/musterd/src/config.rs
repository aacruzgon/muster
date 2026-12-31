//! `musterd.toml`: the server's configuration (docs/operations.md, "Configuration").
//!
//! The file is `~/.config/muster/musterd.toml`. It holds the bind address, the Tailscale
//! nodes allowed to connect, the machine-token hash file, the database URL and user, the
//! `[leases]`, `[health]` and `[push.webhook.<name>]` tables, and the notifier's batch
//! window. Unknown keys are refused, so a typo never silently leaves a setting at its
//! default. The backup settings live beside this file:
//! `muster-backup.timer` owns the exports.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::SignedDuration;
use jiff::civil::Time;
use jiff::tz::TimeZone;
use muster_core::{AgentId, Lease, LeasePolicy, NoticeKind, WebhookName};
use serde::Deserialize;

/// Where the configuration lives when `--config` isn't given.
pub const DEFAULT_CONFIG_PATH: &str = "~/.config/muster/musterd.toml";

/// The machine-token hash file when the file doesn't name one: `musterd`'s state directory
/// (docs/operations.md, "Services on the PC").
pub const DEFAULT_MACHINE_TOKENS: &str = "~/.local/state/musterd/machine-tokens.toml";

/// Where the Mac's P7 job writes its receipt, in `musterd`'s state directory
/// (docs/runbook.md, "The receipt"). The job takes the path as relative to the home
/// directory, so `musterd` looks there.
const P7_RECEIPT: &str = ".local/state/musterd/p7-receipt.json";

/// The notifier's cursor file when the file doesn't name one: `musterd`'s state directory
/// (ADR 0004).
pub const DEFAULT_NOTIFIER_CURSOR: &str = "~/.local/state/musterd/notifier-cursor";

/// The search index's directory when the file doesn't name one: `musterd`'s state directory,
/// which the hardened unit lets it write (docs/search-index.md).
pub const DEFAULT_SEARCH_INDEX: &str = "~/.local/state/musterd/search";

/// The notifier's batch window when the file doesn't set one (5 seconds).
pub const DEFAULT_NOTIFIER_BATCH: SignedDuration = SignedDuration::from_secs(5);

/// How long after a notice was made its push is still tried: the notifier gives up a push
/// of an older one (docs/notices.md, "Delivery guarantees").
pub const PUSH_RETRY_WINDOW: SignedDuration = SignedDuration::from_hours(24);

/// How often the notifier sweeps the owed pushes by default (`push.retry_every`).
pub const DEFAULT_RETRY_EVERY: SignedDuration = SignedDuration::from_mins(1);

/// The waits before each retry of a push that didn't go, by default (`push.retry_backoff`):
/// two soon, for a blip such as a webhook's restart or a Mac waking, then two that stretch
/// the five tries across the day, the last about 22 hours after the first, with time to
/// spare before [`PUSH_RETRY_WINDOW`] for a late sweep or a provider's pause.
pub const DEFAULT_RETRY_BACKOFF: [SignedDuration; 4] = [
    SignedDuration::from_mins(1),
    SignedDuration::from_mins(15),
    SignedDuration::from_hours(4),
    SignedDuration::from_hours(18),
];

/// Validated `musterd.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// The API listeners, and how the server checks peers on them.
    pub(crate) peer_check: PeerCheck,
    /// The file of machine-token hashes, by default [`DEFAULT_MACHINE_TOKENS`].
    pub machine_tokens: PathBuf,
    /// SurrealDB's address on loopback, such as `ws://127.0.0.1:8000`.
    pub database_url: String,
    /// The database user; its password comes from systemd's `LoadCredential=`.
    pub database_user: String,
    /// Lease lengths and intervals; each defaults on its own.
    pub leases: LeasePolicy,
    /// How long the notifier batches changes.
    pub notifier_batch: SignedDuration,
    /// The notifier's cursor file, by default [`DEFAULT_NOTIFIER_CURSOR`]; none when the
    /// default can't be expanded for want of a home directory, and the notifier then refuses
    /// to start.
    pub notifier_cursor: Option<PathBuf>,
    /// The search index's directory, by default [`DEFAULT_SEARCH_INDEX`]; none when the default
    /// can't be expanded for want of a home directory, and `musterd` then keeps no index.
    pub search_index: Option<PathBuf>,
    /// Host health probes.
    pub health: HealthConfig,
    /// Push adapter configuration (`[push]`).
    pub push: PushConfig,
    /// The backup service's environment file, beside this server's config.
    pub(crate) backup_env: PathBuf,
    /// The P7 job's receipt, when there is a home directory to hold it.
    pub(crate) p7_receipt: Option<PathBuf>,
}

/// The listeners and peer check after validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PeerCheck {
    Tailscale {
        bind: SocketAddrV4,
        allowed_peers: Vec<String>,
    },
    Local {
        bind: Option<SocketAddrV4>,
        socket: Option<PathBuf>,
    },
    Token {
        bind: SocketAddrV4,
    },
}

impl PeerCheck {
    pub(crate) const fn bind(&self) -> Option<SocketAddrV4> {
        match self {
            Self::Tailscale { bind, .. } | Self::Token { bind } => Some(*bind),
            Self::Local { bind, .. } => *bind,
        }
    }

    pub(crate) fn socket(&self) -> Option<&Path> {
        match self {
            Self::Local { socket, .. } => socket.as_deref(),
            _ => None,
        }
    }
}

/// The value of `peer_check` in the configuration file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PeerCheckMode {
    /// Check Tailscale peers with `WhoIs`.
    #[default]
    Tailscale,
    /// Listen on loopback, a private Unix socket, or both.
    Local,
    /// Rely on machine tokens at the configured IPv4 address.
    Token,
}

impl core::fmt::Display for PeerCheckMode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Tailscale => "tailscale",
            Self::Local => "local",
            Self::Token => "token",
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    peer_check: PeerCheckMode,
    bind: Option<SocketAddrV4>,
    allowed_peers: Option<Vec<String>>,
    socket: Option<PathBuf>,
    allow_plain_http: Option<bool>,
    #[serde(default = "default_machine_tokens")]
    machine_tokens: PathBuf,
    database_url: String,
    database_user: String,
    #[serde(default)]
    leases: LeasePolicy,
    #[serde(default = "default_notifier_batch")]
    notifier_batch: SignedDuration,
    notifier_cursor: Option<PathBuf>,
    search_index: Option<PathBuf>,
    #[serde(default)]
    health: HealthConfig,
    #[serde(default)]
    push: FilePushConfig,
}

/// `[push]` in `musterd.toml`: named webhook destinations, and when the owed pushes are
/// retried (docs/operations.md, "Configuration").
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PushConfig {
    /// Configured webhooks, keyed by their validated name (`[push.webhook.<name>]`).
    pub webhook: BTreeMap<WebhookName, WebhookConfig>,
    /// When the owed pushes are retried (`retry_every`, `retry_backoff`).
    pub retry: RetrySchedule,
}

/// When the notifier retries the owed pushes (docs/notices.md, "Delivery guarantees"): a
/// sweep every [`Self::every`], and after a push that didn't go, the wait before each retry,
/// one try after another. A push is given up after [`Self::tries`] tries: the first and one
/// retry for each wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetrySchedule {
    every: Duration,
    backoff: Vec<Duration>,
}

impl Default for RetrySchedule {
    fn default() -> Self {
        let positive = |d: SignedDuration| Duration::try_from(d).unwrap_or(Duration::ZERO);
        Self {
            every: positive(DEFAULT_RETRY_EVERY),
            backoff: DEFAULT_RETRY_BACKOFF
                .iter()
                .copied()
                .map(positive)
                .collect(),
        }
    }
}

impl RetrySchedule {
    /// A sweep every `every`, and `backoff`, the wait before each retry.
    ///
    /// # Errors
    /// [`ConfigError::NoRetryWait`] when there is no wait, and [`ConfigError::Duration`] when
    /// `every` or a wait isn't longer than zero, or when the waits, each with one sweep's
    /// interval, reach [`PUSH_RETRY_WINDOW`]: each retry can come an interval after its wait,
    /// and the next wait starts from it, so the last retry would find its push given up.
    pub fn new(every: SignedDuration, backoff: &[SignedDuration]) -> Result<Self, ConfigError> {
        let positive = |key, value: SignedDuration| {
            Duration::try_from(value)
                .ok()
                .filter(|d| !d.is_zero())
                .ok_or(ConfigError::Duration {
                    key,
                    value,
                    rule: DurationRule::NotPositive,
                })
        };
        let interval = positive("push.retry_every", every)?;
        if backoff.is_empty() {
            return Err(ConfigError::NoRetryWait);
        }
        let mut waits = Vec::with_capacity(backoff.len());
        let mut total = SignedDuration::ZERO;
        for wait in backoff {
            waits.push(positive("push.retry_backoff", *wait)?);
            total = total.saturating_add(*wait).saturating_add(every);
        }
        if total >= PUSH_RETRY_WINDOW {
            return Err(ConfigError::Duration {
                key: "push.retry_backoff",
                value: total,
                rule: DurationRule::PastRetryWindow,
            });
        }
        Ok(Self {
            every: interval,
            backoff: waits,
        })
    }

    /// How often the owed pushes are swept.
    pub const fn every(&self) -> Duration {
        self.every
    }

    /// The tries after which a push is given up: the first push and one retry per wait.
    pub fn tries(&self) -> u32 {
        u32::try_from(self.backoff.len())
            .unwrap_or(u32::MAX)
            .saturating_add(1)
    }

    /// How long a recipient's owed pushes wait after a push of them that didn't go, the one
    /// tried most now having had `tries` tries: the wait before its next try, or the sweep's
    /// interval once it has had [`Self::tries`], when the next sweep gives it up.
    pub fn wait(&self, tries: u32) -> Duration {
        usize::try_from(tries.saturating_sub(1))
            .ok()
            .and_then(|i| self.backoff.get(i))
            .copied()
            .unwrap_or(self.every)
    }
}

/// The payload format of a configured webhook (`[push.webhook.<name>]`, docs/notices.md).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WebhookFormat {
    /// Uncompressed JSON `NoticeBatch`, signed with HMAC-SHA256 (`Muster-Signature`).
    #[default]
    Muster,
    /// Slack incoming webhook JSON payload.
    Slack,
    /// Discord incoming webhook JSON payload.
    Discord,
    /// ntfy plain-text topic publish request.
    Ntfy,
}

impl WebhookFormat {
    /// The configuration spelling, such as `muster` or `ntfy`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Muster => "muster",
            Self::Slack => "slack",
            Self::Discord => "discord",
            Self::Ntfy => "ntfy",
        }
    }
}

impl core::fmt::Display for WebhookFormat {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The minimum urgency a notice must have to pass a webhook's urgency filter
/// (`min_urgency` in `[push.webhook.<name>]`, docs/notices.md).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WebhookUrgency {
    /// Both `normal` and `urgent` notices pass.
    #[default]
    Normal,
    /// Only `urgent` notices pass.
    Urgent,
}

impl WebhookUrgency {
    /// The configuration spelling, `normal` or `urgent`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Urgent => "urgent",
        }
    }
}

impl core::fmt::Display for WebhookUrgency {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated absolute `http://` or `https://` URL for a webhook destination or `ntfy`
/// `click` link. `Debug` never prints it, because provider webhook URLs and `ntfy` `auth`
/// query parameters act as credentials (docs/security.md, "Webhook destinations").
#[derive(Clone, PartialEq, Eq)]
pub struct WebhookUrl(String);

impl WebhookUrl {
    /// The URL text, for the HTTP client or the `Click` header.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl core::fmt::Debug for WebhookUrl {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("WebhookUrl(<redacted>)")
    }
}

/// A nonempty HMAC-SHA256 signing key for a `muster` webhook. `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct WebhookSecret(String);

impl WebhookSecret {
    /// The signing key's UTF-8 text, for HMAC-SHA256 signing.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl core::fmt::Debug for WebhookSecret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("WebhookSecret(<redacted>)")
    }
}

/// Format-specific settings of a configured webhook, validated against its [`WebhookFormat`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WebhookDelivery {
    /// Uncompressed JSON `NoticeBatch`, signed with HMAC-SHA256 under `secret`.
    Muster {
        /// The nonempty HMAC-SHA256 signing key.
        secret: WebhookSecret,
    },
    /// Slack incoming webhook payload.
    Slack,
    /// Discord incoming webhook payload.
    Discord,
    /// ntfy plain-text topic publish request.
    Ntfy {
        /// Optional `Click` header URL.
        click: Option<WebhookUrl>,
    },
}

impl WebhookDelivery {
    /// The webhook's format.
    pub const fn format(&self) -> WebhookFormat {
        match self {
            Self::Muster { .. } => WebhookFormat::Muster,
            Self::Slack => WebhookFormat::Slack,
            Self::Discord => WebhookFormat::Discord,
            Self::Ntfy { .. } => WebhookFormat::Ntfy,
        }
    }
}

/// Daily quiet-hours window for a webhook (docs/notices.md, "Webhook filters and quiet hours").
///
/// `start` is inclusive and `end` is exclusive in `timezone`'s local wall-clock time, with
/// `start != end`. When `start > end` (such as `23:00-08:00`), the window crosses midnight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuietHours {
    start: Time,
    end: Time,
    timezone: TimeZone,
    allow_health_fail: bool,
    allow_decision: bool,
}

impl QuietHours {
    /// The inclusive local start time (`HH:MM`).
    pub const fn start(&self) -> Time {
        self.start
    }

    /// The exclusive local end time (`HH:MM`).
    pub const fn end(&self) -> Time {
        self.end
    }

    /// The IANA time zone for local wall-clock comparison.
    pub const fn timezone(&self) -> &TimeZone {
        &self.timezone
    }

    /// Whether a `health` notice entering `fail` bypasses quiet hours.
    pub const fn allow_health_fail(&self) -> bool {
        self.allow_health_fail
    }

    /// Whether a `decision` notice bypasses quiet hours.
    pub const fn allow_decision(&self) -> bool {
        self.allow_decision
    }
}

/// One validated `[push.webhook.<name>]` table in `musterd.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookConfig {
    url: WebhookUrl,
    delivery: WebhookDelivery,
    kinds: Option<BTreeSet<NoticeKind>>,
    min_urgency: WebhookUrgency,
    quiet: Option<QuietHours>,
}

impl WebhookConfig {
    /// The destination URL.
    pub const fn url(&self) -> &WebhookUrl {
        &self.url
    }

    /// The webhook payload format.
    pub const fn format(&self) -> WebhookFormat {
        self.delivery.format()
    }

    /// The format-specific delivery settings.
    pub const fn delivery(&self) -> &WebhookDelivery {
        &self.delivery
    }

    /// The signing key for a `muster` webhook; `None` for provider formats.
    pub const fn secret(&self) -> Option<&WebhookSecret> {
        match &self.delivery {
            WebhookDelivery::Muster { secret } => Some(secret),
            _ => None,
        }
    }

    /// The `Click` header URL for an `ntfy` webhook, when configured.
    pub const fn click(&self) -> Option<&WebhookUrl> {
        match &self.delivery {
            WebhookDelivery::Ntfy { click } => click.as_ref(),
            _ => None,
        }
    }

    /// The allowlist of notice kinds, or `None` when every kind is allowed.
    pub const fn kinds(&self) -> Option<&BTreeSet<NoticeKind>> {
        self.kinds.as_ref()
    }

    /// Whether `kind` passes this webhook's `kinds` filter.
    pub fn allows_kind(&self, kind: NoticeKind) -> bool {
        self.kinds
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&kind))
    }

    /// The minimum urgency a notice must have to be pushed.
    pub const fn min_urgency(&self) -> WebhookUrgency {
        self.min_urgency
    }

    /// The configured quiet hours, or `None` for continuous delivery.
    pub const fn quiet(&self) -> Option<&QuietHours> {
        self.quiet.as_ref()
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FilePushConfig {
    webhook: BTreeMap<String, FileWebhookConfig>,
    retry_every: SignedDuration,
    retry_backoff: Vec<SignedDuration>,
}

impl Default for FilePushConfig {
    fn default() -> Self {
        Self {
            webhook: BTreeMap::new(),
            retry_every: DEFAULT_RETRY_EVERY,
            retry_backoff: DEFAULT_RETRY_BACKOFF.to_vec(),
        }
    }
}

/// The raw table, before validation. It holds the URL and secret as plain strings, so it has
/// no `Debug`: nothing can print it by mistake.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileWebhookConfig {
    url: Option<String>,
    #[serde(default)]
    format: WebhookFormat,
    secret: Option<String>,
    kinds: Option<Vec<NoticeKind>>,
    #[serde(default)]
    min_urgency: WebhookUrgency,
    quiet: Option<String>,
    quiet_timezone: Option<String>,
    quiet_allow_health_fail: Option<bool>,
    quiet_allow_decision: Option<bool>,
    click: Option<String>,
}

/// `[health]` in `musterd.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HealthConfig {
    /// The cgroup v2 directory for the SurrealDB unit.
    pub surreal_cgroup: PathBuf,
    /// Whether this host should have backups. When it should, the backup checks fail if
    /// `backup.env` or the export directory can't be read; otherwise they aren't listed.
    pub backups_expected: bool,
    /// Whether this host should receive P7 receipts. When it should, both P7 checks fail
    /// if the receipt is missing; otherwise an absent receipt leaves them unlisted.
    pub p7_expected: bool,
    /// The agents that report outside checks (docs/ci-events.md), as `<machine>:<name>`. The
    /// `reporters` check watches for them, and isn't listed while there are none.
    pub reporters: Vec<AgentId>,
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            surreal_cgroup: PathBuf::from("/sys/fs/cgroup/system.slice/muster-surreal.service"),
            backups_expected: false,
            p7_expected: false,
            reporters: Vec::new(),
        }
    }
}

fn default_machine_tokens() -> PathBuf {
    PathBuf::from(DEFAULT_MACHINE_TOKENS)
}

const fn default_notifier_batch() -> SignedDuration {
    DEFAULT_NOTIFIER_BATCH
}

/// Why `musterd.toml` could not be parsed, with raw file lines and configured values
/// redacted so webhook URLs and signing secrets never leak (docs/security.md, "Webhook
/// destinations").
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct ParseError {
    line: Option<usize>,
    column: Option<usize>,
    message: String,
}

impl core::fmt::Display for ParseError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match (self.line, self.column) {
            (Some(line), Some(column)) => {
                write!(f, "at line {line}, column {column}: {}", self.message)
            }
            _ => f.write_str(&self.message),
        }
    }
}

impl ParseError {
    fn from_toml(error: &toml::de::Error, text: &str) -> Self {
        let (line, column) = error
            .span()
            .map(|span| line_and_column(text, span.start))
            .unzip();
        Self {
            line,
            column,
            message: redact_parse_message(error.message()),
        }
    }
}

/// Why a `[push.webhook.<name>]` table can't be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WebhookError {
    /// `url` was omitted.
    #[error("requires url")]
    MissingUrl,
    /// `url` is not an absolute `http://` or `https://` URL.
    #[error("url must be an absolute http:// or https:// URL")]
    InvalidUrl,
    /// `format = "muster"` was chosen without `secret`.
    #[error("requires secret for format muster")]
    MissingSecret,
    /// `secret` is empty.
    #[error("secret must not be empty")]
    EmptySecret,
    /// `secret` was set for a provider format that authenticates through its URL instead.
    #[error("does not accept secret for format {0}")]
    UnexpectedSecret(WebhookFormat),
    /// `click` was set for a format other than `ntfy`.
    #[error("does not accept click for format {0}")]
    UnexpectedClick(WebhookFormat),
    /// `click` is not an absolute `http://` or `https://` URL.
    #[error("click must be an absolute http:// or https:// URL")]
    InvalidClickUrl,
    /// `quiet` is not `HH:MM-HH:MM` with 24-hour times from `00:00` through `23:59`.
    #[error("quiet must be HH:MM-HH:MM in 24-hour time (00:00 through 23:59)")]
    InvalidQuiet,
    /// `quiet` starts and ends at the same time.
    #[error("quiet start and end times must be distinct")]
    EqualQuietTimes,
    /// `quiet` was set without `quiet_timezone`.
    #[error("requires quiet_timezone when quiet is set")]
    MissingQuietTimezone,
    /// `quiet_timezone` is not a known IANA time zone name.
    #[error("quiet_timezone is not a valid IANA time zone")]
    InvalidQuietTimezone,
    /// `quiet_timezone` was set without `quiet`.
    #[error("cannot set quiet_timezone without quiet")]
    UnexpectedQuietTimezone,
    /// `quiet_allow_health_fail` was explicitly set without `quiet`.
    #[error("cannot set quiet_allow_health_fail without quiet")]
    UnexpectedQuietAllowHealthFail,
    /// `quiet_allow_decision` was explicitly set without `quiet`.
    #[error("cannot set quiet_allow_decision without quiet")]
    UnexpectedQuietAllowDecision,
}

/// Why a configuration can't be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// The file couldn't be read.
    #[error("can't read {}", .path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// What the operating system said.
        #[source]
        source: std::io::Error,
    },
    /// The file isn't valid `musterd.toml`: bad syntax, an unknown key, a missing key or
    /// a value of the wrong type.
    #[error("invalid configuration in {}", .path.display())]
    Parse {
        /// The file.
        path: PathBuf,
        /// What is wrong, with raw snippets and values redacted.
        #[source]
        source: ParseError,
    },
    /// `allowed_peers` is empty, so no peer could connect.
    #[error("allowed_peers is empty")]
    NoAllowedPeers,
    /// The peer-check mode requires a configuration key.
    #[error("{key} is required in {mode} mode")]
    MissingPeerKey {
        /// The selected mode.
        mode: PeerCheckMode,
        /// The absent key.
        key: &'static str,
    },
    /// A listener or peer setting belongs to a different mode.
    #[error("{key} is not supported in {mode} mode")]
    UnexpectedPeerKey {
        /// The selected mode.
        mode: PeerCheckMode,
        /// The key that was set.
        key: &'static str,
    },
    /// Neither of the local API listeners is configured.
    #[error("local mode needs bind, socket, or both")]
    NoLocalListener,
    /// A local-mode bind outside the one supported loopback address.
    #[error("local mode must bind 127.0.0.1, got {0}")]
    LocalBind(Ipv4Addr),
    /// Token mode cannot bind an address that listens on every interface.
    #[error("token mode cannot bind 0.0.0.0")]
    UnspecifiedBind,
    /// Plain HTTP on a non-loopback address needs explicit consent.
    #[error("token mode needs allow_plain_http = true to bind {0}")]
    PlainHttp(Ipv4Addr),
    /// A Unix socket needs an absolute path and a filename.
    #[error("socket must be an absolute path to a file, got {}", .0.display())]
    SocketPath(PathBuf),
    /// `bind` is not an address `musterd` may listen on.
    #[error(transparent)]
    BindAddress(#[from] BindAddressError),
    /// A path starts with `~/` and there is no home directory to expand it with.
    #[error("{} starts with ~/ but HOME isn't set", .0.display())]
    NoHome(PathBuf),
    /// A duration that can't work: `leases.lease` outside a lease's bounds
    /// ([`Lease::MIN`] to [`Lease::MAX`]), or an interval or batch window that isn't
    /// longer than zero.
    #[error("{key} is {value}: {rule}")]
    Duration {
        /// The key, such as `leases.reaper_interval`.
        key: &'static str,
        /// Its value.
        value: SignedDuration,
        /// The rule it breaks.
        rule: DurationRule,
    },
    /// `push.retry_backoff` names no wait: a push that didn't go must be tried again.
    #[error("push.retry_backoff is empty: it must name at least one wait")]
    NoRetryWait,
    /// A `[push.webhook.<name>]` table name isn't a valid [`WebhookName`].
    #[error("invalid webhook name: must be 1 to 64 ASCII letters, digits, - and _")]
    InvalidWebhookName,
    /// A `[push.webhook.<name>]` table broke a configuration rule.
    #[error("webhook:{name} {reason}")]
    Webhook {
        /// The webhook's validated name.
        name: WebhookName,
        /// The rule it broke.
        reason: WebhookError,
    },
}

/// The rule a configured duration breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DurationRule {
    /// A default lease must be one a claimer could ask for, from [`Lease::MIN`] to
    /// [`Lease::MAX`].
    #[error("a lease is from 1s to 24h")]
    LeaseBounds,
    /// An interval or a batch window must be longer than zero.
    #[error("it must be longer than zero")]
    NotPositive,
    /// The renewal interval must be shorter than the lease, or a worker that renews on
    /// time still loses its claim between renewals.
    #[error("it must be shorter than leases.lease")]
    NotShorterThanLease,
    /// `leases.warn_before` must be shorter than the lease less one renewal interval, so a
    /// lease renewed on time never warns.
    #[error("it must be shorter than leases.lease less leases.renew_every")]
    WarnsARenewedLease,
    /// `leases.warn_before` must be more than four reaper intervals, so the reaper's check
    /// warns before it fails (docs/operations.md, "Configuration").
    #[error("it must be more than four times leases.reaper_interval")]
    NotOverFourReaperIntervals,
    /// `push.retry_backoff`'s waits, each with one `push.retry_every`, must add up to less
    /// than a day, [`PUSH_RETRY_WINDOW`]: each retry can come an interval after its wait, so
    /// otherwise the last retry would find its push given up.
    #[error("the waits, each with one push.retry_every, must add up to less than 24h")]
    PastRetryWindow,
}

impl FilePushConfig {
    fn validate(self) -> Result<PushConfig, ConfigError> {
        let mut webhook = BTreeMap::new();
        for (raw_name, table) in self.webhook {
            let name: WebhookName = raw_name
                .parse()
                .map_err(|_| ConfigError::InvalidWebhookName)?;
            let validated = table.validate().map_err(|reason| ConfigError::Webhook {
                name: name.clone(),
                reason,
            })?;
            webhook.insert(name, validated);
        }
        Ok(PushConfig {
            webhook,
            retry: RetrySchedule::new(self.retry_every, &self.retry_backoff)?,
        })
    }
}

impl FileWebhookConfig {
    fn validate(self) -> Result<WebhookConfig, WebhookError> {
        let raw_url = self.url.ok_or(WebhookError::MissingUrl)?;
        let url = parse_webhook_url(&raw_url).ok_or(WebhookError::InvalidUrl)?;

        let delivery = match self.format {
            WebhookFormat::Muster => {
                if self.click.is_some() {
                    return Err(WebhookError::UnexpectedClick(WebhookFormat::Muster));
                }
                let secret = self.secret.ok_or(WebhookError::MissingSecret)?;
                if secret.is_empty() {
                    return Err(WebhookError::EmptySecret);
                }
                WebhookDelivery::Muster {
                    secret: WebhookSecret(secret),
                }
            }
            WebhookFormat::Slack => {
                if self.secret.is_some() {
                    return Err(WebhookError::UnexpectedSecret(WebhookFormat::Slack));
                }
                if self.click.is_some() {
                    return Err(WebhookError::UnexpectedClick(WebhookFormat::Slack));
                }
                WebhookDelivery::Slack
            }
            WebhookFormat::Discord => {
                if self.secret.is_some() {
                    return Err(WebhookError::UnexpectedSecret(WebhookFormat::Discord));
                }
                if self.click.is_some() {
                    return Err(WebhookError::UnexpectedClick(WebhookFormat::Discord));
                }
                WebhookDelivery::Discord
            }
            WebhookFormat::Ntfy => {
                if self.secret.is_some() {
                    return Err(WebhookError::UnexpectedSecret(WebhookFormat::Ntfy));
                }
                let click = self
                    .click
                    .map(|raw| parse_webhook_url(&raw).ok_or(WebhookError::InvalidClickUrl))
                    .transpose()?;
                WebhookDelivery::Ntfy { click }
            }
        };

        let quiet = match self.quiet {
            None => {
                if self.quiet_timezone.is_some() {
                    return Err(WebhookError::UnexpectedQuietTimezone);
                }
                if self.quiet_allow_health_fail.is_some() {
                    return Err(WebhookError::UnexpectedQuietAllowHealthFail);
                }
                if self.quiet_allow_decision.is_some() {
                    return Err(WebhookError::UnexpectedQuietAllowDecision);
                }
                None
            }
            Some(raw_quiet) => {
                let (start, end) = parse_quiet_window(&raw_quiet)?;
                let raw_tz = self
                    .quiet_timezone
                    .ok_or(WebhookError::MissingQuietTimezone)?;
                let timezone = parse_iana_timezone(&raw_tz)?;
                Some(QuietHours {
                    start,
                    end,
                    timezone,
                    allow_health_fail: self.quiet_allow_health_fail.unwrap_or(false),
                    allow_decision: self.quiet_allow_decision.unwrap_or(false),
                })
            }
        };

        let kinds = self.kinds.map(|list| list.into_iter().collect());

        Ok(WebhookConfig {
            url,
            delivery,
            kinds,
            min_urgency: self.min_urgency,
            quiet,
        })
    }
}

/// A webhook's URL, checked as the HTTP client will read it: `url::Url`, the parser reqwest
/// posts with, so what is accepted is what is posted (K15's audit). An absolute `http://` or
/// `https://` URL with a host, and a port other than 0 if it names one; no whitespace,
/// control character or backslash, which the parser would quietly rewrite (a `\\` becomes
/// `/`). A non-ASCII host is accepted, as the parser's IDNA form.
fn parse_webhook_url(raw: &str) -> Option<WebhookUrl> {
    if raw
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return None;
    }
    // The parser is lenient where the WHATWG rules are (`http:host`, `https:///path` read as
    // a host): the text itself must say `scheme://authority`, with one fragment at most.
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    if rest.is_empty() || rest.starts_with('/') || raw.matches('#').count() > 1 {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if url.host_str().is_none_or(str::is_empty) || url.port() == Some(0) {
        return None;
    }
    Some(WebhookUrl(raw.to_owned()))
}

fn parse_quiet_window(raw: &str) -> Result<(Time, Time), WebhookError> {
    let (start_str, end_str) = raw.split_once('-').ok_or(WebhookError::InvalidQuiet)?;
    let start = parse_quiet_time(start_str).ok_or(WebhookError::InvalidQuiet)?;
    let end = parse_quiet_time(end_str).ok_or(WebhookError::InvalidQuiet)?;
    if start == end {
        return Err(WebhookError::EqualQuietTimes);
    }
    Ok((start, end))
}

fn parse_quiet_time(raw: &str) -> Option<Time> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    if !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return None;
    }
    let hour = (bytes[0] - b'0') * 10 + (bytes[1] - b'0');
    let minute = (bytes[3] - b'0') * 10 + (bytes[4] - b'0');
    if hour > 23 || minute > 59 {
        return None;
    }
    Time::new(i8::try_from(hour).ok()?, i8::try_from(minute).ok()?, 0, 0).ok()
}

fn parse_iana_timezone(name: &str) -> Result<TimeZone, WebhookError> {
    if name.is_empty() {
        return Err(WebhookError::InvalidQuietTimezone);
    }
    let tz = TimeZone::get(name).map_err(|_| WebhookError::InvalidQuietTimezone)?;
    if tz.iana_name() != Some(name) {
        return Err(WebhookError::InvalidQuietTimezone);
    }
    Ok(tz)
}

fn line_and_column(text: &str, byte_offset: usize) -> (usize, usize) {
    let mut offset = byte_offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let prefix = &text[..offset];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let column = prefix[line_start..].chars().count() + 1;
    (line, column)
}

/// Replaces any configured value or URL that `toml` or `serde` may embed in an error
/// message while keeping key names, structural diagnostics, and expected types/variants.
fn redact_parse_message(raw: &str) -> String {
    let text = redact_double_quoted(raw);
    let text = redact_serde_unexpected(&text);
    let text = redact_backtick_after(&text, "unknown variant ");
    let text = redact_backtick_after(&text, "found ");
    let text = redact_single_quoted_tokens(&text);
    redact_urls(&text)
}

fn redact_double_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch != '"' {
            out.push(ch);
            continue;
        }
        out.push_str("\"<redacted>\"");
        let mut escaped = false;
        for inner in chars.by_ref() {
            if escaped {
                escaped = false;
            } else if inner == '\\' {
                escaped = true;
            } else if inner == '"' {
                break;
            }
        }
    }
    out
}

fn redact_serde_unexpected(input: &str) -> String {
    const SAFE_UNEXPECTED: &[&str] = &[
        "byte array",
        "bytes",
        "unit value",
        "option value",
        "newtype struct",
        "sequence",
        "map",
        "unit variant",
        "newtype variant",
        "tuple variant",
        "struct variant",
    ];
    const VALUE_KINDS: &[&str] = &[
        "string",
        "integer",
        "floating point",
        "boolean",
        "character",
    ];

    for prefix in ["invalid type: ", "invalid value: "] {
        if let Some(start) = input.find(prefix) {
            let value_start = start + prefix.len();
            let rest = &input[value_start..];
            let (unexpected, suffix) = rest
                .find(", expected")
                .map_or((rest, ""), |idx| rest.split_at(idx));
            let replacement = if SAFE_UNEXPECTED.contains(&unexpected) {
                unexpected.to_owned()
            } else if let Some(kind) = VALUE_KINDS.iter().find(|&&kind| {
                unexpected == kind
                    || unexpected
                        .strip_prefix(kind)
                        .is_some_and(|tail| tail.starts_with(' '))
            }) {
                format!("{kind} <redacted>")
            } else {
                "<redacted>".to_owned()
            };
            return format!("{}{prefix}{replacement}{suffix}", &input[..start]);
        }
    }
    input.to_owned()
}

fn redact_backtick_after(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(prefix) {
        let after_prefix = pos + prefix.len();
        out.push_str(&rest[..after_prefix]);
        rest = &rest[after_prefix..];
        if let Some(tail) = rest.strip_prefix('`') {
            out.push_str("<redacted>");
            rest = tail.find('`').map_or("", |end| &tail[end + 1..]);
        }
    }
    out.push_str(rest);
    out
}

fn redact_single_quoted_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let boundary = i == 0 || matches!(bytes[i - 1], b' ' | b':' | b',' | b'(' | b'[');
        if bytes[i] == b'\'' && boundary {
            let mut j = i + 1;
            let mut escaped = false;
            let mut closed = false;
            while j < bytes.len() {
                if escaped {
                    escaped = false;
                } else if bytes[j] == b'\\' {
                    escaped = true;
                } else if bytes[j] == b'\'' {
                    closed = true;
                    break;
                }
                j += 1;
            }
            if closed {
                out.push_str("'<redacted>'");
                i = j + 1;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_urls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let next_pos = lower
            .find("http://")
            .into_iter()
            .chain(lower.find("https://"))
            .min();
        let Some(pos) = next_pos else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        out.push_str("<redacted-url>");
        let after = &rest[pos..];
        let end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '`' | '"' | '\'' | ',' | ')' | ']' | ';')
            })
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out
}

impl FileConfig {
    fn check_bind_address(&self, ip: Ipv4Addr) -> Result<(), ConfigError> {
        match self.peer_check {
            PeerCheckMode::Tailscale => check_bind_address(ip).map_err(ConfigError::from),
            PeerCheckMode::Local if ip != Ipv4Addr::LOCALHOST => Err(ConfigError::LocalBind(ip)),
            PeerCheckMode::Token if ip.is_unspecified() => Err(ConfigError::UnspecifiedBind),
            PeerCheckMode::Token if !ip.is_loopback() && self.allow_plain_http != Some(true) => {
                Err(ConfigError::PlainHttp(ip))
            }
            _ => Ok(()),
        }
    }

    fn take_peer_check(&mut self, home: Option<&Path>) -> Result<PeerCheck, ConfigError> {
        use PeerCheckMode::{Local, Tailscale, Token};

        let mode = self.peer_check;
        for (key, unexpected) in [
            (
                "allowed_peers",
                self.allowed_peers.is_some() && mode != Tailscale,
            ),
            ("socket", self.socket.is_some() && mode != Local),
            (
                "allow_plain_http",
                self.allow_plain_http.is_some() && mode != Token,
            ),
        ] {
            if unexpected {
                return Err(ConfigError::UnexpectedPeerKey { mode, key });
            }
        }

        if let Some(bind) = self.bind {
            self.check_bind_address(*bind.ip())?;
        }

        let required = |key| ConfigError::MissingPeerKey { mode, key };
        let required_bind = || self.bind.ok_or_else(|| required("bind"));
        match mode {
            Tailscale => {
                let bind = required_bind()?;
                let allowed_peers = self
                    .allowed_peers
                    .take()
                    .ok_or_else(|| required("allowed_peers"))?;
                if allowed_peers.is_empty() {
                    return Err(ConfigError::NoAllowedPeers);
                }
                Ok(PeerCheck::Tailscale {
                    bind,
                    allowed_peers,
                })
            }
            Local => {
                let socket = self
                    .socket
                    .as_deref()
                    .map(|path| expand_home(path, home))
                    .transpose()?;
                if let Some(path) = &socket
                    && (!path.is_absolute() || path.file_name().is_none())
                {
                    return Err(ConfigError::SocketPath(path.clone()));
                }
                if self.bind.is_none() && socket.is_none() {
                    return Err(ConfigError::NoLocalListener);
                }
                Ok(PeerCheck::Local {
                    bind: self.bind,
                    socket,
                })
            }
            Token => Ok(PeerCheck::Token {
                bind: required_bind()?,
            }),
        }
    }
}

impl Config {
    /// Parses and validates `text`. `home` expands paths starting with `~/`.
    ///
    /// # Errors
    /// When the text isn't valid configuration for the selected mode, or a `~/` path
    /// has no home to expand with.
    pub fn parse(text: &str, path: &Path, home: Option<&Path>) -> Result<Self, ConfigError> {
        let mut file: FileConfig = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source: ParseError::from_toml(&source, text),
        })?;
        let peer_check = file.take_peer_check(home)?;
        let push = file.push.validate()?;
        let config = Self {
            peer_check,
            machine_tokens: expand_home(&file.machine_tokens, home)?,
            database_url: file.database_url,
            database_user: file.database_user,
            leases: file.leases,
            notifier_batch: file.notifier_batch,
            notifier_cursor: match &file.notifier_cursor {
                Some(path) => Some(expand_home(path, home)?),
                None => expand_home(Path::new(DEFAULT_NOTIFIER_CURSOR), home).ok(),
            },
            search_index: match &file.search_index {
                Some(path) => Some(expand_home(path, home)?),
                None => expand_home(Path::new(DEFAULT_SEARCH_INDEX), home).ok(),
            },
            health: HealthConfig {
                surreal_cgroup: expand_home(&file.health.surreal_cgroup, home)?,
                ..file.health
            },
            push,
            backup_env: path.with_file_name("backup.env"),
            p7_receipt: home.map(|home| home.join(P7_RECEIPT)),
        };
        config.check_durations()?;
        Ok(config)
    }

    /// Refuses durations the server can't run with: a default lease that no claimer could
    /// ask for, a zero or negative interval (a reaper or notifier that never waits), and a
    /// renewal interval as long as the lease or longer.
    fn check_durations(&self) -> Result<(), ConfigError> {
        if Lease::new(self.leases.lease).is_err() {
            return Err(ConfigError::Duration {
                key: "leases.lease",
                value: self.leases.lease,
                rule: DurationRule::LeaseBounds,
            });
        }
        for (key, value) in [
            ("leases.renew_every", self.leases.renew_every),
            ("leases.reaper_interval", self.leases.reaper_interval),
            ("notifier_batch", self.notifier_batch),
        ] {
            if !value.is_positive() {
                return Err(ConfigError::Duration {
                    key,
                    value,
                    rule: DurationRule::NotPositive,
                });
            }
        }
        if self.leases.renew_every >= self.leases.lease {
            return Err(ConfigError::Duration {
                key: "leases.renew_every",
                value: self.leases.renew_every,
                rule: DurationRule::NotShorterThanLease,
            });
        }
        let warn = self.leases.warn_before();
        let rule = if !warn.is_positive() {
            Some(DurationRule::NotPositive)
        } else if warn >= self.leases.lease - self.leases.renew_every {
            Some(DurationRule::WarnsARenewedLease)
        } else if warn <= self.leases.reaper_interval.saturating_mul(4) {
            Some(DurationRule::NotOverFourReaperIntervals)
        } else {
            None
        };
        if let Some(rule) = rule {
            return Err(ConfigError::Duration {
                key: "leases.warn_before",
                value: warn,
                rule,
            });
        }
        Ok(())
    }

    /// Reads and validates the file at `path` (a leading `~/` is the home directory, from
    /// `$HOME`).
    ///
    /// # Errors
    /// When the file can't be read or [`Config::parse`] refuses it.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let home = home_dir();
        let path = expand_home(path, home.as_deref())?;
        let text = std::fs::read_to_string(&path).map_err(|source| ConfigError::Read {
            path: path.clone(),
            source,
        })?;
        Self::parse(&text, &path, home.as_deref())
    }
}

/// `$HOME`, if it is set and not empty.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// `path` with a leading `~/` replaced by `home`.
///
/// # Errors
/// [`ConfigError::NoHome`] when `path` starts with `~/` and `home` is `None`.
pub fn expand_home(path: &Path, home: Option<&Path>) -> Result<PathBuf, ConfigError> {
    match path.strip_prefix("~") {
        Ok(rest) => match home {
            Some(home) => Ok(home.join(rest)),
            None => Err(ConfigError::NoHome(path.to_owned())),
        },
        Err(_) => Ok(path.to_owned()),
    }
}

/// An address `musterd` refuses to listen on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
#[error("{0} is neither in Tailscale's range 100.64.0.0/10 nor 127.0.0.1")]
pub struct BindAddressError(pub Ipv4Addr);

/// Refuses an address that isn't in Tailscale's range, `100.64.0.0/10`, or `127.0.0.1` (for
/// tests). `IP_FREEBIND` binds any IPv4 address without an error, a typo included, so the
/// check is what keeps a mistyped address from binding silently while nothing connects
/// (docs/topology.md, "Addresses and ports"; spike P0.9). `0.0.0.0` is refused: `musterd`
/// never listens on every interface.
///
/// # Errors
/// [`BindAddressError`] for any other address.
pub fn check_bind_address(ip: Ipv4Addr) -> Result<(), BindAddressError> {
    let [first, second, ..] = ip.octets();
    // 100.64.0.0/10 is 100.64.0.0 to 100.127.255.255.
    let tailnet = first == 100 && (64..=127).contains(&second);
    if tailnet || ip == Ipv4Addr::LOCALHOST {
        Ok(())
    } else {
        Err(BindAddressError(ip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use proptest::test_runner::{Config as ProptestConfig, RngAlgorithm, RngSeed};

    const FULL: &str = r#"
bind = "100.64.0.1:7070"
allowed_peers = ["host-b", "host-a"]
machine_tokens = "/home/me/.local/state/musterd/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
notifier_batch = "PT10S"

[leases]
lease = "PT20M"
"#;

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, Path::new("musterd.toml"), Some(Path::new("/home/me")))
    }

    /// The retry's defaults: a sweep a minute, and waits of 1 and 15 minutes, 4 and 18 hours,
    /// so the fifth and last try comes about 22 hours after the first, inside the day's
    /// window with an interval to spare.
    #[test]
    fn the_retry_schedule_defaults_to_five_tries_across_the_day() {
        let retry = parse(FULL).unwrap().push.retry;
        assert_eq!(retry, RetrySchedule::default());
        let minute = Duration::from_secs(60);
        assert_eq!(retry.every(), minute);
        assert_eq!(retry.tries(), 5);
        let waits: Vec<Duration> = (1..=5).map(|tries| retry.wait(tries)).collect();
        assert_eq!(
            waits,
            [minute, minute * 15, minute * 240, minute * 1080, minute]
        );
        let last: Duration = (1..retry.tries()).map(|tries| retry.wait(tries)).sum();
        assert_eq!(last, minute * (1 + 15 + 240 + 1080));
        assert!(last + retry.every() < PUSH_RETRY_WINDOW.unsigned_abs());
        // Each retry can come a sweep late: the last still comes inside the day.
        let late = retry.every() * (retry.tries() - 1);
        assert!(last + late < PUSH_RETRY_WINDOW.unsigned_abs());
        // The defaults pass the checks a file's values do.
        assert_eq!(
            RetrySchedule::new(DEFAULT_RETRY_EVERY, &DEFAULT_RETRY_BACKOFF).unwrap(),
            retry
        );
    }

    /// `[push]` sets the interval and the waits, and the number of waits sets the tries.
    #[test]
    fn the_retry_schedule_is_read_from_push() {
        let text = format!(
            "{FULL}\n[push]\nretry_every = \"PT30S\"\nretry_backoff = [\"PT2M\", \"PT1H\"]\n"
        );
        let retry = parse(&text).unwrap().push.retry;
        assert_eq!(retry.every(), Duration::from_secs(30));
        assert_eq!(retry.tries(), 3);
        assert_eq!(retry.wait(1), Duration::from_secs(120));
        assert_eq!(retry.wait(2), Duration::from_secs(3600));
        assert_eq!(retry.wait(3), Duration::from_secs(30));
    }

    /// A schedule that can't work is refused at startup: an interval or a wait that isn't
    /// longer than zero, no wait at all, or waits that with one interval each reach the day
    /// after which a push is given up.
    #[test]
    fn a_retry_schedule_that_cant_work_is_refused() {
        for (lines, key, want) in [
            (
                "retry_every = \"PT0S\"",
                "push.retry_every",
                DurationRule::NotPositive,
            ),
            (
                "retry_every = \"-PT1M\"",
                "push.retry_every",
                DurationRule::NotPositive,
            ),
            (
                "retry_backoff = [\"PT1M\", \"PT0S\"]",
                "push.retry_backoff",
                DurationRule::NotPositive,
            ),
            (
                "retry_backoff = [\"PT12H\", \"PT12H\"]",
                "push.retry_backoff",
                DurationRule::PastRetryWindow,
            ),
            (
                "retry_backoff = [\"PT23H59M\"]",
                "push.retry_backoff",
                DurationRule::PastRetryWindow,
            ),
            (
                "retry_every = \"PT2H\"\nretry_backoff = [\"PT1M\", \"PT22H\"]",
                "push.retry_backoff",
                DurationRule::PastRetryWindow,
            ),
            // Each retry comes at the first sweep after its wait, up to an interval late, and
            // the next wait starts from it: four retries can come four intervals late, so the
            // last would find its push given up (19 h 3 min of waits and 8 h of sweeps).
            (
                "retry_every = \"PT2H\"\nretry_backoff = [\"PT1M\", \"PT1M\", \"PT1M\", \"PT19H\"]",
                "push.retry_backoff",
                DurationRule::PastRetryWindow,
            ),
        ] {
            let err = parse(&format!("{FULL}\n[push]\n{lines}\n")).unwrap_err();
            let ConfigError::Duration { key: got, rule, .. } = &err else {
                panic!("{lines}: {err:?}");
            };
            assert_eq!((*got, *rule), (key, want), "{lines}");
            assert!(err.to_string().starts_with(&format!("{key} is ")), "{err}");
        }
        // The messages docs/operations.md quotes.
        let message = |lines: &str| {
            parse(&format!("{FULL}\n[push]\n{lines}\n"))
                .unwrap_err()
                .to_string()
        };
        assert!(matches!(
            parse(&format!("{FULL}\n[push]\nretry_backoff = []\n")),
            Err(ConfigError::NoRetryWait)
        ));
        assert_eq!(
            message("retry_backoff = []"),
            "push.retry_backoff is empty: it must name at least one wait"
        );
        assert_eq!(
            message("retry_every = \"PT0S\""),
            "push.retry_every is PT0S: it must be longer than zero"
        );
        assert_eq!(
            message("retry_backoff = [\"PT1M\", \"PT15M\", \"PT4H\", \"PT19H40M\"]"),
            "push.retry_backoff is PT24H: the waits, each with one push.retry_every, must add up \
             to less than 24h"
        );
        // Just short of the day is allowed.
        let text = format!("{FULL}\n[push]\nretry_backoff = [\"PT23H58M\"]\n");
        assert_eq!(parse(&text).unwrap().push.retry.tries(), 2);
    }

    #[test]
    fn health_cgroup_defaults_and_can_be_overridden() {
        let defaults = parse(FULL).unwrap();
        assert_eq!(
            defaults.health.surreal_cgroup,
            Path::new("/sys/fs/cgroup/system.slice/muster-surreal.service"),
        );
        let custom = parse(&format!(
            "{FULL}\n[health]\nsurreal_cgroup = \"~/test-cgroup\""
        ))
        .unwrap();
        assert_eq!(
            custom.health.surreal_cgroup,
            Path::new("/home/me/test-cgroup")
        );
        assert!(matches!(
            parse(&format!(
                "{FULL}\n[health]\nsurreal_cgroups = \"/elsewhere\""
            )),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn backups_are_expected_only_when_the_health_table_says_so() {
        assert!(!parse(FULL).unwrap().health.backups_expected);
        let expected = parse(&format!("{FULL}\n[health]\nbackups_expected = true")).unwrap();
        assert!(expected.health.backups_expected);
        // The other keys of the table keep their defaults.
        assert_eq!(
            expected.health.surreal_cgroup,
            HealthConfig::default().surreal_cgroup
        );
    }

    #[test]
    fn p7_receipts_are_expected_independently_of_hourly_backups() {
        assert!(!parse(FULL).unwrap().health.p7_expected);
        let backups = parse(&format!("{FULL}\n[health]\nbackups_expected = true")).unwrap();
        assert!(!backups.health.p7_expected);
        let p7 = parse(&format!("{FULL}\n[health]\np7_expected = true")).unwrap();
        assert!(p7.health.p7_expected);
        assert!(!p7.health.backups_expected);
    }

    #[test]
    fn the_reporters_to_watch_for_are_agents_and_none_by_default() {
        assert_eq!(parse(FULL).unwrap().health.reporters, []);
        let of = |list: &str| parse(&format!("{FULL}\n[health]\nreporters = {list}"));
        let named = of(r#"["pc:ci-reporter", "mac:ci-reporter"]"#).unwrap();
        let named: Vec<String> = named
            .health
            .reporters
            .iter()
            .map(AgentId::to_string)
            .collect();
        assert_eq!(named, ["pc:ci-reporter", "mac:ci-reporter"]);
        for wrong in [r#""pc:ci-reporter""#, r#"["ci-reporter"]"#, r#"["pc:"]"#] {
            assert!(
                matches!(of(wrong), Err(ConfigError::Parse { .. })),
                "{wrong}"
            );
        }
    }

    #[test]
    fn a_complete_file_is_read_and_a_partial_leases_table_keeps_its_other_defaults() {
        let c = parse(FULL).unwrap();
        assert_eq!(
            c.peer_check,
            PeerCheck::Tailscale {
                bind: "100.64.0.1:7070".parse().unwrap(),
                allowed_peers: vec!["host-b".into(), "host-a".into()],
            }
        );
        assert_eq!(
            c.machine_tokens,
            Path::new("/home/me/.local/state/musterd/machine-tokens.toml")
        );
        assert_eq!(c.database_url, "ws://127.0.0.1:8000");
        assert_eq!(c.database_user, "musterd");
        assert_eq!(c.notifier_batch, SignedDuration::from_secs(10));
        assert_eq!(c.leases.lease, SignedDuration::from_mins(20));
        // docs/operations.md: renewal every 5 minutes, reaper every 30 seconds.
        assert_eq!(c.leases.renew_every, SignedDuration::from_mins(5));
        assert_eq!(c.leases.reaper_interval, SignedDuration::from_secs(30));
    }

    #[test]
    fn leases_and_the_notifier_batch_default_when_absent() {
        let text = FULL
            .replace("notifier_batch = \"PT10S\"\n", "")
            .replace("[leases]\nlease = \"PT20M\"\n", "");
        let c = parse(&text).unwrap();
        assert_eq!(c.leases, LeasePolicy::default());
        assert_eq!(c.leases.lease, SignedDuration::from_mins(15));
        assert_eq!(c.notifier_batch, SignedDuration::from_secs(5));
    }

    #[test]
    fn unknown_keys_are_refused_at_the_top_and_in_leases() {
        let top = format!("{FULL}\nbackup_dir = \"/x\"\n");
        let err = parse(&top).unwrap_err();
        assert!(matches!(&err, ConfigError::Parse { .. }), "{err:?}");
        assert!(
            std::error::Error::source(&err)
                .unwrap()
                .to_string()
                .contains("backup_dir")
        );

        let nested = FULL.replace(
            "lease = \"PT20M\"",
            "lease = \"PT20M\"\nlease_time = \"PT1M\"",
        );
        let err = parse(&nested).unwrap_err();
        assert!(
            std::error::Error::source(&err)
                .unwrap()
                .to_string()
                .contains("lease_time")
        );
    }

    #[test]
    fn each_required_key_is_required() {
        for key in ["bind", "allowed_peers", "database_url", "database_user"] {
            let text = FULL
                .lines()
                .filter(|line| !line.starts_with(key))
                .collect::<Vec<_>>()
                .join(
                    "
",
                );
            let err = parse(&text).unwrap_err();
            match &err {
                ConfigError::MissingPeerKey {
                    mode: PeerCheckMode::Tailscale,
                    key: missing,
                } => {
                    assert_eq!(key, *missing);
                }
                ConfigError::Parse { source, .. } => assert!(source.to_string().contains(key)),
                _ => panic!("{key}: {err:?}"),
            }
        }
    }

    #[test]
    fn a_duration_the_server_cant_run_with_is_refused() {
        for (key, line, want) in [
            (
                "leases.lease",
                "lease = \"PT0S\"",
                DurationRule::LeaseBounds,
            ),
            (
                "leases.lease",
                "lease = \"-PT20M\"",
                DurationRule::LeaseBounds,
            ),
            (
                "leases.lease",
                "lease = \"PT25H\"",
                DurationRule::LeaseBounds,
            ),
            (
                "leases.renew_every",
                "renew_every = \"PT0S\"",
                DurationRule::NotPositive,
            ),
            (
                "leases.reaper_interval",
                "reaper_interval = \"PT0S\"",
                DurationRule::NotPositive,
            ),
            (
                "leases.reaper_interval",
                "reaper_interval = \"-PT30S\"",
                DurationRule::NotPositive,
            ),
        ] {
            let text = FULL.replace("lease = \"PT20M\"", line);
            let err = parse(&text).unwrap_err();
            let ConfigError::Duration { key: got, rule, .. } = &err else {
                panic!("{line}: {err:?}");
            };
            assert_eq!((*got, *rule), (key, want), "{line}");
            assert!(err.to_string().starts_with(&format!("{key} is ")), "{err}");
        }
        for batch in ["PT0S", "-PT5S"] {
            let text = FULL.replace("\"PT10S\"", &format!("\"{batch}\""));
            assert!(
                matches!(
                    parse(&text),
                    Err(ConfigError::Duration {
                        key: "notifier_batch",
                        ..
                    })
                ),
                "{batch}"
            );
        }
        // The bounds themselves are allowed.
        for line in [
            "lease = \"PT1S\"\nrenew_every = \"PT0.5S\"\nreaper_interval = \"PT0.1S\"\n\
             warn_before = \"PT0.45S\"",
            "lease = \"PT24H\"",
        ] {
            parse(&FULL.replace("lease = \"PT20M\"", line)).unwrap();
        }
    }

    /// `warn_before` defaults to one renewal interval, must be longer than zero, shorter
    /// than the lease less one renewal interval (so a lease renewed on time never warns),
    /// and more than four reaper intervals (so the reaper's check warns before it fails).
    #[test]
    fn the_lease_warning_is_bounded_by_the_lease_and_the_reaper() {
        let with = |line: &str| FULL.replace("lease = \"PT20M\"", line);
        let c = parse(&with("lease = \"PT20M\"")).unwrap();
        assert_eq!(c.leases.warn_before(), c.leases.renew_every);
        let c = parse(&with("lease = \"PT20M\"\nwarn_before = \"PT3M\"")).unwrap();
        assert_eq!(c.leases.warn_before(), SignedDuration::from_mins(3));
        for (line, rule) in [
            ("warn_before = \"PT0S\"", DurationRule::NotPositive),
            // The lease less one renewal (5m) is 15m: 15m is too long, 14m59s is fine.
            ("warn_before = \"PT15M\"", DurationRule::WarnsARenewedLease),
            // Four reaper intervals of 30s are 2m: 2m is too short, 2m1s is fine.
            (
                "warn_before = \"PT1M59S\"",
                DurationRule::NotOverFourReaperIntervals,
            ),
            (
                "warn_before = \"PT2M\"",
                DurationRule::NotOverFourReaperIntervals,
            ),
            // The default, one renewal interval, can break either bound too.
            ("renew_every = \"PT10M\"", DurationRule::WarnsARenewedLease),
            (
                "renew_every = \"PT2M\"",
                DurationRule::NotOverFourReaperIntervals,
            ),
            // Four of these don't fit in a duration.
            (
                "reaper_interval = \"PT3000000000000000000S\"",
                DurationRule::NotOverFourReaperIntervals,
            ),
        ] {
            let err = parse(&with(&format!("lease = \"PT20M\"\n{line}"))).unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Duration { key: "leases.warn_before", rule: r, .. } if r == rule
                ),
                "{line}: {err:?}"
            );
        }
        for line in [
            "warn_before = \"PT14M59S\"",
            "warn_before = \"PT2M1S\"",
            "renew_every = \"PT2M1S\"",
        ] {
            parse(&with(&format!("lease = \"PT20M\"\n{line}"))).unwrap();
        }
    }

    #[test]
    fn the_renewal_interval_must_be_shorter_than_the_lease() {
        for line in [
            // As long as the lease.
            "lease = \"PT20M\"\nrenew_every = \"PT20M\"",
            // Longer.
            "lease = \"PT20M\"\nrenew_every = \"PT21M\"",
            // A short lease with the default renewal, 5 minutes.
            "lease = \"PT4M\"",
        ] {
            let err = parse(&FULL.replace("lease = \"PT20M\"", line)).unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Duration {
                        key: "leases.renew_every",
                        rule: DurationRule::NotShorterThanLease,
                        ..
                    }
                ),
                "{line}: {err:?}"
            );
        }
        let just = FULL.replace(
            "lease = \"PT20M\"",
            "lease = \"PT20M\"\nrenew_every = \"PT19M59S\"\nreaper_interval = \"PT0.1S\"\n\
             warn_before = \"PT0.5S\"",
        );
        assert_eq!(
            parse(&just).unwrap().leases.renew_every,
            SignedDuration::from_secs(19 * 60 + 59)
        );
    }

    #[test]
    fn the_machine_token_file_defaults_to_the_state_directory() {
        let text = FULL
            .lines()
            .filter(|line| !line.starts_with("machine_tokens"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            parse(&text).unwrap().machine_tokens,
            Path::new("/home/me/.local/state/musterd/machine-tokens.toml")
        );
        // With no home to expand it with, the default can't be used.
        assert!(matches!(
            Config::parse(&text, Path::new("musterd.toml"), None),
            Err(ConfigError::NoHome(_))
        ));
    }

    #[test]
    fn no_allowed_peer_is_refused() {
        let text = FULL.replace(r#"["host-b", "host-a"]"#, "[]");
        assert!(matches!(parse(&text), Err(ConfigError::NoAllowedPeers)));
    }

    #[test]
    fn only_an_ipv4_socket_address_is_a_bind() {
        for bind in [
            "[fd7a::1]:7070",
            "\"100.64.0.1\"",
            "7070",
            "\"host-a:7070\"",
        ] {
            let text = FULL.replace("\"100.64.0.1:7070\"", bind);
            let err = parse(&text).unwrap_err();
            assert!(matches!(err, ConfigError::Parse { .. }), "{bind}: {err:?}");
        }
        let v6 = FULL.replace("\"100.64.0.1:7070\"", "\"[fd7a::1]:7070\"");
        assert!(matches!(parse(&v6), Err(ConfigError::Parse { .. })));
    }

    #[test]
    fn a_bind_outside_the_tailnet_is_refused_when_the_file_is_read() {
        for bad in ["0.0.0.0:7070", "192.168.1.20:7070", "1.2.3.4:7070"] {
            let text = FULL.replace("100.64.0.1:7070", bad);
            let err = parse(&text).unwrap_err();
            let ConfigError::BindAddress(BindAddressError(ip)) = err else {
                panic!("{bad}: {err:?}");
            };
            assert_eq!(
                ip,
                bad.split(':').next().unwrap().parse::<Ipv4Addr>().unwrap()
            );
        }
        let local = FULL.replace("100.64.0.1:7070", "127.0.0.1:0");
        assert_eq!(parse(&local).unwrap().peer_check.bind().unwrap().port(), 0);
    }

    fn parse_peer_check(settings: &str) -> Result<Config, ConfigError> {
        parse(&format!(
            "{settings}\ndatabase_url = \"ws://127.0.0.1:8000\"\ndatabase_user = \"musterd\""
        ))
    }

    #[test]
    fn peer_check_local_needs_a_loopback_bind_or_a_socket() {
        let local =
            |settings: &str| parse_peer_check(&format!("peer_check = \"local\"\n{settings}"));
        assert!(matches!(local(""), Err(ConfigError::NoLocalListener)));
        for ip in ["0.0.0.0", "127.0.0.2", "100.64.0.1", "10.8.0.1"] {
            assert!(matches!(
                local(&format!("bind = \"{ip}:7070\"")),
                Err(ConfigError::LocalBind(addr)) if addr.to_string() == ip
            ));
        }
        for settings in [
            r#"bind = "127.0.0.1:7070""#,
            r#"socket = "~/api/musterd.sock""#,
            "bind = \"127.0.0.1:7070\"\nsocket = \"~/api/musterd.sock\"",
        ] {
            let config = local(settings).unwrap();
            assert_eq!(
                config.peer_check.bind().is_some(),
                settings.contains("bind")
            );
            assert_eq!(
                config.peer_check.socket(),
                settings
                    .contains("socket")
                    .then_some(Path::new("/home/me/api/musterd.sock"))
            );
        }
        for invalid in ["/", "api/musterd.sock"] {
            assert!(matches!(
                local(&format!("socket = \"{invalid}\"")),
                Err(ConfigError::SocketPath(_))
            ));
        }
    }

    #[test]
    fn peer_check_token_requires_explicit_plain_http_off_loopback() {
        let token =
            |settings: &str| parse_peer_check(&format!("peer_check = \"token\"\n{settings}"));
        assert!(matches!(
            token(""),
            Err(ConfigError::MissingPeerKey { key: "bind", .. })
        ));
        for opt_in in [
            "",
            "\nallow_plain_http = false",
            "\nallow_plain_http = true",
        ] {
            let config = token(&format!("bind = \"127.0.0.1:7070\"{opt_in}")).unwrap();
            assert!(matches!(config.peer_check, PeerCheck::Token { .. }));
            assert!(matches!(
                token(&format!("bind = \"0.0.0.0:7070\"{opt_in}")),
                Err(ConfigError::UnspecifiedBind)
            ));
        }
        for opt_out in ["", "\nallow_plain_http = false"] {
            assert!(matches!(
                token(&format!("bind = \"10.8.0.1:7070\"{opt_out}")),
                Err(ConfigError::PlainHttp(ip)) if ip == Ipv4Addr::new(10, 8, 0, 1)
            ));
        }
        let config = token("bind = \"10.8.0.1:7070\"\nallow_plain_http = true").unwrap();
        assert_eq!(
            config.peer_check.bind(),
            Some("10.8.0.1:7070".parse().unwrap())
        );
    }

    #[test]
    fn peer_check_modes_refuse_each_others_keys_even_when_empty_or_false() {
        for (mode, key, value) in [
            (PeerCheckMode::Tailscale, "socket", r#""/run/musterd.sock""#),
            (PeerCheckMode::Tailscale, "allow_plain_http", "false"),
            (PeerCheckMode::Local, "allowed_peers", "[]"),
            (PeerCheckMode::Local, "allow_plain_http", "false"),
            (PeerCheckMode::Token, "allowed_peers", "[]"),
            (PeerCheckMode::Token, "socket", r#""/run/musterd.sock""#),
        ] {
            let text =
                format!("peer_check = \"{mode}\"\nbind = \"127.0.0.1:7070\"\n{key} = {value}");
            assert!(matches!(
                parse_peer_check(&text),
                Err(ConfigError::UnexpectedPeerKey { mode: rejected_mode, key: rejected_key })
                    if (mode, key) == (rejected_mode, rejected_key)
            ));
        }
        assert!(matches!(
            parse_peer_check("peer_check = \"off\""),
            Err(ConfigError::Parse { .. })
        ));
    }

    fn in_range(ip: Ipv4Addr) -> bool {
        // 100.64.0.0/10 by its mask, an independent statement of the same rule.
        u32::from(ip) & 0xFFC0_0000 == u32::from(Ipv4Addr::new(100, 64, 0, 0))
    }

    #[test]
    fn the_address_check_at_the_range_edges() {
        for (ip, ok) in [
            ("100.64.0.0", true),
            ("100.64.0.1", true),
            ("100.127.255.255", true),
            ("100.63.255.255", false),
            ("100.128.0.0", false),
            ("101.64.0.0", false),
            ("99.64.0.0", false),
            ("127.0.0.1", true),
            ("127.0.0.2", false),
            ("0.0.0.0", false),
            ("255.255.255.255", false),
            ("10.0.0.1", false),
            ("192.168.1.1", false),
        ] {
            let ip: Ipv4Addr = ip.parse().unwrap();
            assert_eq!(check_bind_address(ip).is_ok(), ok, "{ip}");
            if !ok {
                assert_eq!(check_bind_address(ip), Err(BindAddressError(ip)));
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 2048,
            rng_algorithm: RngAlgorithm::ChaCha,
            rng_seed: RngSeed::Fixed(0x00D1),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// For every IPv4 address: accepted exactly when it is in 100.64.0.0/10 or 127.0.0.1.
        #[test]
        fn the_address_check_accepts_exactly_the_tailnet_range_and_loopback(bits in any::<u32>()) {
            let ip = Ipv4Addr::from(bits);
            prop_assert_eq!(
                check_bind_address(ip).is_ok(),
                in_range(ip) || ip == Ipv4Addr::LOCALHOST
            );
        }

        /// The range itself, which random 32-bit values rarely hit.
        #[test]
        fn every_address_in_the_tailnet_range_is_accepted(low in 0u32..(1 << 22)) {
            let ip = Ipv4Addr::from(u32::from(Ipv4Addr::new(100, 64, 0, 0)) | low);
            prop_assert!(in_range(ip));
            prop_assert!(check_bind_address(ip).is_ok());
        }
    }

    #[test]
    fn a_leading_tilde_is_the_home_directory_and_only_a_leading_one() {
        let home = Some(Path::new("/home/me"));
        assert_eq!(
            expand_home(Path::new("~/.config/muster/musterd.toml"), home).unwrap(),
            Path::new("/home/me/.config/muster/musterd.toml")
        );
        assert_eq!(
            expand_home(Path::new("/etc/~/x"), home).unwrap(),
            Path::new("/etc/~/x")
        );
        // `~user` isn't expanded.
        assert_eq!(
            expand_home(Path::new("~other/x"), home).unwrap(),
            Path::new("~other/x")
        );
        assert!(matches!(
            expand_home(Path::new("~/x"), None),
            Err(ConfigError::NoHome(_))
        ));
        // The configuration's own path is expanded with the same rule.
        let text = FULL.replace(
            "/home/me/.local/state/musterd/machine-tokens.toml",
            "~/.local/state/musterd/machine-tokens.toml",
        );
        assert_eq!(
            parse(&text).unwrap().machine_tokens,
            Path::new("/home/me/.local/state/musterd/machine-tokens.toml")
        );
    }

    /// `notifier_cursor` is the state directory's file by default, or where the file says;
    /// with no home directory, the default has nowhere to be.
    #[test]
    fn the_notifier_cursor_defaults_to_the_state_directory() {
        let c = parse(FULL).unwrap();
        assert_eq!(
            c.notifier_cursor.as_deref(),
            Some(Path::new("/home/me/.local/state/musterd/notifier-cursor"))
        );
        let c = parse(&FULL.replace(
            "notifier_batch = \"PT10S\"",
            "notifier_batch = \"PT10S\"\nnotifier_cursor = \"/srv/musterd/cursor\"",
        ))
        .unwrap();
        assert_eq!(
            c.notifier_cursor.as_deref(),
            Some(Path::new("/srv/musterd/cursor"))
        );
        let homeless = Config::parse(FULL, Path::new("musterd.toml"), None).unwrap();
        assert_eq!(homeless.notifier_cursor, None);
    }

    /// `search_index` is the state directory's `search` by default, or where the file says;
    /// with no home directory, the default has nowhere to be, and there is no index.
    #[test]
    fn the_search_index_defaults_to_the_state_directory() {
        let c = parse(FULL).unwrap();
        assert_eq!(
            c.search_index.as_deref(),
            Some(Path::new("/home/me/.local/state/musterd/search"))
        );
        let c = parse(&FULL.replace(
            "notifier_batch = \"PT10S\"",
            "notifier_batch = \"PT10S\"\nsearch_index = \"~/index\"",
        ))
        .unwrap();
        assert_eq!(c.search_index.as_deref(), Some(Path::new("/home/me/index")));
        let homeless = Config::parse(FULL, Path::new("musterd.toml"), None).unwrap();
        assert_eq!(homeless.search_index, None);
    }

    #[test]
    fn a_file_is_read_from_disk_and_a_missing_one_names_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("musterd.toml");
        std::fs::write(&path, FULL).unwrap();
        let mut expected = parse(FULL).unwrap();
        expected.backup_env = path.with_file_name("backup.env");
        // `load` takes the real home directory, where `parse` above was given one.
        expected.p7_receipt = home_dir().map(|home| home.join(P7_RECEIPT));
        expected.notifier_cursor =
            home_dir().map(|home| home.join(DEFAULT_NOTIFIER_CURSOR.strip_prefix("~/").unwrap()));
        expected.search_index =
            home_dir().map(|home| home.join(DEFAULT_SEARCH_INDEX.strip_prefix("~/").unwrap()));
        assert_eq!(Config::load(&path).unwrap(), expected);

        let missing = dir.path().join("absent.toml");
        let err = Config::load(&missing).unwrap_err();
        assert!(
            matches!(&err, ConfigError::Read { path, .. } if *path == missing),
            "{err:?}"
        );
    }

    fn parse_with_push(push_toml: &str) -> Result<Config, ConfigError> {
        parse(&format!("{FULL}\n{push_toml}"))
    }

    fn assert_error_redacted(err: &ConfigError, secrets: &[&str]) {
        let display = err.to_string();
        let debug = format!("{err:?}");
        let source = std::error::Error::source(err)
            .map(ToString::to_string)
            .unwrap_or_default();
        for secret in secrets {
            assert!(
                !display.contains(secret),
                "Display leaked {secret:?}: {display}"
            );
            assert!(!debug.contains(secret), "Debug leaked {secret:?}: {debug}");
            assert!(
                !source.contains(secret),
                "source leaked {secret:?}: {source}"
            );
        }
    }

    #[test]
    fn webhooks_default_to_empty_and_parse_the_documented_tables() {
        assert!(parse(FULL).unwrap().push.webhook.is_empty());
        assert!(parse_with_push("[push]").unwrap().push.webhook.is_empty());
        assert!(
            parse_with_push("[push.webhook]")
                .unwrap()
                .push
                .webhook
                .is_empty()
        );

        let config = parse_with_push(
            r#"
[push.webhook.receiver]
url = "https://hooks.example.net/muster"
secret = "replace-with-a-long-random-string"

[push.webhook.phone]
format = "ntfy"
url = "https://ntfy.example.net/replace-with-your-topic?auth=dXNlcjpwYXNz"
kinds = ["health", "blocked", "decision"]
min_urgency = "urgent"
quiet = "23:00-08:00"
quiet_timezone = "America/Toronto"
quiet_allow_health_fail = true
quiet_allow_decision = true
click = "https://tasks.example.net/inbox"
"#,
        )
        .unwrap();

        assert_eq!(config.push.webhook.len(), 2);

        let receiver_name: WebhookName = "receiver".parse().unwrap();
        let receiver = &config.push.webhook[&receiver_name];
        assert_eq!(receiver.format(), WebhookFormat::Muster);
        assert_eq!(receiver.url().expose(), "https://hooks.example.net/muster");
        assert_eq!(
            receiver.secret().unwrap().expose(),
            "replace-with-a-long-random-string"
        );
        assert_eq!(receiver.click(), None);
        assert_eq!(receiver.kinds(), None);
        assert!(
            NoticeKind::ALL
                .iter()
                .all(|&kind| receiver.allows_kind(kind))
        );
        assert_eq!(receiver.min_urgency(), WebhookUrgency::Normal);
        assert_eq!(receiver.quiet(), None);

        let phone_name: WebhookName = "phone".parse().unwrap();
        let phone = &config.push.webhook[&phone_name];
        assert_eq!(phone.format(), WebhookFormat::Ntfy);
        assert_eq!(
            phone.url().expose(),
            "https://ntfy.example.net/replace-with-your-topic?auth=dXNlcjpwYXNz"
        );
        assert_eq!(phone.secret(), None);
        assert_eq!(
            phone.click().unwrap().expose(),
            "https://tasks.example.net/inbox"
        );
        assert_eq!(
            phone.kinds(),
            Some(&BTreeSet::from([
                NoticeKind::Health,
                NoticeKind::Blocked,
                NoticeKind::Decision,
            ]))
        );
        assert!(phone.allows_kind(NoticeKind::Health));
        assert!(phone.allows_kind(NoticeKind::Blocked));
        assert!(phone.allows_kind(NoticeKind::Decision));
        assert!(!phone.allows_kind(NoticeKind::Ready));
        assert_eq!(phone.min_urgency(), WebhookUrgency::Urgent);
        let quiet = phone.quiet().unwrap();
        assert_eq!(quiet.start(), Time::constant(23, 0, 0, 0));
        assert_eq!(quiet.end(), Time::constant(8, 0, 0, 0));
        assert_eq!(quiet.timezone().iana_name(), Some("America/Toronto"));
        assert!(quiet.allow_health_fail());
        assert!(quiet.allow_decision());
    }

    #[test]
    fn webhook_debug_output_redacts_urls_and_secrets() {
        let config = parse_with_push(
            r#"
[push.webhook.receiver]
url = "https://hooks.example.net/muster"
secret = "replace-with-a-long-random-string"

[push.webhook.phone]
format = "ntfy"
url = "https://ntfy.example.net/replace-with-your-topic?auth=dXNlcjpwYXNz"
click = "https://tasks.example.net/inbox"
"#,
        )
        .unwrap();

        let config_debug = format!("{config:?}");
        for secret in [
            "https://hooks.example.net/muster",
            "replace-with-a-long-random-string",
            "https://ntfy.example.net/replace-with-your-topic",
            "dXNlcjpwYXNz",
            "https://tasks.example.net/inbox",
        ] {
            assert!(
                !config_debug.contains(secret),
                "Config Debug leaked {secret:?}: {config_debug}"
            );
        }
    }

    #[test]
    fn muster_webhook_requires_nonempty_secret_and_refuses_click() {
        assert_eq!(WebhookFormat::default(), WebhookFormat::Muster);
        for (format, spelling) in [
            (WebhookFormat::Muster, "muster"),
            (WebhookFormat::Slack, "slack"),
            (WebhookFormat::Discord, "discord"),
            (WebhookFormat::Ntfy, "ntfy"),
        ] {
            assert_eq!(format.as_str(), spelling);
            assert_eq!(format.to_string(), spelling);
        }

        let muster = parse_with_push(
            r#"
[push.webhook.a]
format = "muster"
url = "http://127.0.0.1:8080/muster"
secret = "signing-key"
"#,
        )
        .unwrap();
        let a = &muster.push.webhook[&"a".parse().unwrap()];
        assert!(matches!(a.delivery(), WebhookDelivery::Muster { .. }));
        assert_eq!(a.secret().unwrap().expose(), "signing-key");

        let missing_secret = parse_with_push(
            r#"
[push.webhook.a]
url = "https://hooks.example.net/muster"
"#,
        )
        .unwrap_err();
        assert!(matches!(
            missing_secret,
            ConfigError::Webhook {
                reason: WebhookError::MissingSecret,
                ..
            }
        ));

        let empty_secret = parse_with_push(
            r#"
[push.webhook.a]
format = "muster"
url = "https://hooks.example.net/muster"
secret = ""
"#,
        )
        .unwrap_err();
        assert!(matches!(
            empty_secret,
            ConfigError::Webhook {
                reason: WebhookError::EmptySecret,
                ..
            }
        ));

        let muster_click = parse_with_push(
            r#"
[push.webhook.a]
url = "https://hooks.example.net/muster"
secret = "signing-key"
click = "https://tasks.example.net/inbox"
"#,
        )
        .unwrap_err();
        assert!(matches!(
            muster_click,
            ConfigError::Webhook {
                reason: WebhookError::UnexpectedClick(WebhookFormat::Muster),
                ..
            }
        ));
    }

    #[test]
    fn slack_and_discord_refuse_secret_and_click() {
        for (format, url) in [
            (
                WebhookFormat::Slack,
                "https://hooks.slack.com/services/T00/B00/SLACK_CRED",
            ),
            (
                WebhookFormat::Discord,
                "https://discord.com/api/webhooks/123/DISCORD_CRED?wait=true",
            ),
        ] {
            let ok = parse_with_push(&format!(
                "[push.webhook.ch]\nformat = \"{format}\"\nurl = \"{url}\"\n"
            ))
            .unwrap();
            let hook = &ok.push.webhook[&"ch".parse().unwrap()];
            assert_eq!(hook.format(), format);
            assert_eq!(hook.url().expose(), url);
            assert_eq!(hook.secret(), None);
            assert_eq!(hook.click(), None);

            for secret_val in ["some-secret", ""] {
                let err = parse_with_push(&format!(
                    "[push.webhook.ch]\nformat = \"{format}\"\nurl = \"{url}\"\nsecret = \"{secret_val}\"\n"
                ))
                .unwrap_err();
                assert!(
                    matches!(
                        &err,
                        ConfigError::Webhook {
                            reason: WebhookError::UnexpectedSecret(got),
                            ..
                        } if *got == format
                    ),
                    "{format} with secret={secret_val:?}: {err:?}"
                );
                assert_error_redacted(&err, &[url, "some-secret"]);
            }

            let err = parse_with_push(&format!(
                "[push.webhook.ch]\nformat = \"{format}\"\nurl = \"{url}\"\nclick = \"https://tasks.example.net/SECRET_CLICK\"\n"
            ))
            .unwrap_err();
            assert!(
                matches!(
                    &err,
                    ConfigError::Webhook {
                        reason: WebhookError::UnexpectedClick(got),
                        ..
                    } if *got == format
                ),
                "{format} with click: {err:?}"
            );
            assert_error_redacted(&err, &[url, "SECRET_CLICK"]);
        }
    }

    #[test]
    fn ntfy_accepts_optional_click_and_refuses_secret_and_every_format_requires_url() {
        let ntfy_no_click = parse_with_push(
            r#"
[push.webhook.n]
format = "ntfy"
url = "https://ntfy.example.net/topic"
"#,
        )
        .unwrap();
        let n = &ntfy_no_click.push.webhook[&"n".parse().unwrap()];
        assert_eq!(n.format(), WebhookFormat::Ntfy);
        assert_eq!(n.click(), None);

        let ntfy_with_click = parse_with_push(
            r#"
[push.webhook.n]
format = "ntfy"
url = "https://ntfy.example.net/topic"
click = "https://tasks.example.net/inbox#urgent"
"#,
        )
        .unwrap();
        assert_eq!(
            ntfy_with_click.push.webhook[&"n".parse().unwrap()]
                .click()
                .unwrap()
                .expose(),
            "https://tasks.example.net/inbox#urgent"
        );

        for secret_val in ["ntfy-secret", ""] {
            let err = parse_with_push(&format!(
                "[push.webhook.n]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nsecret = \"{secret_val}\"\n"
            ))
            .unwrap_err();
            assert!(matches!(
                err,
                ConfigError::Webhook {
                    reason: WebhookError::UnexpectedSecret(WebhookFormat::Ntfy),
                    ..
                }
            ));
            assert_error_redacted(&err, &["ntfy-secret"]);
        }

        for format in ["muster", "slack", "discord", "ntfy"] {
            let err =
                parse_with_push(&format!("[push.webhook.a]\nformat = \"{format}\"\n")).unwrap_err();
            assert!(matches!(
                err,
                ConfigError::Webhook {
                    reason: WebhookError::MissingUrl,
                    ..
                }
            ));
        }
    }

    #[test]
    fn webhook_names_reuse_the_core_rule_and_do_not_echo_bad_names() {
        let max_name = "w".repeat(WebhookName::MAX_LEN);
        let ok = parse_with_push(&format!(
            r#"
[push.webhook.a]
format = "slack"
url = "https://hooks.slack.com/services/T0/B0/X"

[push.webhook.ops_1-prod]
format = "slack"
url = "https://hooks.slack.com/services/T0/B0/Y"

[push.webhook.{max_name}]
format = "slack"
url = "https://hooks.slack.com/services/T0/B0/Z"
"#
        ))
        .unwrap();
        assert_eq!(ok.push.webhook.len(), 3);

        let too_long = "w".repeat(WebhookName::MAX_LEN + 1);
        let url_as_name = "https://hooks.slack.com/services/T0/B0/SECRET_IN_NAME";
        for bad in ["", "a b", "a.b", "a:b", "a/b", &too_long, url_as_name] {
            let err = parse_with_push(&format!(
                "[push.webhook.\"{bad}\"]\nformat = \"slack\"\nurl = \"https://hooks.slack.com/services/T0/B0/X\"\n"
            ))
            .unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidWebhookName),
                "{bad:?}: {err:?}"
            );
            assert_error_redacted(&err, &["SECRET_IN_NAME", &too_long]);
        }
    }

    #[test]
    fn webhook_urls_and_ntfy_click_must_be_absolute_http_or_https() {
        for good in [
            "http://127.0.0.1:8080/hook",
            "http://[::1]:8080/hook",
            "https://hooks.example.net/muster",
            "https://discord.com/api/webhooks/1/2?wait=true",
            "https://ntfy.example.net/topic?auth=dXNlcjpwYXNz",
            "HTTPS://hooks.example.net/upper",
            "https://example.com",
        ] {
            let config = parse_with_push(&format!(
                "[push.webhook.n]\nformat = \"ntfy\"\nurl = \"{good}\"\nclick = \"{good}\"\n"
            ))
            .unwrap();
            let hook = &config.push.webhook[&"n".parse().unwrap()];
            assert_eq!(hook.url().expose(), good);
            assert_eq!(hook.click().unwrap().expose(), good);
        }

        for bad in [
            "",
            "/relative/path",
            "hooks.example.net/muster",
            "//hooks.example.net/muster",
            "ftp://hooks.example.net/muster",
            "ws://127.0.0.1:8000",
            "file:///etc/passwd",
            "http://",
            "https:///path",
            "https://:443/path",
            "https://user@/path",
            "http:hooks.example.net/muster",
            "https://hooks.example.net:99999/muster",
            "https://hooks.example.net/a b",
            "https://hooks.example.net/a\nb",
            "https://[not-ipv6]/hook",
            "https://hooks.example.net/a#has space",
            "https://hooks.example.net/a#b#c",
            "ftp://hooks.example.net/SECRET_INVALID_URL",
            "https://hooks.example.net/a b?token=SECRET_INVALID_URL",
        ] {
            let escaped = toml::Value::String(bad.to_owned()).to_string();
            let Err(url_err) = parse_with_push(&format!(
                "[push.webhook.n]\nformat = \"ntfy\"\nurl = {escaped}\n"
            )) else {
                panic!("url={bad:?} should be refused");
            };
            assert!(
                matches!(
                    url_err,
                    ConfigError::Webhook {
                        reason: WebhookError::InvalidUrl,
                        ..
                    }
                ),
                "url={bad:?}: {url_err:?}"
            );
            assert_error_redacted(&url_err, &["SECRET_INVALID_URL", "hooks.example.net"]);

            let Err(click_err) = parse_with_push(&format!(
                "[push.webhook.n]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nclick = {escaped}\n"
            )) else {
                panic!("click={bad:?} should be refused");
            };
            assert!(
                matches!(
                    click_err,
                    ConfigError::Webhook {
                        reason: WebhookError::InvalidClickUrl,
                        ..
                    }
                ),
                "click={bad:?}: {click_err:?}"
            );
            assert_error_redacted(&click_err, &["SECRET_INVALID_URL", "hooks.example.net"]);
        }
    }

    #[test]
    fn webhook_filters_accept_all_notice_kinds_empty_list_and_urgencies() {
        let empty_kinds = parse_with_push(
            r#"
[push.webhook.none]
format = "slack"
url = "https://hooks.slack.com/services/T0/B0/X"
kinds = []
min_urgency = "normal"
"#,
        )
        .unwrap();
        let none_hook = &empty_kinds.push.webhook[&"none".parse().unwrap()];
        assert_eq!(none_hook.kinds(), Some(&BTreeSet::new()));
        assert!(
            NoticeKind::ALL
                .iter()
                .all(|&kind| !none_hook.allows_kind(kind))
        );
        assert_eq!(none_hook.min_urgency(), WebhookUrgency::Normal);

        let all_kinds_toml = NoticeKind::ALL
            .iter()
            .map(|k| format!("\"{k}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let all_kinds = parse_with_push(&format!(
            "[push.webhook.all]\nformat = \"discord\"\nurl = \"https://discord.com/api/webhooks/1/2\"\nkinds = [{all_kinds_toml}]\nmin_urgency = \"urgent\"\n"
        ))
        .unwrap();
        let all_hook = &all_kinds.push.webhook[&"all".parse().unwrap()];
        assert_eq!(all_hook.kinds().unwrap().len(), NoticeKind::ALL.len());
        assert!(
            NoticeKind::ALL
                .iter()
                .all(|&kind| all_hook.allows_kind(kind))
        );
        assert_eq!(all_hook.min_urgency(), WebhookUrgency::Urgent);
        assert_eq!(WebhookUrgency::Normal.as_str(), "normal");
        assert_eq!(WebhookUrgency::Urgent.as_str(), "urgent");
        assert!(WebhookUrgency::Normal < WebhookUrgency::Urgent);
    }

    #[test]
    fn quiet_hours_validation_and_missing_timezone_startup_error() {
        // Missing quiet_timezone fails with the documented message naming webhook:<name>.
        let missing_tz_toml = format!(
            "{FULL}\n[push.webhook.phone]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nquiet = \"23:00-08:00\"\n"
        );
        let err = parse(&missing_tz_toml).unwrap_err();
        assert!(matches!(
            &err,
            ConfigError::Webhook {
                name,
                reason: WebhookError::MissingQuietTimezone,
            } if name.as_str() == "phone"
        ));
        assert_eq!(
            err.to_string(),
            "webhook:phone requires quiet_timezone when quiet is set"
        );
        // Same failure on startup via Config::load from disk.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("musterd.toml");
        std::fs::write(&path, &missing_tz_toml).unwrap();
        let load_err = Config::load(&path).unwrap_err();
        assert_eq!(
            load_err.to_string(),
            "webhook:phone requires quiet_timezone when quiet is set"
        );

        // All quiet options are refused when quiet is omitted, even explicit `false`.
        let tz_without_quiet = parse_with_push(
            r#"
[push.webhook.phone]
format = "ntfy"
url = "https://ntfy.example.net/topic"
quiet_timezone = "America/Toronto"
"#,
        )
        .unwrap_err();
        assert!(matches!(
            tz_without_quiet,
            ConfigError::Webhook {
                reason: WebhookError::UnexpectedQuietTimezone,
                ..
            }
        ));

        for allow_val in ["false", "true"] {
            let err = parse_with_push(&format!(
                "[push.webhook.phone]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nquiet_allow_health_fail = {allow_val}\n"
            ))
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Webhook {
                        reason: WebhookError::UnexpectedQuietAllowHealthFail,
                        ..
                    }
                ),
                "quiet_allow_health_fail={allow_val}: {err:?}"
            );

            let err = parse_with_push(&format!(
                "[push.webhook.phone]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nquiet_allow_decision = {allow_val}\n"
            ))
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Webhook {
                        reason: WebhookError::UnexpectedQuietAllowDecision,
                        ..
                    }
                ),
                "quiet_allow_decision={allow_val}: {err:?}"
            );
            assert_eq!(
                err.to_string(),
                "webhook:phone cannot set quiet_allow_decision without quiet"
            );
        }
    }

    #[test]
    fn quiet_hours_windows_are_validated() {
        // Valid windows and default quiet_allow_health_fail = false, quiet_allow_decision = false.
        for (window, tz, start, end) in [
            (
                "00:00-23:59",
                "UTC",
                Time::constant(0, 0, 0, 0),
                Time::constant(23, 59, 0, 0),
            ),
            (
                "23:59-00:00",
                "Etc/UTC",
                Time::constant(23, 59, 0, 0),
                Time::constant(0, 0, 0, 0),
            ),
            (
                "09:00-17:30",
                "America/Toronto",
                Time::constant(9, 0, 0, 0),
                Time::constant(17, 30, 0, 0),
            ),
        ] {
            let config = parse_with_push(&format!(
                "[push.webhook.phone]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nquiet = \"{window}\"\nquiet_timezone = \"{tz}\"\n"
            ))
            .unwrap();
            let quiet = config.push.webhook[&"phone".parse().unwrap()]
                .quiet()
                .unwrap();
            assert_eq!(quiet.start(), start);
            assert_eq!(quiet.end(), end);
            assert_eq!(quiet.timezone().iana_name(), Some(tz));
            assert!(!quiet.allow_health_fail());
            assert!(!quiet.allow_decision());
        }

        // Explicit quiet_allow_decision = false and true with quiet set.
        for expected in [false, true] {
            let config = parse_with_push(&format!(
                "[push.webhook.phone]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nquiet = \"23:00-08:00\"\nquiet_timezone = \"UTC\"\nquiet_allow_decision = {expected}\n"
            ))
            .unwrap();
            let quiet = config.push.webhook[&"phone".parse().unwrap()]
                .quiet()
                .unwrap();
            assert_eq!(quiet.allow_decision(), expected);
            assert!(!quiet.allow_health_fail());
        }

        // Equal start and end times are refused.
        for same in ["00:00-00:00", "08:00-08:00", "23:59-23:59"] {
            let err = parse_with_push(&format!(
                "[push.webhook.phone]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nquiet = \"{same}\"\nquiet_timezone = \"UTC\"\n"
            ))
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Webhook {
                        reason: WebhookError::EqualQuietTimes,
                        ..
                    }
                ),
                "{same}: {err:?}"
            );
        }

        // Malformed quiet values are refused.
        for bad in [
            "",
            "23:00",
            "9:00-17:00",
            "09:0-17:00",
            "09:00 - 17:00",
            " 09:00-17:00",
            "00:00-24:00",
            "24:00-08:00",
            "23:60-08:00",
            "+9:00-17:00",
            "09:00:00-17:00:00",
            "09:00-17:00-18:00",
        ] {
            let err = parse_with_push(&format!(
                "[push.webhook.phone]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nquiet = \"{bad}\"\nquiet_timezone = \"UTC\"\n"
            ))
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Webhook {
                        reason: WebhookError::InvalidQuiet,
                        ..
                    }
                ),
                "{bad:?}: {err:?}"
            );
        }
    }

    #[test]
    fn quiet_hours_timezones_must_be_valid_iana_names() {
        // Unknown or non-IANA time zones are refused without echoing the input.
        for bad_tz in [
            "",
            "Mars/Olympus",
            "+05:00",
            "-05:00",
            "america/toronto",
            " America/Toronto",
            "/etc/localtime",
            "SECRET_TZ_VALUE",
        ] {
            let err = parse_with_push(&format!(
                "[push.webhook.phone]\nformat = \"ntfy\"\nurl = \"https://ntfy.example.net/topic\"\nquiet = \"23:00-08:00\"\nquiet_timezone = \"{bad_tz}\"\n"
            ))
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    ConfigError::Webhook {
                        reason: WebhookError::InvalidQuietTimezone,
                        ..
                    }
                ),
                "{bad_tz:?}: {err:?}"
            );
            assert_error_redacted(&err, &["SECRET_TZ_VALUE"]);
        }
    }

    /// The webhook table documented before K15 had only `url` and `secret`
    /// (docs/operations.md at 4bd0682): it still parses, as a signed `muster` webhook.
    #[test]
    fn a_pre_k15_url_and_secret_table_still_parses_as_a_muster_webhook() {
        let config = parse_with_push(
            r#"
[push.webhook.phone]
url = "https://hooks.example.net/muster"
secret = "0123456789abcdef0123456789abcdef"
"#,
        )
        .unwrap();
        let phone = &config.push.webhook[&"phone".parse().unwrap()];
        assert_eq!(phone.format(), WebhookFormat::Muster);
        assert_eq!(phone.url().expose(), "https://hooks.example.net/muster");
        assert_eq!(
            phone.secret().map(WebhookSecret::expose),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(phone.click(), None);
        assert_eq!(phone.kinds(), None);
        assert_eq!(phone.min_urgency(), WebhookUrgency::Normal);
        assert_eq!(phone.quiet(), None);
    }

    /// Redaction keeps what an operator needs to fix a typo: the line, the column and the
    /// key's name, but not the value beside it.
    #[test]
    fn a_parse_error_keeps_its_line_column_and_key_name() {
        let text = format!(
            "{FULL}\n[push.webhook.a]\nurl = \"https://hooks.example.net/x\"\nsecrte = \"SENTINEL_SIGNING_KEY\"\n"
        );
        let line = text.lines().position(|l| l.starts_with("secrte")).unwrap() + 1;
        let err = parse(&text).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }), "{err:?}");
        let source = std::error::Error::source(&err).unwrap().to_string();
        assert!(
            source.starts_with(&format!(
                "at line {line}, column 1: unknown field `secrte`, expected one of `url`"
            )),
            "{source}"
        );
        assert_error_redacted(&err, &["SENTINEL_SIGNING_KEY"]);

        let text = FULL.replace("notifier_batch", "notifer_batch");
        let line = text
            .lines()
            .position(|l| l.starts_with("notifer_batch"))
            .unwrap()
            + 1;
        let source = std::error::Error::source(&parse(&text).unwrap_err())
            .unwrap()
            .to_string();
        assert!(
            source.starts_with(&format!(
                "at line {line}, column 1: unknown field `notifer_batch`"
            )),
            "{source}"
        );
    }

    /// Layouts never documented, where `url` and `secret` are table names or the keys sit
    /// directly under `[push.webhook]`, are refused without echoing their values.
    #[test]
    fn undocumented_url_and_secret_layouts_are_refused_with_redacted_errors() {
        let secret_url = "https://hooks.example.net/OLD_URL_CREDENTIAL";
        let secret_key = "OLD_SIGNING_SECRET_CREDENTIAL";

        // Separate `[push.webhook.url]` and `[push.webhook.secret]` tables.
        let old_split = parse_with_push(&format!(
            r#"
[push.webhook.url]
ops = "{secret_url}"

[push.webhook.secret]
ops = "{secret_key}"
"#
        ))
        .unwrap_err();
        assert!(
            matches!(old_split, ConfigError::Parse { .. }),
            "{old_split:?}"
        );
        assert_error_redacted(&old_split, &[secret_url, secret_key, "OLD_URL_CREDENTIAL"]);

        // A flat `[push.webhook]` table with string `url` and `secret`.
        let old_flat = parse_with_push(&format!(
            r#"
[push.webhook]
url = "{secret_url}"
secret = "{secret_key}"
"#
        ))
        .unwrap_err();
        assert!(
            matches!(old_flat, ConfigError::Parse { .. }),
            "{old_flat:?}"
        );
        assert_error_redacted(&old_flat, &[secret_url, secret_key, "OLD_URL_CREDENTIAL"]);

        // Split tables where the webhook itself was named `url`.
        let old_named_url = parse_with_push(&format!(
            r#"
[push.webhook.url]
url = "{secret_url}"

[push.webhook.secret]
url = "{secret_key}"
"#
        ))
        .unwrap_err();
        assert_error_redacted(
            &old_named_url,
            &[secret_url, secret_key, "OLD_URL_CREDENTIAL"],
        );
    }

    #[test]
    fn parse_errors_redact_urls_secrets_and_unknown_values() {
        let secret_url = "https://hooks.slack.com/services/T0/B0/SENTINEL_URL_TOKEN";
        let secret_key = "SENTINEL_SIGNING_KEY";
        let bad_val = "SENTINEL_BAD_VALUE";
        let secrets = [
            secret_url,
            "SENTINEL_URL_TOKEN",
            secret_key,
            bad_val,
            "999888777",
        ];

        for case in [
            // Inline table with URL, secret and unknown field.
            format!(
                "[push.webhook]\nalerts = {{ url = \"{secret_url}\", secret = \"{secret_key}\", extra = 1 }}\n"
            ),
            // Unknown format.
            format!("[push.webhook.a]\nformat = \"{bad_val}\"\nurl = \"{secret_url}\"\n"),
            // Unknown notice kind.
            format!(
                "[push.webhook.a]\nformat = \"slack\"\nurl = \"{secret_url}\"\nkinds = [\"{bad_val}\"]\n"
            ),
            // Unknown min_urgency.
            format!(
                "[push.webhook.a]\nformat = \"slack\"\nurl = \"{secret_url}\"\nmin_urgency = \"{bad_val}\"\n"
            ),
            // Wrong type on secret (integer).
            format!("[push.webhook.a]\nurl = \"{secret_url}\"\nsecret = 999888777\n"),
            // Wrong type on url (integer).
            "[push.webhook.a]\nurl = 999888777\nsecret = \"SENTINEL_SIGNING_KEY\"\n".to_owned(),
            // Unclosed string containing a secret.
            format!("[push.webhook.a]\nurl = \"{secret_url}\"\nsecret = \"{secret_key}\n"),
            // Unquoted URL syntax error.
            format!("[push.webhook.a]\nurl = {secret_url}\n"),
            // Bad escape sequence in secret.
            format!("[push.webhook.a]\nurl = \"{secret_url}\"\nsecret = \"a\\q{secret_key}\"\n"),
            // Unknown key under `[push]`.
            format!("[push]\nwebhooks = \"{secret_url}\"\n"),
            // Unknown key under `[push.webhook.<name>]` beside a secret.
            format!(
                "[push.webhook.a]\nurl = \"{secret_url}\"\nsecret = \"{secret_key}\"\nheaders = {{}}\n"
            ),
        ] {
            let err = parse_with_push(&case).unwrap_err();
            assert!(matches!(err, ConfigError::Parse { .. }), "{case}: {err:?}");
            assert_error_redacted(&err, &secrets);
        }

        // Bad duration value via serde (`jiff::SignedDuration`) is also redacted.
        let bad_duration = FULL.replace("\"PT10S\"", &format!("\"{bad_val}\""));
        let err = parse(&bad_duration).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }), "{err:?}");
        assert_error_redacted(&err, &[bad_val]);
    }
}
