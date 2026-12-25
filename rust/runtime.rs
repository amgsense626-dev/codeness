//! Process-level singleton tokio runtime for async/await bridge.
//!
//! This module provides a shared tokio runtime that allows blocking code to
//! incrementally call async functions during the migration from reqwest::blocking
//! to full async/await.

use once_cell::sync::OnceCell;
use std::future::Future;
use tokio::runtime::Runtime;

/// Global tokio runtime singleton.
static RUNTIME: OnceCell<Runtime> = OnceCell::new();

/// Get or initialize the global tokio runtime.
///
/// Returns a reference to the shared runtime. The runtime is created lazily
/// on first access with a multi-threaded scheduler.
fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to create tokio runtime")
    })
}

/// Execute an async function on the global runtime from blocking context.
///
/// This is the bridge function that allows blocking code to call async functions.
/// It blocks the current thread until the async operation completes.
///
/// # Examples
///
/// ```ignore
/// let result = block_on(async {
///     // async work here
///     42
/// });
/// ```
pub fn block_on<F: Future>(future: F) -> F::Output {
    // Runtime::block_on panics when called from a thread already inside this
    // runtime ("Cannot start a runtime from within a runtime"). Callers on
    // the blocking path (count_tokens, json put/get) can be reached from
    // worker threads a previous block_on spawned, so detect that context
    // and run in place instead of panicking the whole turn.
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::block_in_place(|| runtime().block_on(future))
    } else {
        runtime().block_on(future)
    }
}

/// Run a synchronous caller's I/O on the process runtime. A current-thread
/// runtime cannot block in place. In that case a scoped thread drives the
/// borrowed future to completion on the process runtime before we return.
pub fn block_on_io<F>(future: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread)
    {
        return std::thread::scope(|scope| {
            scope
                .spawn(|| runtime().block_on(future))
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        });
    }
    block_on(future)
}
