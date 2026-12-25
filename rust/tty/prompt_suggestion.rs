//! Runtime wiring for `src/services/PromptSuggestion/` on the TUI prompt path.
//!
//! `crate::prompt_suggestion` is the ported decision core. This module is the
//! half that makes it a capability: the gate the prompt input consults, the
//! idle trigger, the provider that produces a suggestion, and the slot the
//! prompt renderer draws as ghost text.
//!
//! Legacy keeps two decisions apart and this port does too:
//! * `promptSuggestion.ts:37 shouldEnablePromptSuggestion()` -- env override
//!   first, then the GrowthBook gate, then non-interactive, then swarm teammate,
//!   then the user setting. Owns on/off. Latched once into
//!   `AppState.promptSuggestionEnabled` (`AppStateStore.ts:540`).
//! * `promptSuggestion.ts:107 getSuggestionSuppressReason()` -- per-attempt
//!   suppression, and it is HERE that the external-user condition lives
//!   (`:114 process.env.USER_TYPE === 'external' && currentLimits.status !==
//!   'allowed'` -> `"rate_limit"`), not in the enablement predicate.
//!
//! DELIBERATELY UNWIRED: `speculation.ts`. Its entry guard is `:279 if
//! (process.env.USER_TYPE !== 'ant') return null`, and this is an `external`
//! build, so the speculation half of the core module (`SpeculationToolDecision`,
//! `prepare_messages_for_injection`, the overlay copy rewriting, the accept
//! path) is dead here. Calling it would manufacture a capability the legacy
//! binary does not have in this build. Nothing in this module calls it.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use crate::prompt_suggestion::{
    self, SuggestionEnableSource, SuggestionGeneration, SuggestionGuardInputs, SuggestionPlan,
    SuggestionSource, SuggestionSuppressState,
};
use crate::tty::{self, CHORD_TIMEOUT_MS, DOUBLE_PRESS_TIMEOUT_MS};

/// Env var legacy's predicate reads first. Named once so the gate and the
/// enable-decision cannot disagree about which variable decides.
pub const ENABLE_ENV: &str = "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION";

/// Idle window before the prompt path asks for a suggestion.
///
/// Legacy has no timer: `executePromptSuggestion` is a stop hook
/// (`stopHooks.ts:139`), so its trigger is "a turn just finished". This TUI has
/// no stop hook to hang on, so the closest honest equivalent is "the
/// transcript grew and the operator has gone quiet for a beat".
/// `CHORD_TIMEOUT_MS` is already this module's name for a beat, and taking the
/// smaller of the two timing constants keeps a suggestion from pre-empting the
/// ctrl+c exit hint.
pub const IDLE_TRIGGER_MS: u64 = if CHORD_TIMEOUT_MS < DOUBLE_PRESS_TIMEOUT_MS {
    CHORD_TIMEOUT_MS
} else {
    DOUBLE_PRESS_TIMEOUT_MS
};

/// Floor on reading the session store, independent of the idle trigger.
///
/// A suppressed attempt leaves nothing in the slot, so [`IDLE_TRIGGER_MS`]
/// alone would re-read the transcript every second on a prompt that stays open
/// and quiet. Legacy does not have this problem because a stop hook fires per
/// turn, not per tick. Ten seconds is far longer than a turn takes to land in
/// the session file, and short enough that a real conversation still gets its
/// next suggestion.
pub const READ_MIN_INTERVAL_MS: u64 = 10_000;

/// `shouldEnablePromptSuggestion()`'s answer plus the `source` legacy puts in
/// `tengu_prompt_suggestion_init`. The core returns the pair instead of
/// emitting, so the caller owns the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnableDecision {
    pub enabled: bool,
    pub source: SuggestionEnableSource,
}

/// `shouldEnablePromptSuggestion()` against the live process environment.
///
/// `ENABLE_ENV` is tested falsy-then-truthy in legacy's order, which the bun
/// oracle pins as an ALLOWLIST rather than presence:
///
/// ```text
///   "1" "true" "YES" "On"        -> on   (source "env")
///   "0" "false" " no " "off"     -> off  (source "env")
///   <unset> "" "2" "enabled"     -> fall through to the gates below
/// ```
///
/// The fall-through set is what `docs/rust-rewrite/DEFECT-env-flag-vs-isEnvTruthy.md`
/// is about: a presence test would call `"2"` enabling and legacy does not.
///
/// `growthbook_chomp_inflection` is pinned `false` because this build has no
/// GrowthBook client and legacy's own default for that flag is `false`
/// (`promptSuggestion.ts:58`) -- so without `ENABLE_ENV` set truthy, the
/// feature is off, exactly as it is in legacy's external default config.
/// `is_swarm_teammate` is pinned `false`: the check is
/// `isAgentSwarmsEnabled() && isTeammate()` and the swarms-disabled branch is
/// what this TUI runs, making the conjunction false regardless of role.
pub fn enable_decision(
    setting_prompt_suggestion_enabled: Option<bool>,
    is_non_interactive_session: bool,
) -> EnableDecision {
    let inputs = prompt_suggestion::PromptSuggestionEnableInputs {
        env_override: std::env::var(ENABLE_ENV).ok(),
        growthbook_chomp_inflection: false,
        is_non_interactive_session,
        is_swarm_teammate: false,
        setting_prompt_suggestion_enabled,
    };
    let (enabled, source) = prompt_suggestion::should_enable_prompt_suggestion(&inputs);
    EnableDecision { enabled, source }
}

/// The live env override applied on top of the startup latch.
///
/// Legacy's comment on the variable is "Env var overrides everything (for
/// testing)" (`:38`) and it tests falsy BEFORE truthy, so an explicit `0`
/// switches a latched-on session off and an explicit `1` switches a latched-off
/// one on. Anything outside both allowlists (unset, `""`, `"2"`) does not
/// decide, and the latched value stands.
pub fn effective_enabled(latched: bool) -> bool {
    let raw = std::env::var(ENABLE_ENV).ok();
    let value = raw.as_deref();
    if prompt_suggestion::is_env_defined_falsy(value) {
        return false;
    }
    if prompt_suggestion::is_env_truthy(value) {
        return true;
    }
    latched
}

/// What the two gate halves read out of AppState. Plain data, so this module
/// does not reach into peer-owned state.
#[derive(Clone, Copy, Debug)]
pub struct GateSnapshot<'a> {
    /// `appState.promptSuggestionEnabled`.
    pub prompt_suggestion_enabled: bool,
    /// `pendingWorkerRequest || pendingSandboxRequest`.
    pub pending_permission_request: bool,
    /// `appState.elicitation.queue.length`.
    pub elicitation_queue_len: usize,
    /// `appState.toolPermissionContext.mode === 'plan'`.
    pub permission_mode_is_plan: bool,
    /// `process.env.USER_TYPE`; legacy applies the rate-limit condition only
    /// when this is `"external"`.
    pub user_type: Option<&'a str>,
    /// `currentLimits.status`. This build has no `claudeAiLimits` port, so the
    /// caller passes `"allowed"` -- the value legacy holds until a 429 arrives.
    pub limits_status: &'a str,
    /// `getIsNonInteractiveSession()`.
    pub is_non_interactive_session: bool,
}

/// The AppState slice `getSuggestionSuppressReason` reads. Kept separate from
/// [`gate_reason`] so the guard chain and the gate cannot diverge.
///
/// The lifetime is named rather than elided in both positions: with
/// `&GateSnapshot<'_>` in the argument, a `'_` return is ambiguous between the
/// reference's lifetime and the snapshot's own.
pub fn suppress_state<'a>(snapshot: &GateSnapshot<'a>) -> SuggestionSuppressState<'a> {
    SuggestionSuppressState {
        // Enablement is [`gate_reason`]'s job; by the time the suppress state
        // is built the caller has already decided the feature is on.
        prompt_suggestion_enabled: true,
        pending_worker_request: snapshot.pending_permission_request,
        pending_sandbox_request: snapshot.pending_permission_request,
        elicitation_queue_len: snapshot.elicitation_queue_len,
        permission_mode: if snapshot.permission_mode_is_plan {
            "plan"
        } else {
            "default"
        },
        user_type: snapshot.user_type,
        limits_status: snapshot.limits_status,
    }
}

/// The complete runtime gate in legacy's precedence, in one call: enablement
/// first, then the per-attempt suppress reason. `None` means a suggestion may
/// be produced and shown.
pub fn gate_reason(snapshot: &GateSnapshot<'_>) -> Option<&'static str> {
    if snapshot.is_non_interactive_session || !effective_enabled(snapshot.prompt_suggestion_enabled)
    {
        return Some("disabled");
    }
    prompt_suggestion::get_suggestion_suppress_reason(&suppress_state(snapshot))
}

/// Produces the suggestion text. Legacy's producer is `runForkedAgent` over the
/// parent transcript with `SUGGESTION_PROMPT` as the extra turn. That is a
/// provider call, so it sits behind this seam and is asserted against a
/// loopback fixture -- never a live endpoint.
pub trait SuggestionProvider: Send + Sync {
    /// `suggest(prompt, transcript)` -> raw suggestion text, or `None` for
    /// "nothing to suggest" (legacy's `"empty"` suppression).
    fn suggest(&self, prompt: &str, transcript: &[Value]) -> Result<Option<String>>;
}

impl<F> SuggestionProvider for F
where
    F: Fn(&str, &[Value]) -> Result<Option<String>> + Send + Sync,
{
    fn suggest(&self, prompt: &str, transcript: &[Value]) -> Result<Option<String>> {
        self(prompt, transcript)
    }
}

/// No producer available. Legacy treats "no suggestion" as an ordinary outcome
/// (`generateSuggestion` -> `null`), so a missing producer is an empty answer,
/// not an error that would take the prompt down.
pub struct NoSuggestionProvider;

impl SuggestionProvider for NoSuggestionProvider {
    fn suggest(&self, _prompt: &str, _transcript: &[Value]) -> Result<Option<String>> {
        Ok(None)
    }
}

/// The first text block of a wire-shaped message, whether `message.content` is
/// a string or a block array. The session store keeps strings; the API keeps
/// blocks; both must reach one producer.
fn transcript_text(message: &Value) -> String {
    let content = message
        .get("message")
        .and_then(|inner| inner.get("content"))
        .or_else(|| message.get("content"));
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .find_map(|block| match block {
                Value::String(text) => Some(text.clone()),
                Value::Object(_) => block.get("text").and_then(Value::as_str).map(str::to_owned),
                _ => None,
            })
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// The real producer: one blocking, NON-streaming request through the same
/// [`crate::api::ApiClient`] transport the session uses, with the transcript as
/// history and `SUGGESTION_PROMPT` as the system turn.
///
/// Legacy reuses the parent's cached prompt prefix via `runForkedAgent`; this
/// build has no forked-agent runner (it is listed among the core module's
/// seams), so the request re-sends the transcript instead. That is a cost
/// difference, not a behaviour difference: same prompt, same guards, same
/// filters, same `shouldFilterSuggestion` on the way out.
///
/// A failed request collapses to `Ok(None)`. Legacy logs it and produces no
/// suggestion, and a prediction is never worth interrupting a prompt for.
pub struct ApiSuggestionProvider {
    client: Arc<crate::api::ApiClient>,
}

impl ApiSuggestionProvider {
    pub fn new(client: Arc<crate::api::ApiClient>) -> Self {
        Self { client }
    }

    /// Build the producer from the same settings the top-level CLI resolves, so
    /// the suggestion call cannot use a different endpoint or key than the turn
    /// that preceded it.
    ///
    /// Any failure -- no config file, no key, an endpoint this build refuses --
    /// yields `None` and the caller falls back to [`NoSuggestionProvider`].
    /// Suggestions are an enhancement; they must not be able to stop the TUI
    /// from opening.
    pub fn from_resolved_settings() -> Option<Self> {
        // Parsing the bare program name is how the rest of this repo builds a
        // default `Options` (see `cli_args` tests): flags come from the real
        // argv, everything else from env + settings files.
        let options = crate::cli_args::Options::try_parse_from(["codeness"]).ok()?;
        let settings = crate::config::Settings::load(&options).ok()?;
        let client = match settings.provider {
            Some(kind) => crate::api::ApiClient::new_for_provider(settings, kind).ok()?,
            None => crate::api::ApiClient::new(settings).ok()?,
        };
        // Legacy tags this call `querySource: 'prompt_suggestion'`
        // (`src/services/PromptSuggestion/promptSuggestion.ts:323`), which is not
        // on `FOREGROUND_529_RETRY_SOURCES`: an overload drops the suggestion
        // immediately instead of hammering a saturated endpoint
        // (`src/services/api/withRetry.ts:317-325`). Suggestions already swallow
        // every error (`Self::suggest`), so this only changes how fast that
        // swallow happens.
        let client = client.with_query_source("prompt_suggestion");
        Some(Self::new(Arc::new(client)))
    }
}

impl SuggestionProvider for ApiSuggestionProvider {
    fn suggest(&self, prompt: &str, transcript: &[Value]) -> Result<Option<String>> {
        let mut messages = vec![crate::api::Message::system(prompt.to_owned())];
        for message in transcript {
            let text = transcript_text(message);
            if text.is_empty() {
                continue;
            }
            let role = message
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("user");
            messages.push(if role == "assistant" {
                crate::api::Message::assistant(text)
            } else {
                crate::api::Message::user(&text)
            });
        }
        // `send` is the blocking, non-streaming text request. Errors are not
        // propagated: see the type's doc comment.
        Ok(match self.client.send(&messages) {
            Ok(text) => Some(text),
            Err(_) => None,
        })
    }
}

/// The transcript the guards read, as the wire-shaped `Message[]` the core
/// already consumes (`type`, `message.content`).
///
/// Sourced from the persisted session for this directory, NOT from the TUI's
/// `HistoryStore`: that store holds prompt submissions only, so a
/// history-derived transcript has zero assistant messages and would trip
/// legacy's `early_conversation` guard (`promptSuggestion.ts:142`, fewer than
/// two assistant messages) forever -- a wire that is technically connected and
/// behaviourally dead. `Session::messages` carries both roles, which is what
/// legacy's `context.messages` is.
///
/// `None` when there is no session yet for this directory (a first run), which
/// the caller treats as an empty transcript -- and an empty transcript is
/// exactly what legacy suppresses.
pub fn session_transcript(
    config_dir: &std::path::Path,
    cwd: &std::path::Path,
) -> Option<Vec<Value>> {
    let locator = crate::session::SessionLocator::new(config_dir).ok()?;
    let session = locator.latest_for_cwd(cwd).ok()??;
    Some(
        session
            .messages
            .iter()
            .map(|message| {
                json!({
                    "type": message.role,
                    "message": { "content": message.content.clone() },
                })
            })
            .collect(),
    )
}

/// The `promptSuggestion` AppState slot (`AppStateStore.ts:385-391`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SuggestionSlot {
    pub text: Option<String>,
    pub prompt_id: Option<String>,
    /// `shownAt` in ms, `0` == never shown (`markShown`).
    pub shown_at: u64,
    /// `acceptedAt` in ms, `0` == never accepted (`markAccepted`).
    pub accepted_at: u64,
    pub generation_request_id: Option<String>,
}

impl SuggestionSlot {
    /// `resetSuggestion` (`usePromptSuggestion.ts:66`).
    pub fn reset(&mut self) {
        self.text = None;
        self.prompt_id = None;
        self.shown_at = 0;
        self.accepted_at = 0;
        self.generation_request_id = None;
    }

    /// `markShown` (`:92`): stamps `shownAt` once, and only while text exists.
    pub fn mark_shown(&mut self, now_ms: u64) {
        if self.shown_at == 0 && self.text.is_some() {
            self.shown_at = now_ms;
        }
    }
}

enum Attempt {
    /// A worker thread owns the provider call.
    InFlight(JoinHandle<()>, Receiver<SuggestionGeneration>),
    /// The worker panicked or its sender dropped; stop trying.
    Lost,
}

/// What an attempt settled. Legacy routes both halves to
/// `logSuggestionSuppressed` / `setAppState`; this build has no analytics
/// transport, so the reason is recorded on the controller instead of dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    Ready { suggestion: String },
    Suppressed(&'static str),
}

/// Per-TUI-lifetime suggestion scheduler plus its display slot.
pub struct PromptSuggestionController {
    /// `appState.promptSuggestionEnabled`, latched once at startup.
    pub enabled: bool,
    pub slot: SuggestionSlot,
    /// Buffer text as of the last [`Self::note_input`], which is what makes the
    /// idle clock restart on a keystroke.
    last_text: String,
    idle_since: Instant,
    /// Transcript length the current/last attempt was built from, so one turn
    /// yields one suggestion rather than one per idle tick.
    attempted_for_len: usize,
    /// When the session store was last read. Bounds the repeat cost of a
    /// suppressed prompt; see [`READ_MIN_INTERVAL_MS`].
    last_read_at: Option<Instant>,
    attempt: Option<Attempt>,
    /// Suppression reasons seen this session, oldest first.
    pub suppressions: VecDeque<&'static str>,
    /// The most recent submission report, kept because this build has no
    /// analytics sink to hand it to. A diagnostic (or the future port of
    /// `logEvent`) reads it; discarding the return value at the call site would
    /// make the whole engagement measurement unobservable.
    pub last_outcome: Option<SubmissionOutcome>,
    provider: Arc<dyn SuggestionProvider>,
    config_dir: Option<PathBuf>,
    cwd: PathBuf,
    #[cfg(test)]
    transcript_override: Option<Vec<Value>>,
}

impl PromptSuggestionController {
    pub fn new(
        enabled: bool,
        provider: Arc<dyn SuggestionProvider>,
        config_dir: Option<PathBuf>,
        now: Instant,
    ) -> Self {
        let cwd = std::env::current_dir().unwrap_or_default();
        Self {
            enabled,
            slot: SuggestionSlot::default(),
            last_text: String::new(),
            idle_since: now,
            attempted_for_len: usize::MAX,
            last_read_at: None,
            attempt: None,
            suppressions: VecDeque::new(),
            last_outcome: None,
            provider,
            config_dir,
            cwd,
            #[cfg(test)]
            transcript_override: None,
        }
    }

    /// The ghost text, under legacy's display condition: nothing while the
    /// assistant is responding and nothing once the operator has typed
    /// (`usePromptSuggestion.ts:38-39`). Immutable so the renderer, which only
    /// holds `&InteractiveState`, can call it; [`Self::note_shown`] is the
    /// separate `markShown` stamp.
    pub fn displayable(&self, busy: bool) -> Option<&str> {
        if busy || !self.last_text.is_empty() {
            return None;
        }
        self.slot.text.as_deref().filter(|text| !text.is_empty())
    }

    /// `markShown` (`usePromptSuggestion.ts:92`), called from the draw path the
    /// legacy hook is attached to. Idempotent while a suggestion is showing.
    pub fn note_shown(&mut self, now_ms: u64) {
        self.slot.mark_shown(now_ms);
    }

    /// `markAccepted` (`usePromptSuggestion.ts:81`): only meaningful once a
    /// suggestion has been shown.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn mark_accepted(&mut self, now_ms: u64) {
        if self.slot.shown_at > 0 {
            self.slot.accepted_at = now_ms;
        }
    }

    /// Forget the current suggestion.
    pub fn reset(&mut self) {
        self.slot.reset();
    }

    /// Restart the idle clock when the buffer text changed.
    pub fn note_input(&mut self, text: &str, now: Instant) {
        if text != self.last_text {
            self.last_text = text.to_owned();
            self.idle_since = now;
        }
    }

    /// Whether the prompt loop may bother asking at all: enabled, nothing
    /// displayed, no live attempt, an empty buffer, the assistant not
    /// responding, and idle past [`IDLE_TRIGGER_MS`].
    ///
    /// `busy` and the empty-buffer test are legacy's DISPLAY conditions
    /// (`usePromptSuggestion.ts:38`); this TUI has no stop hook, so it also
    /// borrows them as its trigger conditions rather than inventing a second
    /// set.
    pub fn ready_to_ask(&self, now: Instant, busy: bool) -> bool {
        self.enabled
            && !busy
            && self.slot.text.is_none()
            && !matches!(self.attempt, Some(_))
            && self.last_text.is_empty()
            && now.duration_since(self.idle_since) >= Duration::from_millis(IDLE_TRIGGER_MS)
    }

    /// One turn yields one question: this transcript length has been asked
    /// about already.
    pub fn already_asked(&self, transcript_len: usize) -> bool {
        self.attempted_for_len == transcript_len
    }

    /// Drain a finished worker without blocking the draw loop.
    pub fn poll(&mut self) -> Option<Settled> {
        // Guard before `take`: an unconditional take would erase the `Lost`
        // marker on every call, and `Lost` is what stops the controller from
        // retrying a predictor that crashed.
        if !matches!(self.attempt, Some(Attempt::InFlight(_, _))) {
            return None;
        }
        // `join`ing the worker (below) needs the handle by value, which is why
        // the pair is moved out here rather than borrowed as it was originally.
        let Some(Attempt::InFlight(handle, receiver)) = self.attempt.take() else {
            unreachable!("guarded immediately above");
        };
        match receiver.try_recv() {
            Ok(generation) => {
                // The worker has sent, so its closure has returned; `join` only
                // reaps it. Its result is ignored deliberately: a suggestion
                // that arrived is one that arrived, and the prompt must not die
                // because a background predictor unwound after sending.
                let _ = handle.join();
                Some(match generation {
                    SuggestionGeneration::Ready {
                        suggestion,
                        prompt_id,
                        generation_request_id,
                    } => {
                        self.slot.text = Some(suggestion.clone());
                        self.slot.prompt_id = Some(prompt_id.as_str().to_owned());
                        self.slot.generation_request_id = generation_request_id;
                        Settled::Ready { suggestion }
                    }
                    SuggestionGeneration::Aborted => {
                        self.suppressions.push_back("aborted");
                        Settled::Suppressed("aborted")
                    }
                    SuggestionGeneration::Suppressed(reason) => {
                        self.suppressions.push_back(reason);
                        Settled::Suppressed(reason)
                    }
                })
            }
            Err(TryRecvError::Empty) => {
                self.attempt = Some(Attempt::InFlight(handle, receiver));
                None
            }
            Err(TryRecvError::Disconnected) => {
                // Nothing arrived and the sender is gone: the worker panicked.
                // `join` reaps it, and `Lost` stops further attempts for the
                // rest of the session -- retrying a predictor that crashes would
                // crash once per turn.
                let _ = handle.join();
                self.attempt = Some(Attempt::Lost);
                None
            }
        }
    }

    /// Read the transcript this controller is allowed to see.
    fn transcript(&self) -> Vec<Value> {
        #[cfg(test)]
        if let Some(transcript) = &self.transcript_override {
            return transcript.clone();
        }
        self.config_dir
            .as_deref()
            .and_then(|dir| session_transcript(dir, &self.cwd))
            .unwrap_or_default()
    }

    /// Replace the session-store read with a fixed transcript.
    ///
    /// The production source is a persisted session file (`session_transcript`);
    /// standing one up is a session-format concern this module does not own, so
    /// this is the seam that lets the guard chain and the provider call be
    /// asserted end to end.
    #[cfg(test)]
    pub fn use_transcript(&mut self, transcript: Vec<Value>) {
        self.transcript_override = Some(transcript);
    }

    /// Run the guard chain for the current transcript and, if it passes, start
    /// the provider call.
    ///
    /// A suggestion is produced only once the transcript has two assistant
    /// messages, which is legacy's own `early_conversation` guard
    /// (`promptSuggestion.ts:142`): a first run records the suppression and
    /// stays quiet. That is legacy behaviour, not a stub.
    ///
    /// The transcript read happens here, not in the caller, so an idle prompt
    /// touches the session store at most once per [`IDLE_TRIGGER_MS`] -- and
    /// never at all while the gate is closed, because [`Self::ready_to_ask`]
    /// short-circuits on `enabled` before this is reached. Since the gate is
    /// off unless `ENABLE_ENV` is set truthy (see [`enable_decision`]), the
    /// default path costs one boolean test per draw.
    pub fn ask(&mut self, snapshot: &GateSnapshot<'_>, now: Instant) -> Option<Settled> {
        // Two throttles, in cost order.
        //
        // 1. TIME. Without this an idle prompt re-reads the session store once
        //    per [`IDLE_TRIGGER_MS`] forever, because a suppression leaves
        //    nothing in the slot and so keeps `ready_to_ask` true.
        if self
            .last_read_at
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(READ_MIN_INTERVAL_MS))
        {
            return None;
        }
        let transcript = self.transcript();
        self.last_read_at = Some(now);
        // 2. ONE QUESTION PER CONVERSATION STATE. Compared against the length
        //    just read, not against a remembered copy of it -- the earlier
        //    version of this check compared two fields that are always written
        //    together, which could never notice a transcript that had grown.
        if self.already_asked(transcript.len()) {
            return None;
        }
        self.attempted_for_len = transcript.len();
        if let Some(reason) = gate_reason(snapshot) {
            self.suppressions.push_back(reason);
            return Some(Settled::Suppressed(reason));
        }

        let plan = prompt_suggestion::plan_suggestion_generation(&SuggestionGuardInputs {
            aborted: false,
            messages: &transcript,
            suppress: &suppress_state(snapshot),
            source: SuggestionSource::Cli,
        });
        let request = match plan {
            SuggestionPlan::Suppressed(guard) => {
                let reason = guard_reason(guard);
                self.suppressions.push_back(reason);
                return Some(Settled::Suppressed(reason));
            }
            SuggestionPlan::Generate(request) => request,
        };

        // The provider call blocks, so it runs off the draw thread: a slow or
        // unreachable endpoint must never freeze the prompt.
        let provider = Arc::clone(&self.provider);
        let prompt = request.prompt.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let started = std::thread::Builder::new()
            .name("prompt-suggestion".to_owned())
            .spawn(move || {
                let raw = provider.suggest(&prompt, &transcript).unwrap_or(None);
                let outcome = prompt_suggestion::finish_suggestion_generation(
                    false,
                    raw.as_deref(),
                    None,
                    request.prompt_id,
                );
                let _ = sender.send(outcome);
            });
        match started {
            Ok(handle) => {
                self.attempt = Some(Attempt::InFlight(handle, receiver));
                None
            }
            Err(_) => {
                self.attempt = Some(Attempt::Lost);
                None
            }
        }
    }
}

/// The prompt loop's one call into this module. Called from `run_tui`'s draw
/// iteration, which makes `tty::run_tui -> tty::prompt_suggestion::drive ->
/// prompt_suggestion::*` a production call chain, not a test-only one.
///
/// The three fields read off `InteractiveState` are copied BEFORE the
/// controller is borrowed mutably: `state.prompt_suggestion.as_mut()` and
/// `state.input` would otherwise be live borrows of the same struct.
pub fn drive(state: &mut tty::InteractiveState, now: Instant) -> Option<Settled> {
    // Copied out, not borrowed: `state.input.text()` and
    // `state.prompt_suggestion.as_mut()` would otherwise be live borrows of the
    // same struct.
    let text = state.input.text().to_string();
    let busy = state.busy;
    let in_plan_mode = state.permission_mode == crate::permissions::PermissionMode::Plan;
    let Some(controller) = state.prompt_suggestion.as_mut() else {
        return None;
    };
    controller.note_input(&text, now);
    // `poll` applies the settlement to the slot; returning it too is what lets
    // the prompt loop log the reason the way legacy hands the same value to
    // `logSuggestionSuppressed`. Swallowing it here was the bug: a caller could
    // never observe a suppression at all.
    if let Some(settled) = controller.poll() {
        return Some(settled);
    }
    if !controller.ready_to_ask(now, busy) {
        return None;
    }
    let snapshot = gate_snapshot(controller.enabled, in_plan_mode);
    controller.ask(&snapshot, now)
}

/// [`GateSnapshot`] for the TUI, from the two AppState fields this frontend
/// really tracks.
///
/// The remaining three have no counterpart here and are reported at legacy's
/// resting value, which is always the CONSERVATIVE direction -- it can only
/// suppress a suggestion, never invent one:
/// `pendingWorkerRequest`/`pendingSandboxRequest` (no worker or sandbox prompt
/// UI in this TUI), `elicitation.queue` (empty), and `currentLimits.status`
/// (`"allowed"`, the value `claudeAiLimits.ts` holds until a 429; there is no
/// Rust port of that module yet, so the external rate-limit branch of
/// `getSuggestionSuppressReason:114` can never fire from here).
pub fn gate_snapshot(enabled: bool, permission_mode_is_plan: bool) -> GateSnapshot<'static> {
    GateSnapshot {
        prompt_suggestion_enabled: enabled,
        pending_permission_request: false,
        elicitation_queue_len: 0,
        permission_mode_is_plan,
        user_type: user_type_marker(),
        limits_status: "allowed",
        // `run_tui` only runs on a real terminal, so this is false by
        // construction; the parameter exists for the SDK/print callers that
        // reuse [`gate_reason`].
        is_non_interactive_session: false,
    }
}

/// `process.env.USER_TYPE` mapped onto the one value legacy compares against.
fn user_type_marker() -> Option<&'static str> {
    (std::env::var("USER_TYPE").as_deref() == Ok("external")).then_some("external")
}

/// Legacy's `logOutcomeAtSubmission` (`usePromptSuggestion.ts:110`), which
/// PromptInput calls on EVERY submission while a suggestion is valid -- not
/// only on an accept. Returns what the engagement was, so the caller can hand
/// it to analytics the way legacy hands the same object to `logEvent`.
///
/// `None` when there is nothing to report, which is legacy's first line:
/// `if (!isValidSuggestion) return` -- and `isValidSuggestion` is
/// `suggestionText && shownAt > 0`, so a suggestion that was produced but never
/// drawn is NOT counted as ignored. The slot is then left alone; legacy's
/// `resetSuggestion` only runs after a report (`!opts?.skipReset`).
pub fn record_submission(
    state: &mut tty::InteractiveState,
    final_input: &str,
    now_ms: u64,
) -> Option<SubmissionOutcome> {
    let controller = state.prompt_suggestion.as_mut()?;
    let shown_at = controller.slot.shown_at;
    let accepted_at = controller.slot.accepted_at;
    let suggestion = controller.slot.text.clone()?;
    if shown_at == 0 {
        return None;
    }
    // Legacy's two accept routes: Tab stamps `acceptedAt` (`markAccepted`), and
    // an Enter that submits the ghost text verbatim counts as an accept too.
    let tab_was_pressed = accepted_at > shown_at;
    let was_accepted = tab_was_pressed || final_input == suggestion;
    let payload = prompt_suggestion::log_suggestion_outcome(
        &suggestion,
        final_input,
        shown_at as i64,
        now_ms as i64,
    );
    // Read the join fields BEFORE `reset`: a struct literal evaluates its
    // fields in source order, so referencing them after the clear would report
    // `None` for both and silently break the RL dataset join legacy keeps.
    let prompt_id = controller.slot.prompt_id.clone();
    let generation_request_id = controller.slot.generation_request_id.clone();
    controller.reset();
    let outcome = SubmissionOutcome {
        payload,
        accept_method: if !was_accepted {
            None
        } else if tab_was_pressed {
            Some("tab")
        } else {
            Some("enter")
        },
        prompt_id,
        generation_request_id,
    };
    // Retained as well as returned: this build has no analytics sink to hand it
    // to (see the type's doc comment), so dropping the return value at the call
    // site would erase the measurement entirely.
    controller.last_outcome = Some(outcome.clone());
    Some(outcome)
}

/// A submission report: the core's computed fields plus the three legacy
/// `logEvent` extras that are not durations (which accept, and the RL join id).
#[derive(Clone, Debug, PartialEq)]
pub struct SubmissionOutcome {
    pub payload: prompt_suggestion::SuggestionOutcomePayload,
    /// `acceptMethod`: `"tab"` | `"enter"` | `None` (ignored).
    pub accept_method: Option<&'static str>,
    pub prompt_id: Option<String>,
    pub generation_request_id: Option<String>,
}

/// `SuggestionGuard` -> legacy's `logSuggestionSuppressed` reason string.
pub fn guard_reason(guard: prompt_suggestion::SuggestionGuard) -> &'static str {
    use prompt_suggestion::SuggestionGuard as Guard;
    match guard {
        Guard::Aborted => "aborted",
        Guard::EarlyConversation => "early_conversation",
        Guard::LastResponseError => "last_response_error",
        Guard::CacheCold => "cache_cold",
        Guard::Suppressed(reason) => reason,
    }
}

/// `Date.now()`, so the port keeps legacy's units in the slot timestamps.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_transcript_preserves_read_interval_and_attempted_length() {
        let now = Instant::now();
        let interval = Duration::from_millis(READ_MIN_INTERVAL_MS);
        let mut controller =
            PromptSuggestionController::new(true, Arc::new(NoSuggestionProvider), None, now);
        // This gate is deterministic even when the environment overrides enablement.
        let gate = GateSnapshot {
            is_non_interactive_session: true,
            ..gate_snapshot(true, false)
        };
        let user = json!({"type": "user", "message": {"content": "first"}});
        controller.use_transcript(vec![user.clone()]);
        let disabled = Some(Settled::Suppressed("disabled"));
        assert_eq!(controller.ask(&gate, now), disabled);
        assert!(controller.already_asked(1));

        let reply = json!({"type": "assistant", "message": {"content": "second"}});
        controller.use_transcript(vec![reply.clone()]);
        assert_eq!(controller.transcript(), vec![reply.clone()]);
        assert_eq!(controller.ask(&gate, now + interval), None);

        controller.use_transcript(vec![user, reply]);
        let due = now + interval * 2;
        assert_eq!(controller.ask(&gate, due - Duration::from_millis(1)), None);
        assert!(controller.already_asked(1));
        assert_eq!(controller.ask(&gate, due), disabled);
        assert!(controller.already_asked(2));
        assert_eq!(controller.suppressions, ["disabled", "disabled"]);
    }

    #[test]
    fn drive_tracks_input_and_submission_resets_only_a_shown_suggestion() {
        let now = Instant::now();
        let mut state = tty::InteractiveState::with_history(
            tty::HistoryStore::in_memory("suggestion-test", None),
            (80, 24),
        );
        let mut controller =
            PromptSuggestionController::new(true, Arc::new(NoSuggestionProvider), None, now);
        controller.slot.text = Some("run tests".into());
        controller.slot.prompt_id = Some("prompt".into());
        controller.slot.generation_request_id = Some("request".into());
        state.prompt_suggestion = Some(controller);

        state.input.set_text("draft");
        assert_eq!(drive(&mut state, now), None);
        let controller = state.prompt_suggestion.as_ref().unwrap();
        assert_eq!(controller.displayable(false), None);
        assert_eq!(record_submission(&mut state, "draft", 10), None);

        state.input.clear();
        assert_eq!(drive(&mut state, now), None);
        let controller = state.prompt_suggestion.as_mut().unwrap();
        assert_eq!(controller.displayable(false), Some("run tests"));
        controller.note_shown(20);
        controller.mark_accepted(30);
        let outcome = record_submission(&mut state, "run tests again", 40).unwrap();
        assert_eq!(outcome.accept_method, Some("tab"));
        assert_eq!(outcome.prompt_id.as_deref(), Some("prompt"));
        assert_eq!(outcome.generation_request_id.as_deref(), Some("request"));
        let controller = state.prompt_suggestion.as_ref().unwrap();
        assert_eq!(controller.slot, SuggestionSlot::default());
        assert_eq!(controller.last_outcome.as_ref(), Some(&outcome));
        assert_eq!(record_submission(&mut state, "run tests again", 50), None);
    }
}
