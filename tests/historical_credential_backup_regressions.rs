use super::{clear_managed_api_key, migrate_plaintext_managed_key, store_primary_api_key};
use crate::config::SettingsPaths;
use serde_json::json;
use std::fs;

fn paths(root: &std::path::Path) -> SettingsPaths {
    SettingsPaths::from_parts(root, root, root, root.join("managed"))
}

fn assert_historical_backups_are_sanitized(paths: &SettingsPaths) {
    let backup = paths.backup_dir().join(".claude.json.corrupted.10");
    let regular = paths.backup_dir().join(".claude.json.backup.11");
    let adjacent = paths
        .legacy_global_config_file()
        .with_extension("json.backup.12");
    let text = fs::read_to_string(backup).unwrap();
    assert!(!text.contains("synthetic-historical-key"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["keep"],
        json!(true)
    );
    for path in [regular, adjacent] {
        let text = fs::read_to_string(path).unwrap();
        assert!(!text.contains("synthetic-historical-key"));
    }
}

fn seed_historical_backups(paths: &SettingsPaths) {
    fs::create_dir_all(paths.backup_dir()).unwrap();
    let file = paths.legacy_global_config_file();
    let key = "synthetic-historical-key";
    let jsonc = format!("{{// historical comment\n\"primaryApiKey\":\"{key}\",\"keep\":true,}}");
    fs::write(paths.backup_dir().join(".claude.json.corrupted.10"), &jsonc).unwrap();
    fs::write(paths.backup_dir().join(".claude.json.backup.11"), &jsonc).unwrap();
    fs::write(file.with_extension("json.backup.12"), &jsonc).unwrap();
}

#[cfg(windows)]
#[test]
fn login_migration_and_logout_sanitize_historical_jsonc_backups() {
    for operation in ["login", "migration", "logout"] {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        seed_historical_backups(&paths);
        let key = "synthetic-new-login-key";
        let file = paths.legacy_global_config_file();
        fs::write(&file, json!({"keep": true}).to_string()).unwrap();
        match operation {
            "login" => store_primary_api_key(key, &paths).unwrap(),
            "migration" => {
                fs::write(&file, json!({"primaryApiKey":key, "keep":true}).to_string()).unwrap();
                migrate_plaintext_managed_key(key, &paths).unwrap();
            }
            "logout" => {
                fs::write(
                    &file,
                    json!({"primaryApiKey":"synthetic-historical-key"}).to_string(),
                )
                .unwrap();
                assert!(clear_managed_api_key(&paths).unwrap());
            }
            _ => unreachable!(),
        }
        assert_historical_backups_are_sanitized(&paths);
    }
}
