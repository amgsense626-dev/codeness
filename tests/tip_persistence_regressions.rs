use super::*;
use crate::{config_transaction, fs_atomic};
use std::{
    fs,
    path::Path,
    sync::{Arc, Barrier},
    thread,
};

fn transaction<T>(path: &Path, edit: impl FnOnce(&mut Value) -> Result<T>) -> Result<T> {
    config_transaction::update(
        path,
        |target| {
            Ok(
                config_transaction::read_object(target)?
                    .unwrap_or_else(|| json!({"numStartups":0})),
            )
        },
        edit,
        |target, config| {
            fs_atomic::write_atomic(target, &serde_json::to_vec(config)?, &Default::default())
        },
    )
}

#[test]
fn recording_changes_only_its_own_tip_and_never_the_clock() {
    let mut config = json!({"numStartups":99,"tipsHistory":{"other":42,"future-field":{"x":1}},"userID":"keep","primaryApiKey":{"protected":true}});
    let before = config.clone();
    record(&mut config, "shown", 12);
    assert_eq!(config["tipsHistory"]["shown"], 12);
    config["tipsHistory"]
        .as_object_mut()
        .unwrap()
        .remove("shown");
    assert_eq!(config, before);
}

#[test]
fn stale_session_cannot_rewind_a_newer_showing() {
    let mut config = json!({"numStartups":20,"tipsHistory":{"shown":19}});
    let before = config.clone();
    record(&mut config, "shown", 3);
    assert_eq!(config, before);
    record(&mut config, "shown", 19);
    assert_eq!(config, before);
    record(&mut config, "shown", 20);
    assert_eq!(config["tipsHistory"]["shown"], 20);
}

#[test]
fn absent_or_malformed_history_and_zero_session_are_handled() {
    for history in [Value::Null, json!(false), json!([]), json!("bad")] {
        let mut config = json!({"tipsHistory":history,"numStartups":7,"other":true});
        record(&mut config, "new-tip", 0);
        assert_eq!(config["tipsHistory"], json!({"new-tip":0}));
        assert_eq!(config["numStartups"], 7);
        assert_eq!(config["other"], true);
    }
    let mut config = json!({"numStartups":7});
    record(&mut config, "new-tip", 0);
    assert_eq!(config["tipsHistory"]["new-tip"], 0);
}

#[test]
fn advancing_saturates_without_losing_other_fields() {
    let mut config = json!({"numStartups":u64::MAX,"tipsHistory":{"a":5},"other":true});
    let before = config.clone();
    assert_eq!(advance(&mut config).unwrap(), u64::MAX);
    assert_eq!(config, before);
    config["numStartups"] = json!(4);
    assert_eq!(advance(&mut config).unwrap(), 5);
    assert_eq!(config["tipsHistory"], before["tipsHistory"]);
    assert_eq!(config["other"], true);
}

#[test]
fn invalid_counter_does_not_edit_the_document() {
    for invalid in [Value::Null, json!(-1), json!(1.5), json!("4"), json!(true)] {
        let mut config = json!({"numStartups":invalid,"other":true});
        let before = config.clone();
        assert!(advance(&mut config).is_err());
        assert_eq!(config, before);
    }
    assert!(advance(&mut json!({})).is_err());
}

#[test]
fn independent_session_caches_merge_without_losing_tips_or_startups() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    fs::write(
        &file,
        br#"{"numStartups":10,"userID":"keep","tipsHistory":{"old":1}}"#,
    )
    .unwrap();
    let first = transaction(&file, advance).unwrap();
    let second = transaction(&file, advance).unwrap();
    assert_eq!((first, second), (11, 12));
    transaction(&file, |config| {
        record(config, "shared", second);
        record(config, "second-only", second);
        Ok(())
    })
    .unwrap();
    transaction(&file, |config| {
        record(config, "shared", first);
        record(config, "first-only", first);
        Ok(())
    })
    .unwrap();
    let config = config_transaction::read_object(&file).unwrap().unwrap();
    assert_eq!(config["numStartups"], 12);
    assert_eq!(config["userID"], "keep");
    assert_eq!(
        config["tipsHistory"],
        json!({"old":1,"shared":12,"second-only":12,"first-only":11})
    );
}

#[test]
fn concurrent_sessions_increment_and_record_without_lost_updates() {
    let dir = tempfile::tempdir().unwrap();
    let file = Arc::new(dir.path().join("config.json"));
    let barrier = Arc::new(Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|index| {
            let file = file.clone();
            let barrier = barrier.clone();
            thread::spawn(move || {
                barrier.wait();
                for _ in 0..15 {
                    let session = transaction(&file, advance).unwrap();
                    transaction(&file, |config| {
                        record(config, &format!("tip-{index}"), session);
                        Ok(())
                    })
                    .unwrap();
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    let config = config_transaction::read_object(&file).unwrap().unwrap();
    assert_eq!(config["numStartups"], 60);
    assert_eq!(config["tipsHistory"].as_object().unwrap().len(), 4);
    for index in 0..4 {
        assert!(
            config["tipsHistory"][format!("tip-{index}")]
                .as_u64()
                .unwrap()
                >= 15
        );
    }
}

#[test]
fn malformed_configuration_is_not_replaced_by_a_counter_update() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    let original = b"{ damaged document";
    fs::write(&file, original).unwrap();
    assert!(transaction(&file, advance).is_err());
    assert_eq!(fs::read(&file).unwrap(), original);
}
