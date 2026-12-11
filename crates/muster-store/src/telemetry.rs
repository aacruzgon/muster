//! Per-call store observations. An observer follows its future across runtime threads.

use core::future::Future;
use core::time::Duration;
use std::sync::Arc;
use std::time::Instant;

use jiff::Timestamp;
use muster_core::RenewMode;

use crate::{StoreError, StoreResult, TransactionTimedOut};

/// An observation from a store call, using the store's fixed operation names.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum StoreEvent {
    /// One completed call, including all of its attempts.
    Call {
        /// The store method.
        operation: &'static str,
        /// The elapsed time, including retries.
        duration: Duration,
        /// Whether the store ended the call at its deadline.
        deadline: bool,
    },
    /// One completed write attempt, including whether it encountered a conflict.
    WriteAttempt {
        /// Whether the write attempt encountered a conflict.
        conflicted: bool,
        /// Whether this is the write's first attempt, so that counting these counts each
        /// write once, however often it is retried.
        first: bool,
    },
    /// An attempt encountered a transaction conflict.
    Conflict(&'static str),
    /// A new attempt is starting after a conflict.
    Retry(&'static str),
    /// An actual renewal committed.
    Renewal(RenewMode),
    /// The given number of claims were committed as expired.
    Expired(u64),
    /// A commit that wrote `task` or `event`, the tables with a change feed, succeeded.
    FeedCommit {
        /// The instant just before the commit was sent. Its versionstamp is taken at or
        /// after this, by the database's clock, which is the server host's.
        sent: Timestamp,
    },
}

type Observer = Arc<dyn Fn(StoreEvent) + Send + Sync>;

tokio::task_local! {
    static OBSERVER: Observer;
    static OPERATION: &'static str;
}

/// Runs work with a store observer local to its future.
pub async fn with_observer<T>(observer: Observer, work: impl Future<Output = T>) -> T {
    OBSERVER.scope(observer, work).await
}

pub(crate) async fn observe<T>(
    operation: &'static str,
    work: impl Future<Output = StoreResult<T>>,
) -> StoreResult<T> {
    if OBSERVER.try_with(|_| ()).is_err() {
        return work.await;
    }
    let start = Instant::now();
    let result = OPERATION.scope(operation, work).await;
    let deadline = matches!(&result, Err(StoreError::Unavailable(source))
        if source.downcast_ref::<TransactionTimedOut>().is_some());
    event(StoreEvent::Call {
        operation,
        duration: start.elapsed(),
        deadline,
    });
    result
}

pub(crate) fn event(event: StoreEvent) {
    let _ = OBSERVER.try_with(|observer| observer(event));
}

pub(crate) fn attempt(event_of: impl FnOnce(&'static str) -> StoreEvent) {
    let _ = OPERATION.try_with(|operation| event(event_of(operation)));
}
