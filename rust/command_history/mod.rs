pub mod database;
pub mod export;
pub mod fuzzy_search;
pub mod statistics;

#[cfg(test)]
mod tests;

          

use anyhow::Result;
use parking_lot::Mutex;
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub struct CommandHistory {
    db: Arc<Mutex<database::Database>>,
}

impl CommandHistory {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            db: Arc::new(Mutex::new(database::Database::open(path)?)),
        })
    }

    pub fn record(
        &self,
        command: impl Into<String>,
        duration_ms: Option<i64>,
        exit_code: Option<i32>,
        output_preview: Option<String>,
        cwd: Option<String>,
        session_id: Option<String>,
    ) -> Result<i64> {
        self.db.lock().insert_command(
            command,
            duration_ms,
            exit_code,
            output_preview,
            cwd,
            session_id,
        )
    }
}
