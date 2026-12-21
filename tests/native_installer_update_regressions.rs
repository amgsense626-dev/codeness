use super::*;
use std::{cell::RefCell, fs};

#[test]
fn verified_install_replaces_missing_and_existing_destinations() {
    for existing in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.exe");
        let destination = dir.path().join("codeness.exe");
        fs::write(&source, b"new-binary").unwrap();
        if existing {
            fs::write(&destination, b"old-binary").unwrap();
        }
        let messages = RefCell::new(Vec::new());

        let copied = update_executable(&destination, &source, 42, &|message| {
            messages.borrow_mut().push(message.to_owned());
        });

        assert!(copied);
        assert_eq!(fs::read(&destination).unwrap(), b"new-binary");
        assert!(messages.borrow().is_empty());
        assert!(!PathBuf::from(format!("{}.old.42", destination.display())).exists());
    }
}

#[test]
fn failed_or_partial_copy_restores_the_previous_executable() {
    for partial in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.exe");
        let destination = dir.path().join("codeness.exe");
        let previous = PathBuf::from(format!("{}.old.42", destination.display()));
        fs::write(&source, b"new-binary").unwrap();
        fs::write(&previous, b"old-binary").unwrap();
        if partial {
            fs::write(&destination, b"part").unwrap();
        }
        let messages = RefCell::new(Vec::new());
        let copy_result = if partial {
            Ok(4)
        } else {
            Err(io::Error::new(
                io::ErrorKind::Other,
                "synthetic copy failure",
            ))
        };

        let copied = finish_executable_copy(
            &destination,
            &source,
            Some(&previous),
            copy_result,
            &|message| {
                messages.borrow_mut().push(message.to_owned());
            },
        );

        assert!(!copied);
        assert_eq!(fs::read(&destination).unwrap(), b"old-binary");
        assert!(!previous.exists());
        assert!(!messages.borrow().is_empty());
    }
}
