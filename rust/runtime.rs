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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_block_on_basic() {
        let result = block_on(async { 42 });
        assert_eq!(result, 42);
    }

    #[test]
    fn test_block_on_multiple_calls() {
        let first = block_on(async { "first" });
        let second = block_on(async { "second" });
        assert_eq!(first, "first");
        assert_eq!(second, "second");
    }

    #[test]
    fn test_runtime_singleton() {
        // Multiple calls should use the same runtime without panicking
        let _result1 = block_on(async { 1 });
        let _result2 = block_on(async { 2 });
    }
}
