//! The two answers a racer may give without having been judged, shared by the race tests
//! (docs/concurrency.md, "Retries and timeouts"): busy, when its conflicts outlasted the
//! store's retries, and the store's deadline, when the machine was too slow. A loaded
//! machine gives both with nothing wrong, so a race test takes them from a loser, and still
//! checks its guarantee against what the database holds.

use muster_store::{StoreError, TransactionTimedOut};
use muster_testkit::surreal::TEST_TRANSACTION_TIMEOUT;

/// Why a racer has no verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GaveUp {
    /// [`StoreError::Busy`]: every attempt conflicted. It wrote nothing.
    Busy,
    /// [`StoreError::Unavailable`] from [`TransactionTimedOut`]: the deadline passed. A commit
    /// already sent may still land, so only the database says whether it wrote.
    TimedOut,
}

impl GaveUp {
    /// `None` for any other error, which the test judges itself.
    pub(crate) fn from_error(e: &StoreError) -> Option<Self> {
        match e {
            StoreError::Busy => Some(Self::Busy),
            StoreError::ExpireAllStopped { source, .. } => Self::from_error(source),
            StoreError::Unavailable(source)
                if source.downcast_ref::<TransactionTimedOut>().is_some() =>
            {
                Some(Self::TimedOut)
            }
            _ => None,
        }
    }
}

/// How often one test's racers gave up.
#[derive(Debug, Default)]
pub(crate) struct GaveUps {
    runs: u32,
    /// Runs in which at least one racer gave up.
    short: u32,
    busy: u32,
    timed_out: u32,
}

impl GaveUps {
    /// Counts one run, in which `gave_up` names the racers that did. After a deadline it waits
    /// one more deadline, since a commit sent just before can still land, so the caller reads
    /// a database that holds still.
    pub(crate) async fn count(&mut self, gave_up: impl IntoIterator<Item = GaveUp>) {
        let (mut busy, mut timed_out) = (0, 0);
        for g in gave_up {
            match g {
                GaveUp::Busy => busy += 1,
                GaveUp::TimedOut => timed_out += 1,
            }
        }
        self.runs += 1;
        self.short += u32::from(busy + timed_out > 0);
        self.busy += busy;
        self.timed_out += timed_out;
        if timed_out > 0 {
            tokio::time::sleep(TEST_TRANSACTION_TIMEOUT).await;
        }
    }

    /// Prints the counts, and fails a test in which a quarter of the runs or more had a racer give
    /// up: it would have judged too little to pass, or the store is giving up more than load
    /// explains.
    pub(crate) fn report(&self, test: &str) {
        let Self {
            runs,
            short,
            busy,
            timed_out,
        } = self;
        eprintln!(
            "{test}: {busy} busy and {timed_out} past the deadline, in {short} of {runs} runs"
        );
        assert!(
            short * 4 < *runs,
            "a racer gave up in {short} of {runs} runs"
        );
    }
}
