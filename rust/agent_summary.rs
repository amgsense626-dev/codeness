//! Agent Summary — port of the pure decision core of
//! `src/services/AgentSummary/agentSummary.ts` (179 physical lines, LF in the
//! committed blob, one file in the directory — not two as some inventory rows
//! say).
//!
//! Legacy behaviour: every 30 s a coordinator/SDK-gated sub-agent's transcript
//! is re-read from disk, cleaned, and handed to a *cache-sharing fork* that is
//! asked to describe its most recent action in 3-5 words. The result lands on
//! `AgentProgress.summary` for the SDK subagent panel.
//!
//! ## Reachability (verified this round against legacy, not assumed)
//!
//! There are three physical `startAgentSummarization(` call sites —
//! `agentToolUtils.ts:545`, `AgentTool.tsx:854` and `AgentTool.tsx:936` (the
//! latter two are `.tsx`, so a `*.ts`-only grep misses them). Their gates are
//! not identical:
//!
//! * `agentToolUtils.ts:544` runs only when its `enableSummarization`
//!   parameter is true, and both suppliers pass the same OR of three
//!   predicates — `AgentTool.tsx:750` and `resumeAgent.ts:250-253`:
//!   `isCoordinatorMode() || isForkSubagentEnabled() ||
//!   getSdkAgentProgressSummariesEnabled()`.
//! * `AgentTool.tsx:851` and `:933` gate on
//!   `getSdkAgentProgressSummariesEnabled()` alone (plus a task id at `:851`),
//!   so those two are *narrower* than the OR, never wider.
//!
//! So the SDK predicate is the only one that can open any of the three sites
//! on its own, and every site is closed unless at least one predicate holds:
//!
//! * `isCoordinatorMode()` — `src/coordinator/coordinatorMode.ts:36` returns
//!   `false` unless `feature('COORDINATOR_MODE')`. Reported by the previous
//!   lane as **build-time OFF**; `feature()` is not defined anywhere under
//!   `src/`/`shims/`/`vendor/` in this restored tree, so that half of the
//!   claim is not re-verifiable from source here — only that the guard
//!   exists.
//! * `isForkSubagentEnabled()` — `src/tools/AgentTool/forkSubagent.ts:32`
//!   returns `false` unless `feature('FORK_SUBAGENT')`. Probed: **build-time
//!   OFF** (and it additionally bails for non-interactive sessions).
//! * `getSdkAgentProgressSummariesEnabled()` — `src/bootstrap/state.ts:1077`,
//!   initialised `false` at `state.ts:303` and set `true` from exactly one
//!   place: `src/cli/print.ts:2908`, inside
//!   `if (message.request.agentProgressSummaries &&
//!   getFeatureValue_CACHED_MAY_BE_STALE('tengu_slate_prism', true))`.
//!
//! The third is the only non-constant one: it is a *runtime* SDK-init opt-in
//! (`agentProgressSummaries` in an `initialize` control request) with a
//! remote-toggle default of `true`, so the service is genuinely reachable —
//! but only to an SDK consumer that asks for it, never from the TUI or from
//! `--print`. `tengu_slate_prism` itself was not observed live; the remote
//! value is unknown from this tree.
//!
//! Consequently this module is **IMPLEMENTED, not VERIFIED**: the pure core
//! matches legacy byte-for-byte under a bun differential, but no external
//! caller exists in an ordinary build to be driven against it.
//!
//! ## r138 — the resume caller landed; the summary consumer still has not
//!
//! `SendMessage`'s in-process resume branch now exists
//! (`tools::agent_tool::LocalTools::try_resume_in_process_agent` →
//! `api::subagent_runner::SubagentRunnerImpl::resume_background`), so legacy's
//! call site at `resumeAgent.ts:250-253` finally has a Rust counterpart. Its
//! `enableSummarization` argument is deliberately **not** ported:
//!
//! * `isCoordinatorMode()` needs `feature('COORDINATOR_MODE')`, hard `false`
//!   here (`skills::build_feature_enabled`).
//! * `isForkSubagentEnabled()` needs `feature('FORK_SUBAGENT')`, also hard
//!   `false`, and this tree has no fork-subagent path at all.
//! * `getSdkAgentProgressSummariesEnabled()` is written only by the SDK
//!   `initialize` control request (`cli/print.ts:2904-2909`), which this
//!   binary does not serve.
//!
//! So `summarization_enabled` is `false` for every input the resume can supply,
//! and there is no `AgentProgress.summary` consumer to receive a result. The
//! gate is pinned by
//! `subagent_runner::resume_tests::resume_start_does_not_request_agent_summaries`.
//! If an SDK control channel is ever added, this is the second place (after
//! `AgentTool`'s async path) that must call `startAgentSummarization`.
//!
//! ## What is NOT ported here (and why)
//!
//! The effecting half of `startAgentSummarization` — `getAgentTranscript`,
//! `runForkedAgent`, `AbortController`, `setTimeout`, `updateAgentSummary`,
//! `logForDebugging`/`logError` — stays unbuilt. `SummaryLoop` below models
//! the *scheduling semantics* of that half as a pure state machine so they can
//! be tested, but it owns no timer. See the module-end note for the machinery
//! a real wiring commit needs.
//!
//! ## Model selection — an observable fact, and it is "no override"
//!
//! The summary fork deliberately does **not** pick a small/fast model.
//! `agentSummary.ts` contains no `model` reference at all (grep for
//! `model|Haiku|haiku` over the file: 0 hits); the fork inherits
//! `cacheSafeParams.toolUseContext.options.mainLoopModel` — i.e. **the parent
//! sub-agent's own model** — because the whole point of the design is a
//! byte-identical cache key. The file says so twice: the header comment
//! (`agentSummary.ts:8-10`) and the `DO NOT set maxOutputTokens` block
//! (`agentSummary.ts:100-104`), which explains that any thinking-config
//! change "invalidates the cache". So the model-selection expression is:
//! none, by design. A port that "optimises" this by routing summaries to
//! Haiku would break the cache sharing that makes the feature affordable.
//!
//! ## r98 confirmation — the RESUME_NEXT park claim still holds (do not re-open)
//!
//! `docs/rust-rewrite/RESUME_NEXT.md:38-40` records this module under "Dead
//! premises — DELETED, do not re-open": *"`agent_summary.rs` is an unwired gap
//! to fix — FALSE, and it stays parked. … 23 dead-code suppressions that are
//! honest disclosure, not defect."* Re-measured r98 at this HEAD:
//! `grep -c 'allow(dead_code)' rust/agent_summary.rs` → **23** (exact match), and
//! `grep -rn '\bagent_summary::' rust --include=*.rs` outside this file → **0**
//! hits. The gate half of the claim is structural, not live-tested: both build
//! feature flags reach this CLI as hard `false` (`build_feature_enabled` at
//! `rust/skills.rs` returns a literal `false`; no bun feature bundle), and the
//! SDK predicate `getSdkAgentProgressSummariesEnabled()` is an SDK-init opt-in no
//! TUI/`--print` route can set. Verdict unchanged: **parked, no re-open.**

/// `agentSummary.ts:26` — `const SUMMARY_INTERVAL_MS = 30_000`.
#[allow(dead_code)]
pub const SUMMARY_INTERVAL_MS: u64 = 30_000;

/// `agentSummary.ts:69` — `transcript.messages.length < 3` skips the tick.
/// Together with the `!transcript` guard on the same line, this is the whole
/// trigger predicate: no transcript, or fewer than three messages, and the
/// summary is not attempted.
#[allow(dead_code)]
pub const MIN_TRANSCRIPT_MESSAGES: usize = 3;

// ---------------------------------------------------------------------------
// Reachability gates — `coordinatorMode.ts:36`, `forkSubagent.ts:32`,
// `state.ts:1077`
// ---------------------------------------------------------------------------

/// The inputs the three legacy gate predicates read, injected explicitly as
/// arguments rather than reached for, following the
/// `crate::attribution::AttributionInputs` idiom (`rust/attribution.rs:85`).
/// Each field names the legacy expression it stands in for.
///
/// A caller in a real build supplies the two `*_feature` fields from
/// `crate::skills::build_feature_enabled` (`rust/skills.rs:2269`, which returns a
/// literal `false`), so it is hard `false` in this Rust CLI (no bun feature
/// bundle) — the same documented posture other Rust modules take for `KAIROS`
/// (`rust/command_queue.rs:813-823`, whose own citation of
/// `rust/commands.rs:7976-7980` is stale: those lines are `comparison_keys`, and
/// `skills.rs:2267-2268` repeats it). They are parameters anyway so both
/// branches of each gate are testable, which a constant accessor would not be.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SummaryGateInputs<'a> {
    /// `feature('COORDINATOR_MODE')` — the build flag guarding
    /// `coordinatorMode.ts:37`.
    pub coordinator_mode_feature: bool,
    /// Raw `process.env.CLAUDE_CODE_COORDINATOR_MODE`, tested for truthiness
    /// by `coordinatorMode.ts:38`. `None` is an unset variable.
    pub coordinator_mode_env: Option<&'a str>,
    /// `feature('FORK_SUBAGENT')` — the build flag guarding
    /// `forkSubagent.ts:33`.
    pub fork_subagent_feature: bool,
    /// `getIsNonInteractiveSession()` (`src/bootstrap/state.ts:1057-1059`),
    /// which is `!STATE.isInteractive`. Read at `forkSubagent.ts:35`.
    pub is_non_interactive_session: bool,
    /// `STATE.sdkAgentProgressSummariesEnabled`
    /// (`src/bootstrap/state.ts:78`, initialised `false` at `state.ts:303`).
    /// The only field any of the three gates can flip at runtime.
    pub sdk_agent_progress_summaries: bool,
}

/// Port of `isCoordinatorMode()` (`src/coordinator/coordinatorMode.ts:36-41`).
///
/// Two-level gate: the build flag first, then `isEnvTruthy` on
/// `CLAUDE_CODE_COORDINATOR_MODE`. A truthy env var with the flag off is
/// still `false` — the env var alone never opens coordinator mode.
#[allow(dead_code)]
pub fn is_coordinator_mode(inputs: &SummaryGateInputs<'_>) -> bool {
    // `coordinatorMode.ts:37-40`.
    inputs.coordinator_mode_feature && crate::attribution::env_truthy(inputs.coordinator_mode_env)
}

/// Port of `isForkSubagentEnabled()` (`src/tools/AgentTool/forkSubagent.ts:32-39`).
///
/// The build flag is necessary but not sufficient: the fork path is
/// mutually exclusive with coordinator mode (`forkSubagent.ts:34`, and the
/// doc comment at `:29-30` says the coordinator "already owns the
/// orchestration role"), and it never runs in a non-interactive session
/// (`forkSubagent.ts:35`). Note that the coordinator check inside is
/// `is_coordinator_mode`, so it is itself gated by
/// `coordinator_mode_feature` — with that flag off, a truthy
/// `CLAUDE_CODE_COORDINATOR_MODE` does *not* close the fork gate.
#[allow(dead_code)]
pub fn is_fork_subagent_enabled(inputs: &SummaryGateInputs<'_>) -> bool {
    // `forkSubagent.ts:33-36`.
    if !inputs.fork_subagent_feature {
        return false;
    }
    if is_coordinator_mode(inputs) {
        return false;
    }
    if inputs.is_non_interactive_session {
        return false;
    }
    true
}

/// Port of `getSdkAgentProgressSummariesEnabled()`
/// (`src/bootstrap/state.ts:1077-1079`).
///
/// In legacy this is a bare read of process state; the interesting part is
/// who writes it, ported as [`sdk_agent_progress_summaries_requested`].
/// Kept as its own predicate because two of the three
/// `startAgentSummarization` sites gate on it *alone* — see
/// [`summarization_enabled`].
#[allow(dead_code)]
pub fn get_sdk_agent_progress_summaries_enabled(inputs: &SummaryGateInputs<'_>) -> bool {
    inputs.sdk_agent_progress_summaries
}

/// The single writer of the SDK flag: `src/cli/print.ts:2904-2909` sets
/// `setSdkAgentProgressSummariesEnabled(true)` only inside
/// `if (message.request.agentProgressSummaries &&
/// getFeatureValue_CACHED_MAY_BE_STALE('tengu_slate_prism', true))`.
///
/// Both halves must hold — an SDK `initialize` request that asks for
/// summaries is refused if the remote toggle comes back false. The remote
/// default is `true` (third argument at `print.ts:2906`), so in practice the
/// request field decides; `tengu_slate_prism` was not observed live from this
/// tree. Legacy never sets the flag back to `false`, so this is a one-way
/// latch on top of the `state.ts:303` initial `false`.
#[allow(dead_code)]
pub fn sdk_agent_progress_summaries_requested(
    request_field: bool,
    tengu_slate_prism: bool,
) -> bool {
    request_field && tengu_slate_prism
}

/// The OR form used by the `enableSummarization` parameter at
/// `src/tools/AgentTool/AgentTool.tsx:750` and
/// `src/tools/AgentTool/resumeAgent.ts:250-253`, consumed by the gate at
/// `src/tools/AgentTool/agentToolUtils.ts:543`.
///
/// Do not read this as "the" gate for the feature. Only the async / resume
/// path passes through it; the two `AgentTool.tsx` sites consult
/// [`get_sdk_agent_progress_summaries_enabled`] *alone*
/// (`AgentTool.tsx:852`, `AgentTool.tsx:934`), so this OR is strictly wider
/// than they are. `AgentTool.tsx:750` inlines the coordinator half as
/// `isCoordinator` (`AgentTool.tsx:553`, an env check guarded by the same
/// build flag, deliberately not the function to dodge a circular import) —
/// semantically identical to [`is_coordinator_mode`], and [`is_coordinator`]
/// below is that equivalence pinned down.
#[allow(dead_code)]
pub fn summarization_enabled(inputs: &SummaryGateInputs<'_>) -> bool {
    is_coordinator_mode(inputs)
        || is_fork_subagent_enabled(inputs)
        || get_sdk_agent_progress_summaries_enabled(inputs)
}

/// `AgentTool.tsx:553`'s inlined `isCoordinator`, spelled out so the parity
/// with `isCoordinatorMode()` at `AgentTool.tsx:750` is checkable rather than
/// asserted.
#[allow(dead_code)]
pub fn is_coordinator(inputs: &SummaryGateInputs<'_>) -> bool {
    inputs.coordinator_mode_feature && crate::attribution::env_truthy(inputs.coordinator_mode_env)
}

// ---------------------------------------------------------------------------
// Prompt construction — `agentSummary.ts:28-44`
// ---------------------------------------------------------------------------

/// Port of `buildSummaryPrompt(previousSummary: string | null): string`
/// (`agentSummary.ts:28`).
///
/// Faithfulness notes, each pinned by a test:
///
/// * The gate on `previousSummary` is JS **truthiness**, not nullness:
///   `agentSummary.ts:29` is a bare ternary, so an empty string also yields
///   the no-previous form. `Some("")` therefore behaves like `None`.
/// * The separator is an em dash (U+2014) with a space on each side, exactly
///   as written in the source, and the previous summary is wrapped in
///   straight double quotes with no escaping — a `"` inside the summary
///   renders raw.
/// * `prevLine` carries a leading and a trailing `\n`. Since the template
///   already has a `\n` on each side of the interpolation site, each boundary
///   resolves to exactly `\n\n` — one blank line — in BOTH branches. So the
///   only difference between the branches is the inserted paragraph
///   `Previous: "<s>" — say something NEW.` and its surrounding blank line;
///   there is no extra-blank-line asymmetry, which is the first thing the
///   bun probe disproved of my reading.
#[allow(dead_code)]
pub fn build_summary_prompt(previous_summary: Option<&str>) -> String {
    let prev_line = match previous_summary {
        // JS falsy strings: only "" is falsy among strings.
        Some(s) if !s.is_empty() => format!("\nPrevious: \"{s}\" \u{2014} say something NEW.\n"),
        _ => String::new(),
    };

    format!(
        "Describe your most recent action in 3-5 words using present tense (-ing). Name the file or function, not the branch. Do not use tools.\n{prev_line}\nGood: \"Reading runAgent.ts\"\nGood: \"Fixing null check in validate.ts\"\nGood: \"Running auth module tests\"\nGood: \"Adding retry logic to fetchUser\"\n\nBad (past tense): \"Analyzed the branch diff\"\nBad (too vague): \"Investigating the issue\"\nBad (too long): \"Reviewing full branch diff and AgentTool.tsx integration\"\nBad (branch name): \"Analyzed adam/background-summary branch diff\""
    )
}

// ---------------------------------------------------------------------------
// Trigger predicate — `agentSummary.ts:69-75`
// ---------------------------------------------------------------------------

/// `agentSummary.ts:69` — `if (!transcript || transcript.messages.length < 3)`.
///
/// `None` models a missing/failed transcript read (`getAgentTranscript`
/// returning falsy), which takes the same early-return branch as a short one.
/// The count is an array length, so it counts *messages*, not turns or
/// tokens; the raw count including incomplete-tool-call garbage is what the
/// gate sees, because `filterIncompleteToolCalls` runs *after* it
/// (`agentSummary.ts:68` reads, `:69` gates, `:78` filters).
#[allow(dead_code)]
pub fn should_attempt_summary(message_count: Option<usize>) -> bool {
    matches!(message_count, Some(n) if n >= MIN_TRANSCRIPT_MESSAGES)
}

/// The debug line legacy logs when it skips (`agentSummary.ts:71-73`),
/// reproduced because the count it prints is `transcript?.messages.length ??
/// 0` — a missing transcript logs `0`, a short one logs its real length.
#[allow(dead_code)]
pub fn skip_reason_log(message_count: Option<usize>) -> String {
    let n = message_count.unwrap_or(0);
    format!("not enough messages ({n})")
}

// ---------------------------------------------------------------------------
// Transcript cleaning — `filterIncompleteToolCalls`, runAgent.ts:866-904
// ---------------------------------------------------------------------------

/// The `Array.isArray(content)` guard in legacy (`runAgent.ts:874`, `:889`)
/// means a message whose `content` is a plain string is treated as having no
/// blocks at all. Modelled explicitly rather than smoothed over.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Content {
    /// `content` is an array of blocks — the shape the filter inspects.
    Blocks(Vec<Block>),
    /// `content` is a string (or anything non-array) — the filter skips it.
    NotArray,
    /// `message.message.content` itself absent.
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Block {
    /// `{ type: 'text', text }`
    Text { text: String },
    /// `{ type: 'tool_use', id }` — `None` models a missing/empty id, which
    /// is falsy in JS and therefore never counted as an incomplete call.
    ToolUse { id: Option<String> },
    /// `{ type: 'tool_result', tool_use_id }`
    ToolResult { tool_use_id: Option<String> },
    /// Any other block type.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Role {
    User,
    Assistant,
    /// Neither `'user'` nor `'assistant'` — `system`, `progress`, etc.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct Msg {
    pub role: Role,
    pub content: Content,
    /// `msg.isApiErrorMessage` (`agentSummary.ts:127`).
    pub is_api_error_message: bool,
}

#[allow(dead_code)]
impl Msg {
    fn tool_use_ids(&self) -> Vec<String> {
        match &self.content {
            Content::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    // JS: `block.type === 'tool_use' && block.id` — an empty
                    // id is falsy and does not count.
                    Block::ToolUse { id: Some(id) } if !id.is_empty() => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    fn tool_result_ids(&self) -> Vec<String> {
        match &self.content {
            Content::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    Block::ToolResult {
                        tool_use_id: Some(id),
                    } if !id.is_empty() => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Port of `filterIncompleteToolCalls` (`src/tools/AgentTool/runAgent.ts:866`,
/// called for the summary path at `agentSummary.ts:78`).
///
/// Two passes, and the first pass scans the **whole** list before the second
/// one runs — so a tool result appearing *after* its own assistant message
/// still rescues it. Only assistant messages are ever dropped; user, system
/// and unknown-role messages always survive, which is what makes the output
/// length differ from the input length in a non-obvious way.
#[allow(dead_code)]
pub fn filter_incomplete_tool_calls(messages: &[Msg]) -> Vec<Msg> {
    let mut resolved: std::collections::HashSet<String> = std::collections::HashSet::new();
    for m in messages {
        if m.role == Role::User {
            for id in m.tool_result_ids() {
                // JS `Set.add` of a truthy string; `tool_result_ids` already
                // dropped the falsy (empty) ones.
                resolved.insert(id);
            }
        }
    }

    messages
        .iter()
        .filter(|m| {
            if m.role != Role::Assistant {
                return true;
            }
            let has_incomplete = m
                .tool_use_ids()
                .iter()
                .any(|id| !resolved.contains(id.as_str()));
            !has_incomplete
        })
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Result extraction — `agentSummary.ts:124-143`
// ---------------------------------------------------------------------------

/// Port of the extraction loop at `agentSummary.ts:124-143`.
///
/// The subtleties that make this more than "first text block":
///
/// * `.find(b => b.type === 'text')` (`:133`) takes the **first** text block
///   only. If that block trims to empty the *whole message* is skipped — the
///   loop does not fall through to a later text block in the same message.
/// * API-error assistant messages are skipped outright (`:127-132`), but a
///   non-assistant message is never even considered (`:125`), so an error
///   carried on a user message would be read as content.
/// * The value stored is `text.trim()` — JS `\s`, i.e.
///   `crate::attachments::js_trim`, not `str::trim`. The two disagree at
///   U+0085 and U+FEFF; `attachments.rs:142` already enumerates the class and
///   the discrepancy is pinned there, so this reuses it rather than
///   re-deriving it.
/// * First non-empty hit wins and the loop `break`s (`:141`) — later
///   assistant messages in the same result are never read.
#[allow(dead_code)]
pub fn extract_summary(messages: &[Msg]) -> Option<String> {
    for m in messages {
        if m.role != Role::Assistant {
            continue;
        }
        if m.is_api_error_message {
            continue;
        }
        let Content::Blocks(blocks) = &m.content else {
            continue;
        };
        // `content.find(b => b.type === 'text')` — first text block only.
        let Some(Block::Text { text }) = blocks.iter().find(|b| matches!(b, Block::Text { .. }))
        else {
            continue;
        };
        let trimmed = crate::attachments::js_trim(text);
        // `textBlock.text.trim()` truthy — empty after trim skips the message.
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Scheduling semantics — `agentSummary.ts:56-60, 148-176`
// ---------------------------------------------------------------------------

/// What the loop does when its timer fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Tick {
    /// Run a summary now with this many prior messages already present
    /// (caller supplies the transcript read).
    Run,
    /// Skip this tick, keep the timer armed.
    SkipNotEnoughMessages,
    /// `stop()` has been called; do nothing and never reschedule.
    Stopped,
}

/// Pure model of the `stopped` / `previousSummary` / timer-reset state machine
/// in `startAgentSummarization`. Legacy resets the timer in the `finally`
/// block, *after* a run completes (`agentSummary.ts:150-153`), so ticks can
/// never overlap; and `runSummary` re-checks `stopped` both on entry (`:62`)
/// and again after the await (`:121`) so a `stop()` landing mid-request drops
/// the result.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct SummaryLoop {
    stopped: bool,
    previous_summary: Option<String>,
    in_flight: bool,
}

#[allow(dead_code)]
impl Default for SummaryLoop {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)]
impl SummaryLoop {
    /// `agentSummary.ts:56-59` — fresh loop: not stopped, no previous summary,
    /// nothing in flight. Legacy then arms the first timer at `:176`.
    pub fn new() -> Self {
        Self {
            stopped: false,
            previous_summary: None,
            in_flight: false,
        }
    }

    pub fn previous_summary(&self) -> Option<&str> {
        self.previous_summary.as_deref()
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    /// The prompt for the next attempt, given the loop's memory.
    pub fn next_prompt(&self) -> String {
        build_summary_prompt(self.previous_summary())
    }

    /// A timer fired. Returns what to do; `Run` puts the loop in flight.
    pub fn on_timer_fired(&mut self, message_count: Option<usize>) -> Tick {
        if self.stopped {
            return Tick::Stopped;
        }
        if !should_attempt_summary(message_count) {
            // `agentSummary.ts:70` — "the finally block will schedule next
            // attempt", so the short-circuit path still reschedules.
            return Tick::SkipNotEnoughMessages;
        }
        self.in_flight = true;
        Tick::Run
    }

    /// The `finally` half of `agentSummary.ts:148-154`: clears in-flight.
    /// The *reschedule* decision is the caller's — legacy guards it with
    /// `if (!stopped)` at `:151` and again inside `scheduleNext` at `:158`,
    /// and this model owns no timer (see the module header), so it reports
    /// nothing about rescheduling.
    pub fn on_run_finished(&mut self) {
        self.in_flight = false;
    }

    /// Record an extracted summary. Called only when `extract_summary`
    /// returned `Some` — an empty/absent result leaves `previousSummary`
    /// untouched, which is what makes the next prompt repeat the *older*
    /// line rather than dropping it (`agentSummary.ts:139`).
    pub fn record_summary(&mut self, summary: &str) {
        self.previous_summary = Some(summary.to_string());
    }

    /// `agentSummary.ts:162-173`. Idempotent: a second call changes nothing
    /// beyond what the first already did.
    pub fn stop(&mut self) {
        self.stopped = true;
    }

    /// Result of an in-flight request arriving *after* `stop()` — legacy
    /// checks `stopped` again at `:121` and returns before touching state,
    /// so the summary is discarded.
    pub fn on_result_arrived(&mut self, summary: Option<&str>) -> bool {
        if self.stopped {
            self.in_flight = false;
            return false;
        }
        if let Some(s) = summary {
            self.record_summary(s);
        }
        true
    }
}

#[cfg(test)]
mod incomplete_tool_call_tests {
    use super::{Block, Content, Msg, Role, filter_incomplete_tool_calls};

    fn assistant_with_tool_uses(ids: &[Option<&str>]) -> Msg {
        Msg {
            role: Role::Assistant,
            content: Content::Blocks(
                ids.iter()
                    .map(|id| Block::ToolUse {
                        id: id.map(str::to_owned),
                    })
                    .collect(),
            ),
            is_api_error_message: false,
        }
    }

    fn user_with_tool_results(ids: &[Option<&str>]) -> Msg {
        Msg {
            role: Role::User,
            content: Content::Blocks(
                ids.iter()
                    .map(|id| Block::ToolResult {
                        tool_use_id: id.map(str::to_owned),
                    })
                    .collect(),
            ),
            is_api_error_message: false,
        }
    }

    fn other_with_tool_result(id: &str) -> Msg {
        Msg {
            role: Role::Other,
            content: Content::Blocks(vec![Block::ToolResult {
                tool_use_id: Some(id.to_owned()),
            }]),
            is_api_error_message: false,
        }
    }

    fn marker(role: Role, text: &str) -> Msg {
        Msg {
            role,
            content: Content::Blocks(vec![Block::Text {
                text: text.to_owned(),
            }]),
            is_api_error_message: false,
        }
    }

    fn text_marker(message: &Msg) -> Option<&str> {
        match &message.content {
            Content::Blocks(blocks) => blocks.iter().find_map(|block| match block {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            }),
            Content::NotArray | Content::Missing => None,
        }
    }

    #[test]
    fn user_results_rescue_calls_in_every_message_order() {
        let messages = [
            assistant_with_tool_uses(&[Some("call-a")]),
            user_with_tool_results(&[Some("call-a")]),
            marker(Role::Other, "keep-this-role"),
        ];

        let mut permutation_count = 0;
        for first in 0..messages.len() {
            for second in 0..messages.len() {
                for third in 0..messages.len() {
                    if first == second || first == third || second == third {
                        continue;
                    }

                    let permutation = [&messages[first], &messages[second], &messages[third]];
                    let input = permutation.into_iter().cloned().collect::<Vec<_>>();
                    let filtered = filter_incomplete_tool_calls(&input);

                    assert_eq!(filtered, input, "permutation [{first}, {second}, {third}]");
                    assert_eq!(
                        filtered.len(),
                        3,
                        "permutation [{first}, {second}, {third}]"
                    );
                    permutation_count += 1;
                }
            }
        }

        assert_eq!(permutation_count, 6);
    }

    #[test]
    fn only_nonempty_user_results_resolve_nonempty_assistant_ids() {
        let input = vec![
            assistant_with_tool_uses(&[Some("missing"), Some("")]),
            assistant_with_tool_uses(&[Some("resolved"), Some("missing-too")]),
            assistant_with_tool_uses(&[None, Some("")]),
            user_with_tool_results(&[Some("resolved"), Some("")]),
            other_with_tool_result("missing"),
            marker(Role::User, "user-survives"),
        ];

        let filtered = filter_incomplete_tool_calls(&input);

        assert_eq!(filtered.len(), 4);
        assert_eq!(text_marker(&filtered[3]), Some("user-survives"));
        assert!(matches!(filtered[0].role, Role::Assistant));
        assert_eq!(
            filtered[0].content,
            assistant_with_tool_uses(&[None, Some("")]).content
        );
        assert!(matches!(filtered[1].role, Role::User));
        assert!(matches!(filtered[2].role, Role::Other));
        assert!(matches!(filtered[3].role, Role::User));
    }

    #[test]
    fn non_array_content_and_non_assistant_roles_are_preserved() {
        let input = vec![
            Msg {
                role: Role::Assistant,
                content: Content::NotArray,
                is_api_error_message: false,
            },
            Msg {
                role: Role::Assistant,
                content: Content::Missing,
                is_api_error_message: true,
            },
            other_with_tool_result("not-a-user-result"),
            marker(Role::User, "user-message"),
        ];

        assert_eq!(filter_incomplete_tool_calls(&input), input);
    }
}
