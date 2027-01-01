//! `muster host report | list`: this machine's load, sent to `musterd`, and every machine's
//! (GitHub #227; docs/cli-and-api.md, "muster host").
//!
//! `report` reads a few numbers without `sudo` and sends them (`POST /v1/machines`): the
//! CPUs, the 1-minute load, CPU and memory pressure where the kernel keeps them, memory,
//! swap, the free space of one filesystem, and each GPU `nvidia-smi` lists. Never a process
//! name or a command line: it reads none. With `--every` it reports again after each
//! interval until it is stopped, and a failed report is told on stderr and tried at the
//! next. It acts as `<machine>:muster-host` unless `--agent` names another, so it never makes
//! you, or a worker whose shell it runs in, look present.
//!
//! Where the numbers come from:
//!
//! | Figure | Linux | macOS |
//! | --- | --- | --- |
//! | CPUs | the CPUs the process may use | the same |
//! | load | `/proc/loadavg` | `sysctl vm.loadavg` |
//! | CPU pressure | `/proc/pressure/cpu`, `some avg60` | none |
//! | memory | `/proc/meminfo` `MemTotal`, `MemAvailable` | `hw.memsize`, and `kern.memorystatus_level`'s free share of it |
//! | memory pressure | `/proc/pressure/memory`, `some avg60` | `kern.memorystatus_vm_pressure_level` |
//! | swap | `SwapTotal`, `SwapFree` | `vm.swapusage` |
//! | disk | `df -Pk <path>` | the same |
//! | GPUs | `nvidia-smi`, where it is | none: Apple's GPUs need `sudo` |

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use muster_api::{GpuBody, MachineList, MachineReport, MachineSampleView, MachineView};
use muster_core::{MachineState, MemoryLevel, assess_machine};

use super::Context;
use super::shared::{self, Host};
use crate::cli::{Command, HostCommand};
use crate::config::Environment;
use crate::error::CliError;

/// The agent name a report is sent as, unless `--agent` gives one.
pub const REPORTER: &str = muster_core::REPORTER;

/// The environment `command` runs in: for `host report`, one whose agent is
/// [`REPORTER`], with no kind, launcher, run or orchestrator of its own, so the reporter is
/// never taken for the human or for the worker whose shell starts it. `--agent` still names another.
pub fn environment(command: &Command, env: &Environment) -> Environment {
    match command {
        Command::Host(HostCommand::Report { .. }) => Environment {
            agent: Some(REPORTER.to_owned()),
            agent_kind: None,
            launcher: None,
            run: None,
            orchestrator: None,
            ..env.clone()
        },
        _ => env.clone(),
    }
}

/// Runs the command.
///
/// # Errors
/// What the reading or the request fails with: exit 1 for a figure that can't be read,
/// the request's own code otherwise.
pub fn run(ctx: &Context, command: &HostCommand) -> Result<(), CliError> {
    shared::with_process(ctx, |host| execute(ctx, command, host))
}

pub(super) fn execute(
    ctx: &Context,
    command: &HostCommand,
    host: &mut Host<'_>,
) -> Result<(), CliError> {
    match command {
        HostCommand::Report {
            reading: Some(given),
            ..
        } => {
            let text = match given.as_str() {
                "-" => host.stdin_text()?,
                path => std::fs::read_to_string(path).map_err(|e| {
                    CliError::command(muster_core::ExitCode::BadInput, GivenReading::Read(e))
                })?,
            };
            let reading: MachineReport = serde_json::from_str(&text).map_err(|e| {
                CliError::command(muster_core::ExitCode::BadInput, GivenReading::NotOne(e))
            })?;
            send(ctx, host, &reading)
        }
        HostCommand::Report {
            every,
            disk,
            reading: None,
        } => {
            let disk = disk.clone().unwrap_or_else(|| default_disk(ctx));
            let system = System::new();
            let Some(every) = every else {
                return report(ctx, host, &system, &disk);
            };
            let pause = every.unsigned_abs();
            loop {
                if let Err(e) = report(ctx, host, &system, &disk) {
                    // A reporter keeps reporting: a server that is down, or a figure
                    // that failed once, is tried again at the next interval.
                    let _ = writeln!(io::stderr(), "muster host report: {e}");
                }
                std::thread::sleep(pause);
            }
        }
        HostCommand::List { since } => {
            let query = since
                .map(|since| vec![("since", since.to_string())])
                .unwrap_or_default();
            let list: MachineList = shared::get(ctx, "/machines", &query)?;
            let now = Timestamp::now();
            host.emit(ctx.output, &list, |out| {
                if list.machines.is_empty() {
                    return writeln!(out, "no machine has reported in the last six hours");
                }
                list.machines
                    .iter()
                    .try_for_each(|m| machine_line(out, m, now))
            })
        }
    }
}

/// The home directory's filesystem, where the work is, or `/` with no home.
fn default_disk(ctx: &Context) -> PathBuf {
    ctx.home()
        .map_or_else(|| PathBuf::from("/"), Path::to_owned)
}

/// Reads this machine's figures through `probe` and sends them.
fn report(
    ctx: &Context,
    host: &mut Host<'_>,
    probe: &dyn Probe,
    disk: &Path,
) -> Result<(), CliError> {
    let reading = read_machine(probe, std::env::consts::OS, disk)
        .map_err(|e| CliError::command(muster_core::ExitCode::BadInput, e))?;
    send(ctx, host, &reading)
}

/// A reading given with `--reading` that can't be sent.
#[derive(Debug, thiserror::Error)]
enum GivenReading {
    /// The file can't be read.
    #[error("could not read the reading: {0}")]
    Read(#[source] io::Error),
    /// It isn't a `MachineReport`.
    #[error("the reading isn't a machine report: {0}")]
    NotOne(#[source] serde_json::Error),
}

/// Sends `reading` and prints the sample kept.
fn send(ctx: &Context, host: &mut Host<'_>, reading: &MachineReport) -> Result<(), CliError> {
    let kept: MachineView = shared::post(ctx, "/machines", reading)?;
    host.emit(ctx.output, &kept, |out| {
        kept.samples.last().map_or(Ok(()), |s| {
            writeln!(out, "{}: {}", kept.machine, figures(s))
        })
    })
}

/// `debian  14 samples  12:01  load 2.50 of 16 · memory 31% free · ...  pressed: cpu`.
fn machine_line(out: &mut dyn Write, m: &MachineView, now: Timestamp) -> io::Result<()> {
    let Some(last) = m.samples.last() else {
        return writeln!(out, "{}  no samples", m.machine);
    };
    let samples: Vec<_> = m.samples.iter().map(|s| s.sample(&m.machine)).collect();
    let state = match assess_machine(&samples, now) {
        MachineState::Pressed(strains) => {
            let named: Vec<&str> = strains.iter().map(|s| s.as_str()).collect();
            format!("  pressed: {}", named.join(", "))
        }
        MachineState::Silent { .. } => "  silent".to_owned(),
        _ => String::new(),
    };
    writeln!(
        out,
        "{}  {} samples  {}  {}{state}",
        m.machine,
        m.samples.len(),
        last.at,
        figures(last)
    )
}

/// One sample's figures in words.
fn figures(s: &MachineSampleView) -> String {
    let mut parts = vec![format!("load {:.2} of {} CPUs", s.load, s.cpus)];
    if let Some(p) = s.cpu_pressure {
        parts.push(format!("cpu pressure {p:.1}%"));
    }
    parts.push(format!(
        "memory {}% free",
        percent(s.memory_available_mib, s.memory_total_mib)
    ));
    if let Some(p) = s.memory_pressure {
        parts.push(format!("memory pressure {p:.1}%"));
    }
    if let Some(level) = s.memory_level {
        parts.push(format!("memory {level}"));
    }
    if s.swap_total_mib > 0 {
        parts.push(format!(
            "swap {}% used",
            percent(s.swap_used_mib, s.swap_total_mib)
        ));
    }
    parts.push(format!(
        "disk {}% free",
        percent(s.disk_free_mib, s.disk_total_mib)
    ));
    for (i, g) in s.gpus.iter().enumerate() {
        parts.push(format!(
            "gpu{i} {}% busy, {}% memory",
            g.busy_percent,
            percent(g.memory_used_mib, g.memory_total_mib)
        ));
    }
    parts.join(" · ")
}

/// `part` as a whole percentage of `whole`, rounded down; 0 of nothing.
fn percent(part: u64, whole: u64) -> u128 {
    if whole == 0 {
        return 0;
    }
    u128::from(part) * 100 / u128::from(whole)
}

// ---- Reading the figures --------------------------------------------------------------

/// Where a reading's numbers come from: files and commands, so a test can give its own.
pub(crate) trait Probe {
    /// A file's text; none if it can't be read.
    fn file(&self, path: &str) -> Option<String>;
    /// A command's standard output, if it ran and exited 0.
    fn output(&self, program: &str, args: &[&str]) -> Option<String>;
    /// How many CPUs this process may use.
    fn cpus(&self) -> Option<u32>;
}

/// This machine. Each command it runs has `timeout` to finish, so a hung one (a wedged
/// `nvidia-smi`, a `df` on a dead network mount) costs its figure in one reading (the
/// GPUs, or the whole reading for `df`, whose figure is never sent as zero) rather than a
/// reporter that never reports again.
struct System {
    timeout: Duration,
    /// The commands whose last run was stopped and isn't reaped yet. One is not run
    /// again until it is, so a child the kernel won't stop (a `df` in uninterruptible
    /// sleep on a dead mount) is one process left, not one more every reading.
    stuck: Arc<Mutex<HashSet<String>>>,
}

impl System {
    /// How long one command may take: a few seconds, well inside the shortest `--every`.
    const TIMEOUT: Duration = Duration::from_secs(5);

    fn new() -> Self {
        Self {
            timeout: Self::TIMEOUT,
            stuck: Arc::default(),
        }
    }

    /// A command and its arguments, as `stuck` names it.
    fn key(program: &str, args: &[&str]) -> String {
        std::iter::once(program)
            .chain(args.iter().copied())
            .collect::<Vec<_>>()
            .join("\0")
    }

    /// Stops `child` and reaps it on its own thread, holding `key` in `stuck` until then.
    fn stop(&self, mut child: Child, key: String) {
        let _ = child.kill();
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        self.stuck
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone());
        let stuck = Arc::clone(&self.stuck);
        std::thread::spawn(move || {
            let _ = child.wait();
            stuck
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key);
        });
    }
}

impl Probe for System {
    fn file(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn output(&self, program: &str, args: &[&str]) -> Option<String> {
        let key = Self::key(program, args);
        if self
            .stuck
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&key)
        {
            return None;
        }
        let mut child = Process::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        // The output is read on its own thread, so a command that fills the pipe can't
        // block, and one that hangs leaves only that thread waiting on it.
        let mut stdout = child.stdout.take()?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = stdout.read_to_end(&mut bytes).map(|_| bytes);
            let _ = tx.send(read);
        });
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                // Still running at the deadline, or it can't be waited on: this child is
                // ours, stopped by its own handle and reaped, never left a zombie.
                Ok(None) | Err(_) => {
                    self.stop(child, key);
                    return None;
                }
            }
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let bytes = rx
            .recv_timeout(left.max(Duration::from_millis(100)))
            .ok()?
            .ok()?;
        status
            .success()
            .then(|| String::from_utf8(bytes).ok())
            .flatten()
    }

    fn cpus(&self) -> Option<u32> {
        std::thread::available_parallelism()
            .ok()
            .and_then(|n| u32::try_from(n.get()).ok())
    }
}

/// A figure that couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ReadError {
    /// A figure every report needs is missing or doesn't parse.
    #[error("could not read this machine's {0}")]
    Missing(&'static str),
    /// Not Linux or macOS.
    #[error("muster host report reads Linux and macOS, not {0}")]
    Unsupported(String),
}

/// This machine's figures, on `os` (`std::env::consts::OS`), with the free space of the
/// filesystem holding `disk`.
pub(crate) fn read_machine(
    probe: &dyn Probe,
    os: &str,
    disk: &Path,
) -> Result<MachineReport, ReadError> {
    let cpus = probe.cpus().ok_or(ReadError::Missing("CPU count"))?;
    let (disk_total_mib, disk_free_mib) = probe
        .output("df", &["-Pk", &disk.to_string_lossy()])
        .as_deref()
        .and_then(parse_df)
        .ok_or(ReadError::Missing("free disk"))?;
    let mut report = match os {
        "linux" => linux(probe, cpus)?,
        "macos" => macos(probe, cpus)?,
        other => return Err(ReadError::Unsupported(other.to_owned())),
    };
    report.disk_total_mib = disk_total_mib;
    report.disk_free_mib = disk_free_mib;
    report.gpus = probe
        .output(
            "nvidia-smi",
            &[
                "--query-gpu=utilization.gpu,memory.used,memory.total",
                "--format=csv,noheader,nounits",
            ],
        )
        .as_deref()
        .map(parse_nvidia)
        .unwrap_or_default();
    Ok(report)
}

/// A report with this OS's CPU, memory and swap figures, and no disk or GPU yet.
fn base(cpus: u32, load: f64) -> MachineReport {
    MachineReport {
        cpus,
        load,
        cpu_pressure: None,
        memory_total_mib: 0,
        memory_available_mib: 0,
        memory_pressure: None,
        memory_level: None,
        swap_total_mib: 0,
        swap_used_mib: 0,
        disk_total_mib: 0,
        disk_free_mib: 0,
        gpus: Vec::new(),
    }
}

fn linux(probe: &dyn Probe, cpus: u32) -> Result<MachineReport, ReadError> {
    let load = probe
        .file("/proc/loadavg")
        .as_deref()
        .and_then(|t| t.split_whitespace().next()?.parse().ok())
        .ok_or(ReadError::Missing("load average"))?;
    let meminfo = probe
        .file("/proc/meminfo")
        .ok_or(ReadError::Missing("memory"))?;
    let kib = |key: &str| meminfo_kib(&meminfo, key);
    let mut report = base(cpus, load);
    report.cpu_pressure = probe
        .file("/proc/pressure/cpu")
        .as_deref()
        .and_then(psi_some_avg60);
    report.memory_pressure = probe
        .file("/proc/pressure/memory")
        .as_deref()
        .and_then(psi_some_avg60);
    report.memory_total_mib = kib("MemTotal").ok_or(ReadError::Missing("memory"))? / 1024;
    report.memory_available_mib = kib("MemAvailable").ok_or(ReadError::Missing("memory"))? / 1024;
    let swap_total = kib("SwapTotal").unwrap_or(0);
    let swap_free = kib("SwapFree").unwrap_or(swap_total).min(swap_total);
    report.swap_total_mib = swap_total / 1024;
    report.swap_used_mib = (swap_total - swap_free) / 1024;
    Ok(report)
}

fn macos(probe: &dyn Probe, cpus: u32) -> Result<MachineReport, ReadError> {
    let sysctl = |key: &str| probe.output("sysctl", &["-n", key]);
    let load = sysctl("vm.loadavg")
        .as_deref()
        .and_then(|t| {
            t.trim()
                .trim_start_matches('{')
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .ok_or(ReadError::Missing("load average"))?;
    let memsize: u64 = sysctl("hw.memsize")
        .as_deref()
        .and_then(|t| t.trim().parse().ok())
        .ok_or(ReadError::Missing("memory"))?;
    let free_percent: u64 = sysctl("kern.memorystatus_level")
        .as_deref()
        .and_then(|t| t.trim().parse().ok())
        .filter(|p| *p <= 100)
        .ok_or(ReadError::Missing("free memory"))?;
    let mut report = base(cpus, load);
    report.memory_total_mib = memsize / (1024 * 1024);
    report.memory_available_mib = report.memory_total_mib * free_percent / 100;
    report.memory_level = sysctl("kern.memorystatus_vm_pressure_level")
        .as_deref()
        .and_then(|t| match t.trim() {
            "1" => Some(MemoryLevel::Normal),
            "2" => Some(MemoryLevel::Warn),
            "4" => Some(MemoryLevel::Critical),
            _ => None,
        });
    if let Some((total, used)) = sysctl("vm.swapusage").as_deref().and_then(parse_swapusage) {
        report.swap_total_mib = total;
        report.swap_used_mib = used.min(total);
    }
    Ok(report)
}

/// `some avg10=0.00 avg60=1.25 avg300=0.50 total=123`: the `some` line's `avg60`.
pub(crate) fn psi_some_avg60(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    let value: f64 = line
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg60="))?
        .parse()
        .ok()?;
    (value.is_finite() && (0.0..=100.0).contains(&value)).then_some(value)
}

/// A `/proc/meminfo` line's value, `MemTotal:  65843212 kB`, in KiB.
pub(crate) fn meminfo_kib(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (name, rest) = line.split_once(':')?;
        (name == key).then(|| rest.split_whitespace().next()?.parse().ok())?
    })
}

/// `df -Pk`'s last line: the filesystem's size and the space available, in MiB.
pub(crate) fn parse_df(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().rev().find(|l| !l.trim().is_empty())?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    // Filesystem, 1024-blocks, Used, Available, Capacity, Mounted on: the mount point may
    // hold spaces, so the numbers are counted from the front.
    let total: u64 = fields.get(1)?.parse().ok()?;
    let available: u64 = fields.get(3)?.parse().ok()?;
    Some((total / 1024, available.min(total) / 1024))
}

/// `total = 3072.00M  used = 2465.75M  free = 606.25M  (encrypted)`: total and used, in MiB.
pub(crate) fn parse_swapusage(text: &str) -> Option<(u64, u64)> {
    let field = |name: &str| -> Option<u64> {
        let after = text.split_once(&format!("{name} = "))?.1;
        let number = after.split_whitespace().next()?;
        let (value, unit) = number.split_at(number.len().checked_sub(1)?);
        let value: f64 = value.parse().ok()?;
        let mib = match unit {
            "K" => value / 1024.0,
            "M" => value,
            "G" => value * 1024.0,
            _ => return None,
        };
        whole_mib(mib)
    };
    Some((field("total")?, field("used")?))
}

/// A whole number of MiB, rounded down; none for what isn't one.
fn whole_mib(mib: f64) -> Option<u64> {
    if !(mib.is_finite() && mib >= 0.0) {
        return None;
    }
    format!("{:.0}", mib.floor()).parse().ok()
}

/// `nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total
/// --format=csv,noheader,nounits`: one `87, 6000, 8192` line per GPU. A line that doesn't
/// parse (`[N/A]`) is left out.
pub(crate) fn parse_nvidia(text: &str) -> Vec<GpuBody> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split(',').map(str::trim);
            let busy: u8 = fields.next()?.parse().ok().filter(|b| *b <= 100)?;
            let used: u64 = fields.next()?.parse().ok()?;
            let total: u64 = fields.next()?.parse().ok()?;
            Some(GpuBody {
                busy_percent: busy,
                memory_used_mib: used.min(total),
                memory_total_mib: total,
            })
        })
        .take(muster_core::MachineReading::MAX_GPUS)
        .collect()
}

/// How often `--every` may report: from 10 seconds to an hour, such as `1m`.
pub(crate) fn every_from(text: &str) -> Result<SignedDuration, String> {
    let every: SignedDuration = text
        .parse()
        .map_err(|_| format!("`{text}` isn't a duration, such as 1m"))?;
    if every < SignedDuration::from_secs(10) || every > SignedDuration::from_hours(1) {
        return Err(format!("`{text}` isn't from 10s to 1h"));
    }
    Ok(every)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use muster_api::MachineList;

    use super::*;
    use crate::commands::shared::testing::Rig;

    /// A machine whose files and commands are given.
    struct Canned {
        files: BTreeMap<&'static str, &'static str>,
        commands: BTreeMap<String, &'static str>,
    }

    impl Canned {
        fn new() -> Self {
            Self {
                files: BTreeMap::new(),
                commands: BTreeMap::new(),
            }
        }
        fn file(mut self, path: &'static str, text: &'static str) -> Self {
            self.files.insert(path, text);
            self
        }
        fn command(mut self, line: &str, text: &'static str) -> Self {
            self.commands.insert(line.to_owned(), text);
            self
        }
    }

    impl Probe for Canned {
        fn file(&self, path: &str) -> Option<String> {
            self.files.get(path).map(|t| (*t).to_owned())
        }
        fn output(&self, program: &str, args: &[&str]) -> Option<String> {
            let line = std::iter::once(program)
                .chain(args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            self.commands.get(&line).map(|t| (*t).to_owned())
        }
        fn cpus(&self) -> Option<u32> {
            Some(16)
        }
    }

    const DF: &str = "Filesystem     1024-blocks      Used Available Capacity  Mounted on\n\
                      /dev/nvme0n1p2  1000000000 600000000 400000000      60% /home/me dir\n";
    const NVIDIA: &str = "--query-gpu=utilization.gpu,memory.used,memory.total \
                          --format=csv,noheader,nounits";

    #[test]
    fn a_linux_machine_is_read_from_proc_df_and_nvidia_smi() {
        let probe = Canned::new()
            .file("/proc/loadavg", "2.50 1.00 0.50 3/900 12345\n")
            .file(
                "/proc/pressure/cpu",
                "some avg10=4.00 avg60=1.25 avg300=0.50 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
            )
            .file(
                "/proc/pressure/memory",
                "some avg10=0.00 avg60=0.25 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.10 avg300=0.00 total=0\n",
            )
            .file(
                "/proc/meminfo",
                "MemTotal:       65536000 kB\nMemFree:  1 kB\nMemAvailable:   20480000 kB\n\
                 SwapTotal:       8388608 kB\nSwapFree:        8286208 kB\n",
            )
            .command("df -Pk /home/me dir", DF)
            .command(
                &format!("nvidia-smi {NVIDIA}"),
                "87, 6000, 8192\n[N/A], 1, 2\n",
            );
        let report = read_machine(&probe, "linux", Path::new("/home/me dir")).unwrap();
        assert_eq!(
            report,
            MachineReport {
                cpus: 16,
                load: 2.5,
                cpu_pressure: Some(1.25),
                memory_total_mib: 64_000,
                memory_available_mib: 20_000,
                memory_pressure: Some(0.25),
                memory_level: None,
                swap_total_mib: 8_192,
                swap_used_mib: 100,
                disk_total_mib: 976_562,
                disk_free_mib: 390_625,
                gpus: vec![GpuBody {
                    busy_percent: 87,
                    memory_used_mib: 6_000,
                    memory_total_mib: 8_192,
                }],
            }
        );
        // No pressure files (an older kernel, a container) and no nvidia-smi: absent.
        let bare = Canned::new()
            .file("/proc/loadavg", "0.10 0 0 1/1 1\n")
            .file(
                "/proc/meminfo",
                "MemTotal: 2048 kB\nMemAvailable: 1024 kB\n",
            )
            .command("df -Pk /", DF);
        let report = read_machine(&bare, "linux", Path::new("/")).unwrap();
        assert_eq!(report.cpu_pressure, None);
        assert_eq!(report.memory_pressure, None);
        assert_eq!((report.swap_total_mib, report.swap_used_mib), (0, 0));
        assert_eq!(report.gpus, []);
    }

    #[test]
    fn a_mac_is_read_from_sysctl_and_df() {
        let probe = Canned::new()
            .command("sysctl -n vm.loadavg", "{ 5.94 5.35 5.26 }\n")
            .command("sysctl -n hw.memsize", "19327352832\n")
            .command("sysctl -n kern.memorystatus_level", "53\n")
            .command("sysctl -n kern.memorystatus_vm_pressure_level", "2\n")
            .command(
                "sysctl -n vm.swapusage",
                "total = 3072.00M  used = 2465.75M  free = 606.25M  (encrypted)\n",
            )
            .command("df -Pk /Users/me", DF);
        let report = read_machine(&probe, "macos", Path::new("/Users/me")).unwrap();
        assert!((report.load - 5.94).abs() < 1e-9, "{}", report.load);
        assert_eq!(report.memory_total_mib, 18_432);
        assert_eq!(report.memory_available_mib, 9_768);
        assert_eq!(report.memory_level, Some(MemoryLevel::Warn));
        assert_eq!(report.cpu_pressure, None);
        assert_eq!(
            (report.swap_total_mib, report.swap_used_mib),
            (3_072, 2_465)
        );
        assert_eq!(report.gpus, []);
        let reading: muster_core::MachineReading = report.into();
        assert_eq!(reading.check(), Ok(()));
    }

    #[test]
    fn a_figure_every_report_needs_that_cant_be_read_is_an_error() {
        let no_load = Canned::new().command("df -Pk /", DF);
        assert_eq!(
            read_machine(&no_load, "linux", Path::new("/")),
            Err(ReadError::Missing("load average"))
        );
        let no_df = Canned::new().file("/proc/loadavg", "1 1 1 1/1 1");
        assert_eq!(
            read_machine(&no_df, "linux", Path::new("/")),
            Err(ReadError::Missing("free disk"))
        );
        assert_eq!(
            read_machine(
                &Canned::new().command("df -Pk /", DF),
                "windows",
                Path::new("/")
            ),
            Err(ReadError::Unsupported("windows".to_owned()))
        );
    }

    /// A machine whose `nvidia-smi` is a stub script that never answers, run for real;
    /// every other figure is canned.
    struct HungGpu {
        canned: Canned,
        system: System,
        stub: PathBuf,
    }

    impl Probe for HungGpu {
        fn file(&self, path: &str) -> Option<String> {
            Probe::file(&self.canned, path)
        }
        fn output(&self, program: &str, args: &[&str]) -> Option<String> {
            if program == "nvidia-smi" {
                self.system.output(&self.stub.to_string_lossy(), args)
            } else {
                Probe::output(&self.canned, program, args)
            }
        }
        fn cpus(&self) -> Option<u32> {
            self.canned.cpus()
        }
    }

    /// A stub script in `dir` that prints `first` and then hangs.
    fn stub(dir: &Path, first: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("nvidia-smi");
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho '{first}'\nexec sleep 300\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_command_that_hangs_is_stopped_at_its_timeout_and_the_reading_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let system = System {
            timeout: Duration::from_millis(300),
            ..System::new()
        };
        let started = Instant::now();
        let hung = stub(dir.path(), "40, 1000, 8000");
        assert_eq!(system.output(&hung.to_string_lossy(), &[]), None);
        // Stopped, not waited for: it would sleep for five minutes.
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{:?}",
            started.elapsed()
        );

        // Without the GPU figure the reading is whole: the reporter's next minute comes.
        let probe = HungGpu {
            canned: Canned::new()
                .file("/proc/loadavg", "2.50 1.00 0.50 3/900 12345\n")
                .file(
                    "/proc/meminfo",
                    "MemTotal: 2097152 kB\nMemAvailable: 1048576 kB\n",
                )
                .command("df -Pk /", DF),
            system,
            stub: hung,
        };
        let started = Instant::now();
        let report = read_machine(&probe, "linux", Path::new("/")).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(report.gpus, []);
        assert_eq!(report.memory_total_mib, 2_048);

        // A command that answers in time is read as before, its exit status included.
        let system = System::new();
        assert_eq!(
            system.output("sh", &["-c", "echo 'a b'"]).as_deref(),
            Some("a b\n")
        );
        assert_eq!(system.output("sh", &["-c", "echo no; exit 3"]), None);
        assert_eq!(system.output("/no/such/command", &[]), None);
    }

    /// The state `ps` gives `pid`, or `None` once it is gone.
    fn process_state(pid: &str) -> Option<String> {
        let out = Process::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        let state = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        (!state.is_empty()).then_some(state)
    }

    #[test]
    fn a_command_stopped_at_its_timeout_is_reaped_not_left_a_zombie() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!("echo $$ > '{}'; exec sleep 300", pid_file.display());
        // A loaded machine may take longer than the first timeout to start the shell, which is
        // then stopped before it has said its pid: it gets longer, until it has.
        let pid = [300, 3_000, 30_000].into_iter().find_map(|timeout| {
            let system = System {
                timeout: Duration::from_millis(timeout),
                ..System::new()
            };
            assert_eq!(system.output("sh", &["-c", &script]), None);
            std::fs::read_to_string(&pid_file)
                .ok()
                .filter(|pid| pid.ends_with('\n'))
        });
        let pid = pid.expect("the command started");
        let pid = pid.trim();
        let deadline = Instant::now() + Duration::from_secs(60);
        while let Some(state) = process_state(pid) {
            assert!(
                Instant::now() < deadline,
                "{pid} is still there, in state {state}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_command_whose_last_run_is_still_stuck_is_not_run_again() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let script = format!("touch '{}'; echo ok", ran.display());
        let args = ["-c", script.as_str()];
        let system = System::new();
        // A child of this command that the kernel wouldn't stop is still waited on.
        system
            .stuck
            .lock()
            .unwrap()
            .insert(System::key("sh", &args));
        assert_eq!(system.output("sh", &args), None);
        assert!(!ran.exists(), "it ran beside its stuck run");
        // Once that child is reaped, the command runs again.
        system.stuck.lock().unwrap().clear();
        assert_eq!(system.output("sh", &args).as_deref(), Some("ok\n"));
        assert!(ran.exists());
    }

    #[test]
    fn the_parsers_take_what_their_tools_print_and_refuse_the_rest() {
        assert_eq!(psi_some_avg60("full avg60=3.00\n"), None);
        assert_eq!(psi_some_avg60("some avg10=1 avg60=x"), None);
        assert_eq!(psi_some_avg60("some avg60=101.00"), None);
        assert_eq!(
            meminfo_kib("MemTotalX: 5 kB\nMemTotal: 7 kB", "MemTotal"),
            Some(7)
        );
        assert_eq!(parse_df("Filesystem 1024-blocks Used Available\n"), None);
        assert_eq!(
            parse_swapusage("total = 2.00G  used = 512.00K  free = 0M"),
            Some((2_048, 0))
        );
        assert_eq!(
            parse_swapusage("total = 0.00M  used = 0.00M  free = 0.00M"),
            Some((0, 0))
        );
        assert_eq!(parse_swapusage("nothing here"), None);
        assert_eq!(parse_nvidia("101, 1, 2\n5, 3, 2\n").len(), 1);
        assert_eq!(parse_nvidia("5, 3, 2")[0].memory_used_mib, 2);
        assert!(every_from("1m").is_ok());
        assert!(every_from("5s").is_err());
        assert!(every_from("2h").is_err());
        assert!(every_from("often").is_err());
    }

    /// The real machine the test runs on is read, sent and listed: the CLI's own figures,
    /// as the reporter sends them, as `<machine>:muster-host`.
    #[test]
    fn this_machine_reports_and_is_listed() {
        let rig = Rig::new();
        let kept: MachineView = rig.run(&["--json", "host", "report", "--disk", "/"]).json();
        assert_eq!(kept.machine.to_string(), "mac");
        assert_eq!(kept.samples.len(), 1);
        let list: MachineList = rig.run(&["--json", "host", "list"]).json();
        assert_eq!(list.machines.len(), 1);
        assert_eq!(list.machines[0].samples, kept.samples);
        let agents: muster_api::AgentList = rig.run(&["--json", "agents"]).json();
        let names: Vec<String> = agents.agents.iter().map(|a| a.agent.to_string()).collect();
        assert!(names.contains(&"mac:muster-host".to_owned()), "{names:?}");

        // A reading of your own is sent as given; one that isn't a report is refused
        // before anything is sent.
        let given = rig.run_in(
            &["--json", "host", "report", "--reading", "-"],
            "{\"cpus\": 4, \"load\": 1, \"command\": \"cargo build\"}",
            &crate::commands::shared::testing::Env::default(),
        );
        assert_eq!(given.code(), muster_core::ExitCode::BadInput, "{given:?}");
        let list: MachineList = rig.run(&["--json", "host", "list"]).json();
        assert_eq!(list.machines[0].samples.len(), 1, "nothing more was kept");

        let text = rig.run(&["host", "list"]);
        let text = text.out();
        assert!(text.starts_with("mac  1 samples  "), "{text}");
        assert!(text.contains(" CPUs · "), "{text}");
        assert!(text.contains("% free"), "{text}");
    }
}
