use super::*;
use serde_json::json;
use std::{
    cell::RefCell,
    process::{Command, Stdio},
    sync::{Arc, Barrier},
};

fn increment(path: &Path, field: &str) -> Result<()> {
    update(
        path,
        |target| Ok(read_object(target)?.unwrap_or_else(|| json!({}))),
        |config| {
            let count = config[field].as_u64().unwrap_or(0);
            thread::sleep(Duration::from_millis(1));
            config[field] = json!(count + 1);
            Ok(())
        },
        |target, config| {
            crate::fs_atomic::write_atomic(
                target,
                &serde_json::to_vec(config)?,
                &crate::fs_atomic::WriteOptions::default(),
            )
        },
    )
}

#[test]
fn thread_updates_preserve_all_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = Arc::new(dir.path().join("config.json"));
    let barrier = Arc::new(Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|index| {
            let path = path.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                for _ in 0..20 {
                    increment(&path, &format!("writer-{index}")).unwrap();
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    let final_config: serde_json::Value =
        serde_json::from_slice(&fs::read(&*path).unwrap()).unwrap();
    for index in 0..4 {
        assert_eq!(final_config[format!("writer-{index}")], 20);
    }
}

#[test]
fn lock_is_stable_and_released_on_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let result: Result<()> = run(&path, || bail!("synthetic edit failure"));
    assert!(result.is_err());
    assert!(lock_path(&path).unwrap().is_file());
    run(&path, || Ok(())).unwrap();
    assert!(!path.exists());
}

#[test]
fn lock_is_released_after_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let result = std::panic::catch_unwind(|| {
        let _: Result<()> = run(&path, || panic!("synthetic panic"));
    });
    assert!(result.is_err());
    run(&path, || Ok(())).unwrap();
}

#[test]
fn competing_lock_times_out_without_running_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let calls = RefCell::new(Vec::new());
    let _held = acquire(&path, Duration::from_secs(1)).unwrap();
    // Exercise the production transaction and its real LOCK_WAIT deadline.
    // Testing acquire alone cannot establish that all callbacks stay behind it.
    let result = update(
        &path,
        |_target| {
            calls.borrow_mut().push("load");
            Ok(read_object(&path)?.unwrap_or_else(|| json!({})))
        },
        |config| {
            calls.borrow_mut().push("edit");
            config["changed"] = json!(true);
            Ok(())
        },
        |_target, config| {
            calls.borrow_mut().push("commit");
            crate::fs_atomic::write_atomic(
                &path,
                &serde_json::to_vec(config)?,
                &crate::fs_atomic::WriteOptions::default(),
            )
        },
    );
    let error = result.unwrap_err();
    assert!(error.to_string().contains("timed out"));
    assert_eq!(calls.into_inner(), Vec::<&str>::new());
    assert!(!path.exists());
}

#[test]
fn parent_aliases_share_the_same_lock() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    let path = dir.path().join("config.json");
    let alias = dir.path().join("sub").join("..").join("config.json");
    let _held = acquire(&path, Duration::from_secs(1)).unwrap();
    assert!(acquire(&alias, Duration::from_millis(30)).is_err());
}

#[test]
fn leaf_symlink_update_preserves_the_alias_and_commits_to_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.json");
    let alias = dir.path().join("alias.json");
    fs::write(&target, br#"{"n":0}"#).unwrap();
    std::os::windows::fs::symlink_file("target.json", &alias).unwrap();

    increment(&alias, "n").unwrap();

    assert_eq!(read_object(&target).unwrap(), Some(json!({"n":1})));
    assert!(
        fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn leaf_symlink_chain_absolute_and_dangling_targets_keep_their_topology() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.json");
    let second = dir.path().join("second.json");
    let first = dir.path().join("first.json");
    fs::write(&target, br#"{"n":0}"#).unwrap();
    std::os::windows::fs::symlink_file("target.json", &second).unwrap();
    std::os::windows::fs::symlink_file("second.json", &first).unwrap();
    increment(&first, "n").unwrap();

    let absolute = dir.path().join("absolute.json");
    std::os::windows::fs::symlink_file(&target, &absolute).unwrap();
    increment(&absolute, "n").unwrap();

    assert_eq!(read_object(&target).unwrap(), Some(json!({"n":2})));
    for alias in [&first, &second, &absolute] {
        assert!(
            fs::symlink_metadata(alias)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    let dangling = dir.path().join("dangling.json");
    std::os::windows::fs::symlink_file("created.json", &dangling).unwrap();
    increment(&dangling, "n").unwrap();
    assert_eq!(
        read_object(&dir.path().join("created.json")).unwrap(),
        Some(json!({"n":1}))
    );
    assert!(
        fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

// Spawn this exact test in separate processes; the normal suite run is a no-op.
#[test]
fn process_worker() {
    let Some(path) = std::env::var_os("CODENESS_CONFIG_LOCK_FIXTURE") else {
        return;
    };
    let field = std::env::var("CODENESS_CONFIG_LOCK_FIELD").unwrap();
    for _ in 0..20 {
        increment(Path::new(&path), &field).unwrap();
    }
}

#[test]
fn separate_process_updates_preserve_all_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let prefix = module_path!().split_once("::").unwrap().1;
    let mut children: Vec<_> = (0..3)
        .map(|index| {
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("{prefix}::process_worker"),
                    "--test-threads=1",
                ])
                .env("CODENESS_CONFIG_LOCK_FIXTURE", &path)
                .env("CODENESS_CONFIG_LOCK_FIELD", format!("process-{index}"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(15);
    for child in &mut children {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            if Instant::now() >= deadline {
                for child in &mut children {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                panic!("worker process timeout");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    let final_config: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    for index in 0..3 {
        assert_eq!(final_config[format!("process-{index}")], 20);
    }
}

#[test]
fn no_op_does_not_commit_or_create_the_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let calls = RefCell::new(Vec::new());
    let result = update(
        &path,
        |_target| {
            calls.borrow_mut().push("load");
            Ok(read_object(&path)?.unwrap_or_else(|| json!({"a":1})))
        },
        |_| {
            calls.borrow_mut().push("edit");
            Ok(42)
        },
        |_, _| {
            calls.borrow_mut().push("commit");
            panic!("no-op must not commit");
        },
    )
    .unwrap();
    assert_eq!(result, 42);
    assert_eq!(calls.into_inner(), ["load", "edit"]);
    assert!(!path.exists());
}

#[test]
fn edit_restoring_the_loaded_value_does_not_commit_or_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let original = b"{ \"a\": 1, \"keep\": true }\n";
    fs::write(&path, original).unwrap();
    let calls = RefCell::new(Vec::new());
    let result = update(
        &path,
        |_target| {
            calls.borrow_mut().push("load");
            Ok(read_object(&path)?.unwrap())
        },
        |config| {
            calls.borrow_mut().push("edit");
            let before = config["a"].clone();
            config["a"] = json!(2);
            config["a"] = before;
            Ok(42)
        },
        |_, _| {
            calls.borrow_mut().push("commit");
            panic!("restored value must not commit");
        },
    )
    .unwrap();
    assert_eq!(result, 42);
    assert_eq!(calls.into_inner(), ["load", "edit"]);
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn changed_document_commits_once_after_load_and_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    fs::write(&path, br#"{"keep":1}"#).unwrap();
    let calls = RefCell::new(Vec::new());
    let result = update(
        &path,
        |_target| {
            calls.borrow_mut().push("load");
            Ok(read_object(&path)?.unwrap())
        },
        |config| {
            calls.borrow_mut().push("edit");
            assert_eq!(*config, json!({"keep":1}));
            config["added"] = json!(2);
            Ok(42)
        },
        |_target, config| {
            calls.borrow_mut().push("commit");
            assert_eq!(*config, json!({"keep":1,"added":2}));
            crate::fs_atomic::write_atomic(
                &path,
                &serde_json::to_vec(config)?,
                &crate::fs_atomic::WriteOptions::default(),
            )
        },
    )
    .unwrap();
    assert_eq!(result, 42);
    assert_eq!(calls.into_inner(), ["load", "edit", "commit"]);
    assert_eq!(
        read_object(&path).unwrap(),
        Some(json!({"keep":1,"added":2}))
    );
}

#[test]
fn failed_load_does_not_edit_or_commit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    fs::write(&path, br#"{"keep":1}"#).unwrap();
    let calls = RefCell::new(Vec::new());
    let result: Result<()> = update(
        &path,
        |_target| {
            calls.borrow_mut().push("load");
            bail!("synthetic load error");
        },
        |_| {
            calls.borrow_mut().push("edit");
            panic!("failed load must not edit");
        },
        |_, _| {
            calls.borrow_mut().push("commit");
            panic!("failed load must not commit");
        },
    );
    assert_eq!(result.unwrap_err().to_string(), "synthetic load error");
    assert_eq!(calls.into_inner(), ["load"]);
    assert_eq!(fs::read(&path).unwrap(), br#"{"keep":1}"#);
}

#[test]
fn failed_edit_does_not_commit_partial_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    fs::write(&path, br#"{"keep":1}"#).unwrap();
    let calls = RefCell::new(Vec::new());
    let result: Result<()> = update(
        &path,
        |_target| {
            calls.borrow_mut().push("load");
            Ok(read_object(&path)?.unwrap())
        },
        |config| {
            calls.borrow_mut().push("edit");
            config["keep"] = json!(2);
            bail!("synthetic edit error");
        },
        |_, _| {
            calls.borrow_mut().push("commit");
            panic!("failed edit must not commit");
        },
    );
    assert_eq!(result.unwrap_err().to_string(), "synthetic edit error");
    assert_eq!(calls.into_inner(), ["load", "edit"]);
    assert_eq!(fs::read(&path).unwrap(), br#"{"keep":1}"#);
}

#[test]
fn corrupt_non_object_and_unreadable_documents_never_become_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    for invalid in [b"{broken".as_slice(), b"[]", b"null", b"42"] {
        fs::write(&path, invalid).unwrap();
        let result = update(
            &path,
            |target| Ok(read_object(target)?.unwrap_or_else(|| json!({}))),
            |_| -> Result<()> { panic!("invalid input must not reach edit") },
            |_, _| panic!("invalid input must not reach commit"),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), invalid);
    }
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(read_object(&path).is_err());
}

#[test]
fn reader_accepts_bom_and_distinguishes_missing_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    assert_eq!(read_object(&path).unwrap(), None);
    fs::write(&path, b"\xef\xbb\xbf{\"a\":1}").unwrap();
    assert_eq!(read_object(&path).unwrap(), Some(json!({"a":1})));
}
