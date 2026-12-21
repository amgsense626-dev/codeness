#![cfg(test)]
#![allow(dead_code)]

// Load the actual provider types and actual Codeness module. External I/O seams
// panic, never simulate a successful lock, encryption or atomic filesystem write.
// This harness can test pure patches/projection/rollback choice ONLY.
#[path = "../../rust/provider_types.rs"]
mod provider_types;
use provider_types::ApiFormat;

// The approval decision is the actual production pure module, not a copy or a
// simulated success. Its normalized provider output is not our commit input.
#[path = "../../rust/custom_api_storage.rs"]
mod custom_api_storage;

mod api {
    pub fn new_uuid() -> String {
        panic!("UUID generation is outside the pure Codeness transaction harness")
    }
}

mod config {
    pub fn normalize_path_nfc(path: &std::path::Path) -> std::path::PathBuf {
        path.to_path_buf()
    }

    pub fn home_dir() -> Option<std::path::PathBuf> {
        None
    }

    pub fn js_to_string(value: &serde_json::Value) -> String {
        match value {
            serde_json::Value::String(value) => value.clone(),
            serde_json::Value::Null => "null".to_owned(),
            other => other.to_string(),
        }
    }

    pub fn default_global_config() -> serde_json::Value {
        serde_json::Value::Object(serde_json::Map::new())
    }

    pub fn apply_settings_update(current: &mut serde_json::Value, update: &serde_json::Value) {
        if let (Some(current), Some(update)) = (current.as_object_mut(), update.as_object()) {
            current.extend(update.clone());
        }
    }

    pub fn mark_internal_write(_: &std::path::Path) {}

    pub fn update_global_config<T>(
        _: &std::path::Path,
        _: &serde_json::Value,
        _: Option<&std::path::Path>,
        _: impl FnOnce(&mut serde_json::Value) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        panic!("settings I/O is outside the pure Codeness transaction harness")
    }

    pub fn with_document_lock<T>(
        _: &std::path::Path,
        _: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        panic!("real sibling locking requires separate dynamic acceptance")
    }
}

mod auth {
    pub fn read_private_credential_file(
        _: &std::path::Path,
        _: u64,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Vec<u8>> {
        panic!("credential I/O is outside the pure Codeness transaction harness")
    }

    pub fn write_bounded_private_credential_file(
        _: &std::path::Path,
        _: &[u8],
        _: u64,
    ) -> anyhow::Result<Option<&'static str>> {
        panic!("DPAPI/credential I/O requires separate dynamic acceptance")
    }

    pub fn update_private_credential_document(
        _: &std::path::Path,
        _: impl FnOnce(&mut serde_json::Value) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        panic!("credential I/O is outside the pure Codeness transaction harness")
    }
}

mod fs_atomic {
    #[derive(Default)]
    pub struct WriteOptions;

    pub fn write_atomic(
        _: &std::path::Path,
        _: &[u8],
        _: &WriteOptions,
    ) -> anyhow::Result<()> {
        panic!("atomic filesystem writes require separate dynamic acceptance")
    }
}

#[path = "../../rust/codeness_config.rs"]
mod codeness_config;

// Compile the real import/export functions in this isolated harness; the
// stubs above make all filesystem/credential paths unavailable to tests.
#[path = "../../rust/legacy_config.rs"]
mod legacy_config;

#[cfg(test)]
#[path = "../legacy_config_import_regressions.rs"]
mod legacy_config_import_regressions;
