//! Holding one write inside its transaction, shared by the tests that run another write while it
//! is paused. A write that never gets to `respond` fails the test after a bounded wait, and a test
//! that fails releases the write, so neither leaves the runtime waiting for a blocked thread.

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;
use std::sync::{Arc, Condvar, Mutex};

/// Holds the first call of a write's `respond` until the test releases it.
/// Dropping the test's handle also releases the write, including on panic.
pub(crate) struct Pause(Arc<PausedWrite>);

#[derive(Default)]
pub(crate) struct PausedWrite {
    reached: tokio::sync::Notify,
    released: Mutex<bool>,
    release: Condvar,
    calls: AtomicU32,
}

impl Pause {
    pub(crate) fn new() -> Self {
        Self(Arc::new(PausedWrite::default()))
    }

    pub(crate) fn writer(&self) -> Arc<PausedWrite> {
        Arc::clone(&self.0)
    }

    /// Waits until the paused write has read, decided and written, and holds its transaction.
    pub(crate) async fn reached(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.0.reached.notified())
            .await
            .expect("the paused write reached its respond");
    }

    /// Lets the paused write go on to its commit.
    pub(crate) fn release(&self) {
        *self.0.released.lock().unwrap() = true;
        self.0.release.notify_one();
    }

    pub(crate) fn calls(&self) -> u32 {
        self.0.calls.load(Ordering::SeqCst)
    }
}

impl Drop for Pause {
    fn drop(&mut self) {
        self.release();
    }
}

impl PausedWrite {
    /// Called from `respond`, inside the write's transaction. Retries pass straight through.
    pub(crate) fn hold(&self) {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            tokio::task::block_in_place(|| {
                self.reached.notify_one();
                let _released = self
                    .release
                    .wait_while(self.released.lock().unwrap(), |released| !*released)
                    .unwrap();
            });
        }
    }
}
