use super::*;
use std::{
    fs,
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

fn paths(root: &Path) -> SyncPaths {
    SyncPaths {
        user_settings: root.join("settings.json"),
        user_memory: root.join("CLAUDE.md"),
        local_settings: root.join("project").join("settings.local.json"),
        local_memory: root.join("project").join("CLAUDE.local.md"),
    }
}

fn user_settings_entry(content: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(USER_SETTINGS_KEY.to_owned(), content.to_owned())])
}

#[test]
fn remote_payload_is_replaced_verbatim_including_unknown_fields_and_scalars() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());

    for content in [
        "{ \"futureSetting\": { \"keep\": [1, true, null] }, \"known\": 2 }\n",
        "42\n",
    ] {
        let report = apply_remote_entries(&paths, &user_settings_entry(content), None);
        assert_eq!(report.applied_count, 1);
        assert_eq!(fs::read(&paths.user_settings).unwrap(), content.as_bytes());
    }
}

#[test]
fn no_remote_edit_leaves_unknown_existing_settings_bytes_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let original = b"{\n  \"futureSetting\": { \"keep\": [1, true, null] },\n  \"known\": 2\n}\n";
    fs::write(&paths.user_settings, original).unwrap();

    let report = apply_remote_entries(&paths, &BTreeMap::new(), None);

    assert_eq!(report.applied_count, 0);
    assert_eq!(fs::read(&paths.user_settings).unwrap(), original);
}

#[test]
fn remote_write_waits_for_the_config_editor_transaction_lock() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let file = paths.user_settings.clone();
    let original = br#"{"editorValue":0,"futureSetting":{"keep":true}}"#;
    fs::write(&file, original).unwrap();

    let (editor_locked_tx, editor_locked_rx) = mpsc::sync_channel(0);
    let (release_editor_tx, release_editor_rx) = mpsc::sync_channel(0);
    let (event_tx, event_rx) = mpsc::channel();
    let editor_file = file.clone();
    let editor_event_tx = event_tx.clone();
    let editor = thread::spawn(move || {
        crate::config::with_document_lock(&editor_file, || {
            editor_locked_tx.send(()).unwrap();
            release_editor_rx.recv().unwrap();

            // Mirror a settings editor's read/edit/atomic-commit sequence while
            // holding the same document transaction lock.
            let mut current: Value = serde_json::from_slice(&fs::read(&editor_file)?)?;
            current["editorValue"] = serde_json::json!(1);
            crate::config::write_text_atomically(&editor_file, &serde_json::to_vec(&current)?)?;
            editor_event_tx.send("editor-committed").unwrap();
            Ok(())
        })
        .unwrap();
    });
    editor_locked_rx.recv().unwrap();

    let (remote_started_tx, remote_started_rx) = mpsc::sync_channel(0);
    let (remote_done_tx, remote_done_rx) = mpsc::channel();
    let remote_paths = paths.clone();
    let remote_content = "{ \"remote\": true, \"futureSetting\": { \"raw\": \"kept\" } }\n";
    let remote_entries = user_settings_entry(remote_content);
    let remote_event_tx = event_tx;
    let remote = thread::spawn(move || {
        remote_started_tx.send(()).unwrap();
        let report = apply_remote_entries(&remote_paths, &remote_entries, None);
        remote_event_tx.send("remote-committed").unwrap();
        remote_done_tx.send(report).unwrap();
    });
    remote_started_rx.recv().unwrap();

    assert!(matches!(
        remote_done_rx.recv_timeout(Duration::from_millis(100)),
        Err(RecvTimeoutError::Timeout)
    ));
    release_editor_tx.send(()).unwrap();

    editor.join().unwrap();
    let report = remote_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    remote.join().unwrap();

    assert_eq!(report.applied_count, 1);
    assert_eq!(
        event_rx.try_iter().collect::<Vec<_>>(),
        vec!["editor-committed", "remote-committed"]
    );
    assert_eq!(fs::read(&file).unwrap(), remote_content.as_bytes());
}

#[test]
fn timed_out_remote_write_is_reported_as_a_failed_download() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let file = paths.user_settings.clone();
    fs::write(&file, b"original").unwrap();

    let (locked_tx, locked_rx) = mpsc::sync_channel(0);
    let (release_tx, release_rx) = mpsc::sync_channel(0);
    let held_file = file.clone();
    let holder = thread::spawn(move || {
        crate::config::with_document_lock(&held_file, || {
            locked_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok(())
        })
        .unwrap();
    });
    locked_rx.recv().unwrap();

    // This uses the real lock deadline while holding the same production lock,
    // so the test proves the timeout reaches the download's caller-visible result.
    let outcome = download_with(
        true,
        0,
        &|| {
            FetchResult::Data(UserSyncData {
                entries: user_settings_entry("remote"),
                ..UserSyncData::default()
            })
        },
        &|_| Duration::ZERO,
        &|_| {},
        &paths,
        None,
    );
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    match &outcome {
        DownloadOutcome::ApplyFailed(report) => {
            assert_eq!(report.applied_count, 0);
            assert_eq!(report.write_errors.len(), 1);
            assert!(report.write_errors[0].contains("timed out"));
        }
        other => panic!("expected a failed apply, got {other:?}"),
    }
    assert!(!outcome.applied());
    assert_eq!(fs::read(&file).unwrap(), b"original");
}

#[test]
fn mixed_remote_write_results_keep_successes_and_fail_the_apply() {
    let dir = tempfile::tempdir().unwrap();
    let blocked_parent = dir.path().join("not-a-directory");
    fs::write(&blocked_parent, b"blocker").unwrap();
    let paths = SyncPaths {
        user_settings: dir.path().join("settings.json"),
        user_memory: blocked_parent.join("CLAUDE.md"),
        local_settings: dir.path().join("project").join("settings.local.json"),
        local_memory: dir.path().join("project").join("CLAUDE.local.md"),
    };
    let settings_content = "remote settings";
    let entries = BTreeMap::from([
        (USER_SETTINGS_KEY.to_owned(), settings_content.to_owned()),
        (USER_MEMORY_KEY.to_owned(), "remote memory".to_owned()),
    ]);

    let outcome = download_with(
        true,
        0,
        &|| {
            FetchResult::Data(UserSyncData {
                entries: entries.clone(),
                ..UserSyncData::default()
            })
        },
        &|_| Duration::ZERO,
        &|_| {},
        &paths,
        None,
    );

    let report = match &outcome {
        DownloadOutcome::ApplyFailed(report) => report,
        other => panic!("expected a partially failed apply, got {other:?}"),
    };
    assert_eq!(report.applied_count, 1);
    assert!(report.settings_written);
    assert!(!report.memory_written);
    assert_eq!(report.written, vec![paths.user_settings.clone()]);
    assert_eq!(report.write_errors.len(), 1);
    assert!(report.write_errors[0].contains(&blocked_parent.display().to_string()));
    assert!(!outcome.applied());

    // Successful entries stay committed; ApplyFailed does not roll them back.
    assert_eq!(
        fs::read(&paths.user_settings).unwrap(),
        settings_content.as_bytes()
    );
    assert!(fs::symlink_metadata(&paths.user_memory).is_err());
    assert_eq!(fs::read(&blocked_parent).unwrap(), b"blocker");
}

#[test]
fn unknown_remote_entries_remain_a_successful_noop() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let outcome = download_with(
        true,
        0,
        &|| {
            FetchResult::Data(UserSyncData {
                entries: BTreeMap::from([("future-key".to_owned(), "value".to_owned())]),
                ..UserSyncData::default()
            })
        },
        &|_| Duration::ZERO,
        &|_| {},
        &paths,
        None,
    );

    assert!(matches!(outcome, DownloadOutcome::Applied(ref report) if report.applied_count == 0));
    assert!(outcome.applied());
}

#[cfg(unix)]
fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(not(any(unix, windows)))]
fn create_file_symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "file symlinks are unsupported on this platform",
    ))
}

#[test]
fn remote_write_follows_a_chain_of_file_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths(dir.path());
    let target = dir.path().join("target.json");
    let second_link = dir.path().join("second-link.json");
    let first_link = dir.path().join("first-link.json");
    fs::write(&target, b"old").unwrap();

    // Symlink creation can be unavailable in restricted Windows environments.
    if create_file_symlink(Path::new("target.json"), &second_link).is_err() {
        return;
    }
    if create_file_symlink(Path::new("second-link.json"), &first_link).is_err() {
        return;
    }
    let paths = SyncPaths {
        user_settings: first_link.clone(),
        ..paths
    };

    let report = apply_remote_entries(&paths, &user_settings_entry("remote"), None);

    assert_eq!(report.applied_count, 1);
    assert!(report.write_errors.is_empty());
    assert!(
        fs::symlink_metadata(&first_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        fs::symlink_metadata(&second_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&target).unwrap(), b"remote");
}
