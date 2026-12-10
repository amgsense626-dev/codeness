//! Concurrency utilities and safe lock access patterns.
//!
//! This module provides wrappers and helpers for safe concurrent access to shared state,
//! addressing the lock poisoning risks from `.lock().unwrap()` patterns throughout the codebase.
//!
//! # Migration Guide
//!
//! ## Old Pattern (std::sync::Mutex)
//! ```ignore
//! use std::sync::{Arc, Mutex};
//! let data = Arc::new(Mutex::new(vec![]));
//! let items = data.lock().unwrap(); // PANICS on poisoned lock!
//! ```
//!
//! ## New Pattern (parking_lot::Mutex)
//! ```ignore
//! use parking_lot::Mutex;
//! use std::sync::Arc;
//! let data = Arc::new(Mutex::new(vec![]));
//! let items = data.lock(); // Never panics, no poisoning concept
//! ```
//!
//! ## Gradual Migration (std::sync::Mutex with error handling)
//! ```ignore
//! use std::sync::{Arc, Mutex};
//! let data = Arc::new(Mutex::new(vec![]));
//! let items = lock_or_err(&data, "data lock")?; // Returns Result
//! ```
//!
//! # Performance Characteristics
//!
//! - `parking_lot::Mutex`: 2-3x faster than `std::sync::Mutex`, smaller memory footprint
//! - `parking_lot::RwLock`: Better fairness, no writer starvation
//! - No poisoning means simpler error handling

use std::fmt;
use std::sync::{Mutex, PoisonError, RwLock};

/// Error type for lock acquisition failures.
#[derive(Debug)]
pub struct LockError {
    pub context: String,
    pub kind: LockErrorKind,
}

#[derive(Debug)]
pub enum LockErrorKind {
    Poisoned,
    Timeout,
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Failed to acquire lock '{}': {:?}",
            self.context, self.kind
        )
    }
}

impl std::error::Error for LockError {}

impl From<LockError> for std::io::Error {
    fn from(err: LockError) -> Self {
        std::io::Error::new(std::io::ErrorKind::Other, err.to_string())
    }
}

/// Safely lock a `std::sync::Mutex`, converting poison errors to `LockError`.
///
/// # Example
/// ```ignore
/// let data = Arc::new(Mutex::new(vec![]));
/// let mut items = lock_or_err(&data, "message queue")?;
/// items.push("item");
/// ```
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn lock_or_err<'a, T>(
    mutex: &'a Mutex<T>,
    context: &str,
) -> Result<std::sync::MutexGuard<'a, T>, LockError> {
    mutex.lock().map_err(|_| LockError {
        context: context.to_string(),
        kind: LockErrorKind::Poisoned,
    })
}

/// Safely acquire a read lock on `std::sync::RwLock`, converting poison errors to `LockError`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_or_err<'a, T>(
    rwlock: &'a RwLock<T>,
    context: &str,
) -> Result<std::sync::RwLockReadGuard<'a, T>, LockError> {
    rwlock.read().map_err(|_| LockError {
        context: context.to_string(),
        kind: LockErrorKind::Poisoned,
    })
}

/// Safely acquire a write lock on `std::sync::RwLock`, converting poison errors to `LockError`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_or_err<'a, T>(
    rwlock: &'a RwLock<T>,
    context: &'a str,
) -> Result<std::sync::RwLockWriteGuard<'a, T>, LockError> {
    rwlock.write().map_err(|_| LockError {
        context: context.to_string(),
        kind: LockErrorKind::Poisoned,
    })
}

/// Helper to recover from a poisoned lock by clearing the poison and returning the guard.
///
/// **Warning**: Only use this when you're certain the data is in a consistent state.
/// Poison indicates a panic occurred while the lock was held, which may have left
/// the data corrupted.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn recover_poisoned<'a, T>(
    result: Result<std::sync::MutexGuard<'a, T>, PoisonError<std::sync::MutexGuard<'a, T>>>,
) -> std::sync::MutexGuard<'a, T> {
    match result {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Atomic flag utilities for lock-free boolean state.
///
/// Use `AtomicBool` instead of `Arc<Mutex<bool>>` for simple flags.
pub mod atomic_flags {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Create a new shared atomic boolean flag.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new_flag(initial: bool) -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(initial))
    }

    /// Set a flag and return the previous value.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set(flag: &AtomicBool, value: bool) -> bool {
        flag.swap(value, Ordering::SeqCst)
    }

    /// Get the current value of a flag.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn get(flag: &AtomicBool) -> bool {
        flag.load(Ordering::SeqCst)
    }

    /// Set flag to true if it was false, returning whether the operation succeeded.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn try_set(flag: &AtomicBool) -> bool {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}























































 
