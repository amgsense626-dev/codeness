//! Change and restore test environment variables under one lock. Use a single
//! guard for every variable a test needs to change together.

use std::ffi::OsString;
use std::sync::MutexGuard;

/// The one process-wide lock every test that reads or writes the environment
/// must hold for the duration of its observation.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn lock_test_env() -> MutexGuard<'static, ()> {
    #[cfg(test)]
    {
        // One mutex for the whole test binary: the bin's `test_support` and
        // this guard must serialise the same process environment, and the
        // `test_support` file is shared with integration-test crates.
        crate::test_support::lock_test_env()
    }
    





     
    #[cfg(not(test))]
    {
        unreachable!("env_guard::lock_test_env is only called from test code")
    }
}

/// Restores the original values before releasing the process-wide test lock.
/// The lock is not reentrant: use `set_multiple` instead of nesting guards.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvGuard {
    vars: Vec<(String, Option<OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl EnvGuard {
    /// Set an environment variable and return a guard that will restore it.
    ///
    /// The variable will be set to `value` while the guard is held, and restored
    /// to its previous value (or removed if it didn't exist) when dropped.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set(name: &str, value: &str) -> Self {
        let lock = lock_test_env();

        let previous = std::env::var_os(name);

        // SAFETY: TEST_ENV_LOCK is held exclusively, preventing any other thread
        // from reading or writing this env var until the guard is dropped.
        unsafe {
            std::env::set_var(name, value);
        }

        Self {
            vars: vec![(name.to_owned(), previous)],
            _lock: lock,
        }
    }

    /// Set multiple environment variables and return a guard that will restore them.
    ///
    /// All variables will be set to their corresponding values while the guard is
    /// held, and restored when dropped.
    pub fn set_multiple(vars: &[(&str, &str)]) -> Self {
        let lock = lock_test_env();

        let saved: Vec<(String, Option<OsString>)> = vars
            .iter()
            .map(|(name, _)| (name.to_string(), std::env::var_os(name)))
            .collect();

        for (name, value) in vars {
            // SAFETY: TEST_ENV_LOCK is held exclusively
            unsafe {
                std::env::set_var(name, value);
            }
        }

        Self {
            vars: saved,
            _lock: lock,
        }
    }

    /// Remove an environment variable and return a guard that will restore it.
    ///
    /// The variable will be removed while the guard is held, and restored to its
    /// previous value (or remain removed if it didn't exist) when dropped.
    pub fn remove(name: &str) -> Self {
        let lock = lock_test_env();

        let previous = std::env::var_os(name);

        // SAFETY: TEST_ENV_LOCK is held exclusively
        unsafe {
            std::env::remove_var(name);
        }

        Self {
            vars: vec![(name.to_owned(), previous)],
            _lock: lock,
        }
    }

    /// Set an environment variable to an optional value.
    ///
    /// If `value` is Some, the variable is set. If None, it's removed.
    /// The previous value is restored when the guard drops.
    pub fn set_optional(name: &str, value: Option<&str>) -> Self {
        let lock = lock_test_env();

        let previous = std::env::var_os(name);

        // SAFETY: TEST_ENV_LOCK is held exclusively
        match value {
            Some(v) => unsafe { std::env::set_var(name, v) },
            None => unsafe { std::env::remove_var(name) },
        }

        Self {
            vars: vec![(name.to_owned(), previous)],
            _lock: lock,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, previous) in &self.vars {
            // SAFETY: TEST_ENV_LOCK is still held by self._lock, so no other
            // thread can observe these changes until after this Drop completes.
            match previous {
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

































































































































 
