//! Port of `src/bridge/initReplBridge.ts` (569 lines).
//!
//! REPL-specific wrapper around `initBridgeCore`. Owns the parts that read
//! bootstrap state — gates, cwd, session ID, git context, OAuth, title
//! derivation — then delegates to the bootstrap-free core.
//!
//! The TypeScript entry point is `initReplBridge(options?: InitBridgeOptions):
//! Promise<ReplBridgeHandle | null>`. It has no side effects that are not
//! service calls: it resolves configuration, walks a fixed gate sequence, and
//! returns either `null` (with an optional `onStateChange('failed', detail)`)
//! or delegates to one of two cores (`initEnvLessBridgeCore` for the v2
//! env-less path, `initBridgeCore` for the v1 env-based path).
//!
//! ## Shape of this port
//!
//! The surrounding services (GrowthBook, OAuth keychain, policy limits,
//! session storage, git, the Haiku title generator, and the transports) are
//! not owned by this module. They are injected through [`BridgeDeps`]. The
//! result of the run is an explicit [`InitBridgeOutcome`]: every `return null`
//! branch becomes `Skipped`, and the two delegation paths become `EnvBased` /
//! `EnvLess` parameter packets. This keeps the gate ordering, the exact error
//! text, and the title state machine testable without network or keychain.
//!
//! The word-slug generator is consumed directly from the existing Rust port:
//! `generate_short_word_slug` at `rust/words.rs:837` (legacy
//! `src/utils/words.ts:796`).
//!
//! ## Branches that are NOT ported here (see `.loop/r92-bridge-init/LANE-NOTE.md`)
//!
//! - The delegation itself: `initBridgeCore` (`src/bridge/replBridge.ts`) and
//!   `initEnvLessBridgeCore` (`src/bridge/remoteBridgeCore.ts`) are parallel
//!   lanes, so no handle is created. The parameter packets carry everything
//!   this file computes.
//! - `createBridgeSession` / `archiveBridgeSession` (`src/bridge/createSession.ts`),
//!   including the archive failure log
//!   ``[bridge:repl] archiveBridgeSession threw: ${errorMessage(err)}``.
//! - `toSDKMessages`, `handleOAuth401Error`, `getPollIntervalConfig`.
//! - The `feature('KAIROS')` compile-time guard is modelled as
//!   [`BridgeDeps::kairos_enabled`] (default `false`, matching a build without
//!   the flag).
//! - `HISTORY_SNIP` projection inside `getMessagesAfterCompactBoundary`
//!   (`src/utils/messages.ts:4653`); the compact-boundary slice itself is
//!   ported.
//! - Wiring `TitleDeriver::on_user_message` into the transport's
//!   `writeMessages()` drain.

// Landed by lane r92-bridge-init as a tested library. No production caller yet:
// the transport delegation (`initBridgeCore` / `initEnvLessBridgeCore`) is not
// ported, so declaring the module here exposes only its pure surface. Remove
// this suppression when the transport is wired.

use std::collections::HashSet;

use crate::words::{Rng, generate_short_word_slug};

/// `TITLE_MAX_LEN` — `src/bridge/initReplBridge.ts:536`.
pub const TITLE_MAX_LEN: usize = 50;

/// `generateSessionTitle(input, AbortSignal.timeout(15_000))` — `initReplBridge.ts:347`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TITLE_GENERATION_TIMEOUT_MS: u64 = 15_000;

/// Default for `tengu_bridge_initial_history_cap` — `initReplBridge.ts:399`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INITIAL_HISTORY_CAP_DEFAULT: u64 = 200;
/// Refresh TTL for the same GrowthBook value — `initReplBridge.ts:400`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INITIAL_HISTORY_CAP_TTL_MS: u64 = 5 * 60 * 1000;

/// Stored OAuth records and the legacy secure-storage sidecar are small JSON
/// documents. Both are read through the DPAPI-aware helper with an explicit
/// bound so a corrupt or replaced file fails closed.
const MAX_STORED_OAUTH_BYTES: u64 = 256 * 1024;
const MAX_SECURE_STORAGE_BYTES: u64 = 1024 * 1024;

fn read_oauth_document(config_dir: &std::path::Path) -> anyhow::Result<serde_json::Value> {
    let path = config_dir.join("oauth.json");
    let contents = crate::auth::read_private_credential_file(
        &path,
        MAX_STORED_OAUTH_BYTES,
        "OAuth credentials",
        "run `codeness auth login` to replace the file",
    )?;
    serde_json::from_slice(&contents).map_err(|error| {
        anyhow::anyhow!(
            "invalid OAuth credentials {}; run `codeness auth login` to replace the file: {error}",
            path.display()
        )
    })
}

fn read_private_json_document(path: &std::path::Path) -> Option<serde_json::Value> {
    let contents = crate::auth::read_private_credential_file(
        path,
        MAX_SECURE_STORAGE_BYTES,
        "secure credential store",
        "re-enroll the trusted device or repair the credentials file",
    )
    .ok()?;
    serde_json::from_slice(&contents).ok()
}

/// `MAX_CONVERSATION_TEXT` — `src/utils/sessionTitle.ts:26`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_CONVERSATION_TEXT: usize = 1000;

// `SYNTHETIC_MESSAGES` — `src/utils/messages.ts:302-308`.
pub const INTERRUPT_MESSAGE: &str = "[Request interrupted by user]";
pub const INTERRUPT_MESSAGE_FOR_TOOL_USE: &str = "[Request interrupted by user for tool use]";
pub const CANCEL_MESSAGE: &str = "The user doesn't want to take this action right now. STOP what you are doing and wait for the user to tell you how to proceed.";
pub const REJECT_MESSAGE: &str = "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed.";
pub const NO_RESPONSE_REQUESTED: &str = "No response requested.";

const SYNTHETIC_MESSAGES: [&str; 5] = [
    INTERRUPT_MESSAGE,
    INTERRUPT_MESSAGE_FOR_TOOL_USE,
    CANCEL_MESSAGE,
    REJECT_MESSAGE,
    NO_RESPONSE_REQUESTED,
];

/// `BridgeState` — `src/bridge/replBridge.ts:83`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum BridgeState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Ready,
    Connected,
    Reconnecting,
    Failed,
}

/// `BridgeWorkerType` — `src/bridge/types.ts:79`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeWorkerType {
    ClaudeCode,
    ClaudeCodeAssistant,
}

impl BridgeWorkerType {
    /// The opaque `metadata.worker_type` string the backend receives.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            BridgeWorkerType::ClaudeCode => "claude_code",
            BridgeWorkerType::ClaudeCodeAssistant => "claude_code_assistant",
        }
    }
}

/// `{ ok: true } | { ok: false; error: string }` — the
/// `onSetPermissionMode` verdict (`initReplBridge.ts:73-75`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SetPermissionModeResult {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Ok,
    Err(String),
}

/// Local mirror of the `Message` fields `initReplBridge` reads. The real
/// message tree is owned by the message lane; this is the projection the
/// wrapper needs (`message.type`, `isMeta`, `toolUseResult`,
/// `isCompactSummary`, `isVisibleInTranscriptOnly`, `origin.kind`,
/// `message.message.content`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BridgeMessage {
    /// `msg.type` — `user`, `assistant`, `system`, `progress`, `attachment`, …
    pub message_type: String,
    /// `msg.subtype` (only read for compact-boundary detection).
    pub subtype: Option<String>,
    pub is_meta: bool,
    pub tool_use_result: bool,
    pub is_compact_summary: bool,
    /// `msg.isVisibleInTranscriptOnly` — set only on the compact-summary /
    /// synthetic projection (`src/utils/messages.ts:478`,
    /// `isVisibleInTranscriptOnly?: true`). Carried for the MessageSelector
    /// filter (`selectableUserMessagesFilter`,
    /// `src/components/MessageSelector.tsx:780`); the bridge never reads it.
    /// `#[serde(default)]` is not needed — this is a hand-built struct, not
    /// deserialized — and the flag positionally composes with the existing
    /// `..BridgeMessage::user_text("…")` / `..BridgeMessage::default()`
    /// construction sites, all of which already use struct-update syntax.
    pub is_visible_in_transcript_only: bool,
    /// `msg.origin?.kind`; `None` when `origin` is absent.
    pub origin_kind: Option<String>,
    /// `msg.message.content`.
    pub content: MessageContent,
}

impl BridgeMessage {
    /// Convenience constructor for a plain user text message.
    pub fn user_text(text: &str) -> Self {
        Self {
            message_type: "user".to_string(),
            content: MessageContent::Text(text.to_string()),
            ..Self::default()
        }
    }

    /// Convenience constructor for a plain assistant text message.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn assistant_text(text: &str) -> Self {
        Self {
            message_type: "assistant".to_string(),
            content: MessageContent::Text(text.to_string()),
            ..Self::default()
        }
    }
}

/// `message.message.content` — a string, an array of content blocks, or an
/// unmodelled shape (`null`/unknown).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MessageContent {
    Text(String),
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Blocks(Vec<ContentBlock>),
    #[default]
    Other,
}

/// One `ContentBlockParam` as far as title extraction cares.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContentBlock {
    pub block_type: String,
    pub text: Option<String>,
}

impl ContentBlock {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn text(text: &str) -> Self {
        Self {
            block_type: "text".to_string(),
            text: Some(text.to_string()),
        }
    }
}

/// Global config slice used by the cross-process backoff —
/// `src/utils/config.ts` fields read at `initReplBridge.ts:187-190`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlobalConfig {
    pub bridge_oauth_dead_expires_at: Option<i64>,
    pub bridge_oauth_dead_fail_count: Option<u32>,
}

/// `getClaudeAIOAuthTokens()` — only the fields read here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthTokens {
    pub access_token: String,
    pub expires_at: Option<i64>,
}

/// A `'failed'` state transition (`onStateChange('failed', detail)`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateChange {
    pub state: BridgeState,
    pub detail: Option<String>,
}

fn failed(detail: &str) -> StateChange {
    StateChange {
        state: BridgeState::Failed,
        detail: Some(detail.to_string()),
    }
}

/// Why `initReplBridge` returned `null`. The strings match the `reason`
/// analytics value passed to `logBridgeSkip` (`src/bridge/debugUtils.ts:128`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    NotEnabled,
    NoOauth,
    PolicyDenied,
    /// Cross-process backoff for a provably dead token. Legacy does not emit
    /// `tengu_bridge_repl_skipped` for this branch — only a debug log.
    OauthBackoff,
    OauthExpiredUnrefreshable,
    NoOrgUuid,
    VersionTooOld,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::NotEnabled => "not_enabled",
            SkipReason::NoOauth => "no_oauth",
            SkipReason::PolicyDenied => "policy_denied",
            SkipReason::OauthBackoff => "cross_process_backoff",
            SkipReason::OauthExpiredUnrefreshable => "oauth_expired_unrefreshable",
            SkipReason::NoOrgUuid => "no_org_uuid",
            SkipReason::VersionTooOld => "version_too_old",
        }
    }
}

/// The observed side effects of a skip. `init_repl_bridge` also *performs*
/// these (callback + deps logging + config save); this struct lets tests
/// assert on them without a recorder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeSkip {
    pub reason: SkipReason,
    /// `onStateChange` argument, if the branch made one.
    pub state_change: Option<StateChange>,
    /// Debug message (`logBridgeSkip`'s `debugMsg`, or `logForDebugging`).
    pub debug_message: Option<String>,
    pub debug_level: Option<&'static str>,
    /// True when the branch calls `logBridgeSkip` (emits
    /// `tengu_bridge_repl_skipped`); false for the backoff branch.
    pub analytics: bool,
    /// `logBridgeSkip`'s `v2` flag.
    pub v2: Option<bool>,
    /// `saveGlobalConfig(...)` payload for the expired-token branch.
    pub saved_config: Option<GlobalConfig>,
}

/// Pass-through callbacks. Legacy hands these to the core unchanged.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeCallbacks {
    /// `onInboundMessage?: (msg: SDKMessage) => void | Promise<void>`
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub on_inbound_message: Option<Box<dyn FnMut(serde_json::Value)>>,
    /// `onPermissionResponse?: (response: SDKControlResponse) => void`
    pub on_permission_response: Option<Box<dyn FnMut(serde_json::Value)>>,
    pub on_interrupt: Option<Box<dyn FnMut()>>,
    pub on_set_model: Option<Box<dyn FnMut(Option<String>)>>,
    pub on_set_max_thinking_tokens: Option<Box<dyn FnMut(Option<i64>)>>,
    pub on_set_permission_mode: Option<Box<dyn FnMut(&str) -> SetPermissionModeResult>>,
    pub on_state_change: Option<Box<dyn FnMut(BridgeState, Option<&str>)>>,
}

impl Default for BridgeCallbacks {
    fn default() -> Self {
        Self {
            on_inbound_message: None,
            on_permission_response: None,
            on_interrupt: None,
            on_set_model: None,
            on_set_max_thinking_tokens: None,
            on_set_permission_mode: None,
            on_state_change: None,
        }
    }
}

/// `InitBridgeOptions` — `src/bridge/initReplBridge.ts:59-108`.
pub struct InitBridgeOptions {
    pub on_inbound_message: Option<Box<dyn FnMut(serde_json::Value)>>,
    pub on_permission_response: Option<Box<dyn FnMut(serde_json::Value)>>,
    pub on_interrupt: Option<Box<dyn FnMut()>>,
    pub on_set_model: Option<Box<dyn FnMut(Option<String>)>>,
    pub on_set_max_thinking_tokens: Option<Box<dyn FnMut(Option<i64>)>>,
    pub on_set_permission_mode: Option<Box<dyn FnMut(&str) -> SetPermissionModeResult>>,
    pub on_state_change: Option<Box<dyn FnMut(BridgeState, Option<&str>)>>,
    pub initial_messages: Vec<BridgeMessage>,
    /// Explicit session name from `/remote-control <name>`.
    pub initial_name: Option<String>,
    /// Fresh view of the full conversation at call time.
    pub get_messages: Option<Box<dyn Fn() -> Vec<BridgeMessage>>>,
    /// UUIDs already flushed in a prior bridge session. Mutated in place in
    /// legacy; here it is passed to the transport, which owns the mutation.
    pub previously_flushed_uuids: Option<HashSet<String>>,
    pub perpetual: bool,
    pub outbound_only: bool,
    pub tags: Vec<String>,
}

impl Default for InitBridgeOptions {
    fn default() -> Self {
        Self {
            on_inbound_message: None,
            on_permission_response: None,
            on_interrupt: None,
            on_set_model: None,
            on_set_max_thinking_tokens: None,
            on_set_permission_mode: None,
            on_state_change: None,
            initial_messages: Vec::new(),
            initial_name: None,
            get_messages: None,
            previously_flushed_uuids: None,
            perpetual: false,
            outbound_only: false,
            tags: Vec::new(),
        }
    }
}

impl InitBridgeOptions {
    fn take_callbacks(&mut self) -> BridgeCallbacks {
        BridgeCallbacks {
            on_inbound_message: self.on_inbound_message.take(),
            on_permission_response: self.on_permission_response.take(),
            on_interrupt: self.on_interrupt.take(),
            on_set_model: self.on_set_model.take(),
            on_set_max_thinking_tokens: self.on_set_max_thinking_tokens.take(),
            on_set_permission_mode: self.on_set_permission_mode.take(),
            on_state_change: self.on_state_change.take(),
        }
    }
}

/// Parameters legacy passes to `initBridgeCore` (v1 env-based path) —
/// `src/bridge/replBridge.ts:91-200`, restricted to the values this wrapper
/// computes. Service closures (`createSession`, `archiveSession`,
/// `getAccessToken`, `onAuth401`, `toSDKMessages`, `getPollIntervalConfig`)
/// are assembled by the wiring lane from [`BridgeDeps`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BridgeCoreParams {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub dir: String,
    pub machine_name: String,
    pub branch: String,
    pub git_repo_url: Option<String>,
    pub title: String,
    pub base_url: String,
    pub session_ingress_url: String,
    pub worker_type: BridgeWorkerType,
    pub initial_history_cap: u64,
    pub initial_messages: Vec<BridgeMessage>,
    pub previously_flushed_uuids: Option<HashSet<String>>,
    pub callbacks: BridgeCallbacks,
    /// `onUserMessage` state machine plus the `getCurrentTitle` fallback.
    pub title_deriver: TitleDeriver,
    pub perpetual: bool,
}

/// Parameters legacy passes to `initEnvLessBridgeCore` (v2 path) —
/// `initReplBridge.ts:445-475`. Note that `previouslyFlushedUUIDs` is
/// deliberately absent (comment at `initReplBridge.ts:455-462`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnvLessBridgeParams {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub base_url: String,
    pub org_uuid: String,
    pub title: String,
    pub initial_history_cap: u64,
    pub initial_messages: Vec<BridgeMessage>,
    pub callbacks: BridgeCallbacks,
    pub title_deriver: TitleDeriver,
    pub outbound_only: bool,
    pub tags: Vec<String>,
}

/// Result of [`init_repl_bridge`].
pub enum InitBridgeOutcome {
    Skipped(BridgeSkip),
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    EnvBased(BridgeCoreParams),
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    EnvLess(EnvLessBridgeParams),
}

/// Every external service `initReplBridge` touches. All methods are
/// synchronous; the legacy `await`s are represented by the sync return.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait BridgeDeps {
    fn now_ms(&mut self) -> i64;
    /// `isBridgeEnabledBlocking()` — `src/bridge/bridgeEnabled.ts:46`.
    fn is_bridge_enabled_blocking(&mut self) -> bool;
    /// `getBridgeTokenOverride()` — `src/bridge/bridgeConfig.ts:24`.
    fn bridge_token_override(&mut self) -> Option<String>;
    /// `getBridgeAccessToken()` — `src/bridge/bridgeConfig.ts:38`.
    fn bridge_access_token(&mut self) -> Option<String>;
    fn wait_for_policy_limits_to_load(&mut self);
    /// `isPolicyAllowed(policy)` — `src/services/policyLimits/index.ts`.
    fn is_policy_allowed(&mut self, policy: &str) -> bool;
    fn global_config(&mut self) -> GlobalConfig;
    fn save_global_config(&mut self, config: GlobalConfig);
    fn oauth_tokens(&mut self) -> Option<OAuthTokens>;
    fn check_and_refresh_oauth_token_if_needed(&mut self);
    /// `getBridgeBaseUrl()` — `src/bridge/bridgeConfig.ts:46`.
    fn bridge_base_url(&mut self) -> String;
    fn session_id(&mut self) -> Option<String>;
    /// `getCurrentSessionTitle(sessionId)` — `src/utils/sessionStorage.ts:2785`.
    fn current_session_title(&mut self, session_id: &str) -> Option<String>;
    /// `getFeatureValue_CACHED_WITH_REFRESH('tengu_bridge_initial_history_cap', 200, 5m)`.
    fn initial_history_cap(&mut self) -> u64;
    /// `getOrganizationUUID()` — `src/services/oauth/client.ts`.
    fn organization_uuid(&mut self) -> Option<String>;
    /// `isEnvLessBridgeEnabled()` — `src/bridge/bridgeEnabled.ts:158`.
    fn is_env_less_bridge_enabled(&mut self) -> bool;
    /// `checkEnvLessBridgeMinVersion()` — `src/bridge/envLessBridgeConfig.ts:147`.
    fn env_less_min_version_error(&mut self) -> Option<String>;
    /// `checkBridgeMinVersion()` — `src/bridge/bridgeEnabled.ts:176`.
    fn bridge_min_version_error(&mut self) -> Option<String>;
    /// `getBranch()` — `src/utils/git.ts:261`.
    fn git_branch(&mut self) -> String;
    /// `getRemoteUrl()` — `src/utils/git.ts:269`.
    fn git_remote_url(&mut self) -> Option<String>;
    /// `process.env.USER_TYPE`.
    fn user_type(&self) -> Option<String>;
    /// `process.env.CLAUDE_BRIDGE_SESSION_INGRESS_URL`.
    fn session_ingress_url_env(&self) -> Option<String>;
    /// `isAssistantMode()` behind `feature('KAIROS')`.
    fn is_assistant_mode(&mut self) -> bool;
    /// `feature('KAIROS')` — a build-time constant. Defaults to `false` for a
    /// build without the flag, which is what the Rust binary is.
    fn kairos_enabled(&self) -> bool {
        false
    }
    /// `getOriginalCwd()`.
    fn original_cwd(&mut self) -> String;
    /// `hostname()` from `node:os`.
    fn hostname(&mut self) -> String;
    /// `generateSessionTitle(input, 15s)` — `src/utils/sessionTitle.ts:79`.
    /// Never rejects; returns `None` on failure.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn generate_session_title(&mut self, input: &str) -> Option<String>;
    /// Fire-and-forget `updateBridgeSessionTitle(...).catch(() => {})`.
    fn update_bridge_session_title(&mut self, bridge_session_id: &str, title: &str);
    /// `setCseShimGate(isCseShimEnabled)` — `src/bridge/sessionIdCompat.ts`.
    fn set_cse_shim_gate(&mut self, enabled: bool);
    /// `isCseShimEnabled()` — `src/bridge/bridgeEnabled.ts:167`.
    fn cse_shim_enabled(&mut self) -> bool;
    /// `logForDebugging(message, { level })`.
    fn log_debug(&mut self, message: &str, level: Option<&'static str>);
    /// `logBridgeSkip(reason, debugMsg?, v2?)` — `src/bridge/debugUtils.ts:128`.
    fn log_bridge_skip(&mut self, reason: &str, debug_message: Option<&str>, v2: Option<bool>);
}

// ─── Production deps ─────────────────────────────────────────────────────────
//
// The first concrete [`BridgeDeps`]: every method maps onto a real Rust
// subsystem, and the two unported seams fail closed with the reason named
//
// - `is_bridge_enabled_blocking`: subscriber + GrowthBook
//   `tengu_ccr_bridge`. The gate has no Rust counterpart, so this is `false`
//   for every account today and `init_repl_bridge` skips at step 1 — the
//   same verdict legacy gives an account the gate does not cover.
// - `initial_history_cap`: the same GrowthBook-backed feature value
//   (`tengu_bridge_initial_history_cap`, default 200), also `false`-shaped
//   without the gate; the shipped default applies.
// - `generate_session_title`: needs a model call (Haiku, 15 s) from inside a
//   deps method; the transport owns title generation, so this is `None`
//   (legacy also never rejects here).
// - `update_bridge_session_title`: telemetry/analytics sink, unported in
//   this tree's analytics posture; recorded as a no-op so the call ordering
//   is preserved for the wiring lane.

/// Production [`BridgeDeps`] over this crate's config/auth/git subsystems.
pub struct ProductionBridgeDeps {
    config_dir: std::path::PathBuf,
}

impl ProductionBridgeDeps {
    pub fn new(config_dir: std::path::PathBuf) -> Self {
        Self { config_dir }
    }

    fn now_ms(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0)
    }
}

impl BridgeDeps for ProductionBridgeDeps {
    fn now_ms(&mut self) -> i64 {
        ProductionBridgeDeps::now_ms(self)
    }

    fn is_bridge_enabled_blocking(&mut self) -> bool {
        // `feature('BRIDGE_MODE')` is statically false in the restored build
        // this binary was ported from, so legacy's blocking check answers
        // false before either leg; the GrowthBook leg is unported as well.
        // The subscriber leg is computed for real so the verdict is ready
        // the moment a gate lands.
        let _ = crate::auth::stored_subscriber_flags(&self.config_dir);
        false
    }

    fn bridge_token_override(&mut self) -> Option<String> {
        if std::env::var("USER_TYPE").ok().as_deref() == Some("ant") {
            std::env::var("CLAUDE_BRIDGE_OAUTH_TOKEN")
                .ok()
                .filter(|token| !token.trim().is_empty())
        } else {
            None
        }
    }

    fn bridge_access_token(&mut self) -> Option<String> {
        crate::auth::stored_access_token(&self.config_dir)
    }

    fn wait_for_policy_limits_to_load(&mut self) {
        // Rust loads policy restrictions synchronously with the settings
        // chain; there is no async load to wait for.
    }

    fn is_policy_allowed(&mut self, policy: &str) -> bool {
        let cache = crate::policy_limits::cache_path(&self.config_dir);
        let restrictions = crate::policy_limits::load_cached_restrictions(&cache);
        // `isEssentialTrafficOnly()` (`privacyLevel.ts:34`): presence of
        // `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, not its value. The
        // analytics port carries that exact presence rule.
        let essential =
            crate::analytics::is_essential_traffic_only(&|name| std::env::var(name).ok());
        crate::policy_limits::is_policy_allowed(restrictions.as_ref(), policy, essential)
    }

    fn global_config(&mut self) -> GlobalConfig {
        let path = crate::config::SettingsPaths::resolve_with_settings(None)
            .ok()
            .map(|paths| paths.legacy_global_config_file())
            .filter(|path| path.is_file());
        let value = path
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        GlobalConfig {
            bridge_oauth_dead_expires_at: value
                .as_ref()
                .and_then(|value| value.get("bridgeOauthDeadExpiresAt"))
                .and_then(serde_json::Value::as_i64),
            bridge_oauth_dead_fail_count: value
                .as_ref()
                .and_then(|value| value.get("bridgeOauthDeadFailCount"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|count| u32::try_from(count).ok()),
        }
    }

    fn save_global_config(&mut self, config: GlobalConfig) {
        let Ok(paths) = crate::config::SettingsPaths::resolve_with_settings(None) else {
            return;
        };
        let path = paths.legacy_global_config_file();
        let mut value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .unwrap_or_else(|| serde_json::Value::Object(Default::default()));
        if let Some(object) = value.as_object_mut() {
            match config.bridge_oauth_dead_expires_at {
                Some(expires_at) => {
                    object.insert(
                        "bridgeOauthDeadExpiresAt".to_owned(),
                        serde_json::Value::from(expires_at),
                    );
                }
                None => {
                    object.remove("bridgeOauthDeadExpiresAt");
                }
            }
            match config.bridge_oauth_dead_fail_count {
                Some(count) => {
                    object.insert(
                        "bridgeOauthDeadFailCount".to_owned(),
                        serde_json::Value::from(count),
                    );
                }
                None => {
                    object.remove("bridgeOauthDeadFailCount");
                }
            }
        }
        let parent = path.parent().map(std::path::Path::to_path_buf);
        if let Some(parent) = parent {
            let _ = std::fs::create_dir_all(&parent);
        }
        let _ = std::fs::write(
            &path,
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned()),
        );
    }

    fn oauth_tokens(&mut self) -> Option<OAuthTokens> {
        let value = read_oauth_document(&self.config_dir).ok()?;
        let record = value.get("account").unwrap_or(&value);
        let access_token = record
            .get("access_token")
            .or_else(|| record.get("accessToken"))?
            .as_str()?
            .to_owned();
        Some(OAuthTokens {
            access_token,
            expires_at: record
                .get("expires_at")
                .or_else(|| record.get("expiresAt"))
                .and_then(serde_json::Value::as_i64),
        })
    }

    fn check_and_refresh_oauth_token_if_needed(&mut self) {
        // Best-effort: a failed refresh leaves the stored record untouched
        // (legacy's force-mode recovery re-reads storage first; ours is the
        // documented no-op for a freshly-checked token).
        let _ = crate::auth::refresh_stored_oauth(&self.config_dir, "");
    }

    fn bridge_base_url(&mut self) -> String {
        if std::env::var("USER_TYPE").ok().as_deref() == Some("ant")
            && let Ok(override_url) = std::env::var("CLAUDE_BRIDGE_BASE_URL")
            && !override_url.trim().is_empty()
        {
            return override_url;
        }
        crate::files_api::DEFAULT_API_BASE_URL.to_owned()
    }

    fn session_id(&mut self) -> Option<String> {
        // The REPL session id is owned by the interactive loop, which does
        // not expose it to the deps yet; `None` falls through to the slug
        // title, exactly like legacy without a session.
        None
    }

    fn current_session_title(&mut self, _session_id: &str) -> Option<String> {
        // Session titles live in session storage (`sessionStorage.ts:2785`),
        // which the bridge wiring lane owns; the slug fallback applies.
        None
    }

    fn initial_history_cap(&mut self) -> u64 {
        // GrowthBook default (`tengu_bridge_initial_history_cap`).
        200
    }

    fn organization_uuid(&mut self) -> Option<String> {
        let value = read_oauth_document(&self.config_dir).ok()?;
        let account = value.get("account").unwrap_or(&value);
        account
            .get("organization")
            .and_then(|organization| organization.get("uuid"))
            .or_else(|| account.get("organizationUuid"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    }

    fn is_env_less_bridge_enabled(&mut self) -> bool {
        // `isEnvLessBridgeEnabled()` (`bridgeEnabled.ts:158`) is gated on the
        // same unported entitlement; fail closed like the blocking check.
        false
    }

    fn env_less_min_version_error(&mut self) -> Option<String> {
        None
    }

    fn bridge_min_version_error(&mut self) -> Option<String> {
        None
    }

    fn git_branch(&mut self) -> String {
        std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default()
    }

    fn git_remote_url(&mut self) -> Option<String> {
        std::process::Command::new("git")
            .args(["remote", "get-url", "origin"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|url| !url.is_empty())
    }

    fn user_type(&self) -> Option<String> {
        std::env::var("USER_TYPE").ok()
    }

    fn session_ingress_url_env(&self) -> Option<String> {
        std::env::var("CLAUDE_BRIDGE_SESSION_INGRESS_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
    }

    fn is_assistant_mode(&mut self) -> bool {
        false
    }

    fn original_cwd(&mut self) -> String {
        std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn hostname(&mut self) -> String {
        std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_owned())
    }

    fn generate_session_title(&mut self, _input: &str) -> Option<String> {
        // Needs a model call owned by the transport lane; legacy never
        // rejects here either.
        None
    }

    fn update_bridge_session_title(&mut self, _bridge_session_id: &str, _title: &str) {
        // Analytics sink; unported in this tree's analytics posture.
    }

    fn set_cse_shim_gate(&mut self, _enabled: bool) {}

    fn cse_shim_enabled(&mut self) -> bool {
        false
    }

    fn log_debug(&mut self, message: &str, _level: Option<&'static str>) {
        // Legacy `logForDebugging` is silent unless debug is on.
        if crate::diagnostics::runtime_debug_enabled() {
            eprintln!("{message}");
        }
    }

    fn log_bridge_skip(&mut self, reason: &str, debug_message: Option<&str>, _v2: Option<bool>) {
        if crate::diagnostics::runtime_debug_enabled() {
            eprintln!(
                "[bridge:repl] Skipping ({reason}): {}",
                debug_message.unwrap_or_default()
            );
        }
    }
}

/// `initReplBridge(options?)` — `src/bridge/initReplBridge.ts:113`.
///
/// `rng` backs `generateShortWordSlug()` (`src/utils/words.ts:796`); tests
/// pass `words::ScriptedRng`.
pub fn init_repl_bridge<D: BridgeDeps, R: Rng>(
    deps: &mut D,
    rng: &mut R,
    mut options: InitBridgeOptions,
) -> InitBridgeOutcome {
    // `setCseShimGate(isCseShimEnabled)` — `initReplBridge.ts:134`.
    let cse_shim_enabled = deps.cse_shim_enabled();
    deps.set_cse_shim_gate(cse_shim_enabled);

    // 1. Runtime gate — `initReplBridge.ts:137`.
    if !deps.is_bridge_enabled_blocking() {
        return emit_skip(
            deps,
            &mut options,
            SkipSpec {
                reason: SkipReason::NotEnabled,
                state_change: None,
                debug_message: Some("[bridge:repl] Skipping: bridge not enabled".to_string()),
                debug_level: None,
                analytics: true,
                v2: None,
                saved_config: None,
            },
        );
    }

    // 2. OAuth check — `initReplBridge.ts:145`. Empty string is falsy in JS.
    if deps
        .bridge_access_token()
        .filter(|token| !token.is_empty())
        .is_none()
    {
        return emit_skip(
            deps,
            &mut options,
            SkipSpec {
                reason: SkipReason::NoOauth,
                state_change: Some(failed("/login")),
                debug_message: Some("[bridge:repl] Skipping: no OAuth tokens".to_string()),
                debug_level: None,
                analytics: true,
                v2: None,
                saved_config: None,
            },
        );
    }

    // 3. Organization policy — `initReplBridge.ts:152`.
    deps.wait_for_policy_limits_to_load();
    if !deps.is_policy_allowed("allow_remote_control") {
        return emit_skip(
            deps,
            &mut options,
            SkipSpec {
                reason: SkipReason::PolicyDenied,
                state_change: Some(failed("disabled by your organization's policy")),
                debug_message: Some(
                    "[bridge:repl] Skipping: allow_remote_control policy not allowed".to_string(),
                ),
                debug_level: None,
                analytics: true,
                v2: None,
                saved_config: None,
            },
        );
    }

    // Steps 2a/2b/2c are skipped when the ant-only dev token override is set
    // — `initReplBridge.ts:170-179`.
    if deps
        .bridge_token_override()
        .filter(|token| !token.is_empty())
        .is_none()
    {
        // 2a. Cross-process backoff — `initReplBridge.ts:186-197`.
        let config = deps.global_config();
        if config.bridge_oauth_dead_expires_at.is_some()
            && config.bridge_oauth_dead_fail_count.unwrap_or(0) >= 3
            && deps.oauth_tokens().and_then(|tokens| tokens.expires_at)
                == config.bridge_oauth_dead_expires_at
        {
            let count = config.bridge_oauth_dead_fail_count.unwrap_or(0);
            return emit_skip(
                deps,
                &mut options,
                SkipSpec {
                    reason: SkipReason::OauthBackoff,
                    state_change: None,
                    debug_message: Some(format!(
                        "[bridge:repl] Skipping: cross-process backoff (dead token seen {count} times)"
                    )),
                    debug_level: None,
                    analytics: false,
                    v2: None,
                    saved_config: None,
                },
            );
        }

        // 2b. Proactively refresh if expired — `initReplBridge.ts:216`.
        deps.check_and_refresh_oauth_token_if_needed();

        // 2c. Skip if still expired — `initReplBridge.ts:233-241`.
        let tokens = deps.oauth_tokens();
        if let Some(tokens) = tokens {
            if let Some(expires_at) = tokens.expires_at {
                if expires_at <= deps.now_ms() {
                    let dead_expires_at = expires_at;
                    let fail_count = if config.bridge_oauth_dead_expires_at == Some(dead_expires_at)
                    {
                        config.bridge_oauth_dead_fail_count.unwrap_or(0) + 1
                    } else {
                        1
                    };
                    return emit_skip(
                        deps,
                        &mut options,
                        SkipSpec {
                            reason: SkipReason::OauthExpiredUnrefreshable,
                            state_change: Some(failed("/login")),
                            debug_message: Some(
                                "[bridge:repl] Skipping: OAuth token expired and refresh failed (re-login required)"
                                    .to_string(),
                            ),
                            debug_level: None,
                            analytics: true,
                            v2: None,
                            saved_config: Some(GlobalConfig {
                                bridge_oauth_dead_expires_at: Some(dead_expires_at),
                                bridge_oauth_dead_fail_count: Some(fail_count),
                            }),
                        },
                    );
                }
            }
        }
    }

    // 4. Base URL — `initReplBridge.ts:264`.
    let base_url = deps.bridge_base_url();

    // 5. Derive the session title — `initReplBridge.ts:272-330`.
    // The slug is generated unconditionally in legacy, before initialName is
    // considered, so its RNG draws are always consumed.
    let mut title = format!("remote-control-{}", generate_short_word_slug(rng));
    let mut has_title = false;
    let mut has_explicit_title = false;
    let initial_name = options.initial_name.clone().filter(|name| !name.is_empty());
    if let Some(name) = initial_name {
        title = name;
        has_title = true;
        has_explicit_title = true;
    } else {
        let custom_title = match deps.session_id() {
            Some(session_id) => deps.current_session_title(&session_id),
            None => None,
        };
        if let Some(custom_title) = custom_title.filter(|t| !t.is_empty()) {
            title = custom_title;
            has_title = true;
            has_explicit_title = true;
        } else if !options.initial_messages.is_empty() {
            // Walk backwards to the last meaningful user message
            // (`initReplBridge.ts:305-328`).
            for message in options.initial_messages.iter().rev() {
                if message.message_type != "user"
                    || message.is_meta
                    || message.tool_use_result
                    || message.is_compact_summary
                {
                    continue;
                }
                if message
                    .origin_kind
                    .as_deref()
                    .is_some_and(|kind| kind != "human")
                {
                    continue;
                }
                if is_synthetic_message(message) {
                    continue;
                }
                let Some(raw_content) = get_content_text(&message.content) else {
                    continue;
                };
                if raw_content.is_empty() {
                    continue;
                }
                let Some(derived) = derive_title(&raw_content) else {
                    continue;
                };
                title = derived;
                has_title = true;
                break;
            }
        }
    }

    // `getFeatureValue_CACHED_WITH_REFRESH('tengu_bridge_initial_history_cap',
    // 200, 5 * 60 * 1000)` — `initReplBridge.ts:399`.
    let initial_history_cap = deps.initial_history_cap();

    // Fetch orgUUID before the v1/v2 branch — `initReplBridge.ts:408`.
    let Some(org_uuid) = deps.organization_uuid().filter(|uuid| !uuid.is_empty()) else {
        return emit_skip(
            deps,
            &mut options,
            SkipSpec {
                reason: SkipReason::NoOrgUuid,
                state_change: Some(failed("/login")),
                debug_message: Some("[bridge:repl] Skipping: no org UUID".to_string()),
                debug_level: None,
                analytics: true,
                v2: None,
                saved_config: None,
            },
        );
    };

    // ── GrowthBook gate: env-less bridge (v2) — `initReplBridge.ts:445` ──
    // `perpetual` is env-coupled and not implemented for v2, so it falls
    // back to the env-based path.
    if deps.is_env_less_bridge_enabled() && !options.perpetual {
        if let Some(version_error) = deps.env_less_min_version_error() {
            return emit_skip(
                deps,
                &mut options,
                SkipSpec {
                    reason: SkipReason::VersionTooOld,
                    state_change: Some(failed("run `claude update` to upgrade")),
                    debug_message: Some(format!("[bridge:repl] Skipping: {version_error}")),
                    debug_level: None,
                    analytics: true,
                    v2: Some(true),
                    saved_config: None,
                },
            );
        }
        deps.log_debug(
            "[bridge:repl] Using env-less bridge path (tengu_bridge_repl_v2)",
            None,
        );
        let callbacks = options.take_callbacks();
        let title_deriver = TitleDeriver::new(
            title.clone(),
            has_title,
            has_explicit_title,
            options.get_messages.take(),
        );
        return InitBridgeOutcome::EnvLess(EnvLessBridgeParams {
            base_url,
            org_uuid,
            title,
            initial_history_cap,
            initial_messages: std::mem::take(&mut options.initial_messages),
            callbacks,
            title_deriver,
            outbound_only: options.outbound_only,
            tags: options.tags.clone(),
        });
    }

    // ── v1 path: env-based (register/poll/ack/heartbeat) — line 477 ──
    if let Some(version_error) = deps.bridge_min_version_error() {
        return emit_skip(
            deps,
            &mut options,
            SkipSpec {
                reason: SkipReason::VersionTooOld,
                state_change: Some(failed("run `claude update` to upgrade")),
                debug_message: Some(format!("[bridge:repl] Skipping: {version_error}")),
                debug_level: None,
                analytics: true,
                v2: None,
                saved_config: None,
            },
        );
    }

    // Gather git context — the bootstrap-read boundary — line 491.
    let branch = deps.git_branch();
    let git_repo_url = deps.git_remote_url();
    let session_ingress_url = if deps.user_type().as_deref() == Some("ant") {
        deps.session_ingress_url_env()
            .filter(|url| !url.is_empty())
            .unwrap_or_else(|| base_url.clone())
    } else {
        base_url.clone()
    };

    // Assistant-mode sessions advertise a distinct worker_type — line 500.
    let mut worker_type = BridgeWorkerType::ClaudeCode;
    if deps.kairos_enabled() && deps.is_assistant_mode() {
        worker_type = BridgeWorkerType::ClaudeCodeAssistant;
    }

    let callbacks = options.take_callbacks();
    let title_deriver = TitleDeriver::new(
        title.clone(),
        has_title,
        has_explicit_title,
        options.get_messages.take(),
    );

    InitBridgeOutcome::EnvBased(BridgeCoreParams {
        dir: deps.original_cwd(),
        machine_name: deps.hostname(),
        branch,
        git_repo_url,
        title,
        base_url,
        session_ingress_url,
        worker_type,
        initial_history_cap,
        initial_messages: std::mem::take(&mut options.initial_messages),
        previously_flushed_uuids: options.previously_flushed_uuids.take(),
        callbacks,
        title_deriver,
        perpetual: options.perpetual,
    })
}

struct SkipSpec {
    reason: SkipReason,
    state_change: Option<StateChange>,
    debug_message: Option<String>,
    debug_level: Option<&'static str>,
    analytics: bool,
    v2: Option<bool>,
    saved_config: Option<GlobalConfig>,
}

fn emit_skip<D: BridgeDeps>(
    deps: &mut D,
    options: &mut InitBridgeOptions,
    spec: SkipSpec,
) -> InitBridgeOutcome {
    // Legacy order: log first (`logBridgeSkip` / `logForDebugging`), then
    // `onStateChange`, then `saveGlobalConfig`.
    if spec.analytics {
        deps.log_bridge_skip(spec.reason.as_str(), spec.debug_message.as_deref(), spec.v2);
    } else if let Some(message) = spec.debug_message.as_deref() {
        deps.log_debug(message, spec.debug_level);
    }
    if let Some(state_change) = spec.state_change.as_ref() {
        if let Some(callback) = options.on_state_change.as_mut() {
            callback(state_change.state, state_change.detail.as_deref());
        }
    }
    if let Some(config) = spec.saved_config.as_ref() {
        deps.save_global_config(config.clone());
    }
    InitBridgeOutcome::Skipped(BridgeSkip {
        reason: spec.reason,
        state_change: spec.state_change,
        debug_message: spec.debug_message,
        debug_level: spec.debug_level,
        analytics: spec.analytics,
        v2: spec.v2,
        saved_config: spec.saved_config,
    })
}

/// `onUserMessage` + `getCurrentTitle` state machine
/// (`initReplBridge.ts:337-395`).
///
/// The transport calls [`TitleDeriver::on_user_message`] for every real user
/// message and stops when it returns `true`. `getCurrentTitle` is
/// [`TitleDeriver::current_title`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TitleDeriver {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    title: String,
    has_title: bool,
    has_explicit_title: bool,
    user_message_count: u32,
    last_bridge_session_id: Option<String>,
    generation_seq: u64,
    get_messages: Option<Box<dyn Fn() -> Vec<BridgeMessage>>>,
}

/// Handle for one in-flight `generateSessionTitle` call. Legacy resolves
/// these asynchronously; [`TitleDeriver::finish_generation`] applies the
/// post-await guards so out-of-order resolution is testable.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TitleGeneration {
    pub generation: u64,
    pub at_count: u32,
    pub bridge_session_id: String,
    pub input: String,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TitleDeriver {
    /// Construction for the transport-pairing lane (`bridge_repl`): the
    /// wrapper computes the title outside this module, so the pairing layer
    /// builds the deriver directly.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn for_pairing(title: String) -> Self {
        Self::new(title, false, false, None)
    }

    fn new(
        title: String,
        has_title: bool,
        has_explicit_title: bool,
        get_messages: Option<Box<dyn Fn() -> Vec<BridgeMessage>>>,
    ) -> Self {
        Self {
            title,
            has_title,
            has_explicit_title,
            user_message_count: 0,
            last_bridge_session_id: None,
            generation_seq: 0,
            get_messages,
        }
    }

    /// The current title (cosmetic; the model never sees it).
    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn has_title(&self) -> bool {
        self.has_title
    }

    pub fn has_explicit_title(&self) -> bool {
        self.has_explicit_title
    }

    pub fn user_message_count(&self) -> u32 {
        self.user_message_count
    }

    /// `getCurrentTitle: () => getCurrentSessionTitle(getSessionId()) ?? title`
    /// — `initReplBridge.ts:523`.
    pub fn current_title<D: BridgeDeps>(&self, deps: &mut D) -> String {
        match deps.session_id() {
            // `??` only falls back on undefined, so an empty stored title is
            // returned as-is.
            Some(session_id) => deps
                .current_session_title(&session_id)
                .unwrap_or_else(|| self.title.clone()),
            None => self.title.clone(),
        }
    }

    /// `onUserMessage(text, bridgeSessionId): boolean` —
    /// `initReplBridge.ts:357-395`.
    ///
    /// Returns `true` once the caller should stop deriving titles.
    pub fn on_user_message<D: BridgeDeps>(
        &mut self,
        deps: &mut D,
        text: &str,
        bridge_session_id: &str,
    ) -> bool {
        if self.has_explicit_title || current_session_title_present(deps) {
            return true;
        }
        // v1 env-lost re-creates the session with a new ID. Reset the count so
        // the new session gets its own count-3 derivation; `has_title` stays
        // true so count-1 of the fresh cycle skips.
        if self
            .last_bridge_session_id
            .as_deref()
            .is_some_and(|last| last != bridge_session_id)
        {
            self.user_message_count = 0;
        }
        self.last_bridge_session_id = Some(bridge_session_id.to_string());
        self.user_message_count += 1;

        if self.user_message_count == 1 && !self.has_title {
            if let Some(placeholder) = derive_title(text) {
                self.patch(
                    deps,
                    &placeholder,
                    bridge_session_id,
                    self.user_message_count,
                );
            }
            let ticket = self.start_generation(text, bridge_session_id);
            let generated = deps.generate_session_title(text);
            self.finish_generation(deps, &ticket, generated);
        } else if self.user_message_count == 3 {
            let input = match self.get_messages.as_ref() {
                Some(get_messages) => {
                    let messages = get_messages();
                    extract_conversation_text(&messages_after_compact_boundary(&messages))
                }
                None => text.to_string(),
            };
            let ticket = self.start_generation(&input, bridge_session_id);
            let generated = deps.generate_session_title(&input);
            self.finish_generation(deps, &ticket, generated);
        }
        // Also re-latches if v1 env-lost resets the transport's done flag
        // past 3.
        self.user_message_count >= 3
    }

    /// Starts the fire-and-forget Haiku generation and returns its ticket.
    /// The caller resolves it with [`TitleDeriver::finish_generation`].
    pub fn start_generation(&mut self, input: &str, bridge_session_id: &str) -> TitleGeneration {
        self.generation_seq += 1;
        TitleGeneration {
            generation: self.generation_seq,
            at_count: self.user_message_count,
            bridge_session_id: bridge_session_id.to_string(),
            input: input.to_string(),
        }
    }

    /// Applies a resolved `generateSessionTitle` result with the post-await
    /// guards from `initReplBridge.ts:340-356`.
    pub fn finish_generation<D: BridgeDeps>(
        &mut self,
        deps: &mut D,
        ticket: &TitleGeneration,
        generated: Option<String>,
    ) {
        // `generated &&` — empty string is falsy in JS.
        let Some(generated) = generated.filter(|title| !title.is_empty()) else {
            return;
        };
        if ticket.generation != self.generation_seq {
            return;
        }
        if self.last_bridge_session_id.as_deref() != Some(ticket.bridge_session_id.as_str()) {
            return;
        }
        if current_session_title_present(deps) {
            return;
        }
        self.patch(deps, &generated, &ticket.bridge_session_id, ticket.at_count);
    }

    fn patch<D: BridgeDeps>(
        &mut self,
        deps: &mut D,
        derived: &str,
        bridge_session_id: &str,
        at_count: u32,
    ) {
        self.has_title = true;
        self.title = derived.to_string();
        deps.log_debug(
            &format!("[bridge:repl] derived title from message {at_count}: {derived}"),
            None,
        );
        // `.catch(() => {})` — fire-and-forget by design.
        deps.update_bridge_session_title(bridge_session_id, derived);
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn current_session_title_present<D: BridgeDeps>(deps: &mut D) -> bool {
    match deps.session_id() {
        Some(session_id) => deps
            .current_session_title(&session_id)
            .is_some_and(|title| !title.is_empty()),
        None => false,
    }
}

/// Quick placeholder title — `src/bridge/initReplBridge.ts:536-566`.
///
/// Strip display tags, take the first sentence, collapse whitespace, truncate
/// to [`TITLE_MAX_LEN`] with an ellipsis. Returns `None` when the result is
/// empty (e.g. the message was only `<local-command-stdout>`).
pub fn derive_title(raw: &str) -> Option<String> {
    let clean = strip_display_tags_allow_empty(raw);
    let first_sentence = first_sentence(&clean);
    let flat = js_trim(&collapse_js_whitespace(first_sentence));
    if flat.is_empty() {
        return None;
    }
    // JS `.length` / `.slice` count UTF-16 code units. Rust strings cannot
    // hold a lone surrogate, so a cut through a surrogate pair drops the
    // whole character instead of keeping half of it.
    if utf16_len(&flat) > TITLE_MAX_LEN {
        let mut truncated = take_first_utf16_units(&flat, TITLE_MAX_LEN - 1);
        truncated.push('\u{2026}');
        Some(truncated)
    } else {
        Some(flat)
    }
}

/// `stripDisplayTagsAllowEmpty` — `src/utils/displayTags.ts:37`.
///
/// Replaces every `<tag ...>…</tag>` block (lowercase tag name, optional
/// attributes, non-greedy body, optional trailing `\n`) with the empty
/// string, then trims. Equivalent to the legacy
/// `/<([a-z][\w-]*)(?:\s[^>]*)?>[\s\S]*?<\/\1>\n?/g` global replace; the Rust
/// `regex` crate has no backreferences, so the match is done by hand.
pub fn strip_display_tags_allow_empty(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '<' {
            if let Some((tag, after_open)) = match_open_tag(&chars, index) {
                if let Some(after_close) = find_closing_tag(&chars, after_open, &tag) {
                    // `\n?` — exactly one LF is swallowed, not CRLF.
                    let mut next = after_close;
                    if chars.get(next) == Some(&'\n') {
                        next += 1;
                    }
                    index = next;
                    continue;
                }
            }
        }
        output.push(chars[index]);
        index += 1;
    }
    js_trim(&output)
}

/// Matches `<([a-z][\w-]*)(?:\s[^>]*)?>` at `start`; returns the tag name and
/// the index just past `>`.
fn match_open_tag(chars: &[char], start: usize) -> Option<(String, usize)> {
    if chars.get(start) != Some(&'<') {
        return None;
    }
    let mut index = start + 1;
    if !chars.get(index).is_some_and(|c| c.is_ascii_lowercase()) {
        return None;
    }
    let name_start = index;
    index += 1;
    while chars
        .get(index)
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
    {
        index += 1;
    }
    let tag: String = chars[name_start..index].iter().collect();
    match chars.get(index) {
        Some(c) if is_js_whitespace(*c) => {
            index += 1;
            while chars.get(index).is_some_and(|c| *c != '>') {
                index += 1;
            }
            chars.get(index).map(|_| (tag, index + 1))
        }
        Some(&'>') => Some((tag, index + 1)),
        _ => None,
    }
}

/// Finds the earliest `</tag>` at or after `from`; returns the index just
/// past it.
fn find_closing_tag(chars: &[char], from: usize, tag: &str) -> Option<usize> {
    let closing: Vec<char> = std::iter::once('<')
        .chain(std::iter::once('/'))
        .chain(tag.chars())
        .chain(std::iter::once('>'))
        .collect();
    if from + closing.len() > chars.len() {
        return None;
    }
    let last_start = chars.len() - closing.len();
    for start in from..=last_start {
        if chars[start..start + closing.len()] == closing[..] {
            return Some(start + closing.len());
        }
    }
    None
}

/// `getContentText(content)` — `src/utils/messages.ts:2903`.
pub fn get_content_text(content: &MessageContent) -> Option<String> {
    match content {
        // `typeof content === 'string'` returns the string as-is (including
        // empty; callers apply JS truthiness themselves).
        MessageContent::Text(text) => Some(text.clone()),
        MessageContent::Blocks(blocks) => {
            let joined = blocks
                .iter()
                .filter(|block| block.block_type == "text")
                .filter_map(|block| block.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n");
            let trimmed = js_trim(&joined);
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        MessageContent::Other => None,
    }
}

/// `isSyntheticMessage(message)` — `src/utils/messages.ts:310`.
pub fn is_synthetic_message(message: &BridgeMessage) -> bool {
    if matches!(
        message.message_type.as_str(),
        "progress" | "attachment" | "system"
    ) {
        return false;
    }
    match &message.content {
        MessageContent::Blocks(blocks) => match blocks.first() {
            Some(block) if block.block_type == "text" => block
                .text
                .as_deref()
                .is_some_and(|text| SYNTHETIC_MESSAGES.contains(&text)),
            _ => false,
        },
        _ => false,
    }
}

/// `extractConversationText(messages)` — `src/utils/sessionTitle.ts:33`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_conversation_text(messages: &[BridgeMessage]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for message in messages {
        if message.message_type != "user" && message.message_type != "assistant" {
            continue;
        }
        if message.is_meta {
            continue;
        }
        if message
            .origin_kind
            .as_deref()
            .is_some_and(|kind| kind != "human")
        {
            continue;
        }
        match &message.content {
            MessageContent::Text(text) => parts.push(text.clone()),
            MessageContent::Blocks(blocks) => {
                for block in blocks {
                    if block.block_type == "text" {
                        if let Some(text) = &block.text {
                            parts.push(text.clone());
                        }
                    }
                }
            }
            MessageContent::Other => {}
        }
    }
    let text = parts.join("\n");
    if utf16_len(&text) > MAX_CONVERSATION_TEXT {
        take_last_utf16_units(&text, MAX_CONVERSATION_TEXT)
    } else {
        text
    }
}

/// `getMessagesAfterCompactBoundary(messages)` — `src/utils/messages.ts:4648`.
///
/// Returns messages from the last `system`/`compact_boundary` message onward
/// (inclusive). The `HISTORY_SNIP` projection is not ported (see module doc).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn messages_after_compact_boundary(messages: &[BridgeMessage]) -> Vec<BridgeMessage> {
    let boundary = messages.iter().rposition(|message| {
        message.message_type == "system" && message.subtype.as_deref() == Some("compact_boundary")
    });
    match boundary {
        Some(index) => messages[index..].to_vec(),
        None => messages.to_vec(),
    }
}

/// ECMAScript `\s` / `String.prototype.trim` whitespace set: WhiteSpace +
/// LineTerminator.
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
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

fn js_trim(text: &str) -> String {
    text.trim_matches(is_js_whitespace).to_string()
}

/// `text.replace(/\s+/g, ' ')`.
fn collapse_js_whitespace(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_whitespace = false;
    for c in text.chars() {
        if is_js_whitespace(c) {
            if !in_whitespace {
                output.push(' ');
                in_whitespace = true;
            }
        } else {
            output.push(c);
            in_whitespace = false;
        }
    }
    output
}

/// `/^(.*?[.!?])\s/` against the cleaned text, falling back to the whole
/// text. The lazy `.*?` cannot cross a line terminator (JS `.` excludes
/// them), while the `\s` after the punctuation may be one.
fn first_sentence(clean: &str) -> &str {
    let chars: Vec<(usize, char)> = clean.char_indices().collect();
    for (index, &(_, c)) in chars.iter().enumerate() {
        if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            break;
        }
        if matches!(c, '.' | '!' | '?') {
            if let Some(&(next_pos, next_c)) = chars.get(index + 1) {
                if is_js_whitespace(next_c) {
                    return &clean[..next_pos];
                }
            }
        }
    }
    clean
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn take_first_utf16_units(text: &str, max_units: usize) -> String {
    let mut output = String::new();
    let mut used = 0;
    for c in text.chars() {
        let width = c.len_utf16();
        if used + width > max_units {
            break;
        }
        output.push(c);
        used += width;
    }
    output
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn take_last_utf16_units(text: &str, max_units: usize) -> String {
    let mut used = 0;
    let mut start = text.len();
    for (index, c) in text.char_indices().rev() {
        let width = c.len_utf16();
        if used + width > max_units {
            break;
        }
        used += width;
        start = index;
    }
    text[start..].to_string()
}

// ---------------------------------------------------------------------------
// Production trusted-device token source (`src/bridge/trustedDevice.ts`)
// ---------------------------------------------------------------------------

/// `getFeatureValue_CACHED_MAY_BE_STALE(TRUSTED_DEVICE_GATE, false)`
/// (`trustedDevice.ts:35-37`) over the global config's
/// `cachedGrowthBookFeatures` (`growthbook.ts:218`, `:909`).
///
/// Legacy reads the value live and then tests it for truthiness
/// (`if (!isGateEnabled())` at `:55`), so a cached `"false"`, `{}` or `1` keeps
/// the gate open even though the declared type is `boolean`. [`js_truthy`]
/// reproduces that, including the absent-key default `false`.
pub fn trusted_device_gate(cached_features: Option<&serde_json::Value>) -> bool {
    cached_features
        .and_then(|features| features.get(crate::trusted_device::TRUSTED_DEVICE_GATE))
        .is_some_and(crate::sandbox::js_truthy)
}

/// `getSecureStorage().read()?.trustedDeviceToken` (`trustedDevice.ts:51`) for
/// this Windows-only host. `getSecureStorage()` selects `plainTextStorage`
/// off macOS (`secureStorage/index.ts:10-16`), whose document is
/// `{legacy_home}/.credentials.json` (`plainTextStorage.ts:15-17`).
///
/// A missing document, a non-object document, or a non-string field all map to
/// `None` (the legacy field is typed `string | undefined`; the read itself
/// returns `null` on any failure). An empty string is kept: legacy's
/// `readStoredToken` returns it verbatim and the header test at
/// `bridgeApi.ts:84` drops it, which this port's `get_headers` repeats.
pub fn stored_trusted_device_token(credentials: Option<&serde_json::Value>) -> Option<String> {
    credentials
        .and_then(|document| document.get(crate::trusted_device::TRUSTED_DEVICE_STORAGE_KEY))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// The production [`BridgeApiDeps::get_trusted_device_token`] source for the
/// `remote-control` host: the same decision layer `trusted_device.rs` ports,
/// over this tree's live inputs.
///
/// The gate is re-read from the global config on every bridge request
/// (`trustedDevice.ts:43-44`), while the env/stored token lookup is memoized
/// exactly like `readStoredToken` (`:45-52`) inside
/// [`crate::bridge_api::trusted_device_token_provider`]. Enrollment writes and
/// the cache clears (`:86`, `:198`) remain unported, so this provider sees a
/// token enrolled before the process started, not one enrolled during it.
pub fn trusted_device_token_provider() -> Box<dyn Fn() -> Option<String> + Send + Sync> {
    let paths = crate::config::SettingsPaths::resolve_with_settings(None).ok();
    trusted_device_token_provider_from_paths(paths, |name| std::env::var(name).ok())
}

fn trusted_device_token_provider_from_paths<E>(
    paths: Option<crate::config::SettingsPaths>,
    env: E,
) -> Box<dyn Fn() -> Option<String> + Send + Sync>
where
    E: Fn(&str) -> Option<String> + Send + Sync + 'static,
{
    let gate_paths = paths.clone();
    let gate = move || {
        let Some(paths) = gate_paths.as_ref() else {
            return false;
        };
        let document = read_json_document(&paths.legacy_global_config_file());
        trusted_device_gate(
            document
                .as_ref()
                .and_then(|doc| doc.get("cachedGrowthBookFeatures")),
        )
    };
    let stored_home = paths.map(|paths| paths.legacy_home);
    let stored = move || {
        let Some(home) = stored_home.as_ref() else {
            return None;
        };
        let document = read_private_json_document(&home.join(".credentials.json"));
        stored_trusted_device_token(document.as_ref())
    };
    crate::bridge_api::trusted_device_token_provider(gate, env, stored)
}

fn read_json_document(path: &std::path::Path) -> Option<serde_json::Value> {
    let contents = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(contents.strip_prefix('\u{feff}').unwrap_or(&contents)).ok()
}


















































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
