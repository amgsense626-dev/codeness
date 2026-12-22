//! Memory consolidation ("auto dream") — pure decision core plus the wired
//! turn-end driver.
//!
//! Port of `src/services/autoDream/` (`autoDream.ts` 324 physical lines,
//! `config.ts` 21, `consolidationLock.ts` 140, `consolidationPrompt.ts` 65 =
//! 550 total). The gate pipeline, thresholds, and the consolidation prompt
//! are pure (env/clock/disk stay parameters); the lock functions below are
//! the faithful filesystem port of `consolidationLock.ts` (mtime-as-state,
//! PID-body reclaim, rollback) and [`AutoDreamRunner::run_turn`] is the
//! turn-end driver legacy calls from `src/query/stopHooks.ts:155`.
//!
//! ## WIRED (this round) — the production caller
//!
//! `ask_with_cancel` in the crate root (`rust/main.rs`) runs
//! [`AutoDreamRunner::run_turn`] at turn end
//! (main thread, `--bare` skipped — `stopHooks.ts:136-156`), resolving the
//! live gate inputs from merged settings + env (`autoDreamEnabled`,
//! `tengu_onyx_plover` from `cachedGrowthBookFeatures`, `CLAUDE_CODE_REMOTE`)
//! and the filesystem paths from `crate::prompt_memory` / the session store.
//! The fork itself is injected as [`DreamExecutor`]; main.rs supplies the
//! production implementation (a narrowly-scoped subagent run rooted at the
//! memory dir). Legacy's `registerDreamTask`/`completeDreamTask` UI registry
//! and `appendSystemMessage` have no Rust sink — recorded in the lane notes,
//! not faked.
//!
//! ## What the gates actually are
//!
//! `autoDream.ts:5-8` documents the order this file reproduces: time gate,
//! then session gate, then lock. The enabled gate runs ahead of all of them at
//! `autoDream.ts:128`.

use anyhow::Context;
use serde_json::Value;

/// `src/services/autoDream/autoDream.ts:56` — scan throttle window.
pub const SESSION_SCAN_INTERVAL_MS: i64 = 10 * 60 * 1000;

/// `src/services/autoDream/consolidationLock.ts:19` — stale past this even if
/// the holder PID is live (PID-reuse guard).
pub const HOLDER_STALE_MS: i64 = 60 * 60 * 1000;

/// `src/services/autoDream/consolidationLock.ts:16`
pub const LOCK_FILE_NAME: &str = ".consolidate-lock";
/// A consolidation lock stores only one decimal PID. Bound corrupt or
/// externally replaced lock files so stale-lock checks never allocate without
/// limit.
const MAX_CONSOLIDATION_LOCK_BYTES: u64 = 4 * 1024;

/// `src/services/autoDream/autoDream.ts:63-66` (`DEFAULTS`)
pub const DEFAULT_MIN_HOURS: f64 = 24.0;
/// `src/services/autoDream/autoDream.ts:65`
pub const DEFAULT_MIN_SESSIONS: f64 = 5.0;

/// `src/services/autoDream/autoDream.ts:76` — the GrowthBook flag name that
/// carries both the enabled bit and the scheduling knobs.
pub const FEATURE_GATE_NAME: &str = "tengu_onyx_plover";

/// `src/memdir/memdir.ts:34`
pub const ENTRYPOINT_NAME: &str = "MEMORY.md";
/// `src/memdir/memdir.ts:35`
pub const MAX_ENTRYPOINT_LINES: u32 = 200;
/// `src/memdir/memdir.ts:116-117`
pub const DIR_EXISTS_GUIDANCE: &str = "This directory already exists — write to it directly with the Write tool (do not run mkdir or check for its existence).";

/// Scheduling knobs, post-validation. `autoDream.ts:58-61`
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    pub min_hours: f64,
    pub min_sessions: f64,
}

impl Default for Thresholds {
    /// `autoDream.ts:63-66`
    fn default() -> Self {
        Thresholds {
            min_hours: DEFAULT_MIN_HOURS,
            min_sessions: DEFAULT_MIN_SESSIONS,
        }
    }
}

/// `src/services/autoDream/autoDream.ts:80-91` — per-field validation of the
/// `tengu_onyx_plover` payload. Legacy guards each field with
/// `typeof x === 'number' && Number.isFinite(x) && x > 0` precisely because
/// "GB cache can return stale wrong-type values" (`autoDream.ts:70-71`), so a
/// absent key, a non-number, a non-finite number, zero, and a negative all
/// fall back to the default independently. The two fields are validated
/// separately: `{minHours: 1}` yields `{1, 5}`, not `{1, 1}`.
///
/// Note on `Number.isFinite`: JSON (and therefore `serde_json::Value`) cannot
/// carry NaN or Infinity, so through this signature that clause is
/// structurally satisfied. It is still enforced, and `positive_finite_or`
/// below is exposed so the NaN/Infinity branch can be pinned by test.
pub fn thresholds_from_gb(gb: Option<&Value>) -> Thresholds {
    let field = |key: &str| -> Option<f64> {
        match gb?.get(key)? {
            Value::Number(n) => n.as_f64(),
            _ => None,
        }
    };
    Thresholds {
        min_hours: positive_finite_or(field("minHours"), DEFAULT_MIN_HOURS),
        min_sessions: positive_finite_or(field("minSessions"), DEFAULT_MIN_SESSIONS),
    }
}

/// The guard body shared by both fields of `autoDream.ts:80-91`.
pub fn positive_finite_or(raw: Option<f64>, default: f64) -> f64 {
    match raw {
        Some(v) if v.is_finite() && v > 0.0 => v,
        _ => default,
    }
}

/// `src/services/autoDream/config.ts:13-21`.
///
/// The user setting wins whenever it is *present* — including when it is
/// `Some(false)`, which suppresses a GrowthBook default of `true`. Only an
/// absent setting (`setting !== undefined`) falls through to the flag.
///
/// The fallthrough is `gb?.enabled === true`, a strict comparison against the
/// literal `true`. So a payload of `{"enabled": 1}`, `{"enabled": "true"}`, or
/// `{"enabled": null}` is *disabled*, not truthy-and-enabled. `gb` here is the
/// whole flag payload, matching the `{| enabled?: unknown |} | null` type at
/// `config.ts:16`.
pub fn is_auto_dream_enabled(setting: Option<bool>, gb: Option<&Value>) -> bool {
    if let Some(s) = setting {
        return s;
    }
    matches!(gb.and_then(|v| v.get("enabled")), Some(Value::Bool(true)))
}

/// Inputs to `src/services/autoDream/autoDream.ts:95-100`, each one already
/// resolved by the caller. Every predicate must hold; the legacy `if` chain
/// short-circuits in the listed order, which is unobservable here since none
/// of the four reads has a side effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GateInputs {
    /// `getKairosActive()` — `autoDream.ts:96`. KAIROS mode uses the disk-skill
    /// dream instead, so auto-dream stands down.
    pub kairos_active: bool,
    /// `getIsRemoteMode()` — `autoDream.ts:97`.
    pub remote_mode: bool,
    /// `isAutoMemoryEnabled()` — `autoDream.ts:98`.
    pub auto_memory_enabled: bool,
    /// `isAutoDreamEnabled()` — `autoDream.ts:99`.
    pub auto_dream_enabled: bool,
}

/// `src/services/autoDream/autoDream.ts:95-100`
pub fn gate_open(g: &GateInputs) -> bool {
    if g.kairos_active {
        return false;
    }
    if g.remote_mode {
        return false;
    }
    if !g.auto_memory_enabled {
        return false;
    }
    g.auto_dream_enabled
}

/// Which gate stopped a turn. The variants are in evaluation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum GateStop {
    /// `autoDream.ts:128` — `!force && !isGateOpen()`. Silent in legacy: it
    /// returns before the first `logForDebugging`, which is why a disabled
    /// install produces no `[autoDream]` line at all.
    Disabled,
    /// `autoDream.ts:141` — also silent.
    TimeGate,
    /// `autoDream.ts:145-150` — logs `[autoDream] scan throttle — …`.
    ScanThrottle,
    /// `autoDream.ts:166-171` — logs `[autoDream] skip — N sessions …`.
    SessionGate,
}

/// Everything past the gates that the forked-agent stage needs. The lock
/// acquire itself is an effect and is NOT modelled; `prior_mtime` is the value
/// legacy hands to `rollbackConsolidationLock` (`autoDream.ts:270`), and
/// `lock_acquired` says whether the caller must acquire it at
/// `autoDream.ts:182` or skip that per the force branch at `autoDream.ts:178`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FirePlan {
    /// `(Date.now() - lastAt) / 3_600_000`, `autoDream.ts:140`.
    pub hours_since: f64,
    /// Session count after the current-session exclusion at
    /// `autoDream.ts:163-165` (which is the caller's job — it needs
    /// `getSessionId()`).
    pub sessions_since: u64,
    pub prior_mtime: i64,
    pub lock_acquired: bool,
    /// `autoDream.ts:196` rounds this for `tengu_auto_dream_fired`.
    pub hours_since_reported: i64,
}

/// The single piece of state legacy threads between turns: `lastSessionScanAt`,
/// declared inside the closure at `src/services/autoDream/autoDream.ts:123`
/// and initialised to `0`, which is why the first turn of a process always
/// clears the throttle. Legacy keeps the whole runner in that closure
/// deliberately (`autoDream.ts:10-11`) so tests get a fresh one per
/// `beforeEach`; holding this struct per-session is the equivalent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScanState {
    pub last_session_scan_at_ms: i64,
}

/// The gate pipeline of `runAutoDream`, `src/services/autoDream/autoDream.ts:125-198`,
/// truncated at the point where it becomes effecting. Returns the stop reason
/// or the firing plan, and advances `scan` exactly where legacy assigns
/// `lastSessionScanAt = Date.now()` — at `autoDream.ts:151`, i.e. only after
/// the time gate has passed and the throttle has not.
///
/// `now_ms` is passed once. Legacy calls `Date.now()` three times in this
/// region (`autoDream.ts:140`, `:144`, `:151`) and could observe a skewed
/// arithmetic against an intervening tick; injecting one instant removes that
/// nondeterminism, and is the one place this port is *more* deterministic than
/// the spec.
///
/// `force` is `isForced()`, hardcoded `false` at `autoDream.ts:105-107` (it is
/// the ant-build-only test override the file describes at `:102-104`). It is
/// kept as a parameter so the force branch's distinct lock behaviour stays
/// pinned, but no external build can reach `force == true`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn evaluate_gates(
    now_ms: i64,
    last_consolidated_at_ms: i64,
    sessions_since: u64,
    thresholds: &Thresholds,
    gate_open: bool,
    force: bool,
    scan: &mut ScanState,
) -> Result<FirePlan, GateStop> {
    // `autoDream.ts:128`
    if !force && !gate_open {
        return Err(GateStop::Disabled);
    }

    // --- Time gate, `autoDream.ts:140-141` ---
    let hours_since = now_ms.saturating_sub(last_consolidated_at_ms) as f64 / 3_600_000.0;
    if !force && hours_since < thresholds.min_hours {
        return Err(GateStop::TimeGate);
    }

    // --- Scan throttle, `autoDream.ts:144-151` ---
    let since_scan_ms = now_ms.saturating_sub(scan.last_session_scan_at_ms);
    if !force && since_scan_ms < SESSION_SCAN_INTERVAL_MS {
        return Err(GateStop::ScanThrottle);
    }
    scan.last_session_scan_at_ms = now_ms;

    // --- Session gate, `autoDream.ts:166-171` ---
    if !force && (sessions_since as f64) < thresholds.min_sessions {
        return Err(GateStop::SessionGate);
    }

    // --- Lock, `autoDream.ts:177-190`. Under force the acquire is skipped and
    // the existing mtime is reused, so rollback becomes a no-op.
    let prior_mtime = if force {
        last_consolidated_at_ms
    } else {
        last_consolidated_at_ms // value the acquire would return; the acquire itself is an effect
    };
    Ok(FirePlan {
        hours_since,
        sessions_since,
        prior_mtime,
        lock_acquired: !force,
        hours_since_reported: math_round(hours_since),
    })
}

/// Faithful `Math.round`: JS rounds half towards **+infinity**, so
/// `Math.round(-2.5) === -2`, whereas `(-2.5f64).round()` is `-3` (half away
/// from zero). Reachable here because `hours_since` goes negative under clock
/// skew or a rollback that stamped a future mtime, and `autoDream.ts:196`
/// reports it through `Math.round`.
pub fn math_round(v: f64) -> i64 {
    if v.is_nan() {
        return 0; // JS gives NaN; there is no integer slot for it.
    }
    (v + 0.5).floor() as i64
}

/// `src/services/autoDream/consolidationPrompt.ts:10-64`.
///
/// Byte-exact against the real legacy export; see
/// `tests::prompt_matches_legacy_vectors`. The template's closing backtick sits
/// immediately after the `${extra}` interpolation
/// (`consolidationPrompt.ts:64`), so with empty `extra` the result ends at
/// "say so." with NO trailing newline.
///
/// `extra` is truthiness-tested in legacy (`extra ? … : ''`), and in JS an
/// all-whitespace string is truthy — so `"   "` DOES get the
/// "## Additional context" trailer. Only the empty string does not.
///
/// `extra` is built by the caller at `autoDream.ts:216-221` from
/// `getAutoMemPath()` / `getProjectDir()` / the scanned session IDs; this
/// function only formats.
pub fn build_consolidation_prompt(memory_root: &str, transcript_dir: &str, extra: &str) -> String {
    let entrypoint = ENTRYPOINT_NAME;
    let guidance = DIR_EXISTS_GUIDANCE;
    let max_entrypoint_lines = MAX_ENTRYPOINT_LINES;
    let max_entrypoint_utf16_units = crate::prompt_memory::MAX_ENTRYPOINT_UTF16_UNITS;
    let trailer = if extra.is_empty() {
        String::new()
    } else {
        format!("\n\n## Additional context\n\n{extra}")
    };
    format!(
        r#"# Dream: Memory Consolidation

You are performing a dream — a reflective pass over your memory files. Synthesize what you've learned recently into durable, well-organized memories so that future sessions can orient quickly.

Memory directory: `{memory_root}`
{guidance}

Session transcripts: `{transcript_dir}` (large JSONL files — grep narrowly, don't read whole files)

---

## Phase 1 — Orient

- `ls` the memory directory to see what already exists
- Read `{entrypoint}` to understand the current index
- Skim existing topic files so you improve them rather than creating duplicates
- If `logs/` or `sessions/` subdirectories exist (assistant-mode layout), review recent entries there

## Phase 2 — Gather recent signal

Look for new information worth persisting. Sources in rough priority order:

1. **Daily logs** (`logs/YYYY/MM/YYYY-MM-DD.md`) if present — these are the append-only stream
2. **Existing memories that drifted** — facts that contradict something you see in the codebase now
3. **Transcript search** — if you need specific context (e.g., "what was the error message from yesterday's build failure?"), grep the JSONL transcripts for narrow terms:
   `grep -rn "<narrow term>" {transcript_dir}/ --include="*.jsonl" | tail -50`

Don't exhaustively read transcripts. Look only for things you already suspect matter.

## Phase 3 — Consolidate

For each thing worth remembering, write or update a memory file at the top level of the memory directory. Use the memory file format and type conventions from your system prompt's auto-memory section — it's the source of truth for what to save, how to structure it, and what NOT to save.

Focus on:
- Merging new signal into existing topic files rather than creating near-duplicates
- Converting relative dates ("yesterday", "last week") to absolute dates so they remain interpretable after time passes
- Deleting contradicted facts — if today's investigation disproves an old memory, fix it at the source

## Phase 4 — Prune and index

Update `{entrypoint}` so it stays within {max_entrypoint_lines} lines and {max_entrypoint_utf16_units} UTF-16 code units. It's an **index**, not a dump — keep each entry on one line and aim for under ~150 characters: `- [Title](file.md) — one-line hook`. Never write memory content directly into it.

- Remove pointers to memories that are now stale, wrong, or superseded
- Demote verbose entries: if an index line is over ~150 characters, shorten it and move the detail into the topic file
- Add pointers to newly important memories
- Resolve contradictions — if two files disagree, fix the wrong one

---

Return a brief summary of what you consolidated, updated, or pruned. If nothing changed (memories are already tight), say so.{trailer}"#
    )
}

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

// Legacy `src/services/autoDream/consolidationLock.ts` moved onto the real
// filesystem, with `getAutoMemPath()` handed in as `memory_dir` (the caller
// resolves it through `crate::prompt_memory::resolve_memory_directories` —
// this module still reads no env and no settings, it just touches the disk
// now). The lock file's mtime IS `lastConsolidatedAt` (`:1`); the body is the
// holder's PID (`:52-55`).

/// Milliseconds since the Unix epoch, the unit every gate in this module works
/// in. `SystemTime` cannot go backwards on error here; an epoch failure yields
/// 0 the way `Date.now()` never does, so callers inject their own `now_ms` in
/// tests.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(millis_since_epoch)
        .unwrap_or(0)
}

fn millis_since_epoch(duration: std::time::Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// `consolidationLock.ts:29-36` — mtime of the lock file, 0 when absent or
/// unreadable.
pub fn read_last_consolidated_at(memory_dir: &Path) -> i64 {
    fs::metadata(memory_dir.join(LOCK_FILE_NAME))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(millis_since_epoch)
        .unwrap_or(0)
}

/// `consolidationLock.ts:46-84`. Returns the pre-acquire mtime on success (the
/// value a later rollback rewinds to; `mtimeMs ?? 0` at `:83`), or `None` when
/// blocked by a live holder or a lost write race. The stale-even-if-live check
/// is `:60` plus the PID liveness of `:61`, wired to
/// [`crate::native_installer::is_process_running`] — the ported
/// `genericProcessUtils.isProcessRunning` — so a crashed holder's lock is
/// reclaimed exactly as legacy does.
pub fn try_acquire_consolidation_lock(
    memory_dir: &Path,
    now_ms: i64,
    holder_pid: i64,
    is_running: impl Fn(i64) -> bool,
) -> Option<i64> {
    let path = memory_dir.join(LOCK_FILE_NAME);
    let stat = fs::metadata(&path).ok();
    let mtime_ms = stat
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok().map(millis_since_epoch));
    // `:50-58` — stat and body together, body parse tolerant: an unparseable
    // body reads as `undefined`, which falls to the reclaim branch below.
    let holder = read_consolidation_lock_pid(&path);
    if let Some(mtime) = mtime_ms {
        if now_ms.saturating_sub(mtime) < HOLDER_STALE_MS {
            // `:61` — a live PID under the stale window blocks; dead PID or
            // unparseable body reclaim. `is_process_running` applies the
            // PID <= 1 guard legacy's `Number.isFinite` does not need.
            if holder.is_some_and(|pid| pid > 1 && is_running(pid)) {
                return None;
            }
        }
    }
    // `:71` — the memory dir may not exist yet.
    fs::create_dir_all(memory_dir).ok()?;
    fs::write(&path, holder_pid.to_string()).ok()?;
    // `:75-81` — two reclaimers both write; the loser bails on re-read.
    if read_consolidation_lock_pid(&path) != Some(holder_pid) {
        return None;
    }
    Some(mtime_ms.unwrap_or(0))
}

/// Read a lock's decimal PID from one opened handle. The extra byte detects a
/// file that grew after its metadata was checked; an unreadable or malformed
/// lock keeps the legacy reclaim/verification behaviour.
fn read_consolidation_lock_pid(path: &Path) -> Option<i64> {
    let file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let bytes = read_consolidation_lock_bytes(file, metadata.len()).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    text.trim().parse::<i64>().ok()
}

fn read_consolidation_lock_bytes(
    mut reader: impl std::io::Read,
    initial_len: u64,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;

    if initial_len > MAX_CONSOLIDATION_LOCK_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "consolidation lock exceeds its size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(initial_len).unwrap_or(0));
    reader
        .by_ref()
        .take(MAX_CONSOLIDATION_LOCK_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONSOLIDATION_LOCK_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "consolidation lock grew past its size limit",
        ));
    }
    Ok(bytes)
}

/// `consolidationLock.ts:91-108` — rewind the mtime after a failed fork.
/// `prior_mtime == 0` restores the no-file state by unlinking; otherwise the
/// body is cleared (so this still-running process does not look like it holds)
/// and the mtime is set back.
pub fn rollback_consolidation_lock(memory_dir: &Path, prior_mtime: i64) {
    let path = memory_dir.join(LOCK_FILE_NAME);
    let result = (|| -> std::io::Result<()> {
        if prior_mtime == 0 {
            match fs::remove_file(&path) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        fs::write(&path, "")?;
        // `utimes` in Node takes seconds; `FileTimes::set_modified` takes a
        // SystemTime, which is the same wall-clock fact in a different unit.
        let when = UNIX_EPOCH + std::time::Duration::from_millis(prior_mtime.max(0) as u64);
        let file = fs::OpenOptions::new().write(true).open(&path)?;
        file.set_times(fs::FileTimes::new().set_modified(when))
    })();
    if let Err(error) = result {
        // Legacy only logs (`:104-107`): "next trigger delayed to minHours".
        eprintln!(
            "codeness: [autoDream] rollback failed: {error} — next trigger delayed to minHours"
        );
    }
}

/// `consolidationLock.ts:130-140` — the optimistic stamp used by a manual
/// `/dream`: best-effort write of the PID body (which moves the mtime to now).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn record_consolidation(memory_dir: &Path, holder_pid: i64) {
    fs::create_dir_all(memory_dir).ok();
    fs::write(memory_dir.join(LOCK_FILE_NAME), holder_pid.to_string()).ok();
}

/// `listSessionsTouchedSince` (`consolidationLock.ts:118-124`): session ids
/// whose transcript file was touched after `since_ms`. The Rust store is
/// `data_dir/sessions/<id>.json` (one flat directory, `SessionStore::new`),
/// so the scan walks that shape rather than legacy's per-project JSONL
/// candidates; `cwd`, when given, reproduces legacy's per-cwd project scoping
/// through each file's recorded `metadata.cwd` (a session whose workspace
/// moved counts as untouched in its old directory, which is legacy's
/// behaviour too). `exclude_session_id` is the caller-side current-session
/// filter at `autoDream.ts:163-165`. Nested transcript directories simply
/// contribute nothing (legacy treats that scan as a skip-gate where
/// undercounting is safe — `:115-117`).
pub fn sessions_touched_since(
    sessions_dir: &Path,
    since_ms: i64,
    exclude_session_id: Option<&str>,
    cwd: Option<&str>,
) -> Vec<String> {
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        if exclude_session_id == Some(stem.as_str()) {
            continue;
        }
        let touched = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(millis_since_epoch)
            .unwrap_or(0);
        if touched <= since_ms {
            continue;
        }
        if let Some(wanted) = cwd {
            let owned = read_session_cwd_bounded(&path)
                .ok()
                .flatten()
                .unwrap_or_default();
            let same = if cfg!(windows) {
                owned.eq_ignore_ascii_case(wanted)
            } else {
                owned == wanted
            };
            if !same {
                continue;
            }
        }
        ids.push(stem);
    }
    ids
}

const MAX_SESSION_CWD_SCAN_BYTES: u64 = crate::session::MAX_NATIVE_SESSION_BYTES;
use std::io::Read as _;

fn read_session_cwd_bounded(path: &Path) -> anyhow::Result<Option<String>> {
    read_session_cwd_bounded_with_limit(path, MAX_SESSION_CWD_SCAN_BYTES)
}

fn read_session_cwd_bounded_with_limit(
    path: &Path,
    max_bytes: u64,
) -> anyhow::Result<Option<String>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        anyhow::bail!("auto-dream session is not a regular file");
    }
    let bytes = read_session_bytes_bounded(file, metadata.len(), max_bytes)?;
    let text = String::from_utf8(bytes).context("auto-dream session is not valid UTF-8")?;
    let value: Value = serde_json::from_str(&text).context("invalid auto-dream session JSON")?;
    Ok(value
        .pointer("/metadata/cwd")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// Read at most `max_bytes + 1` from the already opened session handle. The
/// metadata size is only a precheck; the extra byte detects growth while the
/// file is being read. This mirrors the session store's bounded document read.
fn read_session_bytes_bounded(
    mut reader: impl std::io::Read,
    initial_len: u64,
    max_bytes: u64,
) -> anyhow::Result<Vec<u8>> {
    if initial_len > max_bytes {
        anyhow::bail!("auto-dream session exceeds its size limit");
    }
    let mut bytes = Vec::with_capacity(usize::try_from(initial_len).unwrap_or(0));
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        anyhow::bail!("auto-dream session grew past its size limit");
    }
    Ok(bytes)
}

#[cfg(test)]
mod session_scan_bounds_tests {
    use super::*;
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        remaining: usize,
        bytes_read: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(buffer.len());
            buffer[..count].fill(b'x');
            self.remaining -= count;
            self.bytes_read += count;
            Ok(count)
        }
    }

    #[test]
    fn auto_dream_session_scan_accepts_exact_path_limit_and_rejects_oversize() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session.json");
        const TEST_LIMIT: usize = 128;
        let mut exact = br#"{"metadata":{"cwd":"C:\\work"}}"#.to_vec();
        exact.resize(TEST_LIMIT, b' ');
        std::fs::write(&path, exact).unwrap();
        assert_eq!(
            read_session_cwd_bounded_with_limit(&path, TEST_LIMIT as u64)
                .unwrap()
                .as_deref(),
            Some("C:\\work")
        );
        let mut oversized = std::fs::read(&path).unwrap();
        oversized.push(b' ');
        fs::write(&path, oversized).unwrap();
        assert!(read_session_cwd_bounded_with_limit(&path, TEST_LIMIT as u64).is_err());
        assert!(path.exists());
    }

    #[test]
    fn auto_dream_session_reader_accepts_exact_limit_and_rejects_over_limit() {
        let exact = b"1234";
        assert_eq!(
            read_session_bytes_bounded(Cursor::new(exact), exact.len() as u64, 4).unwrap(),
            exact
        );

        assert!(read_session_bytes_bounded(Cursor::new(b"12345"), 5, 4).is_err());
    }

    #[test]
    fn auto_dream_session_reader_stops_after_one_growth_sentinel_byte() {
        let mut reader = CountingReader {
            remaining: 16,
            bytes_read: 0,
        };
        assert!(read_session_bytes_bounded(&mut reader, 1, 4).is_err());
        assert_eq!(reader.bytes_read, 5);
    }

    #[test]
    fn auto_dream_session_reader_rejects_oversized_metadata_without_reading() {
        let mut reader = CountingReader {
            remaining: 16,
            bytes_read: 0,
        };
        assert!(read_session_bytes_bounded(&mut reader, 5, 4).is_err());
        assert_eq!(reader.bytes_read, 0);
    }
}

/// The `extra` trailer the autoDream caller builds at `autoDream.ts:216-221`:
/// the read-only-Bash tool-constraint note plus the session-id list, passed to
/// [`build_consolidation_prompt`] verbatim. Byte-faithful to the template
/// literal, including its leading blank lines (the legacy string starts with a
/// newline pair right after the backtick at `:216`).
pub fn build_fire_extra(session_ids: &[String]) -> String {
    format!(
        "\n\n**Tool constraints for this run:** Bash is restricted to read-only commands (`ls`, `find`, `grep`, `cat`, `stat`, `wc`, `head`, `tail`, and similar). Anything that writes, redirects to a file, or modifies state will be denied. Plan your exploration with this in mind \u{2014} no need to probe.\n\nSessions since last consolidation ({}):\n{}",
        session_ids.len(),
        session_ids
            .iter()
            .map(|id| format!("- {id}"))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

// ---------------------------------------------------------------------------
// The turn-end driver — the wired production caller
// ---------------------------------------------------------------------------

/// One firing past every gate: the exact values legacy hands to
/// `registerDreamTask` + `runForkedAgent` (`autoDream.ts:204-233`).
#[derive(Debug, Clone)]
pub struct DreamFire {
    pub prompt: String,
    pub session_ids: Vec<String>,
    pub plan: FirePlan,
    /// `getAutoMemPath()` as the driver resolved it — the executor's child
    /// workspace root, the Rust stand-in for legacy's
    /// `createAutoMemCanUseTool` write confinement.
    pub memory_dir: PathBuf,
}

/// What a dream run produced. `Err` asks the driver to roll the lock back,
/// exactly like the `catch` at `autoDream.ts:258-271`.
pub trait DreamExecutor: Send + Sync {
    fn execute(&self, fire: &DreamFire) -> Result<(), String>;
}

/// Where a turn's auto-dream attempt stopped. The variants mirror legacy's
/// silent returns and the one log line each gate prints.
#[derive(Debug, Clone, PartialEq)]
pub enum DreamOutcome {
    /// Gates closed (or no executor installed): legacy returns before the
    /// first debug log, so a disabled install produces no `[autoDream]` line.
    Disabled,
    /// Time gate: `hours_since < min_hours` (`autoDream.ts:141`).
    TimeGate { hours_since: f64 },
    /// Scan throttle (`autoDream.ts:145-150`).
    ScanThrottle { since_scan_ms: i64 },
    /// Session gate (`autoDream.ts:166-171`).
    SessionGate { sessions_since: usize },
    /// The lock stayed held by a live process (`:189`).
    LockHeld,
    /// Every gate passed and the executor accepted the run.
    Fired { sessions_since: usize },
    /// The executor reported failure; the lock was rewound to `prior_mtime`.
    FailedRolledBack { prior_mtime: i64 },
}

/// Per-session state the driver threads between turns — legacy's closure-scoped
/// `lastSessionScanAt` inside `initAutoDream` (`autoDream.ts:123`).
#[derive(Clone, Default)]
pub struct AutoDreamRunner {
    pub scan: ScanState,
}

/// Everything the driver reads from the filesystem, as paths resolved by the
/// caller. `memory_dir` is `getAutoMemPath()`; `sessions_dir` is the Rust-native
/// session store (the legacy equivalent is the per-cwd transcript project dir —
/// see [`sessions_touched_since`]); `transcript_dir` is what the prompt
/// advertises for Phase 2 searching (`getProjectDir(getOriginalCwd())`).
/// `session_cwd` reproduces legacy's per-cwd project scoping on the flat Rust
/// store, and `current_session_id` is the exclusion at `autoDream.ts:163-165`.
pub struct DreamPaths<'a> {
    pub memory_dir: &'a Path,
    pub sessions_dir: &'a Path,
    pub transcript_dir: &'a Path,
    pub current_session_id: Option<&'a str>,
    pub session_cwd: Option<&'a str>,
}

impl AutoDreamRunner {
    /// The turn-end call legacy makes from `stopHooks.ts:155`
    /// (`executeAutoDream`) minus the forked-agent machinery, which is
    /// injected as [`DreamExecutor`]. Every filesystem read happens at the
    /// same point legacy performs it (after the enabled and time gates, so a
    /// disabled install touches nothing). `force` keeps the
    /// ant-build-only override branch of [`evaluate_gates`] testable; no
    /// production caller passes `true` (`autoDream.ts:105-107`).
    pub fn run_turn(
        &mut self,
        now_ms: i64,
        paths: &DreamPaths<'_>,
        thresholds: &Thresholds,
        gates_open: bool,
        force: bool,
        holder_pid: i64,
        is_running: impl Fn(i64) -> bool,
        executor: Option<&dyn DreamExecutor>,
    ) -> DreamOutcome {
        // `autoDream.ts:128` — a closed gate returns before any filesystem
        // work. An absent executor is treated the same way: nothing can fire,
        // and half-wiring (acquire a lock nobody will run under) would strand
        // the mtime.
        if (!force && !gates_open) || executor.is_none() {
            return DreamOutcome::Disabled;
        }

        let last_at = read_last_consolidated_at(paths.memory_dir);
        let hours_since = now_ms.saturating_sub(last_at) as f64 / 3_600_000.0;
        if !force && hours_since < thresholds.min_hours {
            return DreamOutcome::TimeGate { hours_since };
        }
        let since_scan_ms = now_ms.saturating_sub(self.scan.last_session_scan_at_ms);
        if !force && since_scan_ms < SESSION_SCAN_INTERVAL_MS {
            return DreamOutcome::ScanThrottle { since_scan_ms };
        }
        self.scan.last_session_scan_at_ms = now_ms;

        let session_ids = sessions_touched_since(
            paths.sessions_dir,
            last_at,
            paths.current_session_id,
            paths.session_cwd,
        );
        if !force && (session_ids.len() as f64) < thresholds.min_sessions {
            return DreamOutcome::SessionGate {
                sessions_since: session_ids.len(),
            };
        }

        // Lock: `autoDream.ts:177-190`. Under force the acquire is skipped and
        // the existing mtime is reused, so rollback is a no-op.
        let prior_mtime = if force {
            last_at
        } else {
            match try_acquire_consolidation_lock(paths.memory_dir, now_ms, holder_pid, is_running) {
                Some(prior) => prior,
                None => return DreamOutcome::LockHeld,
            }
        };

        let extra = build_fire_extra(&session_ids);
        let prompt = build_consolidation_prompt(
            &paths.memory_dir.to_string_lossy(),
            &paths.transcript_dir.to_string_lossy(),
            &extra,
        );
        let fire = DreamFire {
            prompt,
            plan: FirePlan {
                hours_since,
                sessions_since: session_ids.len() as u64,
                prior_mtime,
                lock_acquired: !force,
                hours_since_reported: math_round(hours_since),
            },
            session_ids,
            memory_dir: paths.memory_dir.to_path_buf(),
        };
        match executor.expect("checked above").execute(&fire) {
            Ok(()) => DreamOutcome::Fired {
                sessions_since: fire.plan.sessions_since as usize,
            },
            Err(_) => {
                rollback_consolidation_lock(paths.memory_dir, prior_mtime);
                DreamOutcome::FailedRolledBack { prior_mtime }
            }
        }
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::{
        DIR_EXISTS_GUIDANCE, ENTRYPOINT_NAME, MAX_ENTRYPOINT_LINES, build_consolidation_prompt,
    };

    #[test]
    fn consolidation_prompt_uses_the_shared_memory_index_limits() {
        let prompt = build_consolidation_prompt("E:/memory", "E:/transcripts", "");
        let expected_limit = format!(
            "within {MAX_ENTRYPOINT_LINES} lines and {} UTF-16 code units",
            crate::prompt_memory::MAX_ENTRYPOINT_UTF16_UNITS
        );

        assert!(prompt.contains(ENTRYPOINT_NAME));
        assert!(prompt.contains(DIR_EXISTS_GUIDANCE));
        assert!(prompt.contains(&expected_limit));
    }
}

#[cfg(test)]
mod consolidation_lock_read_bounds_tests {
    use super::{MAX_CONSOLIDATION_LOCK_BYTES, read_consolidation_lock_bytes};
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        remaining: usize,
        bytes_read: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(buffer.len());
            buffer[..count].fill(b'7');
            self.remaining -= count;
            self.bytes_read += count;
            Ok(count)
        }
    }

    #[test]
    fn consolidation_lock_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        let exact = vec![b'7'; MAX_CONSOLIDATION_LOCK_BYTES as usize];
        assert_eq!(
            read_consolidation_lock_bytes(Cursor::new(exact.clone()), exact.len() as u64).unwrap(),
            exact
        );

        let over = vec![b'7'; MAX_CONSOLIDATION_LOCK_BYTES as usize + 1];
        let error = read_consolidation_lock_bytes(Cursor::new(over), MAX_CONSOLIDATION_LOCK_BYTES)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn consolidation_lock_reader_stops_at_cap_plus_one_when_metadata_is_stale() {
        let mut reader = CountingReader {
            remaining: MAX_CONSOLIDATION_LOCK_BYTES as usize + 32,
            bytes_read: 0,
        };
        let error = read_consolidation_lock_bytes(&mut reader, 1).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(reader.bytes_read as u64, MAX_CONSOLIDATION_LOCK_BYTES + 1);
    }

    #[test]
    fn oversized_lock_metadata_is_rejected_without_reading() {
        let mut reader = CountingReader {
            remaining: 16,
            bytes_read: 0,
        };
        let error = read_consolidation_lock_bytes(&mut reader, MAX_CONSOLIDATION_LOCK_BYTES + 1)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(reader.bytes_read, 0);
    }
}
