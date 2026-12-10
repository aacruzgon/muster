//! `musterd.toml`: the server's configuration (docs/operations.md, "Configuration").
//!
//! The file is `~/.config/muster/musterd.toml`. It holds the bind address, the Tailscale
//! nodes allowed to connect, the machine-token hash file, the database URL and user, the
//! `[leases]` and `[health]` tables, and the notifier's batch window. Unknown keys are
//! refused, so a typo never silently leaves a setting at its default. The backup settings
//! live beside this file:
//! `muster-backup.timer` owns the exports.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};

use jiff::SignedDuration;
use muster_core::{Lease, LeasePolicy};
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

/// The notifier's batch window when the file doesn't set one (5 seconds).
pub const DEFAULT_NOTIFIER_BATCH: SignedDuration = SignedDuration::from_secs(5);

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
    /// Host health probes.
    pub health: HealthConfig,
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

#[derive(Debug, Deserialize)]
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
    #[serde(default)]
    health: HealthConfig,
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
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            surreal_cgroup: PathBuf::from("/sys/fs/cgroup/system.slice/muster-surreal.service"),
            backups_expected: false,
            p7_expected: false,
        }
    }
}

fn default_machine_tokens() -> PathBuf {
    PathBuf::from(DEFAULT_MACHINE_TOKENS)
}

const fn default_notifier_batch() -> SignedDuration {
    DEFAULT_NOTIFIER_BATCH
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
        /// What is wrong, with its place in the file.
        #[source]
        source: toml::de::Error,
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
            source,
        })?;
        let peer_check = file.take_peer_check(home)?;
        let config = Self {
            peer_check,
            machine_tokens: expand_home(&file.machine_tokens, home)?,
            database_url: file.database_url,
            database_user: file.database_user,
            leases: file.leases,
            notifier_batch: file.notifier_batch,
            health: HealthConfig {
                surreal_cgroup: expand_home(&file.health.surreal_cgroup, home)?,
                ..file.health
            },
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
bind = "100.99.23.103:7070"
allowed_peers = ["alans-macbook-pro", "acruzdebian"]
machine_tokens = "/home/acruzgon/.local/state/musterd/machine-tokens.toml"
database_url = "ws://127.0.0.1:8000"
database_user = "musterd"
notifier_batch = "PT10S"

[leases]
lease = "PT20M"
"#;

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, Path::new("musterd.toml"), Some(Path::new("/home/me")))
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
    fn a_complete_file_is_read_and_a_partial_leases_table_keeps_its_other_defaults() {
        let c = parse(FULL).unwrap();
        assert_eq!(
            c.peer_check,
            PeerCheck::Tailscale {
                bind: "100.99.23.103:7070".parse().unwrap(),
                allowed_peers: vec!["alans-macbook-pro".into(), "acruzdebian".into()],
            }
        );
        assert_eq!(
            c.machine_tokens,
            Path::new("/home/acruzgon/.local/state/musterd/machine-tokens.toml")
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
            "lease = \"PT1S\"\nrenew_every = \"PT0.5S\"",
            "lease = \"PT24H\"",
        ] {
            parse(&FULL.replace("lease = \"PT20M\"", line)).unwrap();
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
            "lease = \"PT20M\"\nrenew_every = \"PT19M59S\"",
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
        let text = FULL.replace(r#"["alans-macbook-pro", "acruzdebian"]"#, "[]");
        assert!(matches!(parse(&text), Err(ConfigError::NoAllowedPeers)));
    }

    #[test]
    fn only_an_ipv4_socket_address_is_a_bind() {
        for bind in [
            "[fd7a::1]:7070",
            "\"100.99.23.103\"",
            "7070",
            "\"acruzdebian:7070\"",
        ] {
            let text = FULL.replace("\"100.99.23.103:7070\"", bind);
            let err = parse(&text).unwrap_err();
            assert!(matches!(err, ConfigError::Parse { .. }), "{bind}: {err:?}");
        }
        let v6 = FULL.replace("\"100.99.23.103:7070\"", "\"[fd7a::1]:7070\"");
        assert!(matches!(parse(&v6), Err(ConfigError::Parse { .. })));
    }

    #[test]
    fn a_bind_outside_the_tailnet_is_refused_when_the_file_is_read() {
        for bad in ["0.0.0.0:7070", "192.168.1.20:7070", "1.2.3.4:7070"] {
            let text = FULL.replace("100.99.23.103:7070", bad);
            let err = parse(&text).unwrap_err();
            let ConfigError::BindAddress(BindAddressError(ip)) = err else {
                panic!("{bad}: {err:?}");
            };
            assert_eq!(
                ip,
                bad.split(':').next().unwrap().parse::<Ipv4Addr>().unwrap()
            );
        }
        let local = FULL.replace("100.99.23.103:7070", "127.0.0.1:0");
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
        for ip in ["0.0.0.0", "127.0.0.2", "100.99.23.103", "10.8.0.1"] {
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
            ("100.99.23.103", true),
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
            "/home/acruzgon/.local/state/musterd/machine-tokens.toml",
            "~/.local/state/musterd/machine-tokens.toml",
        );
        assert_eq!(
            parse(&text).unwrap().machine_tokens,
            Path::new("/home/me/.local/state/musterd/machine-tokens.toml")
        );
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
        assert_eq!(Config::load(&path).unwrap(), expected);

        let missing = dir.path().join("absent.toml");
        let err = Config::load(&missing).unwrap_err();
        assert!(
            matches!(&err, ConfigError::Read { path, .. } if *path == missing),
            "{err:?}"
        );
    }
}
