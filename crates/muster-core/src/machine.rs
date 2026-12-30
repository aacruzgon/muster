//! Machines: what a machine where agents work reports about its load, and when that load is
//! pressure (GitHub #227, the first slice of #226; docs/data-model.md, "Machine samples").
//!
//! A reporter on each machine (`muster host report`) sends a [`MachineReading`] once a
//! minute: numbers only, never a process name or a command line. `musterd` stamps it with
//! its own clock and the machine of the caller's token, which makes a [`MachineSample`],
//! and keeps the samples for [`MachineSample::RETENTION`]. [`assess_machine`] is the rule
//! `muster doctor`'s `machine_pressure` check applies to one machine's samples.

use core::fmt;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::ids::Machine;

/// What the kernel of a macOS machine says of its memory
/// (`kern.memorystatus_vm_pressure_level`). Linux has no such level: its memory pressure
/// is [`MachineReading::memory_pressure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLevel {
    /// Memory is not short.
    Normal,
    /// The kernel asks processes to give memory back.
    Warn,
    /// The kernel is killing or freezing processes for memory.
    Critical,
}

impl MemoryLevel {
    /// The wire name, such as `warn`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warn => "warn",
            Self::Critical => "critical",
        }
    }
}

impl fmt::Display for MemoryLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One GPU's figures, as `nvidia-smi` gives them without `sudo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GpuReading {
    /// The share of the last sample period in which a kernel ran on it, in percent
    /// (`utilization.gpu`), 0 to 100.
    pub busy_percent: u8,
    /// Its memory in use, in MiB.
    pub memory_used_mib: u64,
    /// Its memory, in MiB.
    pub memory_total_mib: u64,
}

/// What a machine reports about itself at one moment: numbers only, never a process name
/// or a command line. A figure the machine can't read without `sudo` is absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineReading {
    /// Its logical CPUs, at least 1.
    pub cpus: u32,
    /// The 1-minute load average: runnable (and, on Linux, uninterruptible) tasks.
    pub load: f64,
    /// The share of the last minute in which some runnable task waited for a CPU, in percent
    /// (Linux `/proc/pressure/cpu`, `some avg60`); absent where the kernel has no pressure
    /// stall information, macOS included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_pressure: Option<f64>,
    /// Its memory, in MiB.
    pub memory_total_mib: u64,
    /// The memory available to start new work without swapping, in MiB: Linux's
    /// `MemAvailable`, macOS's free share of memory (`kern.memorystatus_level`) of the
    /// whole.
    pub memory_available_mib: u64,
    /// The share of the last minute in which some task waited for memory, in percent
    /// (Linux `/proc/pressure/memory`, `some avg60`); absent where the kernel has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_pressure: Option<f64>,
    /// The kernel's memory pressure level, on macOS; absent elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_level: Option<MemoryLevel>,
    /// Its swap space, in MiB; 0 when it has none.
    pub swap_total_mib: u64,
    /// The swap space in use, in MiB.
    pub swap_used_mib: u64,
    /// The size of the filesystem the reporter watches (its home's, unless told), in MiB.
    pub disk_total_mib: u64,
    /// The space free on it for an ordinary user, in MiB.
    pub disk_free_mib: u64,
    /// Each GPU `nvidia-smi` lists; empty where there is none, or no `nvidia-smi`. Apple
    /// GPUs need `sudo` to read, so a Mac reports none.
    #[serde(default)]
    pub gpus: Vec<GpuReading>,
}

/// Why a [`MachineReading`] is refused: a figure that can't be one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MachineReadingError {
    /// `cpus` is 0.
    #[error("cpus must be at least 1")]
    NoCpus,
    /// A figure is negative, not a number or infinite.
    #[error("{0} must be a finite number, 0 or more")]
    NotFinite(&'static str),
    /// A share is over 100 percent.
    #[error("{0} must be at most 100 percent")]
    OverHundred(&'static str),
    /// A part is larger than its whole, such as more swap in use than there is.
    #[error("{part} is larger than {whole}")]
    PartOverWhole {
        /// The part's field.
        part: &'static str,
        /// The whole's field.
        whole: &'static str,
    },
    /// More GPUs than [`MachineReading::MAX_GPUS`].
    #[error("at most {max} GPUs are reported", max = MachineReading::MAX_GPUS)]
    TooManyGpus,
    /// A figure in MiB over [`MachineReading::MAX_MIB`], the API's `int64`.
    #[error("{0} must be at most {max} MiB", max = MachineReading::MAX_MIB)]
    TooLarge(&'static str),
}

impl MachineReading {
    /// The most GPUs one reading lists.
    pub const MAX_GPUS: usize = 16;
    /// The largest figure in MiB: `i64::MAX`, the API's `int64` and the database's `int`.
    pub const MAX_MIB: u64 = i64::MAX.unsigned_abs();

    /// Checks that every figure can be one: `cpus` at least 1, the load and pressures
    /// finite and not negative, shares at most 100 percent, no part larger than its whole,
    /// no figure in MiB over [`MachineReading::MAX_MIB`], at most
    /// [`MachineReading::MAX_GPUS`] GPUs.
    ///
    /// # Errors
    /// The first figure that can't be one.
    pub fn check(&self) -> Result<(), MachineReadingError> {
        if self.cpus == 0 {
            return Err(MachineReadingError::NoCpus);
        }
        finite("load", self.load)?;
        for (name, share) in [
            ("cpu_pressure", self.cpu_pressure),
            ("memory_pressure", self.memory_pressure),
        ] {
            if let Some(share) = share {
                percent(name, share)?;
            }
        }
        within(
            "memory_available_mib",
            self.memory_available_mib,
            "memory_total_mib",
            self.memory_total_mib,
        )?;
        within(
            "swap_used_mib",
            self.swap_used_mib,
            "swap_total_mib",
            self.swap_total_mib,
        )?;
        within(
            "disk_free_mib",
            self.disk_free_mib,
            "disk_total_mib",
            self.disk_total_mib,
        )?;
        if self.gpus.len() > Self::MAX_GPUS {
            return Err(MachineReadingError::TooManyGpus);
        }
        for gpu in &self.gpus {
            percent("gpus.busy_percent", f64::from(gpu.busy_percent))?;
            within(
                "gpus.memory_used_mib",
                gpu.memory_used_mib,
                "gpus.memory_total_mib",
                gpu.memory_total_mib,
            )?;
        }
        Ok(())
    }

    /// What this reading shows strained, by the limits of [`Strain`]'s variants, in
    /// [`Strain`]'s order.
    pub fn strains(&self) -> Vec<Strain> {
        let mut strains = Vec::new();
        let cpu = match self.cpu_pressure {
            Some(pressure) => pressure >= Strain::CPU_PRESSURE,
            None => self.load >= Strain::LOAD_PER_CPU * f64::from(self.cpus),
        };
        if cpu {
            strains.push(Strain::Cpu);
        }
        let short = share_below(
            self.memory_available_mib,
            self.memory_total_mib,
            Strain::FREE_PERCENT,
        );
        let pressed = self
            .memory_pressure
            .is_some_and(|p| p >= Strain::MEMORY_PRESSURE);
        let level = self.memory_level.is_some_and(|l| l >= MemoryLevel::Warn);
        if short || pressed || level {
            strains.push(Strain::Memory);
        }
        if share_below(
            self.disk_free_mib,
            self.disk_total_mib,
            Strain::FREE_PERCENT,
        ) {
            strains.push(Strain::Disk);
        }
        if self.gpus.iter().any(|gpu| {
            share_below(
                gpu.memory_total_mib.saturating_sub(gpu.memory_used_mib),
                gpu.memory_total_mib,
                Strain::GPU_FREE_PERCENT,
            )
        }) {
            strains.push(Strain::GpuMemory);
        }
        strains
    }
}

fn finite(name: &'static str, value: f64) -> Result<(), MachineReadingError> {
    if value.is_finite() && value >= 0.0 {
        Ok(())
    } else {
        Err(MachineReadingError::NotFinite(name))
    }
}

fn percent(name: &'static str, value: f64) -> Result<(), MachineReadingError> {
    finite(name, value)?;
    if value > 100.0 {
        return Err(MachineReadingError::OverHundred(name));
    }
    Ok(())
}

fn within(
    part: &'static str,
    value: u64,
    whole: &'static str,
    total: u64,
) -> Result<(), MachineReadingError> {
    if total > MachineReading::MAX_MIB {
        return Err(MachineReadingError::TooLarge(whole));
    }
    if value > total {
        return Err(MachineReadingError::PartOverWhole { part, whole });
    }
    Ok(())
}

/// Whether `part` is under `limit` percent of `whole`; never for a `whole` of 0, which
/// has no share to fall short of.
fn share_below(part: u64, whole: u64, limit: u64) -> bool {
    u128::from(part) * 100 < u128::from(whole) * u128::from(limit)
}

/// A machine's reading as `musterd` keeps it: the machine of the caller's token, and when
/// `musterd`'s clock received it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineSample {
    /// The machine it is about: the one whose token sent it.
    pub machine: Machine,
    /// When `musterd` received it.
    pub at: Timestamp,
    /// What the machine reported.
    pub reading: MachineReading,
}

impl MachineSample {
    /// How long a sample is kept: the last six hours. The cleanup deletes older ones, and
    /// `GET /v1/machines` lists none older.
    pub const RETENTION: SignedDuration = SignedDuration::from_hours(6);
    /// How often a reporter sends one.
    pub const EVERY: SignedDuration = SignedDuration::from_mins(1);
    /// The closest together two samples of one machine are kept: `musterd` takes no new one
    /// sooner than this after the last, and answers the last one instead.
    pub const MIN_GAP: SignedDuration = SignedDuration::from_secs(30);
}

/// What a reading shows strained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Strain {
    /// Runnable tasks wait for a CPU: CPU pressure at least [`Strain::CPU_PRESSURE`]
    /// percent, or, where the kernel reports none, a load of at least
    /// [`Strain::LOAD_PER_CPU`] per CPU.
    Cpu,
    /// Memory is short: under [`Strain::FREE_PERCENT`] percent available, memory pressure
    /// at least [`Strain::MEMORY_PRESSURE`] percent, or the macOS level `warn` or
    /// `critical`.
    Memory,
    /// Under [`Strain::FREE_PERCENT`] percent of the disk free.
    Disk,
    /// A GPU with under [`Strain::GPU_FREE_PERCENT`] percent of its memory free.
    GpuMemory,
}

impl Strain {
    /// CPU pressure, in percent of the last minute, from which the CPU is strained.
    pub const CPU_PRESSURE: f64 = 50.0;
    /// The load per CPU from which the CPU is strained, where there is no CPU pressure.
    pub const LOAD_PER_CPU: f64 = 1.5;
    /// Memory pressure, in percent of the last minute, from which memory is strained.
    pub const MEMORY_PRESSURE: f64 = 10.0;
    /// The free share of memory or disk, in percent, under which it is strained.
    pub const FREE_PERCENT: u64 = 10;
    /// The free share of a GPU's memory, in percent, under which it is strained.
    pub const GPU_FREE_PERCENT: u64 = 5;

    /// The wire name, such as `gpu_memory`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Disk => "disk",
            Self::GpuMemory => "gpu_memory",
        }
    }
}

impl fmt::Display for Strain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How one machine stands, by [`assess_machine`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MachineState {
    /// No sample in the last [`MachineState::SILENT_AFTER`]: its reporter stopped, or the
    /// machine sleeps. Not judged.
    Silent {
        /// Its newest sample's time; none when it has none.
        last: Option<Timestamp>,
    },
    /// Fewer than [`MachineState::SUSTAINED_SAMPLES`] samples in the last
    /// [`MachineState::SUSTAINED`]: too few to call anything sustained.
    TooFew {
        /// How many there are.
        samples: usize,
    },
    /// Every sample of the last [`MachineState::SUSTAINED`] shows these strained, in
    /// [`Strain`]'s order.
    Pressed(Vec<Strain>),
    /// Nothing was strained in every sample of the last [`MachineState::SUSTAINED`].
    Calm,
}

impl MachineState {
    /// How long a strain must hold to be pressure.
    pub const SUSTAINED: SignedDuration = SignedDuration::from_mins(10);
    /// The fewest samples in [`MachineState::SUSTAINED`] that are judged: half of one a
    /// minute, so a reporter that misses a few is still heard.
    pub const SUSTAINED_SAMPLES: usize = 5;
    /// How long without a sample before a machine is silent.
    pub const SILENT_AFTER: SignedDuration = SignedDuration::from_mins(5);
}

/// How one machine stands at `now`, from its samples in any order: silent with no sample
/// in the last [`MachineState::SILENT_AFTER`]; else not judged with fewer than
/// [`MachineState::SUSTAINED_SAMPLES`] in the last [`MachineState::SUSTAINED`]; else pressed
/// on each [`Strain`] every one of those samples shows; else calm. A sample after `now` (a
/// clock step back) counts as now.
pub fn assess_machine(samples: &[MachineSample], now: Timestamp) -> MachineState {
    let last = samples.iter().map(|s| s.at).max();
    let heard = last.is_some_and(|at| now.duration_since(at) <= MachineState::SILENT_AFTER);
    if !heard {
        return MachineState::Silent { last };
    }
    let recent: Vec<&MachineSample> = samples
        .iter()
        .filter(|s| now.duration_since(s.at) <= MachineState::SUSTAINED)
        .collect();
    if recent.len() < MachineState::SUSTAINED_SAMPLES {
        return MachineState::TooFew {
            samples: recent.len(),
        };
    }
    let mut held = recent[0].reading.strains();
    for sample in &recent[1..] {
        let strains = sample.reading.strains();
        held.retain(|s| strains.contains(s));
    }
    if held.is_empty() {
        MachineState::Calm
    } else {
        MachineState::Pressed(held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What spoils one figure of a reading.
    type Spoil = fn(&mut MachineReading);

    fn calm() -> MachineReading {
        MachineReading {
            cpus: 8,
            load: 2.0,
            cpu_pressure: None,
            memory_total_mib: 16_384,
            memory_available_mib: 8_192,
            memory_pressure: None,
            memory_level: None,
            swap_total_mib: 2_048,
            swap_used_mib: 0,
            disk_total_mib: 500_000,
            disk_free_mib: 200_000,
            gpus: Vec::new(),
        }
    }

    fn at(minutes: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + minutes * 60).unwrap()
    }

    fn sample(minutes: i64, reading: MachineReading) -> MachineSample {
        MachineSample {
            machine: "debian".parse().unwrap(),
            at: at(minutes),
            reading,
        }
    }

    #[test]
    fn a_reading_with_an_impossible_figure_is_refused() {
        assert_eq!(calm().check(), Ok(()));
        let cases: [(Spoil, MachineReadingError); 7] = [
            (|r| r.cpus = 0, MachineReadingError::NoCpus),
            (
                |r| r.load = f64::NAN,
                MachineReadingError::NotFinite("load"),
            ),
            (|r| r.load = -0.5, MachineReadingError::NotFinite("load")),
            (
                |r| r.cpu_pressure = Some(100.5),
                MachineReadingError::OverHundred("cpu_pressure"),
            ),
            (
                |r| r.memory_pressure = Some(f64::INFINITY),
                MachineReadingError::NotFinite("memory_pressure"),
            ),
            (
                |r| r.swap_used_mib = 4_096,
                MachineReadingError::PartOverWhole {
                    part: "swap_used_mib",
                    whole: "swap_total_mib",
                },
            ),
            (
                |r| {
                    r.gpus = vec![
                        GpuReading {
                            busy_percent: 0,
                            memory_used_mib: 0,
                            memory_total_mib: 1,
                        };
                        17
                    ];
                },
                MachineReadingError::TooManyGpus,
            ),
        ];
        for (spoil, want) in cases {
            let mut reading = calm();
            spoil(&mut reading);
            assert_eq!(reading.check(), Err(want));
        }
        // A figure the API's int64, and the database's int, can't hold: refused here, not
        // answered as a database that is down.
        let mut huge = calm();
        huge.disk_total_mib = MachineReading::MAX_MIB + 1;
        assert_eq!(
            huge.check(),
            Err(MachineReadingError::TooLarge("disk_total_mib"))
        );
        huge.disk_total_mib = MachineReading::MAX_MIB;
        assert_eq!(huge.check(), Ok(()));
        let mut gpu = calm();
        gpu.gpus = vec![GpuReading {
            busy_percent: 0,
            memory_used_mib: 0,
            memory_total_mib: u64::MAX,
        }];
        assert_eq!(
            gpu.check(),
            Err(MachineReadingError::TooLarge("gpus.memory_total_mib"))
        );
        let mut gpu = calm();
        gpu.gpus = vec![GpuReading {
            busy_percent: 101,
            memory_used_mib: 0,
            memory_total_mib: 1,
        }];
        assert_eq!(
            gpu.check(),
            Err(MachineReadingError::OverHundred("gpus.busy_percent"))
        );
    }

    /// Each figure at the most it may be: 100 percent, a part as large as its whole, 16 GPUs.
    #[test]
    fn a_reading_with_every_figure_at_its_limit_is_taken() {
        let mut full = calm();
        full.cpu_pressure = Some(100.0);
        full.memory_pressure = Some(100.0);
        full.memory_available_mib = full.memory_total_mib;
        full.swap_used_mib = full.swap_total_mib;
        full.disk_free_mib = full.disk_total_mib;
        full.gpus = vec![
            GpuReading {
                busy_percent: 100,
                memory_used_mib: 8_192,
                memory_total_mib: 8_192,
            };
            MachineReading::MAX_GPUS
        ];
        assert_eq!(full.check(), Ok(()));
    }

    /// `as_str` and `Display` are each level's serde name.
    #[test]
    fn a_memory_level_is_shown_by_its_wire_name() {
        for level in [
            MemoryLevel::Normal,
            MemoryLevel::Warn,
            MemoryLevel::Critical,
        ] {
            assert_eq!(serde_json::to_value(level).unwrap(), level.as_str());
            assert_eq!(level.to_string(), level.as_str());
        }
    }

    /// `as_str` and `Display` are each strain's serde name.
    #[test]
    fn a_strain_is_shown_by_its_wire_name() {
        for (strain, name) in [
            (Strain::Cpu, "cpu"),
            (Strain::Memory, "memory"),
            (Strain::Disk, "disk"),
            (Strain::GpuMemory, "gpu_memory"),
        ] {
            assert_eq!(strain.as_str(), name);
            assert_eq!(strain.to_string(), name);
            assert_eq!(serde_json::to_value(strain).unwrap(), name);
        }
    }

    #[test]
    fn each_strain_starts_at_its_limit() {
        assert_eq!(calm().strains(), []);
        // CPU: pressure where the kernel has it, the load per CPU where it doesn't.
        let mut r = calm();
        r.load = 12.0;
        assert_eq!(r.strains(), [Strain::Cpu], "1.5 per CPU of 8");
        r.load = 11.9;
        assert_eq!(r.strains(), []);
        r.load = 40.0;
        r.cpu_pressure = Some(49.9);
        assert_eq!(
            r.strains(),
            [],
            "pressure, not the load, where there is one"
        );
        r.cpu_pressure = Some(50.0);
        assert_eq!(r.strains(), [Strain::Cpu]);
        // Memory: short, pressed, or the macOS level.
        let mut r = calm();
        r.memory_available_mib = 1_638;
        assert_eq!(r.strains(), [Strain::Memory], "under 10 % of 16384");
        r.memory_available_mib = 1_639;
        assert_eq!(r.strains(), []);
        r.memory_pressure = Some(10.0);
        assert_eq!(r.strains(), [Strain::Memory]);
        let mut r = calm();
        r.memory_level = Some(MemoryLevel::Normal);
        assert_eq!(r.strains(), []);
        r.memory_level = Some(MemoryLevel::Warn);
        assert_eq!(r.strains(), [Strain::Memory]);
        // Disk and GPU memory.
        let mut r = calm();
        r.disk_free_mib = 49_999;
        r.gpus = vec![GpuReading {
            busy_percent: 100,
            memory_used_mib: 7_783,
            memory_total_mib: 8_192,
        }];
        assert_eq!(r.strains(), [Strain::Disk, Strain::GpuMemory]);
        r.gpus[0].memory_used_mib = 7_782;
        assert_eq!(r.strains(), [Strain::Disk], "a busy GPU alone is no strain");
        r.disk_free_mib = 50_000;
        assert_eq!(r.strains(), [], "exactly 10 % of the disk is free");
        // A whole of 0 has no share to fall short of.
        let mut r = calm();
        r.disk_total_mib = 0;
        r.disk_free_mib = 0;
        assert_eq!(r.strains(), []);
    }

    #[test]
    fn pressure_is_a_strain_in_every_recent_sample() {
        let mut hot = calm();
        hot.load = 20.0;
        hot.disk_free_mib = 10;
        let mut warm = calm();
        warm.disk_free_mib = 10;
        // Five samples a minute apart, the oldest 4 minutes back; the disk is short in
        // every one, the CPU in all but one.
        let samples: Vec<MachineSample> = (0..5)
            .map(|m| sample(m, if m == 2 { warm.clone() } else { hot.clone() }))
            .collect();
        assert_eq!(
            assess_machine(&samples, at(4)),
            MachineState::Pressed(vec![Strain::Disk])
        );
        let all_hot: Vec<MachineSample> = (0..5).map(|m| sample(m, hot.clone())).collect();
        assert_eq!(
            assess_machine(&all_hot, at(4)),
            MachineState::Pressed(vec![Strain::Cpu, Strain::Disk])
        );
        let calm_now: Vec<MachineSample> = (0..5).map(|m| sample(m, calm())).collect();
        assert_eq!(assess_machine(&calm_now, at(4)), MachineState::Calm);
    }

    #[test]
    fn a_strain_older_than_the_window_or_too_few_samples_is_not_pressure() {
        let mut hot = calm();
        hot.load = 20.0;
        // A calm sample 11 minutes back is outside the window: the five inside are hot.
        let mut samples: Vec<MachineSample> = vec![sample(0, calm())];
        samples.extend((2..7).map(|m| sample(m, hot.clone())));
        assert_eq!(
            assess_machine(&samples, at(11)),
            MachineState::Pressed(vec![Strain::Cpu])
        );
        // A sample exactly 10 minutes old is inside the window: its calm breaks the strain.
        let mut edge: Vec<MachineSample> = vec![sample(1, calm())];
        edge.extend((7..12).map(|m| sample(m, hot.clone())));
        assert_eq!(assess_machine(&edge, at(11)), MachineState::Calm);
        // Without the first hot one, four are inside it, and four aren't judged.
        assert_eq!(
            assess_machine(&samples[2..], at(11)),
            MachineState::TooFew { samples: 4 }
        );
        // No sample in the last five minutes: silent, whatever came before.
        assert_eq!(
            assess_machine(&samples, at(11)),
            MachineState::Pressed(vec![Strain::Cpu])
        );
        assert_eq!(
            assess_machine(&samples, at(12)),
            MachineState::Silent { last: Some(at(6)) }
        );
        assert_eq!(
            assess_machine(&[], at(0)),
            MachineState::Silent { last: None }
        );
    }

    #[test]
    fn a_reading_reads_back_and_refuses_an_unknown_field() {
        let mut r = calm();
        r.memory_level = Some(MemoryLevel::Critical);
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["memory_level"], "critical");
        assert!(json.get("cpu_pressure").is_none(), "absent, not null");
        let back: MachineReading = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back, r);
        let mut extra = json;
        extra["command"] = "cargo build".into();
        assert!(serde_json::from_value::<MachineReading>(extra).is_err());
    }
}
