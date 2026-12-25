//! `nativeInstaller` subsystem -- offline-testable core, ported from
//! `src/utils/nativeInstaller/pidLock.ts` (434 legacy lines) and
//! `packageManagers.ts` (336 legacy lines), plus `getBinaryName` /
//! `VERSION_RETENTION_COUNT` from `installer.ts`. Zero prior Rust owner.
//!
//! TypeScript is the specification. Every user-visible string, lock-file byte
//! shape, env-gate rule and detection order below is copied from the legacy
//! source, with the legacy file/line noted where it is subtle.
//!
//! ## What this module ports
//!
//! - `pidLock.ts` (whole file): `isPidBasedLockingEnabled` (env override wins
//!   over the `GrowthBook` value), `VersionLockContent` /
//!   `FALLBACK_STALE_MS` (2h), `isProcessRunning` (PID <= 1 is never running),
//!   `isClaudeProcess` (PID-reuse mitigation: trust on unknown command),
//!   `readLockContent` (JSON + `typeof pid === 'number'` validation),
//!   `isLockActive` (running check, Claude-name check, 2h fallback double
//!   check), `writeLockFile` (temp file + rename, `JSON.stringify(x, null, 2)`,
//!   fsync, temp cleanup on failure), `tryAcquireLock` (+ release closure with
//!   ownership re-check), `acquireProcessLifetimeLock`, `withLock`,
//!   `getAllLockInfo`, `cleanupStaleLocks` (legacy directory locks always
//!   removed), and `ProcessLifetimeLocks` -- the lifetime registry that stands
//!   in for legacy's `process.on('exit'|'SIGINT'|'SIGTERM')` cleanup.
//! - `packageManagers.ts` (whole file): `getOsRelease` parsing
//!   (`/etc/os-release`, `ID` + `ID_LIKE`), `isDistroFamily`, and every
//!   detection in legacy's order -- `detectHomebrew`, `detectWinget`,
//!   `detectMise`, `detectAsdf`, `detectPacman`, `detectApk`, `detectDeb`,
//!   `detectRpm` -- behind `getPackageManager`. `platform` is the
//!   `src/utils/platform.ts` string (`windows`/`macos`/`linux`/`wsl`), a
//!   different namespace from `installer.getPlatform()`'s `win32-x64` form.
//!   On this port's Windows target only the path arms fire; the Linux exec
//!   probes are gated on that string and exercised through `CommandRunner`.
//! - `installer.ts` (everything that does not need the network):
//!   `getPlatform`, `getBinaryName`, `getBaseDirectories`,
//!   `isPossibleClaudeBinary`/`versionIsAvailable`, `removeDirectoryIfEmpty`,
//!   the Windows `updateSymlink` copy/rename/rollback path,
//!   `getVersionFromSymlink`, `getLockFilePathFromVersionPath`,
//!   `lockCurrentVersion`, `tryWithVersionLock`'s PID retry/backoff arm,
//!   `forceRemoveLock`, `isNpmSymlink`/`removeInstalledSymlink`,
//!   `VERSION_RETENTION_COUNT` (= 2) and the whole `cleanupOldVersions` sweep
//!   (staging dirs, orphan temp files, Windows `.old.N` executables,
//!   active-lock protection, protected/newest-first retention), and
//!   `checkInstall`'s setup messaging.
//!
//! ## Seams (injected, not stubbed)
//!
//! - `ProcessProbe`: liveness + command lookup (`process.kill(pid, 0)` /
//!   `getProcessCommand`). `SystemProcessProbe` is the real default.
//! - `CommandRunner`: `execFileNoThrow`-shaped sync exec with timeout.
//!   `RealCommandRunner` is the real default (spawn + deadline + kill).
//! - `LockEnv` / `DetectionEnv` carry `Date.now()`, `process.pid`,
//!   `process.execPath`, the platform, the parsed `/etc/os-release` and the
//!   debug/error log callbacks, so every decision is deterministic in tests.
//!
//! ## Deferred on purpose (each needs peer-owned machinery)
//!
//! - `download.ts` transport: npm view / Artifactory / GCS manifest + binary
//!   download, stall detection, checksum verification (`getLatestVersion`
//!   excepted -- its pure routing is ported and takes a `VersionFetch` seam).
//! - `installer.ts` transport and packaging: `updateLatest`,
//!   `performVersionUpdate`, `installVersion{,FromPackage,FromBinary}`,
//!   `atomicMoveToInstallPath` (needs `downloadVersion`), `installLatest`'s
//!   singleflight promise, the `getMaxVersion`/`shouldSkipVersion` caps
//!   (`autoUpdater.ts`), and the config write that pins `installMethod:
//!   'native'` (`config.ts`).
//! - `cleanupNpmInstallations` / `manualRemoveNpmPackage` /
//!   `attemptNpmUninstall`: npm exec plus a global-prefix query.
//! - `cleanupShellAliases`: needs `src/utils/shellConfig.ts`
//!   (`getShellConfigPaths`, `filterClaudeAliases`, `readFileLines`,
//!   `writeFileLines`).
//! - Per-function `lodash memoize` caching (legacy caches each `detect*`
//!   result for the process lifetime). The debris-free subset ported here is
//!   `PackageManagerDetector`, which memoizes the final answer; call sites that
//!   need per-detector caching can wrap `detect_*` the same way.
//! - Exit/SIGINT/SIGTERM *handler registration*: Rust has no
//!   `process.on('exit')`. `ProcessLifetimeLocks` records the guards and
//!   releases them together, so the CLI's shutdown path stands in for those
//!   handlers; wiring it into the run loop is peer-owned.
//! - `logForDebugging` / `logError` renderers -- emitted through the
//!   caller-supplied callbacks.
//!
//! ## Recorded divergences (all unreachable from files this code writes)
//!
//! - `read_lock_content` requires an integral `pid` and non-empty string
//!   `version` / `execPath`. Legacy's validation is `typeof pid === 'number'`
//!   plus JS truthiness, so it would accept `pid: 1.5` or `version: 5`. The
//!   only writer of these files is `write_lock_file` itself.
//! - Log-line error text formats `io::Error` via `Display`; Node's
//!   `String(error)` produces `Error: ENOENT: ...`-shaped text. Debug/error
//!   channel only, never user-facing output.
//! - `RealCommandRunner` has no shell, kills on deadline (exit code 1 on
//!   timeout), and cannot surface Node's `error.code` strings (`ENOENT`), so a
//!   missing binary reports code 127-shaped failures as `1`.
//! - `SystemProcessProbe` on Windows uses `OpenProcess(QUERY_LIMITED)`:
//!   success = running, any failure = not running (matches Node, where libuv
//!   maps `ERROR_ACCESS_DENIED` to EPERM and `process.kill` then throws).
//!   Command lookup shells out with the exact legacy PowerShell CIM command
//!   text.
//! - Directory listings (`get_all_lock_info`, `cleanup_stale_locks`) are in
//!   OS order; legacy's `readdirSync` order is unspecified too.
//! - `read_lock_content` decodes invalid UTF-8 lossily (Node reads Buffers as
//!   UTF-8 with U+FFFD replacement).
//! - `is_npm_symlink` treats a symlink whose target cannot be resolved as *not*
//!   npm-managed, so `remove_installed_symlink` unlinks it. Legacy's `realpath`
//!   throw escapes `isNpmSymlink` into its caller, which logs and leaves the
//!   link in place. Only a dangling link differs, and removing it cannot lose
//!   data.
//! - `check_install` compares PATH entries with the lexical [`path.resolve`]
//!   equivalent above; an empty PATH entry (which Node resolves to the process
//!   cwd) never matches the bin directory here.
//! - `lock_current_version` gates on path containment; legacy uses
//!   `execPath.includes(versionsDir)`, so a sibling directory whose name merely
//!   contains the versions path would also be locked there.
//!
//! ## Verification limits
//!
//! - The real PowerShell CIM command in `SystemProcessProbe::command_of` is the
//!   same command text legacy builds, but tests drive the injected seam.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const MAX_VERSION_LOCK_FILE_BYTES: u64 = 64 * 1024;

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

// ---------------------------------------------------------------------------
// env-gate semantics (`src/utils/envUtils.ts`)
// ---------------------------------------------------------------------------

/// The exact set JS `String.prototype.trim` strips: `WhiteSpace` + `LineTerminator`
/// per the ECMAScript spec. Differs from Rust's `char::is_whitespace` at
/// U+0085 (Rust strips, JS keeps) and U+FEFF (JS strips, Rust keeps) -- the
/// same divergence `session_memory.rs` recorded for its own `js_trim`.
pub fn js_trim(s: &str) -> &str {
    fn is_js_whitespace(c: char) -> bool {
        matches!(
            c,
            '\t' | '\n'
                | '\u{000B}'
                | '\u{000C}'
                | '\r'
                | ' '
                | '\u{00A0}'
                | '\u{1680}'
                | '\u{2000}'
                ..='\u{200A}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202F}'
                    | '\u{205F}'
                    | '\u{3000}'
                    | '\u{FEFF}'
        )
    }
    s.trim_matches(is_js_whitespace)
}

/// `envUtils.ts::isEnvTruthy` -- `1/true/yes/on` after lowercase + JS trim.
/// Empty/absent is false; there is no boolean input in Rust (`process.env`
/// values are strings).
pub fn is_env_truthy(env_var: Option<&str>) -> bool {
    let Some(value) = env_var else { return false };
    if value.is_empty() {
        return false;
    }
    let lowered = value.to_lowercase();
    let normalized = js_trim(&lowered);
    matches!(normalized, "1" | "true" | "yes" | "on")
}

/// `envUtils.ts::isEnvDefinedFalsy` -- `0/false/no/off` after lowercase + JS
/// trim. Undefined and empty string are both false (legacy checks `!envVar`
/// before normalizing).
pub fn is_env_defined_falsy(env_var: Option<&str>) -> bool {
    let Some(value) = env_var else { return false };
    if value.is_empty() {
        return false;
    }
    let lowered = value.to_lowercase();
    let normalized = js_trim(&lowered);
    matches!(normalized, "0" | "false" | "no" | "off")
}

/// `pidLock.ts:35` -- explicit env wins over the `GrowthBook` gate; the gate
/// value (default false) is the fallthrough.
pub fn is_pid_based_locking_enabled(env_value: Option<&str>, growthbook_value: bool) -> bool {
    if is_env_truthy(env_value) {
        return true;
    }
    if is_env_defined_falsy(env_value) {
        return false;
    }
    growthbook_value
}

// ---------------------------------------------------------------------------
// process / command seams
// ---------------------------------------------------------------------------

/// Liveness + command-line access, injectable. `SystemProcessProbe` is the
/// production implementation; tests use scripted fakes.
pub trait ProcessProbe {
    /// `process.kill(pid, 0)` equivalent. Callers go through
    /// [`is_process_running`], which applies the PID <= 1 guard.
    fn is_running(&self, pid: i64) -> bool;
    /// `getProcessCommand(pid)` equivalent: `None` models both "null" and a
    /// thrown/caught error (legacy's catch returns null).
    fn command_of(&self, pid: i64) -> Option<String>;
}

/// `execFileNoThrow`-shaped result; only `code` and `stdout` are consumed by
/// the ported detections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Sync exec seam. `timeout_ms` mirrors the legacy options (`1000` for
/// `getProcessCommand`, `5000` for package-manager probes).
pub trait CommandRunner {
    fn run(&self, program: &str, args: &[&str], timeout_ms: u64) -> ExecResult;
}

/// `pidLock.ts:82` (and the identical `genericProcessUtils.isProcessRunning`).
/// PID 0 is the current process group and PID 1 is init; neither is a lock
/// owner. EPERM-style failures count as not running (legacy catch -> false).
pub fn is_process_running(probe: &dyn ProcessProbe, pid: i64) -> bool {
    if pid <= 1 {
        return false;
    }
    probe.is_running(pid)
}

// ---------------------------------------------------------------------------
// SystemProcessProbe -- real default implementation
// ---------------------------------------------------------------------------

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(
        dw_desired_access: u32,
        b_inherit_handle: i32,
        dw_process_id: u32,
    ) -> *mut core::ffi::c_void;
    fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
}

/// Best-effort process existence check. Windows: libuv's signal-0 behaviour
/// (`OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`, any failure = gone).
fn system_process_exists(pid: i64) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    if pid <= 0 || pid > i64::from(u32::MAX) {
        return false;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32) };
    if handle.is_null() {
        return false;
    }
    unsafe { CloseHandle(handle) };
    true
}

/// Production probe: real liveness, real command lookup.
pub struct SystemProcessProbe;

impl ProcessProbe for SystemProcessProbe {
    fn is_running(&self, pid: i64) -> bool {
        system_process_exists(pid)
    }

    fn command_of(&self, pid: i64) -> Option<String> {
        // `genericProcessUtils.ts::getProcessCommand` -- same command text,
        // 1000ms timeout, catch -> null. The legacy `ps -o command=` arm only
        // runs on non-Windows hosts, which this port does not build for.
        let runner = RealCommandRunner;
        let result = runner.run(
            "powershell.exe",
            &[
                "-NoProfile",
                "-Command",
                &format!("(Get-CimInstance Win32_Process -Filter \"ProcessId={pid}\").CommandLine"),
            ],
            1000,
        );
        if result.code != 0 {
            return None;
        }
        // Legacy: `result ? result.trim() : null` -- empty stdout is null,
        // whitespace-only stdout is a truthy string that trims to "".
        if result.stdout.is_empty() {
            None
        } else {
            Some(js_trim(&result.stdout).to_string())
        }
    }
}

/// Production runner: `Command` with a deadline; kill on timeout. No shell.
pub struct RealCommandRunner;

impl CommandRunner for RealCommandRunner {
    fn run(&self, program: &str, args: &[&str], timeout_ms: u64) -> ExecResult {
        let spawned = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                return ExecResult {
                    code: 1,
                    stdout: String::new(),
                    stderr: error.to_string(),
                };
            }
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => {
                    return ExecResult {
                        code: 1,
                        stdout: String::new(),
                        stderr: error.to_string(),
                    };
                }
            }
        }
        match child.wait_with_output() {
            Ok(output) => ExecResult {
                code: output.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            },
            Err(error) => ExecResult {
                code: 1,
                stdout: String::new(),
                stderr: error.to_string(),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// pidLock.ts
// ---------------------------------------------------------------------------

/// `pidLock.ts:76` -- fallback stale timeout (2 hours), used when the PID
/// check is inconclusive.
pub const FALLBACK_STALE_MS: i64 = 2 * 60 * 60 * 1000;

/// `pidLock.ts:54` -- content stored in a version lock file. Field order
/// matters: the serializer must match `JSON.stringify(content, null, 2)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VersionLockContent {
    pub pid: i64,
    pub version: String,
    #[serde(rename = "execPath")]
    pub exec_path: String,
    /// `undefined` and absent are the same shape after legacy validation
    /// (which does not check `acquiredAt`).
    #[serde(rename = "acquiredAt", skip_serializing_if = "Option::is_none")]
    pub acquired_at: Option<i64>,
}

/// `pidLock.ts:64` -- diagnostic view of a lock. `acquiredAt: new Date(x)`
/// becomes `None` when the file lacks the field (legacy would build an
/// Invalid Date).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockInfo {
    pub version: String,
    pub pid: i64,
    pub is_process_running: bool,
    pub exec_path: String,
    pub acquired_at_ms: Option<i64>,
    pub lock_file_path: PathBuf,
}

/// Everything the lock logic needs from the ambient process/env, injected.
pub struct LockEnv<'a> {
    pub probe: &'a dyn ProcessProbe,
    pub current_pid: i64,
    /// `process.execPath`.
    pub current_exec_path: String,
    /// `Date.now()` at round start -- legacy re-reads the clock; the injected
    /// instant keeps lock writes deterministic.
    pub now_ms: i64,
    /// `logForDebugging`.
    pub log: &'a dyn Fn(&str),
    /// `logError`.
    pub log_error: &'a dyn Fn(&str),
}

/// Node's `Error` renders as `Error: <message>`; Rust's `io::Error` does not
/// carry that prefix. Debug-channel text only (see module docs).
fn io_error_text(error: &io::Error) -> String {
    format!("Error: {error}")
}

fn unix_ms(time: std::time::SystemTime) -> i64 {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as i64,
        Err(error) => -(error.duration().as_millis() as i64),
    }
}

/// `pidLock.ts:137` -- read + validate a lock file. Returns `None` for
/// unreadable files, empty/whitespace content, malformed JSON, non-object JSON,
/// a non-integral/missing `pid`, or empty/non-string `version`/`execPath`.
/// Invalid UTF-8 decodes lossily, matching Node's Buffer-as-UTF-8 read.
pub fn read_lock_content(lock_file_path: &Path) -> Option<VersionLockContent> {
    let file = fs::File::open(lock_file_path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_VERSION_LOCK_FILE_BYTES {
        return None;
    }
    let bytes = read_lock_bytes_bounded(file, metadata.len(), MAX_VERSION_LOCK_FILE_BYTES).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    if content.is_empty() || content.trim().is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(&content).ok()?;
    let object = parsed.as_object()?;
    let pid = object.get("pid")?.as_i64()?;
    let version = object.get("version")?.as_str()?;
    if version.is_empty() {
        return None;
    }
    let exec_path = object.get("execPath")?.as_str()?;
    if exec_path.is_empty() {
        return None;
    }
    let acquired_at = object.get("acquiredAt").and_then(Value::as_i64);
    Some(VersionLockContent {
        pid,
        version: version.to_string(),
        exec_path: exec_path.to_string(),
        acquired_at,
    })
}

fn read_lock_bytes_bounded(
    mut reader: impl Read,
    metadata_len: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if metadata_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "version lock file exceeds its size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata_len).unwrap_or(0));
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "version lock file grew past its size limit",
        ));
    }
    Ok(bytes)
}

/// `pidLock.ts:101` -- PID-reuse mitigation. Trusts the PID when the command
/// is unavailable (conservative: never treat a running process as stale
/// because lookup failed). `pid == current_pid` is always trusted.
fn is_claude_process(pid: i64, expected_exec_path: &str, env: &LockEnv) -> bool {
    if !is_process_running(env.probe, pid) {
        return false;
    }
    if pid == env.current_pid {
        return true;
    }
    let Some(command) = env.probe.command_of(pid) else {
        return true;
    };
    if command.is_empty() {
        return true;
    }
    let normalized_command = command.to_lowercase();
    let normalized_exec_path = expected_exec_path.to_lowercase();
    normalized_command.contains("claude") || normalized_command.contains(&normalized_exec_path)
}

/// `pidLock.ts:164` -- a lock is active when the PID runs and looks like a
/// Claude process, with a 2h-old-mtime fallback double check.
pub fn is_lock_active(lock_file_path: &Path, env: &LockEnv) -> bool {
    let Some(content) = read_lock_content(lock_file_path) else {
        return false;
    };
    let pid = content.pid;
    let exec_path = content.exec_path.clone();

    if !is_process_running(env.probe, pid) {
        return false;
    }
    if !is_claude_process(pid, &exec_path, env) {
        (env.log)(&format!(
            "Lock PID {pid} is running but does not appear to be Claude - treating as stale"
        ));
        return false;
    }
    if let Ok(metadata) = fs::metadata(lock_file_path) {
        if let Ok(modified) = metadata.modified() {
            let age = env.now_ms - unix_ms(modified);
            if age > FALLBACK_STALE_MS {
                // Double-check that we can still see the process.
                if !is_process_running(env.probe, pid) {
                    return false;
                }
            }
        }
    }
    true
}

/// `pidLock.ts:210` -- atomic write: temp file (`.tmp.<pid>.<now>`), fsync,
/// rename over the target; temp file removed best-effort on any failure.
pub fn write_lock_file(
    lock_file_path: &Path,
    content: &VersionLockContent,
    env: &LockEnv,
) -> io::Result<()> {
    let temp_path = PathBuf::from(format!(
        "{}.tmp.{}.{}",
        lock_file_path.display(),
        env.current_pid,
        env.now_ms
    ));
    let text = match serde_json::to_string_pretty(content) {
        Ok(text) => text,
        Err(error) => return Err(io::Error::other(error)),
    };
    let written = (|| -> io::Result<()> {
        use std::io::Write;
        let mut file = fs::File::create(&temp_path)?;
        file.write_all(text.as_bytes())?;
        // `writeFileSync_DEPRECATED(..., { flush: true })`
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp_path, lock_file_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

/// The legacy `release` closure: unlink only if the file still carries our
/// PID; every failure is a debug line, never an error.
#[derive(Debug)]
pub struct PidLockGuard {
    lock_file_path: PathBuf,
    version_name: String,
    current_pid: i64,
}

impl PidLockGuard {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn lock_file_path(&self) -> &Path {
        &self.lock_file_path
    }

    pub fn release(&self, log: &dyn Fn(&str)) {
        let current = read_lock_content(&self.lock_file_path);
        if current.map(|content| content.pid) != Some(self.current_pid) {
            return;
        }
        match fs::remove_file(&self.lock_file_path) {
            Ok(()) => log(&format!("Released PID lock for {}", self.version_name)),
            Err(error) => log(&format!(
                "Failed to release lock for {}: {}",
                self.version_name,
                io_error_text(&error)
            )),
        }
    }
}

/// Node `path.basename` semantics (win32 on Windows; the posix arm was deleted
/// with the non-Windows targets, round 120).
/// `Path::file_name` is NOT equivalent: it returns `None` for `..`/`.`/drive
/// roots, where Node returns `'..'`/`'.'`/`''`. Verified differentially
/// against live Node over the probe's adversarial table.
pub fn legacy_basename(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let bytes = path.as_bytes();
    let is_device_root = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    // Node skips a leading drive spec before scanning for the base name,
    // so `C:foo` -> `foo` and `C:` / `C:\\` -> `` (probe: case `C:foo`).
    let rest = if is_device_root { &path[2..] } else { path };
    let trimmed = rest.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.rfind(['/', '\\']) {
        Some(index) => trimmed[index + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// `pidLock.ts:238` -- returns the guard on success, `None` when an active
/// lock exists or the file cannot be written/verified.
pub fn try_acquire_lock(
    version_path: &Path,
    lock_file_path: &Path,
    env: &LockEnv,
) -> Option<PidLockGuard> {
    let version_name = legacy_basename(&version_path.to_string_lossy());

    if is_lock_active(lock_file_path, env) {
        let existing_pid = read_lock_content(lock_file_path).map(|content| content.pid);
        (env.log)(&format!(
            "Cannot acquire lock for {} - held by PID {}",
            version_name,
            existing_pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "undefined".to_string())
        ));
        return None;
    }

    let content = VersionLockContent {
        pid: env.current_pid,
        version: version_name.clone(),
        exec_path: env.current_exec_path.clone(),
        acquired_at: Some(env.now_ms),
    };

    if let Err(error) = write_lock_file(lock_file_path, &content, env) {
        (env.log)(&format!(
            "Failed to acquire lock for {}: {}",
            version_name,
            io_error_text(&error)
        ));
        return None;
    }

    // Verify we actually got the lock (race condition check). A vanished or
    // unreadable file reads as `None` and counts as losing the race.
    let verify = read_lock_content(lock_file_path);
    if verify.map(|c| c.pid) != Some(env.current_pid) {
        return None;
    }

    (env.log)(&format!(
        "Acquired PID lock for {} (PID {})",
        version_name, env.current_pid
    ));
    Some(PidLockGuard {
        lock_file_path: lock_file_path.to_path_buf(),
        version_name,
        current_pid: env.current_pid,
    })
}

/// `pidLock.ts:299` -- acquire and hold for the process lifetime. Legacy
/// registers exit/SIGINT/SIGTERM handlers; Rust has no equivalent hook, so the
/// caller keeps the guard and calls `release` during shutdown.
pub fn acquire_process_lifetime_lock(
    version_path: &Path,
    lock_file_path: &Path,
    env: &LockEnv,
) -> Option<PidLockGuard> {
    try_acquire_lock(version_path, lock_file_path, env)
}

/// `pidLock.ts:352` -- diagnostic listing; unreadable entries are skipped,
/// a missing directory is an empty list, any other readdir failure is an
/// error log plus an empty list.
pub fn get_all_lock_info(
    locks_dir: &Path,
    probe: &dyn ProcessProbe,
    log_error: &dyn Fn(&str),
) -> Vec<LockInfo> {
    let mut infos = Vec::new();
    let entries = match fs::read_dir(locks_dir) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                log_error(&io_error_text(&error));
            }
            return infos;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".lock") {
            continue;
        }
        let lock_file_path = locks_dir.join(&name);
        if let Some(content) = read_lock_content(&lock_file_path) {
            infos.push(LockInfo {
                version: content.version,
                pid: content.pid,
                is_process_running: is_process_running(probe, content.pid),
                exec_path: content.exec_path,
                acquired_at_ms: content.acquired_at,
                lock_file_path,
            });
        }
    }
    infos
}

/// `pidLock.ts:394` -- remove stale file locks and every legacy proper-lockfile
/// directory lock. Returns the number of entries removed.
pub fn cleanup_stale_locks(locks_dir: &Path, env: &LockEnv) -> i64 {
    let mut cleaned_count = 0i64;
    let entries = match fs::read_dir(locks_dir) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                (env.log_error)(&io_error_text(&error));
            }
            return 0;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".lock") {
            continue;
        }
        let lock_file_path = locks_dir.join(&name);
        let Ok(metadata) = fs::symlink_metadata(&lock_file_path) else {
            continue;
        };
        if metadata.is_dir() {
            // Legacy proper-lockfile directory lock -- always removed when
            // PID-based locking is enabled.
            if fs::remove_dir_all(&lock_file_path).is_ok() {
                cleaned_count += 1;
                (env.log)(&format!("Cleaned up legacy directory lock: {name}"));
            }
        } else if !is_lock_active(&lock_file_path, env) && fs::remove_file(&lock_file_path).is_ok()
        {
            cleaned_count += 1;
            (env.log)(&format!("Cleaned up stale lock: {name}"));
        }
    }
    cleaned_count
}

/// `pidLock.ts:299-324` -- `acquireProcessLifetimeLock` plus the
/// `process.on('exit'|'SIGINT'|'SIGTERM')` cleanup it registers. Rust has no
/// ambient exit hook, so the registration is an explicit registry: the CLI owns
/// one instance, acquires the running version through it, and calls
/// [`ProcessLifetimeLocks::release_all`] from its shutdown path. Dropping the
/// registry releases anything still held, which covers the early-return paths.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct ProcessLifetimeLocks {
    held: std::cell::RefCell<Vec<PidLockGuard>>,
}

#[cfg(test)]
impl ProcessLifetimeLocks {
    pub fn new() -> Self {
        ProcessLifetimeLocks::default()
    }

    /// `false` when another process holds the lock (legacy registers nothing and
    /// logs the failure upstream).
    pub fn acquire(&self, version_path: &Path, lock_file_path: &Path, env: &LockEnv) -> bool {
        match acquire_process_lifetime_lock(version_path, lock_file_path, env) {
            Some(guard) => {
                self.held.borrow_mut().push(guard);
                true
            }
            None => false,
        }
    }

    /// Locks currently held for this process's lifetime.
    pub fn held_count(&self) -> usize {
        self.held.borrow().len()
    }

    /// The `cleanup` legacy runs on every exit signal. Each release re-checks
    /// ownership, so a lock another process has since taken is left alone, and
    /// no failure escapes shutdown.
    pub fn release_all(&self, log: &dyn Fn(&str)) {
        let held: Vec<PidLockGuard> = self.held.borrow_mut().drain(..).collect();
        for guard in held {
            guard.release(log);
        }
    }
}

#[cfg(test)]
impl Drop for ProcessLifetimeLocks {
    fn drop(&mut self) {
        for guard in self.held.get_mut().drain(..) {
            guard.release(&|_| {});
        }
    }
}

// ---------------------------------------------------------------------------
// installer.ts pure helpers
// ---------------------------------------------------------------------------

/// `installer.ts:74`.
pub const VERSION_RETENTION_COUNT: u32 = 2;

/// `installer.ts:111`.
pub fn get_binary_name(platform: &str) -> String {
    if platform.starts_with("win32") {
        "claude.exe".to_string()
    } else {
        "claude".to_string()
    }
}

/// `installer.ts:1186` -- orphaned staging entries and temp install files are
/// removable once their mtime is older than one hour.
pub const ORPHAN_AGE_MS: i64 = 60 * 60 * 1000;

/// `installer.ts:80` -- mtime-based stale window for version locks.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const LOCK_STALE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// `installer.ts:1266` -- `{version}.tmp.{pid}.{timestamp}`.
pub fn is_orphaned_temp_install_name(name: &str) -> bool {
    let Some((stem, timestamp)) = name.rsplit_once('.') else {
        return false;
    };
    if timestamp.is_empty() || !timestamp.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let Some((stem, pid)) = stem.rsplit_once('.') else {
        return false;
    };
    !pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit()) && stem.ends_with(".tmp")
}

/// One entry in the versions directory, stat'ed once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionFile {
    pub name: String,
    pub path: PathBuf,
    pub mtime_ms: i64,
}

/// One `readdir` of the versions directory, partitioned exactly as legacy
/// does before it stats anything past the temp pattern.
#[derive(Debug, Default)]
pub struct VersionDirScan {
    pub versions: Vec<VersionFile>,
    pub temp_files: Vec<VersionFile>,
}

/// `installer.ts:1249-1316` -- readdir + stat, keeping only regular files.
/// A missing directory is an empty scan (legacy swallows ENOENT).
pub fn scan_version_dir(dir: &Path) -> io::Result<VersionDirScan> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(VersionDirScan::default());
        }
        Err(error) => return Err(error),
    };
    let mut scan = VersionDirScan::default();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = dir.join(&name);
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let file = VersionFile {
            name,
            path,
            mtime_ms: metadata.modified().map(unix_ms).unwrap_or(0),
        };
        if is_orphaned_temp_install_name(&file.name) {
            scan.temp_files.push(file);
        } else {
            scan.versions.push(file);
        }
    }
    Ok(scan)
}

fn resolved_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Path equality as the protected-set comparison sees it: the recorded path or
/// its resolved target.
pub fn version_paths_match(left: &Path, right: &Path) -> bool {
    left == right || resolved_path(left) == resolved_path(right)
}

/// `installer.ts:1345-1355` -- the running executable is protected only when it
/// lives inside the versions directory; caller-supplied paths are always
/// protected.
pub fn protected_version_paths(
    versions_dir: &Path,
    current_exe: Option<&Path>,
    extra: &[PathBuf],
) -> Vec<PathBuf> {
    let mut protected = extra.to_vec();
    if let Some(executable) = current_exe {
        let executable = resolved_path(executable);
        if executable.starts_with(resolved_path(versions_dir)) {
            protected.push(executable);
        }
    }
    protected
}

/// `installer.ts:1379-1381` -- newest first (stable on mtime ties, as the
/// legacy `Array.prototype.sort` is), protected entries removed, then the
/// first `retention` survivors are kept.
pub fn select_versions_to_delete(
    versions: &[VersionFile],
    protected: &[PathBuf],
    retention: usize,
) -> Vec<PathBuf> {
    let mut eligible: Vec<&VersionFile> = versions
        .iter()
        .filter(|file| {
            !protected
                .iter()
                .any(|path| version_paths_match(path, &file.path))
        })
        .collect();
    eligible.sort_by(|left, right| right.mtime_ms.cmp(&left.mtime_ms));
    eligible
        .into_iter()
        .skip(retention)
        .map(|file| file.path.clone())
        .collect()
}

/// `installer.ts:1184` result counters, one field per named legacy outcome.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct VersionCleanupOutcome {
    pub scanned: usize,
    pub deleted: Vec<PathBuf>,
    pub retained: Vec<PathBuf>,
    pub protected: Vec<PathBuf>,
    pub temp_files_removed: usize,
    pub failed: Vec<PathBuf>,
}

/// `installer.ts:1184-1444` -- the versions-directory half of
/// `cleanupOldVersions`: stale temp install files, protected versions
/// (running executable + caller list), retention, and per-file failures.
pub fn cleanup_old_versions(
    versions_dir: &Path,
    current_exe: Option<&Path>,
    extra_protected: &[PathBuf],
    retention: usize,
    now_ms: i64,
    orphan_age_ms: i64,
    log: &dyn Fn(&str),
) -> io::Result<VersionCleanupOutcome> {
    let scan = scan_version_dir(versions_dir)?;
    let protected = protected_version_paths(versions_dir, current_exe, extra_protected);
    let mut outcome = VersionCleanupOutcome {
        scanned: scan.versions.len(),
        protected: protected.clone(),
        ..VersionCleanupOutcome::default()
    };
    for file in &scan.temp_files {
        if file.mtime_ms >= now_ms - orphan_age_ms {
            continue;
        }
        match fs::remove_file(&file.path) {
            Ok(()) => {
                outcome.temp_files_removed += 1;
                log(&format!(
                    "Cleaned up orphaned temp install file: {}",
                    file.name
                ));
            }
            Err(_) => outcome.failed.push(file.path.clone()),
        }
    }
    for path in select_versions_to_delete(&scan.versions, &protected, retention) {
        match fs::remove_file(&path) {
            Ok(()) => outcome.deleted.push(path),
            Err(_) => outcome.failed.push(path),
        }
    }
    outcome.retained = scan
        .versions
        .iter()
        .map(|file| &file.path)
        .filter(|path| !outcome.deleted.contains(path))
        .cloned()
        .collect();
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// installer.ts — paths, executable lifecycle, setup checks
// ---------------------------------------------------------------------------

/// `installer.ts:87` -- `{os}-{arch}` from `env.platform` + `process.arch`, with
/// the musl suffix on Linux. Only x64/arm64 are installable; any other arch is
/// the legacy `Unsupported architecture: {arch}` throw.
pub fn get_platform_string(os: &str, arch: &str, is_musl: bool) -> Result<String, String> {
    if arch != "x64" && arch != "arm64" {
        return Err(format!("Unsupported architecture: {arch}"));
    }
    if os == "linux" && is_musl {
        return Ok(format!("linux-{arch}-musl"));
    }
    Ok(format!("{os}-{arch}"))
}

/// `installer.ts:115` -- the four paths the installer owns. The XDG roots are
/// injected (`src/utils/xdg.ts`: `XDG_DATA_HOME` / `XDG_CACHE_HOME` /
/// `XDG_STATE_HOME`, defaulting under the home directory) instead of read from
/// the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseDirectories {
    pub versions: PathBuf,
    pub staging: PathBuf,
    pub locks: PathBuf,
    pub executable: PathBuf,
}

impl BaseDirectories {
    /// `installer.ts:115-132`.
    pub fn from_roots(
        data_home: &Path,
        cache_home: &Path,
        state_home: &Path,
        user_bin: &Path,
        platform: &str,
    ) -> Self {
        BaseDirectories {
            versions: data_home.join("claude").join("versions"),
            staging: cache_home.join("claude").join("staging"),
            locks: state_home.join("claude").join("locks"),
            executable: user_bin.join(get_binary_name(platform)),
        }
    }

    /// `installer.ts:832` -- `dirname(dirs.executable)`.
    pub fn local_bin_dir(&self) -> PathBuf {
        self.executable
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }
}

/// `installer.ts:134` -- a version file or the installed executable only counts
/// when it is a non-empty regular file. Legacy then calls `access(X_OK)`, which
/// on Windows passes for any readable file (executability is the `.exe`
/// extension), so type + size is the whole Windows rule.
pub fn is_possible_claude_binary(file_path: &Path) -> bool {
    match fs::metadata(file_path) {
        Ok(metadata) => metadata.is_file() && metadata.len() > 0,
        Err(_) => false,
    }
}

/// Compare two files byte-for-byte without trusting their sizes or loading the
/// entire executable into memory. Symbolic links are rejected before opening
/// either file. A metadata or read failure is returned to the caller so an
/// unreadable candidate is never mistaken for an identical image.
pub fn files_have_same_contents(left_path: &Path, right_path: &Path) -> io::Result<bool> {
    for path in [left_path, right_path] {
        if fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("symbolic link is not a regular file: {}", path.display()),
            ));
        }
    }
    let mut left = fs::File::open(left_path)?;
    let mut right = fs::File::open(right_path)?;
    if left.metadata()?.len() != right.metadata()?.len() {
        return Ok(false);
    }
    let mut left_buffer = [0u8; 64 * 1024];
    let mut right_buffer = [0u8; 64 * 1024];
    loop {
        let left_len = read_file_chunk(&mut left, &mut left_buffer)?;
        let right_len = read_file_chunk(&mut right, &mut right_buffer)?;
        if left_len != right_len || left_buffer[..left_len] != right_buffer[..right_len] {
            return Ok(false);
        }
        if left_len == 0 {
            return Ok(true);
        }
    }
}

fn read_file_chunk(file: &mut fs::File, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// `installer.ts:490` -- `versionIsAvailable` is the same check on the version
/// file, which exists as a 0-byte placeholder before the download lands.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn version_is_available(install_path: &Path) -> bool {
    is_possible_claude_binary(install_path)
}

/// `installer.ts:623` -- `rmdir` only: a symlink (ENOTDIR), a populated bin
/// directory (ENOTEMPTY) and a missing path (ENOENT) are the normal outcomes
/// and stay silent; anything else is a debug line. Windows reports a plain file
/// as `ERROR_DIRECTORY` (267).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remove_directory_if_empty(path: &Path, log: &dyn Fn(&str)) {
    match fs::remove_dir(path) {
        Ok(()) => log(&format!("Removed empty directory at {}", path.display())),
        Err(error) => {
            let expected = matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::DirectoryNotEmpty
            ) || error.raw_os_error() == Some(267);
            if !expected {
                log(&format!(
                    "Could not remove directory at {}: {}",
                    path.display(),
                    io_error_text(&error)
                ));
            }
        }
    }
}

/// `installer.ts:639-723` -- the Windows arm of `updateSymlink`: the executable
/// is a copy, not a link. Byte-identical files skip the copy;
/// otherwise a running `.exe` is renamed to `{exe}.old.{now}`, the new file is
/// copied in and verified, and a failed copy or verification restores the old
/// one. Returns whether a verified copy happened; every failure is a log line
/// plus `false`, as legacy's outer catch reports it. The caller's validation
/// produces the user-facing error.
pub fn update_executable(
    executable_path: &Path,
    target_path: &Path,
    now_ms: i64,
    log_error: &dyn Fn(&str),
) -> bool {
    let failure = |detail: &str| {
        log_error(&format!(
            "Failed to copy executable from {} to {}: {detail}",
            target_path.display(),
            executable_path.display()
        ));
    };
    if let Some(parent) = executable_path.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            failure(&io_error_text(&error));
            return false;
        }
    }
    match fs::symlink_metadata(executable_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            failure("destination is a symbolic link");
            return false;
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return finish_executable_copy(
                executable_path,
                target_path,
                None,
                fs::copy(target_path, executable_path),
                log_error,
            );
        }
        Err(error) => {
            failure(&io_error_text(&error));
            return false;
        }
    }
    match files_have_same_contents(executable_path, target_path) {
        Ok(true) => return false,
        Ok(false) => {}
        Err(error) => {
            failure(&io_error_text(&error));
            return false;
        }
    }
    let old_path = PathBuf::from(format!("{}.old.{now_ms}", executable_path.display()));
    if let Err(error) = fs::rename(executable_path, &old_path) {
        failure(&io_error_text(&error));
        return false;
    }
    finish_executable_copy(
        executable_path,
        target_path,
        Some(&old_path),
        fs::copy(target_path, executable_path),
        log_error,
    )
}

fn finish_executable_copy(
    executable_path: &Path,
    target_path: &Path,
    old_path: Option<&Path>,
    copy_result: io::Result<u64>,
    log_error: &dyn Fn(&str),
) -> bool {
    let verified = copy_result.and_then(|_| {
        if files_have_same_contents(executable_path, target_path)? {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Copied executable does not match source",
            ))
        }
    });
    let Err(error) = verified else {
        if let Some(old_path) = old_path {
            // A still-running image cannot be deleted on Windows; the startup
            // sweep (`cleanup_windows_old_executables`) collects the rest.
            let _ = fs::remove_file(old_path);
        }
        return true;
    };
    log_error(&format!(
        "Failed to copy executable from {} to {}: {}",
        target_path.display(),
        executable_path.display(),
        io_error_text(&error)
    ));
    // A failed copy may leave a partial file. Windows rename cannot replace
    // that file, so remove it before restoring the previous executable.
    if let Err(cleanup_error) = fs::remove_file(executable_path) {
        if cleanup_error.kind() != io::ErrorKind::NotFound {
            log_error(&format!(
                "Could not remove unverified executable at {}: {}",
                executable_path.display(),
                io_error_text(&cleanup_error)
            ));
            if let Some(old_path) = old_path {
                log_error(&format!(
                    "Previous executable retained at {}",
                    old_path.display()
                ));
            }
            return false;
        }
    }
    if let Some(old_path) = old_path {
        if let Err(restore_error) = fs::rename(old_path, executable_path) {
            log_error(&format!(
                "Failed to restore old executable from {} to {}: {}",
                old_path.display(),
                executable_path.display(),
                io_error_text(&restore_error)
            ));
        }
    }
    false
}

/// `path.resolve(dirname(link), target)` for a link target: lexical only, no
/// filesystem access (Node resolves `..` without following the path).
fn lexical_resolve(base: &Path, target: &Path) -> PathBuf {
    let joined = if target.is_absolute() {
        target.to_path_buf()
    } else {
        base.join(target)
    };
    let mut resolved = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other.as_os_str()),
        }
    }
    resolved
}

/// `installer.ts:1018` -- the version the installed executable resolves to, or
/// `None` when it is missing, is not a link, or points at something that is not
/// a Claude binary (an npm JS shim is not one).
pub fn version_from_symlink(symlink_path: &Path) -> Option<PathBuf> {
    let target = fs::read_link(symlink_path).ok()?;
    let base = symlink_path.parent().unwrap_or(Path::new(""));
    let absolute = lexical_resolve(base, &target);
    if is_possible_claude_binary(&absolute) {
        Some(absolute)
    } else {
        None
    }
}

/// `installer.ts:1033` -- the lock name is `{locks}/{basename(versionPath)}.lock`.
pub fn lock_file_path_for_version(locks_dir: &Path, version_path: &Path) -> PathBuf {
    let version_name = legacy_basename(&version_path.to_string_lossy());
    locks_dir.join(format!("{version_name}.lock"))
}

/// `installer.ts:1218-1252` -- staging entries older than the orphan window are
/// deleted wholesale; a missing staging directory is 0. Per-entry failures are
/// ignored (a concurrent installer may have removed them already).
pub fn cleanup_staging_dirs(
    staging_dir: &Path,
    now_ms: i64,
    orphan_age_ms: i64,
    log: &dyn Fn(&str),
) -> io::Result<usize> {
    let entries = match fs::read_dir(staging_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if unix_ms(modified) >= now_ms - orphan_age_ms {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            removed += 1;
            log(&format!(
                "Cleaned up old staging directory: {}",
                entry.file_name().to_string_lossy()
            ));
        }
    }
    Ok(removed)
}

/// `installer.ts:1356-1378` -- a version another process holds a live PID lock
/// on is protected from retention cleanup. Legacy runs this only when PID-based
/// locking is enabled; the caller applies that gate and splices the result into
/// [`cleanup_old_versions`]'s `extra_protected`.
pub fn protected_by_active_locks(
    versions: &[VersionFile],
    locks_dir: &Path,
    env: &LockEnv,
) -> Vec<PathBuf> {
    versions
        .iter()
        .filter(|file| is_lock_active(&lock_file_path_for_version(locks_dir, &file.path), env))
        .map(|file| resolved_path(&file.path))
        .collect()
}

/// `installer.ts:1345-1378` -- the whole protected set `cleanupOldVersions`
/// builds before it sorts: the running executable when it lives in the versions
/// directory, the version the installed executable resolves to, and every
/// version another process holds a live lock on. Pass the result as
/// [`cleanup_old_versions`]'s `extra_protected`.
pub fn version_cleanup_protected(
    dirs: &BaseDirectories,
    versions: &[VersionFile],
    current_exe: Option<&Path>,
    env: &LockEnv,
) -> Vec<PathBuf> {
    let mut protected = protected_version_paths(&dirs.versions, current_exe, &[]);
    if let Some(target) = version_from_symlink(&dirs.executable) {
        protected.push(target);
    }
    protected.extend(protected_by_active_locks(versions, &dirs.locks, env));
    protected
}

/// `installer.ts:81` -- `SetupMessage.type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SetupMessageType {
    Path,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Alias,
    Info,
    Error,
}

impl SetupMessageType {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(&self) -> &'static str {
        match self {
            SetupMessageType::Path => "path",
            SetupMessageType::Alias => "alias",
            SetupMessageType::Info => "info",
            SetupMessageType::Error => "error",
        }
    }
}

/// `installer.ts:81` -- one setup diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupMessage {
    pub message: String,
    pub user_action_required: bool,
    pub message_type: SetupMessageType,
}

/// Everything `checkInstall` reads from the ambient process, injected.
pub struct CheckInstallInput<'a> {
    pub force: bool,
    /// `process.env.DISABLE_INSTALLATION_CHECKS`.
    pub installation_checks_disabled: Option<&'a str>,
    /// `getCurrentInstallationType()`: `native`, `package-manager`,
    /// `npm-local`, `npm-global`, `development`, ...
    pub installation_type: &'a str,
    /// `config.installMethod`.
    pub config_install_method: Option<&'a str>,
    /// `installer.getPlatform()` -- the `win32-x64` namespace, not
    /// `src/utils/platform.ts`'s short names.
    pub platform: &'a str,
    pub dirs: &'a BaseDirectories,
    /// `process.env.PATH`.
    pub path_env: Option<&'a str>,
    /// `getShellConfigPaths()[getShellType()]`, for the Unix PATH hint.
    pub shell_config_path: Option<&'a str>,
    /// `homedir()`, abbreviated to `~` in that hint.
    pub home_dir: Option<&'a str>,
}

/// `path.resolve` is lexical: it folds `.`/`..` and repeated separators and
/// drops a trailing separator. Both operands are directory paths, so a
/// component-wise rewrite reproduces it without touching the filesystem. JS
/// compares Windows paths case-insensitively here, hence the ASCII lowercase.
fn normalize_path_for_compare(path: &str, is_windows: bool) -> String {
    let separator = if is_windows { '\\' } else { '/' };
    let mut root = String::new();
    let mut body = path;
    if is_windows
        && body.len() >= 2
        && body.as_bytes()[1] == b':'
        && body.as_bytes()[0].is_ascii_alphabetic()
    {
        root.push_str(&body[..2].to_ascii_uppercase());
        body = &body[2..];
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in body.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let joined = segments.join(&separator.to_string());
    let absolute = path.starts_with(['/', '\\']) || !root.is_empty();
    let normalized = match (root.is_empty(), absolute) {
        (true, true) => format!("{separator}{joined}"),
        (true, false) => joined,
        (false, _) => format!("{root}{separator}{joined}"),
    };
    if is_windows {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

/// `installer.ts:800-940` -- `checkInstall`: the setup diagnostics a user sees
/// when `installMethod` is native. Pure over the injected paths/env; the only
/// filesystem reads are the bin directory, the executable (or its link target)
/// and nothing else.
///
/// The Windows arm is selected by `platform.starts_with("win32")`, and on this
/// target `get_platform_string` can only produce `win32-<arch>` (`env.platform`
/// is `win32`/`darwin`), so a shipped Windows binary never reaches the Unix
/// hint below: no `~/.local/bin`, no shell-config file, no `export` line. That
/// arm stays for parity and is driven in tests through the platform string,
/// exactly like the Linux package-manager probes.
pub fn check_install(input: &CheckInstallInput) -> Vec<SetupMessage> {
    // Skip all installation checks if disabled via environment variable.
    if is_env_truthy(input.installation_checks_disabled) {
        return Vec::new();
    }
    // Dev builds must not warn because of a config left by a native install.
    if input.installation_type == "development" {
        return Vec::new();
    }
    let should_check_native = input.force
        || input.installation_type == "native"
        || input.config_install_method == Some("native");
    if !should_check_native {
        return Vec::new();
    }

    let dirs = input.dirs;
    let local_bin_dir = dirs.local_bin_dir();
    let is_windows = input.platform.starts_with("win32");
    let mut messages: Vec<SetupMessage> = Vec::new();
    let error = |message: String| SetupMessage {
        message,
        user_action_required: true,
        message_type: SetupMessageType::Error,
    };

    if !local_bin_dir.exists() {
        messages.push(error(format!(
            "installMethod is native, but directory {} does not exist",
            local_bin_dir.display()
        )));
    }

    if is_windows {
        // Windows keeps a copied executable, not a symlink.
        if !is_possible_claude_binary(&dirs.executable) {
            messages.push(error(format!(
                "installMethod is native, but claude command is missing or invalid at {}",
                dirs.executable.display()
            )));
        }
    } else {
        // readlink directly: ENOENT means missing, EINVAL means "exists but is
        // not a symlink", which falls back to the regular-binary check.
        match fs::read_link(&dirs.executable) {
            Ok(target) => {
                let absolute = lexical_resolve(&local_bin_dir, &target);
                if !is_possible_claude_binary(&absolute) {
                    messages.push(error(format!(
                        "Claude symlink points to missing or invalid binary: {}",
                        target.display()
                    )));
                }
            }
            Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => {
                messages.push(error(format!(
                    "installMethod is native, but claude command not found at {}",
                    dirs.executable.display()
                )));
            }
            Err(_) => {
                if !is_possible_claude_binary(&dirs.executable) {
                    messages.push(error(format!(
                        "{} exists but is not a valid Claude binary",
                        dirs.executable.display()
                    )));
                }
            }
        }
    }

    let bin_dir_text = local_bin_dir.to_string_lossy().into_owned();
    let expected = normalize_path_for_compare(&bin_dir_text, is_windows);
    let in_current_path = input
        .path_env
        .unwrap_or("")
        .split(if is_windows { ';' } else { ':' })
        .any(|entry| normalize_path_for_compare(entry, is_windows) == expected);

    if !in_current_path {
        let message = if is_windows {
            let windows_bin_path = bin_dir_text.replace('/', "\\");
            format!(
                "Native installation exists but {windows_bin_path} is not in your PATH. Add it by opening: System Properties → Environment Variables → Edit User PATH → New → Add the path above. Then restart your terminal."
            )
        } else {
            let display_path = match input.shell_config_path {
                Some(config_file) => match input.home_dir {
                    Some(home) if !home.is_empty() => config_file.replacen(home, "~", 1),
                    _ => config_file.to_string(),
                },
                None => "your shell config file".to_string(),
            };
            format!(
                "Native installation exists but ~/.local/bin is not in your PATH. Run:\n\necho 'export PATH=\"$HOME/.local/bin:$PATH\"' >> {display_path} && source {display_path}"
            )
        };
        messages.push(SetupMessage {
            message,
            user_action_required: true,
            message_type: SetupMessageType::Path,
        });
    }

    messages
}

/// `installer.ts:1048-1156` -- lock the running version, but only when the
/// executable lives inside the versions directory (a global npm or package
/// manager install is not ours to lock, and legacy treats a lock failure as
/// non-fatal). Legacy compares with `execPath.includes(versionsDir)`; the path
/// form is stricter only for a prefix that merely contains the directory name.
pub fn lock_current_version(
    dirs: &BaseDirectories,
    current_exe: &Path,
    env: &LockEnv,
) -> Option<PidLockGuard> {
    let executable = resolved_path(current_exe);
    if !executable.starts_with(resolved_path(&dirs.versions)) {
        return None;
    }
    let lock_file_path = lock_file_path_for_version(&dirs.locks, &executable);
    if let Some(parent) = lock_file_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    acquire_process_lifetime_lock(&executable, &lock_file_path, env)
}

/// `installer.ts:1171` -- `--force` bypasses a stale lock by unlinking it. Any
/// failure is a debug line: the caller tries to acquire the lock regardless.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn force_remove_lock(lock_file_path: &Path, log: &dyn Fn(&str)) {
    match fs::remove_file(lock_file_path) {
        Ok(()) => log(&format!(
            "Force-removed lock file at {}",
            lock_file_path.display()
        )),
        Err(error) => log(&format!(
            "Failed to force-remove lock file: {}",
            io_error_text(&error)
        )),
    }
}

/// `installer.ts:1446` -- an npm-managed target is a `.js` file or lives under
/// `node_modules`. A symlink is resolved first; a broken link or a missing path
/// is "not npm-managed" (legacy's caller catches the lstat throw and returns).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_npm_symlink(executable_path: &Path) -> bool {
    let metadata = match fs::symlink_metadata(executable_path) {
        Ok(metadata) => metadata,
        Err(_) => return false,
    };
    let target = if metadata.file_type().is_symlink() {
        fs::canonicalize(executable_path).unwrap_or_else(|_| executable_path.to_path_buf())
    } else {
        executable_path.to_path_buf()
    };
    let text = target.to_string_lossy();
    text.ends_with(".js") || text.contains("node_modules")
}

/// `installer.ts:1465` -- remove the native executable copy/link when switching
/// away from a native install, never an npm-managed one. A missing file is a
/// no-op.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remove_installed_symlink(executable: &Path, log: &dyn Fn(&str), log_error: &dyn Fn(&str)) {
    if is_npm_symlink(executable) {
        log(&format!(
            "Skipping removal of {} - appears to be npm-managed",
            executable.display()
        ));
        return;
    }
    match fs::remove_file(executable) {
        Ok(()) => log(&format!(
            "Removed claude symlink at {}",
            executable.display()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => log_error(&format!(
            "Failed to remove claude symlink: {}",
            io_error_text(&error)
        )),
    }
}

// ---------------------------------------------------------------------------
// download.ts — latest-version resolution (the head of the install chain)
// ---------------------------------------------------------------------------

/// `download.ts:25-26`. Retained under `#[cfg(test)]` only; production
/// CodeNess is source-only and must not query upstream GCS release buckets
/// (`update_command.rs`).
#[cfg(test)]
pub const GCS_BUCKET_URL: &str = "https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases";

/// The 30s text GET `getLatestVersionFromBinaryRepo` performs
/// (`download.ts:81-85`, `timeout: 30000, responseType: 'text'`).
#[cfg(test)]
pub trait VersionFetch {
    /// The response body, or the transport/status error text. Legacy records
    /// both network and non-2xx failures through the same axios rejection.
    fn get_text(&self, url: &str) -> Result<String, String>;
}

/// Cap version-file responses well above any semver string so an unexpected
/// endpoint cannot force unbounded memory allocation.
#[cfg(test)]
const MAX_VERSION_RESPONSE_BYTES: usize = 64 * 1024;

/// Blocking reqwest GET with the 30s deadline, redirects disabled, and a
/// bounded body read. Retained only under `#[cfg(test)]` because production
/// CodeNess is source-only and must not query upstream release buckets
/// (`update_command.rs`).
#[cfg(test)]
pub struct HttpVersionFetch;

#[cfg(test)]
impl VersionFetch for HttpVersionFetch {
    fn get_text(&self, url: &str) -> Result<String, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        let response = client.get(url).send().map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "Request failed with status code {}",
                response.status().as_u16()
            ));
        }
        let mut bytes = Vec::new();
        response
            .take((MAX_VERSION_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() > MAX_VERSION_RESPONSE_BYTES {
            return Err(format!(
                "Version response exceeds {MAX_VERSION_RESPONSE_BYTES} bytes"
            ));
        }
        String::from_utf8(bytes).map_err(|error| error.to_string())
    }
}

/// `download.ts:74-110` — `getLatestVersionFromBinaryRepo`: GET
/// `{baseUrl}/{channel}`, trim the body, and wrap any failure as
/// `Failed to fetch version from {url}: {message}`.
#[cfg(test)]
pub fn get_latest_version_from_binary_repo<F: VersionFetch + ?Sized>(
    fetch: &F,
    channel: &str,
    base_url: &str,
) -> Result<String, String> {
    let url = format!("{base_url}/{channel}");
    match fetch.get_text(&url) {
        Ok(text) => Ok(js_trim(&text).to_string()),
        Err(message) => Err(format!("Failed to fetch version from {url}: {message}")),
    }
}

/// JS `/^v?\d+\.\d+\.\d+(-\S+)?$/` (`download.ts:115`).
#[cfg(test)]
fn is_direct_version(value: &str) -> bool {
    let core = value.strip_prefix('v').unwrap_or(value);
    let (core, suffix) = match core.split_once('-') {
        Some((core, suffix)) => (core, Some(suffix)),
        None => (core, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    let numeric = parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    let suffix_ok =
        suffix.is_none_or(|suffix| !suffix.is_empty() && !suffix.chars().any(char::is_whitespace));
    numeric && suffix_ok
}

/// `download.ts:112-147` — `getLatestVersion`, the external (GCS) half. A
/// direct version passes through with its `v` stripped; `99.99.*` is reserved
/// for the smoke-test fixtures and rejected unless the build defines
/// `ALLOW_TEST_VERSIONS` (statically false in shipped builds). The
/// `USER_TYPE === 'ant'` Artifactory route is not reachable in this build
/// (`USER_TYPE` is never `ant`), so the GCS route is the whole Windows path.
#[cfg(test)]
pub fn get_latest_version<F: VersionFetch + ?Sized>(
    fetch: &F,
    channel_or_version: &str,
    allow_test_versions: bool,
) -> Result<String, String> {
    if is_direct_version(channel_or_version) {
        let normalized = channel_or_version
            .strip_prefix('v')
            .unwrap_or(channel_or_version);
        if normalized.starts_with("99.99.") && !allow_test_versions {
            return Err(format!(
                "Version {normalized} is not available for installation. Use 'stable' or 'latest'."
            ));
        }
        return Ok(normalized.to_string());
    }

    if channel_or_version != "stable" && channel_or_version != "latest" {
        return Err(format!(
            "Invalid channel: {channel_or_version}. Use 'stable' or 'latest'"
        ));
    }

    get_latest_version_from_binary_repo(fetch, channel_or_version, GCS_BUCKET_URL)
}

// ---------------------------------------------------------------------------
// packageManagers.ts
// ---------------------------------------------------------------------------

/// `src/utils/platform.ts:7` -- restricted to the identities this port can
/// observe. Legacy's `getPlatform()` returns `"windows"` at its second branch
/// on win32 (`src/utils/platform.ts:17-19`) and the port builds only on
/// Windows, so `"macos"`, `"wsl"` and `"linux"` are never produced here; they
/// fall into `Unknown` like any other foreign string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Unknown,
}

impl Platform {
    pub fn as_str(&self) -> &'static str {
        match self {
            Platform::Windows => "windows",
            Platform::Unknown => "unknown",
        }
    }

    pub fn from_str(value: &str) -> Platform {
        match value {
            "windows" => Platform::Windows,
            _ => Platform::Unknown,
        }
    }
}

/// `packageManagers.ts:11`. The macOS/Linux variants stay because
/// `update_command.rs` matches them and these strings are consumer-visible
/// (update notices). On a Windows host only `Winget`/`Mise`/`Asdf`/`Unknown`
/// can be produced; `get_package_manager_for` constructs the rest when driven
/// with a foreign platform string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    Homebrew,
    Winget,
    Pacman,
    Deb,
    Rpm,
    Apk,
    Mise,
    Asdf,
    Unknown,
}

impl PackageManager {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(&self) -> &'static str {
        match self {
            PackageManager::Homebrew => "homebrew",
            PackageManager::Winget => "winget",
            PackageManager::Pacman => "pacman",
            PackageManager::Deb => "deb",
            PackageManager::Rpm => "rpm",
            PackageManager::Apk => "apk",
            PackageManager::Mise => "mise",
            PackageManager::Asdf => "asdf",
            PackageManager::Unknown => "unknown",
        }
    }
}

/// `packageManagers.ts:29` -- the two `ID`/`ID_LIKE` fields; unreadable
/// `/etc/os-release` is `None` and callers fall through to exec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsRelease {
    pub id: String,
    pub id_like: Vec<String>,
}

/// Default source path (`packageManagers.ts:32`).
pub const DEFAULT_OS_RELEASE_PATH: &str = "/etc/os-release";

/// The ECMAScript `\s` set (`WhiteSpace` + `LineTerminator`). Rust's regex `\s` is
/// the Unicode `White_Space` property, which differs at U+0085 (in Rust's set,
/// not JS's); the ported regexes use this explicit class instead.
const JS_WS_CLASS: &str = "\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";

fn os_release_regexes() -> &'static (Regex, Regex) {
    static REGEXES: OnceLock<(Regex, Regex)> = OnceLock::new();
    REGEXES.get_or_init(|| {
        let id = Regex::new(&format!(
            "^ID=[\"']?([^{JS_WS_CLASS}]+?)[\"']?[{JS_WS_CLASS}]*$"
        ))
        .expect("os-release ID regex");
        let id_like = Regex::new(&format!("^ID_LIKE=[\"']?(.+?)[\"']?[{JS_WS_CLASS}]*$"))
            .expect("os-release ID_LIKE regex");
        (id, id_like)
    })
}

/// JS `/m` treats `\n`, `\r`, U+2028 and U+2029 as line terminators; the port
/// splits on all four and anchors per piece, which is exactly what `^`/`$`
/// with the `m` flag match.
fn split_js_lines(content: &str) -> impl Iterator<Item = &str> {
    content.split(['\n', '\r', '\u{2028}', '\u{2029}'])
}

/// `packageManagers.ts:29` -- first match wins per field; missing fields are
/// `''` / `[]`. `ID_LIKE` splits on a single space (no whitespace collapsing).
pub fn parse_os_release(content: &str) -> OsRelease {
    let (id_re, id_like_re) = os_release_regexes();
    let mut id = String::new();
    let mut id_like = Vec::new();
    let mut found_id = false;
    let mut found_like = false;
    for line in split_js_lines(content) {
        if !found_id {
            if let Some(captures) = id_re.captures(line) {
                id = captures[1].to_string();
                found_id = true;
            }
        }
        if !found_like {
            if let Some(captures) = id_like_re.captures(line) {
                id_like = captures[1].split(' ').map(str::to_string).collect();
                found_like = true;
            }
        }
        if found_id && found_like {
            break;
        }
    }
    OsRelease { id, id_like }
}

/// Read + parse `/etc/os-release` (lossy UTF-8, any failure -> `None`).
/// Callers pass the path so tests never depend on the host's real file.
pub fn read_os_release(path: &Path) -> Option<OsRelease> {
    let bytes = fs::read(path).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    Some(parse_os_release(&content))
}

/// `packageManagers.ts:45` -- the distro-family gate every Linux probe applies
/// before it execs anything.
pub fn is_distro_family(os_release: &OsRelease, families: &[&str]) -> bool {
    families.contains(&os_release.id.as_str())
        || os_release
            .id_like
            .iter()
            .any(|like| families.contains(&like.as_str()))
}

/// `packageManagers.ts:62` -- mise installs to `~/.local/share/mise/installs/`.
/// JS `/i` without `/u` folds ASCII only, so the port lowercases ASCII and
/// matches the lowercase pattern (Unicode lookalikes like U+216F stay put).
pub fn detect_mise(exec_path: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern =
        PATTERN.get_or_init(|| Regex::new(r"[/\\]mise[/\\]installs[/\\]").expect("mise pattern"));
    pattern.is_match(&exec_path.to_ascii_lowercase())
}

/// `packageManagers.ts:81` -- asdf installs to `~/.asdf/installs/`; the dot is
/// optional in the pattern (`\.?asdf`).
pub fn detect_asdf(exec_path: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN
        .get_or_init(|| Regex::new(r"[/\\]\.?asdf[/\\]installs[/\\]").expect("asdf pattern"));
    pattern.is_match(&exec_path.to_ascii_lowercase())
}

/// `packageManagers.ts:103` -- a Homebrew *cask* install (`/Caskroom/`), which
/// is what distinguishes it from an npm-global install under a Homebrew prefix.
/// macOS/Linux/WSL only, so Windows never matches.
pub fn detect_homebrew(platform: &str, exec_path: &str) -> bool {
    if platform != "macos" && platform != "linux" && platform != "wsl" {
        return false;
    }
    exec_path.contains("/Caskroom/")
}

fn winget_path_matches(exec_path: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(r"microsoft[/\\]winget[/\\](packages|links)").expect("winget pattern")
    });
    pattern.is_match(&exec_path.to_ascii_lowercase())
}

/// `packageManagers.ts:133` -- Windows only; `microsoft[/\\]winget[/\\]`
/// followed by `packages` or `links`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn detect_winget(platform: Platform, exec_path: &str) -> bool {
    platform == Platform::Windows && winget_path_matches(exec_path)
}

/// `execFileNoThrow(program, args, { timeout: 5000 })` + the legacy success
/// rule: exit code 0 with non-empty stdout, logged with the trimmed output.
fn query_package_owner(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[&str],
    label: &str,
    log: &dyn Fn(&str),
) -> bool {
    let result = runner.run(program, args, 5000);
    if result.code == 0 && !result.stdout.is_empty() {
        log(&format!(
            "Detected {label} installation: {}",
            js_trim(&result.stdout)
        ));
        return true;
    }
    false
}

/// `packageManagers.ts:167` -- Arch family first: on Debian `pacman` in PATH is
/// the game, not the package manager. An unreadable `/etc/os-release` is the
/// conservative fallthrough to the query.
pub fn detect_pacman(
    platform: &str,
    os_release: Option<&OsRelease>,
    exec_path: &str,
    runner: &dyn CommandRunner,
    log: &dyn Fn(&str),
) -> bool {
    if platform != "linux" {
        return false;
    }
    if let Some(os_release) = os_release {
        if !is_distro_family(os_release, &["arch"]) {
            return false;
        }
    }
    query_package_owner(runner, "pacman", &["-Qo", exec_path], "pacman", log)
}

/// `packageManagers.ts:200` -- `dpkg -S <execPath>`.
pub fn detect_deb(
    platform: &str,
    os_release: Option<&OsRelease>,
    exec_path: &str,
    runner: &dyn CommandRunner,
    log: &dyn Fn(&str),
) -> bool {
    if platform != "linux" {
        return false;
    }
    if let Some(os_release) = os_release {
        if !is_distro_family(os_release, &["debian"]) {
            return false;
        }
    }
    query_package_owner(runner, "dpkg", &["-S", exec_path], "deb", log)
}

/// `packageManagers.ts:233` -- `rpm -qf <execPath>`.
pub fn detect_rpm(
    platform: &str,
    os_release: Option<&OsRelease>,
    exec_path: &str,
    runner: &dyn CommandRunner,
    log: &dyn Fn(&str),
) -> bool {
    if platform != "linux" {
        return false;
    }
    if let Some(os_release) = os_release {
        if !is_distro_family(os_release, &["fedora", "rhel", "suse"]) {
            return false;
        }
    }
    query_package_owner(runner, "rpm", &["-qf", exec_path], "rpm", log)
}

/// `packageManagers.ts:267` -- `apk info --who-owns <execPath>`.
pub fn detect_apk(
    platform: &str,
    os_release: Option<&OsRelease>,
    exec_path: &str,
    runner: &dyn CommandRunner,
    log: &dyn Fn(&str),
) -> bool {
    if platform != "linux" {
        return false;
    }
    if let Some(os_release) = os_release {
        if !is_distro_family(os_release, &["alpine"]) {
            return false;
        }
    }
    query_package_owner(
        runner,
        "apk",
        &["info", "--who-owns", exec_path],
        "apk",
        log,
    )
}

/// Everything the package-manager detections need from the ambient process,
/// injected.
pub struct DetectionEnv<'a> {
    pub platform: Platform,
    /// `process.execPath || process.argv[0] || ''`.
    pub exec_path: String,
    /// The memoized `getOsRelease()` value: `None` when unreadable, which makes
    /// the Linux probes fall through to their exec (legacy's conservative arm).
    pub os_release: Option<OsRelease>,
    /// `execFileNoThrow`, used by the pacman/apk/deb/rpm probes.
    pub runner: &'a dyn CommandRunner,
    /// `logForDebugging`.
    pub log: &'a dyn Fn(&str),
}

/// `packageManagers.ts:302` -- the exact legacy order: homebrew, winget, mise,
/// asdf, pacman, apk, deb, rpm, unknown. `platform` is
/// `src/utils/platform.ts`'s `getPlatform()` string (`windows`/`macos`/`linux`/
/// `wsl`/`unknown`). Only the path arms can fire on a Windows host; the Linux
/// arms are gated here and driven through the injected runner.
pub fn get_package_manager_for(
    platform: &str,
    exec_path: &str,
    os_release: Option<&OsRelease>,
    runner: &dyn CommandRunner,
    log: &dyn Fn(&str),
) -> PackageManager {
    if detect_homebrew(platform, exec_path) {
        log(&format!("Detected Homebrew cask installation: {exec_path}"));
        return PackageManager::Homebrew;
    }
    if platform == "windows" && winget_path_matches(exec_path) {
        log(&format!("Detected winget installation: {exec_path}"));
        return PackageManager::Winget;
    }
    if detect_mise(exec_path) {
        log(&format!("Detected mise installation: {exec_path}"));
        return PackageManager::Mise;
    }
    if detect_asdf(exec_path) {
        log(&format!("Detected asdf installation: {exec_path}"));
        return PackageManager::Asdf;
    }
    if detect_pacman(platform, os_release, exec_path, runner, log) {
        return PackageManager::Pacman;
    }
    if detect_apk(platform, os_release, exec_path, runner, log) {
        return PackageManager::Apk;
    }
    if detect_deb(platform, os_release, exec_path, runner, log) {
        return PackageManager::Deb;
    }
    if detect_rpm(platform, os_release, exec_path, runner, log) {
        return PackageManager::Rpm;
    }
    PackageManager::Unknown
}

/// `packageManagers.ts:302` via [`DetectionEnv`]. `Platform` only carries the
/// identities this build can observe, so a Windows process reaches the same
/// answer legacy does; the foreign arms are reachable through
/// [`get_package_manager_for`].
pub fn get_package_manager(env: &DetectionEnv) -> PackageManager {
    get_package_manager_for(
        env.platform.as_str(),
        &env.exec_path,
        env.os_release.as_ref(),
        env.runner,
        env.log,
    )
}

/// `lodash memoize` equivalent for the final answer: one detection per
/// instance, however many calls arrive. Legacy's cache is per-process; the CLI
/// should own one detector.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PackageManagerDetector<'a> {
    env: &'a DetectionEnv<'a>,
    cached: std::cell::RefCell<Option<PackageManager>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<'a> PackageManagerDetector<'a> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(env: &'a DetectionEnv<'a>) -> Self {
        PackageManagerDetector {
            env,
            cached: std::cell::RefCell::new(None),
        }
    }

    pub fn get(&self) -> PackageManager {
        if let Some(cached) = *self.cached.borrow() {
            return cached;
        }
        let detected = get_package_manager(self.env);
        *self.cached.borrow_mut() = Some(detected);
        detected
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::{Cursor, Write as _};
    use std::net::TcpListener;
    use std::thread;

    struct AlwaysAliveProbe;

    impl ProcessProbe for AlwaysAliveProbe {
        fn is_running(&self, _pid: i64) -> bool {
            true
        }

        fn command_of(&self, _pid: i64) -> Option<String> {
            Some("claude.exe".to_string())
        }
    }

    struct StubVersionFetch {
        seen_urls: RefCell<Vec<String>>,
        result: Result<String, String>,
    }

    impl VersionFetch for StubVersionFetch {
        fn get_text(&self, url: &str) -> Result<String, String> {
            self.seen_urls.borrow_mut().push(url.to_string());
            self.result.clone()
        }
    }

    fn serve_single_http_response(response_bytes: Vec<u8>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(&response_bytes);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn process_lifetime_locks_acquire_release_and_drop() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = dir.path().join("1.0.0.exe");
        let v2 = dir.path().join("2.0.0.exe");
        let l1 = dir.path().join("1.0.0.lock");
        let l2 = dir.path().join("2.0.0.lock");
        let logs = RefCell::new(Vec::new());
        let log_fn = |msg: &str| logs.borrow_mut().push(msg.to_string());
        let probe = AlwaysAliveProbe;
        let env = LockEnv {
            probe: &probe,
            current_pid: 4242,
            current_exec_path: v1.display().to_string(),
            now_ms: 1_700_000_000_000,
            log: &log_fn,
            log_error: &log_fn,
        };

        let locks = ProcessLifetimeLocks::new();
        assert_eq!(locks.held_count(), 0);
        assert!(locks.acquire(&v1, &l1, &env));
        assert_eq!(locks.held_count(), 1);
        assert!(l1.exists());
        // Already held by our PID -> second acquire returns false and does not duplicate.
        assert!(!locks.acquire(&v1, &l1, &env));
        assert_eq!(locks.held_count(), 1);

        locks.release_all(&log_fn);
        assert_eq!(locks.held_count(), 0);
        assert!(!l1.exists());

        // Dropping the registry releases remaining locks.
        assert!(locks.acquire(&v2, &l2, &env));
        assert!(l2.exists());
        drop(locks);
        assert!(!l2.exists());
    }

    #[test]
    fn version_lock_reader_accepts_exact_limit_and_rejects_oversize_metadata() {
        let exact = vec![b'x'; MAX_VERSION_LOCK_FILE_BYTES as usize];
        assert_eq!(
            read_lock_bytes_bounded(
                Cursor::new(exact.clone()),
                exact.len() as u64,
                MAX_VERSION_LOCK_FILE_BYTES
            )
            .unwrap(),
            exact
        );

        struct NoRead;
        impl Read for NoRead {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                panic!("oversized lock metadata must reject without reading");
            }
        }
        assert!(
            read_lock_bytes_bounded(
                NoRead,
                MAX_VERSION_LOCK_FILE_BYTES + 1,
                MAX_VERSION_LOCK_FILE_BYTES
            )
            .is_err()
        );
    }

    #[test]
    fn version_lock_reader_stops_after_growth_sentinel_and_path_reader_ignores_sparse_oversize() {
        struct GrowingReader {
            remaining: usize,
            consumed: usize,
        }
        impl Read for GrowingReader {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let count = self.remaining.min(buffer.len());
                buffer[..count].fill(b'x');
                self.remaining -= count;
                self.consumed += count;
                Ok(count)
            }
        }
        let mut reader = GrowingReader {
            remaining: 128,
            consumed: 0,
        };
        assert!(read_lock_bytes_bounded(&mut reader, 1, 32).is_err());
        assert_eq!(reader.consumed, 33);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("version.lock");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_VERSION_LOCK_FILE_BYTES + 1).unwrap();
        assert!(read_lock_content(&path).is_none());
        assert_eq!(
            fs::metadata(path).unwrap().len(),
            MAX_VERSION_LOCK_FILE_BYTES + 1
        );
    }

    #[test]
    fn get_latest_version_routes_channels_and_direct_versions() {
        let fetch = StubVersionFetch {
            seen_urls: RefCell::new(Vec::new()),
            result: Ok(" \u{FEFF}2.3.4\r\n".to_string()),
        };

        assert_eq!(
            get_latest_version(&fetch, "v1.2.3-rc.1", false).unwrap(),
            "1.2.3-rc.1"
        );
        assert!(get_latest_version(&fetch, "99.99.1", false).is_err());
        assert_eq!(
            get_latest_version(&fetch, "99.99.1", true).unwrap(),
            "99.99.1"
        );
        assert!(get_latest_version(&fetch, "nightly", false).is_err());
        assert!(fetch.seen_urls.borrow().is_empty());

        assert_eq!(
            get_latest_version(&fetch, "stable", false).unwrap(),
            "2.3.4"
        );
        assert_eq!(
            fetch.seen_urls.borrow().as_slice(),
            &[format!("{GCS_BUCKET_URL}/stable")]
        );

        let failing = StubVersionFetch {
            seen_urls: RefCell::new(Vec::new()),
            result: Err("boom".to_string()),
        };
        let err =
            get_latest_version_from_binary_repo(&failing, "latest", "https://example.invalid")
                .unwrap_err();
        assert_eq!(
            err,
            "Failed to fetch version from https://example.invalid/latest: boom"
        );
    }

    #[test]
    fn http_version_fetch_refuses_redirects_and_caps_response_size() {
        let (ok_base, ok_server) = serve_single_http_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n 2.4.0\n".to_vec(),
        );
        let version =
            get_latest_version_from_binary_repo(&HttpVersionFetch, "stable", &ok_base).unwrap();
        assert_eq!(version, "2.4.0");
        ok_server.join().unwrap();

        let (redir_base, redir_server) = serve_single_http_response(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        );
        let redir_err = HttpVersionFetch
            .get_text(&format!("{redir_base}/stable"))
            .unwrap_err();
        assert!(
            redir_err.contains("302"),
            "expected redirect status failure, got: {redir_err}"
        );
        redir_server.join().unwrap();

        let oversized_body = vec![b'a'; MAX_VERSION_RESPONSE_BYTES + 128];
        let mut oversized_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            oversized_body.len()
        )
        .into_bytes();
        oversized_resp.extend_from_slice(&oversized_body);
        let (big_base, big_server) = serve_single_http_response(oversized_resp);
        let big_err = HttpVersionFetch
            .get_text(&format!("{big_base}/stable"))
            .unwrap_err();
        assert!(
            big_err.contains("exceeds"),
            "expected size-cap error, got: {big_err}"
        );
        big_server.join().unwrap();
    }
}

#[cfg(test)]
#[path = "../tests/native_installer_update_regressions.rs"]
mod update_regressions;
