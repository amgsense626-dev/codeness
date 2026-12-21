#[cfg(test)]
#[path = "../../rust/config_transaction.rs"]
mod config_transaction;
#[cfg(test)]
#[path = "../../rust/credential_document.rs"]
mod credential_document;
#[path = "../../rust/jsonc.rs"]
mod jsonc;
#[cfg(test)]
#[path = "../../rust/fs_atomic.rs"]
mod fs_atomic;
#[cfg(test)]
#[allow(dead_code)]
#[path = "../../rust/native_installer.rs"]
mod native_installer;
#[cfg(test)]
#[path = "../../rust/security.rs"]
mod security;
#[cfg(test)]
#[path = "../../rust/startup_settings.rs"]
mod startup_settings;
#[cfg(test)]
#[path = "../../rust/tip_persistence.rs"]
mod tip_persistence;
#[cfg(test)]
#[path = "../../rust/windows_process.rs"]
mod windows_process;
#[cfg(test)]
pub(crate) mod lifecycle {
    pub(crate) use crate::windows_process;
}
#[cfg(all(test, windows))]
#[path = "../../rust/pty.rs"]
mod pty;
#[cfg(all(test, windows))]
#[path = "pty_regressions.rs"]
mod pty_regressions;
