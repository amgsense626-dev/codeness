//! Comprehensive logging management system for codeness terminal.
//!
//! Features:
//! - Multi-level logging (TRACE/DEBUG/INFO/WARN/ERROR)
//! - Structured JSON logging
//! - Log rotation and archiving
//! - Real-time log streaming
//! - Filtering and search capabilities
//! - Thread-safe, non-blocking writes

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

/// Maximum log entries in memory before rotation.
pub const MAX_MEMORY_LOG_ENTRIES: usize = 10_000;

/// Maximum log file size before rotation (10 MB).
pub const MAX_LOG_FILE_SIZE: u64 = 10 * 1024 * 1024;

/// Maximum number of archived log files to keep.
pub const MAX_ARCHIVED_LOGS: usize = 10;

/// Log level enumeration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LogLevel {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(&self) -> &'static str {
        match self {
            LogLevel::Trace => "TRACE",
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_uppercase().as_str() {
            "TRACE" => Some(LogLevel::Trace),
            "DEBUG" => Some(LogLevel::Debug),
            "INFO" => Some(LogLevel::Info),
            "WARN" => Some(LogLevel::Warn),
            "ERROR" => Some(LogLevel::Error),
            _ => None,
        }
    }
}

/// Structured log entry.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogEntry {
    /// Monotonic sequence number for ordering.
    pub seq: u64,

    /// Timestamp in ISO8601 format.
    pub timestamp: String,

    /// Log level.
    pub level: LogLevel,

    /// Log message.
    pub message: String,

    /// Optional module/component name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,

    /// Optional structured metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,

    /// Optional thread name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
}

impl LogEntry {
    /// Convert to JSON line string, redacting a caller-built entry.
    pub fn to_jsonl(&self) -> Result<String, serde_json::Error> {
        self.to_jsonl_inner(true)
    }

    /// Serialize without re-running the redaction pass.
    ///
    /// [`LoggingSystem::log`] redacts on ingress before storing the entry, so
    /// calling [`Self::to_jsonl`] from there clones the whole entry and runs
    /// the credential/path regexes a second time on every logged line — the
    /// hot path this file exists to serve. The wire bytes are identical because
    /// the ingress pass already produced them.
    fn to_jsonl_inner(&self, redact: bool) -> Result<String, serde_json::Error> {
        let mut line = if redact {
            let mut redacted = self.clone();
            redacted.message = crate::error_log::redact_for_log(&self.message);
            redacted.module = self.module.as_deref().map(crate::error_log::redact_for_log);
            redacted.metadata = self
                .metadata
                .as_ref()
                .map(crate::error_log::redact_json_for_log);
            serde_json::to_string(&redacted)?
        } else {
            serde_json::to_string(self)?
        };
        line.push('\n');
        Ok(line)
    }

    /// Check if entry matches filter criteria.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn matches_filter(&self, filter: &LogFilter) -> bool {
        // Level filter
        if let Some(min_level) = filter.min_level {
            if self.level < min_level {
                return false;
            }
        }

        // Keyword filter
        if let Some(ref keyword) = filter.keyword {
            let keyword_lower = keyword.to_lowercase();
            if !self.message.to_lowercase().contains(&keyword_lower) {
                if let Some(ref module) = self.module {
                    if !module.to_lowercase().contains(&keyword_lower) {
                        return false;
                    }
                } else {
                    return false;
                }
            }
        }

        // Module filter
        if let Some(ref module_filter) = filter.module {
            if let Some(ref entry_module) = self.module {
                if entry_module != module_filter {
                    return false;
                }
            } else {
                return false;
            }
        }

        // Time range filter
        if let Some(ref after) = filter.after {
            if &self.timestamp < after {
                return false;
            }
        }

        if let Some(ref before) = filter.before {
            if &self.timestamp > before {
                return false;
            }
        }

        true
    }
}

/// Filter criteria for log searching.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LogFilter {
    pub min_level: Option<LogLevel>,
    pub keyword: Option<String>,
    pub module: Option<String>,
    pub after: Option<String>,
    pub before: Option<String>,
}

/// Log subscriber trait for real-time streaming.
pub trait LogSubscriber: Send + Sync {
    fn on_log_entry(&self, entry: &LogEntry);
}

/// Internal logging state.
struct LoggingState {
    /// In-memory log ring buffer.
    entries: VecDeque<LogEntry>,

    /// Next sequence number.
    next_seq: u64,

    /// Current minimum log level.
    min_level: LogLevel,

    /// Log file path.
    log_file_path: Option<PathBuf>,

    /// Current log file handle.
    log_file: Option<File>,

    /// Current log file size.
    current_file_size: u64,

    /// Real-time subscribers.
    subscribers: Vec<Arc<dyn LogSubscriber>>,
}

impl LoggingState {
    fn new(min_level: LogLevel) -> Self {
        Self {
            entries: VecDeque::with_capacity(MAX_MEMORY_LOG_ENTRIES),
            next_seq: 0,
            min_level,
            log_file_path: None,
            log_file: None,
            current_file_size: 0,
            subscribers: Vec::new(),
        }
    }
}

/// Global logging system.
pub struct LoggingSystem {
    state: Arc<Mutex<LoggingState>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LoggingSystem {
    /// Create a new logging system.
    pub fn new(min_level: LogLevel) -> Self {
        Self {
            state: Arc::new(Mutex::new(LoggingState::new(min_level))),
        }
    }

    /// Initialize log file output.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn init_file_logging(&self, log_dir: &Path) -> io::Result<()> {
        let mut state = self.state.lock();

        // Create log directory if it doesn't exist
        fs::create_dir_all(log_dir)?;

        // Generate log file name with timestamp
        let now = OffsetDateTime::now_utc();
        let timestamp = format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            now.year(),
            now.month() as u8,
            now.day(),
            now.hour(),
            now.minute(),
            now.second()
        );
        let log_file_path = log_dir.join(format!("codeness_{}.jsonl", timestamp));

        // Open log file in append mode
        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file_path)?;
        let current_file_size = log_file
            .metadata()
            .map(|metadata| metadata.len())
            .unwrap_or(0);

        state.log_file_path = Some(log_file_path);
        state.log_file = Some(log_file);
        state.current_file_size = current_file_size;

        Ok(())
    }

    /// Set minimum log level.
    pub fn set_min_level(&self, level: LogLevel) {
        let mut state = self.state.lock();
        state.min_level = level;
    }

    /// Get current minimum log level.
    pub fn get_min_level(&self) -> LogLevel {
        let state = self.state.lock();
        state.min_level
    }

    /// Log a message at the specified level.
    pub fn log(
        &self,
        level: LogLevel,
        message: String,
        module: Option<String>,
        metadata: Option<Value>,
    ) {
        let mut state = self.state.lock();

        // Check if level is enabled
        if level < state.min_level {
            return;
        }

        // Create log entry
        state.next_seq += 1;
        let entry = LogEntry {
            seq: state.next_seq,
            timestamp: crate::attachments::now_iso8601(),
            level,
            message: crate::error_log::redact_for_log(&message),
            module: module.map(|module| crate::error_log::redact_for_log(&module)),
            metadata: metadata.as_ref().map(crate::error_log::redact_json_for_log),
            thread: std::thread::current().name().map(|n| n.to_string()),
        };

        // Add to memory buffer
        if state.entries.len() >= MAX_MEMORY_LOG_ENTRIES {
            state.entries.pop_front();
        }
        state.entries.push_back(entry.clone());

        // Write to file if configured. The entry was redacted on ingress, so
        // the serializer must not repeat that pass.
        if let Some(file) = state.log_file.as_mut()
            && let Ok(jsonl) = entry.to_jsonl_inner(false)
        {
            let _ = file.write_all(jsonl.as_bytes());
            state.current_file_size = state.current_file_size.saturating_add(jsonl.len() as u64);

            // Check if rotation is needed
            if state.current_file_size >= MAX_LOG_FILE_SIZE
                && let Some(log_path) = state.log_file_path.clone()
            {
                state.log_file = None;
                let rotation = Self::rotate_log_file_internal(&log_path);
                // Reopen in BOTH outcomes. A failed rotation must not silently
                // disable file logging, and the reopened handle's real length
                // keeps a still-unrotated file from being counted from zero.
                if let Ok(new_file) = OpenOptions::new().create(true).append(true).open(&log_path) {
                    state.current_file_size =
                        new_file.metadata().map_or(0, |metadata| metadata.len());
                    state.log_file = Some(new_file);
                }
                let _ = rotation;
            }
        }

        // Snapshot the subscribers and release the state lock before invoking
        // user code. A subscriber that logs (or queries the ring) must not
        // deadlock, and a panicking subscriber must not poison logging state.
        let subscribers = state.subscribers.clone();
        drop(state);
        for subscriber in subscribers {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                subscriber.on_log_entry(&entry);
            }));
        }
    }

    /// Convenience methods for each log level.
    pub fn trace(&self, message: String) {
        self.log(LogLevel::Trace, message, None, None);
    }

    pub fn debug(&self, message: String) {
        self.log(LogLevel::Debug, message, None, None);
    }

    pub fn info(&self, message: String) {
        self.log(LogLevel::Info, message, None, None);
    }

    pub fn warn(&self, message: String) {
        self.log(LogLevel::Warn, message, None, None);
    }

    pub fn error(&self, message: String) {
        self.log(LogLevel::Error, message, None, None);
    }

    /// Log with module context.
    pub fn log_with_module(&self, level: LogLevel, module: &str, message: String) {
        self.log(level, message, Some(module.to_string()), None);
    }

    /// Log with metadata.
    pub fn log_with_metadata(&self, level: LogLevel, message: String, metadata: Value) {
        self.log(level, message, None, Some(metadata));
    }

    /// Query logs with filter.
    pub fn query_logs(&self, filter: &LogFilter, limit: Option<usize>) -> Vec<LogEntry> {
        let state = self.state.lock();

        let mut results: Vec<LogEntry> = state
            .entries
            .iter()
            .filter(|entry| entry.matches_filter(filter))
            .cloned()
            .collect();

        if let Some(limit) = limit {
            results.truncate(limit);
        }

        results
    }

    /// Get all logs in memory.
    pub fn get_all_logs(&self) -> Vec<LogEntry> {
        let state = self.state.lock();
        state.entries.iter().cloned().collect()
    }

    /// Get recent logs (last N entries).
    pub fn get_recent_logs(&self, count: usize) -> Vec<LogEntry> {
        let state = self.state.lock();
        state
            .entries
            .iter()
            .rev()
            .take(count)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }

    /// Subscribe to real-time log stream.
    pub fn subscribe(&self, subscriber: Arc<dyn LogSubscriber>) {
        let mut state = self.state.lock();
        state.subscribers.push(subscriber);
    }

    /// Export logs to file.
    pub fn export_logs(&self, path: &Path, filter: Option<&LogFilter>) -> io::Result<()> {
        let state = self.state.lock();

        let mut file = File::create(path)?;

        for entry in &state.entries {
            if let Some(filter) = filter {
                if !entry.matches_filter(filter) {
                    continue;
                }
            }

            if let Ok(jsonl) = entry.to_jsonl() {
                file.write_all(jsonl.as_bytes())?;
            }
        }

        Ok(())
    }

    /// Clear all in-memory logs.
    pub fn clear(&self) {
        let mut state = self.state.lock();
        state.entries.clear();
    }

    /// Rotate log file manually.
    pub fn rotate_log_file(&self) -> io::Result<()> {
        let mut state = self.state.lock();

        let Some(log_path) = state.log_file_path.clone() else {
            return Ok(());
        };
        state.log_file = None;
        let rotation = Self::rotate_log_file_internal(&log_path);

        // Reopen unconditionally. The previous `?` returned with
        // `state.log_file == None`, so one transient rotation failure
        // (a locked archive, an existing destination) silently dropped every
        // later log line for the rest of the process.
        match OpenOptions::new().create(true).append(true).open(&log_path) {
            Ok(new_file) => {
                state.current_file_size = new_file.metadata().map_or(0, |metadata| metadata.len());
                state.log_file = Some(new_file);
            }
            Err(reopen_error) => {
                return Err(rotation.err().unwrap_or(reopen_error));
            }
        }

        rotation
    }

    /// Internal log rotation implementation.
    fn rotate_log_file_internal(log_path: &Path) -> io::Result<()> {
        let log_dir = log_path
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid log path"))?;

        let file_stem = log_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("codeness");

        // Archive current log file
        let now = OffsetDateTime::now_utc();
        let timestamp = format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            now.year(),
            now.month() as u8,
            now.day(),
            now.hour(),
            now.minute(),
            now.second()
        );
        let archive_name = format!("{}_{}.jsonl.gz", file_stem, timestamp);
        let archive_path = log_dir.join("archive").join(archive_name);

        // Create archive directory
        if let Some(archive_dir) = archive_path.parent() {
            fs::create_dir_all(archive_dir)?;
        }

        // Compress and move log file (simple rename for now, compression optional)
        let archive_uncompressed = log_dir
            .join("archive")
            .join(format!("{}_{}.jsonl", file_stem, timestamp));
        fs::rename(log_path, &archive_uncompressed)?;

        // Clean up old archives
        Self::cleanup_old_archives(log_dir.join("archive").as_path())?;

        Ok(())
    }

    /// Clean up old archived log files.
    fn cleanup_old_archives(archive_dir: &Path) -> io::Result<()> {
        if !archive_dir.exists() {
            return Ok(());
        }

        let mut archives: Vec<_> = fs::read_dir(archive_dir)?
            .filter_map(Result::ok)
            .filter(|entry| {
                entry.path().extension().and_then(|s| s.to_str()) == Some("jsonl")
                    || entry.path().extension().and_then(|s| s.to_str()) == Some("gz")
            })
            .collect();

        // Sort by modification time (oldest first)
        archives.sort_by_key(|entry| entry.metadata().and_then(|m| m.modified()).ok());

        // Remove oldest archives if exceeding limit
        if archives.len() > MAX_ARCHIVED_LOGS {
            let to_remove = archives.len() - MAX_ARCHIVED_LOGS;
            for entry in archives.iter().take(to_remove) {
                let _ = fs::remove_file(entry.path());
            }
        }

        Ok(())
    }
}

/// Global logging system instance.
static GLOBAL_LOGGER: once_cell::sync::Lazy<LoggingSystem> =
    once_cell::sync::Lazy::new(|| LoggingSystem::new(LogLevel::Info));

/// Get the global logging system.
pub fn global_logger() -> &'static LoggingSystem {
    &GLOBAL_LOGGER
}

/// Convenience macros for logging.
#[macro_export]
macro_rules! log_trace {
    ($($arg:tt)*) => {
        $crate::logging::global_logger().trace(format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        $crate::logging::global_logger().debug(format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::logging::global_logger().info(format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::logging::global_logger().warn(format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::logging::global_logger().error(format!($($arg)*))
    };
}








































































































































































































 
