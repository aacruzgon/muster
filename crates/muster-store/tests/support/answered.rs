//! A write sent until it is answered, for the tests whose writes race and must all land.
//!
//! A write whose conflicts outlast the store's retries is answered busy and has written nothing
//! (docs/concurrency.md, "Retries and timeouts"). Two writers are enough: on SurrealKV a retry can
//! begin before the winner's commit is visible, and conflict with it again. The caller then sends
//! the write again, and so does a test that needs its answer.

use core::time::Duration;

use muster_store::{StoreError, StoreResult};

/// How often a write is sent before its test fails. It ends a hang and no more: each busy answer
/// already stands for four attempts that met another's commit.
const SENDS: u32 = 50;

/// What `send` answers once it isn't busy, and whether it was busy before. `send` uses one
/// idempotency key, if it takes one, so a busy write that did store something would be replayed.
pub(crate) async fn answered<T, Fut>(send: impl Fn() -> Fut) -> (T, bool)
where
    Fut: Future<Output = StoreResult<T>>,
{
    let mut busy = false;
    for _ in 0..SENDS {
        match send().await {
            Ok(value) => return (value, busy),
            Err(StoreError::Busy) => busy = true,
            Err(e) => panic!("{e:?}"),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("busy {SENDS} times");
}
