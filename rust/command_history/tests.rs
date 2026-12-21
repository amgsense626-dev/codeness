use super::{CommandHistory, database::Database};
use rusqlite::Connection;
use std::{path::Path, sync::Barrier, thread};
use tempfile::tempdir;

// Frozen v1 DDL and cache values: cargo counts NULL as a failure and averages to 13.
// A split commit left /help without stats, and a stale stats row has no history.
fn v1_fixture(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE schema_info (version INTEGER PRIMARY KEY);
         INSERT INTO schema_info VALUES (1);
         CREATE TABLE commands (
             id INTEGER PRIMARY KEY AUTOINCREMENT, command TEXT NOT NULL, timestamp INTEGER NOT NULL,
             duration_ms INTEGER, exit_code INTEGER, output_preview TEXT, cwd TEXT, session_id TEXT
         );
         CREATE INDEX idx_timestamp ON commands(timestamp);
         CREATE INDEX idx_command ON commands(command);
         CREATE INDEX idx_session ON commands(session_id);
         CREATE TABLE command_stats (
             command_hash TEXT PRIMARY KEY, command_pattern TEXT NOT NULL, total_runs INTEGER DEFAULT 0,
             success_runs INTEGER DEFAULT 0, failed_runs INTEGER DEFAULT 0, avg_duration_ms INTEGER,
             last_run INTEGER, first_run INTEGER
         );
         CREATE INDEX idx_total_runs ON command_stats(total_runs DESC);
         CREATE INDEX idx_last_run ON command_stats(last_run DESC);
         INSERT INTO commands VALUES
             (41, '  cargo build', 300, 10, 0, 'preview', '/cwd', 'session'),
             (54, 'cargo test', 100, NULL, NULL, NULL, NULL, NULL),
             (61, 'cargo check', 200, 21, -1, NULL, NULL, NULL),
             (72, '/help', 400, NULL, NULL, NULL, NULL, NULL);
         INSERT INTO command_stats VALUES
             ('3322532d8589f95c912a7c956aecd5b0d8847263b9021438c72a126041f612e8', 'cargo', 3, 1, 2, 13, 200, 300),
             ('a03f2386ae06b21109577020844df367857b72c2fcce384c1896fed98a89c82b', 'stale', 8, 0, 8, 555, 400, 100);",
    ).unwrap();
    conn
}

fn integer(conn: &Connection, sql: &str) -> i64 {
    conn.query_one(sql, [], |row| row.get(0)).unwrap()
}

fn assert_counts(db: &Database, pattern: &str, expected: (i64, i64, i64, Option<i64>)) {
    let stats = db.get_command_stats(pattern).unwrap().unwrap();
    assert_eq!(
        (
            stats.total_runs,
            stats.success_runs,
            stats.failed_runs,
            stats.avg_duration_ms
        ),
        expected
    );
}

#[test]
fn record_counts_only_observed_outcomes_and_durations() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.db");
    let history = CommandHistory::open(&path).unwrap();
    let id = history
        .record(
            "/run first",
            None,
            None,
            Some("preview".into()),
            None,
            Some("s1".into()),
        )
        .unwrap();
    let db = Database::open(&path).unwrap();
    let first = db.get_recent(1).unwrap().pop().unwrap();
    assert_eq!(
        (first.id, first.duration_ms, first.exit_code),
        (id, None, None)
    );
    assert_eq!(first.output_preview.as_deref(), Some("preview"));
    assert_eq!(first.session_id.as_deref(), Some("s1"));
    assert_counts(&db, "/run", (1, 0, 0, None));
    assert_eq!(
        db.get_command_stats("/run")
            .unwrap()
            .unwrap()
            .success_rate(),
        0.0
    );
    for (duration, code) in [
        (Some(0), Some(0)),
        (Some(1), Some(-1)),
        (None, None),
        (Some(2), None),
    ] {
        history
            .record("/run next", duration, code, None, None, None)
            .unwrap();
    }
    assert_counts(&db, "/run", (5, 1, 1, Some(1)));
    assert_eq!(db.get_top_commands(1).unwrap()[0].success_rate(), 50.0);
}

#[test]
fn v1_rebuild_preserves_history_and_continues_the_exact_average() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.db");
    let raw = v1_fixture(&path);
    let db = Database::open(&path).unwrap();
    assert_eq!(integer(&raw, "SELECT version FROM schema_info"), 2);
    let rows = db.get_all_commands().unwrap();
    assert_eq!(
        rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [54, 61, 41, 72]
    );
    let preserved = &rows[2];
    assert_eq!(preserved.command, "  cargo build");
    assert_eq!(preserved.timestamp, 300);
    assert_eq!(
        (preserved.duration_ms, preserved.exit_code),
        (Some(10), Some(0))
    );
    assert_eq!(preserved.output_preview.as_deref(), Some("preview"));
    assert_eq!(preserved.cwd.as_deref(), Some("/cwd"));
    assert_eq!(preserved.session_id.as_deref(), Some("session"));
    assert_counts(&db, "cargo", (3, 1, 1, Some(15)));
    assert_counts(&db, "/help", (1, 0, 0, None));
    assert_eq!(db.get_top_commands(10).unwrap().len(), 2);
    let stats = db.get_command_stats("cargo").unwrap().unwrap();
    assert_eq!((stats.first_run, stats.last_run), (100, 300));

    raw.execute_batch("CREATE TRIGGER reject_rebuild BEFORE DELETE ON command_stats BEGIN SELECT RAISE(FAIL, 'unexpected v2 rebuild'); END;").unwrap();
    let history = CommandHistory::open(&path).unwrap();
    assert_eq!(
        history
            .record("cargo run", Some(2), Some(0), None, None, None)
            .unwrap(),
        73
    );
    assert_counts(
        &Database::open(&path).unwrap(),
        "cargo",
        (4, 2, 1, Some(11)),
    );
}

#[test]
fn failed_record_and_clear_roll_back_both_tables() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.db");
    let history = CommandHistory::open(&path).unwrap();
    let mut observer = Database::open(&path).unwrap();
    let conn = Connection::open(&path).unwrap();
    history
        .record("cargo build", None, None, None, None, None)
        .unwrap();
    let original = observer.get_all_commands().unwrap();
    let stats = observer.get_top_commands(10).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_update BEFORE UPDATE ON command_stats BEGIN SELECT RAISE(FAIL, 'reject stats'); END;
         CREATE TRIGGER reject_delete BEFORE DELETE ON command_stats BEGIN SELECT RAISE(FAIL, 'reject clear'); END;",
    ).unwrap();
    assert!(
        history
            .record("cargo test", Some(1), Some(0), None, None, None)
            .unwrap_err()
            .to_string()
            .contains("reject stats")
    );
    assert_eq!(observer.get_all_commands().unwrap(), original);
    assert_eq!(observer.get_top_commands(10).unwrap(), stats);
    assert!(
        observer
            .clear_all()
            .unwrap_err()
            .to_string()
            .contains("reject clear")
    );
    assert_eq!(observer.get_all_commands().unwrap(), original);
    assert_eq!(observer.get_top_commands(10).unwrap(), stats);

    conn.execute_batch("DROP TRIGGER reject_update; DROP TRIGGER reject_delete;")
        .unwrap();
    history
        .record("cargo test", Some(3), Some(0), None, None, None)
        .unwrap();
    assert_counts(&observer, "cargo", (2, 1, 0, Some(3)));
    observer.clear_all().unwrap();
    assert_eq!(observer.count_commands().unwrap(), 0);
    assert!(observer.get_top_commands(1).unwrap().is_empty());
}

#[test]
fn failed_migration_leaves_v1_usable_and_retryable() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.db");
    let conn = v1_fixture(&path);
    conn.execute_batch("CREATE TRIGGER reject_version BEFORE UPDATE ON schema_info BEGIN SELECT RAISE(ABORT, 'reject version'); END;").unwrap();
    assert!(
        Database::open(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("reject version")
    );
    for (sql, expected) in [
        ("SELECT version FROM schema_info", 1),
        ("SELECT COUNT(*) FROM pragma_table_info('command_stats')", 8),
        (
            "SELECT avg_duration_ms FROM command_stats WHERE command_pattern = 'cargo'",
            13,
        ),
        (
            "SELECT total_runs FROM command_stats WHERE command_pattern = 'stale'",
            8,
        ),
        ("SELECT COUNT(*) FROM commands", 4),
    ] {
        assert_eq!(integer(&conn, sql), expected, "{sql}");
    }
    conn.execute_batch("DROP TRIGGER reject_version").unwrap();
    assert_counts(
        &Database::open(&path).unwrap(),
        "cargo",
        (3, 1, 1, Some(15)),
    );
}

#[test]
fn failed_initialization_does_not_publish_partial_schema() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE schema_info (version INTEGER PRIMARY KEY);
        CREATE TRIGGER reject_version BEFORE INSERT ON schema_info BEGIN SELECT RAISE(ABORT, 'reject init'); END;").unwrap();
    assert!(
        Database::open(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("reject init")
    );
    assert_eq!(integer(&conn, "SELECT COUNT(*) FROM schema_info"), 0);
    assert_eq!(
        integer(
            &conn,
            "SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('commands', 'command_stats')"
        ),
        0
    );
    conn.execute_batch("DROP TRIGGER reject_version").unwrap();
    assert_eq!(Database::open(&path).unwrap().count_commands().unwrap(), 0);
}

#[test]
fn unversioned_partial_v1_preserves_commands() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.db");
    let conn = v1_fixture(&path);
    conn.execute_batch(
        "DELETE FROM schema_info; DROP TABLE command_stats; DROP INDEX idx_session;",
    )
    .unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.count_commands().unwrap(), 4);
    assert_counts(&db, "cargo", (3, 1, 1, Some(15)));
}

#[test]
fn unsupported_version_does_not_rewrite_the_database() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.db");
    let conn = v1_fixture(&path);
    conn.execute("UPDATE schema_info SET version = 99", [])
        .unwrap();
    assert!(
        Database::open(&path)
            .err()
            .unwrap()
            .to_string()
            .contains("99")
    );
    assert_eq!(integer(&conn, "SELECT version FROM schema_info"), 99);
    assert_eq!(integer(&conn, "SELECT COUNT(*) FROM command_stats"), 2);
    assert_eq!(
        integer(
            &conn,
            "SELECT avg_duration_ms FROM command_stats WHERE command_pattern = 'cargo'"
        ),
        13
    );
}

#[test]
fn independent_connections_initialize_and_record_without_lost_updates() {
    let dir = tempdir().unwrap();
    for legacy in [false, true] {
        let path = dir.path().join(if legacy { "v1.db" } else { "new.db" });
        if legacy {
            drop(v1_fixture(&path));
        }
        let phase = Barrier::new(4);
        thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    phase.wait();
                    let history = CommandHistory::open(&path);
                    phase.wait();
                    let history = history.unwrap();
                    for (duration, code) in [(None, None), (Some(2), Some(0)), (Some(8), Some(1))] {
                        history
                            .record("git status", duration, code, None, None, None)
                            .unwrap();
                    }
                });
            }
        });
        let db = Database::open(&path).unwrap();
        assert_eq!(db.count_commands().unwrap(), if legacy { 16 } else { 12 });
        assert_counts(&db, "git", (12, 4, 4, Some(5)));
        if legacy {
            assert_counts(&db, "cargo", (3, 1, 1, Some(15)));
        }
    }
}

#[test]
fn bounded_observation_sequences_match_the_exact_statistics_model() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.db");
    let history = CommandHistory::open(&path).unwrap();
    let observer = Database::open(&path).unwrap();
    let observations = [
        (None, None),
        (None, Some(0)),
        (Some(0), Some(-1)),
        (Some(1), None),
        (Some(2), Some(0)),
        (Some(3), Some(7)),
    ];
    let mut expected_stats = Vec::new();

    for case in 0..observations.len().pow(3) {
        let pattern = format!("/property-{case:03}");
        let mut remaining = case;
        let mut successes = 0;
        let mut failures = 0;
        let mut duration_sum = 0;
        let mut timed_runs = 0;
        let mut average = None;

        for step in 0..3 {
            let (duration, exit_code) = observations[remaining % observations.len()];
            remaining /= observations.len();
            history
                .record(
                    format!("  {pattern} event-{step}"),
                    duration,
                    exit_code,
                    None,
                    None,
                    None,
                )
                .unwrap();
            successes += i64::from(exit_code == Some(0));
            failures += i64::from(exit_code.is_some_and(|code| code != 0));
            if let Some(duration) = duration {
                duration_sum += duration;
                timed_runs += 1;
                average = Some(duration_sum / timed_runs);
            }
            assert_counts(
                &observer,
                &pattern,
                (step + 1, successes, failures, average),
            );
        }
        expected_stats.push((pattern, (3, successes, failures, average)));
    }

    drop(history);
    let reopened = Database::open(&path).unwrap();
    assert_eq!(reopened.count_commands().unwrap(), 648);
    for (pattern, expected) in expected_stats {
        assert_counts(&reopened, &pattern, expected);
        let rows = reopened.search_commands(&pattern, 10).unwrap();
        assert_eq!(rows.len(), 3, "{pattern}");
        assert!(
            rows.windows(2)
                .all(|rows| rows[0].timestamp >= rows[1].timestamp)
        );
    }
}

#[test]
fn duration_sum_overflow_rolls_back_and_allows_a_valid_retry() {
    let dir = tempdir().unwrap();
    for (name, first, overflow, retry) in
        [("positive", i64::MAX, 1, -1), ("negative", i64::MIN, -1, 1)]
    {
        let path = dir.path().join(format!("{name}.db"));
        let history = CommandHistory::open(&path).unwrap();
        let observer = Database::open(&path).unwrap();
        history
            .record("/overflow first", Some(first), Some(0), None, None, None)
            .unwrap();
        let original_rows = observer.get_all_commands().unwrap();
        let original_stats = observer.get_top_commands(10).unwrap();

        assert!(
            history
                .record(
                    "/overflow rejected",
                    Some(overflow),
                    Some(1),
                    None,
                    None,
                    None
                )
                .is_err()
        );
        assert_eq!(observer.get_all_commands().unwrap(), original_rows);
        assert_eq!(observer.get_top_commands(10).unwrap(), original_stats);

        history
            .record("/overflow retry", Some(retry), Some(1), None, None, None)
            .unwrap();
        let reopened = Database::open(&path).unwrap();
        assert_eq!(reopened.count_commands().unwrap(), 2);
        assert_counts(&reopened, "/overflow", (2, 1, 1, Some((first + retry) / 2)));
    }
}
