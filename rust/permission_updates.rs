//! Apply permission-host updates to their declared source and settings file.

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::{
    config::{self, SettingSource, SettingsPaths},
    permissions::{
        PermissionMode, PermissionRule, PermissionRuleBehavior, PermissionRuleSource, Permissions,
    },
};

#[derive(Clone, Debug)]
pub(crate) struct PermissionUpdate {
    pub(crate) source: PermissionRuleSource,
    settings_source: Option<SettingSource>,
    change: Change,
}

#[derive(Clone, Debug)]
enum Change {
    Rules {
        operation: String,
        behavior: PermissionRuleBehavior,
        rules: Vec<String>,
    },
    Mode(PermissionMode),
    Directories {
        add: bool,
        directories: Vec<String>,
    },
}

impl PermissionUpdate {
    pub(crate) fn parse(value: &Value) -> Result<Self> {
        ensure!(
            crate::permission_prompt::permission_update_is_valid(value),
            "invalid permission update"
        );
        let (source, settings_source) = match value["destination"].as_str() {
            Some("userSettings") => (
                PermissionRuleSource::UserSettings,
                Some(SettingSource::User),
            ),
            Some("projectSettings") => (
                PermissionRuleSource::ProjectSettings,
                Some(SettingSource::Project),
            ),
            Some("localSettings") => (
                PermissionRuleSource::LocalSettings,
                Some(SettingSource::Local),
            ),
            Some("session") => (PermissionRuleSource::Session, None),
            Some("cliArg") => (PermissionRuleSource::CliArg, None),
            _ => bail!("invalid permission update destination"),
        };
        let kind = value["type"]
            .as_str()
            .context("permission update requires a type")?;
        let change = match kind {
            "addRules" | "replaceRules" | "removeRules" => {
                let behavior = match value["behavior"].as_str() {
                    Some("allow") => PermissionRuleBehavior::Allow,
                    Some("deny") => PermissionRuleBehavior::Deny,
                    Some("ask") => PermissionRuleBehavior::Ask,
                    _ => bail!("invalid permission rule behavior"),
                };
                let rules = value["rules"]
                    .as_array()
                    .context("permission update requires rules")?
                    .iter()
                    .map(|rule| {
                        let tool = rule["toolName"]
                            .as_str()
                            .context("rule requires a tool name")?;
                        ensure!(
                            !tool.trim().is_empty(),
                            "permission rule tool name is empty"
                        );
                        let rule =
                            config::permission_rule_to_string(tool, rule["ruleContent"].as_str());
                        Ok(canonical_permission_rule(&rule))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Change::Rules {
                    operation: kind.to_owned(),
                    behavior,
                    rules,
                }
            }
            "setMode" => Change::Mode(
                PermissionMode::parse(value["mode"].as_str().unwrap_or_default())
                    .context("invalid permission mode")?,
            ),
            "addDirectories" | "removeDirectories" => {
                let directories = value["directories"]
                    .as_array()
                    .context("permission update requires directories")?
                    .iter()
                    .map(|directory| {
                        let directory = directory.as_str().context("directory must be a string")?;
                        ensure!(
                            !directory.trim().is_empty(),
                            "permission directory is empty"
                        );
                        Ok(directory.to_owned())
                    })
                    .collect::<Result<Vec<_>>>()?;
                Change::Directories {
                    add: kind == "addDirectories",
                    directories,
                }
            }
            _ => bail!("unsupported permission update"),
        };
        Ok(Self {
            source,
            settings_source,
            change,
        })
    }

    pub(crate) fn mode(&self) -> Option<PermissionMode> {
        match self.change {
            Change::Mode(mode) => Some(mode),
            _ => None,
        }
    }

    pub(crate) fn directories(&self) -> Option<(bool, &[String])> {
        match &self.change {
            Change::Directories { add, directories } => Some((*add, directories)),
            _ => None,
        }
    }

    pub(crate) fn apply_to_policy(&self, policy: &mut Permissions) {
        match &self.change {
            Change::Rules {
                operation,
                behavior,
                rules,
            } => {
                if operation != "addRules" {
                    policy.remove_source_rules(
                        self.source,
                        *behavior,
                        (operation == "removeRules").then_some(rules.as_slice()),
                    );
                }
                if operation != "removeRules" {
                    *policy =
                        policy.with_permission_rules(rules.iter().map(|rule| PermissionRule {
                            source: self.source,
                            behavior: *behavior,
                            rule: rule.clone(),
                        }));
                }
            }
            Change::Mode(mode) => policy.apply_mode(*mode),
            Change::Directories { .. } => {} // The executor owns workspace roots.
        }
    }

    pub(crate) fn persist(&self, paths: &SettingsPaths) -> Result<()> {
        let Some(source) = self.settings_source else {
            return Ok(());
        };
        config::edit_settings_for_source(paths, source, |current| {
            if !current["permissions"].is_object() {
                current["permissions"] = json!({});
            }
            let permissions = current["permissions"]
                .as_object_mut()
                .expect("permissions object was normalized");
            match &self.change {
                Change::Rules {
                    operation,
                    behavior,
                    rules,
                } => {
                    let key = behavior.as_str();
                    if !permissions.get(key).is_some_and(Value::is_array) {
                        permissions.insert(key.into(), json!([]));
                    }
                    let effective = permissions
                        .get_mut(key)
                        .and_then(Value::as_array_mut)
                        .expect("permission rule list was normalized");
                    if operation == "replaceRules" {
                        effective.clear();
                    }
                    if operation == "removeRules" {
                        effective.retain(|rule| {
                            !rule.as_str().is_some_and(|text| {
                                rules.contains(&canonical_permission_rule(text))
                            })
                        });
                    } else {
                        for rule in rules {
                            let value = Value::String(rule.clone());
                            if !effective.contains(&value) {
                                effective.push(value);
                            }
                        }
                    }
                }
                Change::Mode(mode) => {
                    permissions.insert("defaultMode".into(), Value::String(mode.as_str().into()));
                }
                Change::Directories { add, directories } => {
                    if !permissions
                        .get("additionalDirectories")
                        .is_some_and(Value::is_array)
                    {
                        permissions.insert("additionalDirectories".into(), json!([]));
                    }
                    let effective = permissions
                        .get_mut("additionalDirectories")
                        .and_then(Value::as_array_mut)
                        .expect("additional directories were normalized");
                    if *add {
                        for directory in directories {
                            let identity = directory_identity(&paths.cwd, directory);
                            let already_granted = effective.iter().any(|entry| {
                                entry.as_str().is_some_and(|text| {
                                    directory_identity(&paths.cwd, text) == identity
                                })
                            });
                            if !already_granted {
                                effective.push(Value::String(directory.clone()));
                            }
                        }
                    } else {
                        let selected: Vec<_> = directories
                            .iter()
                            .map(|directory| directory_identity(&paths.cwd, directory))
                            .collect();
                        effective.retain(|directory| {
                            !directory.as_str().is_some_and(|text| {
                                selected.contains(&directory_identity(&paths.cwd, text))
                            })
                        });
                    }
                }
            }
            Ok(())
        })
    }
}

fn canonical_permission_rule(rule: &str) -> String {
    let (tool, content) = config::split_permission_rule(rule);
    config::permission_rule_to_string(crate::tools::canonical_tool_name(&tool), content.as_deref())
}

pub(crate) fn directory_identity(cwd: &Path, directory: &str) -> PathBuf {
    let path = cwd.join(directory);
    path.canonicalize()
        .unwrap_or_else(|_| crate::commands::lexical_absolute(&path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    const RULE_SPELLING_GROUPS: &[&[(&str, Option<&str>)]] = &[
        &[("Read", None), ("Read", Some("")), ("Read", Some("*"))],
        &[("Agent", None), ("Task", None)],
        &[
            ("TaskOutput", None),
            ("AgentOutputTool", None),
            ("BashOutputTool", None),
        ],
        &[("TaskStop", None), ("KillShell", None)],
        &[("Agent", Some("reviewer")), ("Task", Some("reviewer"))],
        &[("Read", Some("docs/(draft)\\notes.txt"))],
    ];

    fn rule_update(
        operation: &str,
        destination: &str,
        behavior: PermissionRuleBehavior,
        (tool, content): (&str, Option<&str>),
    ) -> PermissionUpdate {
        PermissionUpdate::parse(&json!({
            "type": operation,
            "destination": destination,
            "behavior": behavior.as_str(),
            "rules": [{"toolName": tool, "ruleContent": content}],
        }))
        .unwrap()
    }

    fn settings_with_rule(
        behavior: PermissionRuleBehavior,
        (tool, content): (&str, Option<&str>),
    ) -> Value {
        let mut settings = json!({"permissions": {}});
        settings["permissions"][behavior.as_str()] =
            json!([config::permission_rule_to_string(tool, content)]);
        settings
    }

    fn assert_same_rules(actual: &Permissions, expected: &Permissions) {
        assert_eq!(actual.grant_rules(), expected.grant_rules());
        assert_eq!(actual.ask_rules(), expected.ask_rules());
        assert_eq!(actual.summary(), expected.summary());
        assert_eq!(actual.effective_report(), expected.effective_report());
    }

    fn directory_update(operation: &str, destination: &str, directory: &str) -> PermissionUpdate {
        PermissionUpdate::parse(&json!({
            "type": operation,
            "destination": destination,
            "directories": [directory],
        }))
        .unwrap()
    }

    #[cfg(windows)]
    fn symlink_directory(target: &Path, link: &Path) {
        std::os::windows::fs::symlink_dir(target, link).unwrap();
    }

    #[cfg(unix)]
    fn symlink_directory(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn parse_accepts_each_destination_and_change_family() {
        let destinations = [
            ("userSettings", PermissionRuleSource::UserSettings),
            ("projectSettings", PermissionRuleSource::ProjectSettings),
            ("localSettings", PermissionRuleSource::LocalSettings),
            ("session", PermissionRuleSource::Session),
            ("cliArg", PermissionRuleSource::CliArg),
        ];
        for (destination, source) in destinations {
            let update = PermissionUpdate::parse(&json!({
                "type": "addRules",
                "destination": destination,
                "behavior": "allow",
                "rules": [{"toolName": "Read", "ruleContent": "*.rs"}],
            }))
            .expect("valid rule update");
            assert_eq!(update.source, source);
        }

        let mode = PermissionUpdate::parse(&json!({
            "type": "setMode",
            "destination": "session",
            "mode": "plan",
        }))
        .expect("valid mode update");
        assert_eq!(mode.mode(), Some(PermissionMode::Plan));

        let directories = PermissionUpdate::parse(&json!({
            "type": "removeDirectories",
            "destination": "cliArg",
            "directories": ["E:/workspace"],
        }))
        .expect("valid directory update");
        assert_eq!(
            directories.directories(),
            Some((false, &["E:/workspace".to_owned()][..]))
        );
    }

    #[test]
    fn parse_rejects_malformed_updates_before_policy_mutation() {
        let invalid = [
            json!({"type": "setMode", "destination": "session", "mode": "unknown"}),
            json!({"type": "addDirectories", "destination": "session", "directories": [""]}),
            json!({"type": "addDirectories", "destination": "session", "directories": [42]}),
            json!({"type": "addRules", "destination": "session", "behavior": "allow", "rules": [{"toolName": ""}]}),
        ];
        for value in invalid {
            assert!(
                PermissionUpdate::parse(&value).is_err(),
                "accepted invalid update: {value}"
            );
        }
    }

    #[test]
    fn parse_accepts_empty_rule_and_directory_updates() {
        for value in [
            json!({"type": "addRules", "destination": "session", "behavior": "allow", "rules": []}),
            json!({"type": "addDirectories", "destination": "session", "directories": []}),
        ] {
            assert!(PermissionUpdate::parse(&value).is_ok());
        }
    }

    #[test]
    fn parse_accepts_empty_rules_for_each_destination_operation_and_behavior() {
        let destinations = [
            "userSettings",
            "projectSettings",
            "localSettings",
            "session",
            "cliArg",
        ];
        let operations = ["addRules", "replaceRules", "removeRules"];
        let behaviors = ["allow", "deny", "ask"];

        for destination in destinations {
            for operation in operations {
                for behavior in behaviors {
                    let update = PermissionUpdate::parse(&json!({
                        "type": operation,
                        "destination": destination,
                        "behavior": behavior,
                        "rules": [],
                    }));
                    assert!(
                        update.is_ok(),
                        "empty rules are valid for {operation}/{behavior}/{destination}"
                    );
                }
            }
        }
    }

    #[test]
    fn parse_rejects_non_string_rule_fields_and_non_string_rule_content() {
        let invalid_rules = [
            json!([{"toolName": 42}]),
            json!([{"toolName": null}]),
            json!([{"ruleContent": "*.rs"}]),
            json!([{"toolName": "Read", "ruleContent": 42}]),
            json!([{"toolName": "Read", "ruleContent": false}]),
        ];
        for rules in invalid_rules {
            let value = json!({
                "type": "addRules",
                "destination": "session",
                "behavior": "allow",
                "rules": rules,
            });
            assert!(
                PermissionUpdate::parse(&value).is_err(),
                "accepted malformed rule fields: {value}"
            );
        }
    }

    #[test]
    fn concurrent_persisted_rule_updates_preserve_both_rules() {
        let directory = tempfile::tempdir().unwrap();
        let paths = Arc::new(config::SettingsPaths::from_parts(
            directory.path().join("home"),
            directory.path().join("legacy"),
            directory.path().join("cwd"),
            directory.path().join("managed"),
        ));
        let updates: Vec<_> = (0..16)
            .into_iter()
            .map(|content| {
                PermissionUpdate::parse(&json!({
                    "type": "addRules", "destination": "userSettings",
                    "behavior": "deny",
                    "rules": [{"toolName": "Read", "ruleContent": format!("rule-{content}")}],
                }))
                .unwrap()
            })
            .collect();
        let start = Arc::new(Barrier::new(updates.len()));
        std::thread::scope(|scope| {
            for update in updates {
                let paths = paths.clone();
                let start = start.clone();
                scope.spawn(move || {
                    start.wait();
                    update.persist(&paths).unwrap();
                });
            }
        });
        let settings: Value =
            serde_json::from_slice(&std::fs::read(paths.user_settings_file()).unwrap()).unwrap();
        let mut rules = settings["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        rules.sort_unstable();
        let mut expected = (0..16)
            .map(|content| format!("Read(rule-{content})"))
            .collect::<Vec<_>>();
        expected.sort_unstable();
        assert_eq!(
            rules,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    #[test]
    fn persisted_remove_rules_canonicalizes_wildcard_tool_rules() {
        let directory = tempfile::tempdir().unwrap();
        let paths = config::SettingsPaths::from_parts(
            directory.path().join("home"),
            directory.path().join("legacy"),
            directory.path().join("cwd"),
            directory.path().join("managed"),
        );
        std::fs::create_dir_all(paths.codeness_home.clone()).unwrap();
        std::fs::write(
            paths.user_settings_file(),
            br#"{"permissions":{"allow":["Read(*)"]}}"#,
        )
        .unwrap();
        let update = PermissionUpdate::parse(&json!({
            "type": "removeRules", "destination": "userSettings", "behavior": "allow",
            "rules": [{"toolName": "Read"}],
        }))
        .unwrap();
        update.persist(&paths).unwrap();
        let settings: Value =
            serde_json::from_slice(&std::fs::read(paths.user_settings_file()).unwrap()).unwrap();
        assert!(
            settings["permissions"]["allow"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn alias_and_wildcard_rule_sequences_match_settings_reload() {
        for destination in [
            "userSettings",
            "projectSettings",
            "localSettings",
            "session",
            "cliArg",
        ] {
            for behavior in PermissionRuleBehavior::ALL {
                for spellings in RULE_SPELLING_GROUPS {
                    for added in spellings.iter().copied() {
                        let update = rule_update("addRules", destination, behavior, added);
                        let settings = settings_with_rule(behavior, added);
                        let loaded = Permissions::default()
                            .with_settings_permissions(&settings, update.source);
                        let mut live = Permissions::default();
                        update.apply_to_policy(&mut live);
                        assert_same_rules(&live, &loaded);

                        for removed in spellings.iter().copied() {
                            for mut policy in [loaded.clone(), live.clone()] {
                                let remove =
                                    rule_update("removeRules", destination, behavior, removed);
                                remove.apply_to_policy(&mut policy);
                                assert_same_rules(&policy, &Permissions::default());

                                let replace =
                                    rule_update("replaceRules", destination, behavior, removed);
                                replace.apply_to_policy(&mut policy);
                                assert_same_rules(&policy, &loaded);
                                remove.apply_to_policy(&mut policy);
                                assert_same_rules(&policy, &Permissions::default());
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn alias_removal_keeps_identical_rules_owned_by_another_source() {
        for destination in [
            "userSettings",
            "projectSettings",
            "localSettings",
            "session",
            "cliArg",
        ] {
            for behavior in PermissionRuleBehavior::ALL {
                for spellings in RULE_SPELLING_GROUPS {
                    let settings = settings_with_rule(behavior, spellings[0]);
                    let expected = Permissions::default()
                        .with_settings_permissions(&settings, PermissionRuleSource::PolicySettings);
                    let mut live = expected.clone();
                    let alias = *spellings.last().unwrap();
                    rule_update("addRules", destination, behavior, alias)
                        .apply_to_policy(&mut live);
                    rule_update("removeRules", destination, behavior, spellings[0])
                        .apply_to_policy(&mut live);
                    assert_same_rules(&live, &expected);
                    live.remove_source_rules(PermissionRuleSource::PolicySettings, behavior, None);
                    assert_same_rules(&live, &Permissions::default());
                }
            }
        }
    }

    #[test]
    fn persisted_alias_sequences_match_live_policy_after_each_update() {
        let directory = tempfile::tempdir().unwrap();
        for (destination, source) in [
            ("userSettings", SettingSource::User),
            ("projectSettings", SettingSource::Project),
            ("localSettings", SettingSource::Local),
        ] {
            let paths = config::SettingsPaths::from_parts(
                directory.path().join(destination).join("home"),
                directory.path().join(destination).join("legacy"),
                directory.path().join(destination).join("cwd"),
                directory.path().join(destination).join("managed"),
            );
            let file = paths.settings_file_for(source).unwrap();
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            for behavior in PermissionRuleBehavior::ALL {
                for spellings in RULE_SPELLING_GROUPS {
                    let canonical = spellings[0];
                    let alias = *spellings.last().unwrap();
                    let settings = settings_with_rule(behavior, alias);
                    std::fs::write(&file, serde_json::to_vec(&settings).unwrap()).unwrap();
                    let mut live =
                        Permissions::default().with_settings_permissions(&settings, source.into());
                    for (operation, spelling) in [
                        ("removeRules", canonical),
                        ("addRules", alias),
                        ("replaceRules", canonical),
                        ("removeRules", alias),
                    ] {
                        let update = rule_update(operation, destination, behavior, spelling);
                        update.persist(&paths).unwrap();
                        update.apply_to_policy(&mut live);
                        let persisted: Value =
                            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                        let reloaded = Permissions::default()
                            .with_settings_permissions(&persisted, source.into());
                        assert_same_rules(&live, &reloaded);
                    }
                    assert_same_rules(&live, &Permissions::default());
                }
            }
        }
    }

    #[test]
    fn directory_alias_updates_match_workspace_roots_after_reload() {
        let directory = tempfile::tempdir().unwrap();
        for (destination, source) in [
            ("userSettings", SettingSource::User),
            ("projectSettings", SettingSource::Project),
            ("localSettings", SettingSource::Local),
        ] {
            let paths = config::SettingsPaths::from_parts(
                directory.path().join(destination).join("home"),
                directory.path().join(destination).join("legacy"),
                directory.path().join(destination).join("project"),
                directory.path().join(destination).join("managed"),
            );
            let file = paths.settings_file_for(source).unwrap();
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&paths.cwd).unwrap();
            let shared = paths.cwd.parent().unwrap().join("shared");
            let unrelated = paths.cwd.parent().unwrap().join("shared-other");
            std::fs::create_dir_all(&shared).unwrap();
            std::fs::create_dir_all(&unrelated).unwrap();
            symlink_directory(&shared, &paths.cwd.join("shared-alias"));
            let spellings = [
                "../shared".to_owned(),
                ".././shared".to_owned(),
                shared.to_string_lossy().into_owned(),
                shared
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                shared.to_string_lossy().replace('\\', "/"),
                "shared-alias".to_owned(),
            ];
            for stored in &spellings {
                for selected in &spellings {
                    let initial = json!({"permissions": {
                        "additionalDirectories": [stored, unrelated.to_string_lossy()],
                    }});
                    std::fs::write(&file, serde_json::to_vec(&initial).unwrap()).unwrap();
                    let mut live = crate::tools::Workspace::new(
                        &paths.cwd,
                        &[paths.cwd.join(stored), unrelated.clone()],
                    )
                    .unwrap();

                    let add = directory_update("addDirectories", destination, selected);
                    let additional = live
                        .prepare_additional_root_updates(&[(true, paths.cwd.join(selected))])
                        .unwrap();
                    add.persist(&paths).unwrap();
                    live.replace_additional_roots(additional);
                    let persisted: Value =
                        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                    assert_eq!(
                        persisted["permissions"]["additionalDirectories"]
                            .as_array()
                            .unwrap()
                            .len(),
                        2,
                        "duplicate directory grant for {stored:?}/{selected:?}"
                    );

                    let remove = directory_update("removeDirectories", destination, selected);
                    let additional = live
                        .prepare_additional_root_updates(&[(false, paths.cwd.join(selected))])
                        .unwrap();
                    remove.persist(&paths).unwrap();
                    live.replace_additional_roots(additional);
                    let persisted: Value =
                        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                    assert_eq!(
                        persisted["permissions"]["additionalDirectories"],
                        json!([unrelated.to_string_lossy()]),
                        "directory removal for {stored:?}/{selected:?}"
                    );
                    let additional: Vec<_> = persisted["permissions"]["additionalDirectories"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|entry| paths.cwd.join(entry.as_str().unwrap()))
                        .collect();
                    let reloaded = crate::tools::Workspace::new(&paths.cwd, &additional).unwrap();
                    assert_eq!(live.roots(), reloaded.roots());
                    assert_eq!(live.roots().len(), 2);
                }
            }
        }
    }

    #[test]
    fn removing_missing_directory_aliases_preserves_other_settings_sources() {
        let directory = tempfile::tempdir().unwrap();
        let paths = config::SettingsPaths::from_parts(
            directory.path().join("home"),
            directory.path().join("legacy"),
            directory.path().join("project"),
            directory.path().join("managed"),
        );
        let user_file = paths.user_settings_file();
        let project_file = paths.settings_file_for(SettingSource::Project).unwrap();
        std::fs::create_dir_all(user_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(project_file.parent().unwrap()).unwrap();
        let original = br#"{"permissions":{"additionalDirectories":["../missing/./shared"]}}"#;
        std::fs::write(&user_file, original).unwrap();
        std::fs::write(&project_file, original).unwrap();
        let selected = directory.path().join("missing/shared");
        assert!(!selected.exists());
        directory_update(
            "removeDirectories",
            "userSettings",
            &selected.to_string_lossy(),
        )
        .persist(&paths)
        .unwrap();
        let persisted: Value = serde_json::from_slice(&std::fs::read(&user_file).unwrap()).unwrap();
        assert_eq!(persisted["permissions"]["additionalDirectories"], json!([]));
        assert_eq!(std::fs::read(&project_file).unwrap(), original);
    }
}
