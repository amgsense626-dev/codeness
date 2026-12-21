#![cfg(test)]
#![allow(dead_code)]

// Compile the actual task-store implementation with narrow shims for unrelated
// host services. Task persistence and TaskUpdate behavior are production code.

#[path = "../../rust/fs_atomic.rs"]
mod fs_atomic;
#[path = "../../rust/tools/json_ordered.rs"]
mod json_ordered;
#[path = "../../rust/tools/ordered_json.rs"]
mod ordered_json;
#[path = "../../rust/tools/task_store.rs"]
mod task_store;

mod todo {
    pub const VERIFICATION_AGENT_TYPE: &str = "verification";
}

mod workspace {
    use anyhow::{Context, Result, bail};
    use serde_json::{Map, Value};

    pub struct Workspace;

    impl Workspace {
        pub fn validate_input<'a>(
            input: &'a Value,
            required: &[&str],
            optional: &[&str],
        ) -> Result<&'a Map<String, Value>> {
            let map = input.as_object().context("tool input must be an object")?;
            for key in required {
                if !map.contains_key(*key) {
                    bail!("tool requires {key}");
                }
            }
            if map
                .keys()
                .any(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
            {
                bail!("tool input contains an unknown key");
            }
            Ok(map)
        }

        pub(crate) fn optional_str_in<'a>(
            value: Option<&'a Value>,
            key: &str,
        ) -> Result<Option<&'a str>> {
            match value {
                None => Ok(None),
                Some(Value::String(text)) => Ok(Some(text)),
                Some(_) => bail!("{key} must be a string"),
            }
        }
    }
}

mod session {
    use anyhow::Result;
    use std::path::Path;

    pub const MAX_LOCK_RECLAIM_ATTEMPTS: usize = 8;

    pub struct FileLockPayload;

    impl FileLockPayload {
        pub fn current() -> Self {
            Self
        }

        pub fn encode(&self) -> String {
            "test holder".to_owned()
        }
    }

    pub enum LockContention {
        Reclaimed,
        Held,
    }

    pub fn handle_existing_lock(_path: &Path) -> Result<LockContention> {
        Ok(LockContention::Held)
    }

    pub fn legacy_directory_lock_error(_path: &Path) -> Option<anyhow::Error> {
        None
    }
}

mod hooks {
    use anyhow::Result;
    use serde_json::Value;
    use std::{path::Path, sync::atomic::AtomicBool, time::Duration};

    pub const TOOL_HOOK_EXECUTION_TIMEOUT: Duration = Duration::from_secs(1);

    #[derive(Clone, Copy)]
    pub enum HookEvent {
        TaskCreated,
        TaskCompleted,
    }

    pub struct HookBaseInput;

    impl HookBaseInput {
        pub fn current_in(_session_id: String, _cwd: Option<&Path>) -> Self {
            Self
        }
    }

    pub struct HookContext<'a> {
        pub cancelled: &'a AtomicBool,
        pub timeout: Duration,
    }

    #[derive(Default)]
    pub struct HookRunResult {
        pub blocking_error: Option<String>,
    }

    #[derive(Debug)]
    pub struct ProcessHooks;

    impl ProcessHooks {
        pub fn run_result(
            &self,
            _event: HookEvent,
            _payload: &Value,
            _context: &HookContext<'_>,
        ) -> Result<HookRunResult> {
            Ok(HookRunResult::default())
        }
    }

    pub fn hook_input(_event: HookEvent, _base: &HookBaseInput, extra: Value) -> Value {
        extra
    }

    pub fn task_created_hook_message(error: &str) -> String {
        error.to_owned()
    }

    pub fn task_completed_hook_message(error: &str) -> String {
        error.to_owned()
    }
}

#[path = "../../rust/tools/team.rs"]
mod team;
#[path = "../../rust/words.rs"]
mod words;
#[path = "team_create.rs"]
mod team_create;

mod agents {
    pub const FILE_WRITE_TOOL_NAME: &str = "Write";
    pub const FILE_EDIT_TOOL_NAME: &str = "Edit";
}

mod team_secret_scanner {
    pub fn scan_for_secrets(_content: &str) -> Vec<()> {
        unreachable!("TeamCreate does not scan team memory")
    }

    pub fn team_mem_secret_error(_matches: &[()]) -> String {
        unreachable!("TeamCreate does not scan team memory")
    }
}

pub struct ToolDefinition {
    pub defer_loading: bool,
}

impl ToolDefinition {
    pub fn new(_name: &str, _description: &str, _schema: serde_json::Value) -> Self {
        Self {
            defer_loading: false,
        }
    }
}

fn swarms_enabled_from_env() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use crate::task_store::{TaskData, TaskPatch, TaskStore, TaskToolsContext, update};
    use serde_json::json;

    fn fresh_store() -> (tempfile::TempDir, TaskStore) {
        let home = tempfile::tempdir().expect("create isolated task-store home");
        let store = TaskStore::new(home.path(), "update-validation");
        let first = TaskData {
            subject: "original".to_owned(),
            ..TaskData::default()
        };
        let second = TaskData {
            subject: "blocker".to_owned(),
            ..TaskData::default()
        };
        assert_eq!(store.create(&first).expect("create task 1"), "1");
        assert_eq!(store.create(&second).expect("create task 2"), "2");
        (home, store)
    }

    #[test]
    fn malformed_relationship_arrays_leave_ordinary_patch_uncommitted() {
        for malformed in [
            json!({"taskId": "1", "subject": "new", "addBlocks": "not-an-array"}),
            json!({"taskId": "1", "subject": "new", "addBlockedBy": ["2", 3]}),
        ] {
            let (_home, store) = fresh_store();
            assert!(update(&store, &malformed, &TaskToolsContext::default()).is_err());
            let (_, task) = store.get("1").expect("task remains present");
            assert_eq!(task.subject, "original");
            assert!(task.blocks.is_empty());
            assert!(task.blocked_by.is_empty());
        }
    }

    #[test]
    fn malformed_metadata_remains_a_pre_write_validation_control() {
        let (_home, store) = fresh_store();
        let malformed = json!({"taskId": "1", "subject": "new", "metadata": "not-an-object"});

        assert!(update(&store, &malformed, &TaskToolsContext::default()).is_err());
        let (_, task) = store.get("1").expect("task remains present");
        assert_eq!(task.subject, "original");
        assert!(task.metadata.is_none());
    }

    #[test]
    fn deleted_status_keeps_its_legacy_early_return() {
        let (_home, store) = fresh_store();
        let deleted = json!({"taskId": "1", "status": "deleted", "addBlocks": "ignored"});

        update(&store, &deleted, &TaskToolsContext::default()).expect("legacy delete behavior");
        assert!(store.get("1").is_none());
    }

    #[test]
    fn valid_dependency_update_still_writes_both_sides_of_the_edge() {
        let (_home, store) = fresh_store();
        let valid = json!({"taskId": "1", "addBlocks": ["2"]});

        update(&store, &valid, &TaskToolsContext::default()).expect("valid dependency update");
        let (_, task) = store.get("1").expect("task 1 remains present");
        let (_, blocker) = store.get("2").expect("task 2 remains present");
        assert_eq!(task.blocks, vec!["2".to_owned()]);
        assert_eq!(blocker.blocked_by, vec!["1".to_owned()]);
    }

    #[test]
    fn missing_dependency_prevents_ordinary_and_relationship_writes() {
        for input in [
            json!({"taskId": "1", "addBlockedBy": ["999"]}),
            json!({"taskId": "1", "subject": "new", "addBlocks": ["2", "999"]}),
            json!({"taskId": "1", "subject": "new", "addBlocks": ["2"], "addBlockedBy": ["999"]}),
        ] {
            let (home, store) = fresh_store();
            let error = update(&store, &input, &TaskToolsContext::default()).unwrap_err();
            assert!(error.to_string().contains("999"), "{error:#}");
            let reopened = TaskStore::new(home.path(), store.list_id());
            let (_, task) = reopened.get("1").unwrap();
            assert_eq!(task.subject, "original");
            assert!(task.blocks.is_empty());
            assert!(task.blocked_by.is_empty());
            assert!(reopened.get("2").unwrap().1.blocked_by.is_empty());
        }
    }

    #[test]
    fn retry_repairs_either_side_of_an_edge_without_duplicating_it() {
        for outgoing in [true, false] {
            let (home, store) = fresh_store();
            let (input, patch) = if outgoing {
                (
                    json!({"taskId": "1", "addBlocks": ["2"]}),
                    TaskPatch {
                        blocks: Some(vec!["2".to_owned()]),
                        ..TaskPatch::default()
                    },
                )
            } else {
                (
                    json!({"taskId": "1", "addBlockedBy": ["2"]}),
                    TaskPatch {
                        blocked_by: Some(vec!["2".to_owned()]),
                        ..TaskPatch::default()
                    },
                )
            };
            assert!(store.update("1", &patch).unwrap());
            let field = if outgoing { "blocks" } else { "blockedBy" };
            for first_attempt in [true, false] {
                let receipt = update(&store, &input, &TaskToolsContext::default()).unwrap();
                assert_eq!(receipt.contains(field), first_attempt, "{receipt}");
                let reopened = TaskStore::new(home.path(), store.list_id());
                let (from, to) = if outgoing { ("1", "2") } else { ("2", "1") };
                assert_eq!(reopened.get(from).unwrap().1.blocks, [to]);
                assert_eq!(reopened.get(to).unwrap().1.blocked_by, [from]);
            }
        }
    }

    #[test]
    fn partial_dependency_failure_reports_edges_and_retries_both_sides() {
        use std::os::windows::fs::OpenOptionsExt;

        let (home, store) = fresh_store();
        assert_eq!(store.create(&TaskData::default()).unwrap(), "3");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(store.task_path("3"))
            .unwrap();
        let input = json!({"taskId": "1", "addBlocks": ["2", "3"]});
        let error = update(&store, &input, &TaskToolsContext::default()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("#1 -> #2"), "{error:#}");
        assert!(message.contains("#1 -> #3"), "{error:#}");
        drop(held);
        let reopened = TaskStore::new(home.path(), store.list_id());
        assert_eq!(reopened.get("2").unwrap().1.blocked_by, ["1"]);
        assert!(reopened.get("3").unwrap().1.blocked_by.is_empty());
        update(&reopened, &input, &TaskToolsContext::default()).unwrap();
        let repaired = TaskStore::new(home.path(), store.list_id());
        assert_eq!(repaired.get("1").unwrap().1.blocks, ["2", "3"]);
        assert_eq!(repaired.get("2").unwrap().1.blocked_by, ["1"]);
        assert_eq!(repaired.get("3").unwrap().1.blocked_by, ["1"]);
    }

    #[test]
    fn reset_reports_busy_task_and_retry_keeps_the_high_water_mark() {
        use std::os::windows::fs::OpenOptionsExt;

        for busy in ["1", "2"] {
            let (home, store) = fresh_store();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(store.task_path(busy))
                .unwrap();
            let error = store.reset().unwrap_err();
            assert!(
                error.to_string().contains(&format!("{busy}.json")),
                "{error:#}"
            );
            drop(held);
            let reopened = TaskStore::new(home.path(), store.list_id());
            assert_eq!(reopened.get("1").unwrap().1.subject, "original");
            assert_eq!(reopened.get("2").unwrap().1.subject, "blocker");
            reopened.reset().unwrap();
            let empty = TaskStore::new(home.path(), store.list_id());
            assert!(empty.list().is_empty());
            assert_eq!(empty.create(&TaskData::default()).unwrap(), "3");
        }
    }

    #[test]
    fn reset_rejects_non_file_before_removing_tasks() {
        let (home, store) = fresh_store();
        let directory = store.task_path("3");
        std::fs::create_dir(&directory).unwrap();
        let error = store.reset().unwrap_err();
        assert!(error.to_string().contains("3.json"), "{error:#}");
        assert!(directory.is_dir());
        let reopened = TaskStore::new(home.path(), store.list_id());
        assert_eq!(reopened.list().len(), 2);
        std::fs::remove_dir(directory).unwrap();
        reopened.reset().unwrap();
        assert_eq!(reopened.create(&TaskData::default()).unwrap(), "3");
    }

    #[test]
    fn retrying_deleted_status_repairs_references_after_partial_delete() {
        use std::os::windows::fs::OpenOptionsExt;

        let (home, store) = fresh_store();
        store.block("1", "2").unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(store.task_path("2"))
            .unwrap();
        let deleted = json!({"taskId": "1", "status": "deleted"});

        let error = update(&store, &deleted, &TaskToolsContext::default()).unwrap_err();
        assert!(!format!("{error:#}").is_empty());
        assert!(store.get("1").is_none());
        assert_eq!(store.get("2").unwrap().1.blocked_by, ["1"]);

        drop(held);
        assert_eq!(update(&store, &deleted, &TaskToolsContext::default()).unwrap(),
                   "Updated task #1 deleted");
        let reopened = TaskStore::new(home.path(), store.list_id());
        assert!(reopened.get("1").is_none());
        assert!(reopened.get("2").unwrap().1.blocked_by.is_empty());
        assert_eq!(reopened.create(&TaskData::default()).unwrap(), "3");
    }

    #[test]
    fn repeated_delete_without_node_or_stale_edges_keeps_missing_result() {
        let (_home, store) = fresh_store();
        assert!(store.delete("1").unwrap());
        assert!(!store.delete("1").unwrap());
    }

    #[test]
    fn deleting_a_missing_task_does_not_retire_an_unassigned_id() {
        let (_home, store) = fresh_store();
        assert!(!store.delete("999").unwrap());
        assert_eq!(store.create(&TaskData::default()).unwrap(), "3");
    }

    #[test]
    fn corrupt_high_water_mark_prevents_allocation_and_task_removal() {
        let (_home, store) = fresh_store();
        let mark = store.tasks_dir().join(".highwatermark");
        std::fs::write(&mark, "not-a-number").unwrap();
        assert!(store.create(&TaskData::default()).is_err());
        assert!(store.delete("2").is_err());
        assert!(store.reset().is_err());
        assert_eq!(std::fs::read_to_string(&mark).unwrap(), "not-a-number");
        assert_eq!(store.list().len(), 2);
        std::fs::write(&mark, "42\n").unwrap();
        assert_eq!(store.create(&TaskData::default()).unwrap(), "43");
    }

    #[test]
    fn unreadable_high_water_mark_does_not_default_to_zero() {
        use std::os::windows::fs::OpenOptionsExt;

        let (_home, store) = fresh_store();
        store.reset().unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(store.tasks_dir().join(".highwatermark"))
            .unwrap();
        assert!(store.create(&TaskData::default()).is_err());
        drop(held);
        assert_eq!(store.create(&TaskData::default()).unwrap(), "3");
    }

    #[test]
    fn delete_reports_an_unreadable_neighbor_and_retries_cleanup() {
        use std::os::windows::fs::OpenOptionsExt;

        let (_home, store) = fresh_store();
        assert!(store.block("1", "2").unwrap());
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(store.task_path("1"))
            .unwrap();
        let error = store.delete("2").unwrap_err();
        assert!(format!("{error:#}").contains("1.json"), "{error:#}");
        assert!(store.get("2").is_none());
        drop(held);
        assert_eq!(store.get("1").unwrap().1.blocks, ["2"]);
        assert!(store.delete("2").unwrap());
        assert!(store.get("1").unwrap().1.blocks.is_empty());
        assert_eq!(store.create(&TaskData::default()).unwrap(), "3");
    }
}
