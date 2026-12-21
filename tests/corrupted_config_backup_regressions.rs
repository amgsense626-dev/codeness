use super::{backup_config_file, load_global_config, warn_and_backup_corrupted_config};
use serde_json::json;
use std::fs;
use std::path::Path;

#[test]
fn corrupted_backup_redacts_legacy_keys_and_preserves_other_settings() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    let backups = dir.path().join("backups");
    let secret = "synthetic-legacy-key-never-back-up";
    fs::write(&file, format!("{{\"primaryApiKey\":\"{secret}\", \"customApiKeyResponses\": {{\"approved\":[\"{secret}\", \"keep\"]}}, \"keep\": true}} trailing")).unwrap();

    let loaded = load_global_config(&file, &json!({"theme":"dark"}), &backups, 10);
    assert!(loaded.corrupted);
    let backup = loaded.backup_created.expect("redacted recovery backup");
    let bytes = fs::read(&backup).unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert!(!text.contains(secret));
    let recovered: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(recovered.get("primaryApiKey").is_none());
    assert_eq!(
        recovered["customApiKeyResponses"]["approved"],
        json!(["keep"])
    );
    assert_eq!(recovered["keep"], true);
    assert_eq!(fs::read_to_string(&file).unwrap().contains(secret), true);

    let repeated = load_global_config(&file, &json!({"theme":"dark"}), &backups, 10);
    assert!(repeated.backup_created.is_none());
    assert_eq!(fs::read_dir(&backups).unwrap().count(), 1);
}

#[test]
fn invalid_json_never_creates_a_verbatim_recovery_backup() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    let backups = dir.path().join("backups");
    let secret = "synthetic-truncated-key-must-not-copy";
    fs::write(&file, format!("{{\"primaryApiKey\":\"{secret}\"")).unwrap();

    let loaded = load_global_config(&file, &json!({"theme":"dark"}), &backups, 20);
    assert!(loaded.corrupted);
    assert!(loaded.backup_created.is_none());
    assert!(
        loaded
            .messages
            .iter()
            .any(|message| message.contains("not backed up"))
    );
    assert!(!backups.exists());
    warn_and_backup_corrupted_config(&file, &backups);
    assert!(!backups.exists());
}

#[test]
fn backup_write_failure_does_not_replace_or_copy_the_original() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    let backups = dir.path().join("backups");
    let secret = "synthetic-no-write-backup";
    let original = format!("{{\"primaryApiKey\":\"{secret}\"}} trailing");
    fs::write(&file, &original).unwrap();
    fs::write(&backups, b"not a directory").unwrap();

    let loaded = load_global_config(&file, &json!({"theme":"dark"}), &backups, 30);
    assert!(loaded.backup_created.is_none());
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    assert_eq!(fs::read(&backups).unwrap(), b"not a directory");
}

#[test]
fn duplicate_json_keys_cannot_hide_legacy_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    let backups = dir.path().join("backups");
    let first = "synthetic-first-key";
    let second = "synthetic-second-key";
    fs::write(
        &file,
        format!("{{\"primaryApiKey\":\"{first}\",\"primaryApiKey\":\"{second}\"}} trailing"),
    )
    .unwrap();

    let loaded = load_global_config(&file, &json!({"theme":"dark"}), &backups, 40);
    let text = fs::read_to_string(loaded.backup_created.unwrap()).unwrap();
    assert!(!text.contains(first));
    assert!(!text.contains(second));
}

#[test]
fn protected_envelopes_and_non_sensitive_backups_stay_unchanged() {
    let bytes = b"{\"codenessCredential\":{\"version\":1,\"protection\":\"dpapi-current-user\",\"payload\":\"AA\"}}";
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    fs::write(&file, bytes).unwrap();
    let created = backup_config_file(&file, &dir.path().join("backups"), 50, 0, 5).unwrap();
    assert_eq!(fs::read(created.unwrap()).unwrap(), bytes);
}

#[allow(dead_code)]
fn assert_backup_count(path: &Path, expected: usize) {
    assert_eq!(fs::read_dir(path).unwrap().count(), expected);
}
