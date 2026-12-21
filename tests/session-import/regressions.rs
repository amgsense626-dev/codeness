use super::*;

use std::cell::Cell;
use std::io::Write;
use std::sync::{Arc, Barrier};

const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

fn entry(kind: &str, uuid: &str, parent: Option<&str>, text: &str) -> String {
    serde_json::json!({
        "type": kind,
        "uuid": uuid,
        "parentUuid": parent,
        "sessionId": SESSION_ID,
        "cwd": "E:/fixture",
        "message": {"role": kind, "content": text},
    })
    .to_string()
        + "\n"
}

fn initial_transcript() -> Vec<u8> {
    entry("user", "one", None, "first").into_bytes()
}

fn appended_transcript() -> Vec<u8> {
    let mut bytes = initial_transcript();
    bytes.extend_from_slice(entry("assistant", "two", Some("one"), "second").as_bytes());
    bytes
}

fn message_texts(session: &Session) -> Vec<&str> {
    session
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect()
}

fn assert_stable_repeated_import(
    test: &str,
    initial: Vec<u8>,
    final_bytes: Vec<u8>,
    expected_messages: &[&str],
    mutate: impl Fn(&Path),
) {
    let directory = tempfile::tempdir().expect("create fixture directory");
    let source = directory.path().join("legacy.jsonl");
    fs::write(&source, &initial).expect("write initial transcript");

    let reads = Cell::new(0);
    let first = import_with_reader(&source, Some(SESSION_ID), |path| {
        let transcript = read_transcript_for_resume(path)?;
        if reads.get() == 0 {
            mutate(path);
        }
        reads.set(reads.get() + 1);
        Ok(transcript)
    })
    .unwrap_or_else(|error| panic!("{test}: first import failed: {error:#}"));

    let native = directory.path().join("native.json");
    fs::write(
        &native,
        serde_json::to_vec(&first).expect("serialize first import"),
    )
    .expect("persist first import");
    let stored: Session = serde_json::from_slice(&fs::read(&native).expect("read native session"))
        .expect("deserialize native session");
    let repeated = import(&source, Some(SESSION_ID))
        .unwrap_or_else(|error| panic!("{test}: repeated import failed: {error:#}"));

    assert_eq!(stored.id, SESSION_ID, "{test}");
    assert_eq!(repeated.id, stored.id, "{test}");
    assert_eq!(
        stored.metadata.migration_source_digest, repeated.metadata.migration_source_digest,
        "{test}: a same-id repeat must see the same source identity"
    );
    assert_eq!(
        message_texts(&stored),
        expected_messages,
        "{test}: stored messages"
    );
    assert_eq!(
        message_texts(&repeated),
        expected_messages,
        "{test}: repeated messages"
    );
    assert_eq!(
        reads.get(),
        2,
        "{test}: the changed snapshot must be reparsed once"
    );
    assert_eq!(
        fs::read(&source).expect("read final source"),
        final_bytes,
        "{test}"
    );
}

#[test]
fn append_after_parse_cannot_poison_same_id_repeat() {
    assert_stable_repeated_import(
        "append",
        initial_transcript(),
        appended_transcript(),
        &["first", "second"],
        |path| {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(path)
                .expect("open append");
            file.write_all(entry("assistant", "two", Some("one"), "second").as_bytes())
                .expect("append transcript");
            file.sync_all().expect("flush append");
        },
    );
}

#[test]
fn replacement_after_parse_cannot_poison_same_id_repeat() {
    let replacement = entry("user", "replacement", None, "replacement text").into_bytes();
    assert_stable_repeated_import(
        "replacement",
        initial_transcript(),
        replacement.clone(),
        &["replacement text"],
        |path| {
            let directory = path.parent().expect("source parent");
            let mut file = tempfile::NamedTempFile::new_in(directory).expect("replacement temp");
            file.write_all(&replacement).expect("write replacement");
            file.persist(path).expect("replace source");
        },
    );
}

#[test]
fn same_length_rewrite_after_parse_cannot_poison_same_id_repeat() {
    let initial = entry("user", "one", None, "alpha").into_bytes();
    let rewritten = entry("user", "one", None, "bravo").into_bytes();
    assert_eq!(
        initial.len(),
        rewritten.len(),
        "fixture must rewrite equal-length bytes"
    );
    assert_stable_repeated_import(
        "same-length rewrite",
        initial,
        rewritten.clone(),
        &["bravo"],
        |path| fs::write(path, &rewritten).expect("rewrite source"),
    );
}

const MIRROR_PREFIX: &[u8] = b"prefix-alpha";
const MIRROR_REPLACEMENT: &[u8] = b"prefix-omega";

fn rich_turn(role: &str, text: String) -> RichMessage {
    RichMessage {
        role: role.to_owned(),
        content: vec![ContentBlock::Text(text)],
        is_meta: None,
    }
}

fn mirror_session(assistant_text: String) -> Session {
    let mut session = Session::new(None);
    session.id = "22222222-2222-4222-8222-222222222222".to_owned();
    session.metadata.cwd = Some("E:/fixture".to_owned());
    session.rich_history = vec![
        rich_turn("user", String::from_utf8(MIRROR_PREFIX.to_vec()).unwrap()),
        rich_turn("assistant", assistant_text),
        rich_turn("user", "tail question".to_owned()),
    ];
    session
}

fn apply_mirror_bookkeeping(session: &mut Session, outcome: &LegacyMirrorWrite) {
    session.metadata.legacy_mirror_lines = Some(outcome.line_count);
    session.metadata.legacy_mirror_last_uuid = outcome.last_uuid.clone();
    session.metadata.legacy_mirror_source_messages = Some(outcome.source_messages);
    session.metadata.legacy_mirror_sha256 = Some(outcome.content_sha256.clone());
}

fn initial_mirror(session: &mut Session) -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().expect("create mirror fixture");
    let outcome = write_legacy_transcript_with_outcome(directory.path(), session)
        .expect("write initial mirror");
    assert!(!outcome.appended);
    apply_mirror_bookkeeping(session, &outcome);
    let path = outcome.path.clone();
    (directory, path)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
        .expect("fixture contains needle")
}

fn assert_prefix_edit_rewrites(assistant_text: String, edit: impl FnOnce(&mut Vec<u8>)) {
    let mut session = mirror_session(assistant_text);
    let (directory, path) = initial_mirror(&mut session);
    let original = fs::read(&path).expect("read initial mirror");
    let prompt_offset = find_bytes(&original, b"{\"type\":\"last-prompt\"");
    let prompt_suffix = original[prompt_offset..].to_vec();
    let original_newlines = original.iter().filter(|&&byte| byte == b'\n').count();
    let mut edited = original.clone();
    edit(&mut edited);
    assert_ne!(edited, original);
    assert_eq!(
        edited.iter().filter(|&&byte| byte == b'\n').count(),
        original_newlines,
        "the edit must preserve the line count"
    );
    assert!(
        edited.ends_with(&prompt_suffix),
        "the edit must preserve the matching tail"
    );
    fs::write(&path, edited).expect("apply external prefix edit");
    session
        .rich_history
        .push(rich_turn("assistant", "new-turn".to_owned()));

    let outcome = write_legacy_transcript_with_outcome(directory.path(), &session)
        .expect("rewrite externally edited mirror");
    assert_eq!(outcome.path, path);
    assert!(
        !outcome.appended,
        "an externally edited prefix must not take the incremental path"
    );
    let repaired = fs::read(&path).expect("read repaired mirror");
    let first_line = repaired.split(|&byte| byte == b'\n').next().unwrap();
    assert!(
        first_line
            .windows(MIRROR_PREFIX.len())
            .any(|window| window == MIRROR_PREFIX)
    );
    assert!(
        repaired
            .windows(b"new-turn".len())
            .any(|window| window == b"new-turn")
    );
}

#[test]
fn mirror_same_length_prefix_edit_forces_full_rewrite() {
    assert_prefix_edit_rewrites("assistant response".to_owned(), |bytes| {
        let offset = find_bytes(bytes, MIRROR_PREFIX);
        bytes[offset..offset + MIRROR_PREFIX.len()].copy_from_slice(MIRROR_REPLACEMENT);
    });
}

#[test]
fn mirror_prefix_deletion_forces_full_rewrite() {
    assert_prefix_edit_rewrites("assistant response".to_owned(), |bytes| {
        let offset = find_bytes(bytes, MIRROR_PREFIX);
        bytes.remove(offset + MIRROR_PREFIX.len() - 1);
    });
}

#[test]
fn mirror_prefix_insertion_forces_full_rewrite() {
    assert_prefix_edit_rewrites("assistant response".to_owned(), |bytes| {
        let offset = find_bytes(bytes, MIRROR_PREFIX);
        bytes.insert(offset + MIRROR_PREFIX.len() - 1, b'X');
    });
}

#[test]
fn mirror_large_prefix_edit_forces_full_rewrite() {
    assert_prefix_edit_rewrites("z".repeat(1024 * 1024 + 1), |bytes| {
        assert!(bytes.len() > 1024 * 1024);
        let offset = find_bytes(bytes, MIRROR_PREFIX);
        bytes[offset..offset + MIRROR_PREFIX.len()].copy_from_slice(MIRROR_REPLACEMENT);
    });
}

#[test]
fn mirror_unchanged_prefix_still_appends_incrementally() {
    let mut session = mirror_session("assistant response".to_owned());
    let (directory, path) = initial_mirror(&mut session);
    let before = fs::read(&path).expect("read initial mirror");
    let prompt_offset = find_bytes(&before, b"{\"type\":\"last-prompt\"");
    session
        .rich_history
        .push(rich_turn("assistant", "new-turn".to_owned()));

    let outcome = write_legacy_transcript_with_outcome(directory.path(), &session)
        .expect("append to unchanged mirror");
    assert_eq!(outcome.path, path);
    assert!(outcome.appended);
    let after = fs::read(&path).expect("read appended mirror");
    assert!(after.starts_with(&before[..prompt_offset]));
    assert!(after.len() > before.len());

    apply_mirror_bookkeeping(&mut session, &outcome);
    session
        .rich_history
        .push(rich_turn("user", "another-turn".to_owned()));
    let second = write_legacy_transcript_with_outcome(directory.path(), &session)
        .expect("append after refreshing bookkeeping");
    assert_eq!(second.path, path);
    assert!(second.appended);
}

#[test]
fn mirror_missing_digest_rewrites_once_before_appending() {
    let mut session = mirror_session("assistant response".to_owned());
    let (directory, path) = initial_mirror(&mut session);
    session.metadata.legacy_mirror_sha256 = None;
    session
        .rich_history
        .push(rich_turn("assistant", "new-turn".to_owned()));

    let rebuilt = write_legacy_transcript_with_outcome(directory.path(), &session)
        .expect("rebuild mirror with legacy bookkeeping");
    assert_eq!(rebuilt.path, path);
    assert!(!rebuilt.appended);
    apply_mirror_bookkeeping(&mut session, &rebuilt);
    session
        .rich_history
        .push(rich_turn("user", "another-turn".to_owned()));
    let appended = write_legacy_transcript_with_outcome(directory.path(), &session)
        .expect("append after digest upgrade");
    assert_eq!(appended.path, path);
    assert!(appended.appended);
}

#[test]
fn mirror_lock_times_out_without_writing_and_cleans_up_after_release() {
    let mut session = mirror_session("assistant response".to_owned());
    let (directory, path) = initial_mirror(&mut session);
    let before = fs::read(&path).expect("read initial mirror");
    session
        .rich_history
        .push(rich_turn("assistant", "blocked-turn".to_owned()));
    let lock_path = legacy_mirror_lock_path(&path);
    let held =
        SessionFileLock::acquire_lock_file(lock_path.clone(), &path).expect("hold the mirror lock");

    let started = std::time::Instant::now();
    let error = write_legacy_transcript_with_outcome(directory.path(), &session)
        .expect_err("a live mirror lock must time out");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(2),
        "the lock budget must be a real wait, not an immediate failure"
    );
    assert!(
        format!("{error:#}").contains("locked by another writer"),
        "unexpected timeout error: {error:#}"
    );
    assert_eq!(fs::read(&path).expect("read blocked mirror"), before);

    drop(held);
    assert!(
        !lock_path.exists(),
        "releasing the holder must remove its lock"
    );
    let outcome = write_legacy_transcript_with_outcome(directory.path(), &session)
        .expect("write immediately after the holder releases");
    assert_eq!(outcome.path, path);
    assert!(outcome.appended);
    assert!(
        !lock_path.exists(),
        "the successful writer must clean up its lock"
    );
}

#[test]
fn mirror_legacy_directory_lock_is_refused_without_touching_mirror() {
    let mut session = mirror_session("assistant response".to_owned());
    let (directory, path) = initial_mirror(&mut session);
    let before = fs::read(&path).expect("read initial mirror");
    session
        .rich_history
        .push(rich_turn("assistant", "blocked-turn".to_owned()));
    let lock_path = legacy_mirror_lock_path(&path);
    fs::create_dir(&lock_path).expect("create legacy directory lock");

    let error = write_legacy_transcript_with_outcome(directory.path(), &session)
        .expect_err("a legacy directory lock must be respected");
    assert!(
        format!("{error:#}").contains("legacy directory lock"),
        "unexpected directory-lock error: {error:#}"
    );
    assert!(lock_path.is_dir(), "the foreign lock must not be removed");
    assert_eq!(fs::read(&path).expect("read blocked mirror"), before);

    fs::remove_dir(&lock_path).expect("release legacy directory lock");
    let outcome = write_legacy_transcript_with_outcome(directory.path(), &session)
        .expect("write after the foreign lock is released");
    assert_eq!(outcome.path, path);
    assert!(outcome.appended);
    assert!(!lock_path.exists());
}

#[test]
fn concurrent_native_roots_cannot_interleave_mirror_appends() {
    for round in 0..16 {
        let fixture = tempfile::tempdir().expect("create concurrent mirror fixture");
        let home = fixture.path().join("legacy-home");
        let mut original = mirror_session("z".repeat(1024 * 1024));
        let initial = write_legacy_transcript_with_outcome(&home, &original)
            .expect("write shared initial mirror");
        apply_mirror_bookkeeping(&mut original, &initial);
        let mirror = initial.path.clone();
        let native_roots = [
            fixture.path().join("native-a"),
            fixture.path().join("native-b"),
        ];
        for root in &native_roots {
            fs::create_dir_all(root).expect("create native root");
            fs::write(
                root.join(format!("{}.json", original.id)),
                serde_json::to_vec(&original).expect("serialize native session"),
            )
            .expect("persist native session");
        }

        let barrier = Arc::new(Barrier::new(native_roots.len()));
        let workers: Vec<_> = native_roots
            .iter()
            .enumerate()
            .map(|(index, root)| {
                let root = root.clone();
                let home = home.clone();
                let barrier = Arc::clone(&barrier);
                let session_id = original.id.clone();
                thread::spawn(move || {
                    let native = root.join(format!("{}.json", session_id));
                    let mut session: Session =
                        serde_json::from_slice(&fs::read(native).expect("read native session"))
                            .expect("deserialize native session");
                    session
                        .rich_history
                        .push(rich_turn("assistant", format!("concurrent-writer-{index}")));
                    barrier.wait();
                    write_legacy_transcript_with_outcome(&home, &session)
                        .expect("concurrent mirror write")
                })
            })
            .collect();
        let outcomes: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().expect("join mirror writer"))
            .collect();

        assert_eq!(
            outcomes.iter().filter(|outcome| outcome.appended).count(),
            1,
            "round {round}: only the first writer may retain the old mirror prefix; outcomes: {outcomes:?}"
        );
        let transcript = read_transcript(&mirror).expect("read final mirror");
        assert!(
            transcript.quarantine.is_empty(),
            "round {round}: concurrent writes left malformed records: {:?}",
            transcript.quarantine
        );
        assert_eq!(
            transcript
                .entries
                .iter()
                .filter(|entry| entry.kind.is_transcript_message())
                .count(),
            4,
            "round {round}: the final mirror must contain one complete generation"
        );
        let contents = fs::read_to_string(&mirror).expect("read final mirror text");
        assert_eq!(
            contents.matches("concurrent-writer-").count(),
            1,
            "round {round}: writers from separate native roots produced a mixed mirror"
        );
        let lock = PathBuf::from(format!("{}.lock", mirror.as_os_str().to_string_lossy()));
        assert!(
            !lock.exists(),
            "round {round}: mirror lock was not cleaned up: {}",
            lock.display()
        );
    }
}

#[cfg(windows)]
#[test]
fn damaged_mirror_failure_preserves_the_original_file() {
    let mut session = mirror_session("assistant response".to_owned());
    let (directory, path) = initial_mirror(&mut session);
    let mut damaged = fs::read(&path).expect("read initial mirror");
    let offset = find_bytes(&damaged, MIRROR_PREFIX);
    damaged[offset] = 0xff;
    fs::write(&path, &damaged).expect("damage mirror prefix");
    let mut permissions = fs::metadata(&path).expect("mirror metadata").permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&path, permissions).expect("make mirror read-only");
    session
        .rich_history
        .push(rich_turn("assistant", "new-turn".to_owned()));

    let result = write_legacy_transcript_with_outcome(directory.path(), &session);
    assert!(result.is_err(), "an unreplaceable damaged mirror must fail");
    assert_eq!(fs::read(&path).expect("read preserved mirror"), damaged);
    assert!(
        !legacy_mirror_lock_path(&path).exists(),
        "a failed mirror write must release its lock"
    );

    let mut permissions = fs::metadata(&path).expect("mirror metadata").permissions();
    permissions.set_readonly(false);
    fs::set_permissions(&path, permissions).expect("restore mirror permissions");
}

fn queue_audit_operation(content: &str) -> QueueOperation {
    QueueOperation {
        operation: crate::command_queue::QueueOperationKind::Enqueue,
        content: Some(content.to_owned()),
    }
}

#[test]
fn queue_audit_newline_repair_respects_the_active_file_byte_cap() {
    let fixture = tempfile::tempdir().expect("create queue audit fixture");
    let path = fixture.path().join("queue-audit.jsonl");
    let session_id = "33333333-3333-4333-8333-333333333333";
    let operation = queue_audit_operation("synthetic-exact-fit");

    let sink = QueueAuditFileSink::start(path.clone(), session_id.to_owned());
    sink.record(vec![operation.clone()]);
    let initial = sink.flush();
    assert_eq!(initial.persisted, 1);
    assert_eq!(initial.dropped, 0);
    assert_eq!(initial.failed, 0);
    let line_bytes = fs::metadata(&path).expect("measure one audit line").len();
    drop(sink);

    fs::write(
        &path,
        vec![b'x'; (QUEUE_AUDIT_MAX_BYTES - line_bytes) as usize],
    )
    .expect("seed an unterminated exact-fit audit file");
    let sink = QueueAuditFileSink::start(path.clone(), session_id.to_owned());
    sink.record(vec![operation]);
    let appended = sink.flush();
    assert_eq!(appended.persisted, 1);
    assert_eq!(appended.dropped, 0);
    assert_eq!(appended.failed, 0);

    let actual_bytes = fs::metadata(&path)
        .expect("measure appended audit file")
        .len();
    assert!(
        actual_bytes <= QUEUE_AUDIT_MAX_BYTES,
        "newline repair exceeded the active-file cap: {actual_bytes} > {QUEUE_AUDIT_MAX_BYTES}"
    );
    let contents = fs::read_to_string(&path).expect("read appended audit file");
    let records: Vec<Value> = contents
        .lines()
        .map(|line| serde_json::from_str(line).expect("active audit line must be complete JSON"))
        .collect();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["content"], "synthetic-exact-fit");
}

#[test]
fn queue_audit_worker_exposes_write_failure_and_recovers() {
    let fixture = tempfile::tempdir().expect("create queue audit failure fixture");
    let path = fixture.path().join("blocked-queue-audit.jsonl");
    fs::create_dir(&path).expect("make the audit destination unwritable as a file");
    let sink = QueueAuditFileSink::start(
        path.clone(),
        "44444444-4444-4444-8444-444444444444".to_owned(),
    );

    sink.record(vec![queue_audit_operation("synthetic-write-failure")]);
    let failed = sink.flush();
    assert_eq!(failed.persisted, 0);
    assert!(
        failed.failed > 0,
        "the worker hid its real file-write error"
    );

    fs::remove_dir(&path).expect("remove the blocking directory");
    sink.record(vec![queue_audit_operation("synthetic-recovery")]);
    let recovered = sink.flush();
    assert_eq!(recovered.persisted, 1);
    assert_eq!(recovered.failed, failed.failed);
    let contents = fs::read_to_string(&path).expect("read recovered audit file");
    let record: Value = serde_json::from_str(contents.trim_end()).expect("recovered audit JSON");
    assert_eq!(record["content"], "synthetic-recovery");
}
