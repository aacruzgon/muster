//! Holding racing writes inside their transactions, shared by the race tests: a write's `respond`
//! runs after it has read, decided and written, and before it commits
//! ([`muster_store::Respond`]).

use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;
use std::sync::{Arc, Condvar, Mutex};

use muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT;

/// How long a gate waits for the racers: half a test's store deadline, so that a racer held
/// here, whose deadline is running, still has the other half to commit, and a starved machine
/// gets far more than it takes to reach the gate.
const GATE_PATIENCE: Duration = TEST_TRANSACTION_TIMEOUT.checked_div(2).unwrap();

/// Holds `n` racing writes inside their transactions, each after it has read, decided and
/// written and before it commits, until all `n` have: every snapshot is taken before anyone
/// commits (P0.5's barrier after every racer's read).
pub(crate) struct Gate {
    n: usize,
    arrived: Mutex<usize>,
    all_here: Condvar,
}

impl Gate {
    pub(crate) fn new(n: usize) -> Arc<Self> {
        Arc::new(Self {
            n,
            arrived: Mutex::new(0),
            all_here: Condvar::new(),
        })
    }

    /// Counts a racer as arrived without holding it: one that gave up before it wrote, which
    /// the others needn't wait for.
    pub(crate) fn arrive(&self) {
        *self.arrived.lock().unwrap() += 1;
        self.all_here.notify_all();
    }

    /// Waits until `n` racers have arrived, without arriving: for a write that can't be held, and
    /// so has to run while the other holds.
    #[allow(
        dead_code,
        clippy::allow_attributes,
        reason = "only one of the suites that share this file has such a write"
    )]
    pub(crate) async fn others(&self, n: usize) {
        let waited = tokio::time::timeout(GATE_PATIENCE, async {
            while *self.arrived.lock().unwrap() < n {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        waited.await.expect("the other racer decided and wrote");
    }

    /// Waits, on a blocking thread, until all `n` racers have arrived.
    pub(crate) fn wait(&self) {
        tokio::task::block_in_place(|| {
            let mut here = self.arrived.lock().unwrap();
            *here += 1;
            self.all_here.notify_all();
            let (here, waited) = self
                .all_here
                .wait_timeout_while(here, GATE_PATIENCE, |h| *h < self.n)
                .unwrap();
            assert!(
                !waited.timed_out(),
                "only {} of {} racers decided and wrote",
                *here,
                self.n
            );
        });
    }
}

/// One racing write's attempts: how many times it decided and wrote (its `respond` calls),
/// holding at its gate, if it has one, on the first.
pub(crate) struct Attempts {
    gate: Option<Arc<Gate>>,
    calls: AtomicU32,
}

impl Attempts {
    pub(crate) fn new(gate: Option<&Arc<Gate>>) -> Arc<Self> {
        Arc::new(Self {
            gate: gate.cloned(),
            calls: AtomicU32::new(0),
        })
    }

    /// Called from `respond`, inside the write's transaction.
    pub(crate) fn wrote(&self) {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0
            && let Some(gate) = &self.gate
        {
            gate.wait();
        }
    }

    /// Called once the write has returned: if it never wrote, its gate stops waiting for it.
    pub(crate) fn finished(&self) {
        if self.calls() == 0
            && let Some(gate) = &self.gate
        {
            gate.arrive();
        }
    }

    pub(crate) fn calls(&self) -> u32 {
        self.calls.load(Ordering::SeqCst)
    }
}
