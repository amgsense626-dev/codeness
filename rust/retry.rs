//! 529-retry + model-fallback state machine, ported from legacy
//! `src/services/api/withRetry.ts` (822 lines).
//!
//! What is ported here is the deterministic decision logic and the loop state
//! machine: retry classification (529 / 429 / other), `MAX_529_RETRIES`
//! counting, foreground-vs-background `querySource` gating, the
//! `CLAUDE_CODE_UNATTENDED_RETRY` persistent path, the fast-mode 429/529
//! branch, delay/backoff selection and the `ModelFallbackError` text.
//!
//! Network I/O is deliberately NOT ported. The caller supplies each attempt
//! through `attempt_op` (legacy's `operation(client, attempt, retryContext)`);
//! the client's construction/refresh (`getClient`, `handleOAuth401Error`,
//! `disableKeepAlive`) and the actual `sleep` belong to the caller too. Time,
//! jitter, abort state and every telemetry/logging call site are injected
//! through the seams below (`RetryClock`, `AbortSignal`, `RetryObserver`,
//! `FastModeState`), so the whole state machine is testable without HTTP.
//!
//! Telemetry/logging: legacy calls `logEvent`, `logForDebugging`, `logError`
//! and yields `SystemAPIErrorMessage`s from inside the loop. Those are ported
//! as `RetryObserver` callbacks whose default implementations are no-ops; the
//! call SITES are preserved so the eventual wiring can decide what to emit.
//! `should_retry` and `should_retry_529` stay pure. The credential-cache clears
//! legacy performs inside them are represented by observer callbacks at the
//! loop's cloud-auth site; the 401 API-key-cache clear is noted, not fired.
//!
//! # REFERENCE PORT — the binary does NOT execute this module (r98-retrywire, r100-retrymerge)
//!
//! `run_retry_loop` itself has no production caller (only this module's tests,
//! pinned by `run_retry_loop_is_unwired_and_api_rs_runs_the_live_loop`), but the
//! shared decision helpers — [`plan_retry_step`], [`should_retry_529`] and
//! [`parse_max_tokens_context_overflow_error`] — ARE wired into `api.rs` as of
//! r132 (see the r132 note below).
//! The request path the CLI actually runs is a **second, independent port** of
//! the same legacy function (`withRetry.ts:170-517`), written inline in
//! `rust/api.rs`:
//!
//! ```text
//! main.rs ask_rich turn loop (stream_rich / send_rich)
//!   -> api.rs stream_rich / send_rich   (both call send_with_retries)
//!     -> api.rs send_with_retries
//!       -> api.rs ApiClient::retry_attempts        <-- the LIVE retry loop
//!         -> api.rs the `for attempt in 0..=retry.max_retries` loop
//! ```
//!
//! `api.rs`'s loop is not a stub: `retries_server_errors_until_success`
//! (`api.rs:8360`) drives the real `send()` against a loopback mock and
//! observes the retry; `foreground_sources_are_the_only_ones_that_retry_529`
//! (`api.rs:8448`) and `retries_429_and_529_on_loopback` (`api.rs:10457`) cover
//! the overload/rate-limit branches. `--fallback-model` is end-to-end (r101 loop
//! raise + r102 `main.rs` consumer): `cli_args.rs` declares it, `main.rs:901`
//! and `:2661` install it via `with_fallback_model`, `api.rs:3576-3601` and
//! `:3665-3698` raise `ProviderError.model_fallback`, and `main.rs:11048,11292-11320`
//! swaps once, emits the notice and re-issues. Fast mode is likewise the live
//! loop (see the table below): `api.rs` carries `fastMode` on the client via
//! `with_fast_mode`, writes `speed: 'fast'` plus the latched
//! `fast-mode-2026-02-01` beta header on Anthropic requests, and runs the
//! 429/529 cooldown/overage branch inside `retry_attempts` (loopback-proven by
//! `fast_mode_429_enters_cooldown_and_retries_immediately_at_standard_speed`,
//! `fast_mode_429_with_short_retry_after_waits_and_keeps_fast_mode`,
//! `fast_mode_429_with_overage_disabled_reason_disables_fast_mode_immediately`
//! and `fast_mode_rejected_by_api_disables_fast_mode_and_retries`).
//!
//! ## The five formerly-"only-here" cases, decided case-by-case (r100, re-audited L2)
//!
//! The r98 lane listed five behaviours present here but not in `api.rs`'s
//! inline loop. r100 ran each against legacy (`withRetry.ts` driven under bun
//! with a stub operation, probes in `.probe/`) and against a source read of
//! `api.rs`; L2 re-read both files line-by-line. Fallback is now SUBSUMED
//! (see above) and fast mode is now SUBSUMED too (see below); the other three
//! remain recorded non-subsumptions, with evidence:
//!
//! ```text
//! case                         legacy?  file:line (decision)                    verdict
//! --fallback-model /           LIVE     withRetry.ts:326-364 counter,          SUBSUMED in api.rs
//!   ModelFallbackError                  :337 throws; consumer query.ts:894-950  (r101/r102; see above)
//! CLAUDE_CODE_UNATTENDED_RETRY GATED    withRetry.ts:100-104 isPersistent =    parity: OFF
//!                                       feature() AND env; feature()=FALSE here
//! fast-mode 429/529 cooldown / LIVE     withRetry.ts:261-314; claude.ts:1404   SUBSUMED in api.rs
//!   overage                             computes isFastMode                     (see below)
//! max_tokens context overflow  LIVE     withRetry.ts:384-427 parse + adjust     parity: dead (400 retired)
//! bedrock/vertex credential    INERT    withRetry.ts:631-694 clears the        parity: N/A (bearer only)
//!   clears                              awsAuthRefresh/gcpAuthRefresh caches
//! ```
//!
//! - **`--fallback-model` is subsumed (r101/r102).** `api.rs` counts both 529
//!   spellings under `counted_529_gate` (`api.rs:2423`, `api.rs:3576,3666`),
//!   raises `ProviderError{fallback: Some(ModelFallbackSwitch{..})}` at
//!   `api.rs:3584-3595` / `:3673-3684`, and `main.rs:11292-11320` consumes it
//!   exactly once (`has_attempted_model_fallback`, `set_model`, notice) —
//!   the legacy `query.ts:894-950` shape. The old r100 gap text below is
//!   superseded; `RetryPolicy::model_fallback`'s "NOT YET READ" note in
//!   `api.rs:2147-2167` is stale in the same way (main.rs wiring landed).
//! - **Unattended retry is correctly OFF.** `isPersistentRetryEnabled()` is
//!   `feature('UNATTENDED_RETRY') && isEnvTruthy(CLAUDE_CODE_UNATTENDED_RETRY)`
//!   (`withRetry.ts:100-104`). `feature()` is a `bun:bundle` compile-time macro
//!   and this restored tree has no bundler pass, so it reads FALSE (re-measured
//!   r100: `UNATTENDED_RETRY === "FALSE"`). The persistent path never runs here,
//!   so `api.rs` omitting it is parity.
//! - **Fast mode is subsumed (this lane).** Legacy computes `isFastMode`
//!   (`claude.ts:1404-1409`) and the 429/529 cooldown/overage branch
//!   (`withRetry.ts:261-314`) is LIVE (probe-confirmed). `api.rs` now carries
//!   both halves of that path: `is_fast_mode_active()` reproduces the
//!   per-attempt `wasFastModeActive` (`withRetry.ts:196-198`) from the legs
//!   this transport can compute (`isFastModeEnabled()`, the `!!options.fastMode`
//!   intent carried via `with_fast_mode`, the `!isFastModeCooldown()` state
//!   held in `fast_mode_cooldown_until`, and `isFastModeSupportedByModel`'s
//!   Opus 4.6 substring), `request()` writes `speed: 'fast'` plus the latched
//!   `fast-mode-2026-02-01` beta header while fast mode is active and keeps
//!   the header latched across the cooldown (`claude.ts:1651-1663`), and
//!   `retry_attempts` runs the overage (immediate, no wait), short-retry
//!   (wait < 20 s, fast mode kept) and long/unknown (cooldown, no wait, fast
//!   mode cleared) arms plus the API-rejection arm (`withRetry.ts:307-314`)
//!   ahead of the 529 counter, with 529s on both spellings (header and
//!   streamed text). Loopback-proven by the four `fast_mode_*` tests cited
//!   above. The `/fast` command still only persists the setting
//!   (`commands.rs:12067`) — see "main.rs wiring" below.
//!
//!   **Recorded divergence (honest padding).** The `isFastModeAvailable()`
//!   leg (`src/utils/fastMode.ts:42-47`, via `getFastModeUnavailableReason()`
//!   at `:72-140`: first-party provider, org entitlement fetch, `tengu_penguins_off`
//!   statsig) is NOT recomputed here: this transport performs no org network
//!   fetch, and its `ANTHROPIC_BASE_URL` may be loopback or a gateway, so the
//!   leg is represented by `kind == ProviderKind::Anthropic` (Bedrock/Vertex/
//!   Foundry are first-party-negative in legacy) and by the API's own
//!   `Fast mode is not enabled` rejection (`withRetry.ts:310-314`) on the wire.
//!   Against a real first-party account whose org has fast mode off, a client
//!   in this state therefore sends fast-mode speed on its first request and
//!   falls back on the API's 400 — one wasted fast attempt, then parity. On a
//!   custom gateway the request leaves Rust claiming fast mode legacy would
//!   never have sent. Registering the setting with `main.rs` is what turns
//!   `Some(true)` into a live intent; until main.rs wires `settings.fastMode`
//!   into `with_fast_mode`, the default `None` keeps every existing client
//!   on the exact pre-lane behaviour.
//! - **`max_tokens` overflow is parity-dead.** The parse+adjust logic
//!   (`withRetry.ts:384-427`) is LIVE in legacy but gated on a 400 the API no
//!   longer sends — legacy's own comment calls it backward-compat ("With
//!   extended-context-window beta, this 400 error should not occur",
//!   `:385-386`). `api.rs` has no parse or `max_tokens_override`; parity here
//!   has no observable effect. A thin port is optional polish, not a gap.
//! - **Credential clears are inert.** `handleAwsCredentialError`/
//!   `handleGcpCredentialError` (`withRetry.ts:650-694`) clear the
//!   `awsAuthRefresh`/`gcpAuthRefresh` memo caches (`auth.ts:813,987`). Rust's
//!   Bedrock/Vertex use a bearer credential and never populate those caches, so
//!   there is nothing to clear. `api.rs`'s one-refresh-per-run divergence
//!   (`api.rs:3382`) is the intended behaviour, not a gap.
//!
//! ## Decision (L2 re-audit) and retention
//!
//! Chosen: **(B) record subsumption in the header** — not a merge into
//! `send_with_retries` — because the only subsumable cases (fallback and, now,
//! fast mode) are already in `api.rs` (r101/r102 and this lane, above), and
//! the remaining cases cannot be moved inside `api.rs` alone:
//! - fast-mode cooldown (`withRetry.ts:261-314`) is SUBSUMED as above. The
//!   earlier objection — that it needed `providers.rs` for the body — is
//!   resolved because `speed` is written by `api.rs::request()` onto the
//!   per-request `wire_body` copy, exactly where `context_management` is
//!   already written, and the beta header lands in the same `anthropic-beta`
//!   list the block above computes. The remaining producer is `main.rs`:
//!   it must install the persisted `fastMode` setting via `with_fast_mode`,
//!   which is outside this lane's ownership (api.rs/retry.rs only); until
//!   then the default `None` keeps behaviour byte-identical to pre-lane.
//! - `max_tokens` overflow needs `max_tokens_override` plumbing from the 400
//!   parse (`withRetry.ts:384-427`) into `rich_body`'s `max_tokens`
//!   (`providers.rs:164-167`); `api.rs` bakes `effective_max_tokens()` into
//!   `body` before `send_with_retries` (`api.rs:3447`). Also `main.rs`-side.
//! - unattended (gated off) and credential clears (bearer-only, inert) need
//!   nothing.
//!
//! This module stays as the tested reference for the full legacy state machine
//! (64 tests). It is **not** wired: doing so without first removing `api.rs`'s
//! inline loop would put two retry state machines on the request path, and
//! retiring the module is a decision for the parent, not this lane. There is
//! exactly ONE production retry policy (`api.rs::send_with_retries`); this
//! module's tests assert that split (`run_retry_loop_is_unwired_and_api_rs_runs_the_live_loop`).
//!
//! # r42: the wiring seam (`run_with_retry_policy`) — exposed, still no in-edges
//!
//! The residual this lane exists for is narrow. `handle_cloud_auth_error`
//! (formerly `retry.rs:1375`) is the ONLY place in the tree that reads
//! [`ApiFailure::is_aws_credentials_error`] — `api.rs:2350` sets it from the AWS
//! SDK error name — and it is reachable only from `run_retry_loop`, which
//! nothing calls. So a Bedrock expired-credentials failure on the live path
//! never clears a credential cache.
//!
//! Retiring the reference loop is still the parent's call, so this lane instead
//! exposes a small, tested entry point a caller can adopt without owning any
//! retry policy detail:
//!
//! ```text
//! let plan = RetryPlan::from_env(RetryEnv::from_process())
//!     .with_cloud(CloudCredentialScope::aws());   // or from ProviderKind
//! run_with_retry_policy(&plan, &mut clock, &mut cache, |attempt| ...)
//!     -> plan_retry_step(): budget -> credential clear -> should_retry -> backoff
//! ```
//!
//! [`CloudCredentialCache`] is the injected seam: the caller decides what
//! "clear the AWS credentials cache" means for its transport, and the policy
//! fires it at legacy's site — once per Bedrock/Vertex auth failure, before the
//! backoff, and only while the retry budget still allows another attempt
//! (`withRetry.ts:367-382` checks the budget first). [`plan_retry_step`] is the
//! same decision without the loop, for a caller that keeps its own (the live
//! `api.rs::retry_attempts` does).
//!
//! Still unwired: `api.rs`/`main.rs` are outside this lane. The one-call wiring
//! (classification at the non-success arm of `api.rs::retry_attempts`) is in the
//! lane report, and `run_retry_loop_is_unwired_and_api_rs_runs_the_live_loop`
//! keeps pinning the reference loop's status.
//!
//! # r120-retrymerge: what was ported, and why deletion is still blocked
//!
//! The r120 lane audited every behaviour above against `api.rs::retry_attempts`
//! and ported the two that had no live counterpart:
//!
//! - `max_tokens` context-overflow adjustment (`:384-427`) is now LIVE:
//!   `api.rs::parse_max_tokens_context_overflow`, `ContextOverflow::
//!   max_tokens_override_for`, and the loop arm that lowers the next attempt's
//!   `max_tokens` via `ApiClient::request`'s override.
//! - `initialConsecutive529Errors` (`:135-141`) is now LIVE:
//!   `ApiClient::with_initial_overloads` seeds the live counter, and
//!   `stream_rich` arms it from a streaming overload (`claude.ts:2697`).
//!
//! Deletion is BLOCKED, and deliberately not done, because this file is also the
//! only home of the error-classification family imported from
//! `src/services/api/errorUtils.ts` and `errors.ts`: `format_api_error`,
//! `sanitize_message_html`, `ssl_error_hint`, `connection_error_details`,
//! `extract_nested_error_message`, `categorize_retryable_api_error` and
//! `classify_api_error` (with their 20 tests). `rust/api.rs` has NO counterpart
//! for any of them (measured: 0 hits for each name), so deleting the file would
//! delete tested behaviour with no live equivalent — the exact thing this lane
//! was told not to do. The retry *policy* half is now fully duplicated by
//! `api.rs`; the *error-formatting* half is not. Moving that family out (into
//! `api.rs` or a dedicated module) is the precondition for deleting this file,
//! and it is outside this lane's api.rs-retry-region scope.
//!
//! # r132-typed-retry: the policy half is now WIRED
//!
//! `api.rs::retry_attempts` calls [`plan_retry_step`] for the ordinary
//! status/header/backoff decision (`ApiClient::plan_status_retry`), re-exports
//! [`should_retry_529`], and delegates its `max_tokens` overflow parse to
//! [`parse_max_tokens_context_overflow_error`]. The stateful arms (fast mode,
//! consecutive-529 counting, model fallback, overflow downgrade, one-shot
//! credential refresh) remain in `api.rs` ahead of that call, as legacy orders
//! them. `api.rs::RetryPolicy::status_delay` is retained as an oracle for
//! `count_tokens` and its direct tests; the two must agree on classification.
//! Both engines read [`crate::api::ProviderErrorKind`] rather than matching
//! provider message text.

use std::collections::BTreeMap;

/// Legacy `DEFAULT_MAX_RETRIES` (`src/services/api/withRetry.ts:52`).
pub const DEFAULT_MAX_RETRIES: usize = 10;
/// Legacy `FLOOR_OUTPUT_TOKENS` (`:53`).
pub use crate::api_errors::FLOOR_OUTPUT_TOKENS;
/// Legacy `MAX_529_RETRIES` (`:54`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_529_RETRIES: usize = 3;
/// Legacy `BASE_DELAY_MS` (`:55`).
pub const BASE_DELAY_MS: i64 = 500;
/// Default ceiling passed to `getRetryDelay` (`:530`, `maxDelayMs = 32000`).
pub const DEFAULT_MAX_DELAY_MS: i64 = 32_000;
/// Legacy `PERSISTENT_MAX_BACKOFF_MS` (`:96`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const PERSISTENT_MAX_BACKOFF_MS: i64 = 5 * 60 * 1000;
/// Legacy `PERSISTENT_RESET_CAP_MS` (`:97`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const PERSISTENT_RESET_CAP_MS: i64 = 6 * 60 * 60 * 1000;
/// Legacy `HEARTBEAT_INTERVAL_MS` (`:98`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const HEARTBEAT_INTERVAL_MS: i64 = 30_000;
/// Legacy `DEFAULT_FAST_MODE_FALLBACK_HOLD_MS` (`:799`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const DEFAULT_FAST_MODE_FALLBACK_HOLD_MS: i64 = 30 * 60 * 1000;
/// Legacy `SHORT_RETRY_THRESHOLD_MS` (`:800`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const SHORT_RETRY_THRESHOLD_MS: i64 = 20 * 1000;
/// Legacy `MIN_COOLDOWN_MS` (`:801`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MIN_COOLDOWN_MS: i64 = 10 * 60 * 1000;
/// Legacy `REPEATED_529_ERROR_MESSAGE` (`src/services/api/errors.ts:167`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const REPEATED_529_ERROR_MESSAGE: &str = "Repeated 529 Overloaded errors";

// ---------------------------------------------------------------------------
// Environment inputs
// ---------------------------------------------------------------------------

/// Legacy `isEnvTruthy` (`src/utils/envUtils.ts:39-44`): only the four literal
/// spellings are truthy, case-insensitively, after trimming. A non-empty value
/// such as `"0"` or `"false"` is NOT truthy here (that distinction matters:
/// `FALLBACK_FOR_ALL_PRIMARY_MODELS` and `IS_SANDBOX` use raw JS truthiness
/// instead, see [`RetryEnv::fallback_for_all_primary_models`]).
pub fn is_env_truthy(raw: Option<&str>) -> bool {
    let Some(raw) = raw else {
        return false;
    };
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Inputs legacy reads from `process.env`, `feature()` and auth helpers, made
/// explicit so the decision logic is deterministic. `Default` is the state of
/// a legacy API-key session with an empty environment.
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RetryEnv {
    /// Legacy `isFastModeEnabled()` (`src/utils/fastMode.ts:38-40`) =
    /// `!isEnvTruthy(CLAUDE_CODE_DISABLE_FAST_MODE)`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fast_mode_enabled: bool,
    /// Legacy `feature('UNATTENDED_RETRY')` (`withRetry.ts:101`). The restored
    /// tree has no bundler pass: a bun probe against this checkout printed
    /// `{"UNATTENDED_RETRY":"OFF","BASH_CLASSIFIER":"OFF"}`, so both gates are
    /// false here by default. Kept as an explicit input so the persistent path
    /// is testable and so a future bundler pass can flip it.
    pub unattended_retry_feature: bool,
    /// Legacy `isEnvTruthy(process.env.CLAUDE_CODE_UNATTENDED_RETRY)` (`:102`).
    pub unattended_retry_env: bool,
    /// Legacy reads this with raw JS truthiness (`:331`): ANY non-empty string
    /// is truthy, so `FALLBACK_FOR_ALL_PRIMARY_MODELS=0` still enables it.
    pub fallback_for_all_primary_models: bool,
    /// Legacy `isClaudeAISubscriber()` (input, not computable in Rust).
    pub claude_ai_subscriber: bool,
    /// Legacy `isEnterpriseSubscriber()` (input, not computable in Rust).
    pub enterprise_subscriber: bool,
    /// Legacy `isNonCustomOpusModel(options.model)` (`:332`).
    pub non_custom_opus_model: bool,
    /// Legacy `process.env.USER_TYPE` compared strictly (`=== 'ant'`,
    /// `=== 'external'`).
    pub user_type: Option<String>,
    /// Legacy `!process.env.IS_SANDBOX` (`:355`): any non-empty string counts
    /// as sandboxed.
    pub is_sandbox: bool,
    /// Legacy `isEnvTruthy(process.env.CLAUDE_CODE_REMOTE)` (`:713`).
    pub remote: bool,
    /// Legacy `isEnvTruthy(process.env.CLAUDE_CODE_USE_BEDROCK)` (`:632`).
    pub bedrock_enabled: bool,
    /// Legacy `isEnvTruthy(process.env.CLAUDE_CODE_USE_VERTEX)` (`:671`).
    pub vertex_enabled: bool,
    /// Legacy `getFeatureValue_CACHED_MAY_BE_STALE('tengu_disable_keepalive_on_econnreset', false)`
    /// (`:220-225`).
    pub disable_keepalive_on_econnreset: bool,
    /// Legacy `CLAUDE_CODE_MAX_RETRIES` (`:789-794`), kept as the raw string so
    /// parsing stays in [`default_max_retries_from`].
    pub max_retries_var: Option<String>,
    /// Legacy `feature('BASH_CLASSIFIER')` (`withRetry.ts:81`), OFF in this
    /// restored tree per the same probe cited on `unattended_retry_feature`.
    pub bash_classifier_enabled: bool,
}

impl Default for RetryEnv {
    fn default() -> Self {
        Self {
            fast_mode_enabled: true,
            unattended_retry_feature: false,
            unattended_retry_env: false,
            fallback_for_all_primary_models: false,
            claude_ai_subscriber: false,
            enterprise_subscriber: false,
            non_custom_opus_model: false,
            user_type: None,
            is_sandbox: false,
            remote: false,
            bedrock_enabled: false,
            vertex_enabled: false,
            disable_keepalive_on_econnreset: false,
            max_retries_var: None,
            bash_classifier_enabled: false,
        }
    }
}

impl RetryEnv {
    /// Legacy `isPersistentRetryEnabled()` (`withRetry.ts:100-104`): the
    /// feature gate AND the env toggle.
    pub fn persistent_retry_enabled(&self) -> bool {
        self.unattended_retry_feature && self.unattended_retry_env
    }

    /// Read the inputs legacy reads from the process environment. The two auth
    /// helpers (`isClaudeAISubscriber`, `isEnterpriseSubscriber`) come from
    /// the stored credential record via
    /// [`crate::auth::stored_subscriber_flags_from_process`] (scope-based
    /// subscriber leg, `subscriptionType` enterprise leg, with the 3P and
    /// external-token environment legs); `false` is also legacy's answer for
    /// an API-key session and for a record that carries no tier, which is
    /// what Rust-native logins write (the profile fetch is unported).
    /// `isNonCustomOpusModel` still has no Rust counterpart and stays false.
    ///
    /// `unattended_retry_feature` and `bash_classifier_enabled` stay false:
    /// this tree has no bundler pass (probe cited in [`RetryEnv`]).
    pub fn from_process() -> Self {
        let var = |name: &str| std::env::var(name).ok();
        let non_empty = |name: &str| var(name).is_some_and(|value| !value.is_empty());
        let (claude_ai_subscriber, enterprise_subscriber) =
            crate::auth::stored_subscriber_flags_from_process();
        Self {
            fast_mode_enabled: !is_env_truthy(var("CLAUDE_CODE_DISABLE_FAST_MODE").as_deref()),
            unattended_retry_feature: false,
            // Legacy `isEnvTruthy(process.env.CLAUDE_CODE_UNATTENDED_RETRY)`.
            unattended_retry_env: is_env_truthy(var("CLAUDE_CODE_UNATTENDED_RETRY").as_deref()),
            // Legacy raw truthiness (`process.env.FALLBACK_FOR_ALL_PRIMARY_MODELS ||`).
            fallback_for_all_primary_models: non_empty("FALLBACK_FOR_ALL_PRIMARY_MODELS"),
            claude_ai_subscriber,
            enterprise_subscriber,
            non_custom_opus_model: false,
            user_type: var("USER_TYPE"),
            // Legacy `!process.env.IS_SANDBOX` — raw truthiness.
            is_sandbox: non_empty("IS_SANDBOX"),
            remote: is_env_truthy(var("CLAUDE_CODE_REMOTE").as_deref()),
            bedrock_enabled: is_env_truthy(var("CLAUDE_CODE_USE_BEDROCK").as_deref()),
            vertex_enabled: is_env_truthy(var("CLAUDE_CODE_USE_VERTEX").as_deref()),
            disable_keepalive_on_econnreset: false,
            max_retries_var: var("CLAUDE_CODE_MAX_RETRIES"),
            bash_classifier_enabled: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Error model
// ---------------------------------------------------------------------------

/// The subset of the SDK's `APIError` / `APIConnectionError` shape legacy
/// inspects. Headers are stored with lowercase keys; legacy's `Headers.get` is
/// case-insensitive and the plain-object `['retry-after']` lookup uses the
/// lowercase spelling, so lowercasing at insert reproduces both.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApiFailure {
    pub status: Option<u16>,
    pub message: String,
    /// `error instanceof APIError` (an `APIConnectionError` is one too).
    pub is_api_error: bool,
    /// `error instanceof APIConnectionError`.
    pub is_connection_error: bool,
    /// `extractConnectionErrorDetails(error)?.code`, e.g. `ECONNRESET`.
    pub connection_code: Option<String>,
    /// `isMockRateLimitError(error)` — `/mock-limits` testing errors are never
    /// retried (`:697-700`).
    pub is_mock_rate_limit: bool,
    /// `isAwsCredentialsProviderError(error)` — a typed AWS error, not an
    /// `APIError`, so it is an input rather than something derivable here.
    pub is_aws_credentials_error: bool,
    pub headers: BTreeMap<String, String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ApiFailure {
    /// An `APIError` with a status and message.
    pub fn api(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            message: message.into(),
            is_api_error: true,
            ..Self::default()
        }
    }

    /// A non-`APIError` (`error instanceof APIError` is false).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    /// An `APIConnectionError` with the transport code legacy inspects.
    pub fn connection(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            is_api_error: true,
            is_connection_error: true,
            connection_code: Some(code.into()),
            ..Self::default()
        }
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.insert(name.to_ascii_lowercase(), value.into());
        self
    }

    /// Header lookup with legacy's `.get()` semantics (present, possibly
    /// empty). Used for the overage-disabled-reason presence test (`:275-278`),
    /// whose JS guard is `!== null && !== undefined`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// Header lookup with JS truthiness: an absent or empty value is `None`.
    fn header_truthy(&self, name: &str) -> Option<&str> {
        self.header(name).filter(|value| !value.is_empty())
    }

    /// The typed classification every retry decision in this module reads.
    /// `api.rs` owns [`crate::api::ProviderErrorKind`], so the two retry engines
    /// (this reference loop and `api.rs::retry_attempts`) can never disagree.
    pub fn kind(&self) -> crate::api::ProviderErrorKind {
        crate::api::classify_failure_kind(
            self.status,
            &self.message,
            self.is_connection_error,
            self.is_api_error,
        )
    }
}

/// Legacy `is529Error` (`withRetry.ts:610-621`): status 529, or the
/// `overloaded_error` text spelling the SDK sometimes emits during streaming.
/// Both resolve through the typed kind; a plain (non-API) error whose message
/// merely says `overloaded_error` is not an overload, matching legacy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_529_error(error: &ApiFailure) -> bool {
    error.kind().is_overload()
}

/// Legacy `isTransientCapacityError` (`:106-110`).
pub fn is_transient_capacity_error(error: &ApiFailure) -> bool {
    let kind = error.kind();
    kind.is_overload()
        || (error.is_api_error
            && matches!(
                kind,
                crate::api::ProviderErrorKind::Retryable(
                    crate::api::RetryableErrorKind::RateLimited
                )
            ))
}

/// Legacy `isStaleConnectionError` (`:112-118`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_stale_connection_error(error: &ApiFailure) -> bool {
    error.is_connection_error
        && matches!(
            error.connection_code.as_deref(),
            Some("ECONNRESET" | "EPIPE")
        )
}

/// Legacy `isFastModeNotEnabledError` (`:600-608`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_fast_mode_not_enabled_error(error: &ApiFailure) -> bool {
    error.is_api_error
        && error.status == Some(400)
        && error.message.contains("Fast mode is not enabled")
}

/// Legacy `isOAuthTokenRevokedError` (`:623-629`).
///
/// The revoked/denied split is classified once, in
/// [`crate::api::classify_status_kind`], and carried on
/// [`crate::api::ProviderErrorKind::Permission`]. This function only reads the
/// typed flag; it never matches the provider's message text.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_oauth_token_revoked_error(error: &ApiFailure) -> bool {
    error.is_api_error
        && matches!(
            error.kind(),
            crate::api::ProviderErrorKind::Permission(crate::api::PermissionErrorKind::Revoked)
        )
}

/// Legacy `isGoogleAuthLibraryCredentialError` (`:660-668`): plain `Error`s
/// from google-auth-library, matched by message.
fn is_google_auth_library_credential_error(error: &ApiFailure) -> bool {
    error
        .message
        .contains("Could not load the default credentials")
        || error.message.contains("Could not refresh access token")
        || error.message.contains("invalid_grant")
}

// ---------------------------------------------------------------------------
// Connection-error details, HTML sanitization and error classification.
// Ports of `src/services/api/errorUtils.ts` and the classification halves of
// `src/services/api/errors.ts` (`classifyAPIError`, `categorizeRetryableAPIError`).
//
// Legacy receives SDK errors whose `cause` chain carries the transport code
// (`extractConnectionErrorDetails` walks it up to depth 5). The Rust
// [`ApiFailure`] already carries that code in `connection_code`, so the walk
// collapses to reading the field; the `code`/`isSSLError` verdicts and the
// user-facing strings are reproduced verbatim.
// ---------------------------------------------------------------------------

/// Legacy `SSL_ERROR_CODES` (`src/services/api/errorUtils.ts:5-29`): the
/// OpenSSL codes (shared by Node.js and Bun) that mean a TLS failure rather
/// than a plain connection failure.
pub const SSL_ERROR_CODES: &[&str] = &[
    // Certificate verification errors
    "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
    "UNABLE_TO_GET_ISSUER_CERT",
    "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
    "CERT_SIGNATURE_FAILURE",
    "CERT_NOT_YET_VALID",
    "CERT_HAS_EXPIRED",
    "CERT_REVOKED",
    "CERT_REJECTED",
    "CERT_UNTRUSTED",
    // Self-signed certificate errors
    "DEPTH_ZERO_SELF_SIGNED_CERT",
    "SELF_SIGNED_CERT_IN_CHAIN",
    // Chain errors
    "CERT_CHAIN_TOO_LONG",
    "PATH_LENGTH_EXCEEDED",
    // Hostname/altname errors
    "ERR_TLS_CERT_ALTNAME_INVALID",
    "HOSTNAME_MISMATCH",
    // TLS handshake errors
    "ERR_TLS_HANDSHAKE_TIMEOUT",
    "ERR_SSL_WRONG_VERSION_NUMBER",
    "ERR_SSL_DECRYPTION_FAILED_OR_BAD_RECORD_MAC",
];

/// Legacy `SSL_ERROR_CODES.has(code)` (`errorUtils.ts:61`).
pub fn is_ssl_error_code(code: &str) -> bool {
    SSL_ERROR_CODES.contains(&code)
}

/// Legacy `ConnectionErrorDetails` (`errorUtils.ts:31-35`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionErrorDetails {
    pub code: String,
    pub message: String,
    pub is_ssl_error: bool,
}

/// Legacy `extractConnectionErrorDetails` (`errorUtils.ts:42-83`). The cause-
/// chain walk is replaced by the code [`ApiFailure`] already carries; an
/// [`ApiFailure`] without a connection code yields `None`, exactly as an
/// error chain without a coded node does.
pub fn connection_error_details(error: &ApiFailure) -> Option<ConnectionErrorDetails> {
    if !error.is_connection_error {
        return None;
    }
    let code = error.connection_code.as_deref()?;
    Some(ConnectionErrorDetails {
        is_ssl_error: is_ssl_error_code(code),
        code: code.to_owned(),
        message: error.message.clone(),
    })
}

/// Legacy `getSSLErrorHint` (`errorUtils.ts:94-100`): the actionable proxy
/// hint for contexts outside the main API client, where `formatAPIError`
/// does not apply.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ssl_error_hint(error: &ApiFailure) -> Option<String> {
    let details = connection_error_details(error)?;
    if !details.is_ssl_error {
        return None;
    }
    Some(format!(
        "SSL certificate error ({}). If you are behind a corporate proxy or TLS-intercepting firewall, set NODE_EXTRA_CA_CERTS to your CA bundle path, or ask IT to allowlist *.anthropic.com. Run /doctor for details.",
        details.code
    ))
}

/// Legacy `sanitizeMessageHTML` (`errorUtils.ts:107-116`): strips an HTML
/// error page (e.g. a CloudFlare page) down to its `<title>` text, or to the
/// empty string when there is no title to show.
pub fn sanitize_message_html(message: &str) -> String {
    if message.contains("<!DOCTYPE html") || message.contains("<html") {
        if let Some(start) = message.find("<title>") {
            let rest = &message[start + "<title>".len()..];
            if let Some(end) = rest.find("</title>") {
                return rest[..end].trim().to_owned();
            }
        }
        return String::new();
    }
    message.to_owned()
}

/// Legacy `sanitizeAPIError` (`errorUtils.ts:122-130`): an empty message
/// sanitizes to the empty string.
pub fn sanitize_api_error(error: &ApiFailure) -> String {
    if error.message.is_empty() {
        return String::new();
    }
    sanitize_message_html(&error.message)
}

/// Read a required `message` string out of a nested error object, sanitizing
/// HTML the way `extractNestedErrorMessage` does.
fn nested_message(container: Option<&serde_json::Value>) -> Option<String> {
    let message = container.and_then(|value| value.get("message"))?.as_str()?;
    if message.is_empty() {
        return None;
    }
    let sanitized = sanitize_message_html(message);
    if sanitized.is_empty() {
        None
    } else {
        Some(sanitized)
    }
}

/// Legacy `extractNestedErrorMessage` (`errorUtils.ts:169-198`): the
/// human-readable message out of a deserialized API error that lost its
/// top-level `.message` in a JSON round-trip. The deeper (first-party)
/// shape `error.error.message` is tried first; the Bedrock shape
/// `error.message` is the fallback; an empty-after-sanitize result at the
/// deeper level does NOT fall through to the shallower arm.
pub fn extract_nested_error_message(value: &serde_json::Value) -> Option<String> {
    let nested = value.get("error")?;
    if let Some(deep) = nested_message(nested.get("error")) {
        return Some(deep);
    }
    // Deeper level present but empty after sanitization: legacy returns the
    // null from its deep arm only when the deep message is absent or
    // non-string; an HTML page with no title sanitizes to "" and is skipped
    // by the `sanitized.length > 0` guard, so the shallow arm still runs.
    nested_message(Some(nested))
}

/// Legacy `formatAPIError` (`errorUtils.ts:200-260`). The deserialized-error
/// fallback (`API error (status …)`) runs only when the message is empty
/// AND no nested shape yields a message — the transport error always carries
/// a message, so that arm is unreachable here and is documented rather than
/// reproduced.
pub fn format_api_error(error: &ApiFailure) -> String {
    if let Some(details) = connection_error_details(error) {
        let code = details.code.as_str();
        if code == "ETIMEDOUT" {
            return "Request timed out. Check your internet connection and proxy settings"
                .to_owned();
        }
        if details.is_ssl_error {
            return match code {
                "UNABLE_TO_VERIFY_LEAF_SIGNATURE"
                | "UNABLE_TO_GET_ISSUER_CERT"
                | "UNABLE_TO_GET_ISSUER_CERT_LOCALLY" => {
                    "Unable to connect to API: SSL certificate verification failed. Check your proxy or corporate SSL certificates".to_owned()
                }
                "CERT_HAS_EXPIRED" => {
                    "Unable to connect to API: SSL certificate has expired".to_owned()
                }
                "CERT_REVOKED" => {
                    "Unable to connect to API: SSL certificate has been revoked".to_owned()
                }
                "DEPTH_ZERO_SELF_SIGNED_CERT" | "SELF_SIGNED_CERT_IN_CHAIN" => {
                    "Unable to connect to API: Self-signed certificate detected. Check your proxy or corporate SSL certificates".to_owned()
                }
                "ERR_TLS_CERT_ALTNAME_INVALID" | "HOSTNAME_MISMATCH" => {
                    "Unable to connect to API: SSL certificate hostname mismatch".to_owned()
                }
                "CERT_NOT_YET_VALID" => {
                    "Unable to connect to API: SSL certificate is not yet valid".to_owned()
                }
                _ => format!("Unable to connect to API: SSL error ({code})"),
            };
        }
        if error.message == "Connection error." {
            return format!("Unable to connect to API ({code})");
        }
    }
    if error.message == "Connection error." {
        return "Unable to connect to API. Check your internet connection".to_owned();
    }
    let sanitized = sanitize_api_error(error);
    if sanitized != error.message && !sanitized.is_empty() {
        return sanitized;
    }
    error.message.clone()
}

/// The user-facing fields of legacy `createAssistantAPIErrorMessage`.
///
/// `format_api_error` remains the transport/connection formatter; this helper
/// ports the specialised `getAssistantMessageFromError` arms that run before
/// that formatter. In particular, the low-balance arm's `billing_error` is
/// structured data, not part of the displayed sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistantApiError {
    pub content: String,
    pub error: &'static str,
    pub error_details: Option<String>,
}

/// Legacy's 400/413 specialisations (`errors.ts:658-665,717-734,773-780`).
///
/// `non_interactive` is legacy's `getIsNonInteractiveSession()`: it removes
/// the interactive `/rewind` suffix and the alternative 413 remedy. The input
/// message is the SDK's status-prefixed `error.message`; nested provider JSON
/// is inspected as well as the already-unwrapped message used by Rust's live
/// transport. Non-API errors cannot enter the 400/413 arms, while low balance
/// intentionally also matches a plain `Error`.
pub fn format_assistant_api_error(
    error: &ApiFailure,
    non_interactive: bool,
) -> Option<AssistantApiError> {
    let nested = sdk_error_message(&error.message);
    let matches = |needle: &str| {
        error.message.contains(needle)
            || nested
                .as_deref()
                .is_some_and(|message| message.contains(needle))
    };

    if error.is_api_error && error.status == Some(413) {
        return Some(AssistantApiError {
            content: if non_interactive {
                "Request too large (max 20MB). Try with a smaller file.".to_owned()
            } else {
                "Request too large (max 20MB). Double press esc to go back and try with a smaller file.".to_owned()
            },
            error: "invalid_request",
            error_details: None,
        });
    }
    if error.is_api_error && error.status == Some(400) && matches("`tool_use` ids must be unique") {
        return Some(AssistantApiError {
            content: format!(
                "API Error: 400 duplicate tool_use ID in conversation history.{}",
                if non_interactive {
                    ""
                } else {
                    " Run /rewind to recover the conversation."
                }
            ),
            error: "invalid_request",
            error_details: Some(error.message.clone()),
        });
    }
    if matches("Your credit balance is too low") {
        return Some(AssistantApiError {
            content: CREDIT_BALANCE_TOO_LOW_ERROR_MESSAGE.to_owned(),
            error: "billing_error",
            error_details: None,
        });
    }
    // `errors.ts:808-838`: credential rejections whose body names the header
    // legacy rendered as "Not logged in". Anthropic's OAuth endpoint spells
    // the same condition "invalid bearer token", which is the form this port
    // sees for a rejected synthetic key.
    let rejected_credential =
        matches("x-api-key") || error.message.to_ascii_lowercase().contains("bearer token");
    if rejected_credential {
        return Some(AssistantApiError {
            content: "Not logged in \u{b7} Please run /login".to_owned(),
            error: "authentication_failed",
            error_details: None,
        });
    }
    if error.is_api_error
        && matches!(
            error.kind(),
            crate::api::ProviderErrorKind::Permission(crate::api::PermissionErrorKind::Revoked)
        )
    {
        return Some(AssistantApiError {
            content: if non_interactive {
                "Your account does not have access to Claude. Please login again or contact your administrator."
            } else {
                "OAuth token revoked \u{b7} Please run /login"
            }
            .to_owned(),
            error: "authentication_failed",
            error_details: None,
        });
    }
    if error.is_api_error
        && matches!(error.status, Some(401 | 403))
        && matches("OAuth authentication is currently not allowed for this organization")
    {
        return Some(AssistantApiError {
            content: if non_interactive {
                "Your organization does not have access to Claude. Please login again or contact your administrator."
            } else {
                "Your account does not have access to Claude Code. Please run /login."
            }
            .to_owned(),
            error: "authentication_failed",
            error_details: None,
        });
    }
    if error.is_api_error && matches!(error.status, Some(401 | 403)) {
        // `errors.ts:866-884`: the interactive copy points at `/login`; the
        // headless copy keeps the diagnostic `Failed to authenticate` text.
        let content = if non_interactive {
            format!("Failed to authenticate. API Error: {}", error.message)
        } else {
            format!("Please run /login \u{b7} API Error: {}", error.message)
        };
        return Some(AssistantApiError {
            content,
            error: "authentication_failed",
            error_details: None,
        });
    }
    None
}

/// Extract the nested message from either a raw provider envelope or the SDK's
/// `400 {...}` message spelling. This is only a matching aid: the original SDK
/// message remains in `error_details` for duplicate tool-use IDs.
fn sdk_error_message(message: &str) -> Option<String> {
    if let Some(value) = serde_json::from_str::<serde_json::Value>(message).ok() {
        return extract_nested_error_message(&value);
    }
    let json = message.find('{').map(|start| &message[start..])?;
    let value = serde_json::from_str::<serde_json::Value>(json).ok()?;
    extract_nested_error_message(&value)
}

/// Legacy `categorizeRetryableAPIError` (`errors.ts:1173-1192`): the retry
/// loop's coarse verdict, returned as the legacy string labels.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn categorize_retryable_api_error(error: &ApiFailure) -> &'static str {
    if error.status == Some(529) || error.message.contains("\"type\":\"overloaded_error\"") {
        return "rate_limit";
    }
    if error.status == Some(429) {
        return "rate_limit";
    }
    if matches!(error.status, Some(401 | 403)) {
        return "authentication_failed";
    }
    if error.status.is_some_and(|status| status >= 408) {
        return "server_error";
    }
    "unknown"
}

/// Legacy `PROMPT_TOO_LONG_ERROR_MESSAGE` (`errors.ts:63`): the case-folded
/// needle both classifiers match against.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const PROMPT_TOO_LONG_ERROR_MESSAGE: &str = "Prompt is too long";
/// Legacy `API_TIMEOUT_ERROR_MESSAGE` (`errors.ts:170`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const API_TIMEOUT_ERROR_MESSAGE: &str = "Request timed out";
/// Legacy `CREDIT_BALANCE_TOO_LOW_ERROR_MESSAGE` (`errors.ts:155`).
pub const CREDIT_BALANCE_TOO_LOW_ERROR_MESSAGE: &str = "Credit balance is too low";
/// Legacy `CUSTOM_OFF_SWITCH_MESSAGE` (`errors.ts:168-169`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CUSTOM_OFF_SWITCH_MESSAGE: &str =
    "Opus is experiencing high load, please use /model to switch to Sonnet";

/// Legacy `isMediaSizeError` (`errors.ts:134-140`): the three media-size
/// rejection patterns reactive compaction retries on.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_media_size_error(raw: &str) -> bool {
    (raw.contains("image exceeds") && raw.contains("maximum"))
        || (raw.contains("image dimensions exceed") && raw.contains("many-image"))
        || raw.find("maximum of ").is_some_and(|start| {
            let rest = &raw[start + "maximum of ".len()..];
            let digits_end = rest
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(rest.len());
            digits_end > 0 && rest[digits_end..].starts_with(" PDF pages")
        })
}

/// Legacy `classifyAPIError` (`errors.ts:975-1171`): the analytics label,
/// in legacy's arm order. Three legacy arms need signals the transport
/// does not carry and are noted as divergences:
/// * `error instanceof APIConnectionTimeoutError` vs a connection error
///   whose message contains "timeout" — both yield `api_timeout`, and the
///   Rust arm matches the message spelling only.
/// * the Bedrock model-id arm needs `CLAUDE_CODE_USE_BEDROCK`; the caller
///   supplies [`RetryEnv::bedrock_enabled`] through
///   [`classify_api_error_env`]. [`classify_api_error`] assumes it off.
/// * the connection-error arm needs the SDK type; here it is
///   `is_connection_error`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_api_error(error: &ApiFailure) -> &'static str {
    classify_api_error_env(error, &RetryEnv::default())
}

/// [`classify_api_error`] with the environment supplied.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_api_error_env(error: &ApiFailure, env: &RetryEnv) -> &'static str {
    let message = &error.message;
    if message == "Request was aborted." {
        return "aborted";
    }
    if error.is_connection_error && message.to_lowercase().contains("timeout") {
        return "api_timeout";
    }
    if message.contains(REPEATED_529_ERROR_MESSAGE) {
        return "repeated_529";
    }
    if message.contains(CUSTOM_OFF_SWITCH_MESSAGE) {
        return "capacity_off_switch";
    }
    if error.status == Some(429) {
        return "rate_limit";
    }
    if error.status == Some(529) || message.contains("\"type\":\"overloaded_error\"") {
        return "server_overload";
    }
    if message
        .to_lowercase()
        .contains(&PROMPT_TOO_LONG_ERROR_MESSAGE.to_lowercase())
    {
        return "prompt_too_long";
    }
    if is_media_size_error(message)
        && message.find("maximum of ").is_some_and(|start| {
            let rest = &message[start + "maximum of ".len()..];
            let digits_end = rest
                .find(|ch: char| !ch.is_ascii_digit())
                .unwrap_or(rest.len());
            digits_end > 0 && rest[digits_end..].starts_with(" PDF pages")
        })
    {
        return "pdf_too_large";
    }
    if message.contains("The PDF specified is password protected") {
        return "pdf_password_protected";
    }
    if error.status == Some(400) && message.contains("image exceeds") && message.contains("maximum")
    {
        return "image_too_large";
    }
    if error.status == Some(400)
        && message.contains("image dimensions exceed")
        && message.contains("many-image")
    {
        return "image_too_large";
    }
    if error.status == Some(400)
        && message
            .contains("`tool_use` ids were found without `tool_result` blocks immediately after")
    {
        return "tool_use_mismatch";
    }
    if error.status == Some(400)
        && message.contains("unexpected `tool_use_id` found in `tool_result`")
    {
        return "unexpected_tool_result";
    }
    if error.status == Some(400) && message.contains("`tool_use` ids must be unique") {
        return "duplicate_tool_use_id";
    }
    if error.status == Some(400) && message.to_lowercase().contains("invalid model name") {
        return "invalid_model";
    }
    if message
        .to_lowercase()
        .contains(&CREDIT_BALANCE_TOO_LOW_ERROR_MESSAGE.to_lowercase())
    {
        return "credit_balance_low";
    }
    if message.to_lowercase().contains("x-api-key") {
        return "invalid_api_key";
    }
    if matches!(
        error.kind(),
        crate::api::ProviderErrorKind::Permission(crate::api::PermissionErrorKind::Revoked)
    ) {
        return "token_revoked";
    }
    if matches!(error.status, Some(401 | 403))
        && message.contains("OAuth authentication is currently not allowed for this organization")
    {
        return "oauth_org_not_allowed";
    }
    if matches!(error.status, Some(401 | 403)) {
        return "auth_error";
    }
    if env.bedrock_enabled && message.to_lowercase().contains("model id") {
        return "bedrock_model_access";
    }
    if let Some(status) = error.status {
        if status >= 500 {
            return "server_error";
        }
        if status >= 400 {
            return "client_error";
        }
    }
    if error.is_connection_error {
        if connection_error_details(error).is_some_and(|details| details.is_ssl_error) {
            return "ssl_cert_error";
        }
        return "connection_error";
    }
    "unknown"
}

// ---------------------------------------------------------------------------
// Foreground 529 gate
// ---------------------------------------------------------------------------

/// Legacy `FOREGROUND_529_RETRY_SOURCES` (`withRetry.ts:62-82`), excluding the
/// gated `bash_classifier` entry (see
/// [`should_retry_529_with`]).
pub const FOREGROUND_529_RETRY_SOURCES: &[&str] = &[
    "repl_main_thread",
    "repl_main_thread:outputStyle:custom",
    "repl_main_thread:outputStyle:Explanatory",
    "repl_main_thread:outputStyle:Learning",
    "sdk",
    "agent:custom",
    "agent:default",
    "agent:builtin",
    "compact",
    "hook_agent",
    "hook_prompt",
    "verification_agent",
    "side_question",
    // Security classifiers must complete for auto-mode correctness.
    "auto_mode",
];

/// Legacy `shouldRetry529` (`withRetry.ts:84-88`): `undefined` (untagged call
/// paths) retries; a tagged source retries only when it is on the foreground
/// list, with exact membership and no prefix matching.
///
/// `bash_classifier` is feature-gated in legacy (`:81`, `feature('BASH_CLASSIFIER')`),
/// and that gate is OFF in this restored tree, which is why the default here
/// does not include it. [`should_retry_529_with`] lets a caller supply the
/// gate, matching legacy's build-time expansion.
pub fn should_retry_529(query_source: Option<&str>) -> bool {
    should_retry_529_with(query_source, false)
}

/// [`should_retry_529`] with the `BASH_CLASSIFIER` feature gate supplied.
pub fn should_retry_529_with(query_source: Option<&str>, bash_classifier_enabled: bool) -> bool {
    match query_source {
        // Legacy: undefined -> retry (conservative for untagged paths).
        None => true,
        Some("bash_classifier") => bash_classifier_enabled,
        Some(source) => FOREGROUND_529_RETRY_SOURCES.contains(&source),
    }
}

// ---------------------------------------------------------------------------
// shouldRetry (status classification)
// ---------------------------------------------------------------------------

/// Legacy `shouldRetry` (`withRetry.ts:696-787`). Pure: the 401
/// `clearApiKeyHelperCache()` side effect is not performed here.
pub fn should_retry(error: &ApiFailure, env: &RetryEnv) -> bool {
    // Never retry mock errors; they come from /mock-limits for testing.
    if error.is_mock_rate_limit {
        return false;
    }

    // Persistent mode: 429/529 always retryable, bypassing subscriber gates
    // and x-should-retry.
    if env.persistent_retry_enabled() && is_transient_capacity_error(error) {
        return true;
    }

    // CCR mode: infrastructure JWTs make a Permission failure a transient blip.
    if env.remote && error.kind().needs_reauth() {
        return true;
    }

    let kind = error.kind();

    // The SDK sometimes loses the 529 status during streaming.
    if kind.is_overload() {
        return true;
    }

    if matches!(
        kind,
        crate::api::ProviderErrorKind::Protocol(crate::api::ProtocolErrorKind::ContextOverflow)
    ) {
        return true;
    }

    let should_retry_header = error.header("x-should-retry");

    // Obey the server, but a Max/Pro subscriber's `true` means "in several
    // hours", so it is honoured only for enterprises and non-subscribers.
    if should_retry_header == Some("true")
        && (!env.claude_ai_subscriber || env.enterprise_subscriber)
    {
        return true;
    }

    // Ants may ignore `false` for 5xx only; every other status respects it.
    if should_retry_header == Some("false") {
        let is_5xx = error.status.is_some_and(|status| status >= 500);
        let ant = env.user_type.as_deref() == Some("ant");
        if !(ant && is_5xx) {
            return false;
        }
    }

    // Connection failures, request timeouts, lock timeouts.
    if matches!(
        kind,
        crate::api::ProviderErrorKind::Retryable(
            crate::api::RetryableErrorKind::Transport | crate::api::RetryableErrorKind::Server
        )
    ) {
        return true;
    }

    match kind {
        // Rate limits, except for ClaudeAI subscribers (enterprises use PAYG).
        crate::api::ProviderErrorKind::Retryable(crate::api::RetryableErrorKind::RateLimited) => {
            !env.claude_ai_subscriber || env.enterprise_subscriber
        }
        // Legacy allowlist: 401 refreshes the API key and retries; a revoked
        // 403 retries after the OAuth refresh. Other permission denials are
        // terminal. The revoked flag travels on the typed kind, so this arm
        // never reads the message text.
        crate::api::ProviderErrorKind::Permission(permission) => {
            error.status == Some(401)
                || (error.is_api_error && permission == crate::api::PermissionErrorKind::Revoked)
        }
        // Overloaded was handled above, but keep the match exhaustive.
        crate::api::ProviderErrorKind::Retryable(_) => true,
        crate::api::ProviderErrorKind::Quota
        | crate::api::ProviderErrorKind::Protocol(_)
        | crate::api::ProviderErrorKind::Cancelled => false,
    }
}

// ---------------------------------------------------------------------------
// Max retries
// ---------------------------------------------------------------------------

/// Legacy `getDefaultMaxRetries` (`withRetry.ts:789-794`).
///
/// DIVERGENCE (the same one `rust/api.rs` records): legacy feeds
/// `parseInt(v, 10)` straight into the loop with no validation, so junk yields
/// `NaN` and a negative value makes `attempt <= maxRetries + 1` false at
/// `attempt = 1`, issuing ZERO requests. Rust falls back to the default for
/// unparseable or non-positive input instead of silently issuing no request.
pub fn default_max_retries_from(raw: Option<&str>) -> usize {
    match raw {
        Some(raw) => parse_int_prefix(raw)
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_MAX_RETRIES),
        None => DEFAULT_MAX_RETRIES,
    }
}

/// JS `parseInt(value, 10)`: optional whitespace, optional sign, then the
/// leading run of ASCII digits. `None` mirrors `NaN` (no digits, or an i64
/// overflow).
fn parse_int_prefix(raw: &str) -> Option<i64> {
    let trimmed = raw.trim_start();
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let end = digits
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    let value = digits[..end].parse::<i64>().ok()?;
    Some(if negative { -value } else { value })
}

// ---------------------------------------------------------------------------
// Delays
// ---------------------------------------------------------------------------

/// Legacy `getRetryDelay` (`withRetry.ts:530-548`). `attempt` is 1-based.
/// `jitter` is the injected `Math.random()` value in `[0, 1)`.
pub fn get_retry_delay(
    attempt: usize,
    retry_after_header: Option<&str>,
    max_delay_ms: i64,
    jitter: f64,
) -> i64 {
    if let Some(header) = retry_after_header.filter(|value| !value.is_empty()) {
        if let Some(seconds) = parse_int_prefix(header) {
            return seconds.saturating_mul(1000);
        }
    }
    let exponent = i32::try_from(attempt.saturating_sub(1)).unwrap_or(i32::MAX);
    let base = (BASE_DELAY_MS as f64 * 2f64.powi(exponent)).min(max_delay_ms as f64);
    let jitter = jitter.clamp(0.0, 1.0);
    (base + jitter * 0.25 * base).floor() as i64
}

/// Legacy `getRetryAfter` (`:519-528`) with JS truthiness (empty is absent).
fn get_retry_after(error: &ApiFailure) -> Option<&str> {
    error.header_truthy("retry-after")
}

/// Legacy `getRetryAfterMs` (`:803-812`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn get_retry_after_ms(error: &ApiFailure) -> Option<i64> {
    get_retry_after(error)
        .and_then(parse_int_prefix)
        .map(|seconds| seconds.saturating_mul(1000))
}

/// Legacy `getRateLimitResetDelayMs` (`:814-822`). `Number(header)` accepts
/// whitespace and decimals, hence the `f64` parse.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn get_rate_limit_reset_delay_ms(error: &ApiFailure, now_ms: i64) -> Option<i64> {
    let header = error.header_truthy("anthropic-ratelimit-unified-reset")?;
    let reset_unix_sec = header.trim().parse::<f64>().ok()?;
    if !reset_unix_sec.is_finite() {
        return None;
    }
    // The header is server-controlled: a huge negative value saturates the
    // float cast to `i64::MIN`, and a plain `- now_ms` then underflows in a
    // debug build (panic) instead of reading as "no future reset".
    let delay_ms = ((reset_unix_sec * 1000.0) as i64).saturating_sub(now_ms);
    if delay_ms <= 0 {
        return None;
    }
    Some(delay_ms.min(PERSISTENT_RESET_CAP_MS))
}

// ---------------------------------------------------------------------------
// Context-overflow parsing
// ---------------------------------------------------------------------------

pub use crate::api_errors::ContextOverflow;




 

pub fn parse_max_tokens_context_overflow_error(error: &ApiFailure) -> Option<ContextOverflow> {
    crate::api_errors::parse_max_tokens_context_overflow(error.status?, &error.message)
}

// ---------------------------------------------------------------------------
// Output-allowance rejections
// ---------------------------------------------------------------------------

/// A provider's "the output allowance you asked for is larger than this
/// deployment accepts" 400.
///
/// This is a different failure from the context-overflow sentence legacy
/// parses: the input fits, only the requested completion budget is too big.
/// Gateways spell it several ways and only some name the ceiling, so the
/// parser reports one when it finds it and the caller falls back to the
/// conservative compat default otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutputCapRejection {
    /// The ceiling the provider named, when it named one. `None` means the
    /// rejection is real but the message did not publish a number.
    pub ceiling: Option<u32>,
}

/// Recognise a 400/422 that rejects the requested output allowance.
///
/// Deliberately stricter than [`crate::api_errors::parse_openai_context_overflow`]: a message is
/// only an output-cap rejection when it names one of the output field
/// spellings (`max_tokens`, `max_completion_tokens`, `max_output_tokens`,
/// `maxOutputTokens`, or "completion/output tokens") AND says that value is
/// too large. A bare `max_tokens: Field required` is not this class, and the
/// `input length and max_tokens exceed context limit` sentence is excluded so
/// the existing overflow recovery keeps owning it.
pub(crate) fn parse_max_tokens_too_large(status: u16, message: &str) -> Option<OutputCapRejection> {
    if !matches!(status, 400 | 422) || message.is_empty() {
        return None;
    }
    let lower = message.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|ch| !matches!(ch, '_' | '-' | ' '))
        .collect();
    let names_cap = compact.contains("maxtokens")
        || compact.contains("maxcompletiontokens")
        || compact.contains("maxoutputtokens")
        || lower.contains("completion tokens")
        || lower.contains("output tokens");
    let too_large = lower.contains("too large")
        || lower.contains("too many")
        || lower.contains("exceeds the maximum")
        || lower.contains("exceed the maximum")
        || lower.contains("exceeds the limit")
        || lower.contains("greater than the maximum")
        || lower.contains("maximum allowed number of")
        || lower.contains("must be less than or equal to")
        || lower.contains("is larger than the maximum");
    if !names_cap || !too_large {
        return None;
    }
    // The legacy overflow sentence and the OpenAI context-overflow sentence
    // are a different recovery. `input length and … > …` is the Anthropic
    // spelling; `maximum context length is …` alone is not enough to exclude
    // (OpenAI appends it to its max_tokens-too-large 400), only the sentence
    // that reports the input length is.
    if lower.contains("context limit") || lower.contains("context_length_exceeded") {
        return None;
    }
    let number_after = |haystack: &str, marker: &str| -> Option<u32> {
        let rest = haystack.split_once(marker)?.1.trim_start();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok().filter(|value| *value > 0)
    };
    let ceiling = [
        "supports at most ",
        "support at most ",
        "maximum allowed number of output tokens is ",
        "maximum number of output tokens is ",
        "maximum completion tokens is ",
        "maximum output tokens is ",
        "maximum output is ",
        "max output tokens of ",
        "max completion tokens of ",
        "upper limit is ",
        "must be less than or equal to ",
        "expected an integer <= ",
        "expected an integer less than or equal to ",
        "less than or equal to ",
        "reduce the output allowance to ",
        "reduce max_tokens to ",
        "reduce max_completion_tokens to ",
        "reduce max_output_tokens to ",
        "reduce it to ",
        "reduce to ",
    ]
    .iter()
    .find_map(|marker| number_after(&lower, marker))
    .or_else(|| {
        // `max_tokens: 40000 > 32000` / `max_tokens 40000 exceeds 32000`:
        // the value after the comparison is the provider's ceiling.
        let (_, rest) = lower.split_once(" > ")?;
        number_after(rest, "")
    });
    Some(OutputCapRejection { ceiling })
}

// ---------------------------------------------------------------------------
// Runtime seams
// ---------------------------------------------------------------------------

/// Time source, jitter source and sleep sink. Legacy calls `Date.now()`,
/// `Math.random()` and `sleep(ms)`; injecting them keeps the state machine
/// deterministic. `sleep_ms` receives legacy's raw value, which may be
/// negative (a malformed `Retry-After`); a real clock treats that as 0, a test
/// clock records it verbatim.
pub trait RetryClock {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn now_ms(&mut self) -> i64;
    fn sleep_ms(&mut self, ms: i64);
    /// `Math.random()` in `[0, 1)`.
    fn jitter(&mut self) -> f64;
}

/// Legacy `options.signal?.aborted` (`withRetry.ts:190-192`, `:491`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait AbortSignal {
    fn is_aborted(&mut self) -> bool;
}

/// Legacy `CooldownReason` (`src/utils/fastMode.ts`): `'overloaded'` for a
/// 529, `'rate_limit'` for a 429.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum FastModeCooldownReason {
    RateLimit,
    Overloaded,
}

/// Legacy's module-global fast-mode runtime state (`fastMode.ts:179-237`),
/// made explicit so runs do not share hidden state. `cooldown_until_ms` is
/// legacy's `{ status: 'cooldown', resetAt }`.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FastModeState {
    pub cooldown_until_ms: Option<i64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl FastModeState {
    /// Legacy `isFastModeCooldown()`: `getFastModeRuntimeState()` expires a
    /// cooldown once `Date.now() >= resetAt`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_cooldown(&self, now_ms: i64) -> bool {
        self.cooldown_until_ms
            .is_some_and(|reset_at| now_ms < reset_at)
    }

    pub fn clear(&mut self) {
        self.cooldown_until_ms = None;
    }
}

/// Every telemetry/logging/yield call site inside legacy's loop. Defaults are
/// no-ops, which is what "not wired to the CLI" means here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait RetryObserver {
    /// `logForDebugging("API error (attempt ...)")` (`withRetry.ts:256-259`).
    fn api_error(&mut self, _attempt: usize, _total_attempts: usize, _error: &ApiFailure) {}
    /// `logEvent('tengu_api_retry', ...)` (`:468-475`).
    fn retry_scheduled(&mut self, _attempt: usize, _delay_ms: i64, _error: &ApiFailure) {}
    /// Non-persistent `yield createSystemAPIErrorMessage(...)` (`:508-510`).
    fn retry_message(
        &mut self,
        _error: &ApiFailure,
        _delay_ms: i64,
        _attempt: usize,
        _max_retries: usize,
    ) {
    }
    /// `logEvent('tengu_api_persistent_retry_wait', ...)` (`:478-485`).
    fn persistent_retry_wait(&mut self, _status: Option<u16>, _delay_ms: i64, _attempt: usize) {}
    /// Chunked persistent-mode keep-alive yield (`:490-503`).
    fn heartbeat(
        &mut self,
        _error: &ApiFailure,
        _remaining_ms: i64,
        _attempt: usize,
        _max_retries: usize,
    ) {
    }
    /// `logEvent('tengu_api_529_background_dropped', ...)` (`:319-322`).
    fn background_529_dropped(&mut self, _query_source: Option<&str>) {}
    /// `logEvent('tengu_api_opus_fallback_triggered', ...)` (`:338-344`).
    fn fallback_triggered(&mut self, _original_model: &str, _fallback_model: &str) {}
    /// `logEvent('tengu_api_custom_529_overloaded_error', {})` (`:357-358`).
    fn repeated_529_exhausted(&mut self) {}
    /// `handleFastModeOverageRejection(reason)` (`:279`).
    fn fast_mode_overage_rejected(&mut self, _reason: Option<&str>) {}
    /// `handleFastModeRejectedByAPI()` (`:311`).
    fn fast_mode_rejected_by_api(&mut self) {}
    /// `triggerFastModeCooldown(resetAt, reason)` (`:300`).
    fn fast_mode_cooldown_triggered(&mut self, _reset_at_ms: i64, _reason: FastModeCooldownReason) {
    }
    /// `logEvent('tengu_max_tokens_context_overflow_adjustment', ...)` (`:418-423`).
    fn max_tokens_overflow_adjusted(
        &mut self,
        _overflow: &ContextOverflow,
        _adjusted_max_tokens: i64,
        _attempt: usize,
    ) {
    }
    /// `logError(new Error("availableContext ..."))` (`:399-404`).
    fn max_tokens_overflow_floor(&mut self, _available_context: i64) {}
    /// `clearAwsCredentialsCache()` (`:652`). Inert on Rust's bearer-only
    /// Bedrock path — it clears the `awsAuthRefresh` memo cache
    /// (`auth.ts:813`), which Rust never populates. Kept as a call site for
    /// the eventual `awsAuthRefresh` wiring.
    fn aws_credentials_cache_cleared(&mut self) {}
    /// `clearGcpCredentialsCache()` (`:690`). Same inertness as
    /// [`Self::aws_credentials_cache_cleared`] (`auth.ts:987`).
    fn gcp_credentials_cache_cleared(&mut self) {}
}

/// The four mutable seams handed to one loop run.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RetryRuntime<'a> {
    pub clock: &'a mut dyn RetryClock,
    pub abort: &'a mut dyn AbortSignal,
    pub observer: &'a mut dyn RetryObserver,
    pub fast_mode: &'a mut FastModeState,
}

// ---------------------------------------------------------------------------
// Options, context, results
// ---------------------------------------------------------------------------

/// Legacy `ThinkingConfig` (`src/utils/thinking.ts`), reduced to what the
/// context-overflow adjustment reads (`:407-410`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ThinkingConfig {
    #[default]
    Disabled,
    Enabled {
        budget_tokens: i64,
    },
}

/// Legacy `RetryOptions` (`withRetry.ts:127-142`). The caller-owned fields
/// `signal`, `getClient` and `operation` are represented by
/// [`AbortSignal`] and the `attempt_op` argument to [`run_retry_loop`].
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RetryOptions {
    pub model: String,
    pub fallback_model: Option<String>,
    pub max_retries: Option<usize>,
    pub thinking: ThinkingConfig,
    pub fast_mode: Option<bool>,
    pub query_source: Option<String>,
    /// Legacy `initialConsecutive529Errors` (`:135-141`): pre-seed the counter
    /// when a non-streaming retry loop follows a streaming 529.
    pub initial_consecutive_529_errors: Option<usize>,
}

impl Default for RetryOptions {
    fn default() -> Self {
        Self {
            model: String::new(),
            fallback_model: None,
            max_retries: None,
            thinking: ThinkingConfig::Disabled,
            fast_mode: None,
            query_source: None,
            initial_consecutive_529_errors: None,
        }
    }
}

/// Legacy `RetryContext` (`withRetry.ts:120-125`), the per-run mutable state
/// handed to each attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RetryContext {
    pub model: String,
    pub fast_mode: Option<bool>,
    pub max_tokens_override: Option<u64>,
}

/// Legacy `CannotRetryError` (`withRetry.ts:144-158`). `message` is
/// `errorMessage(originalError)`; failed background 529s and exhausted retries
/// carry the original error's text, while the repeated-529 path carries
/// [`REPEATED_529_ERROR_MESSAGE`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CannotRetryError {
    pub message: String,
    pub reason: CannotRetryReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CannotRetryReason {
    /// Normal classification failure (`:370-372`, `:377-382`, `:516`).
    Exhausted,
    /// Non-foreground source dropped a 529 immediately (`:318-324`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Background529Dropped,
    /// Third counted 529 with no fallback model (`:353-363`).
    Repeated529,
    /// Context-overflow adjustment would leave less than the output floor.
    ContextOverflowFloor,
}

/// Legacy `FallbackTriggeredError` / the task's `ModelFallbackError`
/// (`withRetry.ts:160-168`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ModelFallbackError {
    pub original_model: String,
    pub fallback_model: String,
}

impl std::fmt::Display for ModelFallbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Model fallback triggered: {} -> {}",
            self.original_model, self.fallback_model
        )
    }
}

impl std::fmt::Display for CannotRetryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum RetryFailure {
    ModelFallback(ModelFallbackError),
    CannotRetry(CannotRetryError),
    /// Legacy `throw new APIUserAbortError()` (`:190-192`, `:491`).
    Aborted,
}

impl std::fmt::Display for RetryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ModelFallback(error) => error.fmt(f),
            Self::CannotRetry(error) => error.fmt(f),
            Self::Aborted => f.write_str("Request aborted"),
        }
    }
}

/// A supplied attempt outcome.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum AttemptOutcome<T> {
    Success(T),
    Failure(ApiFailure),
}

/// Legacy's loop return value: the operation result plus the attempt number
/// that produced it.
#[derive(Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RetryOutcome<T> {
    pub value: T,
    pub attempts: usize,
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

/// Which cloud credential provider a failure's cache belongs to — legacy's
/// `isEnvTruthy(CLAUDE_CODE_USE_BEDROCK)` / `..._VERTEX` gates
/// (`withRetry.ts:632`, `:671`).
///
/// [`Self::from_env`] is the faithful derivation; a caller that knows the
/// provider from its own client state (`api::ProviderKind::Bedrock`) can name
/// it directly, which is why the scope is not just a pair of `bool`s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CloudCredentialScope {
    /// Neither provider: no credential cache is ever cleared.
    #[default]
    None,
    /// `CLAUDE_CODE_USE_BEDROCK`: the AWS credential cache
    /// (`clearAwsCredentialsCache`, `withRetry.ts:652`).
    Aws,
    /// `CLAUDE_CODE_USE_VERTEX`: the GCP credential cache (`:690`).
    Gcp,
}

impl CloudCredentialScope {
    /// Legacy's env gates. Bedrock is tested first because legacy's `||`
    /// short-circuits on `handleAwsCredentialError` (`:374`), so with both
    /// flags set only the AWS cache is cleared.
    pub fn from_env(env: &RetryEnv) -> Self {
        if env.bedrock_enabled {
            Self::Aws
        } else if env.vertex_enabled {
            Self::Gcp
        } else {
            Self::None
        }
    }

    /// The Bedrock scope, for a client whose provider kind says so.
    pub fn aws() -> Self {
        Self::Aws
    }

    /// The Vertex scope, for a client whose provider kind says so.
    pub fn gcp() -> Self {
        Self::Gcp
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_none(self) -> bool {
        self == Self::None
    }
}

/// Which credential cache a [`CloudCredentialCache`] seam just cleared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloudCredentialKind {
    Aws,
    Gcp,
}

/// The injected seam for legacy's two credential-cache clears
/// (`withRetry.ts` calls `clearAwsCredentialsCache` / `clearGcpCredentialsCache`
/// at `:652` and `:690`).
///
/// The default bodies do nothing, which is what a caller with no such cache
/// wants. A caller that *has* one implements this and the retry policy fires it
/// at legacy's site. This is the only route those clears have into production:
/// [`ApiFailure::is_aws_credentials_error`] is read nowhere else in the tree,
/// and the live `api.rs` loop never reaches here until a caller passes a seam to
/// [`run_with_retry_policy`] or [`plan_retry_step`].
pub trait CloudCredentialCache {
    /// `clearAwsCredentialsCache()` (`auth.ts:813`).
    fn clear_aws_credentials(&mut self) {}
    /// `clearGcpCredentialsCache()` (`auth.ts:987`).
    fn clear_gcp_credentials(&mut self) {}
}

/// A [`CloudCredentialCache`] that clears nothing, for callers that only want
/// the retry classification and backoff.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoCredentialCache;

impl CloudCredentialCache for NoCredentialCache {}

/// Routes the seam onto [`RetryObserver`]'s two callbacks so [`run_retry_loop`]
/// keeps its observer-only signature.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct ObserverCredentialCache<'a>(&'a mut dyn RetryObserver);

impl CloudCredentialCache for ObserverCredentialCache<'_> {
    fn clear_aws_credentials(&mut self) {
        self.0.aws_credentials_cache_cleared();
    }

    fn clear_gcp_credentials(&mut self) {
        self.0.gcp_credentials_cache_cleared();
    }
}

/// Legacy's `handleAwsCredentialError || handleGcpCredentialError`
/// (`withRetry.ts:374-382`): clear the expired-credential cache for `scope`,
/// reporting which one fired. `None` means neither arm applied, i.e. the
/// ordinary [`should_retry`] verdict decides.
fn handle_cloud_auth_error(
    error: &ApiFailure,
    scope: CloudCredentialScope,
    cache: &mut dyn CloudCredentialCache,
) -> Option<CloudCredentialKind> {
    // `isBedrockAuthError` (`:631-644`).
    let bedrock_auth = scope == CloudCredentialScope::Aws
        && (error.is_aws_credentials_error || (error.is_api_error && error.status == Some(403)));
    if bedrock_auth {
        cache.clear_aws_credentials();
        return Some(CloudCredentialKind::Aws);
    }
    // `isVertexAuthError` (`:670-682`).
    let vertex_auth = scope == CloudCredentialScope::Gcp
        && (is_google_auth_library_credential_error(error)
            || (error.is_api_error && error.status == Some(401)));
    if vertex_auth {
        cache.clear_gcp_credentials();
        return Some(CloudCredentialKind::Gcp);
    }
    None
}

/// The public form of legacy's `handleAwsCredentialError || handleGcpCredentialError`
/// (`withRetry.ts:374-382`) for a caller that keeps its OWN loop: clear the
/// expired-credential cache for `scope` and report which one fired.
///
/// `Some(kind)` means legacy would retry this failure regardless of
/// [`should_retry`] (an expired cloud credential is retryable by definition);
/// `None` means neither cloud arm applies and the caller's own classification
/// stands. The seam is invoked at most once per call, which is what makes
/// "exactly one clear per credential failure" testable.
pub fn clear_credentials_for_auth_failure(
    error: &ApiFailure,
    scope: CloudCredentialScope,
    cache: &mut dyn CloudCredentialCache,
) -> Option<CloudCredentialKind> {
    handle_cloud_auth_error(error, scope, cache)
}

/// Port of legacy's `withRetry` loop (`src/services/api/withRetry.ts:170-517`).
///
/// # ORACLE ONLY — this function is not on the request path
///
/// Nothing in production calls this loop. The binary runs
/// `api.rs::ApiClient::retry_attempts`, the second, independent port of the
/// same legacy function. This body is retained as the executable oracle that
/// `api.rs`'s live loop and this module's policy helpers are compared against
/// (the split is pinned by
/// `run_retry_loop_is_unwired_and_api_rs_runs_the_live_loop`). Do not add a
/// production caller without first retiring the `api.rs` loop; two state
/// machines on the request path would multiply retries.
///
/// The caller's `attempt_op` stands in for `operation(client, attempt,
/// retryContext)`: it receives the 1-based attempt number and the mutable
/// [`RetryContext`], and returns the attempt's outcome. Client construction,
/// auth refresh, mock-limit injection and the actual transport are the
/// caller's responsibility (see the module header).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_retry_loop<T>(
    options: &RetryOptions,
    env: &RetryEnv,
    runtime: RetryRuntime<'_>,
    mut attempt_op: impl FnMut(usize, &RetryContext) -> AttemptOutcome<T>,
) -> Result<RetryOutcome<T>, RetryFailure> {
    let RetryRuntime {
        clock,
        abort,
        observer,
        fast_mode,
    } = runtime;

    let max_retries = options
        .max_retries
        .unwrap_or_else(|| default_max_retries_from(env.max_retries_var.as_deref()));
    let mut context = RetryContext {
        model: options.model.clone(),
        // `:180-184`: fast mode is only recorded when fast mode is enabled.
        fast_mode: if env.fast_mode_enabled {
            options.fast_mode
        } else {
            None
        },
        max_tokens_override: None,
    };
    let mut consecutive_529_errors = options.initial_consecutive_529_errors.unwrap_or(0);
    let mut persistent_attempt = 0usize;
    let mut last_error: Option<ApiFailure> = None;
    let mut attempt = 1usize;

    // Legacy `for (attempt = 1; attempt <= maxRetries + 1; attempt++)` (`:189`).
    // The increment is manual because the persistent branch intervenes before
    // the loop's own increment (`:506`).
    while attempt <= max_retries.saturating_add(1) {
        if abort.is_aborted() {
            return Err(RetryFailure::Aborted);
        }

        // `:194-198`: captured BEFORE the attempt, because fast-mode fallback
        // may flip `retryContext.fastMode` mid-loop.
        let was_fast_mode_active = env.fast_mode_enabled
            && context.fast_mode == Some(true)
            && !fast_mode.is_cooldown(clock.now_ms());

        let error = match attempt_op(attempt, &context) {
            AttemptOutcome::Success(value) => {
                return Ok(RetryOutcome {
                    value,
                    attempts: attempt,
                });
            }
            AttemptOutcome::Failure(error) => error,
        };
        last_error = Some(error.clone());
        observer.api_error(attempt, max_retries.saturating_add(1), &error);

        // -- Fast-mode 429/529 branch (`:261-305`) -------------------------
        // Only when fast mode was active for THIS attempt and we are not in
        // the persistent keep-alive path. A `continue` here skips the
        // `attempt > maxRetries` check, exactly as legacy's `continue` does.
        if was_fast_mode_active
            && !env.persistent_retry_enabled()
            && error.is_api_error
            && (error.status == Some(429) || is_529_error(&error))
        {
            // Overage rejection: permanently disable fast mode, no delay.
            if let Some(reason) =
                error.header("anthropic-ratelimit-unified-overage-disabled-reason")
            {
                observer.fast_mode_overage_rejected(Some(reason));
                context.fast_mode = Some(false);
                attempt += 1;
                continue;
            }

            let retry_after_ms = get_retry_after_ms(&error);
            if retry_after_ms.is_some_and(|ms| ms < SHORT_RETRY_THRESHOLD_MS) {
                // Short retry-after: wait and retry with fast mode still
                // active to preserve the prompt cache.
                clock.sleep_ms(retry_after_ms.unwrap_or(0));
                attempt += 1;
                continue;
            }

            // Long or unknown retry-after: enter cooldown at standard speed,
            // with a minimum hold to avoid flip-flopping.
            let cooldown_ms = retry_after_ms
                .unwrap_or(DEFAULT_FAST_MODE_FALLBACK_HOLD_MS)
                .max(MIN_COOLDOWN_MS);
            let reset_at_ms = clock.now_ms().saturating_add(cooldown_ms);
            if env.fast_mode_enabled {
                fast_mode.cooldown_until_ms = Some(reset_at_ms);
                observer.fast_mode_cooldown_triggered(
                    reset_at_ms,
                    if is_529_error(&error) {
                        FastModeCooldownReason::Overloaded
                    } else {
                        FastModeCooldownReason::RateLimit
                    },
                );
            }
            if env.fast_mode_enabled {
                context.fast_mode = Some(false);
            }
            attempt += 1;
            continue;
        }

        // -- Fast mode rejected by the API (`:307-314`) ---------------------
        if was_fast_mode_active && is_fast_mode_not_enabled_error(&error) {
            observer.fast_mode_rejected_by_api();
            context.fast_mode = Some(false);
            attempt += 1;
            continue;
        }

        // -- Non-foreground sources bail on the FIRST 529 (`:316-324`) ------
        if is_529_error(&error)
            && !should_retry_529_with(options.query_source.as_deref(), env.bash_classifier_enabled)
        {
            observer.background_529_dropped(options.query_source.as_deref());
            return Err(RetryFailure::CannotRetry(CannotRetryError {
                message: error.message,
                reason: CannotRetryReason::Background529Dropped,
            }));
        }

        // -- Consecutive-529 tracking (`:326-365`) -------------------------
        // The counter only increments; legacy never resets it on a non-529,
        // so an intervening 429/500 does not break the run of overloads.
        if is_529_error(&error)
            && (env.fallback_for_all_primary_models
                || (!env.claude_ai_subscriber && env.non_custom_opus_model))
        {
            consecutive_529_errors += 1;
            if consecutive_529_errors >= MAX_529_RETRIES {
                if let Some(fallback_model) = options.fallback_model.as_deref() {
                    observer.fallback_triggered(&options.model, fallback_model);
                    return Err(RetryFailure::ModelFallback(ModelFallbackError {
                        original_model: options.model.clone(),
                        fallback_model: fallback_model.to_owned(),
                    }));
                }
                if env.user_type.as_deref() == Some("external")
                    && !env.is_sandbox
                    && !env.persistent_retry_enabled()
                {
                    observer.repeated_529_exhausted();
                    return Err(RetryFailure::CannotRetry(CannotRetryError {
                        message: REPEATED_529_ERROR_MESSAGE.to_owned(),
                        reason: CannotRetryReason::Repeated529,
                    }));
                }
            }
        }

        // -- Retry budget (`:367-372`) --------------------------------------
        let persistent = env.persistent_retry_enabled() && is_transient_capacity_error(&error);
        if attempt > max_retries && !persistent {
            return Err(RetryFailure::CannotRetry(CannotRetryError {
                message: error.message,
                reason: CannotRetryReason::Exhausted,
            }));
        }

        // -- Cloud auth errors (`:374-382`) ---------------------------------
        let handled_cloud_auth = handle_cloud_auth_error(
            &error,
            CloudCredentialScope::from_env(env),
            &mut ObserverCredentialCache(&mut *observer),
        )
        .is_some();
        if !handled_cloud_auth && (!error.is_api_error || !should_retry(&error, env)) {
            return Err(RetryFailure::CannotRetry(CannotRetryError {
                message: error.message,
                reason: CannotRetryReason::Exhausted,
            }));
        }

        // -- Max-tokens context overflow (`:384-427`) ----------------------
        if error.is_api_error {
            if let Some(overflow) = parse_max_tokens_context_overflow_error(&error) {
                // All three terms come from the provider's 400 text (the exact
                // parser does not range-check them), so a hostile or garbled
                // message must saturate instead of underflowing in a debug
                // build. A negative result reads as "no room", the floor arm.
                let available_context = overflow
                    .context_limit
                    .saturating_sub(overflow.input_tokens)
                    .saturating_sub(1000)
                    .max(0);
                if available_context < FLOOR_OUTPUT_TOKENS {
                    observer.max_tokens_overflow_floor(available_context);
                    // Legacy logs the floor message then rethrows the ORIGINAL
                    // error (`:399-405`).
                    return Err(RetryFailure::CannotRetry(CannotRetryError {
                        message: error.message,
                        reason: CannotRetryReason::ContextOverflowFloor,
                    }));
                }
                let min_required = match options.thinking {
                    ThinkingConfig::Enabled { budget_tokens } => budget_tokens.saturating_add(1),
                    ThinkingConfig::Disabled => 1,
                };
                let adjusted_max_tokens =
                    FLOOR_OUTPUT_TOKENS.max(available_context).max(min_required);
                context.max_tokens_override = Some(adjusted_max_tokens as u64);
                observer.max_tokens_overflow_adjusted(&overflow, adjusted_max_tokens, attempt);
                attempt += 1;
                continue;
            }
        }

        // -- Delay selection (`:429-475`) -----------------------------------
        let retry_after = get_retry_after(&error);
        let delay_ms = if persistent {
            persistent_attempt += 1;
            let backoff = get_retry_delay(
                persistent_attempt,
                retry_after,
                PERSISTENT_MAX_BACKOFF_MS,
                clock.jitter(),
            )
            .min(PERSISTENT_RESET_CAP_MS);
            if error.status == Some(429) {
                // Window-based limits carry a reset timestamp: wait for it
                // rather than polling every 5 minutes.
                get_rate_limit_reset_delay_ms(&error, clock.now_ms()).unwrap_or(backoff)
            } else {
                backoff
            }
        } else {
            get_retry_delay(attempt, retry_after, DEFAULT_MAX_DELAY_MS, clock.jitter())
        };
        let reported_attempt = if persistent {
            persistent_attempt
        } else {
            attempt
        };
        observer.retry_scheduled(reported_attempt, delay_ms, &error);

        if persistent {
            if delay_ms > 60_000 {
                observer.persistent_retry_wait(error.status, delay_ms, reported_attempt);
            }
            // Chunk long sleeps so the host sees periodic activity (`:486-503`).
            let mut remaining = delay_ms;
            while remaining > 0 {
                if abort.is_aborted() {
                    return Err(RetryFailure::Aborted);
                }
                if error.is_api_error {
                    observer.heartbeat(&error, remaining, reported_attempt, max_retries);
                }
                let chunk = remaining.min(HEARTBEAT_INTERVAL_MS);
                clock.sleep_ms(chunk);
                remaining -= chunk;
            }
            // Clamp so the loop never terminates (`:504-506`); backoff uses
            // the separately growing `persistent_attempt`.
            if attempt >= max_retries {
                attempt = max_retries;
            }
        } else {
            if error.is_api_error {
                observer.retry_message(&error, delay_ms, attempt, max_retries);
            }
            clock.sleep_ms(delay_ms);
        }

        attempt += 1;
    }

    // Legacy `throw new CannotRetryError(lastError, retryContext)` (`:516`).
    Err(RetryFailure::CannotRetry(CannotRetryError {
        message: last_error
            .map(|error| error.message)
            .unwrap_or_else(|| "no attempt completed".to_owned()),
        reason: CannotRetryReason::Exhausted,
    }))
}

// ---------------------------------------------------------------------------
// Production entry point: one attempt at a time, no policy ownership
// ---------------------------------------------------------------------------

/// The retry policy a caller must know, without legacy's full [`RetryOptions`]
/// surface: how many attempts, how far the backoff may grow, which cloud
/// credential the clear seam belongs to, and the environment inputs
/// [`should_retry`] reads.
///
/// Build it with [`Self::from_env`] (the faithful `process.env` derivation) and
/// override the two fields a client knows better than the environment does —
/// the attempt budget and the provider scope — with the `with_*` setters.
#[derive(Clone, Debug)]
pub struct RetryPlan {
    /// Legacy `maxRetries` (`withRetry.ts:189`): total attempts are this plus
    /// one. `CLAUDE_CODE_MAX_RETRIES` is read by [`Self::from_env`].
    pub max_retries: usize,
    /// Legacy `MAX_DELAY_MS` (`:547`): the cap on the exponential term only; a
    /// `Retry-After` header bypasses it, exactly as in legacy.
    pub max_delay_ms: i64,
    /// Which credential cache a Bedrock/Vertex auth failure clears.
    pub cloud: CloudCredentialScope,
    /// Classification inputs (`x-should-retry`, subscriber flags, remote mode).
    pub env: RetryEnv,
}

impl RetryPlan {
    /// The policy an empty legacy environment yields, with the attempt budget
    /// taken from `CLAUDE_CODE_MAX_RETRIES` (`withRetry.ts:789-794`).
    pub fn from_env(env: RetryEnv) -> Self {
        let cloud = CloudCredentialScope::from_env(&env);
        let max_retries = default_max_retries_from(env.max_retries_var.as_deref());
        Self {
            max_retries,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
            cloud,
            env,
        }
    }

    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn with_max_delay_ms(mut self, max_delay_ms: i64) -> Self {
        self.max_delay_ms = max_delay_ms;
        self
    }

    pub fn with_cloud(mut self, cloud: CloudCredentialScope) -> Self {
        self.cloud = cloud;
        self
    }
}

/// What a caller's loop should do with one failed attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetryStep {
    /// Send the next attempt after `delay_ms` (legacy's `getRetryDelay`,
    /// `withRetry.ts:530-548`).
    Retry {
        delay_ms: i64,
        /// Set when the failure was a cloud credential failure: the seam was
        /// invoked exactly once for this failure, before this value was
        /// returned.
        cleared: Option<CloudCredentialKind>,
    },
    /// Surface the failure (legacy's `throw new CannotRetryError`, `:377-382`).
    Stop { reason: CannotRetryReason },
}

/// Decide one failed attempt, in legacy's order:
///
/// 1. the attempt budget (`:367-372`) — checked BEFORE the credential clears,
///    so an exhausted run does not clear a cache it will never use;
/// 2. the Bedrock/Vertex credential clears (`:374-382`), which are retryable
///    regardless of [`should_retry`] and are the reason this seam exists;
/// 3. [`should_retry`] (`:696-787`);
/// 4. the backoff (`:429-475`).
///
/// `attempt` is 1-based, as in legacy. Fast-mode, 529-counting, model fallback
/// and the `max_tokens` overflow arm are deliberately NOT here: they stay in
/// the caller's loop (`api.rs::retry_attempts`), which already owns that state.
pub fn plan_retry_step(
    error: &ApiFailure,
    attempt: usize,
    plan: &RetryPlan,
    clock: &mut dyn RetryClock,
    cache: &mut dyn CloudCredentialCache,
) -> RetryStep {
    if attempt > plan.max_retries {
        return RetryStep::Stop {
            reason: CannotRetryReason::Exhausted,
        };
    }
    let cleared = handle_cloud_auth_error(error, plan.cloud, cache);
    if cleared.is_none() && (!error.is_api_error || !should_retry(error, &plan.env)) {
        return RetryStep::Stop {
            reason: CannotRetryReason::Exhausted,
        };
    }
    let delay_ms = get_retry_delay(
        attempt,
        get_retry_after(error),
        plan.max_delay_ms,
        clock.jitter(),
    );
    RetryStep::Retry { delay_ms, cleared }
}

/// Run `attempt_op` under legacy's retry policy and return the final outcome.
///
/// `attempt_op` receives the 1-based attempt number and returns that attempt's
/// outcome; the transport, client construction and auth refresh stay with the
/// caller. Everything else — the retryable/non-retryable classification, the
/// backoff schedule, and the credential-cache clear on a Bedrock/Vertex auth
/// failure — happens here, through the injected [`CloudCredentialCache`] seam,
/// so a caller can adopt the policy without re-deriving or owning any of it.
///
/// This is the seam a production loop should call; the live `api.rs` loop has
/// its own copy of the classification and never clears a cache (see the module
/// header and `run_retry_loop_is_unwired_and_api_rs_runs_the_live_loop`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_with_retry_policy<T>(
    plan: &RetryPlan,
    clock: &mut dyn RetryClock,
    cache: &mut dyn CloudCredentialCache,
    mut attempt_op: impl FnMut(usize) -> AttemptOutcome<T>,
) -> Result<RetryOutcome<T>, RetryFailure> {
    let mut attempt = 1usize;
    while attempt <= plan.max_retries.saturating_add(1) {
        let error = match attempt_op(attempt) {
            AttemptOutcome::Success(value) => {
                return Ok(RetryOutcome {
                    value,
                    attempts: attempt,
                });
            }
            AttemptOutcome::Failure(error) => error,
        };
        match plan_retry_step(&error, attempt, plan, clock, cache) {
            RetryStep::Retry { delay_ms, .. } => clock.sleep_ms(delay_ms),
            RetryStep::Stop { reason } => {
                return Err(RetryFailure::CannotRetry(CannotRetryError {
                    message: error.message,
                    reason,
                }));
            }
        }
        attempt += 1;
    }
    // Unreachable with a `max_retries` of 0 or more (the loop always runs one
    // attempt); kept so the signature cannot silently return a success.
    Err(RetryFailure::CannotRetry(CannotRetryError {
        message: "no attempt completed".to_owned(),
        reason: CannotRetryReason::Exhausted,
    }))
}






























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
