//! Read-only host probes. Parsing is kept independent of the OS and its command output.

use core::num::NonZeroU32;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use jiff::{Timestamp, tz::TimeZone};
use serde::Deserialize;
use tokio::process::Command;

use crate::config::Config;

#[derive(Debug)]
pub(crate) struct Memory {
    pub(crate) process: &'static str,
    pub(crate) working_set: u64,
    pub(crate) limit: Option<u64>,
}

pub(crate) async fn memory(config: &Config) -> Vec<Memory> {
    if cfg!(target_os = "linux") {
        let own_group = tokio::fs::read_to_string("/proc/self/cgroup")
            .await
            .ok()
            .as_deref()
            .and_then(unified_cgroup);
        let own = match own_group {
            Some(path) if path != Path::new("/sys/fs/cgroup") => cgroup("musterd", &path).await,
            _ => None,
        };
        let own = match own {
            Some(own) => Some(own),
            None => tokio::fs::read_to_string("/proc/self/status")
                .await
                .ok()
                .as_deref()
                .and_then(rss)
                .map(|working_set| Memory {
                    process: "musterd",
                    working_set,
                    limit: None,
                }),
        };
        let surreal = cgroup("surrealdb", &config.health.surreal_cgroup).await;
        return own.into_iter().chain(surreal).collect();
    }
    own_footprint()
        .map(|working_set| Memory {
            process: "musterd",
            working_set,
            limit: None,
        })
        .into_iter()
        .collect()
}

/// This process's physical footprint, `proc_pid_rusage`'s `ri_phys_footprint`.
#[cfg(target_os = "macos")]
fn own_footprint() -> Option<u64> {
    use libproc::libproc::pid_rusage::{RUsageInfoV0, pidrusage};

    let pid = i32::try_from(std::process::id()).ok()?;
    pidrusage::<RUsageInfoV0>(pid)
        .ok()
        .map(|usage| usage.ri_phys_footprint)
}

/// Only macOS has a physical footprint; Linux reads cgroups, above.
#[cfg(not(target_os = "macos"))]
fn own_footprint() -> Option<u64> {
    None
}

fn unified_cgroup(text: &str) -> Option<PathBuf> {
    let group = text.lines().find_map(|line| line.strip_prefix("0::/"))?;
    let mut root = PathBuf::from("/sys/fs/cgroup");
    for component in Path::new(group).components() {
        // Container procfs can expose a path relative to a different cgroup namespace.
        // In that case fall back to RSS instead of walking out of the cgroup tree.
        match component {
            std::path::Component::Normal(name) => root.push(name),
            _ => return None,
        }
    }
    Some(root)
}

fn rss(text: &str) -> Option<u64> {
    let mut fields = text
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace();
    let value = fields.next()?.parse::<u64>().ok()?;
    (fields.next()? == "kB")
        .then(|| value.checked_mul(1024))
        .flatten()
}

async fn cgroup(process: &'static str, path: &Path) -> Option<Memory> {
    let (current, stat, max) = tokio::join!(
        tokio::fs::read_to_string(path.join("memory.current")),
        tokio::fs::read_to_string(path.join("memory.stat")),
        tokio::fs::read_to_string(path.join("memory.max")),
    );
    parse_cgroup(process, &current.ok()?, &stat.ok()?, &max.ok()?)
}

fn parse_cgroup(process: &'static str, current: &str, stat: &str, max: &str) -> Option<Memory> {
    let current = current.trim().parse::<u64>().ok()?;
    let inactive = stat
        .lines()
        .find_map(|line| line.strip_prefix("inactive_file "))?
        .parse::<u64>()
        .ok()?;
    let limit = match max.trim() {
        "max" => None,
        bytes => Some(bytes.parse::<u64>().ok()?),
    };
    Some(Memory {
        process,
        working_set: current.saturating_sub(inactive),
        limit,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CompactionAttemptStatus {
    Failed,
    Skipped,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct CompactionAttempt {
    pub(crate) time: Timestamp,
    pub(crate) status: CompactionAttemptStatus,
    #[serde(default)]
    pub(crate) detail: Option<String>,
}

/// Receipt written by `archive-events` after monthly `ALTER TABLE task/note COMPACT`
/// (docs/backup-and-recovery.md, "Event retention").
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct CompactionReceipt {
    #[serde(default)]
    pub(crate) time: Option<Timestamp>,
    #[serde(default)]
    pub(crate) duration_seconds: Option<f64>,
    #[serde(default)]
    pub(crate) tables: Vec<String>,
    #[serde(default)]
    pub(crate) last_attempt: Option<CompactionAttempt>,
}

#[derive(Debug, Default)]
pub(crate) struct Backups {
    pub(crate) latest_test: Option<Restore>,
    pub(crate) last_export: Option<Timestamp>,
    pub(crate) last_pass: Option<Timestamp>,
    /// `None` when `compaction.json` is absent; `Some(Err(_))` when it exists but can't be read.
    pub(crate) compaction: Option<std::io::Result<CompactionReceipt>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Restore {
    Passed,
    Failed,
    /// The run took no export, because the database stayed busy or the run was stopped, so
    /// nothing was tested.
    NotRun,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    kind: String,
    time: Timestamp,
    restore_test: Restore,
}

/// The export directory as `muster-backup`'s `load_config` resolves it from `backup.env`:
/// the last `MUSTER_EXPORT_DIR` (systemd's `EnvironmentFile=` keeps the last assignment),
/// with a leading `~` expanded and a relative path taken from the home directory, and
/// `~/.local/share/muster/exports` when it is unset or empty.
fn backup_directory(text: &str, home: Option<&Path>) -> Option<PathBuf> {
    let value = text
        .lines()
        .filter_map(|line| {
            let (_, value) = line
                .trim()
                .split_once('=')
                .filter(|(key, _)| key.trim() == "MUSTER_EXPORT_DIR")?;
            let value = value.trim();
            Some(
                value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                    .unwrap_or(value)
                    .trim(),
            )
        })
        .next_back()
        .unwrap_or_default();
    if value.is_empty() {
        return Some(home?.join(".local/share/muster/exports"));
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    let home = home?;
    Some(match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => home.join(path),
    })
}

/// Why this host's backups can't be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BackupsError {
    /// `backup.env`, or the export directory it names.
    #[error("can't read {}", .path.display())]
    Unreadable {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The export directory is under the home directory, and there is none.
    #[error("{} needs a home directory to name the exports, and HOME isn't set", .0.display())]
    NoHome(PathBuf),
}

pub(crate) async fn backups(config: &Config) -> Result<Backups, BackupsError> {
    let unreadable = |path: &Path, source| BackupsError::Unreadable {
        path: path.to_owned(),
        source,
    };
    let env = tokio::fs::read_to_string(&config.backup_env)
        .await
        .map_err(|source| unreadable(&config.backup_env, source))?;
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let directory = backup_directory(&env, home.as_deref())
        .ok_or_else(|| BackupsError::NoHome(config.backup_env.clone()))?;
    read_manifests(&directory)
        .await
        .map_err(|source| unreadable(&directory, source))
}

/// The manifests in `directory`. A directory that doesn't exist yet holds none.
async fn read_manifests(directory: &Path) -> std::io::Result<Backups> {
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Backups::default());
        }
        Err(error) => return Err(error),
    };
    let mut backups = Backups::default();
    let mut latest = None;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(stamp) = name
            .to_str()
            .and_then(|s| s.strip_prefix("muster-"))
            .and_then(|s| s.strip_suffix(".manifest.json"))
        else {
            continue;
        };
        if stamp.len() != 16 || stamp.as_bytes()[8] != b'T' || !stamp.ends_with('Z') {
            continue;
        }
        // Ignore the daily JSONL copy, unrelated files and unpublished staging files.
        let Ok(bytes) = tokio::fs::read(entry.path()).await else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
            continue;
        };
        if manifest.kind != "surql" {
            continue;
        }
        // An hour with no restore test says nothing about the last one that ran.
        if manifest.restore_test != Restore::NotRun && latest.is_none_or(|at| manifest.time > at) {
            latest = Some(manifest.time);
            backups.latest_test = Some(manifest.restore_test);
        }
        if manifest.restore_test == Restore::Passed {
            let at = Some(manifest.time);
            backups.last_export = backups.last_export.max(at);
            backups.last_pass = backups.last_pass.max(at);
        }
    }
    backups.compaction = read_compaction(&directory.join("compaction.json")).await;
    Ok(backups)
}

async fn read_compaction(path: &Path) -> Option<std::io::Result<CompactionReceipt>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(std::io::Error::from)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(Err(error)),
    }
}

/// `program` with `args`, its output in English and UTC, killed if it is dropped.
fn host_command(program: &str, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    command
        .args(args)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .kill_on_drop(true);
    // A test's `musterd` has no user service manager to ask: the real one, reached through
    // `/run/user/<uid>`, runs the user's own `musterd` (GitHub #181).
    if cfg!(feature = "test-env") {
        command
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS");
    }
    command
}

pub(super) async fn command(program: &str, args: &[&str]) -> Option<String> {
    let output = tokio::time::timeout(
        core::time::Duration::from_secs(1),
        host_command(program, args).output(),
    )
    .await
    .ok()?
    .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

fn has_systemd() -> bool {
    cfg!(target_os = "linux") && Path::new("/run/systemd/system").is_dir()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SurrealSync {
    /// A single `sync=every`: each commit is on disk before it is confirmed.
    EveryCommit,
    /// No `sync=` setting: 4.0.1's default is `every`, but a later release could change it.
    Unpinned,
    /// `sync=every` more than once and nothing else: still durable, but not a single pin.
    Repeated,
    /// Any other mode, `never` or an interval, alone or beside `every`: a commit can be
    /// confirmed before it is on disk, so a power loss can lose it (N5).
    NotEvery,
}

/// Read the running process, since a unit can be edited without restarting SurrealDB.
pub(super) async fn surreal_sync(config: &Config) -> Option<SurrealSync> {
    if !has_systemd() {
        return None;
    }
    let uri = config.database_url.parse::<axum::http::Uri>().ok()?;
    let endpoint: SocketAddr = uri.authority()?.as_str().parse().ok()?;
    if !endpoint.ip().is_loopback() {
        return None;
    }
    let output = command(
        "systemctl",
        &[
            "--system",
            "show",
            "muster-surreal",
            "-p",
            "MainPID",
            "--value",
        ],
    )
    .await?;
    let pid: NonZeroU32 = output.trim().parse().ok()?;
    let cmdline = tokio::fs::read_to_string(format!("/proc/{pid}/cmdline"))
        .await
        .ok()?;
    surreal_sync_from_args(&cmdline, endpoint)
}

fn surreal_sync_from_args(cmdline: &str, endpoint: SocketAddr) -> Option<SurrealSync> {
    let mut args = cmdline.split_terminator('\0').skip(1);
    if args.next()? != "start" {
        return None;
    }
    let args: Vec<_> = args.collect();
    // Only judge the unit if it serves musterd's configured loopback endpoint.
    let matches_bind = args.iter().enumerate().any(|(index, arg)| {
        let address = match *arg {
            "--bind" | "-b" => args.get(index + 1).copied(),
            _ => arg.strip_prefix("--bind="),
        };
        address.and_then(|value| value.parse().ok()) == Some(endpoint)
    });
    if !matches_bind {
        return None;
    }
    let path = args.last().filter(|arg| arg.starts_with("surrealkv:"))?;
    let query = path.split_once('?').map_or("", |(_, query)| query);
    let modes = query.split('&').filter_map(|pair| {
        let (name, mode) = pair.split_once('=')?;
        name.eq_ignore_ascii_case("sync").then_some(mode)
    });
    let modes: Vec<_> = modes.collect();
    Some(if modes.is_empty() {
        SurrealSync::Unpinned
    } else if !modes.iter().all(|mode| mode.eq_ignore_ascii_case("every")) {
        SurrealSync::NotEvery
    } else if modes.len() > 1 {
        SurrealSync::Repeated
    } else {
        SurrealSync::EveryCommit
    })
}

pub(super) async fn lingering() -> Option<bool> {
    if !has_systemd() {
        return None;
    }
    // With no user, `loginctl show-user` shows the manager's properties, which have no
    // `Linger`: name the user running musterd by its UID.
    let uid = tokio::fs::read_to_string("/proc/self/status")
        .await
        .ok()
        .as_deref()
        .and_then(real_uid)?;
    let output = command(
        "loginctl",
        &[
            "show-user",
            &uid.to_string(),
            "--property=Linger",
            "--value",
        ],
    )
    .await?;
    linger(&output)
}

/// The real UID from `/proc/self/status`'s `Uid:` line (real, effective, saved, filesystem).
fn real_uid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn linger(output: &str) -> Option<bool> {
    match output.trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

#[derive(Debug)]
pub(super) struct UnitRestart {
    pub(super) unit: &'static str,
    pub(super) restarts: u32,
    pub(super) started: Timestamp,
}

impl UnitRestart {
    pub(super) fn recent(&self, now: Timestamp) -> bool {
        let age = now.duration_since(self.started);
        self.restarts > 0 && !age.is_negative() && age <= jiff::SignedDuration::from_hours(1)
    }
}

fn unit_restart(unit: &'static str, output: &str) -> Option<UnitRestart> {
    let property = |key| {
        output
            .lines()
            .filter_map(|line| line.split_once('='))
            .find_map(|(name, value)| (name == key).then_some(value))
    };
    let started = property("ExecMainStartTimestamp")?;
    let civil = jiff::fmt::strtime::parse("%a %Y-%m-%d %H:%M:%S UTC", started)
        .ok()?
        .to_datetime()
        .ok()?;
    let started = TimeZone::UTC.to_timestamp(civil).ok()?;
    Some(UnitRestart {
        unit,
        restarts: property("NRestarts")?.parse().ok()?,
        started,
    })
}

pub(super) async fn restarts(now: Timestamp) -> Vec<(UnitRestart, Option<bool>)> {
    if !has_systemd() {
        return Vec::new();
    }
    let (own, surreal) = tokio::join!(
        read_restart("--user", "musterd", now),
        read_restart("--system", "muster-surreal", now),
    );
    own.into_iter().chain(surreal).collect()
}

async fn read_restart(
    scope: &str,
    unit: &'static str,
    now: Timestamp,
) -> Option<(UnitRestart, Option<bool>)> {
    let output = command(
        "systemctl",
        &[
            scope,
            "show",
            unit,
            "-p",
            "NRestarts",
            "-p",
            "ExecMainStartTimestamp",
        ],
    )
    .await?;
    let restart = unit_restart(unit, &output)?;
    let oom = if restart.recent(now) {
        let before = format!("@{}", restart.started.as_second());
        let after = format!(
            "@{}",
            (now - jiff::SignedDuration::from_hours(1)).as_second()
        );
        let result = command(
            "journalctl",
            &[
                scope,
                "--boot",
                "--unit",
                unit,
                "--until",
                &before,
                "--since",
                &after,
                "--lines=1",
                "--output=json",
                "--output-fields=UNIT_RESULT",
                "--no-pager",
                "MESSAGE_ID=d9b373ed55a64feb8242e02dbe79a49c",
            ],
        )
        .await;
        result.as_deref().and_then(oom_kill)
    } else {
        None
    };
    Some((restart, oom))
}

fn oom_kill(line: &str) -> Option<bool> {
    let row = serde_json::from_str::<serde_json::Value>(line.trim()).ok()?;
    row.get("UNIT_RESULT")?
        .as_str()
        .map(|value| value == "oom-kill")
}

pub(super) async fn disk_available() -> Option<u64> {
    let storage = if Path::new("/var/lib/muster").is_dir() {
        "/var/lib/muster"
    } else {
        "/"
    };
    let text = command("df", &["-Pk", storage]).await?;
    let used: u64 = text
        .lines()
        .nth(1)?
        .split_whitespace()
        .nth(4)?
        .strip_suffix('%')?
        .parse()
        .ok()?;
    Some(100_u64.saturating_sub(used))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TailscaleNode {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(default)]
    host_name: String,
    key_expiry: Option<Timestamp>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct TailscaleStatus {
    #[serde(rename = "Self")]
    own: Option<TailscaleNode>,
    peer: Option<std::collections::BTreeMap<String, TailscaleNode>>,
}

pub(super) async fn tailscale_keys(allowed: &[String]) -> Option<Vec<(String, Timestamp)>> {
    let bytes = if cfg!(target_os = "linux") {
        let socket = crate::auth::SocketWhoIs::new(crate::auth::SocketWhoIs::DEFAULT_SOCKET);
        tokio::time::timeout(
            core::time::Duration::from_secs(1),
            socket.get("/localapi/v0/status", 4 * 1024 * 1024),
        )
        .await
        .ok()?
        .ok()?
    } else {
        command("tailscale", &["status", "--json"]).await?.into()
    };
    expiring_keys(&bytes, allowed)
}

fn expiring_keys(bytes: &[u8], allowed: &[String]) -> Option<Vec<(String, Timestamp)>> {
    let status: TailscaleStatus = serde_json::from_slice(bytes).ok()?;
    let nodes = status.own.into_iter().chain(
        status
            .peer
            .into_iter()
            .flat_map(std::collections::BTreeMap::into_values),
    );
    let mut expiries = Vec::new();
    for node in nodes {
        let name = node
            .dns_name
            .split('.')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(&node.host_name);
        if let Some(expires) = node.key_expiry.filter(|at| at.as_second() > 0)
            && allowed.iter().any(|peer| peer == name)
        {
            expiries.push((name.to_owned(), expires));
        }
    }
    Some(expiries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_live_surreal_args_must_pin_sync_for_the_configured_endpoint() {
        let endpoint = "127.0.0.1:8000".parse().unwrap();
        for (path, sync) in [
            (
                "surrealkv:///db?block_cache_capacity=134217728&sync=every",
                Some(SurrealSync::EveryCommit),
            ),
            ("surrealkv:///db?sync=never", Some(SurrealSync::NotEvery)),
            ("surrealkv:///db?sync=5s", Some(SurrealSync::NotEvery)),
            (
                "surrealkv:///db?sync=every&SYNC=never",
                Some(SurrealSync::NotEvery),
            ),
            (
                "surrealkv:///db?sync=every&sync=every",
                Some(SurrealSync::Repeated),
            ),
            (
                "surrealkv:///db?other=sync=every",
                Some(SurrealSync::Unpinned),
            ),
            ("surrealkv:///db", Some(SurrealSync::Unpinned)),
            ("memory", None),
        ] {
            let cmdline = format!(
                "/opt/muster/surreal-4.0.1\0start\0--bind\0{endpoint}\0--no-defaults\0{path}\0"
            );
            assert_eq!(surreal_sync_from_args(&cmdline, endpoint), sync, "{path}");
            assert_eq!(
                surreal_sync_from_args(&cmdline, "127.0.0.1:8010".parse().unwrap()),
                None
            );
        }
        assert_eq!(surreal_sync_from_args("", endpoint), None);
    }

    #[tokio::test]
    async fn cgroup_v2_with_max_exports_working_set_without_limit_or_check() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("memory.current"), "300\n").unwrap();
        std::fs::write(
            dir.path().join("memory.stat"),
            "anon 125\ninactive_file 180\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("memory.max"), "max\n").unwrap();
        let memory = cgroup("musterd", dir.path()).await.unwrap();
        assert_eq!(memory.working_set, 120);
        assert_eq!(memory.limit, None);
        assert!(super::super::memory_check(&[memory]).is_none());
        assert_eq!(
            parse_cgroup("musterd", "42", "inactive_file 50\n", "500")
                .unwrap()
                .working_set,
            0
        );
        assert_eq!(rss("VmRSS:\t1234 kB\n"), Some(1_263_616));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_macos_footprint_grows_with_the_memory_this_process_dirties() {
        const BLOCK: usize = 256 * 1024 * 1024;
        let before = own_footprint().unwrap();
        // Every byte written, so every page counts towards the footprint.
        let block = std::hint::black_box(vec![1_u8; BLOCK]);
        let after = own_footprint().unwrap();
        // Half the block, since other tests in this process free memory meanwhile.
        let least = before + u64::try_from(block.len() / 2).unwrap();
        assert!(after >= least, "{before} bytes, then {after}");
    }

    #[test]
    fn unit_properties_and_journal_are_parsed_independently_of_systemd() {
        let started: Timestamp = "2026-12-09T12:00:00Z".parse().unwrap();
        for (n, level) in [(0, false), (1, true)] {
            let properties =
                format!("NRestarts={n}\nExecMainStartTimestamp=Wed 2026-12-09 12:00:00 UTC\n");
            let sample = unit_restart("musterd", &properties).unwrap();
            assert_eq!(sample.started, started);
            assert_eq!(
                sample.recent(started + jiff::SignedDuration::from_mins(59)),
                level
            );
            assert!(!sample.recent(started + jiff::SignedDuration::from_mins(61)));
        }
        assert_eq!(oom_kill(r#"{"UNIT_RESULT":"oom-kill"}"#), Some(true));
        assert_eq!(oom_kill(r#"{"UNIT_RESULT":"exit-code"}"#), Some(false));
        assert_eq!(oom_kill(r#"{"MESSAGE":"oom-kill"}"#), None);
    }

    #[tokio::test]
    async fn b1_manifests_keep_the_last_success_and_report_the_latest_failure() {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in [
            (
                "muster-20261209T120000Z.manifest.json",
                r#"{"kind":"surql","time":"2026-12-09T12:00:00Z","restore_test":"passed","file":"muster-20261209T120000Z.surql.zst.age"}"#,
            ),
            (
                "muster-20261209T130000Z.manifest.json",
                r#"{"kind":"surql","time":"2026-12-09T13:00:00Z","restore_test":"failed","file":null}"#,
            ),
            (
                "muster-daily-20261210.manifest.json",
                r#"{"kind":"jsonl","time":"2026-12-10T00:00:00Z"}"#,
            ),
        ] {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        let found = read_manifests(dir.path()).await.unwrap();
        assert_eq!(found.latest_test, Some(Restore::Failed));
        assert_eq!(
            found.last_pass,
            Some("2026-12-09T12:00:00Z".parse().unwrap())
        );
        assert_eq!(found.last_export, found.last_pass);
    }

    #[tokio::test]
    async fn a_not_run_hour_is_a_missed_one_and_hides_no_earlier_result() {
        // As `muster-backup` writes them (deploy/backup/README.md): a busy database's
        // manifest, and a stopped run's, which has only what the run had learnt.
        let busy = r#"{"error":"database busy, export not taken: the task and event counts moved during all 3 attempts","events":123,"file":null,"kind":"surql","restore_test":"not_run","schema_version":2,"sha256":null,"surrealdb_version":"4.0.1","tasks":42,"time":"2026-12-09T14:00:00Z"}"#;
        let stopped = r#"{"error":"stopped by SIGTERM before the export was finished","file":null,"kind":"surql","restore_test":"not_run","sha256":null,"time":"2026-12-09T15:00:00Z"}"#;
        let passed = r#"{"kind":"surql","time":"2026-12-09T12:00:00Z","restore_test":"passed","file":"muster-20261209T120000Z.surql.zst.age"}"#;
        let failed =
            r#"{"kind":"surql","time":"2026-12-09T13:00:00Z","restore_test":"failed","file":null}"#;
        let passed_at = Some("2026-12-09T12:00:00Z".parse().unwrap());

        let dir = tempfile::tempdir().unwrap();
        let write = |stamp: &str, content: &str| {
            let name = format!("muster-20261209T{stamp}Z.manifest.json");
            std::fs::write(dir.path().join(name), content).unwrap();
        };
        write("140000", busy);
        write("150000", stopped);
        // Hours with no export are all there is: nothing passed and nothing was tested.
        let found = read_manifests(dir.path()).await.unwrap();
        assert_eq!(
            (found.last_export, found.last_pass, found.latest_test),
            (None, None, None)
        );

        // The last export stays the passed one, so its age keeps growing.
        write("120000", passed);
        let found = read_manifests(dir.path()).await.unwrap();
        assert_eq!(found.last_export, passed_at);
        assert_eq!(found.last_pass, passed_at);
        assert_eq!(found.latest_test, Some(Restore::Passed));

        // A failed restore test is still the last test after two hours without one.
        write("130000", failed);
        let found = read_manifests(dir.path()).await.unwrap();
        assert_eq!(found.last_export, passed_at);
        assert_eq!(found.latest_test, Some(Restore::Failed));
    }

    #[test]
    fn lingering_asks_about_the_real_uid_and_reads_only_yes_or_no() {
        let status = "Name:\tmusterd\nUid:\t1000\t1001\t1001\t1001\nGid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(real_uid(status), Some(1000));
        assert_eq!(real_uid("Name:\tmusterd\n"), None);
        assert_eq!(linger("yes\n"), Some(true));
        assert_eq!(linger("no\n"), Some(false));
        // What `loginctl show-user --property=Linger --value` prints with no user: the
        // manager's properties, which have no `Linger`.
        assert_eq!(linger(""), None);
    }

    #[test]
    fn the_export_directory_is_resolved_as_muster_backup_resolves_it() {
        let home = Some(Path::new("/home/me"));
        let default = Path::new("/home/me/.local/share/muster/exports");
        for (env, expected) in [
            (
                "MUSTER_EXPORT_DIR=/srv/exports\n",
                Path::new("/srv/exports"),
            ),
            (
                "MUSTER_EXPORT_DIR=\"/srv/quoted\"\n",
                Path::new("/srv/quoted"),
            ),
            (
                "MUSTER_EXPORT_DIR=~/exports\n",
                Path::new("/home/me/exports"),
            ),
            ("MUSTER_EXPORT_DIR=exports\n", Path::new("/home/me/exports")),
            ("MUSTER_AGE_RECIPIENT=age1x\n", default),
            ("MUSTER_EXPORT_DIR=\n", default),
            (
                "MUSTER_EXPORT_DIR=/first\nMUSTER_EXPORT_DIR=/second\n",
                Path::new("/second"),
            ),
        ] {
            assert_eq!(
                backup_directory(env, home).as_deref(),
                Some(expected),
                "{env}"
            );
        }
        assert_eq!(
            backup_directory("MUSTER_EXPORT_DIR=/srv/exports\n", None).as_deref(),
            Some(Path::new("/srv/exports"))
        );
        assert_eq!(backup_directory("", None), None);
    }

    #[test]
    fn tailscale_status_uses_own_node_and_allowed_peers_only() {
        let allowed = ["pc".to_owned(), "mac".to_owned()];
        let bytes = br#"{
            "Self":{"DNSName":"pc.tailnet.example.","KeyExpiry":"0001-01-01T00:00:00Z"},
            "Peer":{
                "a":{"DNSName":"mac.tailnet.example.","KeyExpiry":"2027-01-01T00:00:00Z"},
                "b":{"HostName":"other","KeyExpiry":"2027-01-02T00:00:00Z"}
            }
        }"#;
        let keys = expiring_keys(bytes, &allowed).unwrap();
        assert_eq!(
            keys,
            [("mac".to_owned(), "2027-01-01T00:00:00Z".parse().unwrap())]
        );
    }

    #[test]
    fn a_test_builds_host_commands_have_no_user_service_manager() {
        let command = host_command("systemctl", &["--user", "show", "musterd"]);
        let envs: Vec<_> = command.as_std().get_envs().collect();
        for name in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
            assert!(
                envs.contains(&(std::ffi::OsStr::new(name), None)),
                "{name}: {envs:?}"
            );
        }
    }
}
