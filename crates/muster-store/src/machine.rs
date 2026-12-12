//! The machines' samples (GitHub #227), over the `machine_sample` table of
//! `0007_machines.surql`: what each machine reports about its load, kept six hours.
//!
//! A sample is `machine_sample:[machine, at]`, so one machine's samples are one key range, in
//! time order, and every machine's read in id order is machine, then time. `at` is
//! `musterd`'s clock when the sample arrived ([`WriteContext::now`]); two at the same instant
//! from one machine are one sample, the later write's. The keyed write goes through
//! [`SurrealStore::write_once`], which stores the idempotency record with it; the purge,
//! which carries no key, through [`SurrealStore::write`]. Neither is in the change feed.

use jiff::Timestamp;
use muster_core::{GpuReading, Machine, MachineReading, MachineSample, MemoryLevel};
use serde::{Deserialize, Serialize};
use surrealdb::types::{Array, RecordId, SurrealValue, Value};

use crate::request::CountOverflow;
use crate::surreal::{Fail, Param, Stmt, SurrealStore, to_datetime};
use crate::{Respond, StoreError, StoreResult, WriteContext, Written};

const ID: Param = Param::new("id");
const MACHINE: Param = Param::new("machine");
const AT: Param = Param::new("at");
const ROW: Param = Param::new("row");
const SINCE: Param = Param::new("since");
const BEFORE_TIME: Param = Param::new("before_time");

/// Every field set, so a sample at the same instant replaces the other whole.
const RECORD: &str = "UPSERT $id CONTENT { machine: $machine, at: $at, cpus: $row.cpus, \
    load: $row.load, cpu_pressure: $row.cpu_pressure, memory_total_mib: $row.memory_total_mib, \
    memory_available_mib: $row.memory_available_mib, memory_pressure: $row.memory_pressure, \
    memory_level: $row.memory_level, swap_total_mib: $row.swap_total_mib, \
    swap_used_mib: $row.swap_used_mib, disk_total_mib: $row.disk_total_mib, \
    disk_free_mib: $row.disk_free_mib, gpus: $row.gpus } RETURN NONE";
/// Every machine's samples from `$since`, by `machine_sample_age`, in id order: machine, then
/// time.
const SAMPLES: &str = "SELECT machine, at, cpus, load, cpu_pressure, memory_total_mib, \
    memory_available_mib, memory_pressure, memory_level, swap_total_mib, swap_used_mib, \
    disk_total_mib, disk_free_mib, gpus FROM machine_sample WHERE at >= $since ORDER BY id";
const PURGE: &str = "DELETE machine_sample WHERE at < $before_time RETURN VALUE id";

/// A stored sample that doesn't decode, or a reading too large to store: a bug or a bad row,
/// reported loudly as the source of [`StoreError::Unavailable`].
#[derive(Debug, thiserror::Error)]
pub(crate) enum BadSample {
    /// A row whose fields don't fit their types.
    #[error("a stored machine sample doesn't decode")]
    Row(#[source] serde_json::Error),
    /// A row whose machine isn't a machine name.
    #[error("a stored machine sample's machine isn't a machine name")]
    Machine(#[source] muster_core::IdError),
    /// A figure outside the range of the other side: over `i64::MAX` MiB to store, or a
    /// stored one below 0 or over its type's range.
    #[error("a machine sample's {0} is out of range")]
    OutOfRange(&'static str),
}

impl From<BadSample> for Fail {
    fn from(e: BadSample) -> Self {
        Self::Store(StoreError::Unavailable(Box::new(e)))
    }
}

/// A GPU as the row holds it.
#[derive(Debug, Serialize, Deserialize)]
struct GpuRow {
    busy_percent: i64,
    memory_used_mib: i64,
    memory_total_mib: i64,
}

/// A reading as the row holds it: SurrealDB's `int` is an `i64`, and a figure the machine
/// didn't report is absent, which the schema reads as `NONE` (a JSON `null` is refused).
#[derive(Debug, Serialize, Deserialize)]
struct ReadingRow {
    cpus: i64,
    load: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_pressure: Option<f64>,
    memory_total_mib: i64,
    memory_available_mib: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_pressure: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_level: Option<MemoryLevel>,
    swap_total_mib: i64,
    swap_used_mib: i64,
    disk_total_mib: i64,
    disk_free_mib: i64,
    gpus: Vec<GpuRow>,
}

/// A sample as [`SAMPLES`] reads it.
#[derive(Debug, Deserialize)]
struct SampleRow {
    machine: String,
    at: Timestamp,
    #[serde(flatten)]
    reading: ReadingRow,
}

fn stored(name: &'static str, value: u64) -> Result<i64, BadSample> {
    i64::try_from(value).map_err(|_| BadSample::OutOfRange(name))
}

fn read<T: TryFrom<i64>>(name: &'static str, value: i64) -> Result<T, BadSample> {
    T::try_from(value).map_err(|_| BadSample::OutOfRange(name))
}

impl ReadingRow {
    fn new(r: &MachineReading) -> Result<Self, BadSample> {
        Ok(Self {
            cpus: i64::from(r.cpus),
            load: r.load,
            cpu_pressure: r.cpu_pressure,
            memory_total_mib: stored("memory_total_mib", r.memory_total_mib)?,
            memory_available_mib: stored("memory_available_mib", r.memory_available_mib)?,
            memory_pressure: r.memory_pressure,
            memory_level: r.memory_level,
            swap_total_mib: stored("swap_total_mib", r.swap_total_mib)?,
            swap_used_mib: stored("swap_used_mib", r.swap_used_mib)?,
            disk_total_mib: stored("disk_total_mib", r.disk_total_mib)?,
            disk_free_mib: stored("disk_free_mib", r.disk_free_mib)?,
            gpus: r
                .gpus
                .iter()
                .map(|g| {
                    Ok(GpuRow {
                        busy_percent: i64::from(g.busy_percent),
                        memory_used_mib: stored("gpus.memory_used_mib", g.memory_used_mib)?,
                        memory_total_mib: stored("gpus.memory_total_mib", g.memory_total_mib)?,
                    })
                })
                .collect::<Result<_, BadSample>>()?,
        })
    }

    fn reading(self) -> Result<MachineReading, BadSample> {
        Ok(MachineReading {
            cpus: read("cpus", self.cpus)?,
            load: self.load,
            cpu_pressure: self.cpu_pressure,
            memory_total_mib: read("memory_total_mib", self.memory_total_mib)?,
            memory_available_mib: read("memory_available_mib", self.memory_available_mib)?,
            memory_pressure: self.memory_pressure,
            memory_level: self.memory_level,
            swap_total_mib: read("swap_total_mib", self.swap_total_mib)?,
            swap_used_mib: read("swap_used_mib", self.swap_used_mib)?,
            disk_total_mib: read("disk_total_mib", self.disk_total_mib)?,
            disk_free_mib: read("disk_free_mib", self.disk_free_mib)?,
            gpus: self
                .gpus
                .into_iter()
                .map(|g| {
                    Ok(GpuReading {
                        busy_percent: read("gpus.busy_percent", g.busy_percent)?,
                        memory_used_mib: read("gpus.memory_used_mib", g.memory_used_mib)?,
                        memory_total_mib: read("gpus.memory_total_mib", g.memory_total_mib)?,
                    })
                })
                .collect::<Result<_, BadSample>>()?,
        })
    }
}

/// `machine_sample:[machine, at]`.
fn sample_record(machine: &Machine, at: Timestamp) -> Result<RecordId, Fail> {
    let at = to_datetime(at)?;
    let key: Array = vec![Value::String(machine.to_string()), at.into_value()].into();
    Ok(RecordId::new("machine_sample", key))
}

/// [`crate::Store::record_machine_sample`].
pub(crate) async fn record_machine_sample(
    store: &SurrealStore,
    ctx: &WriteContext,
    reading: MachineReading,
    respond: Respond<'_, MachineSample>,
) -> StoreResult<Written<MachineSample>> {
    let sample = &MachineSample {
        machine: ctx.agent.machine().clone(),
        at: ctx.now,
        reading,
    };
    store
        .write_once(ctx, respond, |tx| async move {
            let result = async {
                let row = serde_json::to_value(ReadingRow::new(&sample.reading)?)
                    .map_err(BadSample::Row)?;
                tx.run(
                    Stmt::new(RECORD)
                        .bind(ID, sample_record(&sample.machine, sample.at)?)
                        .bind(MACHINE, sample.machine.to_string())
                        .bind(AT, to_datetime(sample.at)?)
                        .bind(ROW, row),
                )
                .await?;
                Ok(sample.clone())
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::machine_samples`].
pub(crate) async fn machine_samples(
    store: &SurrealStore,
    since: Timestamp,
) -> StoreResult<Vec<MachineSample>> {
    let since = to_datetime(since).map_err(|e| StoreError::Unavailable(Box::new(e)))?;
    let since = &since;
    store
        .read(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(SAMPLES).bind(SINCE, *since)).await?;
                let rows: Vec<serde_json::Value> = res.take(0)?;
                rows.into_iter()
                    .map(|row| {
                        let row: SampleRow = serde_json::from_value(row).map_err(BadSample::Row)?;
                        Ok(MachineSample {
                            machine: row.machine.parse().map_err(BadSample::Machine)?,
                            at: row.at,
                            reading: row.reading.reading()?,
                        })
                    })
                    .collect::<Result<Vec<_>, Fail>>()
            }
            .await;
            (tx, result)
        })
        .await
}

/// [`crate::Store::purge_machine_samples`].
pub(crate) async fn purge_machine_samples(
    store: &SurrealStore,
    before: Timestamp,
) -> StoreResult<u64> {
    let before = to_datetime(before).map_err(|e| StoreError::Unavailable(Box::new(e)))?;
    let before = &before;
    store
        .write(|tx| async move {
            let result = async {
                let mut res = tx.run(Stmt::new(PURGE).bind(BEFORE_TIME, *before)).await?;
                let deleted: Vec<Value> = res.take(0)?;
                u64::try_from(deleted.len())
                    .map_err(|_| Fail::Store(StoreError::Unavailable(Box::new(CountOverflow))))
            }
            .await;
            (tx, result)
        })
        .await
}
