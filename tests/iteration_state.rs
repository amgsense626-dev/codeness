use codeness::iteration::{Phase, RunStore, Status};
use std::fs;
use tempfile::tempdir;

fn create(home: &std::path::Path, id: &str) -> anyhow::Result<RunStore> {
    RunStore::create(
        home,
        id,
        "list_1",
        vec!["task_1".into()],
        60_000,
        3,
        100,
        1_000,
        None,
    )
}

#[test]
fn create_round_trip_collision_and_safe_ids() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let store = create(dir.path(), "run_1")?;
    assert_eq!(store.read()?.phase, Phase::Scan);
    assert!(create(dir.path(), "run_1").is_err());
    assert!(RunStore::load(dir.path(), "../escape").is_err());
    Ok(())
}

#[test]
fn transitions_deadline_recovery_and_round_acceptance() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let store = create(dir.path(), "run")?;
    assert!(store.pause(999).is_err());
    assert_eq!(store.pause(1_001)?.status, Status::Paused);
    assert_eq!(store.resume(1_002)?.status, Status::Running);
    for now in 1_003..1_010 {
        store.advance_phase(now)?;
    }
    assert_eq!(store.read()?.phase, Phase::Report);
    assert_eq!(store.finish_round(1_010, true)?.current_round, 2);
    assert_eq!(store.read()?.phase, Phase::Scan);
    assert_eq!(store.recover(1_011)?.status, Status::NeedsReconciliation);
    assert_eq!(store.stop(1_012)?.status, Status::Stopped);
    assert!(store.stop(1_013).is_err());
    Ok(())
}

#[test]
fn token_exhaustion_and_clock_deadline_are_rejected_without_writes() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let store = RunStore::create(
        dir.path(),
        "budget",
        "list",
        vec!["task".into()],
        2,
        1,
        5,
        10,
        None,
    )?;
    store.record_usage(11, 5)?;
    let before = fs::read(dir.path().join("iteration/runs/budget/state.json"))?;
    assert!(store.resume(11).is_err());
    assert!(store.record_usage(12, 1).is_err());
    assert_eq!(
        fs::read(dir.path().join("iteration/runs/budget/state.json"))?,
        before
    );
    assert!(store.pause(12).is_err());
    Ok(())
}

#[test]
fn malformed_and_unknown_schema_are_preserved_and_fail_closed() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let store = create(dir.path(), "bad")?;
    let path = dir.path().join("iteration/runs/bad/state.json");
    let original = fs::read(&path)?;
    fs::write(&path, b"{broken")?;
    let malformed = fs::read(&path)?;
    assert!(store.read().is_err());
    assert!(store.pause(1_001).is_err());
    assert_eq!(fs::read(&path)?, malformed);
    fs::write(&path, original)?;
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    value["schema_version"] = serde_json::json!(99);
    let unknown = serde_json::to_vec(&value)?;
    fs::write(&path, &unknown)?;
    assert!(store.read().is_err());
    assert_eq!(fs::read(&path)?, unknown);
    Ok(())
}

#[test]
fn concurrent_usage_updates_are_not_lost() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let home = dir.path().to_path_buf();
    let store = create(&home, "parallel")?;
    let mut joins = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        joins.push(std::thread::spawn(move || {
            store.record_usage(1_001, 1).unwrap()
        }));
    }
    for join in joins {
        join.join().unwrap();
    }
    assert_eq!(store.read()?.consumed_tokens, 8);
    Ok(())
}

#[test]
fn completed_round_requires_report_and_explicit_acceptance() -> anyhow::Result<()> {
    let dir = tempdir()?;
    let store = RunStore::create(
        dir.path(),
        "done",
        "list",
        vec!["task".into()],
        60_000,
        1,
        10,
        1_000,
        None,
    )?;
    assert!(store.finish_round(1_001, true).is_err());
    for now in 1_001..1_008 {
        store.advance_phase(now)?;
    }
    let state = store.finish_round(1_008, false)?;
    assert_eq!(state.status, Status::Completed);
    assert!(store.finish_round(1_009, true).is_err());
    Ok(())
}
