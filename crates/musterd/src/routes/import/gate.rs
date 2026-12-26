//! What all imports together may hold in memory, however many come at once.

use core::time::Duration;

use muster_api::MAX_IMPORT_BYTES;
use muster_core::ExitCode;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::error::{ApiError, ApiResult};

/// The room one import has while its file is read, whatever its size: only then is it known,
/// since the CLI sends a file compressed.
const FULL: usize = MAX_IMPORT_BYTES;

/// The room all imports share: two of the largest files. `musterd` could hold more under its
/// 368M, but each file with many notes takes SurrealDB some 500 MiB, and a third took it past its
/// 1536M (docs/operations.md, "SurrealDB at N4's scale").
const ROOM: usize = 2 * FULL;

/// The least room an import keeps, whatever its size: a file of 40 KB can hold 10,000 tasks.
const LEAST: usize = FULL / 4;

/// How many times its size a small file may take once it is read, in lists of short entries.
const GROWTH: usize = 16;

/// How long an import waits for room before its file is read, and then for its turn.
const WAIT: Duration = Duration::from_secs(5);

/// How long a file may take to arrive. It holds its room meanwhile, so one that stalls must not
/// keep it. The CLI gives up on an attempt before this (docs/cli-and-api.md).
pub(super) const ARRIVAL: Duration = Duration::from_secs(75);

/// How many refused files are taken from their clients at once. Each fills the kernel's buffers
/// for its connection, several MiB that count as `musterd`'s memory, and imports that come
/// together are refused together.
const DISCARDS: usize = 4;

/// The memory of imports, bounded two ways. An import holds [`Room`] from before its file is
/// read until its transaction ends, so a file that waits is still with its client. And files are
/// read into tasks one at a time, since that takes many times a file's size for a moment.
#[derive(Debug)]
pub(crate) struct ImportGate {
    room: Semaphore,
    turn: Semaphore,
    discards: Semaphore,
}

impl Default for ImportGate {
    fn default() -> Self {
        Self {
            room: Semaphore::new(ROOM),
            turn: Semaphore::new(1),
            discards: Semaphore::new(DISCARDS),
        }
    }
}

impl ImportGate {
    /// Room for one import, held until it is dropped.
    ///
    /// # Errors
    /// Busy, when none comes free in time.
    pub(in crate::routes) async fn room(&self) -> ApiResult<Room<'_>> {
        take(&self.room, FULL).await.map(Room)
    }

    /// The turn to take a refused file from its client.
    ///
    /// # Errors
    /// Busy, when it doesn't come free in time.
    pub(in crate::routes) async fn discard(&self) -> ApiResult<SemaphorePermit<'_>> {
        take(&self.discards, 1).await
    }

    /// The turn to read a file into tasks, held until it is dropped.
    ///
    /// # Errors
    /// Busy, when it doesn't come free in time.
    pub(in crate::routes) async fn turn(&self) -> ApiResult<SemaphorePermit<'_>> {
        take(&self.turn, 1).await
    }
}

/// `n` of `gate`'s permits, in the order they are asked for.
async fn take(gate: &Semaphore, n: usize) -> ApiResult<SemaphorePermit<'_>> {
    let n = u32::try_from(n).map_err(|_| ApiError::internal("too many permits"))?;
    match tokio::time::timeout(WAIT, gate.acquire_many(n)).await {
        Ok(Ok(permits)) => Ok(permits),
        // The semaphore is never closed, so only the wait can run out.
        Ok(Err(_)) | Err(_) => Err(busy("too many files to import at once: try again")),
    }
}

/// A refusal of an import that wrote nothing and may be sent again (503, exit 5).
pub(super) fn busy(why: &'static str) -> ApiError {
    ApiError::new(ExitCode::Busy, why)
}

/// One import's part of the room.
#[derive(Debug)]
pub(in crate::routes) struct Room<'a>(SemaphorePermit<'a>);

impl Room<'_> {
    /// Keeps what a file of `bytes` needs, and gives back the rest.
    pub(in crate::routes) fn fit(&mut self, bytes: usize) {
        let needs = bytes.saturating_mul(GROWTH).clamp(LEAST, FULL);
        drop(self.0.split(self.0.num_permits().saturating_sub(needs)));
    }
}
