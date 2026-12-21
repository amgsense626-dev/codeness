use super::*;
use std::{cell::RefCell, io};

#[test]
fn rejected_precommit_keeps_the_original_and_removes_the_temp() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let original = br#"{"keep":"original"}"#;
    fs::write(&path, original).unwrap();
    let error = write_atomic(
        &path,
        b"replacement",
        &WriteOptions {
            acl: Some(&|_| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "synthetic ACL refusal",
                ))
            }),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("synthetic ACL refusal"));
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn temporary_names_are_unique_and_do_not_reuse_a_fixed_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let fixed = dir.path().join("config.json.tmp");
    fs::write(&fixed, b"another writer's staging file").unwrap();
    let seen = RefCell::new(Vec::new());
    let inspect = |temporary: &Path| {
        assert_eq!(
            temporary.parent().unwrap(),
            persist_destination(&path).unwrap().parent().unwrap()
        );
        assert_ne!(temporary.file_name(), fixed.file_name());
        seen.borrow_mut().push(temporary.to_path_buf());
        Ok(())
    };
    for data in [b"first".as_slice(), b"second".as_slice()] {
        write_atomic(
            &path,
            data,
            &WriteOptions {
                acl: Some(&inspect),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let paths = seen.borrow();
    assert_ne!(paths[0], paths[1]);
    assert!(paths.iter().all(|p| !p.exists()));
    assert_eq!(fs::read(&path).unwrap(), b"second");
    assert_eq!(fs::read(&fixed).unwrap(), b"another writer's staging file");
}

#[cfg(windows)]
#[test]
fn failed_replace_of_read_only_destination_never_deletes_original() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let original = br#"{"keep":"read-only original"}"#;
    fs::write(&path, original).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&path, permissions).unwrap();
    let result = write_atomic(&path, b"replacement", &Default::default());
    let contents = fs::read(&path).unwrap();
    // Restore permissions even if an assertion below fails.
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(false);
    fs::set_permissions(&path, permissions).unwrap();
    assert!(
        result.is_err(),
        "a read-only destination must refuse replacement"
    );
    assert_eq!(contents, original);
}
