//! Port of the PowerShell **parser value layer** that
//! [`super::powershell_security`] and the sibling PowerShell validators consume:
//! the `ParsedPowerShellCommand` / `ParsedCommandElement` / `ParsedStatement`
//! shapes from `src/utils/powershell/parser.ts`, plus the pure helpers
//! `getAllCommands`, `getAllCommandNames`, `hasCommandNamed`,
//! `getVariablesByScope`, `deriveSecurityFlags`, `commandHasArg`,
//! `commandHasArgAbbreviation`, `isPowerShellParameter`, `classifyCommandName`,
//! `stripModulePrefix`, `isNullRedirectionTarget` and the two constant tables
//! (`COMMON_ALIASES`, `PS_TOKENIZER_DASH_CHARS`).
//!
//! The parser seam (`parse_power_shell_command`) spawns PowerShell and runs a
//! bounded embedded script that walks the native AST and emits the same JSON
//! shape as the legacy `PARSE_SCRIPT_BODY` (`parser.ts:315`). This module owns
//! both that process seam and the **JSON → typed AST** transform
//! (`transformRawOutput` / `transformCommandAst` / `transformStatement` /
//! `mapElementType`) and every pure predicate downstream code runs over it.
//! Deserializing the pwsh JSON into [`PsParsed`] is therefore the integration
//! point: the shape is field-for-field the legacy `ParsedPowerShellCommand`.
//!
//! Faithfulness notes:
//!
//! * `COMMON_ALIASES` is built on `Object.create(null)` in TS (`parser.ts:1326`)
//!   specifically so names like `constructor` or `__toString` cannot resolve
//!   through the prototype chain. A Rust `HashMap` gives that property for
//!   free; the corpus pins it anyway.
//! * The TS map's *values* are canonical-case (`"Get-ChildItem"`); every caller
//!   lowercases after lookup. [`common_aliases`] stores them as written and
//!   [`resolve_alias`] returns the lowercased form, which is what the callers
//!   actually use.
//! * `deriveSecurityFlags` (`parser.ts:1728`) reads `parsed.variables`
//!   unconditionally — a parse-failed result still carries `variables: []`, so
//!   the flags are computable for every result.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use std::{env, thread};

// ============================================================================
// Value types — `parser.ts:17-197`
// ============================================================================

/// `PipelineElementType` (`parser.ts:17`) — the AST node kind of a pipeline
/// element.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum PipelineElementType {
    CommandAst,
    CommandExpressionAst,
    ParenExpressionAst,
}

/// `CommandElementType` (`parser.ts:27`) — the AST node kind of one command
/// element (name or argument).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum CommandElementType {
    ScriptBlock,
    SubExpression,
    ExpandableString,
    MemberInvocation,
    Variable,
    StringConstant,
    Parameter,
    Other,
}

/// `CommandElementChild` (`parser.ts:43`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PsCommandElementChild {
    pub r#type: CommandElementType,
    pub text: String,
}

/// `StatementType` (`parser.ts:52`). Unmapped raw types become
/// `UnknownStatementAst` — see [`map_statement_type`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub enum StatementType {
    PipelineAst,
    PipelineChainAst,
    AssignmentStatementAst,
    IfStatementAst,
    ForStatementAst,
    ForEachStatementAst,
    WhileStatementAst,
    DoWhileStatementAst,
    DoUntilStatementAst,
    SwitchStatementAst,
    TryStatementAst,
    TrapStatementAst,
    FunctionDefinitionAst,
    DataStatementAst,
    UnknownStatementAst,
}

/// `ParsedRedirection` (`parser.ts:100`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PsRedirection {
    pub operator: String,
    pub target: String,
    pub is_merging: bool,
}

/// `ParsedCommandElement` (`parser.ts:72`) — one command invocation inside a
/// pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PsCommandElement {
    pub name: String,
    pub name_type: String,
    pub element_type: PipelineElementType,
    pub args: Vec<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_types: Option<Vec<CommandElementType>>,
    /// Aligned with `args` (`children[i]` ↔ `args[i]` ↔ `elementTypes[i+1]`).
    /// `Some(vec![])` means "no children", which the legacy code represents as
    /// an absent key — see [`PsCommandElement::children_for`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<Option<Vec<PsCommandElementChild>>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirections: Option<Vec<PsRedirection>>,
}

impl PsCommandElement {
    /// The legacy optional `children` key: `None` when absent, otherwise the
    /// per-arg child lists (each possibly `None`).
    pub fn children_for(&self, index: usize) -> Option<&[PsCommandElementChild]> {
        self.children.as_ref()?.get(index)?.as_deref()
    }

    /// `elementTypes[i]` when present.
    pub fn element_type_at(&self, index: usize) -> Option<CommandElementType> {
        self.element_types.as_ref()?.get(index).copied()
    }
}

/// `ParsedStatement.securityPatterns` (`parser.ts:135`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PsSecurityPatterns {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_member_invocations: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_sub_expressions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_expandable_strings: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_script_blocks: Option<bool>,
}

/// `ParsedStatement` (`parser.ts:113`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PsStatement {
    pub statement_type: StatementType,
    pub commands: Vec<PsCommandElement>,
    pub redirections: Vec<PsRedirection>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested_commands: Option<Vec<PsCommandElement>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security_patterns: Option<PsSecurityPatterns>,
}

/// `ParsedVariable` (`parser.ts:146`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PsVariable {
    pub path: String,
    pub is_splatted: bool,
}

/// `ParseError` (`parser.ts:156`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsParseError {
    pub message: String,
    #[serde(rename = "errorId")]
    pub error_id: String,
}

/// `ParsedPowerShellCommand` (`parser.ts:164`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PsParsed {
    pub valid: bool,
    pub errors: Vec<PsParseError>,
    pub statements: Vec<PsStatement>,
    pub variables: Vec<PsVariable>,
    pub has_stop_parsing: bool,
    pub original_command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_literals: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_using_statements: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_script_requirements: Option<bool>,
}

impl PsParsed {
    /// The `valid: false` shape `makeInvalidResult` (`parser.ts:653`) builds:
    /// no statements, no variables, one error.
    pub fn invalid(command: &str, message: &str, error_id: &str) -> Self {
        Self {
            valid: false,
            errors: vec![PsParseError {
                message: message.to_string(),
                error_id: error_id.to_string(),
            }],
            statements: Vec::new(),
            variables: Vec::new(),
            has_stop_parsing: false,
            original_command: command.to_string(),
            type_literals: None,
            has_using_statements: None,
            has_script_requirements: None,
        }
    }
}

/// Parse a command with PowerShell's native `System.Management.Automation`
/// parser and return the same value shape as the legacy `parsePowerShellCommand`
/// helper.  The TypeScript implementation shells out to the same parser; doing
/// that here keeps the permission path AST backed on Windows while retaining a
/// conservative fallback on hosts without PowerShell.
///
/// The command is UTF-8/base64 encoded before it is embedded in the parser
/// script and the complete script is passed through `-EncodedCommand`.  This
/// prevents command text from becoming PowerShell source and avoids quoting
/// differences between PowerShell 5.1 and pwsh 7.  A bounded wait keeps a
/// broken host from stalling the permission loop indefinitely; the bound is
/// measured, not guessed — see [`DEFAULT_PARSE_TIMEOUT_MS`].
static POWERSHELL_PARSE_CACHE: OnceLock<std::sync::Mutex<HashMap<String, Option<PsParsed>>>> =
    OnceLock::new();

/// Concurrent parser spawns are capped at this.
///
/// Measured on this 20-core host, spawning N parses at once:
///
/// | N | slowest |
/// |---|---------|
/// | 2 | 5.8 s |
/// | 4 | 6.1 s |
/// | 8 | 10.4 s (re-measured warm: 25.2 s under sibling-process contention) |
/// | 16 | 21.5 s |
///
/// PowerShell 5.1 cold start is dominated by work the OS serialises (image
/// load, .NET JIT, the assembly/NGEN path), so past ~4 the spawns queue inside
/// the machine and *every* one gets slower — a fixed bound then starts killing
/// parses that would have succeeded.  Capping at the measured knee keeps the
/// queue from becoming the thing that overruns the bound; [`DEFAULT_PARSE_TIMEOUT_MS`]
/// is sized separately, for a cold *single* parse.
///
/// Past the knee the caller waits for a slot, and if none frees up within the
/// overall ceiling it gets `None`: the permission path then falls back to the
/// narrow lexical gate, which can only ever auto-allow *fewer* commands.  A
/// queue with no ceiling is the wrong shape here — it would stall the turn, and
/// raising the timeout instead would let one burst of 16 eat 20 s each.
const MAX_CONCURRENT_PARSERS: usize = 4;

/// Slot counter for [`MAX_CONCURRENT_PARSERS`].  `std::sync::Semaphore` is
/// still unstable on this toolchain (1.98), so this is the same thing built on
/// an atomic counter: decrement-to-take, restore-on-drop.  A take only happens
/// when the count is `> 0`, so it can never underflow past the cap.
static PARSER_SLOTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(MAX_CONCURRENT_PARSERS);

/// A held parser slot.  Release lives in `Drop`, so a panic anywhere in the
/// parse path cannot leak the slot and permanently starve the gate.
struct ParserPermit;

impl Drop for ParserPermit {
    fn drop(&mut self) {
        PARSER_SLOTS.fetch_add(1, std::sync::atomic::Ordering::Release);
    }
}

/// Take a parser slot, waiting up to `budget` for one.  Polls rather than
/// blocking: the wait has to stay interruptible by the caller's overall
/// deadline, which is shared with the spawn attempts.
fn acquire_parser_slot(budget: Duration) -> Option<ParserPermit> {
    use std::sync::atomic::Ordering;
    let until = Instant::now() + budget;
    loop {
        // Decrement only when the count is provably non-zero, so the counter can
        // never wrap to a huge value and let an unbounded number of spawns in.
        // `fetch_update` is the 1.98-compatible spelling of the method renamed
        // to `try_update` in 1.100; this crate's MSRV is 1.98.
        #[allow(deprecated)]
        let taken = PARSER_SLOTS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            if n > 0 { Some(n - 1) } else { None }
        });
        if taken.is_ok() {
            return Some(ParserPermit);
        }
        if Instant::now() >= until {
            return None;
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// One parser invocation may not exceed this.
///
/// Measured on this host (Windows PowerShell 5.1.26100.1882, no pwsh 7
/// installed — `where pwsh.exe` fails, so `candidate_executables` always falls
/// through to 5.1) with the SHIPPED script, extracted from this file and
/// spawned exactly as [`run_parser`] does:
///
/// | condition | samples | result |
/// |---|---|---|
/// | sequential, host recently used | 12 | 5097-5341 ms (median 5210) |
/// | first parse after 120 s idle | 1 | **10410 ms**, then 5699/5173/5213 |
/// | first parse after 90 s idle, 5 rounds | 5 | 9854 / 5198 / 5247 / 6597 / 5689 |
/// | 4 concurrent (the [`MAX_CONCURRENT_PARSERS`] cap) | 4 | slowest 5854 ms |
/// | 8 concurrent (past the cap, i.e. other processes contending) | 8 | slowest **25190 ms** |
/// | bare `powershell.exe -Command 1+1`, no script | 16 | 4956-12090 ms |
///
/// **Why 10 s was wrong, and why the value moved.** The previous calibration
/// ("10_000 ms is the measured worst case (7.2 s) with ~40% headroom") was taken
/// from the *sequential-after-use* row — a warm host. It was never checked
/// against a cold one. The idle-start rows above are the cold case, and of six
/// cold observations one exceeded 10 s outright (10410 ms) and one came within
/// 146 ms of it (9854 ms) — the bound sat *at* the observed worst cold start
/// instead of above it, so a healthy first parse after an idle gap was a coin
/// toss. That is not a parser failure and fail-closed was never meant to describe
/// one; a bound that rejects correct behaviour just trains everyone to read the
/// red as weather. The `cargo seam test` row is the same experiment through the
/// real binary: 2 of 10 alone-runs red, each with the timeout kind, none with a
/// parser error.
///
/// 15_000 ms is the cold p-max (10.4 s) plus a 44% margin — the same margin the
/// old comment claimed, applied to the number that was actually the worst case.
/// Two things keep this fail-closed rather than loose:
///
/// * the ceiling is unchanged in SHAPE — one bound per attempt, two attempts, and
///   a slot wait sharing that same `bound * 2` deadline (see `overall_deadline`
///   below), so a caller can still never wait more than two bounds. Its VALUE
///   moves with the bound, though, and that is the real cost of this change: the
///   worst case on the permission path goes from 20 s to **30 s**. It is a worst
///   case reachable only by a host that spends two full bounds failing, and the
///   alternative was a 20 s ceiling that cut off healthy parses at 10 s; say so
///   if this bound is ever revisited upward again.
/// * the cap stays at 4, because the 25 s row is what happens PAST the cap. The
///   bound is sized for a cold single parse, not for a stampede; raising it to
///   cover 8-at-once would put the permission path 25 s from an answer, which is
///   the failure the cap exists to prevent.
///
/// Legacy's default is 5_000 ms (`parser.ts:207`) because its reference host has
/// a warm pwsh 7 at ~450 ms (`parser.ts:201`).  On a 5.1-only host that default
/// sits *below* the cold start — every parse times out, `None` comes back, and
/// the gate silently degrades to the argument-free lexical fallback.
///
/// The value is pinned by `documented_bound_clears_the_measured_cold_start`,
/// which fails if the bound is ever moved back below the cold p-max it was set
/// from.
const DEFAULT_PARSE_TIMEOUT_MS: u64 = 15_000;
/// The worst cold-start parse measured on this host (first real parse after a
/// 120 s idle gap, shipped script). The bound above is this number plus 44%; the
/// pin test compares the two so a future edit has to beat the measurement, not
/// just pick a smaller constant.
const MEASURED_COLD_START_P_MAX_MS: u64 = 10_410;

// The same pin as `documented_bound_clears_the_measured_cold_start`, at compile
// time: lowering the bound below what was actually measured now breaks the build
// rather than rotating reds through the next twelve gates.  This also serves as
// the production use of the measured constant.
const _: () = assert!(DEFAULT_PARSE_TIMEOUT_MS > MEASURED_COLD_START_P_MAX_MS);

/// Legacy reads `CLAUDE_CODE_PWSH_PARSE_TIMEOUT_MS` the same way
/// (`parser.ts:208-215`): a positive integer wins, anything else falls back.
fn parse_timeout() -> Duration {
    let raw = env::var("CODENESS_PWSH_PARSE_TIMEOUT_MS")
        .ok()
        .or_else(|| env::var("CLAUDE_CODE_PWSH_PARSE_TIMEOUT_MS").ok());
    if let Some(ms) = raw.and_then(|v| v.trim().parse::<u64>().ok())
        && ms > 0
    {
        return Duration::from_millis(ms);
    }
    Duration::from_millis(DEFAULT_PARSE_TIMEOUT_MS)
}

/// What the most recent failed parse attempt actually was, as a one-line
/// diagnosis.
///
/// This exists because `parse_power_shell_command` answers `None` to FIVE
/// different situations — no slot freed, the spawn failed, the host exited
/// non-zero, the host answered with nothing usable, and the host took too long
/// — and a single red seam test cannot be triaged from the word `None`.  On this
/// box the timeout kind was firing for ordinary Windows PowerShell COLD START, so
/// every real parser failure was reported in the same voice as host startup
/// noise.  Recording the kind makes the two distinguishable at a glance WITHOUT
/// changing what any caller sees: the value semantics, the retry policy and the
/// fail-closed `None` are all exactly as they were.
///
/// Last-failure (not first), because the seam makes up to two attempts per
/// candidate and it is the final one that produced the answer.
static LAST_PARSE_FAILURE: OnceLock<std::sync::Mutex<String>> = OnceLock::new();

fn record_parse_failure(detail: impl Into<String>) {
    let slot = LAST_PARSE_FAILURE.get_or_init(|| std::sync::Mutex::new(String::new()));
    // A poisoned lock here means a test panicked mid-write; the diagnosis is
    // diagnostic only, so take the value rather than lose it.
    if let Ok(mut guard) = slot.lock() {
        *guard = detail.into();
    }
}

/// The last recorded parse failure, or `"no failed attempt recorded"` before
/// anything has failed.  Read by the seam's own debug line and by the
/// fail-closed test panic.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn last_parse_failure() -> String {
    LAST_PARSE_FAILURE
        .get()
        .and_then(|slot| slot.lock().ok().map(|guard| guard.clone()))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "no failed attempt recorded".to_owned())
}

/// The executable that produced a usable parse, resolved at most once per
/// process.  `Some(path)` is the parser-backed verdict; `None` means no
/// candidate could even be spawned, so the process stops paying a failed spawn
/// per command.  Legacy memoizes exactly this decision
/// (`getCachedPowerShellPath`, `parser.ts:1156`; `powershellDetection.ts:65`),
/// including the negative one.
///
/// A candidate that spawns but times out or emits unusable JSON deliberately
/// leaves the verdict *unset*: legacy treats spawn/timeout/JSON failures as
/// transient and evicts them so a later call retries
/// (`TRANSIENT_ERROR_IDS`, `parser.ts:1267-1273`).
static PARSER_EXE: OnceLock<Option<String>> = OnceLock::new();

pub fn parse_power_shell_command(command: &str) -> Option<PsParsed> {
    let cache = POWERSHELL_PARSE_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.get(command) {
            return cached.clone();
        }
    }
    let parsed = parse_power_shell_command_uncached(command);
    // Legacy evicts transient failures and keeps deterministic ones
    // (`TRANSIENT_ERROR_IDS` + the post-resolve delete, `parser.ts:1263-1293`).
    // `None` here conflates two cases: "this host has no usable parser at all"
    // (`PARSER_EXE` settled to `None`, deterministic — caching it is the point)
    // and "this spawn timed out or answered unusably" (transient).  Caching the
    // transient kind would let one load spike degrade that command for the whole
    // process, and degrading to the argument-free lexical fallback is exactly
    // the silent failure this lane exists to make loud.
    let transient_none = parsed.is_none() && !matches!(PARSER_EXE.get(), Some(None));
    if !transient_none {
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 256 {
                guard.clear();
            }
            guard.insert(command.to_owned(), parsed.clone());
        }
    }
    parsed
}

/// Candidate order matches legacy: an explicit override, then `pwsh` (PowerShell
/// 7+, which is the fast path), then `powershell` (5.1).
fn candidate_executables() -> Vec<String> {
    let mut candidates = Vec::new();
    if let Ok(path) = env::var("CODENESS_POWERSHELL_PATH")
        && !path.trim().is_empty()
    {
        candidates.push(path);
    }
    if cfg!(windows) {
        candidates.extend(["pwsh.exe".to_owned(), "powershell.exe".to_owned()]);
    } else {
        candidates.extend(["pwsh".to_owned(), "powershell".to_owned()]);
    }
    candidates
}

/// `WINDOWS_ARGV_CAP`/`FIXED_ARGV_OVERHEAD`/`ENCODED_CMD_WRAPPER`/
/// `SAFETY_MARGIN` (`parser.ts:611-621`) and the two derived budgets
/// (`:622-641`). The unit on BOTH platforms is UTF-8 BYTES of the command
/// (`:626`, `:637`), which is the point of the gate: `command.chars().count()`
/// under-reports a CJK command by up to 3x and a too-long `-EncodedCommand`
/// overflows `CreateProcess`, yielding `valid:false` and silently degrading
/// every AST-based deny rule to ask (legacy "Finding #36", `:1140-1143`).
///
/// The Windows number is DERIVED, not hardcoded, and it is derived from *this
/// port's* script body (`POWERSHELL_PARSE_SCRIPT.chars().count()`), not from
/// legacy's literal `WINDOWS_MAX_COMMAND_LENGTH`. Legacy exports its own value
/// "for drift-guard tests" precisely because the subtraction of
/// `PARSE_SCRIPT_BODY.length` is body-dependent; this build ships a different
/// body, so copying legacy's constant would guard against the wrong drift. The
/// formula, the 200/100 margins and the 3/8·3/4 base64+UTF-16 arithmetic are
/// verbatim; the input is the one this spawn actually uses.
///
/// The derivation is also what a 4,500-byte hardcoded Windows limit gets wrong
/// in the other direction: legacy records (`:594-597`) that the old 4,500
/// assumed a ~6K body while the real body is ~11K, so the true ceiling was
/// ~1,850 and commands between those sizes passed the gate and then died in
/// `CreateProcess`.
const WINDOWS_ARGV_CAP: usize = 32_767;
const FIXED_ARGV_OVERHEAD: usize = 200;
/// `$EncodedCommand = ''` plus the newline the wrapper adds around the user
/// command's base64 (`ENCODED_CMD_WRAPPER`, `parser.ts:617`).
const ENCODED_CMD_WRAPPER: usize = "$EncodedCommand = ''\n".len();
const SAFETY_MARGIN: usize = 100;

/// The parse-script body length in JS `.length` terms (UTF-16 code units),
/// approximated by chars: the shipped script is ASCII, so the two agree, and
/// `debug_assert` below keeps that honest in tests.
fn parse_script_body_len() -> usize {
    static LEN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LEN.get_or_init(|| {
        let chars = POWERSHELL_PARSE_SCRIPT.chars().count();
        debug_assert_eq!(
            chars,
            POWERSHELL_PARSE_SCRIPT.encode_utf16().count(),
            "POWERSHELL_PARSE_SCRIPT gained a non-BMP character: JS \
             `body.length` counts UTF-16 units and would diverge from chars"
        );
        chars
    })
}

/// `MAX_COMMAND_LENGTH` (`parser.ts:638-641`) in UTF-8 bytes. This is legacy's
/// Windows branch; its non-Windows 4,500-byte constant is not ported.
pub fn max_command_length() -> usize {
    let script_chars_budget = (WINDOWS_ARGV_CAP.saturating_sub(FIXED_ARGV_OVERHEAD)) * 3 / 8;
    let cmd_b64_budget = script_chars_budget
        .saturating_sub(parse_script_body_len())
        .saturating_sub(ENCODED_CMD_WRAPPER);
    cmd_b64_budget * 3 / 4 - SAFETY_MARGIN
}

/// The pre-spawn length gate of `parseAndVerify` (`parser.ts:1144-1154`),
/// including its `CommandTooLong` payload. Kept as its own function so the
/// boundary is testable without a parser: a too-long command must be answered
/// deterministically BEFORE any candidate is spawned, and must NOT be
/// conflated with a spawn timeout — `parse_power_shell_command` caches
/// `Some(invalid)` (deterministic, like legacy's non-evicted `CommandTooLong`,
/// `parser.ts:1265`) while a timeout returns `None` and is deliberately not
/// cached.
fn command_too_long(command: &str) -> Option<PsParsed> {
    let max = max_command_length();
    let command_bytes = command.len();
    if command_bytes > max {
        return Some(PsParsed::invalid(
            command,
            &format!(
                "Command too long for parsing ({command_bytes} bytes). Maximum supported length is {max} bytes."
            ),
            "CommandTooLong",
        ));
    }
    None
}


























































 

fn parse_power_shell_command_uncached(command: &str) -> Option<PsParsed> {
    if command.trim().is_empty() {
        return Some(PsParsed::invalid(command, "No command provided", "NoInput"));
    }
    // Before encoding or spawning anything (legacy's order,
    // `parser.ts:1144` precedes `getCachedPowerShellPath()` at `:1156`).
    if let Some(too_long) = command_too_long(command) {
        return Some(too_long);
    }
    let encoded_command = BASE64.encode(command.as_bytes());
    let script = format!("$EncodedCommand = '{encoded_command}'\n{POWERSHELL_PARSE_SCRIPT}");
    let encoded_script = encode_utf16le_base64(&script);

    // Once a parser is known good, go straight to it; once the host is known
    // unable to spawn one at all, stop paying the cost.
    let list: Vec<String> = match PARSER_EXE.get() {
        Some(Some(exe)) => vec![exe.clone()],
        Some(None) => {
            record_parse_failure("NoParser: no candidate executable ever spawned");
            return None;
        }
        None => candidate_executables(),
    };

    let bound = parse_timeout();
    // ONE ceiling covers waiting for a slot *and* the spawn attempts, so the
    // total stall on the permission path is bounded at two `bound`s no matter
    // how many candidates or how much queueing is involved — legacy's worst case
    // is two attempts of one bound (`parser.ts:1193`) and this keeps that.
    // Queueing inside the same budget (rather than failing fast) is what makes
    // six seam tests, or a six-command turn, able to share four slots: the
    // stragglers get a slot when the leaders finish instead of returning `None`
    // and being read as a dead parser.
    let overall_deadline = Instant::now() + bound * 2;
    let budget_left = || overall_deadline.saturating_duration_since(Instant::now());
    let Some(_permit) = acquire_parser_slot(budget_left()) else {
        record_parse_failure(format!(
            "NoSlot: no free parser slot within {}ms ({} slots, {} candidates pending)",
            (bound * 2).as_millis(),
            MAX_CONCURRENT_PARSERS,
            list.len()
        ));
        if env::var("CODENESS_PWSH_PARSE_DEBUG").is_ok() {
            eprintln!(
                "[ps-parse] no free parser slot within {}ms",
                (bound * 2).as_millis()
            );
        }
        return None;
    };
    let mut any_spawned = false;
    // `list` is consumed by the loop below; the count is what the diagnosis says.
    let candidate_count = list.len();
    for executable in list {
        // Legacy spawns with one retry on timeout for exactly the reason the
        // numbers here show: a cold 5.1 spawn is ~4s and the parse work on top
        // is ~1.5-2.5s, so several concurrent parses sit near any bound and a
        // single load spike would otherwise lose the AST (`parser.ts:1182-1217`,
        // "A single retry absorbs transient load spikes").  Only a timeout is
        // retried — a clean non-zero exit is deterministic and repeating it just
        // doubles the stall.
        for _attempt in 0..2 {
            // No budget left under the overall ceiling: stop rather than spawn a
            // child that is killed on its first poll.
            let left = budget_left();
            if left.is_zero() {
                break;
            }
            let outcome = run_parser(&executable, &encoded_script, bound.min(left));
            if outcome.spawned {
                any_spawned = true;
            }
            if let Some(parsed) = outcome.parsed {
                let _ = PARSER_EXE.set(Some(executable));
                return Some(parsed);
            }
            record_parse_failure(format!(
                "{}: {executable} after {}ms (bound {}ms, {} candidate(s) tried)",
                if outcome.failure.is_empty() {
                    "Failed"
                } else {
                    outcome.failure
                },
                outcome.elapsed_ms,
                bound.min(left).as_millis(),
                candidate_count,
            ));
            if !outcome.timed_out {
                break;
            }
        }
    }
    if !any_spawned {
        record_parse_failure(format!(
            "NoCandidateSpawned: none of {candidate_count} candidate executable(s) could be \
             launched"
        ));
        let _ = PARSER_EXE.set(None);
    }
    None
}

/// What one attempt against one executable produced.  `spawned` separates "this
/// host has no such binary" (structural, cacheable) from "it ran and we could
/// not use the result" (transient, retryable).  `timed_out` drives legacy's
/// retry-once policy.
///
/// `failure` names the kind for every path that did NOT produce a parse, and
/// `elapsed_ms` is what the attempt actually took.  Neither changes the value
/// semantics — they exist so the caller can say which of the four `None` kinds
/// it got.  Before this, a cold-start timeout and a broken parse script were
/// byte-identical to the caller, and on a 5.1-only host the cold-start kind was
/// the common one, so the loud fail-closed panic in the seam tests was spent on
/// host startup and real parser failures passed unnoticed.
struct ParserAttempt {
    spawned: bool,
    timed_out: bool,
    parsed: Option<PsParsed>,
    failure: &'static str,
    elapsed_ms: u64,
}

fn run_parser(executable: &str, encoded_script: &str, bound: Duration) -> ParserAttempt {
    let started = Instant::now();
    let mut child = match Command::new(executable)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-NoLogo",
            "-EncodedCommand",
            encoded_script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            return ParserAttempt {
                spawned: false,
                timed_out: false,
                parsed: None,
                failure: "SpawnFailed",
                elapsed_ms: elapsed_ms(started),
            };
        }
    };
    let deadline = Instant::now() + bound;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let Ok(output) = child.wait_with_output() else {
                    return ParserAttempt {
                        spawned: true,
                        timed_out: false,
                        parsed: None,
                        failure: "NoOutput",
                        elapsed_ms: elapsed_ms(started),
                    };
                };
                if !status.success() {
                    // A script that cannot even parse exits non-zero.  Without a
                    // diagnostic this is indistinguishable from "no parser",
                    // which is how the broken `Trim` line stayed invisible for
                    // three rounds: report it when the operator asks.
                    if env::var("CODENESS_PWSH_PARSE_DEBUG").is_ok() {
                        eprintln!(
                            "[ps-parse] {executable} exited {}; stderr: {}",
                            code_of(&status),
                            String::from_utf8_lossy(&output.stderr).trim()
                        );
                    }
                    return ParserAttempt {
                        spawned: true,
                        timed_out: false,
                        parsed: None,
                        failure: "NonZeroExit",
                        elapsed_ms: elapsed_ms(started),
                    };
                }
                let text = String::from_utf8_lossy(&output.stdout);
                let json = match text.lines().rev().find(|line| !line.trim().is_empty()) {
                    Some(json) => json,
                    None => {
                        return ParserAttempt {
                            spawned: true,
                            timed_out: false,
                            parsed: None,
                            failure: "EmptyOutput",
                            elapsed_ms: elapsed_ms(started),
                        };
                    }
                };
                return match serde_json::from_str::<PsParsed>(json.trim()) {
                    Ok(parsed) => ParserAttempt {
                        spawned: true,
                        timed_out: false,
                        parsed: Some(parsed),
                        failure: "",
                        elapsed_ms: elapsed_ms(started),
                    },
                    Err(err) => {
                        if env::var("CODENESS_PWSH_PARSE_DEBUG").is_ok() {
                            eprintln!(
                                "[ps-parse] {executable} output did not match PsParsed: {err}; head: {}",
                                json.trim().chars().take(240).collect::<String>()
                            );
                        }
                        ParserAttempt {
                            spawned: true,
                            timed_out: false,
                            parsed: None,
                            failure: "InvalidJson",
                            elapsed_ms: elapsed_ms(started),
                        }
                    }
                };
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let waited = elapsed_ms(started);
                if env::var("CODENESS_PWSH_PARSE_DEBUG").is_ok() {
                    eprintln!(
                        "[ps-parse] {executable} timed out after {}ms (waited {waited}ms; \
                         the bound is DEFAULT_PARSE_TIMEOUT_MS unless overridden)",
                        bound.as_millis()
                    );
                }
                return ParserAttempt {
                    spawned: true,
                    timed_out: true,
                    parsed: None,
                    failure: "Timeout",
                    elapsed_ms: waited,
                };
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return ParserAttempt {
                    spawned: true,
                    timed_out: false,
                    parsed: None,
                    failure: "WaitFailed",
                    elapsed_ms: elapsed_ms(started),
                };
            }
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

fn code_of(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => code.to_string(),
        None => format!("signal {:?}", status),
    }
}

fn encode_utf16le_base64(value: &str) -> String {
    let mut bytes = Vec::with_capacity(value.encode_utf16().count() * 2);
    for unit in value.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    BASE64.encode(bytes)
}

// Keep this script deliberately data-only: it walks the native AST and emits
// the already-transformed PsParsed shape.  All security decisions remain in
// Rust (`derive_security_flags`, `powershell_security`, and the read-only
// allowlist), so parser output cannot grant permission by itself.
const POWERSHELL_PARSE_SCRIPT: &str = r#"
$Command = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($EncodedCommand))
$tokens = $null; $parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseInput($Command, [ref]$tokens, [ref]$parseErrors)
function ElementType($e) {
  if ($e -is [System.Management.Automation.Language.ScriptBlockExpressionAst]) { return 'ScriptBlock' }
  if ($e -is [System.Management.Automation.Language.SubExpressionAst] -or $e -is [System.Management.Automation.Language.ArrayExpressionAst] -or $e -is [System.Management.Automation.Language.ParenExpressionAst]) { return 'SubExpression' }
  if ($e -is [System.Management.Automation.Language.ExpandableStringExpressionAst]) { return 'ExpandableString' }
  if ($e -is [System.Management.Automation.Language.MemberExpressionAst] -or $e -is [System.Management.Automation.Language.InvokeMemberExpressionAst]) { return 'MemberInvocation' }
  if ($e -is [System.Management.Automation.Language.VariableExpressionAst]) { return 'Variable' }
  if ($e -is [System.Management.Automation.Language.StringConstantExpressionAst] -or $e -is [System.Management.Automation.Language.ConstantExpressionAst]) { return 'StringConstant' }
  if ($e -is [System.Management.Automation.Language.CommandParameterAst]) { return 'Parameter' }
  return 'Other'
}
function NameType($name) {
  if ($name -match '^[A-Za-z]+-[A-Za-z][A-Za-z0-9_]*$') { return 'cmdlet' }
  if ($name.Contains('.') -or $name.Contains('\') -or $name.Contains('/')) { return 'application' }
  return 'unknown'
}
function Children($e) {
  if ($null -ne $e.Argument) { return ,@(@{ type = (ElementType $e.Argument); text = $e.Argument.Extent.Text }) }
  return $null
}
function Redirections($rs) {
  $out = @()
  foreach ($r in @($rs)) {
    if ($r -is [System.Management.Automation.Language.FileRedirectionAst]) {
      $stream = [string]$r.FromStream
      $prefix = if ($stream -eq 'Error') { '2' } elseif ($stream -eq 'All') { '*' } else { '' }
      $op = $prefix + $(if ($r.Append) { '>>' } else { '>' })
      $out += [ordered]@{ operator = $op; target = $r.Location.Extent.Text; isMerging = $false }
    } elseif ($r -is [System.Management.Automation.Language.MergingRedirectionAst]) {
      $out += [ordered]@{ operator = '2>&1'; target = ''; isMerging = $true }
    }
  }
  return @($out)
}
function Command($c) {
  $elements = @($c.CommandElements)
  $name = if ($elements.Count -gt 0) { if ($null -ne $elements[0].Value -and ($elements[0] -is [System.Management.Automation.Language.StringConstantExpressionAst] -or $elements[0] -is [System.Management.Automation.Language.ExpandableStringExpressionAst])) { [string]$elements[0].Value } else { $elements[0].Extent.Text } } else { '' }
  $q = @([char]39, [char]34)
  if ($name.Length -gt 0 -and ($q -contains $name[0])) { $name = $name.Substring(1) }
  if ($name.Length -gt 0) { $z = $name.Length - 1; if ($q -contains $name[$z]) { $name = $name.Substring(0, $z) } }
  $args = @(); $types = @(); $children = @()
  foreach ($e in $elements) { $types += (ElementType $e) }
  if ($elements.Count -gt 1) {
    foreach ($e in $elements[1..($elements.Count - 1)]) {
      $args += if ($null -ne $e.Value) { [string]$e.Value } else { $e.Extent.Text }
      $children += ,(Children $e)
    }
  }
  $nameType = if ($name -match '[^\x00-\x7F]') { 'application' } else { NameType $name }
  [ordered]@{ name = $name; nameType = $nameType; elementType = 'CommandAst'; args = @($args); text = $c.Extent.Text; elementTypes = @($types); children = @($children); redirections = @(Redirections $c.Redirections) }
}
function Nested($node, $parent) {
  $out = @()
  foreach ($c in @($node.FindAll({ param($n) $n -is [System.Management.Automation.Language.CommandAst] }, $true))) {
    if ($null -ne $parent -and $c.Parent -eq $parent) { continue }
    $out += ,(Command $c)
  }
  return @($out)
}
function SecurityPatterns($node) {
  $p = [ordered]@{}
  foreach ($n in @($node.FindAll({ param($x) $x -is [System.Management.Automation.Language.MemberExpressionAst] -or $x -is [System.Management.Automation.Language.InvokeMemberExpressionAst] -or $x -is [System.Management.Automation.Language.SubExpressionAst] -or $x -is [System.Management.Automation.Language.ArrayExpressionAst] -or $x -is [System.Management.Automation.Language.ParenExpressionAst] -or $x -is [System.Management.Automation.Language.ExpandableStringExpressionAst] -or $x -is [System.Management.Automation.Language.ScriptBlockExpressionAst] }, $true))) {
    if ($n -is [System.Management.Automation.Language.MemberExpressionAst] -or $n -is [System.Management.Automation.Language.InvokeMemberExpressionAst]) { $p.hasMemberInvocations = $true }
    elseif ($n -is [System.Management.Automation.Language.SubExpressionAst] -or $n -is [System.Management.Automation.Language.ArrayExpressionAst] -or $n -is [System.Management.Automation.Language.ParenExpressionAst]) { $p.hasSubExpressions = $true }
    elseif ($n -is [System.Management.Automation.Language.ExpandableStringExpressionAst]) { $p.hasExpandableStrings = $true }
    elseif ($n -is [System.Management.Automation.Language.ScriptBlockExpressionAst]) { $p.hasScriptBlocks = $true }
  }
  if ($p.Count -gt 0) { return $p }
  return $null
}
function ExprCommand($e) {
  $elementType = if ($e -is [System.Management.Automation.Language.ParenExpressionAst]) { 'ParenExpressionAst' } else { 'CommandExpressionAst' }
  $inner = if ($e -is [System.Management.Automation.Language.CommandExpressionAst]) { $e.Expression } else { $e }
  [ordered]@{ name = $e.Extent.Text; nameType = 'unknown'; elementType = $elementType; args = @(); text = $e.Extent.Text; elementTypes = @((ElementType $inner)) }
}
function StatementCommand($s) {
  [ordered]@{ name = $s.Extent.Text; nameType = 'unknown'; elementType = 'CommandExpressionAst'; args = @(); text = $s.Extent.Text }
}
function StatementType($s) {
  $t = $s.GetType().Name
  $known = @('PipelineAst', 'PipelineChainAst', 'AssignmentStatementAst', 'IfStatementAst', 'ForStatementAst', 'ForEachStatementAst', 'WhileStatementAst', 'DoWhileStatementAst', 'DoUntilStatementAst', 'SwitchStatementAst', 'TryStatementAst', 'TrapStatementAst', 'FunctionDefinitionAst', 'DataStatementAst')
  if ($known -contains $t) { return $t }
  return 'UnknownStatementAst'
}
$statements = @()
$blocks = @($ast.BeginBlock, $ast.ProcessBlock, $ast.EndBlock, $ast.CleanBlock, $ast.DynamicParamBlock)
foreach ($block in $blocks) {
  if ($null -eq $block) { continue }
  foreach ($stmt in @($block.Statements)) {
    $commands = @(); $redirs = @(); $nested = @()
    if ($stmt -is [System.Management.Automation.Language.PipelineAst]) {
      foreach ($element in @($stmt.PipelineElements)) {
        if ($element -is [System.Management.Automation.Language.CommandAst]) { $commands += ,(Command $element) } else { $commands += ,(ExprCommand $element) }
        if ($element.Redirections) { $redirs += Redirections $element.Redirections }
      }
      $nested = Nested $stmt $stmt
      $redirs += Redirections ($stmt.FindAll({ param($n) $n -is [System.Management.Automation.Language.FileRedirectionAst] }, $true))
    } else {
      $commands += ,(StatementCommand $stmt)
      $nested = Nested $stmt $null
      $redirs = Redirections ($stmt.FindAll({ param($n) $n -is [System.Management.Automation.Language.FileRedirectionAst] }, $true))
    }
    $s = [ordered]@{ statementType = (StatementType $stmt); commands = @($commands); redirections = @($redirs); text = $stmt.Extent.Text }
    if ($nested.Count -gt 0) { $s.nestedCommands = @($nested) }
    $sp = SecurityPatterns $stmt; if ($null -ne $sp) { $s.securityPatterns = $sp }
    $statements += ,$s
  }
  if ($block.Traps) {
    foreach ($trap in $block.Traps) {
      $trapCommands = @(); $trapCommands += ,(StatementCommand $trap)
      $nested = Nested $trap $null
      $redirs = Redirections ($trap.FindAll({ param($n) $n -is [System.Management.Automation.Language.FileRedirectionAst] }, $true))
      $s = [ordered]@{ statementType = 'TrapStatementAst'; commands = @($trapCommands); redirections = @($redirs); text = $trap.Extent.Text }
      if ($nested.Count -gt 0) { $s.nestedCommands = @($nested) }
      $sp = SecurityPatterns $trap; if ($null -ne $sp) { $s.securityPatterns = $sp }
      $statements += ,$s
    }
  }
}
if ($ast.ParamBlock) {
  $pb = $ast.ParamBlock
  $pn = @()
  foreach ($c in @($pb.FindAll({ param($n) $n -is [System.Management.Automation.Language.CommandAst] }, $true))) { $pn += ,(Command $c) }
  $pr = Redirections ($pb.FindAll({ param($n) $n -is [System.Management.Automation.Language.FileRedirectionAst] }, $true))
  $ps = SecurityPatterns $pb
  if ($pn.Count -gt 0 -or $pr.Count -gt 0 -or $null -ne $ps) {
    $pbCommands = @(); $pbCommands += ,(StatementCommand $pb)
    $s = [ordered]@{ statementType = 'UnknownStatementAst'; commands = @($pbCommands); redirections = @($pr); text = $pb.Extent.Text }
    if ($pn.Count -gt 0) { $s.nestedCommands = @($pn) }
    if ($null -ne $ps) { $s.securityPatterns = $ps }
    $statements += ,$s
  }
}
$vars = @(); foreach ($v in @($ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.VariableExpressionAst] }, $true))) { $vars += ,@{ path = $v.VariablePath.ToString(); isSplatted = [bool]$v.Splatted } }
$types = @(); foreach ($t in @($ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.TypeExpressionAst] -or $n -is [System.Management.Automation.Language.TypeConstraintAst] }, $true))) { $types += ,$t.TypeName.FullName }
$stop = $false; foreach ($tok in @($tokens)) { if ($tok.Kind.ToString() -eq 'MinusMinus' -or ($tok.Kind.ToString() -eq 'Generic' -and ($tok.Text -replace '[–—―]','-') -eq '--%')) { $stop = $true; break } }
[ordered]@{ valid = ($parseErrors.Count -eq 0); errors = @($parseErrors | ForEach-Object { @{ message = $_.Message; errorId = $_.ErrorId } }); statements = @($statements); variables = @($vars); hasStopParsing = $stop; originalCommand = $Command; typeLiterals = @($types); hasUsingStatements = [bool]($ast.UsingStatements -and $ast.UsingStatements.Count -gt 0); hasScriptRequirements = [bool]($ast.ScriptRequirements) } | ConvertTo-Json -Depth 20 -Compress
"#;

/// `SecurityFlags` (`parser.ts:1303`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PsSecurityFlags {
    pub has_sub_expressions: bool,
    pub has_script_blocks: bool,
    pub has_splatting: bool,
    pub has_expandable_strings: bool,
    pub has_member_invocations: bool,
    pub has_assignments: bool,
    pub has_stop_parsing: bool,
}

// ============================================================================
// `mapStatementType` / `mapElementType` (`parser.ts:712`, `parser.ts:749`)
// ============================================================================

/// `mapStatementType`: the 15 named statement types, everything else
/// `UnknownStatementAst`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn map_statement_type(raw_type: &str) -> StatementType {
    match raw_type {
        "PipelineAst" => StatementType::PipelineAst,
        "PipelineChainAst" => StatementType::PipelineChainAst,
        "AssignmentStatementAst" => StatementType::AssignmentStatementAst,
        "IfStatementAst" => StatementType::IfStatementAst,
        "ForStatementAst" => StatementType::ForStatementAst,
        "ForEachStatementAst" => StatementType::ForEachStatementAst,
        "WhileStatementAst" => StatementType::WhileStatementAst,
        "DoWhileStatementAst" => StatementType::DoWhileStatementAst,
        "DoUntilStatementAst" => StatementType::DoUntilStatementAst,
        "SwitchStatementAst" => StatementType::SwitchStatementAst,
        "TryStatementAst" => StatementType::TryStatementAst,
        "TrapStatementAst" => StatementType::TrapStatementAst,
        "FunctionDefinitionAst" => StatementType::FunctionDefinitionAst,
        "DataStatementAst" => StatementType::DataStatementAst,
        _ => StatementType::UnknownStatementAst,
    }
}

/// `mapElementType`: raw .NET AST type name → our union. `expressionType`
/// re-dispatches `CommandExpressionAst` onto the wrapped expression.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn map_element_type(raw_type: &str, expression_type: Option<&str>) -> CommandElementType {
    match raw_type {
        "ScriptBlockExpressionAst" => CommandElementType::ScriptBlock,
        // ArrayExpressionAst is a sibling of SubExpressionAst, not a subclass;
        // both run arbitrary pipelines, so both map to SubExpression
        // (parser.ts:758).
        "SubExpressionAst" | "ArrayExpressionAst" | "ParenExpressionAst" => {
            CommandElementType::SubExpression
        }
        "ExpandableStringExpressionAst" => CommandElementType::ExpandableString,
        "InvokeMemberExpressionAst" | "MemberExpressionAst" => CommandElementType::MemberInvocation,
        "VariableExpressionAst" => CommandElementType::Variable,
        // ConstantExpressionAst covers numeric literals — inert, like a string.
        "StringConstantExpressionAst" | "ConstantExpressionAst" => {
            CommandElementType::StringConstant
        }
        "CommandParameterAst" => CommandElementType::Parameter,
        "CommandExpressionAst" => match expression_type {
            Some(inner) => map_element_type(inner, None),
            None => CommandElementType::Other,
        },
        _ => CommandElementType::Other,
    }
}

// ============================================================================
// `classifyCommandName` / `stripModulePrefix` (`parser.ts:800`, `parser.ts:814`)
// ============================================================================

/// `classifyCommandName` (`parser.ts:800`).
///
/// `/^[A-Za-z]+-[A-Za-z][A-Za-z0-9_]*$/` → cmdlet; otherwise any `.` `\` `/`
/// → application; otherwise unknown.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_command_name(name: &str) -> String {
    let bytes: Vec<char> = name.chars().collect();
    if is_cmdlet_shape(&bytes) {
        return "cmdlet".to_string();
    }
    if bytes.iter().any(|c| *c == '.' || *c == '\\' || *c == '/') {
        return "application".to_string();
    }
    "unknown".to_string()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_cmdlet_shape(chars: &[char]) -> bool {
    // ^[A-Za-z]+-        one or more ASCII letters, then a hyphen
    // [A-Za-z]           then a letter
    // [A-Za-z0-9_]*$     then letters / digits / underscores
    let mut i = 0usize;
    while i < chars.len() && chars[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == 0 {
        return false;
    }
    if i >= chars.len() || chars[i] != '-' {
        return false;
    }
    i += 1;
    if i >= chars.len() || !chars[i].is_ascii_alphabetic() {
        return false;
    }
    i += 1;
    while i < chars.len() {
        let c = chars[i];
        if !(c.is_ascii_alphabetic() || c.is_ascii_digit() || c == '_') {
            return false;
        }
        i += 1;
    }
    true
}

/// `stripModulePrefix` (`parser.ts:814`): `Microsoft.PowerShell.Utility\X` →
/// `X`, but file paths (drive letters, UNC, `.\`, `..\`) are left alone.
pub fn strip_module_prefix(name: &str) -> String {
    let idx = match name.rfind('\\') {
        Some(idx) => idx,
        None => return name.to_string(),
    };
    let chars: Vec<char> = name.chars().collect();
    let is_drive = chars.len() >= 2 && chars[0].is_ascii_alphabetic() && chars[1] == ':';
    if is_drive || name.starts_with("\\\\") || name.starts_with(".\\") || name.starts_with("..\\") {
        return name.to_string();
    }
    // substring(idx + 1) on the byte string.
    name[idx + 1..].to_string()
}

// ============================================================================
// `COMMON_ALIASES` (`parser.ts:1326`) and `PS_TOKENIZER_DASH_CHARS`
// (`parser.ts:1627`)
// ============================================================================

/// The alias table, stored exactly as the legacy object literal spells it:
/// lowercase alias key, canonical-case cmdlet value.
pub fn common_aliases() -> &'static HashMap<&'static str, &'static str> {
    static ALIASES: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    ALIASES.get_or_init(|| {
        let entries: &[(&str, &str)] = &[
            ("ls", "Get-ChildItem"),
            ("dir", "Get-ChildItem"),
            ("gci", "Get-ChildItem"),
            ("cat", "Get-Content"),
            ("type", "Get-Content"),
            ("gc", "Get-Content"),
            ("cd", "Set-Location"),
            ("sl", "Set-Location"),
            ("chdir", "Set-Location"),
            ("pushd", "Push-Location"),
            ("popd", "Pop-Location"),
            ("pwd", "Get-Location"),
            ("gl", "Get-Location"),
            ("gi", "Get-Item"),
            ("gp", "Get-ItemProperty"),
            ("ni", "New-Item"),
            ("mkdir", "New-Item"),
            // `md` is its own alias for mkdir; resolveToCanonical is single-hop.
            ("md", "New-Item"),
            ("ri", "Remove-Item"),
            ("del", "Remove-Item"),
            ("rd", "Remove-Item"),
            ("rmdir", "Remove-Item"),
            ("rm", "Remove-Item"),
            ("erase", "Remove-Item"),
            ("mi", "Move-Item"),
            ("mv", "Move-Item"),
            ("move", "Move-Item"),
            ("ci", "Copy-Item"),
            ("cp", "Copy-Item"),
            ("copy", "Copy-Item"),
            ("cpi", "Copy-Item"),
            ("si", "Set-Item"),
            ("rni", "Rename-Item"),
            ("ren", "Rename-Item"),
            ("ps", "Get-Process"),
            ("gps", "Get-Process"),
            ("kill", "Stop-Process"),
            ("spps", "Stop-Process"),
            ("start", "Start-Process"),
            ("saps", "Start-Process"),
            ("sajb", "Start-Job"),
            ("ipmo", "Import-Module"),
            ("echo", "Write-Output"),
            ("write", "Write-Output"),
            ("sleep", "Start-Sleep"),
            ("help", "Get-Help"),
            ("man", "Get-Help"),
            ("gcm", "Get-Command"),
            ("gsv", "Get-Service"),
            ("gv", "Get-Variable"),
            ("sv", "Set-Variable"),
            ("h", "Get-History"),
            ("history", "Get-History"),
            ("iex", "Invoke-Expression"),
            ("iwr", "Invoke-WebRequest"),
            ("irm", "Invoke-RestMethod"),
            ("icm", "Invoke-Command"),
            ("ii", "Invoke-Item"),
            ("nsn", "New-PSSession"),
            ("etsn", "Enter-PSSession"),
            ("exsn", "Exit-PSSession"),
            ("gsn", "Get-PSSession"),
            ("rsn", "Remove-PSSession"),
            ("cls", "Clear-Host"),
            ("clear", "Clear-Host"),
            ("select", "Select-Object"),
            ("where", "Where-Object"),
            ("foreach", "ForEach-Object"),
            ("%", "ForEach-Object"),
            ("?", "Where-Object"),
            ("measure", "Measure-Object"),
            ("ft", "Format-Table"),
            ("fl", "Format-List"),
            ("fw", "Format-Wide"),
            ("oh", "Out-Host"),
            ("ogv", "Out-GridView"),
            // Deliberately omitted (native-exe collisions on PS Core): sc, sort,
            // curl, wget — parser.ts:1421.
            ("ac", "Add-Content"),
            ("clc", "Clear-Content"),
            ("tee", "Tee-Object"),
            ("epcsv", "Export-Csv"),
            ("sp", "Set-ItemProperty"),
            ("rp", "Remove-ItemProperty"),
            ("cli", "Clear-Item"),
            ("epal", "Export-Alias"),
            ("sls", "Select-String"),
        ];
        entries.iter().copied().collect()
    })
}

/// `COMMON_ALIASES[lower]` — the canonical cmdlet name, lowercased the way
/// every legacy caller does it. `None` for an unknown key (never a
/// prototype-chain hit: `parser.ts:1323` uses `Object.create(null)`).
pub fn resolve_alias(lower_name: &str) -> Option<String> {
    common_aliases()
        .get(lower_name)
        .map(|target| target.to_lowercase())
}

/// `PS_TOKENIZER_DASH_CHARS` (`parser.ts:1627`) — the four characters
/// PowerShell's tokenizer treats as a parameter dash.
pub fn ps_tokenizer_dash_chars() -> [char; 4] {
    ['-', '\u{2013}', '\u{2014}', '\u{2015}']
}

/// `PS_TOKENIZER_DASH_CHARS.has(char)`.
pub fn is_tokenizer_dash(c: char) -> bool {
    ps_tokenizer_dash_chars().contains(&c)
}

// ============================================================================
// Command walkers (`parser.ts:1467`-`parser.ts:1602`)
// ============================================================================

/// `getAllCommandNames` (`parser.ts:1467`) — lowercased names of every command
/// and nested command in every statement, in walk order.
pub fn get_all_command_names(parsed: &PsParsed) -> Vec<String> {
    let mut names = Vec::new();
    for statement in &parsed.statements {
        for cmd in &statement.commands {
            names.push(cmd.name.to_lowercase());
        }
        if let Some(nested) = &statement.nested_commands {
            for cmd in nested {
                names.push(cmd.name.to_lowercase());
            }
        }
    }
    names
}

/// `getAllCommands` (`parser.ts:1486`).
pub fn get_all_commands(parsed: &PsParsed) -> Vec<&PsCommandElement> {
    let mut commands = Vec::new();
    for statement in &parsed.statements {
        for cmd in &statement.commands {
            commands.push(cmd);
        }
        if let Some(nested) = &statement.nested_commands {
            for cmd in nested {
                commands.push(cmd);
            }
        }
    }
    commands
}

/// `getAllRedirections` (`parser.ts:1507`) — statement-level plus the
/// redirections attached to nested commands.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_all_redirections(parsed: &PsParsed) -> Vec<&PsRedirection> {
    let mut out = Vec::new();
    for statement in &parsed.statements {
        for redir in &statement.redirections {
            out.push(redir);
        }
        if let Some(nested) = &statement.nested_commands {
            for cmd in nested {
                for redir in cmd.redirections.as_deref().unwrap_or(&[]) {
                    out.push(redir);
                }
            }
        }
    }
    out
}

/// `getVariablesByScope` (`parser.ts:1533`) — case-insensitive `scope:` prefix
/// filter on variable paths.
pub fn get_variables_by_scope<'a>(parsed: &'a PsParsed, scope: &str) -> Vec<&'a PsVariable> {
    let prefix = format!("{}:", scope.to_lowercase());
    parsed
        .variables
        .iter()
        .filter(|v| v.path.to_lowercase().starts_with(&prefix))
        .collect()
}

/// `hasCommandNamed` (`parser.ts:1545`) — the four-way match: same literal
/// name, command-is-alias-of-name, name-is-alias-of-command, or both resolve
/// to the same canonical cmdlet.
pub fn has_command_named(parsed: &PsParsed, name: &str) -> bool {
    let lower_name = name.to_lowercase();
    let canonical_from_alias = resolve_alias(&lower_name);

    for cmd_name in get_all_command_names(parsed) {
        if cmd_name == lower_name {
            return true;
        }
        let canonical = resolve_alias(&cmd_name);
        if canonical.as_deref() == Some(lower_name.as_str()) {
            return true;
        }
        if let Some(from_alias) = &canonical_from_alias {
            if &cmd_name == from_alias {
                return true;
            }
        }
        if let (Some(a), Some(b)) = (&canonical, &canonical_from_alias) {
            if a == b {
                return true;
            }
        }
    }
    false
}

/// `isSingleCommand` (`parser.ts:1594`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_single_command(parsed: &PsParsed) -> bool {
    match parsed.statements.first() {
        Some(stmt) if parsed.statements.len() == 1 => {
            stmt.commands.len() == 1
                && stmt
                    .nested_commands
                    .as_ref()
                    .is_none_or(|nested| nested.is_empty())
        }
        _ => false,
    }
}

/// `getPipelineSegments` (`parser.ts:1690`) — the identity: statements *are*
/// the segments.
pub fn get_pipeline_segments(parsed: &PsParsed) -> &[PsStatement] {
    &parsed.statements
}

/// `isNullRedirectionTarget` (`parser.ts:1703`).
pub fn is_null_redirection_target(target: &str) -> bool {
    let t = target.trim().to_lowercase();
    t == "$null" || t == "${null}"
}

/// `getFileRedirections` (`parser.ts:1713`) — non-merging, non-`$null` targets.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_file_redirections(parsed: &PsParsed) -> Vec<&PsRedirection> {
    get_all_redirections(parsed)
        .into_iter()
        .filter(|r| !r.is_merging && !is_null_redirection_target(&r.target))
        .collect()
}

// ============================================================================
// Argument predicates (`parser.ts:1608`, `parser.ts:1647`, `parser.ts:1663`)
// ============================================================================

/// `commandHasArg` (`parser.ts:1608`) — exact, case-insensitive arg match.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn command_has_arg(command: &PsCommandElement, arg: &str) -> bool {
    let lower_arg = arg.to_lowercase();
    command.args.iter().any(|a| a.to_lowercase() == lower_arg)
}

/// `isPowerShellParameter` (`parser.ts:1647`) — the AST element type wins when
/// present; otherwise a first-char check against the tokenizer dashes.
pub fn is_power_shell_parameter(arg: &str, element_type: Option<CommandElementType>) -> bool {
    match element_type {
        Some(t) => t == CommandElementType::Parameter,
        None => arg.chars().next().is_some_and(|c| is_tokenizer_dash(c)),
    }
}

/// `commandHasArgAbbreviation` (`parser.ts:1663`).
///
/// For each arg: strip a colon-bound value (`indexOf(':', 1)`, so a leading
/// colon is not a split point), strip backtick escapes, lowercase, then accept
/// when the arg is an unambiguous prefix — `lower.startsWith(min) &&
/// full.startsWith(lower) && lower.len() <= full.len()`.
pub fn command_has_arg_abbreviation(
    command: &PsCommandElement,
    full_param: &str,
    min_prefix: &str,
) -> bool {
    let lower_full = full_param.to_lowercase();
    let lower_min = min_prefix.to_lowercase();
    command.args.iter().any(|a| {
        let param_part = split_colon_bound(a);
        let lower = strip_backticks(&param_part).to_lowercase();
        char_len(&lower) >= char_len(&lower_min)
            && lower.starts_with(&lower_min)
            && lower_full.starts_with(&lower)
            && char_len(&lower) <= char_len(&lower_full)
    })
}

/// `a.indexOf(':', 1)` then `a.slice(0, colonIndex)` when the index is > 0.
///
/// The search must skip one CHARACTER, not one byte. PowerShell's tokenizer
/// accepts `–`/`—`/`―` (U+2013/2014/2015, 3 UTF-8 bytes each) and `/` as a
/// parameter prefix (`powershellSecurity.ts:67-72`), so an arg routinely opens
/// with a multi-byte character; `&arg[1..]` panics inside it. Verified against
/// legacy: `commandHasArgAbbreviation(["–e:abc"], "-encodedcommand", "-e")`
/// returns `false` without throwing (`.tmp-ps-corpus-probe/l17-multibyte.ts`).
fn split_colon_bound(arg: &str) -> String {
    match arg.char_indices().skip(1).find(|(_, c)| *c == ':') {
        // `idx` is a byte offset of an ASCII `:`, so `arg[..idx]` is a boundary.
        Some((idx, _)) => arg[..idx].to_string(),
        None => arg.to_string(),
    }
}

fn strip_backticks(text: &str) -> String {
    text.replace('`', "")
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

// ============================================================================
// `deriveSecurityFlags` (`parser.ts:1728`)
// ============================================================================

/// `deriveSecurityFlags`: element types of every command and nested command,
/// the `securityPatterns` belt-and-suspenders flags, `AssignmentStatementAst`
/// statement types, splatted variables, and the token-level stop-parsing flag.
pub fn derive_security_flags(parsed: &PsParsed) -> PsSecurityFlags {
    let mut flags = PsSecurityFlags {
        has_stop_parsing: parsed.has_stop_parsing,
        ..PsSecurityFlags::default()
    };

    for stmt in &parsed.statements {
        if stmt.statement_type == StatementType::AssignmentStatementAst {
            flags.has_assignments = true;
        }
        for cmd in &stmt.commands {
            check_elements(cmd, &mut flags);
        }
        if let Some(nested) = &stmt.nested_commands {
            for cmd in nested {
                check_elements(cmd, &mut flags);
            }
        }
        if let Some(patterns) = &stmt.security_patterns {
            if patterns.has_member_invocations == Some(true) {
                flags.has_member_invocations = true;
            }
            if patterns.has_sub_expressions == Some(true) {
                flags.has_sub_expressions = true;
            }
            if patterns.has_expandable_strings == Some(true) {
                flags.has_expandable_strings = true;
            }
            if patterns.has_script_blocks == Some(true) {
                flags.has_script_blocks = true;
            }
        }
    }

    if parsed.variables.iter().any(|v| v.is_splatted) {
        flags.has_splatting = true;
    }

    flags
}

fn check_elements(cmd: &PsCommandElement, flags: &mut PsSecurityFlags) {
    let types = match &cmd.element_types {
        Some(types) => types,
        None => return,
    };
    for et in types {
        match et {
            CommandElementType::ScriptBlock => flags.has_script_blocks = true,
            CommandElementType::SubExpression => flags.has_sub_expressions = true,
            CommandElementType::ExpandableString => flags.has_expandable_strings = true,
            CommandElementType::MemberInvocation => flags.has_member_invocations = true,
            _ => {}
        }
    }
}

// ============================================================================
// `staticPrefix.ts` — permission-dialog suggestion prefixes
// ============================================================================

/// `DEPTH_RULES` (`src/utils/shell/specPrefix.ts:22`). Legacy asks the bundled
/// fig registry first; native builds have no registry, so this table is the
/// whole depth oracle there — and therefore here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const DEPTH_RULES: &[(&str, usize)] = &[
    ("rg", 2),
    ("pre-commit", 2),
    ("gcloud", 4),
    ("gcloud compute", 6),
    ("gcloud beta", 6),
    ("aws", 4),
    ("az", 4),
    ("kubectl", 3),
    ("docker", 3),
    ("dotnet", 3),
    ("git push", 2),
];

/// Roots whose fig spec declares subcommands. The spec registry is absent
/// here, so without this set the bare-root guard would suggest `git` — a
/// wildcard that auto-allows `git push --force`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const SUBCOMMAND_ROOTS: &[&str] = &[
    "git",
    "npm",
    "yarn",
    "pnpm",
    "bun",
    "cargo",
    "go",
    "docker",
    "kubectl",
    "aws",
    "gcloud",
    "az",
    "dotnet",
    "gh",
    "rg",
    "helm",
    "terraform",
];

/// `NEVER_SUGGEST` (`src/utils/powershell/dangerousCmdlets.ts:158`), expanded
/// from the validator lists in the same file. Aliases are added below from
/// [`common_aliases`], matching `aliasesOf`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const NEVER_SUGGEST_CORE: &[&str] = &[
    // SHELLS_AND_SPAWNERS
    "pwsh",
    "powershell",
    "cmd",
    "bash",
    "wsl",
    "sh",
    "start-process",
    "start",
    "add-type",
    "new-object",
    // FILEPATH_EXECUTION_CMDLETS
    "invoke-command",
    "start-job",
    "start-threadjob",
    "register-scheduledjob",
    // DANGEROUS_SCRIPT_BLOCK_CMDLETS
    "invoke-expression",
    "register-engineevent",
    "register-objectevent",
    "register-wmievent",
    "new-pssession",
    "enter-pssession",
    // MODULE_LOADING_CMDLETS
    "import-module",
    "ipmo",
    "install-module",
    "save-module",
    "update-module",
    "install-script",
    "save-script",
    // NETWORK_CMDLETS
    "invoke-webrequest",
    "invoke-restmethod",
    // ALIAS_HIJACK_CMDLETS
    "set-alias",
    "sal",
    "new-alias",
    "nal",
    "set-variable",
    "sv",
    "new-variable",
    "nv",
    // WMI_CIM_CMDLETS
    "invoke-wmimethod",
    "iwmi",
    "invoke-cimmethod",
    // ARG_GATED_CMDLETS
    "select-object",
    "sort-object",
    "group-object",
    "where-object",
    "measure-object",
    "write-output",
    "write-host",
    "start-sleep",
    "format-table",
    "format-list",
    "format-wide",
    "format-custom",
    "out-string",
    "out-host",
    "ipconfig",
    "hostname",
    "route",
    "foreach-object",
    // CROSS_PLATFORM_CODE_EXEC, multi-word entries filtered like legacy
    "python",
    "python3",
    "python2",
    "node",
    "deno",
    "tsx",
    "ruby",
    "perl",
    "php",
    "lua",
    "npx",
    "bunx",
    "ssh",
];

/// [`NEVER_SUGGEST_CORE`] plus every alias whose canonical target is in the
/// set (`dangerousCmdlets.ts:184`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn never_suggest() -> &'static HashMap<&'static str, ()> {
    static SET: OnceLock<HashMap<&'static str, ()>> = OnceLock::new();
    SET.get_or_init(|| {
        let mut set: HashMap<&'static str, ()> =
            NEVER_SUGGEST_CORE.iter().map(|name| (*name, ())).collect();
        let targets: Vec<String> = set.keys().map(|name| name.to_string()).collect();
        for (alias, target) in common_aliases() {
            if targets.iter().any(|name| name.eq_ignore_ascii_case(target)) {
                set.insert(alias, ());
            }
        }
        set
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_never_suggested(name: &str) -> bool {
    never_suggest().contains_key(name.to_ascii_lowercase().as_str())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn depth_rule(key: &str) -> Option<usize> {
    DEPTH_RULES
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, depth)| *depth)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_subcommand_root(name: &str) -> bool {
    SUBCOMMAND_ROOTS.iter().any(|root| *root == name)
}

/// `findFirstSubcommand` (`specPrefix.ts:71`) without a spec: the first
/// non-flag argument. Flag values are indistinguishable from positionals here,
/// so a value is treated as the subcommand just as legacy does with a null spec.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn first_subcommand(args: &[String]) -> Option<&str> {
    args.iter()
        .find(|arg| !arg.is_empty() && !arg.starts_with('-'))
        .map(String::as_str)
}

/// `calculateDepth` (`specPrefix.ts:150`) on the null-spec path: the
/// (command, first subcommand) rule, then the command rule, then 2.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn static_max_depth(command_lower: &str, args: &[String]) -> usize {
    if let Some(subcommand) = first_subcommand(args) {
        let key = format!("{command_lower} {}", subcommand.to_ascii_lowercase());
        if let Some(depth) = depth_rule(&key) {
            return depth;
        }
    }
    depth_rule(command_lower).unwrap_or(2)
}

/// `shouldStopAtArg` (`specPrefix.ts:222`): paths, dotted filenames and URLs
/// end the prefix.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn stops_at_arg(arg: &str) -> bool {
    if arg.starts_with("http://") || arg.starts_with("https://") || arg.starts_with("ftp://") {
        return true;
    }
    let has_extension = arg
        .rfind('.')
        .is_some_and(|index| index > 0 && index < arg.len() - 1 && !arg[index + 1..].contains(':'));
    arg.contains('/') || has_extension
}

/// `buildPrefix` (`specPrefix.ts:101`) on the null-spec path: the command plus
/// literal args up to the depth, stopping at the first flag.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn build_static_prefix(name: &str, args: &[String]) -> String {
    let command_lower = name.to_ascii_lowercase();
    let max_depth = static_max_depth(&command_lower, args);
    let mut parts = vec![name.to_string()];
    for arg in args {
        if arg.is_empty() || parts.len() >= max_depth {
            break;
        }
        if arg.starts_with('-') {
            break;
        }
        if stops_at_arg(arg) {
            break;
        }
        parts.push(arg.clone());
    }
    parts.join(" ")
}

/// `extractPrefixFromElement` (`staticPrefix.ts:25`): cmdlets suggest their
/// name; external commands suggest command plus literal args; anything dynamic
/// or never-suggested has no prefix.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn extract_prefix_from_element(cmd: &PsCommandElement) -> Option<String> {
    if cmd.name_type == "application" {
        return None;
    }
    let name = cmd.name.as_str();
    if name.is_empty() || is_never_suggested(name) {
        return None;
    }
    if cmd.name_type == "cmdlet" {
        return Some(name.to_string());
    }
    if cmd.element_types.as_ref().and_then(|types| types.first())
        != Some(&CommandElementType::StringConstant)
    {
        return None;
    }
    for index in 0..cmd.args.len() {
        match cmd.element_type_at(index + 1) {
            Some(CommandElementType::StringConstant) | Some(CommandElementType::Parameter) => {}
            _ => return None,
        }
    }
    let prefix = build_static_prefix(name, &cmd.args);
    if prefix.split(' ').skip(1).any(|word| word.contains('\\')) {
        return None;
    }
    if !prefix.contains(' ') && is_subcommand_root(&name.to_ascii_lowercase()) {
        return None;
    }
    Some(prefix)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn first_command_ast(parsed: &PsParsed) -> Option<&PsCommandElement> {
    get_all_commands(parsed)
        .into_iter()
        .find(|cmd| cmd.element_type == PipelineElementType::CommandAst)
}

/// `getCommandPrefixStatic` (`staticPrefix.ts:153`) over an already-parsed
/// command. `None` means no safe suggestion; the outer `Option` of the
/// public seam means the parse itself failed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn command_prefix_from_parsed(parsed: &PsParsed) -> Option<String> {
    extract_prefix_from_element(first_command_ast(parsed)?)
}

/// `getCommandPrefixStatic` (`staticPrefix.ts:153`). `None` when the parse
/// failed, mirroring legacy's `null` for an invalid AST; `Some(None)` when the
/// command parsed but no safe prefix exists.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_command_prefix_static(command: &str) -> Option<Option<String>> {
    let parsed = parse_power_shell_command(command)?;
    if !parsed.valid {
        return None;
    }
    Some(command_prefix_from_parsed(&parsed))
}

/// `wordAlignedLCP` (`staticPrefix.ts:275`): common leading words,
/// case-insensitive comparison, first string's casing.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn word_aligned_lcp(strings: &[String]) -> String {
    let Some(first) = strings.first() else {
        return String::new();
    };
    let first_words: Vec<&str> = first.split(' ').collect();
    let mut common = first_words.len();
    for other in &strings[1..] {
        let words: Vec<&str> = other.split(' ').collect();
        let mut matched = 0;
        while matched < common
            && matched < words.len()
            && words[matched].eq_ignore_ascii_case(first_words[matched])
        {
            matched += 1;
        }
        common = matched;
        if common == 0 {
            break;
        }
    }
    first_words[..common].join(" ")
}

/// `getCompoundCommandPrefixesStatic` (`staticPrefix.ts:183`) over an
/// already-parsed command: per-subcommand prefixes collapsed by word-aligned
/// LCP within each root group.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn compound_command_prefixes_from_parsed<F>(
    parsed: &PsParsed,
    exclude_subcommand: F,
) -> Vec<String>
where
    F: Fn(&PsCommandElement) -> bool,
{
    let commands: Vec<&PsCommandElement> = get_all_commands(parsed)
        .into_iter()
        .filter(|cmd| cmd.element_type == PipelineElementType::CommandAst)
        .collect();
    if commands.len() <= 1 {
        return commands
            .first()
            .and_then(|cmd| extract_prefix_from_element(cmd))
            .into_iter()
            .collect();
    }
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for cmd in commands {
        if exclude_subcommand(cmd) {
            continue;
        }
        let Some(prefix) = extract_prefix_from_element(cmd) else {
            continue;
        };
        let root = prefix
            .split(' ')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        match groups.iter_mut().find(|(key, _)| *key == root) {
            Some((_, group)) => group.push(prefix),
            None => groups.push((root, vec![prefix])),
        }
    }
    let mut collapsed = Vec::new();
    for (root, group) in groups {
        let lcp = word_aligned_lcp(&group);
        let words = if lcp.is_empty() {
            0
        } else {
            lcp.split(' ').count()
        };
        if words <= 1 && is_subcommand_root(&root) {
            continue;
        }
        collapsed.push(lcp);
    }
    collapsed
}

/// `getCompoundCommandPrefixesStatic` (`staticPrefix.ts:183`). A failed parse
/// yields no suggestions.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_compound_command_prefixes_static<F>(command: &str, exclude_subcommand: F) -> Vec<String>
where
    F: Fn(&PsCommandElement) -> bool,
{
    let Some(parsed) = parse_power_shell_command(command) else {
        return Vec::new();
    };
    if !parsed.valid {
        return Vec::new();
    }
    compound_command_prefixes_from_parsed(&parsed, exclude_subcommand)
}
















                                          











































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
