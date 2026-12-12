//! The machines row (GitHub #227): `POST /v1/machines`, a machine's reading, and
//! `GET /v1/machines`, every machine's samples of the last six hours. Numbers only: no body or
//! view here holds a process name or a command line.
//!
//! The body is closed (an unknown field is refused, so nothing but these numbers is ever
//! taken); the views are open, as every view is, so a newer server may add a figure.

use jiff::Timestamp;
use muster_core::{GpuReading, Machine, MachineReading, MachineSample, MemoryLevel};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::schema;

/// One GPU in a reading, as `nvidia-smi` gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GpuBody {
    /// The share of the last sample period a kernel ran on it, in percent, 0 to 100.
    #[schema(maximum = 100)]
    pub busy_percent: u8,
    /// Its memory in use, in MiB.
    pub memory_used_mib: u64,
    /// Its memory, in MiB.
    pub memory_total_mib: u64,
}

/// `POST /v1/machines` (`muster host report`): what the calling agent's machine, the
/// machine of its token, reports about its load now. `musterd` stamps it with its own clock.
/// A figure that can't be one (no CPU, a negative or non-finite number, a share over 100, a
/// part larger than its whole, more than 16 GPUs) is refused (exit 1), as is any field not
/// listed here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineReport {
    /// Its logical CPUs, at least 1.
    #[schema(minimum = 1)]
    pub cpus: u32,
    /// The 1-minute load average.
    #[schema(minimum = 0)]
    pub load: f64,
    /// The share of the last minute some runnable task waited for a CPU, in percent (Linux
    /// `/proc/pressure/cpu`, `some avg60`); absent where the kernel has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false, minimum = 0, maximum = 100)]
    pub cpu_pressure: Option<f64>,
    /// Its memory, in MiB.
    pub memory_total_mib: u64,
    /// The memory available to start new work without swapping, in MiB.
    pub memory_available_mib: u64,
    /// The share of the last minute some task waited for memory, in percent (Linux
    /// `/proc/pressure/memory`, `some avg60`); absent where the kernel has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false, minimum = 0, maximum = 100)]
    pub memory_pressure: Option<f64>,
    /// The kernel's memory pressure level, on macOS; absent elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false, schema_with = schema::memory_level)]
    pub memory_level: Option<MemoryLevel>,
    /// Its swap space, in MiB; 0 when it has none.
    pub swap_total_mib: u64,
    /// The swap space in use, in MiB.
    pub swap_used_mib: u64,
    /// The size of the filesystem the reporter watches, in MiB.
    pub disk_total_mib: u64,
    /// The space free on it for an ordinary user, in MiB.
    pub disk_free_mib: u64,
    /// Each GPU `nvidia-smi` lists; empty or absent where there is none.
    #[serde(default)]
    #[schema(required = false)]
    pub gpus: Vec<GpuBody>,
}

impl From<MachineReport> for MachineReading {
    fn from(r: MachineReport) -> Self {
        Self {
            cpus: r.cpus,
            load: r.load,
            cpu_pressure: r.cpu_pressure,
            memory_total_mib: r.memory_total_mib,
            memory_available_mib: r.memory_available_mib,
            memory_pressure: r.memory_pressure,
            memory_level: r.memory_level,
            swap_total_mib: r.swap_total_mib,
            swap_used_mib: r.swap_used_mib,
            disk_total_mib: r.disk_total_mib,
            disk_free_mib: r.disk_free_mib,
            gpus: r
                .gpus
                .into_iter()
                .map(|g| GpuReading {
                    busy_percent: g.busy_percent,
                    memory_used_mib: g.memory_used_mib,
                    memory_total_mib: g.memory_total_mib,
                })
                .collect(),
        }
    }
}

impl From<&MachineReading> for MachineReport {
    fn from(r: &MachineReading) -> Self {
        Self {
            cpus: r.cpus,
            load: r.load,
            cpu_pressure: r.cpu_pressure,
            memory_total_mib: r.memory_total_mib,
            memory_available_mib: r.memory_available_mib,
            memory_pressure: r.memory_pressure,
            memory_level: r.memory_level,
            swap_total_mib: r.swap_total_mib,
            swap_used_mib: r.swap_used_mib,
            disk_total_mib: r.disk_total_mib,
            disk_free_mib: r.disk_free_mib,
            gpus: r
                .gpus
                .iter()
                .map(|g| GpuBody {
                    busy_percent: g.busy_percent,
                    memory_used_mib: g.memory_used_mib,
                    memory_total_mib: g.memory_total_mib,
                })
                .collect(),
        }
    }
}

/// One GPU in a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GpuView {
    /// The share of the sample period a kernel ran on it, in percent.
    pub busy_percent: u8,
    /// Its memory in use, in MiB.
    pub memory_used_mib: u64,
    /// Its memory, in MiB.
    pub memory_total_mib: u64,
}

/// One sample of a machine: what it reported, and when `musterd` received it. The figures
/// are [`MachineReport`]'s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MachineSampleView {
    /// When `musterd` received it, by its clock.
    #[schema(schema_with = schema::timestamp)]
    pub at: Timestamp,
    /// Logical CPUs.
    pub cpus: u32,
    /// The 1-minute load average.
    pub load: f64,
    /// CPU pressure, in percent of the last minute; absent where the kernel has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub cpu_pressure: Option<f64>,
    /// Memory, in MiB.
    pub memory_total_mib: u64,
    /// Memory available without swapping, in MiB.
    pub memory_available_mib: u64,
    /// Memory pressure, in percent of the last minute; absent where the kernel has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false)]
    pub memory_pressure: Option<f64>,
    /// The macOS memory pressure level; absent elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(required = false, schema_with = schema::memory_level)]
    pub memory_level: Option<MemoryLevel>,
    /// Swap space, in MiB.
    pub swap_total_mib: u64,
    /// Swap in use, in MiB.
    pub swap_used_mib: u64,
    /// The watched filesystem's size, in MiB.
    pub disk_total_mib: u64,
    /// Its free space, in MiB.
    pub disk_free_mib: u64,
    /// Each GPU; empty where there is none.
    #[serde(default)]
    pub gpus: Vec<GpuView>,
}

impl From<&MachineSample> for MachineSampleView {
    fn from(s: &MachineSample) -> Self {
        let r = &s.reading;
        Self {
            at: s.at,
            cpus: r.cpus,
            load: r.load,
            cpu_pressure: r.cpu_pressure,
            memory_total_mib: r.memory_total_mib,
            memory_available_mib: r.memory_available_mib,
            memory_pressure: r.memory_pressure,
            memory_level: r.memory_level,
            swap_total_mib: r.swap_total_mib,
            swap_used_mib: r.swap_used_mib,
            disk_total_mib: r.disk_total_mib,
            disk_free_mib: r.disk_free_mib,
            gpus: r
                .gpus
                .iter()
                .map(|g| GpuView {
                    busy_percent: g.busy_percent,
                    memory_used_mib: g.memory_used_mib,
                    memory_total_mib: g.memory_total_mib,
                })
                .collect(),
        }
    }
}

impl MachineSampleView {
    /// The sample of `machine` this view shows, for a client that applies `muster-core`'s
    /// rules to it ([`muster_core::assess_machine`]).
    pub fn sample(&self, machine: &Machine) -> MachineSample {
        MachineSample {
            machine: machine.clone(),
            at: self.at,
            reading: MachineReading {
                cpus: self.cpus,
                load: self.load,
                cpu_pressure: self.cpu_pressure,
                memory_total_mib: self.memory_total_mib,
                memory_available_mib: self.memory_available_mib,
                memory_pressure: self.memory_pressure,
                memory_level: self.memory_level,
                swap_total_mib: self.swap_total_mib,
                swap_used_mib: self.swap_used_mib,
                disk_total_mib: self.disk_total_mib,
                disk_free_mib: self.disk_free_mib,
                gpus: self
                    .gpus
                    .iter()
                    .map(|g| GpuReading {
                        busy_percent: g.busy_percent,
                        memory_used_mib: g.memory_used_mib,
                        memory_total_mib: g.memory_total_mib,
                    })
                    .collect(),
            },
        }
    }
}

/// One machine and its samples, oldest first. `POST /v1/machines` answers the machine with
/// the one sample it kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MachineView {
    /// The machine: the one whose token sent its samples.
    #[schema(schema_with = schema::machine)]
    pub machine: Machine,
    /// Its samples, oldest first.
    pub samples: Vec<MachineSampleView>,
}

/// `GET /v1/machines` (`muster host list`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct MachinesParams {
    /// Only samples `musterd` received at or after this instant; every sample kept (the
    /// last six hours) when absent. An instant before that is the same as none.
    #[param(value_type = Option<schema::TimestampParam>, inline)]
    pub since: Option<Timestamp>,
}

/// `GET /v1/machines`'s answer: every machine with a sample in the range, in machine order,
/// each with its samples oldest first. A machine whose reporter stopped drops out once its
/// last sample is older than the range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MachineList {
    /// Each machine.
    pub machines: Vec<MachineView>,
}

impl MachineList {
    /// The list of `samples`, which are by machine and then oldest first, as the store reads
    /// them.
    pub fn of(samples: &[MachineSample]) -> Self {
        let mut machines: Vec<MachineView> = Vec::new();
        for sample in samples {
            match machines.last_mut() {
                Some(last) if last.machine == sample.machine => {
                    last.samples.push(MachineSampleView::from(sample));
                }
                _ => machines.push(MachineView {
                    machine: sample.machine.clone(),
                    samples: vec![MachineSampleView::from(sample)],
                }),
            }
        }
        Self { machines }
    }
}
