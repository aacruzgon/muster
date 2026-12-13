//! A test runtime with room for the embedded engine. Shared by this crate's integration tests
//! and its unit tests, which include it with `#[path]`: it names neither `muster_store` nor
//! `muster-testkit`, so a unit test that includes it gets no second copy of the crate.

use core::future::Future;

/// The stack each test thread gets. A debug build of the embedded engine overflows the
/// default 2 MiB on a schema-sized query.
pub(crate) const STACK: usize = 64 << 20;

/// Runs `f` to completion on a multi-threaded runtime whose threads, and the thread that
/// blocks on it, have [`STACK`] bytes of stack.
pub(crate) fn run<F, Fut>(f: F) -> Fut::Output
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future,
    Fut::Output: Send + 'static,
{
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_stack_size(STACK)
                .enable_all()
                .build()
                .expect("a test runtime")
                .block_on(f())
        })
        .expect("a test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}
