//! SQLite database layer for command history storage.

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::statistics::CommandStats;

const SCHEMA_VERSION: i32 = 2;

/// A single command entry in the history.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CommandEntry {
    pub id: i64,
    pub command: String,
    pub timestamp: i64,
    pub duration_ms: Option<i64>,
    pub exit_code: Option<i32>,
    pub output_preview: Option<String>,
    pub cwd: Option<String>,
    pub session_id: Option<String>,
}

/// Command data for recording (without ID/timestamp).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CommandRecord {
    pub command: String,
    pub duration_ms: Option<i64>,
    pub exit_code: Option<i32>,
    pub output_preview: Option<String>,
    pub cwd: Option<String>,
    pub session_id: Option<String>,
}

/// SQLite database connection and operations.
pub struct Database {
    conn: Connection,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Database {
    /// Open or create database at the given path.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path.as_ref()).with_context(|| {
            format!(
                "Failed to open command history database at {}",
                path.as_ref().display()
            )
        })?;
        // Concurrent CLI processes write this file. SQLite's default busy
        // timeout is zero, so a writer that merely overlaps another commit
        // surfaces SQLITE_BUSY as a failed history write instead of waiting.
        conn.busy_timeout(Duration::from_secs(5))
            .context("Failed to configure command history busy timeout")?;

        let mut db = Self { conn };
        db.initialize()?;
        Ok(db)
    }

    fn schema_version(conn: &Connection) -> rusqlite::Result<Option<i32>> {
        conn.query_one("SELECT version FROM schema_info", [], |row| row.get(0))
            .optional()
    }

    fn initialize(&mut self) -> Result<()> {
        // An existing writer can coexist with readers. Requiring its lock on
        // startup can time out and disable history for the whole session.
        if self.conn.table_exists(None, "schema_info")?
            && Self::schema_version(&self.conn)? == Some(SCHEMA_VERSION)
        {
            return Ok(());
        }

        // Another CLI may have migrated the database while we waited for the lock.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "CREATE TABLE IF NOT EXISTS schema_info (version INTEGER PRIMARY KEY)",
            [],
        )?;
        let version = Self::schema_version(&tx)?;
        match version {
            Some(SCHEMA_VERSION) => (),
            Some(1) | None => {
                if version.is_none() {
                    // A v1 crash could leave any prefix of this DDL but no version row.
                    Self::create_v1_tables(&tx)?;
                }
                Self::migrate_v1_stats(&tx)?;
                let set_version = if version.is_some() {
                    "UPDATE schema_info SET version = ?1"
                } else {
                    "INSERT INTO schema_info (version) VALUES (?1)"
                };
                anyhow::ensure!(
                    tx.execute(set_version, [SCHEMA_VERSION])? == 1,
                    "Failed to set command history schema version"
                );
            }
            Some(other) => bail!("Unsupported command history schema version {other}"),
        }
        tx.commit()?;
        Ok(())
    }

    fn create_v1_tables(tx: &Transaction<'_>) -> Result<()> {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS commands (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                command TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                duration_ms INTEGER,
                exit_code INTEGER,
                output_preview TEXT,
                cwd TEXT,
                session_id TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_timestamp ON commands(timestamp);
            CREATE INDEX IF NOT EXISTS idx_command ON commands(command);
            CREATE INDEX IF NOT EXISTS idx_session ON commands(session_id);

            CREATE TABLE IF NOT EXISTS command_stats (
                command_hash TEXT PRIMARY KEY,
                command_pattern TEXT NOT NULL,
                total_runs INTEGER DEFAULT 0,
                success_runs INTEGER DEFAULT 0,
                failed_runs INTEGER DEFAULT 0,
                avg_duration_ms INTEGER,
                last_run INTEGER,
                first_run INTEGER
            );

            CREATE INDEX IF NOT EXISTS idx_total_runs ON command_stats(total_runs DESC);
            CREATE INDEX IF NOT EXISTS idx_last_run ON command_stats(last_run DESC);",
        )?;
        Ok(())
    }

    fn migrate_v1_stats(tx: &Transaction<'_>) -> Result<()> {
        // v1's rounded averages and failure counts cannot distinguish missing observations.
        tx.execute_batch(
            "ALTER TABLE command_stats ADD COLUMN timed_runs INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE command_stats ADD COLUMN duration_sum_ms INTEGER NOT NULL DEFAULT 0
                 CHECK (typeof(duration_sum_ms) = 'integer');
             DELETE FROM command_stats;",
        )?;
        let mut stmt =
            tx.prepare("SELECT command, duration_ms, exit_code, timestamp FROM commands")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            Self::update_stats(
                tx,
                row.get_ref(0)?.as_str()?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
            )?;
        }
        Ok(())
    }

    /// Insert a command into the history.
    pub fn insert_command(
        &mut self,
        command: impl Into<String>,
        duration_ms: Option<i64>,
        exit_code: Option<i32>,
        output_preview: Option<String>,
        cwd: Option<String>,
        session_id: Option<String>,
    ) -> Result<i64> {
        let command = command.into();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("System clock is before the Unix epoch")?
            .as_millis() as i64;

        // Acquire the write lock at BEGIN. A deferred transaction that starts
        // writing later can surface SQLITE_BUSY without invoking the busy
        // handler (SQLite's documented upgrade deadlock avoidance), which is
        // exactly how the concurrent-writer test failed under coverage:
        // `record()` unwrapped `database is locked` even though every
        // connection had the 5 s timeout. IMMEDIATE waits on the handler from
        // the first statement instead.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = tx.prepare_cached(
            "INSERT INTO commands (command, timestamp, duration_ms, exit_code, output_preview, cwd, session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?.insert(params![
            command, timestamp, duration_ms, exit_code, output_preview, cwd, session_id,
        ])?;
        Self::update_stats(&tx, &command, duration_ms, exit_code, timestamp)?;
        tx.commit()?;
        Ok(id)
    }

    fn update_stats(
        tx: &Transaction<'_>,
        command: &str,
        duration_ms: Option<i64>,
        exit_code: Option<i32>,
        timestamp: i64,
    ) -> Result<()> {
        let pattern = normalize_command(command);
        let changed = tx
            .prepare_cached(
                "INSERT INTO command_stats
                 (command_hash, command_pattern, total_runs, success_runs, failed_runs,
                  avg_duration_ms, first_run, last_run, timed_runs, duration_sum_ms)
             VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?6, ?5 IS NOT NULL, COALESCE(?5, 0))
             ON CONFLICT(command_hash) DO UPDATE SET
                 total_runs = total_runs + 1,
                 success_runs = success_runs + excluded.success_runs,
                 failed_runs = failed_runs + excluded.failed_runs,
                 avg_duration_ms = (duration_sum_ms + excluded.duration_sum_ms)
                                   / NULLIF(timed_runs + excluded.timed_runs, 0),
                 duration_sum_ms = duration_sum_ms + excluded.duration_sum_ms,
                 timed_runs = timed_runs + excluded.timed_runs,
                 first_run = MIN(first_run, excluded.first_run),
                 last_run = MAX(last_run, excluded.last_run)",
            )?
            .execute(params![
                command_hash(&pattern),
                pattern,
                exit_code == Some(0),
                exit_code.is_some_and(|code| code != 0),
                duration_ms,
                timestamp,
            ])?;
        anyhow::ensure!(
            changed == 1,
            "Command statistics update affected {changed} rows"
        );
        Ok(())
    }

    /// Get recent commands.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn get_recent(&self, limit: usize) -> Result<Vec<CommandEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, command, timestamp, duration_ms, exit_code, output_preview, cwd, session_id
             FROM commands
             ORDER BY timestamp DESC
             LIMIT ?1",
        )?;

        let entries = stmt
            .query_map(params![limit as i64], |row| {
                Ok(CommandEntry {
                    id: row.get(0)?,
                    command: row.get(1)?,
                    timestamp: row.get(2)?,
                    duration_ms: row.get(3)?,
                    exit_code: row.get(4)?,
                    output_preview: row.get(5)?,
                    cwd: row.get(6)?,
                    session_id: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(entries)
    }

    /// Search commands by partial match.
    pub fn search_commands(&self, query: &str, limit: usize) -> Result<Vec<CommandEntry>> {
        let pattern = format!("%{query}%");
        let mut stmt = self.conn.prepare(
            "SELECT id, command, timestamp, duration_ms, exit_code, output_preview, cwd, session_id
             FROM commands
             WHERE command LIKE ?1
             ORDER BY timestamp DESC
             LIMIT ?2",
        )?;

        let entries = stmt
            .query_map(params![pattern, limit as i64], |row| {
                Ok(CommandEntry {
                    id: row.get(0)?,
                    command: row.get(1)?,
                    timestamp: row.get(2)?,
                    duration_ms: row.get(3)?,
                    exit_code: row.get(4)?,
                    output_preview: row.get(5)?,
                    cwd: row.get(6)?,
                    session_id: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(entries)
    }

    /// Get command statistics.
    pub fn get_command_stats(&self, command_pattern: &str) -> Result<Option<CommandStats>> {
        let hash = command_hash(command_pattern);

        let result = self
            .conn
            .query_row(
                "SELECT command_pattern, total_runs, success_runs, failed_runs, avg_duration_ms, last_run, first_run
                 FROM command_stats
                 WHERE command_hash = ?1",
                params![hash],
                |row| {
                    Ok(CommandStats {
                        command_pattern: row.get(0)?,
                        total_runs: row.get(1)?,
                        success_runs: row.get(2)?,
                        failed_runs: row.get(3)?,
                        avg_duration_ms: row.get(4)?,
                        last_run: row.get(5)?,
                        first_run: row.get(6)?,
                    })
                },
            )
            .optional()?;

        Ok(result)
    }

    /// Get top N most frequently used commands.
    pub fn get_top_commands(&self, limit: usize) -> Result<Vec<CommandStats>> {
        let mut stmt = self.conn.prepare(
            "SELECT command_pattern, total_runs, success_runs, failed_runs, avg_duration_ms, last_run, first_run
             FROM command_stats
             ORDER BY total_runs DESC, last_run DESC
             LIMIT ?1",
        )?;

        let stats = stmt
            .query_map(params![limit as i64], |row| {
                Ok(CommandStats {
                    command_pattern: row.get(0)?,
                    total_runs: row.get(1)?,
                    success_runs: row.get(2)?,
                    failed_runs: row.get(3)?,
                    avg_duration_ms: row.get(4)?,
                    last_run: row.get(5)?,
                    first_run: row.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(stats)
    }

    /// Get all commands (for export).
    pub fn get_all_commands(&self) -> Result<Vec<CommandEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, command, timestamp, duration_ms, exit_code, output_preview, cwd, session_id
             FROM commands
             ORDER BY timestamp ASC",
        )?;

        let entries = stmt
            .query_map([], |row| {
                Ok(CommandEntry {
                    id: row.get(0)?,
                    command: row.get(1)?,
                    timestamp: row.get(2)?,
                    duration_ms: row.get(3)?,
                    exit_code: row.get(4)?,
                    output_preview: row.get(5)?,
                    cwd: row.get(6)?,
                    session_id: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(entries)
    }

    /// Count total commands.
    pub fn count_commands(&self) -> Result<i64> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM commands", [], |row| row.get(0))?;
        Ok(count)
    }

    /// Clear all history.
    pub fn clear_all(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM commands", [])?;
        tx.execute("DELETE FROM command_stats", [])?;
        tx.commit()?;
        Ok(())
    }
}

/// Normalize command for pattern matching (strip arguments, paths, etc).
fn normalize_command(command: &str) -> String {
    // Extract the base command (first word)
    command
        .trim()
        .split_whitespace()
        .next()
        .unwrap_or(command)
        .to_string()
}

/// Compute SHA256 hash of command pattern.
fn command_hash(pattern: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(pattern.as_bytes());
    format!("{:x}", hasher.finalize())
}
