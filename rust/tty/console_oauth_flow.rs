//! Interactive OAuth login-dialog state machine, ported from
//! `src/components/ConsoleOAuthFlow.tsx` (858 lines).
//!
//! This is the **dialog state machine** half of the port: the `OAuthStatus`
//! union (`ConsoleOAuthFlow.tsx:31-66`), its initial-state rule
//! (`:82-96`), and every pure transition the Ink component performs
//! between states. The headless core — PKCE, the loopback listener, the
//! token POST, `setup-token` `expiresIn` — already lives in
//! `rust/auth.rs` and is not duplicated here; this module only models the
//! interactive wrapper around it.
//!
//! What is **not** ported, and deliberately so:
//!
//! * The Ink rendering (`OAuthStatusMessage`, `:517-857`): `Select` chrome,
//!   `TextInput`, spinner, etc. `tty.rs` has no overlay surface for this
//!   dialog, the same posture as `resume_task.rs` / `message_selector.rs`.
//! * The custom-provider wizard's **form chrome**: `custom_config`'s
//!   `TextInput` rendering (`:577-591`, masked API key, path suffix) is a
//!   full-screen form and is deferred. Its *step logic* (baseURL → apiKey
//!   → model, empty-value errors) **is** ported — [`submit_custom_config`]
//!   — because it is a pure transition table, not rendering.
//! * `validateForceLoginOrg` (`:394-397`) is not ported: no
//!   `forceLoginOrgUUID` reader exists outside `config.rs`'s settings field
//!   list, so a forced-org login cannot be validated yet. The rest of that
//!   post-login block **is** ported, just outside this file: the token
//!   install is `auth::persist_oauth`, and the Console API-key mint
//!   (`attachCreatedApiKey`) is `auth::attach_created_api_key`, reached from
//!   `auth::manual_login_capture` and pinned by `auth.rs`'s
//!   `console_login_persists_and_reads_back_the_minted_api_key`. (An earlier
//!   revision of this header claimed a Console login "never becomes an API
//!   key on this build"; that was stale.) The `creating_api_key` render arm
//!   (`:780-790`) is still carried as a state variant only: `grep` shows this
//!   file's type declaration (`:54`) and render arm (`:780`) but **no
//!   `setOAuthStatus` ever constructs it** — nothing in this component
//!   enters it.
//! * Timers: the 1000 ms retry delay (`:145`), 3000 ms paste-prompt delay
//!   (`:357`), 2000 ms "copied" reset (`:189`), and 500 ms setup-token
//!   auto-exit (`:443`) are the *caller's* scheduling — this module exposes
//!   them as named constants so the interactive port schedules identically,
//!   pinned by test.
//!
//! Legacy quirks the port pins rather than "fixes":
//!
//! * `value.split('#')` destructure (`:316`): `ab#cd#state-9` yields
//!   code `ab`, state `cd` — the trailing segment is discarded by the
//!   destructure. [`split_pasted_code`] takes the first two `#`-segments.
//!   (`auth.rs`'s `parse_manual_oauth_code` is the *other* half of the
//!   contract — it validates the split against the generated state — and
//!   this module does not duplicate it.)
//! * In `custom_config` transitions, legacy drops `openaiCompatMode` from
//!   the state object (`:247-250`, `:256-260`); the render recovers it
//!   from component state (`oauthStatus.openaiCompatMode ??
//!   openAICompatMode`, `:581`). The port **preserves** it through steps
//!   and retries: the visible bytes are identical either way, and
//!   preservation keeps the wizard self-contained when the caller has no
//!   separate component state.
//! * The setup-token year is `365 * 24 * 60 * 60` seconds (`:361`),
//!   exposed as [`SETUP_TOKEN_EXPIRES_IN_SECS`]; `auth.rs` already
//!   requests the same value as `expires_in`.
//!
//! Landed as `pub(crate) mod console_oauth_flow` in `rust/tty.rs`, plus
//! [`ConsoleOAuthDriver`], which turns the transition table into the flow the
//! host drives in order (mount → start → waiting/paste → retry → outcome).
//! [`run_login_dialog`] is the host-side loop that owns every transition and
//! renders each screen through closures, so `/login`'s terminal I/O and its
//! host effects (the browser exchange, the custom-endpoint persist, the
//! clipboard) are the only things `commands.rs` keeps. The `commands.rs` swap
//! into `run_console_login` is the orchestrator's; until it lands, the
//! dead-code warnings on the public items below are the honest signal — the
//! same posture as `message_selector.rs`.
//!
//! Nothing in this module launches anything. Opening a browser, writing the
//! clipboard, arming a timer and handing a code to the exchange all leave the
//! driver as [`FlowCommand`]s, so every side effect is assertable at that seam
//! and a real browser can never be spawned from here.
//!
//! One seam is still missing for two of the states, and it is in `auth.rs`, not
//! here: [`ConsoleOAuthDriver::browser_opened`] (`WaitingForCode`) and
//! [`ConsoleOAuthDriver::submit_code`] (`SubmitManualCode`) need the pending
//! PKCE login *between* the two calls. `auth::interactive_login` blocks until it
//! has a code and keeps its `PendingOAuthLogin` private, so it can neither
//! report the URL nor accept a pasted code. `auth::submit_manual_authorization_code`
//! (`rust/auth.rs:1775`) is already written against exactly the missing split —
//! it takes a `&PendingOAuthLogin` and a `dyn TokenTransport` — so closing the
//! gap means exposing a "begin" half that returns
//! `(PendingOAuthLogin, authorize_url)` and a "finish" half that consumes it.
//! Until then `run_login_dialog`'s `WaitingForCode` arm is reachable only from a
//! test, which is what the scripted transport below does.
//!
//! Screen text ([`ConsoleOAuthDriver::screen`]) is ported for the waiting
//! screen including the paste fallback block (`:455-467`) and the copy hint,
//! the forced-method banner (`:77`, `:739`), `about_to_retry` (`:795`),
//! `success` (`:806`, `:469-482`) and `error` (`:827-835`).

/// The paste prompt (`ConsoleOAuthFlow.tsx:67`).
pub const PASTE_HERE_MSG: &str = "Paste code here if prompted > ";

/// `about_to_retry` → next-state delay: `setTimeout(setOAuthStatus, 1000,
/// …)` (`:145`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const ABOUT_TO_RETRY_DELAY_MS: u64 = 1000;

/// The paste affordance appears 3000 ms after the browser opens
/// (`setTimeout(setShowPastePrompt, 3000, true)`, `:357`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SHOW_PASTE_PROMPT_DELAY_MS: u64 = 3000;

/// The `(Copied!)` indicator resets 2000 ms after a copy
/// (`setTimeout(setUrlCopied, 2000, false)`, `:189`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const URL_COPIED_RESET_MS: u64 = 2000;

/// setup-token mode auto-exits 500 ms after success so the token renders
/// before the dialog closes (`setTimeout(…, 500, …)`, `:443`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SETUP_TOKEN_AUTO_EXIT_MS: u64 = 500;

/// The setup-token lifetime in seconds: `365 * 24 * 60 * 60` (`:361`).
/// `auth.rs` already requests this as the token POST's `expires_in`.
pub const SETUP_TOKEN_EXPIRES_IN_SECS: u64 = 365 * 24 * 60 * 60;

/// The invalid-paste error (`:320`).
pub const INVALID_PASTE_MESSAGE: &str = "Invalid code. Please make sure the full code was copied";

/// The friendly token-exchange failure (`:372`): every exchange error
/// whose message contains `Token exchange failed` renders as this,
/// anything else renders its own message.
pub const TOKEN_EXCHANGE_FAILED_MESSAGE: &str =
    "Failed to exchange authorization code for access token. Please try again.";

/// The paste fallback block's first line (`:455-463`): shown above the
/// waiting screen once the paste prompt is up, so a user whose browser never
/// opened can still reach the URL. Legacy appends the copy hint to this same
/// row (`:460-462`), hence the trailing space.
pub const PASTE_FALLBACK_MSG: &str = "Browser didn't open? Use the url below to sign in ";

/// The copy affordance on the fallback row: `KeyboardShortcutHint
/// shortcut="c" action="copy" parens` (`:461`) renders `(c to copy)`.
pub const COPY_HINT: &str = "(c to copy)";

/// The copied confirmation that replaces [`COPY_HINT`] after `c` (`:460`),
/// until [`URL_COPIED_RESET_MS`] elapses.
pub const URL_COPIED_MSG: &str = "(Copied!)";

/// The waiting screen before the paste prompt appears (`:747`). The spinner
/// glyph that precedes it in legacy is the host's animation, not text.
pub const OPENING_BROWSER_MSG: &str = "Opening browser to sign in…";

/// The `about_to_retry` screen (`:795`).
pub const RETRYING_MSG: &str = "Retrying…";

/// The login-success screen (`:806`).
pub const LOGIN_SUCCESS_MSG: &str = "Login successful. Press Enter to continue…";

/// The error screen's first line prefix (`:827`).
pub const ERROR_PREFIX: &str = "OAuth error: ";

/// The error screen's retry hint, shown only when `toRetry` is set (`:835`).
pub const RETRY_HINT_MSG: &str = "Press Enter to retry.";

/// setup-token success block (`:469-471`).
pub const SETUP_TOKEN_SUCCESS_MSG: &str = "✓ Long-lived authentication token created successfully!";

/// setup-token success block (`:473`).
pub const SETUP_TOKEN_LABEL: &str = "Your OAuth token (valid for 1 year):";

/// setup-token success block (`:475-478`: JSX joins the wrapped source lines
/// with a single space, so this is one rendered line).
pub const SETUP_TOKEN_STORE_MSG: &str =
    "Store this token securely. You won't be able to see it again.";

/// setup-token success block (`:479-482`, same JSX line join).
pub const SETUP_TOKEN_EXPORT_MSG: &str =
    "Use this token by setting: export CLAUDE_CODE_OAUTH_TOKEN=<token>";

/// The flow mode prop (`:26`): `'login' | 'setup-token'`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowMode {
    Login,
    SetupToken,
}

/// The forced login method from settings (`:75`, `forceLoginMethod` prop
/// or `settings.forceLoginMethod`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForceLoginMethod {
    ClaudeAi,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Console,
}

/// The compatible-provider family (`:29`): `'anthropic' | 'openai' |
/// 'gemini'`. (The card also rejects `anthropic` ↔ `openai` modes — the
/// *routing* is `custom_api_storage`'s, not this module's.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompatibleApiProvider {
    Anthropic,
    OpenAI,
    Gemini,
}

/// The OpenAI routing mode (`:30`): `'chat_completions' | 'responses'`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenAICompatMode {
    ChatCompletions,
    Responses,
}

/// The custom-config wizard step (`:41`): `'baseURL' | 'apiKey' | 'model'`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CustomConfigStep {
    BaseUrl,
    ApiKey,
    Model,
}

/// The three login-method options of the `idle` screen (`:612-639`):
/// `'claudeai' | 'console' | 'platform'`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginMethodSelect {
    ClaudeAi,
    Console,
    Platform,
}

/// The dialog state (`ConsoleOAuthFlow.tsx:31-66`). Variants and field
/// names mirror the TS union one-to-one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthStatus {
    /// Initial state, waiting to select login method (`:32-33`).
    Idle,
    /// Select compatible API protocol/provider (`:35-36`).
    ProviderSelect,
    /// Collect custom compatible API endpoint config (`:38-42`).
    CustomConfig {
        provider: CompatibleApiProvider,
        openai_compat_mode: Option<OpenAICompatMode>,
        step: CustomConfigStep,
    },
    /// Show platform setup info (Bedrock/Vertex/Foundry) (`:44-45`).
    PlatformSetup,
    /// Flow started, waiting for browser to open (`:47-48`).
    ReadyToStart,
    /// Browser opened, waiting for user to login (`:50-52`).
    WaitingForLogin { url: String },
    /// Got access token, creating API key (`:54-55`). Render arm only —
    /// see the module header.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    CreatingApiKey,
    /// Brief pause before the retry target renders (`:57-58`).
    AboutToRetry { next: Box<OAuthStatus> },
    /// Login finished (`:60-61`). `token` is set only for setup-token
    /// mode, where the access token itself is the deliverable.
    Success { token: Option<String> },
    /// Failure (`:63-65`); Enter retries when `retry` is `Some`.
    Error {
        message: String,
        retry: Option<Box<OAuthStatus>>,
    },
}

/// The custom-config draft: the three wizard answers, living in legacy
/// component state (`customBaseURL`/`customApiKey`/`customModel`,
/// `:104-106`). [`submit_custom_config`] writes each answer in as its
/// step is submitted, trims on write (legacy trims at `:241, 264, 286`),
/// and the wizard is complete when the model step is accepted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CustomConfigDraft {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

/// The initial state (`:82-96`): setup-token mode and a forced login
/// method both skip straight to `ready_to_start`; the unforced login
/// flow starts at `provider_select`. (The `idle` login-method screen is
/// reached only by selecting from `provider_select`'s sibling path —
/// see [`select_login_method`].)
pub fn initial_status(mode: FlowMode, force: Option<ForceLoginMethod>) -> OAuthStatus {
    match mode {
        FlowMode::SetupToken => OAuthStatus::ReadyToStart,
        FlowMode::Login => match force {
            Some(ForceLoginMethod::ClaudeAi) | Some(ForceLoginMethod::Console) => {
                OAuthStatus::ReadyToStart
            }
            None => OAuthStatus::ProviderSelect,
        },
    }
}

/// The forced-method banner (`:77`): shown on the waiting screen while a
/// `forceLoginMethod` is set.
pub fn forced_login_message(force: Option<ForceLoginMethod>) -> Option<&'static str> {
    match force {
        Some(ForceLoginMethod::ClaudeAi) => {
            Some("Login method pre-selected: Subscription Plan (Claude Pro/Max)")
        }
        Some(ForceLoginMethod::Console) => {
            Some("Login method pre-selected: API Usage Billing (Anthropic Console)")
        }
        None => None,
    }
}

/// A login-method selection on the `idle` screen (`:642-659`):
/// `platform` goes to `platform_setup`; `claudeai`/`console` go to
/// `ready_to_start` and set `loginWithClaudeAi`. Returns the next status
/// and the flag's new value. Only meaningful from [`OAuthStatus::Idle`];
/// from any other state the status is returned unchanged and the flag is
/// `false` (legacy's `onChange` lives inside the `idle` render arm, so it
/// cannot fire elsewhere).
pub fn select_login_method(status: &OAuthStatus, method: LoginMethodSelect) -> (OAuthStatus, bool) {
    if *status != OAuthStatus::Idle {
        return (status.clone(), false);
    }
    match method {
        LoginMethodSelect::Platform => (OAuthStatus::PlatformSetup, false),
        LoginMethodSelect::ClaudeAi => (OAuthStatus::ReadyToStart, true),
        LoginMethodSelect::Console => (OAuthStatus::ReadyToStart, false),
    }
}

/// Enter on the platform-setup screen returns to the login options
/// (`:162-169`).
pub fn platform_setup_confirm() -> OAuthStatus {
    OAuthStatus::Idle
}

/// The provider-select `Select` values (`:549-560`): `'anthropic'`,
/// `'openai:chat_completions'`, `'openai:responses'`, `'gemini'`.
/// Maps a value to its provider + compat mode.
pub fn provider_select_choice(value: &str) -> (CompatibleApiProvider, Option<OpenAICompatMode>) {
    match value {
        "anthropic" => (CompatibleApiProvider::Anthropic, None),
        "openai:responses" => (
            CompatibleApiProvider::OpenAI,
            Some(OpenAICompatMode::Responses),
        ),
        "gemini" => (CompatibleApiProvider::Gemini, None),
        // Legacy's `onChange` is an if-chain whose final arm
        // (`startCompatibleApiConfig('openai', 'chat_completions')`,
        // `:574`) catches `'openai:chat_completions'` and any other
        // unknown value alike.
        _ => (
            CompatibleApiProvider::OpenAI,
            Some(OpenAICompatMode::ChatCompletions),
        ),
    }
}

/// A provider-select choice starts the custom-config wizard at the
/// `baseURL` step (`startCompatibleApiConfig`, `:120-131`).
pub fn provider_select_next(value: &str) -> OAuthStatus {
    let (provider, openai_compat_mode) = provider_select_choice(value);
    OAuthStatus::CustomConfig {
        provider,
        openai_compat_mode,
        step: CustomConfigStep::BaseUrl,
    }
}

/// The required-value error for `handleSubmitCustomConfig`
/// (`:244, 268, 290`), byte-for-byte.
pub fn empty_custom_value_message(step: CustomConfigStep) -> &'static str {
    match step {
        CustomConfigStep::BaseUrl => "兼容地址不能为空",
        CustomConfigStep::ApiKey => "API Key 不能为空",
        CustomConfigStep::Model => "模型不能为空",
    }
}

/// Submit one wizard field (`handleSubmitCustomConfig`, `:236-312`).
/// The value is trimmed; an empty value yields an [`OAuthStatus::Error`]
/// whose `retry` is the same wizard state (compat mode preserved — see
/// the module header's quirk note). A non-empty value advances
/// baseURL → apiKey → model, and submitting the model step returns
/// [`OAuthStatus::Success`] (legacy persists the endpoint then renders
/// success; the persist side-effect is the caller's). From any state
/// other than `custom_config` the status is returned unchanged
/// (legacy's own guard, `:237-239`).
pub fn submit_custom_config(
    status: &OAuthStatus,
    draft: &mut CustomConfigDraft,
    value: &str,
) -> OAuthStatus {
    let (provider, openai_compat_mode, step) = match status {
        OAuthStatus::CustomConfig {
            provider,
            openai_compat_mode,
            step,
        } => (*provider, *openai_compat_mode, *step),
        other => return other.clone(),
    };
    let next_value = value.trim();
    let same_step = OAuthStatus::CustomConfig {
        provider,
        openai_compat_mode,
        step,
    };
    if next_value.is_empty() {
        return OAuthStatus::Error {
            message: empty_custom_value_message(step).to_owned(),
            retry: Some(Box::new(same_step)),
        };
    }
    match step {
        CustomConfigStep::BaseUrl => {
            draft.base_url = next_value.to_owned();
            OAuthStatus::CustomConfig {
                provider,
                openai_compat_mode,
                step: CustomConfigStep::ApiKey,
            }
        }
        CustomConfigStep::ApiKey => {
            draft.api_key = next_value.to_owned();
            OAuthStatus::CustomConfig {
                provider,
                openai_compat_mode,
                step: CustomConfigStep::Model,
            }
        }
        CustomConfigStep::Model => {
            draft.model = next_value.to_owned();
            OAuthStatus::Success { token: None }
        }
    }
}

/// The pasted-code split (`handleSubmitCode`, `:315-327`): the first two
/// `#`-segments of `value.split('#')`. Returns `Some((code, state))` only
/// when both are non-empty — the `(ab#cd#state-9) → (ab, cd)` quirk is
/// pinned by test. Validating `state` against the generated one is
/// `auth.rs::parse_manual_oauth_code`'s job, not this one's.
pub fn split_pasted_code(value: &str) -> Option<(&str, &str)> {
    let mut segments = value.split('#');
    match (segments.next(), segments.next()) {
        (Some(code), Some(state)) if !code.is_empty() && !state.is_empty() => Some((code, state)),
        _ => None,
    }
}

/// Submit a pasted code on the waiting screen (`:313-346`). An unsplittable
/// value yields an [`OAuthStatus::Error`] retrying the same waiting
/// state (`:317-327`). A splittable value is *accepted*: legacy calls
/// `oauthService.handleManualAuthCodeInput` and stays in
/// `waiting_for_login` (the service drives the exchange from there), so
/// this returns the state unchanged. From any other state it is a no-op.
pub fn submit_pasted_code(status: &OAuthStatus, value: &str) -> OAuthStatus {
    let url = match status {
        OAuthStatus::WaitingForLogin { url } => url.clone(),
        other => return other.clone(),
    };
    if split_pasted_code(value).is_none() {
        return OAuthStatus::Error {
            message: INVALID_PASTE_MESSAGE.to_owned(),
            retry: Some(Box::new(OAuthStatus::WaitingForLogin { url })),
        };
    }
    status.clone()
}

/// The `c` key copies the login URL when the paste prompt is shown and
/// the indicator is not already lit (`:184-193`).
pub fn is_url_copy_key(
    value: &str,
    status: &OAuthStatus,
    show_paste_prompt: bool,
    url_copied: bool,
) -> bool {
    value == "c"
        && matches!(status, OAuthStatus::WaitingForLogin { .. })
        && show_paste_prompt
        && !url_copied
}

/// Enter on an error screen retries (`:172-183`): the pasted code is
/// cleared (the caller's input state) and the dialog enters
/// `about_to_retry` around the error's `toRetry` target. An error with
/// no retry target, and any non-error state, is returned unchanged.
pub fn confirm_error_retry(status: &OAuthStatus) -> OAuthStatus {
    match status {
        OAuthStatus::Error {
            retry: Some(next), ..
        } => OAuthStatus::AboutToRetry { next: next.clone() },
        other => other.clone(),
    }
}

/// After [`ABOUT_TO_RETRY_DELAY_MS`], `about_to_retry` becomes its
/// `next` state (`:144-148`).
pub fn about_to_retry_next(status: &OAuthStatus) -> Option<OAuthStatus> {
    match status {
        OAuthStatus::AboutToRetry { next } => Some((**next).clone()),
        _ => None,
    }
}

/// The browser opened: the service callback moves the dialog to
/// `waiting_for_login` with the URL, and the paste prompt follows after
/// [`SHOW_PASTE_PROMPT_DELAY_MS`] (`:352-357`).
pub fn browser_opened(url: &str) -> OAuthStatus {
    OAuthStatus::WaitingForLogin {
        url: url.to_owned(),
    }
}

/// The token-exchange failure message (`:364-372`): messages containing
/// `Token exchange failed` render the friendly copy; everything else
/// renders verbatim. (The SSL hint (`getSSLErrorHint`) precedes both in
/// legacy and stays the caller's — it consults the error object.)
pub fn token_exchange_error_message(error_message: &str) -> String {
    if error_message.contains("Token exchange failed") {
        TOKEN_EXCHANGE_FAILED_MESSAGE.to_owned()
    } else {
        error_message.to_owned()
    }
}

/// A failed OAuth attempt (`:373-378`, `:412-414`): the error retries at
/// `ready_to_start` in setup-token mode, at `idle` otherwise.
pub fn oauth_failed(mode: FlowMode, message: String) -> OAuthStatus {
    let retry = match mode {
        FlowMode::SetupToken => OAuthStatus::ReadyToStart,
        FlowMode::Login => OAuthStatus::Idle,
    };
    OAuthStatus::Error {
        message,
        retry: Some(Box::new(retry)),
    }
}

/// A finished OAuth attempt (`:385-404`): setup-token mode carries the
/// access token (it *is* the deliverable, and the dialog auto-exits
/// after [`SETUP_TOKEN_AUTO_EXIT_MS`]); login mode carries none — the
/// tokens were installed by the caller.
pub fn oauth_succeeded(mode: FlowMode, access_token: Option<String>) -> OAuthStatus {
    match mode {
        FlowMode::SetupToken => OAuthStatus::Success {
            token: access_token,
        },
        FlowMode::Login => OAuthStatus::Success { token: None },
    }
}

/// Enter continues on the success screen, except in setup-token mode
/// where the dialog auto-exits (`:151-159` vs `:433-446`).
pub fn success_requires_enter(mode: FlowMode) -> bool {
    matches!(mode, FlowMode::Login)
}

/// The paste-input width (`:118`): `columns - PASTE_HERE_MSG.length - 1`,
/// floored at zero for narrow terminals.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn text_input_columns(terminal_columns: usize) -> usize {
    terminal_columns
        .saturating_sub(PASTE_HERE_MSG.len())
        .saturating_sub(1)
}

/// The baseURL step reserves 12 more columns for the path suffix
/// (`Math.max(20, textInputColumns - 12)`, `:590`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn base_url_input_columns(terminal_columns: usize) -> usize {
    text_input_columns(terminal_columns)
        .saturating_sub(12)
        .max(20)
}

/// The `startOAuthFlow` options the host needs in order to start the
/// headless browser login in `auth.rs` (`:358-363`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserLoginRequest {
    /// `loginWithClaudeAi` (`:359`): `mode === 'setup-token' || force ===
    /// 'claudeai'` (`:108-111`), or the `idle` screen's last selection.
    pub login_with_claude_ai: bool,
    /// `inferenceOnly: mode === 'setup-token'` (`:360`).
    pub inference_only: bool,
    /// `expiresIn: mode === 'setup-token' ? 365*24*60*60 : undefined`
    /// (`:361`), i.e. [`SETUP_TOKEN_EXPIRES_IN_SECS`] or `None`.
    pub expires_in_secs: Option<u64>,
}

/// One side effect the host must perform for the dialog to progress.
///
/// The driver is deliberately inert: it never opens a browser, never writes
/// to the clipboard, never arms a timer and never posts a token. Everything
/// that leaves the state machine is a command, so a test can assert exactly
/// what *would* be launched or sent without a real browser, clipboard or
/// network. (A past verification in this repository opened five real browser
/// pages; [`FlowCommand::OpenUrl`] exists so this module cannot do that — the
/// URL is reported as data, and only `auth.rs`, driven by the host, may spawn
/// anything.)
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowCommand {
    /// Start the browser login (`:352`). The host hands this to `auth.rs`;
    /// nothing is launched here.
    StartBrowserLogin(BrowserLoginRequest),
    /// The authorize URL the dialog is asking the user to visit (`:353-356`).
    /// Emitted by [`ConsoleOAuthDriver::browser_opened`] so the host can show
    /// it, hand it to a browser itself, or ignore it.
    OpenUrl(String),
    /// `c` on the waiting screen with the fallback block visible: copy the
    /// URL (`:186-190`).
    CopyUrl(String),
    /// A well-formed `code#state` paste (`:331-334`): hand it to the exchange
    /// service.
    SubmitManualCode { code: String, state: String },
    /// Arm the paste-prompt timer ([`SHOW_PASTE_PROMPT_DELAY_MS`], `:357`).
    ArmPastePrompt,
    /// Arm the `about_to_retry` timer ([`ABOUT_TO_RETRY_DELAY_MS`], `:145`).
    ArmRetry,
    /// Arm the `(Copied!)` reset timer ([`URL_COPIED_RESET_MS`], `:189`).
    ArmUrlCopiedReset,
    /// Arm the setup-token auto-exit timer ([`SETUP_TOKEN_AUTO_EXIT_MS`],
    /// `:443`).
    ArmAutoExit,
    /// Legacy `onDone()` (`:155`, `:442`): the host closes the dialog.
    Done,
}

/// The login-success lines (`:806`): an optional `Logged in as <email>` line
/// (legacy `getOauthAccountInfo()?.emailAddress`), then the continue prompt.
pub fn login_success_lines(email: Option<&str>) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(email) = email {
        lines.push(format!("Logged in as {email}"));
    }
    lines.push(LOGIN_SUCCESS_MSG.to_owned());
    lines
}

/// The paste fallback block (`:455-467`): the two lines the dialog shows
/// above the waiting screen once the paste prompt is up, so a user whose
/// browser did not open can still reach the URL. The copy hint flips to
/// [`URL_COPIED_MSG`] for [`URL_COPIED_RESET_MS`] after `c`.
pub fn paste_fallback_lines(url: &str, url_copied: bool) -> Vec<String> {
    vec![
        format!(
            "{PASTE_FALLBACK_MSG}{}",
            if url_copied {
                URL_COPIED_MSG
            } else {
                COPY_HINT
            }
        ),
        url.to_owned(),
    ]
}

/// The interactive Console-account OAuth dialog, driven by the host in legacy
/// order.
///
/// Host sequence, one pass per dialog:
///
/// 1. [`ConsoleOAuthDriver::new`] mounts the dialog (`:82-111`).
/// 2. `idle`/`provider_select`/`custom_config`/`platform_setup` screens are
///    the host's own chrome; it calls [`ConsoleOAuthDriver::select_method`],
///    [`provider_select_next`] or [`submit_custom_config`] for them.
/// 3. [`ConsoleOAuthDriver::start`] asks for the browser login exactly once
///    (`:423-431`) and returns [`FlowCommand::StartBrowserLogin`].
/// 4. When the service yields a URL, [`ConsoleOAuthDriver::browser_opened`]
///    moves to the waiting screen and returns [`FlowCommand::OpenUrl`] +
///    [`FlowCommand::ArmPastePrompt`]; after [`SHOW_PASTE_PROMPT_DELAY_MS`]
///    the host calls [`ConsoleOAuthDriver::paste_prompt_due`].
/// 5. Pasted input goes through [`ConsoleOAuthDriver::submit_code`]
///    ([`FlowCommand::SubmitManualCode`] on success, the error screen on a
///    malformed paste); the `c` key goes through
///    [`ConsoleOAuthDriver::on_input`] ([`FlowCommand::CopyUrl`]).
/// 6. Terminal outcomes: [`ConsoleOAuthDriver::succeeded`] /
///    [`ConsoleOAuthDriver::failed`]. [`ConsoleOAuthDriver::confirm`] (Enter)
///    then either finishes ([`FlowCommand::Done`]) or starts the retry
///    ([`FlowCommand::ArmRetry`] then [`ConsoleOAuthDriver::retry_timer`]).
/// 7. [`ConsoleOAuthDriver::screen`] renders the current state's lines.
#[derive(Clone, Debug)]
pub struct ConsoleOAuthDriver {
    mode: FlowMode,
    force: Option<ForceLoginMethod>,
    status: OAuthStatus,
    /// `pendingOAuthStartRef` (`:422`): at most one start request per
    /// `ready_to_start` visit.
    start_pending: bool,
    /// `loginWithClaudeAi` (`:108-111`, `:652-658`).
    login_with_claude_ai: bool,
    /// `showPastePrompt` (`:115`): never reset once set, matching legacy.
    show_paste_prompt: bool,
    /// `urlCopied` (`:116`).
    url_copied: bool,
    /// `getOauthAccountInfo()?.emailAddress` for the success screen (`:806`).
    account_email: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ConsoleOAuthDriver {
    /// Mount the dialog (`:82-111`): initial status, the
    /// `loginWithClaudeAi` default, and the two render flags at their mount
    /// values (`false`/`false`).
    pub fn new(mode: FlowMode, force: Option<ForceLoginMethod>) -> Self {
        Self {
            mode,
            force,
            status: initial_status(mode, force),
            start_pending: false,
            login_with_claude_ai: mode == FlowMode::SetupToken
                || force == Some(ForceLoginMethod::ClaudeAi),
            show_paste_prompt: false,
            url_copied: false,
            account_email: None,
        }
    }

    pub fn mode(&self) -> FlowMode {
        self.mode
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn force(&self) -> Option<ForceLoginMethod> {
        self.force
    }

    pub fn status(&self) -> &OAuthStatus {
        &self.status
    }

    pub fn login_with_claude_ai(&self) -> bool {
        self.login_with_claude_ai
    }

    pub fn show_paste_prompt(&self) -> bool {
        self.show_paste_prompt
    }

    pub fn url_copied(&self) -> bool {
        self.url_copied
    }

    /// The forced-method banner for the waiting screen (`:77`, `:739`).
    pub fn banner(&self) -> Option<&'static str> {
        forced_login_message(self.force)
    }

    /// The address the success screen greets (`:806`); the host sets it from
    /// its account info, this module never reads config.
    pub fn set_account_email(&mut self, email: Option<String>) {
        self.account_email = email;
    }

    /// A login-method choice on the `idle` screen (`:642-659`). Like legacy's
    /// `onChange` it only fires from `idle`; `platform` opens the platform
    /// screen without touching `loginWithClaudeAi`.
    pub fn select_method(&mut self, method: LoginMethodSelect) {
        let (next, claude_ai) = select_login_method(&self.status, method);
        if next == self.status {
            return;
        }
        self.status = next;
        match method {
            LoginMethodSelect::Platform => {}
            LoginMethodSelect::ClaudeAi | LoginMethodSelect::Console => {
                self.login_with_claude_ai = claude_ai;
            }
        }
    }

    /// A provider-select choice (`:547-575`): the host's `Select` chrome feeds
    /// the value here instead of calling [`provider_select_next`] itself, so
    /// the driver stays the single owner of `status`.
    pub fn provider_selected(&mut self, value: &str) {
        self.status = provider_select_next(value);
    }

    /// One custom-config field submit (`:236-312`): `draft` is the host's form
    /// state. Returns the same error message `submit_custom_config` produces
    /// so the host can print it without re-inspecting the status.
    pub fn submit_custom(&mut self, draft: &mut CustomConfigDraft, value: &str) -> Option<String> {
        self.status = submit_custom_config(&self.status, draft, value);
        match &self.status {
            OAuthStatus::Error { message, .. } => Some(message.clone()),
            _ => None,
        }
    }

    /// The `ready_to_start` effect (`:423-431`): ask the host to start the
    /// browser login, exactly once per visit to `ready_to_start`. Legacy
    /// clears `pendingOAuthStartRef` in the same tick; the port clears it on
    /// the service callback instead ([`Self::browser_opened`],
    /// [`Self::failed`], [`Self::succeeded`]), which cannot change what the
    /// user sees but does make a duplicate start impossible.
    pub fn start(&mut self) -> Vec<FlowCommand> {
        if self.status != OAuthStatus::ReadyToStart || self.start_pending {
            return Vec::new();
        }
        self.start_pending = true;
        vec![FlowCommand::StartBrowserLogin(BrowserLoginRequest {
            login_with_claude_ai: self.login_with_claude_ai,
            inference_only: self.mode == FlowMode::SetupToken,
            expires_in_secs: (self.mode == FlowMode::SetupToken)
                .then_some(SETUP_TOKEN_EXPIRES_IN_SECS),
        })]
    }

    /// The service callback (`:352-357`): the browser has the URL. Emits what
    /// the host *would* open plus the paste-prompt timer. Neither
    /// `showPastePrompt` nor `urlCopied` is reset: legacy leaves both at
    /// their component-state values across a retry.
    pub fn browser_opened(&mut self, url: &str) -> Vec<FlowCommand> {
        self.start_pending = false;
        self.status = browser_opened(url);
        vec![
            FlowCommand::OpenUrl(url.to_owned()),
            FlowCommand::ArmPastePrompt,
        ]
    }

    /// The paste prompt becomes visible ([`SHOW_PASTE_PROMPT_DELAY_MS`],
    /// `:357`).
    pub fn paste_prompt_due(&mut self) {
        self.show_paste_prompt = true;
    }

    /// The `(Copied!)` indicator expires ([`URL_COPIED_RESET_MS`], `:189`).
    pub fn url_copied_reset(&mut self) {
        self.url_copied = false;
    }

    /// Paste-buffer changes: `c` on the waiting screen copies the URL
    /// (`:184-193`). The host clears its input buffer when
    /// [`FlowCommand::CopyUrl`] comes back (legacy `setPastedCode('')`,
    /// `:191`).
    pub fn on_input(&mut self, input: &str) -> Vec<FlowCommand> {
        if !is_url_copy_key(input, &self.status, self.show_paste_prompt, self.url_copied) {
            return Vec::new();
        }
        let OAuthStatus::WaitingForLogin { url } = &self.status else {
            return Vec::new();
        };
        let url = url.clone();
        self.url_copied = true;
        vec![FlowCommand::CopyUrl(url), FlowCommand::ArmUrlCopiedReset]
    }

    /// Enter on the paste field (`:313-346`): a malformed value moves to the
    /// error screen retrying the same waiting state, a well-formed one is
    /// handed to the exchange service and the dialog does not move.
    pub fn submit_code(&mut self, value: &str) -> Vec<FlowCommand> {
        if !matches!(self.status, OAuthStatus::WaitingForLogin { .. }) {
            return Vec::new();
        }
        match split_pasted_code(value) {
            Some((code, state)) => vec![FlowCommand::SubmitManualCode {
                code: code.to_owned(),
                state: state.to_owned(),
            }],
            None => {
                self.status = submit_pasted_code(&self.status, value);
                Vec::new()
            }
        }
    }

    /// Enter: continue on `success` (`:151-159`), leave `platform_setup`
    /// (`:162-169`), retry on `error` (`:172-183`). Everything else ignores
    /// Enter.
    pub fn confirm(&mut self) -> Vec<FlowCommand> {
        if matches!(self.status, OAuthStatus::Success { .. }) {
            // setup-token mode never waits for Enter; it auto-exits (`:433`).
            return if self.mode == FlowMode::SetupToken {
                Vec::new()
            } else {
                vec![FlowCommand::Done]
            };
        }
        if self.status == OAuthStatus::PlatformSetup {
            self.status = platform_setup_confirm();
            return Vec::new();
        }
        if matches!(self.status, OAuthStatus::Error { retry: Some(_), .. }) {
            self.status = confirm_error_retry(&self.status);
            return vec![FlowCommand::ArmRetry];
        }
        Vec::new()
    }

    /// The retry delay elapsed ([`ABOUT_TO_RETRY_DELAY_MS`], `:144-148`).
    pub fn retry_timer(&mut self) {
        if let Some(next) = about_to_retry_next(&self.status) {
            self.status = next;
        }
    }

    /// A failed attempt (`:364-384`, `:406-420`). The host maps a
    /// `Token exchange failed` error through [`token_exchange_error_message`]
    /// first, and layers any SSL hint above it.
    pub fn failed(&mut self, message: String) {
        self.start_pending = false;
        self.status = oauth_failed(self.mode, message);
    }

    /// A finished attempt (`:385-404`): setup-token mode carries the token
    /// and arms the auto-exit, login mode carries none.
    pub fn succeeded(&mut self, access_token: Option<String>) -> Vec<FlowCommand> {
        self.start_pending = false;
        self.status = oauth_succeeded(self.mode, access_token);
        match (&self.status, self.mode) {
            (OAuthStatus::Success { token: Some(_) }, FlowMode::SetupToken) => {
                vec![FlowCommand::ArmAutoExit]
            }
            _ => Vec::new(),
        }
    }

    /// The setup-token auto-exit delay elapsed ([`SETUP_TOKEN_AUTO_EXIT_MS`],
    /// `:433-446`).
    pub fn auto_exit_timer(&mut self) -> Vec<FlowCommand> {
        match (&self.status, self.mode) {
            (OAuthStatus::Success { token: Some(_) }, FlowMode::SetupToken) => {
                vec![FlowCommand::Done]
            }
            _ => Vec::new(),
        }
    }

    /// The dialog's visible lines, in render order, for the current state.
    /// `input` is the host's paste buffer (legacy `pastedCode`), masked with
    /// `*` on the waiting screen (`:755`).
    ///
    /// States this module does not render — `idle`, `provider_select`,
    /// `custom_config`, `platform_setup`, `ready_to_start`, `creating_api_key`
    /// — return no lines: their `Select`/form/spinner chrome belongs to the
    /// host (see the module header), and legacy's `ready_to_start` arm falls
    /// through to `return null` (`:852-855`).
    pub fn screen(&self, input: &str) -> Vec<String> {
        match &self.status {
            OAuthStatus::WaitingForLogin { url } => {
                let mut lines = Vec::new();
                if self.show_paste_prompt {
                    // `:455-467` renders above the status message: fallback
                    // block, then banner, then the paste field.
                    lines.extend(paste_fallback_lines(url, self.url_copied));
                    if let Some(banner) = self.banner() {
                        lines.push(banner.to_owned());
                    }
                    lines.push(format!(
                        "{PASTE_HERE_MSG}{}",
                        "*".repeat(input.chars().count())
                    ));
                } else {
                    if let Some(banner) = self.banner() {
                        lines.push(banner.to_owned());
                    }
                    lines.push(OPENING_BROWSER_MSG.to_owned());
                }
                lines
            }
            OAuthStatus::Success { token } => match (self.mode, token) {
                (FlowMode::SetupToken, Some(token)) => vec![
                    SETUP_TOKEN_SUCCESS_MSG.to_owned(),
                    SETUP_TOKEN_LABEL.to_owned(),
                    token.clone(),
                    SETUP_TOKEN_STORE_MSG.to_owned(),
                    SETUP_TOKEN_EXPORT_MSG.to_owned(),
                ],
                _ => login_success_lines(self.account_email.as_deref()),
            },
            OAuthStatus::Error { message, retry } => {
                let mut lines = vec![format!("{ERROR_PREFIX}{message}")];
                if retry.is_some() {
                    lines.push(RETRY_HINT_MSG.to_owned());
                }
                lines
            }
            OAuthStatus::AboutToRetry { .. } => vec![RETRYING_MSG.to_owned()],
            _ => Vec::new(),
        }
    }
}

/// `/login`'s opening line, before the dialog's first screen.
pub const LOGIN_INTRO_MSG: &str = "Claude Code can be used with your Claude subscription or billed based on API usage through your Console account.";

/// The outcome `/login` reports when stdin closes mid-dialog.
pub const LOGIN_INTERRUPTED_MSG: &str = "Login interrupted";

/// The outcome `/login` reports after a finished login.
pub const LOGIN_FINISHED_MSG: &str = "Login successful";

/// The outcome `/login` reports when the dialog parked before an outcome
/// (legacy's `waiting_for_login`/`creating_api_key` screens have no terminal
/// state of their own).
pub const LOGIN_STARTED_MSG: &str = "Login started";

/// The prefix of `/login`'s failure outcome.
pub const LOGIN_FAILED_PREFIX: &str = "Login failed: ";

const IDLE_MENU: [&str; 4] = [
    "Select login method:",
    "1. Subscription Plan (Claude Pro/Max)",
    "2. API Usage Billing (Anthropic Console)",
    "3. Platform setup (Bedrock/Vertex/Foundry)",
];
const IDLE_MENU_PROMPT: &str = "Select [1-3]: ";

const PROVIDER_MENU: [&str; 5] = [
    "Select a compatible API protocol:",
    "1. anthropic",
    "2. openai:chat_completions",
    "3. openai:responses",
    "4. gemini",
];
const PROVIDER_MENU_PROMPT: &str = "Select [1-4]: ";

const CUSTOM_BASE_URL_PROMPT: &str = "Enter the compatible base URL: ";
const CUSTOM_API_KEY_PROMPT: &str = "Input API Key: ";
const CUSTOM_MODEL_PROMPT: &str = "Enter the default model name: ";
const CUSTOM_PROVIDER_SAVED_MSG: &str = "Custom API provider saved.";

const PLATFORM_SETUP_NOTICE: &str = "Platform setup is not available in this headless CLI driver.";
const PLATFORM_SETUP_PROMPT: &str = "Press Enter to return: ";

const READY_PROMPT: &str = "Press Enter to open the browser and start OAuth: ";
const OPENING_BROWSER_NOTICE: &str = "Opening the OAuth authorize URL in your browser...";

/// What the host's browser-login effect ([`FlowCommand::StartBrowserLogin`])
/// reports back to the dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserLoginOutcome {
    /// The exchange finished and the host installed the tokens through
    /// `auth.rs`. Only setup-token mode keeps the token (`:385-404`).
    Succeeded { access_token: Option<String> },
    /// The attempt failed; the message is classified by
    /// [`token_exchange_error_message`] before the error screen renders it, so
    /// a host may pass the raw exchange error.
    Failed { message: String },
    /// The browser is open (or the host deliberately withheld it) and the user
    /// may paste a code: the dialog takes over the waiting screen.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    WaitingForCode { url: String },
}

/// What the host's pasted-code exchange ([`FlowCommand::SubmitManualCode`])
/// reports back (`:331-346`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ManualCodeOutcome {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Succeeded {
        access_token: Option<String>,
    },
    Failed {
        message: String,
    },
}

/// The production mapping from `auth::interactive_login`'s result to the
/// dialog's [`BrowserLoginOutcome`].
///
/// `/login` is the login flow, never `setup-token`: `auth::interactive_login`
/// installs the tokens itself (`persist_oauth` plus the Console API-key mint,
/// legacy `installOAuthTokens`, `:393`), so the dialog's success carries no
/// token — `oauth_succeeded(FlowMode::Login, _)` discards it anyway
/// (`:385-404`). A failure keeps the **whole** anyhow chain with `{:#}`,
/// because legacy's error screen renders `(err as Error).message` (`:408-411`)
/// and the chain is what carries legacy's own sentence past the
/// `"OAuth authorization-code exchange failed"` context
/// (`auth::manual_login_capture`) — flattening to `{}` would drop the
/// server's `error_description` that the retry sentence is keyed on.
///
/// This exists so the mount in `commands.rs` is one line and the mapping
/// itself is testable: [`ConsoleOAuthDriver::failed`] then classifies the text
/// through [`token_exchange_error_message`], so the classification stays in the
/// driver rather than in the host.
pub fn interactive_login_outcome(result: anyhow::Result<()>) -> BrowserLoginOutcome {
    match result {
        Ok(()) => BrowserLoginOutcome::Succeeded { access_token: None },
        Err(error) => BrowserLoginOutcome::Failed {
            message: format!("{error:#}"),
        },
    }
}

/// Every side effect the dialog needs, as host closures.
///
/// [`run_login_dialog`] turns each [`FlowCommand`] into one of these calls.
/// Nothing here prints to a global, reads the process stdin, opens a browser or
/// writes the clipboard, so a test can script the whole dialog.
pub struct LoginDialogHost<'a> {
    /// One prompt. Like today's `run_console_login`, the host prints the prompt
    /// itself; `Ok(None)` is EOF and interrupts the dialog.
    pub read_line: &'a mut dyn FnMut(&str) -> Result<Option<String>, String>,
    /// One rendered line, without its trailing newline.
    pub print_line: &'a mut dyn FnMut(&str),
    /// [`FlowCommand::StartBrowserLogin`]: start the exchange
    /// (`auth::interactive_login` in production) and report its outcome.
    pub start_browser_login:
        &'a mut dyn FnMut(&BrowserLoginRequest) -> Result<BrowserLoginOutcome, String>,
    /// [`FlowCommand::SubmitManualCode`]: hand `code#state` to the exchange.
    pub exchange_manual_code: &'a mut dyn FnMut(&str, &str) -> Result<ManualCodeOutcome, String>,
    /// The custom-config wizard completed (`:295-311`): persist the endpoint.
    pub save_custom_provider: &'a mut dyn FnMut(
        CompatibleApiProvider,
        Option<OpenAICompatMode>,
        &CustomConfigDraft,
    ) -> Result<(), String>,
    /// [`FlowCommand::CopyUrl`]: write the URL to the clipboard (`:186-190`).
    pub copy_url: &'a mut dyn FnMut(&str),
}

/// Drive `driver` from its mounted state to its terminal outcome over the
/// host's closures. Every `OAuthStatus` transition below is the driver's: the
/// loop only asks which screen to render and forwards the driver's commands.
///
/// `Ok` is the `/login` outcome line; `Err` is a host failure (an I/O error, a
/// failed endpoint persist) and propagates exactly like today's `?` calls in
/// `run_console_login`, so the CLI's error path is unchanged.
pub fn run_login_dialog(
    driver: &mut ConsoleOAuthDriver,
    host: &mut LoginDialogHost<'_>,
) -> Result<String, String> {
    (host.print_line)(LOGIN_INTRO_MSG);
    let mut draft = CustomConfigDraft::default();
    loop {
        match driver.status().clone() {
            OAuthStatus::Idle => {
                for line in IDLE_MENU {
                    (host.print_line)(line);
                }
                let Some(value) = (host.read_line)(IDLE_MENU_PROMPT)? else {
                    return Ok(LOGIN_INTERRUPTED_MSG.to_owned());
                };
                let method = match value.trim() {
                    "1" => Some(LoginMethodSelect::ClaudeAi),
                    "2" => Some(LoginMethodSelect::Console),
                    "3" => Some(LoginMethodSelect::Platform),
                    _ => None,
                };
                if let Some(method) = method {
                    driver.select_method(method);
                }
            }
            OAuthStatus::ProviderSelect => {
                for line in PROVIDER_MENU {
                    (host.print_line)(line);
                }
                let Some(value) = (host.read_line)(PROVIDER_MENU_PROMPT)? else {
                    return Ok(LOGIN_INTERRUPTED_MSG.to_owned());
                };
                let choice = match value.trim() {
                    "1" => "anthropic",
                    "3" => "openai:responses",
                    "4" => "gemini",
                    _ => "openai:chat_completions",
                };
                driver.provider_selected(choice);
            }
            OAuthStatus::CustomConfig {
                step,
                provider,
                openai_compat_mode,
            } => {
                let prompt = match step {
                    CustomConfigStep::BaseUrl => CUSTOM_BASE_URL_PROMPT,
                    CustomConfigStep::ApiKey => CUSTOM_API_KEY_PROMPT,
                    CustomConfigStep::Model => CUSTOM_MODEL_PROMPT,
                };
                let Some(value) = (host.read_line)(prompt)? else {
                    return Ok(LOGIN_INTERRUPTED_MSG.to_owned());
                };
                if driver.submit_custom(&mut draft, &value).is_some() {
                    // The rejected value is the error screen's message; the
                    // `Error` arm renders it and offers the driver's retry.
                    continue;
                }
                if matches!(driver.status(), OAuthStatus::Success { .. }) {
                    (host.save_custom_provider)(provider, openai_compat_mode, &draft)?;
                    (host.print_line)(CUSTOM_PROVIDER_SAVED_MSG);
                }
            }
            OAuthStatus::PlatformSetup => {
                (host.print_line)(PLATFORM_SETUP_NOTICE);
                let Some(_) = (host.read_line)(PLATFORM_SETUP_PROMPT)? else {
                    return Ok(LOGIN_INTERRUPTED_MSG.to_owned());
                };
                driver.confirm();
            }
            OAuthStatus::ReadyToStart => {
                let Some(_) = (host.read_line)(READY_PROMPT)? else {
                    return Ok(LOGIN_INTERRUPTED_MSG.to_owned());
                };
                for command in driver.start() {
                    let FlowCommand::StartBrowserLogin(request) = command else {
                        continue;
                    };
                    (host.print_line)(OPENING_BROWSER_NOTICE);
                    match (host.start_browser_login)(&request)? {
                        BrowserLoginOutcome::Succeeded { access_token } => {
                            driver.succeeded(access_token);
                        }
                        BrowserLoginOutcome::Failed { message } => {
                            driver.failed(token_exchange_error_message(&message));
                        }
                        BrowserLoginOutcome::WaitingForCode { url } => {
                            for command in driver.browser_opened(&url) {
                                match command {
                                    // A host that answers `WaitingForCode`
                                    // already owns the browser; the waiting
                                    // screen below prints the URL.
                                    FlowCommand::OpenUrl(_) => {}
                                    // No timer in a line dialog: the paste
                                    // prompt is up as soon as it renders.
                                    FlowCommand::ArmPastePrompt => driver.paste_prompt_due(),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
            OAuthStatus::WaitingForLogin { .. } => {
                driver.paste_prompt_due();
                let lines = driver.screen("");
                let (prompt, body) = match lines.split_last() {
                    Some((last, body)) if last.starts_with(PASTE_HERE_MSG) => (last.clone(), body),
                    _ => (PASTE_HERE_MSG.to_owned(), lines.as_slice()),
                };
                for line in body {
                    (host.print_line)(line);
                }
                let Some(value) = (host.read_line)(&prompt)? else {
                    return Ok(LOGIN_INTERRUPTED_MSG.to_owned());
                };
                let trimmed = value.trim();
                let copy_commands = driver.on_input(trimmed);
                if !copy_commands.is_empty() {
                    for command in copy_commands {
                        match command {
                            FlowCommand::CopyUrl(url) => (host.copy_url)(&url),
                            // No timer: the indicator is reset for the next
                            // render instead of after `URL_COPIED_RESET_MS`.
                            FlowCommand::ArmUrlCopiedReset => driver.url_copied_reset(),
                            _ => {}
                        }
                    }
                    continue;
                }
                for command in driver.submit_code(trimmed) {
                    let FlowCommand::SubmitManualCode { code, state } = command else {
                        continue;
                    };
                    match (host.exchange_manual_code)(&code, &state)? {
                        ManualCodeOutcome::Succeeded { access_token } => {
                            driver.succeeded(access_token);
                        }
                        ManualCodeOutcome::Failed { message } => {
                            driver.failed(token_exchange_error_message(&message));
                        }
                    }
                }
            }
            OAuthStatus::Success { .. } => {
                for line in driver.screen("") {
                    (host.print_line)(&line);
                }
                if success_requires_enter(driver.mode()) {
                    let Some(_) = (host.read_line)("")? else {
                        return Ok(LOGIN_INTERRUPTED_MSG.to_owned());
                    };
                }
                // `FlowCommand::Done` (login's Enter, setup-token's auto-exit)
                // is this return: the host closes the dialog.
                driver.confirm();
                driver.auto_exit_timer();
                return Ok(LOGIN_FINISHED_MSG.to_owned());
            }
            OAuthStatus::Error { message, retry } => {
                for line in driver.screen("") {
                    (host.print_line)(&line);
                }
                if retry.is_none() {
                    return Ok(format!("{LOGIN_FAILED_PREFIX}{message}"));
                }
                let Some(_) = (host.read_line)("")? else {
                    return Ok(LOGIN_INTERRUPTED_MSG.to_owned());
                };
                // `confirm` enters `about_to_retry`; that arm flushes the delay.
                driver.confirm();
            }
            OAuthStatus::AboutToRetry { .. } => {
                for line in driver.screen("") {
                    (host.print_line)(&line);
                }
                driver.retry_timer();
            }
            OAuthStatus::CreatingApiKey => return Ok(LOGIN_STARTED_MSG.to_owned()),
        }
    }
}

// ---------------------------------------------------------------------------
// First-run onboarding wizard (T3-B)
// ---------------------------------------------------------------------------
//
// Legacy's first interactive run is three dialogs before the REPL
// (`src/interactiveHelpers.tsx:166-178`: `!config.theme ||
// !config.hasCompletedOnboarding` mounts `Onboarding`):
//
//   1. `ThemePicker showIntroText` — "Let's get started." /
//      "Choose the text style that looks best with your terminal"
//      (`ThemePicker.tsx:141-151`), the six theme rows with the persisted
//      row marked `✔`, the demo-diff preview and the syntax-theme footer.
//   2. `ConsoleOAuthFlow`'s initial `provider_select` screen — "Select Model
//      API Format" and the four compatible-API rows (`ConsoleOAuthFlow.tsx:
//      547-575`).
//   3. The wizard it starts, `custom_config` — "Configure compatible
//      interfaces", the `Current selection:` line and the baseURL → apiKey →
//      model form (`:577-592`), ending on the success screen
//      ("Login successful. Press Enter to continue…", `:806`).
//
// The frames below are pinned byte-for-byte from the ConPTY walkthrough
// `.loop/parity-loop/probes/tui/onboard-walk.legacy.txt` (100x30, fresh
// config, dead provider). The persisted documents are pinned from
// `onboard-walk.legacy.config.json` and the probe's scratch
// `.credentials.json`.
//
// One environmental detail the capture makes visible: legacy deletes
// `ANTHROPIC_BASE_URL` / `DOGE_API_KEY` / `ANTHROPIC_MODEL` at startup when no
// custom provider is persisted (`managedEnv.ts:204-213`), so the baseURL field
// starts EMPTY even when the process inherited those variables. The wizard
// therefore seeds its three fields from the persisted provider only, never
// from the ambient environment.

/// The theme picker's intro line (`ThemePicker.tsx:142`).
pub const ONBOARDING_INTRO: &str = "Let's get started.";
/// The theme picker's subtitle (`ThemePicker.tsx:150`).
pub const ONBOARDING_THEME_SUBTITLE: &str =
    "Choose the text style that looks best with your terminal";
/// `helpText` passed by `Onboarding` (`Onboarding.tsx:63`).
pub const ONBOARDING_THEME_HELP: &str = "To change this later, run /theme";

/// The provider-select title (`ConsoleOAuthFlow.tsx:548`).
pub const ONBOARDING_PROVIDER_TITLE: &str = "Select Model API Format";
/// The provider-select paragraph (`ConsoleOAuthFlow.tsx:549-552`), unwrapped.
pub const ONBOARDING_PROVIDER_DESCRIPTION: &str = "Claude Code internally maintains the Anthropic Messages protocol. For OpenAI-compatible endpoints, you can route those internal Messages requests through either Chat Completions or Responses and convert the return stream back into Messages events. Gemini uses a native adapter that maps Anthropic Messages semantics onto the Gemini API.";

/// The four provider rows (`:553-573`) in `Select` order, with the values
/// `startCompatibleApiConfig` receives.
pub const ONBOARDING_PROVIDER_ROWS: [(&str, &str); 4] = [
    (
        "anthropic",
        "Anthropic-like API · Use the interface compatible with `/v1/messages` directly.",
    ),
    (
        "openai:chat_completions",
        "OpenAI-like API · Convert Anthropic Messages to Chat Completions",
    ),
    (
        "openai:responses",
        "OpenAI Responses-like API · Convert Anthropic Messages to Responses",
    ),
    (
        "gemini",
        "Gemini API · Convert Anthropic Messages to native Gemini streaming",
    ),
];

/// The custom-form title (`ConsoleOAuthFlow.tsx:585`).
pub const ONBOARDING_CUSTOM_TITLE: &str = "Configure compatible interfaces";
/// The form's help line (`:592`) — legacy renders the same sentence in both
/// paste branches.
pub const ONBOARDING_CUSTOM_HELP: &str = "Press Enter to save the current item and continue.";
/// The provider id `persistCustomEndpoint` mints for the first provider
/// (`:229`) and the name `finalizeProviders` gives it (`customApiStorage.ts:
/// 128-130`).
pub const ONBOARDING_PROVIDER_ID: &str = "provider-1-oauth";
pub const ONBOARDING_PROVIDER_NAME: &str = "Provider 1";

/// `Current selection:` — the render-time provider label (`:581-583`).
pub fn compatible_provider_label(
    provider: CompatibleApiProvider,
    openai_compat_mode: Option<OpenAICompatMode>,
) -> &'static str {
    match (provider, openai_compat_mode) {
        (CompatibleApiProvider::Anthropic, _) => "Anthropic Messages compatible format",
        (CompatibleApiProvider::OpenAI, Some(OpenAICompatMode::Responses)) => {
            "OpenAI Responses compatible format"
        }
        (CompatibleApiProvider::OpenAI, _) => "OpenAI Chat Completions compatible format",
        (CompatibleApiProvider::Gemini, _) => "Gemini native API format",
    }
}

/// The path suffix rendered dim beside the baseURL input (`:584`).
pub fn compatible_path_suffix(
    provider: CompatibleApiProvider,
    openai_compat_mode: Option<OpenAICompatMode>,
) -> &'static str {
    match (provider, openai_compat_mode) {
        (CompatibleApiProvider::Anthropic, _) => "/v1/messages",
        (CompatibleApiProvider::OpenAI, Some(OpenAICompatMode::Responses)) => "/responses",
        (CompatibleApiProvider::OpenAI, _) => "/chat/completions",
        (CompatibleApiProvider::Gemini, _) => "/models/{model}:streamGenerateContent",
    }
}

/// The field label for one wizard step (`:585`).
pub fn compatible_field_label(
    provider: CompatibleApiProvider,
    openai_compat_mode: Option<OpenAICompatMode>,
    step: CustomConfigStep,
) -> &'static str {
    match step {
        CustomConfigStep::BaseUrl => match provider {
            CompatibleApiProvider::Anthropic => "Enter the Anthropic Messages compatible base URL:",
            CompatibleApiProvider::OpenAI => match openai_compat_mode {
                Some(OpenAICompatMode::Responses) => {
                    "Enter the OpenAI Responses compatible base URL:"
                }
                _ => "Enter the OpenAI Chat Completions compatible base URL:",
            },
            CompatibleApiProvider::Gemini => "Enter the Gemini API base URL:",
        },
        CustomConfigStep::ApiKey => match provider {
            CompatibleApiProvider::Anthropic => "Input Anthropic API Key:",
            CompatibleApiProvider::OpenAI => "Input OpenAI API Key:",
            CompatibleApiProvider::Gemini => "Input Gemini API Key:",
        },
        CustomConfigStep::Model => "Enter the default model name:",
    }
}

/// The `TextInput` placeholder for one step (`:586`).
pub fn compatible_field_placeholder(
    provider: CompatibleApiProvider,
    _openai_compat_mode: Option<OpenAICompatMode>,
    step: CustomConfigStep,
) -> &'static str {
    match step {
        CustomConfigStep::BaseUrl => match provider {
            CompatibleApiProvider::Anthropic => {
                "http(s)://your-anthropic-compatible-endpoint.example.com"
            }
            CompatibleApiProvider::OpenAI => {
                "http(s)://your-openai-compatible-endpoint.example.com/v1"
            }
            CompatibleApiProvider::Gemini => "https://generativelanguage.googleapis.com/v1beta",
        },
        CustomConfigStep::ApiKey => "sk-...",
        CustomConfigStep::Model => match provider {
            CompatibleApiProvider::Anthropic => "claude-3-5-sonnet-latest",
            CompatibleApiProvider::OpenAI => "gpt-4o-mini",
            CompatibleApiProvider::Gemini => "gemini-2.5-pro",
        },
    }
}

/// The syntax theme `getSyntaxTheme(theme)` answers
/// (`src/native-ts/color-diff/index.ts:184-185`): `contains('dark')` →
/// Monokai Extended, everything else → GitHub. The captured frames show
/// `dark` → Monokai Extended and `light` → GitHub.
pub fn syntax_theme_name(theme_setting: &str) -> &'static str {
    if theme_setting.contains("dark") {
        "Monokai Extended"
    } else {
        "GitHub"
    }
}

/// One keystroke, normalized away from crossterm so the wizard's transitions
/// are assertable without a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnboardingKey {
    /// `down` / `j` / `ctrl+n`.
    Next,
    /// `up` / `k` / `ctrl+p`.
    Previous,
    /// `Enter`.
    Accept,
    Escape,
    Char(char),
    Backspace,
    /// `ctrl+c` — legacy's `useExitOnCtrlCDWithKeybindings` needs it twice;
    /// the wizard surfaces the first one as the cancel request and the host
    /// decides whether to honour it.
    Interrupt,
}

/// Which of the three dialogs (or a terminal state) the wizard is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnboardingStage {
    Theme,
    Provider,
    Custom,
    /// Legacy's success screen (`:806`); the next Enter completes onboarding.
    Success,
    Cancelled,
}

/// The wizard's answers, in the shapes the persistence helpers take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnboardingOutcome {
    pub theme: String,
    pub provider: CompatibleApiProvider,
    pub openai_compat_mode: Option<OpenAICompatMode>,
    pub draft: CustomConfigDraft,
}

/// The first-run wizard over the three legacy dialogs.
#[derive(Clone, Debug)]
pub struct OnboardingWizard {
    theme: super::theme_picker::ThemePickerState,
    stage: OnboardingStage,
    theme_setting: String,
    provider_focus: usize,
    provider: CompatibleApiProvider,
    openai_compat_mode: Option<OpenAICompatMode>,
    step: CustomConfigStep,
    /// Legacy's `customBaseURL` / `customApiKey` / `customModel` component
    /// state (`:104-106`): live TextInput values, trimmed only on submit.
    fields: [String; 3],
    draft: CustomConfigDraft,
    error: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl OnboardingWizard {
    /// Mount on the persisted theme (`onboarding` still runs when only
    /// `hasCompletedOnboarding` is absent, so the theme is normally `dark`).
    pub fn new(persisted_theme: &str) -> Self {
        Self {
            theme: super::theme_picker::ThemePickerState::new(persisted_theme, false, false, None),
            stage: OnboardingStage::Theme,
            theme_setting: persisted_theme.to_owned(),
            provider_focus: 0,
            provider: CompatibleApiProvider::Anthropic,
            openai_compat_mode: None,
            step: CustomConfigStep::BaseUrl,
            fields: [String::new(), String::new(), String::new()],
            draft: CustomConfigDraft::default(),
            error: None,
        }
    }

    pub fn with_provider_stage(mut self) -> Self {
        self.stage = OnboardingStage::Provider;
        self
    }

    /// Seed the three fields from a persisted provider. Legacy seeds from
    /// `readCurrentCustomApiProvider()` and **not** the ambient environment,
    /// which startup deletes when no provider is stored (`managedEnv.ts:
    /// 204-213`).
    pub fn with_persisted_provider(mut self, entry: &serde_json::Value) -> Self {
        let value = |key: &str| {
            entry
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let base_url = value("baseURL");
        let api_key = value("apiKey");
        let model = value("model");
        if let Some(provider) = entry.get("provider").and_then(serde_json::Value::as_str) {
            if let Some((kind, mode)) = own_provider_from_name(provider) {
                self.provider = kind;
                self.openai_compat_mode = mode;
            }
        }
        self.fields = [base_url, api_key, model];
        self
    }

    pub fn stage(&self) -> OnboardingStage {
        self.stage
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn theme_setting(&self) -> &str {
        &self.theme_setting
    }

    pub fn provider_focus(&self) -> usize {
        self.provider_focus
    }

    pub fn draft(&self) -> &CustomConfigDraft {
        &self.draft
    }

    /// The completed answers, or `None` while a dialog is still open (or the
    /// wizard was cancelled).
    pub fn outcome(&self) -> Option<OnboardingOutcome> {
        (self.stage == OnboardingStage::Success).then(|| OnboardingOutcome {
            theme: self.theme_setting.clone(),
            provider: self.provider,
            openai_compat_mode: self.openai_compat_mode,
            draft: self.draft.clone(),
        })
    }

    /// The live TextInput value for the current custom step.
    fn field_index(&self) -> usize {
        match self.step {
            CustomConfigStep::BaseUrl => 0,
            CustomConfigStep::ApiKey => 1,
            CustomConfigStep::Model => 2,
        }
    }

    /// `TextInput`'s visible text: the value, the placeholder when empty, the
    /// API key masked with one `*` per character (`:589`), and the baseURL
    /// path suffix appended in the same row (`:590`).
    fn field_display(&self) -> String {
        let index = self.field_index();
        let value = &self.fields[index];
        let body = if value.is_empty() {
            compatible_field_placeholder(self.provider, self.openai_compat_mode, self.step)
                .to_owned()
        } else if self.step == CustomConfigStep::ApiKey {
            "*".repeat(value.chars().count())
        } else {
            value.clone()
        };
        if self.step == CustomConfigStep::BaseUrl {
            format!(
                "{body}{}",
                compatible_path_suffix(self.provider, self.openai_compat_mode)
            )
        } else {
            body
        }
    }

    /// Apply one key. Returns `true` when the screen changed and the host must
    /// repaint (every accepted key does; an unhandled one returns `false`).
    pub fn handle_key(&mut self, key: OnboardingKey) -> bool {
        if key == OnboardingKey::Interrupt {
            self.stage = OnboardingStage::Cancelled;
            return true;
        }
        match self.stage {
            OnboardingStage::Theme => self.handle_theme_key(key),
            OnboardingStage::Provider => self.handle_provider_key(key),
            OnboardingStage::Custom => self.handle_custom_key(key),
            OnboardingStage::Success => {
                // The success screen's Enter is the host's `onDone`; nothing
                // changes here (legacy's `confirm:yes` calls `onDone`, `:151-
                // 159`).
                matches!(key, OnboardingKey::Accept)
            }
            OnboardingStage::Cancelled => false,
        }
    }

    fn handle_theme_key(&mut self, key: OnboardingKey) -> bool {
        use super::theme_picker::{PickerInput, PickerOutcome};
        let input = match key {
            OnboardingKey::Next => PickerInput::Next,
            OnboardingKey::Previous => PickerInput::Previous,
            OnboardingKey::Accept => PickerInput::Accept,
            OnboardingKey::Escape => PickerInput::Cancel,
            _ => return false,
        };
        match self.theme.apply(input) {
            PickerOutcome::Select(setting) => {
                self.theme_setting = setting;
                self.stage = OnboardingStage::Provider;
            }
            // Onboarding passes no `onCancel`, so Esc discards the preview and
            // stays on the picker (`ThemePicker.tsx:196-208` with
            // `skipExitHandling`).
            PickerOutcome::Cancel => {
                self.theme.cancel();
            }
            PickerOutcome::Redraw => {}
        }
        true
    }

    fn handle_provider_key(&mut self, key: OnboardingKey) -> bool {
        match key {
            OnboardingKey::Next => {
                self.provider_focus = (self.provider_focus + 1) % ONBOARDING_PROVIDER_ROWS.len();
                true
            }
            OnboardingKey::Previous => {
                self.provider_focus = (self.provider_focus + ONBOARDING_PROVIDER_ROWS.len() - 1)
                    % ONBOARDING_PROVIDER_ROWS.len();
                true
            }
            OnboardingKey::Accept => {
                let (value, _) = ONBOARDING_PROVIDER_ROWS[self.provider_focus];
                let (provider, mode) = provider_select_choice(value);
                self.provider = provider;
                self.openai_compat_mode = mode;
                self.step = CustomConfigStep::BaseUrl;
                self.error = None;
                self.stage = OnboardingStage::Custom;
                true
            }
            _ => false,
        }
    }

    fn handle_custom_key(&mut self, key: OnboardingKey) -> bool {
        if self.error.is_some() {
            // Error screen (`:827-835`): only Enter retries, and the retry
            // returns to the SAME step with its value intact (`confirm_error_
            // retry` → `about_to_retry` → `custom_config`).
            if key == OnboardingKey::Accept {
                self.error = None;
                return true;
            }
            return false;
        }
        match key {
            OnboardingKey::Next | OnboardingKey::Previous => false,
            OnboardingKey::Escape => false,
            OnboardingKey::Accept => {
                let index = self.field_index();
                let value = self.fields[index].clone();
                let status = OAuthStatus::CustomConfig {
                    provider: self.provider,
                    openai_compat_mode: self.openai_compat_mode,
                    step: self.step,
                };
                match submit_custom_config(&status, &mut self.draft, &value) {
                    OAuthStatus::Error { message, .. } => self.error = Some(message),
                    OAuthStatus::CustomConfig { step, .. } => {
                        self.step = step;
                        // The next field keeps its own seeded value; legacy
                        // holds all three in component state.
                    }
                    // `submit_custom_config` returns `Success` only after the
                    // model step, which is legacy's `persistCustomEndpoint`
                    // then success screen (`:295-311`).
                    _ => self.stage = OnboardingStage::Success,
                }
                true
            }
            OnboardingKey::Char(character) => {
                let index = self.field_index();
                self.fields[index].push(character);
                true
            }
            OnboardingKey::Backspace => {
                let index = self.field_index();
                self.fields[index].pop();
                true
            }
            OnboardingKey::Interrupt => true,
        }
    }

    /// The current dialog's visible lines, without the `WelcomeV2` logo the
    /// onboarding screen renders above every step (`Onboarding.tsx:214-221`).
    /// `columns` is the terminal width; the preview rule and the paragraph
    /// wrap follow it exactly as Ink does.
    pub fn screen(&self, columns: usize) -> Vec<String> {
        match self.stage {
            OnboardingStage::Theme => self.theme_screen(columns),
            OnboardingStage::Provider => self.provider_screen(columns),
            OnboardingStage::Custom => self.custom_screen(),
            OnboardingStage::Success => login_success_lines(None),
            OnboardingStage::Cancelled => Vec::new(),
        }
    }

    pub(super) fn render_in(&self, width: u16, height: u16) -> super::ui::Rendered {
        use ratatui::text::Line;

        let mut lines = self.screen(usize::from(width));
        let focus = match self.stage {
            OnboardingStage::Custom if self.error.is_none() => {
                let field = lines.len() - 3;
                let room = usize::from(width);
                if ratatui::text::Span::raw(lines[field].as_str()).width() > room {
                    let text = lines[field].trim_start();
                    let span = ratatui::text::Span::raw(text);
                    let mut glyphs = span
                        .styled_graphemes(ratatui::style::Style::default())
                        .collect::<Vec<_>>();
                    let mut suffix = Vec::new();
                    let mut spare = room.saturating_sub(1);
                    while let Some(glyph) = glyphs.pop() {
                        let Some(remaining) =
                            spare.checked_sub(ratatui::text::Span::raw(glyph.symbol).width())
                        else {
                            break;
                        };
                        spare = remaining;
                        suffix.push(glyph.symbol);
                    }
                    lines[field] = std::iter::once("…")
                        .chain(suffix.into_iter().rev())
                        .collect();
                }
                Some(field)
            }
            OnboardingStage::Custom | OnboardingStage::Success => Some(0),
            _ => None,
        };
        let frame = if matches!(self.stage, OnboardingStage::Custom | OnboardingStage::Success) {
            super::ui::dialog_frame_with_text_caret(
            lines.into_iter().map(Line::from).collect(),
            width,
            focus,
            )
        } else {
            super::ui::dialog_frame_with_focus(
                lines.into_iter().map(Line::from).collect(),
                width,
                None,
            )
        };
        super::ui::fit_to_viewport(
            frame,
            super::ui::inline_row_limit(height),
            None,
            "PgUp/PgDn",
        )
    }

    fn theme_screen(&self, columns: usize) -> Vec<String> {
        use super::theme_picker::DEMO_PATCH_LINES;
        let mut lines = vec![
            format!(" {ONBOARDING_INTRO}"),
            String::new(),
            format!(" {ONBOARDING_THEME_SUBTITLE}"),
            format!(" {ONBOARDING_THEME_HELP}"),
            String::new(),
        ];
        let focused = self.theme.focused();
        let persisted = self.theme.machine().persisted();
        for (index, option) in self.theme.options().iter().enumerate() {
            let marker = if focused == Some(index) { "❯ " } else { "  " };
            // `ListItem`'s tick is `figures.tick`, shown for the SELECTED
            // (persisted) row, not the focused one (`ListItem.tsx:124-146`,
            // `:207`); the pointer is the focused row (`:126-129`).
            let tick = if option.value == persisted {
                " ✔"
            } else {
                ""
            };
            lines.push(format!(" {marker}{}. {}{tick}", index + 1, option.label));
        }
        lines.push(String::new());
        let rule = format!(" {}", "╌".repeat(columns.saturating_sub(2)));
        lines.push(rule.clone());
        let numbers = [1usize, 2, 2, 3];
        for (number, demo) in numbers.iter().zip(DEMO_PATCH_LINES) {
            lines.push(format!("  {number} {demo}"));
        }
        lines.push(rule);
        let active = self.theme.machine().active_setting();
        let syntax = format!(
            "Syntax theme: {} (ctrl+t to disable)",
            syntax_theme_name(active)
        );
        let status = self.theme.syntax_status_line(None, Some(syntax.as_str()));
        lines.push(format!("  {status}"));
        lines
    }

    fn provider_screen(&self, columns: usize) -> Vec<String> {
        let mut lines = vec![format!(" {ONBOARDING_PROVIDER_TITLE}"), String::new()];
        let width = columns.saturating_sub(2).max(1);
        for line in wrap_words(ONBOARDING_PROVIDER_DESCRIPTION, width) {
            lines.push(format!(" {line}"));
        }
        lines.push(String::new());
        for (index, (_, label)) in ONBOARDING_PROVIDER_ROWS.iter().enumerate() {
            let marker = if index == self.provider_focus {
                "❯ "
            } else {
                "  "
            };
            lines.push(format!(" {marker}{}. {label}", index + 1));
        }
        lines
    }

    fn custom_screen(&self) -> Vec<String> {
        if let Some(message) = &self.error {
            return vec![
                format!("{ERROR_PREFIX}{message}"),
                RETRY_HINT_MSG.to_owned(),
            ];
        }
        vec![
            format!(" {ONBOARDING_CUSTOM_TITLE}"),
            String::new(),
            format!(
                " Current selection: {}",
                compatible_provider_label(self.provider, self.openai_compat_mode)
            ),
            String::new(),
            format!(
                " {}",
                compatible_field_label(self.provider, self.openai_compat_mode, self.step)
            ),
            String::new(),
            format!(" {}", self.field_display()),
            String::new(),
            format!(" {ONBOARDING_CUSTOM_HELP}"),
        ]
    }
}

/// Legacy `Select`'s label map for a persisted `provider` string, used when
/// seeding the wizard from an existing entry.
fn own_provider_from_name(name: &str) -> Option<(CompatibleApiProvider, Option<OpenAICompatMode>)> {
    match name {
        "anthropic" => Some((CompatibleApiProvider::Anthropic, None)),
        "openai" => Some((
            CompatibleApiProvider::OpenAI,
            Some(OpenAICompatMode::ChatCompletions),
        )),
        "gemini" => Some((CompatibleApiProvider::Gemini, None)),
        _ => None,
    }
}

/// Greedy word wrap at `width`, the shape Ink's `<Text wrap="wrap">` gives
/// the provider paragraph. A word longer than the width is kept whole.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split(' ') {
        if current.is_empty() {
            current.push_str(word);
        } else if current.chars().count() + 1 + word.chars().count() <= width {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// What the wizard writes when it finishes, in the two-document shape legacy
/// uses. `config_patch` is merged into the global config (Rust:
/// `~/.codeness/config.json`) and `credentials_document` is the secure store
/// document that goes under `customApiEndpoint` (Rust:
/// `~/.codeness/.credentials.json`).
///
/// Keys and shapes are legacy's: `customApiProviders` (apiKey stripped),
/// `currentCustomApiProviderId`, `customApiKeyResponses` from
/// [`crate::custom_api_storage::persist_custom_api_providers`], plus
/// `theme`, `hasCompletedOnboarding` and `lastOnboardingVersion`
/// (`completeOnboarding`, `interactiveHelpers.ts:33-38`). The config patch
/// additionally carries the Rust-native `providers` / `current_provider_id`
/// mirror so the endpoint the wizard just collected is actually selected by
/// this CLI's resolver (`Settings::provider_catalog` reads that schema).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnboardingWrites {
    pub config_patch: serde_json::Value,
    pub credentials_document: serde_json::Value,
}

/// Legacy `provider` string for the entry (`customApiStorage` keeps the
/// family) and the native `api_format`.
fn provider_strings(
    provider: CompatibleApiProvider,
    openai_compat_mode: Option<OpenAICompatMode>,
) -> (&'static str, &'static str) {
    match (provider, openai_compat_mode) {
        (CompatibleApiProvider::Anthropic, _) => ("anthropic", "anthropic"),
        (CompatibleApiProvider::OpenAI, Some(OpenAICompatMode::Responses)) => {
            ("openai", "openai_responses")
        }
        (CompatibleApiProvider::OpenAI, _) => ("openai", "openai"),
        // `ApiFormat` cannot name Gemini; the wire family travels in the
        // native profile's `provider` field (config.rs `CompatRoute`).
        (CompatibleApiProvider::Gemini, _) => ("gemini", "anthropic"),
    }
}

/// Build the persisted documents for a completed wizard.
///
/// `current_global` is the config as it was read, because the
/// approved/rejected fingerprint fold replaces `customApiKeyResponses`
/// wholesale with the legacy spread (`customApiStorage.ts:309-320`).
pub fn onboarding_writes(
    outcome: &OnboardingOutcome,
    current_global: &serde_json::Value,
    version: &str,
) -> OnboardingWrites {
    let (provider, api_format) = provider_strings(outcome.provider, outcome.openai_compat_mode);
    let mut entry = serde_json::json!({
        "id": ONBOARDING_PROVIDER_ID,
        "name": ONBOARDING_PROVIDER_NAME,
        "provider": provider,
        "baseURL": outcome.draft.base_url,
        "apiKey": outcome.draft.api_key,
        "model": outcome.draft.model,
        "savedModels": [outcome.draft.model],
    });
    if let Some(mode) = outcome.openai_compat_mode {
        entry["openaiCompatMode"] = serde_json::json!(match mode {
            OpenAICompatMode::ChatCompletions => "chat_completions",
            OpenAICompatMode::Responses => "responses",
        });
    }
    let next = serde_json::json!({
        "currentProviderId": ONBOARDING_PROVIDER_ID,
        "providers": [entry],
    });
    let persisted = crate::custom_api_storage::persist_custom_api_providers(&next, current_global);
    let mut patch = persisted.public_patch;
    if let Some(object) = patch.as_object_mut() {
        object.insert("theme".to_owned(), serde_json::json!(outcome.theme));
        object.insert("hasCompletedOnboarding".to_owned(), serde_json::json!(true));
        object.insert(
            "lastOnboardingVersion".to_owned(),
            serde_json::json!(version),
        );
        // Rust-native mirror (see [`OnboardingWrites`]).
        object.insert(
            "providers".to_owned(),
            serde_json::json!([{
                "id": ONBOARDING_PROVIDER_ID,
                "name": ONBOARDING_PROVIDER_NAME,
                "api_format": api_format,
                "provider": provider,
                "base_url": outcome.draft.base_url,
                "model": outcome.draft.model,
                "saved_models": [outcome.draft.model],
            }]),
        );
        object.insert(
            "current_provider_id".to_owned(),
            serde_json::json!(ONBOARDING_PROVIDER_ID),
        );
    }
    OnboardingWrites {
        config_patch: patch,
        credentials_document: serde_json::json!({
            "customApiEndpoint": persisted.secure_document,
        }),
    }
}

/// The environment the completed wizard exports in legacy (`:205-207`), so
/// the turn that follows the wizard targets what the user just configured.
pub fn onboarding_runtime_env(outcome: &OnboardingOutcome) -> [(&'static str, String); 3] {
    [
        ("ANTHROPIC_BASE_URL", outcome.draft.base_url.clone()),
        ("DOGE_API_KEY", outcome.draft.api_key.clone()),
        ("ANTHROPIC_MODEL", outcome.draft.model.clone()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting() -> OAuthStatus {
        OAuthStatus::WaitingForLogin {
            url: "https://auth.example/cb".to_owned(),
        }
    }

    fn custom(step: CustomConfigStep) -> OAuthStatus {
        OAuthStatus::CustomConfig {
            provider: CompatibleApiProvider::OpenAI,
            openai_compat_mode: Some(OpenAICompatMode::Responses),
            step,
        }
    }

    // --- initial state ----------------------------------------------------

    #[test]
    fn setup_token_starts_at_ready_to_start() {
        assert_eq!(
            initial_status(FlowMode::SetupToken, None),
            OAuthStatus::ReadyToStart
        );
        assert_eq!(
            initial_status(FlowMode::SetupToken, Some(ForceLoginMethod::Console)),
            OAuthStatus::ReadyToStart
        );
    }

    #[test]
    fn forced_methods_skip_selection_in_login_mode() {
        for force in [ForceLoginMethod::ClaudeAi, ForceLoginMethod::Console] {
            assert_eq!(
                initial_status(FlowMode::Login, Some(force)),
                OAuthStatus::ReadyToStart
            );
        }
    }

    #[test]
    fn unforced_login_starts_at_provider_select() {
        assert_eq!(
            initial_status(FlowMode::Login, None),
            OAuthStatus::ProviderSelect
        );
    }

    #[test]
    fn forced_method_banner_bytes() {
        assert_eq!(
            forced_login_message(Some(ForceLoginMethod::ClaudeAi)),
            Some("Login method pre-selected: Subscription Plan (Claude Pro/Max)")
        );
        assert_eq!(
            forced_login_message(Some(ForceLoginMethod::Console)),
            Some("Login method pre-selected: API Usage Billing (Anthropic Console)")
        );
        assert_eq!(forced_login_message(None), None);
    }

    // --- login-method selection -------------------------------------------

    #[test]
    fn platform_selection_opens_platform_setup() {
        assert_eq!(
            select_login_method(&OAuthStatus::Idle, LoginMethodSelect::Platform),
            (OAuthStatus::PlatformSetup, false)
        );
    }

    #[test]
    fn account_selections_start_the_flow_and_set_the_flag() {
        assert_eq!(
            select_login_method(&OAuthStatus::Idle, LoginMethodSelect::ClaudeAi),
            (OAuthStatus::ReadyToStart, true)
        );
        assert_eq!(
            select_login_method(&OAuthStatus::Idle, LoginMethodSelect::Console),
            (OAuthStatus::ReadyToStart, false)
        );
    }

    #[test]
    fn login_method_selection_is_idle_only() {
        for status in [
            OAuthStatus::ReadyToStart,
            waiting(),
            OAuthStatus::Success { token: None },
        ] {
            assert_eq!(
                select_login_method(&status, LoginMethodSelect::ClaudeAi),
                (status.clone(), false)
            );
        }
    }

    #[test]
    fn platform_setup_enter_returns_to_idle() {
        assert_eq!(platform_setup_confirm(), OAuthStatus::Idle);
    }

    // --- provider select ----------------------------------------------------

    #[test]
    fn provider_select_values_map_to_providers() {
        assert_eq!(
            provider_select_choice("anthropic"),
            (CompatibleApiProvider::Anthropic, None)
        );
        assert_eq!(
            provider_select_choice("openai:chat_completions"),
            (
                CompatibleApiProvider::OpenAI,
                Some(OpenAICompatMode::ChatCompletions)
            )
        );
        assert_eq!(
            provider_select_choice("openai:responses"),
            (
                CompatibleApiProvider::OpenAI,
                Some(OpenAICompatMode::Responses)
            )
        );
        assert_eq!(
            provider_select_choice("gemini"),
            (CompatibleApiProvider::Gemini, None)
        );
    }

    #[test]
    fn provider_select_default_arm_catches_unknown_values() {
        // Legacy's onChange if-chain falls through to chat_completions
        // for any value that is not anthropic/openai:responses/gemini.
        assert_eq!(
            provider_select_choice("future-format"),
            (
                CompatibleApiProvider::OpenAI,
                Some(OpenAICompatMode::ChatCompletions)
            )
        );
    }

    #[test]
    fn provider_select_starts_the_wizard_at_base_url() {
        assert_eq!(
            provider_select_next("gemini"),
            OAuthStatus::CustomConfig {
                provider: CompatibleApiProvider::Gemini,
                openai_compat_mode: None,
                step: CustomConfigStep::BaseUrl,
            }
        );
    }

    // --- custom-config wizard ----------------------------------------------

    #[test]
    fn wizard_advances_base_url_then_api_key_then_model() {
        let mut draft = CustomConfigDraft::default();
        let step = submit_custom_config(
            &custom(CustomConfigStep::BaseUrl),
            &mut draft,
            "  https://api.example.com/v1  ",
        );
        assert_eq!(step, custom(CustomConfigStep::ApiKey));
        assert_eq!(draft.base_url, "https://api.example.com/v1");

        let step = submit_custom_config(&step, &mut draft, "sk-abc");
        assert_eq!(step, custom(CustomConfigStep::Model));
        assert_eq!(draft.api_key, "sk-abc");

        let done = submit_custom_config(&step, &mut draft, "gpt-4o-mini");
        assert_eq!(done, OAuthStatus::Success { token: None });
        assert_eq!(draft.model, "gpt-4o-mini");
    }

    #[test]
    fn wizard_empty_values_error_with_same_step_retry() {
        let cases = [
            (CustomConfigStep::BaseUrl, "兼容地址不能为空"),
            (CustomConfigStep::ApiKey, "API Key 不能为空"),
            (CustomConfigStep::Model, "模型不能为空"),
        ];
        for (step, message) in cases {
            let mut draft = CustomConfigDraft::default();
            let status = submit_custom_config(&custom(step), &mut draft, "   ");
            assert_eq!(
                status,
                OAuthStatus::Error {
                    message: message.to_owned(),
                    retry: Some(Box::new(custom(step))),
                },
                "step {step:?}"
            );
            // The draft is untouched by a rejected submit.
            assert_eq!(draft, CustomConfigDraft::default());
        }
    }

    #[test]
    fn wizard_submit_is_a_no_op_outside_custom_config() {
        let mut draft = CustomConfigDraft::default();
        assert_eq!(
            submit_custom_config(&OAuthStatus::Idle, &mut draft, "https://x"),
            OAuthStatus::Idle
        );
        assert_eq!(draft, CustomConfigDraft::default());
    }

    // --- pasted code ---------------------------------------------------------

    #[test]
    fn split_takes_the_first_two_hash_segments() {
        assert_eq!(
            split_pasted_code("abc-123#state-9"),
            Some(("abc-123", "state-9"))
        );
        // The JS destructure quirk: the third segment is discarded.
        assert_eq!(split_pasted_code("ab#cd#state-9"), Some(("ab", "cd")));
    }

    #[test]
    fn split_rejects_missing_or_empty_halves() {
        assert_eq!(split_pasted_code("abc-123"), None);
        assert_eq!(split_pasted_code("abc-123#"), None);
        assert_eq!(split_pasted_code("#state-9"), None);
        assert_eq!(split_pasted_code(""), None);
    }

    #[test]
    fn invalid_paste_errors_and_retries_the_wait() {
        assert_eq!(
            submit_pasted_code(&waiting(), "not-a-code"),
            OAuthStatus::Error {
                message: INVALID_PASTE_MESSAGE.to_owned(),
                retry: Some(Box::new(waiting())),
            }
        );
    }

    #[test]
    fn valid_paste_stays_on_the_wait() {
        // Acceptance is the service call; the state machine does not move.
        assert_eq!(submit_pasted_code(&waiting(), "abc-123#state-9"), waiting());
    }

    #[test]
    fn paste_submit_is_a_no_op_outside_the_wait() {
        assert_eq!(
            submit_pasted_code(&OAuthStatus::Idle, "abc-123#state-9"),
            OAuthStatus::Idle
        );
    }

    #[test]
    fn copy_key_requires_wait_prompt_and_unlit_indicator() {
        assert!(is_url_copy_key("c", &waiting(), true, false));
        assert!(!is_url_copy_key("c", &waiting(), false, false));
        assert!(!is_url_copy_key("c", &waiting(), true, true));
        assert!(!is_url_copy_key("x", &waiting(), true, false));
        assert!(!is_url_copy_key("c", &OAuthStatus::Idle, true, false));
    }

    #[test]
    fn browser_opened_waits_with_the_url() {
        assert_eq!(
            browser_opened("https://auth.example/cb"),
            OAuthStatus::WaitingForLogin {
                url: "https://auth.example/cb".to_owned(),
            }
        );
    }

    // --- retry ----------------------------------------------------------------

    #[test]
    fn error_enter_enters_about_to_retry_around_the_target() {
        let error = OAuthStatus::Error {
            message: "boom".to_owned(),
            retry: Some(Box::new(OAuthStatus::Idle)),
        };
        assert_eq!(
            confirm_error_retry(&error),
            OAuthStatus::AboutToRetry {
                next: Box::new(OAuthStatus::Idle),
            }
        );
    }

    #[test]
    fn error_without_a_target_cannot_retry() {
        let error = OAuthStatus::Error {
            message: "boom".to_owned(),
            retry: None,
        };
        assert_eq!(confirm_error_retry(&error), error);
        assert_eq!(confirm_error_retry(&OAuthStatus::Idle), OAuthStatus::Idle);
    }

    #[test]
    fn about_to_retry_advances_to_its_target() {
        let retrying = OAuthStatus::AboutToRetry {
            next: Box::new(waiting()),
        };
        assert_eq!(about_to_retry_next(&retrying), Some(waiting()));
        assert_eq!(about_to_retry_next(&OAuthStatus::Idle), None);
    }

    #[test]
    fn full_retry_loop_round_trips() {
        // error → (Enter) → about_to_retry → (1000 ms) → target
        let error = submit_pasted_code(&waiting(), "junk");
        let retrying = confirm_error_retry(&error);
        assert_eq!(about_to_retry_next(&retrying), Some(waiting()));
    }

    // --- flow outcomes ---------------------------------------------------------

    #[test]
    fn oauth_failure_retries_by_mode() {
        assert_eq!(
            oauth_failed(FlowMode::SetupToken, "nope".to_owned()),
            OAuthStatus::Error {
                message: "nope".to_owned(),
                retry: Some(Box::new(OAuthStatus::ReadyToStart)),
            }
        );
        assert_eq!(
            oauth_failed(FlowMode::Login, "nope".to_owned()),
            OAuthStatus::Error {
                message: "nope".to_owned(),
                retry: Some(Box::new(OAuthStatus::Idle)),
            }
        );
    }

    #[test]
    fn setup_token_success_carries_the_token() {
        assert_eq!(
            oauth_succeeded(FlowMode::SetupToken, Some("tok".to_owned())),
            OAuthStatus::Success {
                token: Some("tok".to_owned()),
            }
        );
    }

    #[test]
    fn login_success_carries_no_token() {
        assert_eq!(
            oauth_succeeded(FlowMode::Login, Some("tok".to_owned())),
            OAuthStatus::Success { token: None }
        );
    }

    #[test]
    fn success_continue_is_enter_except_for_setup_token() {
        assert!(success_requires_enter(FlowMode::Login));
        assert!(!success_requires_enter(FlowMode::SetupToken));
    }

    #[test]
    fn token_exchange_message_maps_only_the_exchange_failure() {
        assert_eq!(
            token_exchange_error_message("Token exchange failed: 500"),
            TOKEN_EXCHANGE_FAILED_MESSAGE
        );
        assert_eq!(
            token_exchange_error_message("connection refused"),
            "connection refused"
        );
    }

    // --- timing / layout constants ----------------------------------------------

    #[test]
    fn timing_constants_match_legacy() {
        assert_eq!(ABOUT_TO_RETRY_DELAY_MS, 1000);
        assert_eq!(SHOW_PASTE_PROMPT_DELAY_MS, 3000);
        assert_eq!(URL_COPIED_RESET_MS, 2000);
        assert_eq!(SETUP_TOKEN_AUTO_EXIT_MS, 500);
        assert_eq!(SETUP_TOKEN_EXPIRES_IN_SECS, 365 * 24 * 60 * 60);
        assert_eq!(PASTE_HERE_MSG, "Paste code here if prompted > ");
    }

    #[test]
    fn text_input_columns_subtract_the_prompt() {
        assert_eq!(text_input_columns(100), 100 - PASTE_HERE_MSG.len() - 1);
        assert_eq!(text_input_columns(10), 0);
        assert_eq!(
            base_url_input_columns(100),
            (100 - PASTE_HERE_MSG.len() - 1) - 12
        );
        assert_eq!(base_url_input_columns(40), 20);
    }

    // --- console OAuth driver: paste fallback / banner / retry / screens ---

    fn console_driver() -> ConsoleOAuthDriver {
        ConsoleOAuthDriver::new(FlowMode::Login, Some(ForceLoginMethod::Console))
    }

    /// Start the flow and deliver the service's URL callback, asserting the
    /// start request is exactly one command (nothing is ever launched here).
    fn opened(driver: &mut ConsoleOAuthDriver) -> Vec<FlowCommand> {
        assert_eq!(driver.start().len(), 1, "one browser login per attempt");
        driver.browser_opened("https://auth.example/cb")
    }

    #[test]
    fn driver_mounts_at_legacy_state_and_banner() {
        let d = ConsoleOAuthDriver::new(FlowMode::Login, None);
        assert_eq!(d.status(), &OAuthStatus::ProviderSelect);
        assert_eq!(d.banner(), None);
        assert!(!d.login_with_claude_ai());

        let d = ConsoleOAuthDriver::new(FlowMode::Login, Some(ForceLoginMethod::ClaudeAi));
        assert_eq!(d.status(), &OAuthStatus::ReadyToStart);
        assert_eq!(
            d.banner(),
            Some("Login method pre-selected: Subscription Plan (Claude Pro/Max)")
        );
        assert!(d.login_with_claude_ai());

        let d = ConsoleOAuthDriver::new(FlowMode::SetupToken, None);
        assert_eq!(d.status(), &OAuthStatus::ReadyToStart);
        assert!(d.login_with_claude_ai(), "setup-token uses Claude AI auth");
        assert_eq!(d.banner(), None);
    }

    #[test]
    fn start_requests_one_browser_login_per_attempt() {
        let mut d = console_driver();
        assert_eq!(
            d.start(),
            vec![FlowCommand::StartBrowserLogin(BrowserLoginRequest {
                login_with_claude_ai: false,
                inference_only: false,
                expires_in_secs: None,
            })]
        );
        assert!(d.start().is_empty(), "a second render must not relaunch");

        let mut setup = ConsoleOAuthDriver::new(FlowMode::SetupToken, None);
        assert_eq!(
            setup.start(),
            vec![FlowCommand::StartBrowserLogin(BrowserLoginRequest {
                login_with_claude_ai: true,
                inference_only: true,
                expires_in_secs: Some(SETUP_TOKEN_EXPIRES_IN_SECS),
            })]
        );
    }

    #[test]
    fn browser_opened_reports_the_url_it_would_open_and_arms_the_prompt() {
        let mut d = console_driver();
        assert_eq!(
            opened(&mut d),
            vec![
                FlowCommand::OpenUrl("https://auth.example/cb".to_owned()),
                FlowCommand::ArmPastePrompt,
            ]
        );
        assert_eq!(d.status(), &waiting());
        assert!(!d.show_paste_prompt(), "the prompt waits for its timer");
    }

    #[test]
    fn waiting_screen_before_the_paste_prompt_shows_banner_and_open_text() {
        let mut d = console_driver();
        opened(&mut d);
        assert_eq!(
            d.screen(""),
            vec![
                "Login method pre-selected: API Usage Billing (Anthropic Console)".to_owned(),
                "Opening browser to sign in…".to_owned(),
            ]
        );

        let mut unforced = ConsoleOAuthDriver::new(FlowMode::SetupToken, None);
        opened(&mut unforced);
        assert_eq!(
            unforced.screen(""),
            vec!["Opening browser to sign in…".to_owned()]
        );
    }

    #[test]
    fn waiting_screen_after_the_paste_prompt_shows_fallback_url_and_masked_input() {
        let mut d = console_driver();
        opened(&mut d);
        d.paste_prompt_due();
        assert_eq!(
            d.screen(""),
            vec![
                "Browser didn't open? Use the url below to sign in (c to copy)".to_owned(),
                "https://auth.example/cb".to_owned(),
                "Login method pre-selected: API Usage Billing (Anthropic Console)".to_owned(),
                "Paste code here if prompted > ".to_owned(),
            ]
        );
        assert_eq!(
            d.screen("abc"),
            vec![
                "Browser didn't open? Use the url below to sign in (c to copy)".to_owned(),
                "https://auth.example/cb".to_owned(),
                "Login method pre-selected: API Usage Billing (Anthropic Console)".to_owned(),
                "Paste code here if prompted > ***".to_owned(),
            ]
        );
    }

    #[test]
    fn paste_fallback_lines_match_legacy_bytes() {
        assert_eq!(
            paste_fallback_lines("https://auth.example/cb", false),
            vec![
                "Browser didn't open? Use the url below to sign in (c to copy)".to_owned(),
                "https://auth.example/cb".to_owned(),
            ]
        );
        assert_eq!(
            paste_fallback_lines("https://auth.example/cb", true),
            vec![
                "Browser didn't open? Use the url below to sign in (Copied!)".to_owned(),
                "https://auth.example/cb".to_owned(),
            ]
        );
    }

    #[test]
    fn copy_key_reports_the_url_once_and_resets_the_indicator() {
        let mut d = console_driver();
        opened(&mut d);
        assert!(d.on_input("c").is_empty(), "no prompt yet, no copy");
        d.paste_prompt_due();
        assert_eq!(
            d.on_input("c"),
            vec![
                FlowCommand::CopyUrl("https://auth.example/cb".to_owned()),
                FlowCommand::ArmUrlCopiedReset,
            ]
        );
        assert!(d.url_copied());
        assert!(d.on_input("c").is_empty(), "the indicator is already lit");
        assert_eq!(
            d.screen("")[0],
            "Browser didn't open? Use the url below to sign in (Copied!)"
        );
        d.url_copied_reset();
        assert!(!d.url_copied());
        assert_eq!(
            d.screen("")[0],
            "Browser didn't open? Use the url below to sign in (c to copy)"
        );
        assert!(d.on_input("x").is_empty());
    }

    #[test]
    fn pasted_code_fallback_hands_a_valid_code_to_the_exchange_service() {
        let mut d = console_driver();
        opened(&mut d);
        d.paste_prompt_due();
        assert_eq!(
            d.submit_code("abc-123#state-9"),
            vec![FlowCommand::SubmitManualCode {
                code: "abc-123".to_owned(),
                state: "state-9".to_owned(),
            }]
        );
        assert_eq!(d.status(), &waiting(), "legacy stays on the waiting screen");
    }

    #[test]
    fn invalid_paste_errors_and_enter_retries_the_wait() {
        let mut d = console_driver();
        opened(&mut d);
        d.paste_prompt_due();
        assert!(d.submit_code("junk").is_empty());
        assert_eq!(
            d.screen(""),
            vec![
                "OAuth error: Invalid code. Please make sure the full code was copied".to_owned(),
                "Press Enter to retry.".to_owned(),
            ]
        );
        assert_eq!(d.confirm(), vec![FlowCommand::ArmRetry]);
        assert!(matches!(d.status(), OAuthStatus::AboutToRetry { .. }));
        assert_eq!(d.screen(""), vec!["Retrying…".to_owned()]);
        d.retry_timer();
        assert_eq!(d.status(), &waiting());
        // The paste prompt never resets once shown: legacy leaves the flag.
        assert!(d.show_paste_prompt());
    }

    #[test]
    fn failed_login_retries_through_idle_and_can_relaunch() {
        let mut d = console_driver();
        opened(&mut d);
        d.failed("connection refused".to_owned());
        assert_eq!(
            d.screen(""),
            vec![
                "OAuth error: connection refused".to_owned(),
                "Press Enter to retry.".to_owned(),
            ]
        );
        assert_eq!(
            d.status(),
            &OAuthStatus::Error {
                message: "connection refused".to_owned(),
                retry: Some(Box::new(OAuthStatus::Idle)),
            }
        );
        assert_eq!(d.confirm(), vec![FlowCommand::ArmRetry]);
        d.retry_timer();
        assert_eq!(d.status(), &OAuthStatus::Idle);
        d.select_method(LoginMethodSelect::Console);
        assert_eq!(d.status(), &OAuthStatus::ReadyToStart);
        assert_eq!(
            d.start().len(),
            1,
            "the retry can ask for the browser login again"
        );
    }

    #[test]
    fn setup_token_failure_retries_at_ready_to_start() {
        let mut d = ConsoleOAuthDriver::new(FlowMode::SetupToken, None);
        d.failed(token_exchange_error_message("Token exchange failed: 500"));
        assert_eq!(
            d.screen(""),
            vec![
                "OAuth error: Failed to exchange authorization code for access token. Please try again."
                    .to_owned(),
                "Press Enter to retry.".to_owned(),
            ]
        );
        assert_eq!(
            d.status(),
            &OAuthStatus::Error {
                message: TOKEN_EXCHANGE_FAILED_MESSAGE.to_owned(),
                retry: Some(Box::new(OAuthStatus::ReadyToStart)),
            }
        );
    }

    #[test]
    fn login_success_screen_and_enter_finish() {
        let mut d = console_driver();
        opened(&mut d);
        let _ = d.succeeded(None);
        assert_eq!(
            d.screen(""),
            vec!["Login successful. Press Enter to continue…".to_owned()]
        );
        assert_eq!(d.confirm(), vec![FlowCommand::Done]);

        let mut greeter = console_driver();
        greeter.set_account_email(Some("dev@example.com".to_owned()));
        let _ = greeter.succeeded(None);
        assert_eq!(
            greeter.screen(""),
            vec![
                "Logged in as dev@example.com".to_owned(),
                "Login successful. Press Enter to continue…".to_owned(),
            ]
        );
    }

    #[test]
    fn setup_token_success_screen_carries_the_token_and_auto_exits() {
        let mut d = ConsoleOAuthDriver::new(FlowMode::SetupToken, None);
        assert_eq!(
            d.succeeded(Some("sk-ant-oat-1".to_owned())),
            vec![FlowCommand::ArmAutoExit]
        );
        assert_eq!(
            d.screen(""),
            vec![
                "✓ Long-lived authentication token created successfully!".to_owned(),
                "Your OAuth token (valid for 1 year):".to_owned(),
                "sk-ant-oat-1".to_owned(),
                "Store this token securely. You won't be able to see it again.".to_owned(),
                "Use this token by setting: export CLAUDE_CODE_OAUTH_TOKEN=<token>".to_owned(),
            ]
        );
        assert!(d.confirm().is_empty(), "setup-token never waits for Enter");
        assert_eq!(d.auto_exit_timer(), vec![FlowCommand::Done]);
    }

    #[test]
    fn setup_token_success_without_a_token_uses_the_continue_screen() {
        let mut d = ConsoleOAuthDriver::new(FlowMode::SetupToken, None);
        let _ = d.succeeded(None);
        assert_eq!(
            d.screen(""),
            vec!["Login successful. Press Enter to continue…".to_owned()]
        );
        assert!(d.auto_exit_timer().is_empty());
    }

    #[test]
    fn screen_says_nothing_for_states_this_module_does_not_render() {
        let d = console_driver();
        assert!(d.screen("").is_empty(), "ready_to_start renders null");
        let mut idle = ConsoleOAuthDriver::new(FlowMode::Login, None);
        idle.failed("boom".to_owned());
        idle.confirm();
        idle.retry_timer();
        assert_eq!(idle.status(), &OAuthStatus::Idle);
        assert!(idle.screen("").is_empty());
    }

    #[test]
    fn host_driven_selection_and_wizard_steps_go_through_the_driver() {
        let mut d = ConsoleOAuthDriver::new(FlowMode::Login, None);
        d.provider_selected("openai:responses");
        assert_eq!(
            d.status(),
            &OAuthStatus::CustomConfig {
                provider: CompatibleApiProvider::OpenAI,
                openai_compat_mode: Some(OpenAICompatMode::Responses),
                step: CustomConfigStep::BaseUrl,
            }
        );
        let mut draft = CustomConfigDraft::default();
        assert_eq!(
            d.submit_custom(&mut draft, "  "),
            Some("兼容地址不能为空".to_owned())
        );
        // The error screen needs Enter + the retry delay before the wizard
        // step is live again (legacy's `submit_custom_config` guard, `:237`).
        assert_eq!(d.confirm(), vec![FlowCommand::ArmRetry]);
        d.retry_timer();
        assert!(
            d.submit_custom(&mut draft, "https://api.example/v1")
                .is_none()
        );
        assert!(d.submit_custom(&mut draft, "sk-1").is_none());
        assert!(d.submit_custom(&mut draft, "gpt-4o-mini").is_none());
        assert_eq!(draft.base_url, "https://api.example/v1");
        assert_eq!(d.status(), &OAuthStatus::Success { token: None });
    }

    // --- host-driven dialog loop (run_login_dialog) ------------------------

    /// A scripted [`LoginDialogHost`]: every closure logs instead of touching a
    /// terminal, so the driver boundary is all a test observes.
    #[derive(Default)]
    struct Script {
        /// `None` is EOF.
        input: std::collections::VecDeque<Option<String>>,
        browser: std::collections::VecDeque<Result<BrowserLoginOutcome, String>>,
        exchange: std::collections::VecDeque<ManualCodeOutcome>,
        prompts: Vec<String>,
        printed: Vec<String>,
        starts: Vec<BrowserLoginRequest>,
        exchanged: Vec<(String, String)>,
        saved: Vec<(
            CompatibleApiProvider,
            Option<OpenAICompatMode>,
            CustomConfigDraft,
        )>,
        copied: Vec<String>,
    }

    impl Script {
        fn inputs(values: &[&str]) -> Self {
            Self {
                input: values
                    .iter()
                    .map(|value| Some((*value).to_owned()))
                    .collect(),
                ..Self::default()
            }
        }

        fn browser(&mut self, outcome: BrowserLoginOutcome) {
            self.browser.push_back(Ok(outcome));
        }

        fn exchange(&mut self, outcome: ManualCodeOutcome) {
            self.exchange.push_back(outcome);
        }

        fn run(
            &mut self,
            mode: FlowMode,
            force: Option<ForceLoginMethod>,
        ) -> Result<String, String> {
            let mut driver = ConsoleOAuthDriver::new(mode, force);
            let Self {
                input,
                browser,
                exchange,
                prompts,
                printed,
                starts,
                exchanged,
                saved,
                copied,
            } = self;
            let mut read_line = |prompt: &str| -> Result<Option<String>, String> {
                prompts.push(prompt.to_owned());
                Ok(input.pop_front().flatten())
            };
            let mut print_line = |line: &str| printed.push(line.to_owned());
            let mut start_browser_login =
                |request: &BrowserLoginRequest| -> Result<BrowserLoginOutcome, String> {
                    starts.push(request.clone());
                    browser
                        .pop_front()
                        .unwrap_or_else(|| Err("no scripted browser outcome".to_owned()))
                };
            let mut exchange_manual_code =
                |code: &str, state: &str| -> Result<ManualCodeOutcome, String> {
                    exchanged.push((code.to_owned(), state.to_owned()));
                    exchange
                        .pop_front()
                        .map(Ok)
                        .unwrap_or_else(|| Err("no scripted exchange outcome".to_owned()))
                };
            let mut save_custom_provider = |provider: CompatibleApiProvider,
                                            openai_compat_mode: Option<OpenAICompatMode>,
                                            draft: &CustomConfigDraft|
             -> Result<(), String> {
                saved.push((provider, openai_compat_mode, draft.clone()));
                Ok(())
            };
            let mut copy_url = |url: &str| copied.push(url.to_owned());
            let mut host = LoginDialogHost {
                read_line: &mut read_line,
                print_line: &mut print_line,
                start_browser_login: &mut start_browser_login,
                exchange_manual_code: &mut exchange_manual_code,
                save_custom_provider: &mut save_custom_provider,
                copy_url: &mut copy_url,
            };
            run_login_dialog(&mut driver, &mut host)
        }
    }

    fn console_login_request() -> BrowserLoginRequest {
        BrowserLoginRequest {
            login_with_claude_ai: false,
            inference_only: false,
            expires_in_secs: None,
        }
    }

    #[test]
    fn dialog_runs_provider_select_and_custom_config_to_success() {
        let mut script = Script::inputs(&[
            "2",                      // openai:chat_completions
            "https://api.example/v1", // base URL
            "sk-test",                // API key
            "gpt-4o-mini",            // model
            "",                       // Enter on the success screen
        ]);
        assert_eq!(
            script.run(FlowMode::Login, None).unwrap(),
            LOGIN_FINISHED_MSG
        );
        assert_eq!(
            script.prompts,
            vec![
                PROVIDER_MENU_PROMPT.to_owned(),
                CUSTOM_BASE_URL_PROMPT.to_owned(),
                CUSTOM_API_KEY_PROMPT.to_owned(),
                CUSTOM_MODEL_PROMPT.to_owned(),
                String::new(),
            ]
        );
        assert_eq!(script.printed[0], LOGIN_INTRO_MSG);
        assert!(script.printed.contains(&PROVIDER_MENU[0].to_owned()));
        assert!(
            script
                .printed
                .contains(&CUSTOM_PROVIDER_SAVED_MSG.to_owned())
        );
        assert!(script.printed.contains(&LOGIN_SUCCESS_MSG.to_owned()));
        assert_eq!(
            script.saved,
            vec![(
                CompatibleApiProvider::OpenAI,
                Some(OpenAICompatMode::ChatCompletions),
                CustomConfigDraft {
                    base_url: "https://api.example/v1".to_owned(),
                    api_key: "sk-test".to_owned(),
                    model: "gpt-4o-mini".to_owned(),
                },
            )]
        );
        assert!(
            script.starts.is_empty(),
            "the compatible-API wizard never starts a browser login"
        );
    }

    #[test]
    fn dialog_retries_a_failed_browser_login_through_idle() {
        let mut script = Script::inputs(&[
            "",  // Enter on ready_to_start
            "",  // Enter on the error screen
            "2", // idle: API Usage Billing (Console)
            "",  // Enter on ready_to_start again
            "",  // Enter on the success screen
        ]);
        script.browser(BrowserLoginOutcome::Failed {
            message: "connection refused".to_owned(),
        });
        script.browser(BrowserLoginOutcome::Succeeded { access_token: None });
        assert_eq!(
            script
                .run(FlowMode::Login, Some(ForceLoginMethod::Console))
                .unwrap(),
            LOGIN_FINISHED_MSG
        );
        assert_eq!(
            script.starts,
            vec![console_login_request(), console_login_request()],
            "the retry asks for the browser login again"
        );
        assert_eq!(
            script.prompts,
            vec![
                READY_PROMPT.to_owned(),
                String::new(),
                IDLE_MENU_PROMPT.to_owned(),
                READY_PROMPT.to_owned(),
                String::new(),
            ],
            "ready -> error -> idle -> ready -> success, in that order"
        );
        assert!(
            script
                .printed
                .contains(&format!("{ERROR_PREFIX}connection refused"))
        );
        assert!(script.printed.contains(&RETRY_HINT_MSG.to_owned()));
        assert!(script.printed.contains(&RETRYING_MSG.to_owned()));
        assert!(script.printed.contains(&IDLE_MENU[0].to_owned()));
        assert!(script.saved.is_empty());
    }

    #[test]
    fn dialog_waits_for_a_pasted_code_and_completes() {
        let mut script = Script::inputs(&[
            "",                // Enter on ready_to_start
            "abc-123#state-9", // the paste
            "",                // Enter on the success screen
        ]);
        script.browser(BrowserLoginOutcome::WaitingForCode {
            url: "https://auth.example/cb".to_owned(),
        });
        script.exchange(ManualCodeOutcome::Succeeded { access_token: None });
        assert_eq!(
            script
                .run(FlowMode::Login, Some(ForceLoginMethod::Console))
                .unwrap(),
            LOGIN_FINISHED_MSG
        );
        assert_eq!(
            script.exchanged,
            vec![("abc-123".to_owned(), "state-9".to_owned())]
        );
        assert!(
            script.printed.contains(
                &"Browser didn't open? Use the url below to sign in (c to copy)".to_owned()
            )
        );
        assert!(
            script
                .printed
                .contains(&"https://auth.example/cb".to_owned())
        );
        assert!(script.prompts.contains(&PASTE_HERE_MSG.to_owned()));
        assert_eq!(script.printed.last(), Some(&LOGIN_SUCCESS_MSG.to_owned()));
    }

    #[test]
    fn dialog_retries_a_malformed_paste_on_the_waiting_screen() {
        let mut script = Script::inputs(&[
            "",      // Enter on ready_to_start
            "junk",  // malformed paste
            "",      // Enter on the error screen
            "ab#cd", // well-formed paste after the retry
            "",      // Enter on the success screen
        ]);
        script.browser(BrowserLoginOutcome::WaitingForCode {
            url: "https://auth.example/cb".to_owned(),
        });
        script.exchange(ManualCodeOutcome::Succeeded { access_token: None });
        assert_eq!(
            script
                .run(FlowMode::Login, Some(ForceLoginMethod::Console))
                .unwrap(),
            LOGIN_FINISHED_MSG
        );
        assert_eq!(
            script.exchanged,
            vec![("ab".to_owned(), "cd".to_owned())],
            "a malformed paste never reaches the exchange"
        );
        assert!(
            script
                .printed
                .contains(&format!("{ERROR_PREFIX}{INVALID_PASTE_MESSAGE}"))
        );
        assert!(script.printed.contains(&RETRY_HINT_MSG.to_owned()));
        assert!(script.printed.contains(&RETRYING_MSG.to_owned()));
        // The waiting screen renders again after the retry.
        assert_eq!(
            script
                .prompts
                .iter()
                .filter(|prompt| prompt.as_str() == PASTE_HERE_MSG)
                .count(),
            2
        );
    }

    #[test]
    fn dialog_copy_key_copies_the_waiting_url() {
        let mut script = Script::inputs(&[
            "",      // Enter on ready_to_start
            "c",     // the copy key
            "ab#cd", // the paste
            "",      // Enter on the success screen
        ]);
        script.browser(BrowserLoginOutcome::WaitingForCode {
            url: "https://auth.example/cb".to_owned(),
        });
        script.exchange(ManualCodeOutcome::Succeeded { access_token: None });
        assert_eq!(
            script
                .run(FlowMode::Login, Some(ForceLoginMethod::Console))
                .unwrap(),
            LOGIN_FINISHED_MSG
        );
        assert_eq!(script.copied, vec!["https://auth.example/cb".to_owned()]);
        assert_eq!(
            script.exchanged,
            vec![("ab".to_owned(), "cd".to_owned())],
            "the copy key is not a pasted code"
        );
    }

    #[test]
    fn dialog_reports_the_friendly_copy_for_a_token_exchange_failure() {
        let mut script = Script::inputs(&[
            "", // Enter on ready_to_start
            "ab#cd", "", // Enter on the error screen, then EOF interrupts
        ]);
        script.browser(BrowserLoginOutcome::WaitingForCode {
            url: "https://auth.example/cb".to_owned(),
        });
        script.exchange(ManualCodeOutcome::Failed {
            message: "Token exchange failed: 500".to_owned(),
        });
        assert_eq!(
            script
                .run(FlowMode::Login, Some(ForceLoginMethod::Console))
                .unwrap(),
            LOGIN_INTERRUPTED_MSG
        );
        assert!(
            script
                .printed
                .contains(&format!("{ERROR_PREFIX}{TOKEN_EXCHANGE_FAILED_MESSAGE}"))
        );
    }

    #[test]
    fn dialog_platform_setup_returns_to_the_idle_menu() {
        let mut script = Script::inputs(&[
            "",  // Enter on ready_to_start
            "",  // Enter on the error screen
            "3", // idle: Platform setup
            "",  // Enter on platform_setup
                 // EOF on the idle menu interrupts
        ]);
        script.browser(BrowserLoginOutcome::Failed {
            message: "boom".to_owned(),
        });
        assert_eq!(
            script
                .run(FlowMode::Login, Some(ForceLoginMethod::Console))
                .unwrap(),
            LOGIN_INTERRUPTED_MSG
        );
        assert!(script.printed.contains(&PLATFORM_SETUP_NOTICE.to_owned()));
        assert_eq!(
            script
                .printed
                .iter()
                .filter(|line| line.as_str() == IDLE_MENU[0])
                .count(),
            2,
            "platform_setup returns to the idle screen"
        );
        assert_eq!(
            script.prompts.last().map(String::as_str),
            Some(IDLE_MENU_PROMPT)
        );
    }

    #[test]
    fn dialog_interrupts_on_eof_and_propagates_host_errors() {
        let mut eof = Script::inputs(&[]);
        assert_eq!(
            eof.run(FlowMode::Login, None).unwrap(),
            LOGIN_INTERRUPTED_MSG
        );
        assert_eq!(eof.prompts, vec![PROVIDER_MENU_PROMPT.to_owned()]);

        let mut failing = Script::inputs(&[""]);
        failing
            .browser
            .push_back(Err("OAuth authorization-code exchange failed".to_owned()));
        assert_eq!(
            failing
                .run(FlowMode::Login, Some(ForceLoginMethod::Console))
                .unwrap_err(),
            "OAuth authorization-code exchange failed"
        );
        assert!(!failing.printed.contains(&LOGIN_SUCCESS_MSG.to_owned()));
    }

    #[test]
    fn dialog_reruns_the_rejected_custom_config_step() {
        let mut script = Script::inputs(&[
            "1",                   // anthropic
            "",                    // empty base URL: rejected
            "",                    // Enter on the error screen
            "https://api.example", // base URL again
            "sk-1",                // API key
            "claude-x",            // model
            "",                    // Enter on the success screen
        ]);
        assert_eq!(
            script.run(FlowMode::Login, None).unwrap(),
            LOGIN_FINISHED_MSG
        );
        assert_eq!(
            script
                .prompts
                .iter()
                .filter(|prompt| prompt.as_str() == CUSTOM_BASE_URL_PROMPT)
                .count(),
            2
        );
        assert!(
            script
                .printed
                .contains(&format!("{ERROR_PREFIX}兼容地址不能为空"))
        );
        assert_eq!(
            script.saved,
            vec![(
                CompatibleApiProvider::Anthropic,
                None,
                CustomConfigDraft {
                    base_url: "https://api.example".to_owned(),
                    api_key: "sk-1".to_owned(),
                    model: "claude-x".to_owned(),
                },
            )]
        );
    }

    // --- the production seam (auth::interactive_login → the dialog) --------

    /// The error `auth::manual_login_capture`'s exchange actually returns: its
    /// own `.context("OAuth authorization-code exchange failed")` over whichever
    /// sentence the token endpoint produced (`rust/auth.rs:1944`, `:1955`). Built
    /// here through the same `anyhow` context so the chain shape under test is
    /// the production one.
    fn exchange_failed(inner: &str) -> anyhow::Error {
        // `anyhow::Error::context` is inherent, so no `Context` import is needed.
        anyhow::anyhow!(inner.to_owned()).context("OAuth authorization-code exchange failed")
    }

    /// The mount in `commands.rs::run_console_login` hands
    /// `auth::interactive_login`'s `Result` to [`interactive_login_outcome`].
    /// A success becomes the dialog's `Succeeded` with **no** token: login mode
    /// installs tokens inside `auth.rs` (`installOAuthTokens`, `:393`), and the
    /// legacy success screen for login mode renders without one (`:398-400`).
    #[test]
    fn production_login_success_maps_to_a_tokenless_dialog_success() {
        let outcome = interactive_login_outcome(Ok(()));
        assert_eq!(
            outcome,
            BrowserLoginOutcome::Succeeded { access_token: None }
        );
        let mut driver = console_driver();
        let _ = driver.start();
        let _ = driver.browser_opened("https://auth.example/cb");
        if let BrowserLoginOutcome::Succeeded { access_token } = outcome {
            let _ = driver.succeeded(access_token);
        }
        assert_eq!(driver.status(), &OAuthStatus::Success { token: None });
        assert_eq!(
            driver.screen(""),
            vec![LOGIN_SUCCESS_MSG.to_owned()],
            "login mode greets without a token, legacy `:806`"
        );
        assert_eq!(driver.confirm(), vec![FlowCommand::Done]);
    }

    /// A failure keeps the whole anyhow chain, not just the outermost context,
    /// so legacy's `Token exchange failed` sentence survives: `auth.rs` wraps
    /// the server's `error_description` under its own context, and the dialog's
    /// friendly-copy branch keys on the inner text (`:365-372`).
    #[test]
    fn production_login_failure_keeps_the_chain_for_the_friendly_copy() {
        let error = exchange_failed("Token exchange failed (400): invalid_grant");
        let outcome = interactive_login_outcome(Err(error));
        let BrowserLoginOutcome::Failed { message } = &outcome else {
            panic!("a failed exchange must map to the error screen, got {outcome:?}");
        };
        assert!(
            message.contains("Token exchange failed"),
            "the inner sentence must survive: {message}"
        );
        assert!(
            message.starts_with("OAuth authorization-code exchange failed"),
            "the outer context is the dialog's headline: {message}"
        );

        // The driver, not the host, performs the classification.
        let mut driver = console_driver();
        let _ = driver.start();
        let _ = driver.browser_opened("https://auth.example/cb");
        driver.failed(token_exchange_error_message(message));
        assert_eq!(
            driver.screen(""),
            vec![
                format!("{ERROR_PREFIX}{TOKEN_EXCHANGE_FAILED_MESSAGE}"),
                RETRY_HINT_MSG.to_owned(),
            ],
            "legacy replaces a `Token exchange failed` message (`:372`)"
        );
    }

    /// The behaviour half of the production-path proof: `auth::interactive_login`'s
    /// outcome injected in place of the real browser and network, with the dialog's
    /// own loop (`run_login_dialog`) driving selection, the start request, the
    /// failure, the retry through `idle`, the second attempt and the Enter that
    /// closes it.
    ///
    /// This pins the path the mount installs, and it is **not** on its own a proof
    /// that `run_console_login` uses it — `run_login_dialog` is already callable
    /// from a test. The other half is a source pin in `commands.rs`:
    /// `run_console_login` must name `run_login_dialog` and must contain no
    /// `OAuthStatus::` arm of its own (reported in
    /// `.loop/windows-align/lanes/L2-commands-patch.md`). The hand-written loop
    /// this replaces diverges on every assertion below: it returns
    /// `LOGIN_FAILED_PREFIX` on the first `Error` instead of rendering
    /// `Retrying…`, never re-asks for the browser login, and never prints
    /// `LOGIN_SUCCESS_MSG` after a real login (it prints
    /// `Login successful. Press Enter to continue...` with three dots).
    #[test]
    fn production_seam_runs_the_dialog_loop_over_an_injected_login() {
        let mut script = Script::inputs(&[
            "",  // Enter on ready_to_start
            "",  // Enter on the error screen
            "2", // idle: API Usage Billing (Console)
            "",  // Enter on ready_to_start again
            "",  // Enter on the success screen
        ]);
        // First attempt fails exactly as `interactive_login_outcome` reports it;
        // the second succeeds.
        script.browser(interactive_login_outcome(Err(exchange_failed(
            "connection refused",
        ))));
        script.browser(interactive_login_outcome(Ok(())));

        assert_eq!(
            script
                .run(FlowMode::Login, Some(ForceLoginMethod::Console))
                .unwrap(),
            LOGIN_FINISHED_MSG
        );
        assert_eq!(
            script.starts,
            vec![console_login_request(), console_login_request()],
            "the retry re-asks for the browser login through the same seam"
        );
        // The whole chain is the headline; legacy's `Token exchange failed`
        // rewrite does not apply to a message without that sentence (`:372`).
        assert!(
            script.printed.contains(&format!(
                "{ERROR_PREFIX}OAuth authorization-code exchange failed: connection refused"
            )),
            "printed: {:?}",
            script.printed
        );
        assert!(script.printed.contains(&RETRYING_MSG.to_owned()));
        assert_eq!(script.printed.last(), Some(&LOGIN_SUCCESS_MSG.to_owned()));
    }

    // --- T3-B: first-run onboarding wizard ------------------------------
    //
    // Every expected line below is copied from the ConPTY capture
    // `.loop/parity-loop/probes/tui/onboard-walk.legacy.txt` (100x30, fresh
    // config, dead provider). The wizard panel is the part below
    // `WelcomeV2`'s logo header, which is the main-screen branding surface
    // and not this lane's.

    fn onboarding() -> OnboardingWizard {
        OnboardingWizard::new("dark")
    }

    #[test]
    fn onboarding_theme_screen_matches_the_legacy_frame() {
        let lines = onboarding().screen(100);
        let head = [
            " Let's get started.",
            "",
            " Choose the text style that looks best with your terminal",
            " To change this later, run /theme",
            "",
            " ❯ 1. Dark mode ✔",
            "   2. Light mode",
            "   3. Dark mode (colorblind-friendly)",
            "   4. Light mode (colorblind-friendly)",
            "   5. Dark mode (ANSI colors only)",
            "   6. Light mode (ANSI colors only)",
            "",
        ];
        for (index, want) in head.iter().enumerate() {
            assert_eq!(lines[index], *want, "line {index}");
        }
        // The captured rule is 99 visible chars: one margin space + 98 `╌`
        // at 100 columns (`onboard-walk.legacy.txt`, `theme` frame).
        let rule = format!(" {}", "╌".repeat(98));
        assert_eq!(lines[12], rule);
        assert_eq!(lines[13], "  1  function greet() {");
        assert_eq!(lines[14], "  2 -  console.log(\"Hello, World!\");");
        assert_eq!(lines[15], "  2 +  console.log(\"Hello, Claude!\");");
        assert_eq!(lines[16], "  3  }");
        assert_eq!(lines[17], rule);
        assert_eq!(
            lines[18],
            "  Syntax theme: Monokai Extended (ctrl+t to disable)"
        );
        assert_eq!(lines.len(), 19);
    }

    #[test]
    fn onboarding_theme_focus_moves_the_preview_not_the_tick() {
        let mut wizard = onboarding();
        assert!(wizard.handle_key(OnboardingKey::Next));
        let lines = wizard.screen(100);
        // Captured `theme-down` frame: the tick stays on the persisted row,
        // the pointer moves, and the syntax theme follows the preview.
        assert_eq!(lines[5], "   1. Dark mode ✔");
        assert_eq!(lines[6], " ❯ 2. Light mode");
        assert_eq!(lines[18], "  Syntax theme: GitHub (ctrl+t to disable)");
    }

    #[test]
    fn provider_only_starts_at_the_api_format_page() {
        let wizard = onboarding().with_provider_stage();
        assert_eq!(wizard.stage(), OnboardingStage::Provider);
        assert_eq!(wizard.screen(100)[0], " Select Model API Format");
    }

    #[test]
    fn onboarding_provider_screen_matches_the_legacy_frame() {
        let mut wizard = onboarding();
        assert!(wizard.handle_key(OnboardingKey::Accept));
        assert_eq!(wizard.stage(), OnboardingStage::Provider);
        let lines = wizard.screen(100);
        let expected = [
            " Select Model API Format",
            "",
            " Claude Code internally maintains the Anthropic Messages protocol. For OpenAI-compatible endpoints,",
            " you can route those internal Messages requests through either Chat Completions or Responses and",
            " convert the return stream back into Messages events. Gemini uses a native adapter that maps",
            " Anthropic Messages semantics onto the Gemini API.",
            "",
            " ❯ 1. Anthropic-like API · Use the interface compatible with `/v1/messages` directly.",
            "   2. OpenAI-like API · Convert Anthropic Messages to Chat Completions",
            "   3. OpenAI Responses-like API · Convert Anthropic Messages to Responses",
            "   4. Gemini API · Convert Anthropic Messages to native Gemini streaming",
        ];
        assert_eq!(lines, expected);
        assert!(wizard.handle_key(OnboardingKey::Next));
        assert_eq!(
            wizard.screen(100)[8],
            " ❯ 2. OpenAI-like API · Convert Anthropic Messages to Chat Completions"
        );
    }

    #[test]
    fn onboarding_custom_base_url_frame_matches_the_legacy_frame() {
        let mut wizard = onboarding();
        wizard.handle_key(OnboardingKey::Accept); // theme
        wizard.handle_key(OnboardingKey::Accept); // provider: anthropic
        assert_eq!(wizard.stage(), OnboardingStage::Custom);
        let expected = [
            " Configure compatible interfaces",
            "",
            " Current selection: Anthropic Messages compatible format",
            "",
            " Enter the Anthropic Messages compatible base URL:",
            "",
            // The field is empty because startup deleted ANTHROPIC_BASE_URL
            // (`managedEnv.ts:204-213`), and the path suffix follows it.
            " http(s)://your-anthropic-compatible-endpoint.example.com/v1/messages",
            "",
            " Press Enter to save the current item and continue.",
        ];
        assert_eq!(wizard.screen(100), expected);
    }

    #[test]
    fn onboarding_api_key_masks_and_model_keeps_its_placeholder() {
        let mut wizard = onboarding();
        wizard.handle_key(OnboardingKey::Accept);
        wizard.handle_key(OnboardingKey::Accept);
        for character in "http://127.0.0.1:9".chars() {
            wizard.handle_key(OnboardingKey::Char(character));
        }
        assert_eq!(wizard.screen(100)[6], " http://127.0.0.1:9/v1/messages");
        wizard.handle_key(OnboardingKey::Accept);
        assert_eq!(wizard.stage(), OnboardingStage::Custom);
        assert_eq!(wizard.screen(100)[4], " Input Anthropic API Key:");
        assert_eq!(wizard.screen(100)[6], " sk-...");

        for character in "sk-ant-walk-key".chars() {
            wizard.handle_key(OnboardingKey::Char(character));
        }
        // `mask="*"` (`ConsoleOAuthFlow.tsx:589`): one `*` per character.
        assert_eq!(
            wizard.screen(100)[6],
            format!(" {}", "*".repeat("sk-ant-walk-key".chars().count()))
        );
        wizard.handle_key(OnboardingKey::Accept);
        assert_eq!(wizard.screen(100)[4], " Enter the default model name:");
        assert_eq!(wizard.screen(100)[6], " claude-3-5-sonnet-latest");
    }

    #[test]
    fn onboarding_empty_value_shows_the_legacy_error_and_retries_the_step() {
        let mut wizard = onboarding();
        wizard.handle_key(OnboardingKey::Accept);
        wizard.handle_key(OnboardingKey::Accept);
        wizard.handle_key(OnboardingKey::Accept); // empty baseURL
        assert_eq!(
            wizard.screen(100),
            vec![
                "OAuth error: 兼容地址不能为空".to_owned(),
                "Press Enter to retry.".to_owned(),
            ]
        );
        wizard.handle_key(OnboardingKey::Accept); // Enter retries the same step
        assert_eq!(
            wizard.screen(100)[4],
            " Enter the Anthropic Messages compatible base URL:"
        );
    }

    #[test]
    fn onboarding_completes_and_reports_the_answers() {
        let mut wizard = onboarding();
        wizard.handle_key(OnboardingKey::Accept);
        wizard.handle_key(OnboardingKey::Accept);
        for character in "http://127.0.0.1:9".chars() {
            wizard.handle_key(OnboardingKey::Char(character));
        }
        wizard.handle_key(OnboardingKey::Accept);
        for character in "sk-ant-walk-key".chars() {
            wizard.handle_key(OnboardingKey::Char(character));
        }
        wizard.handle_key(OnboardingKey::Accept);
        for character in "claude-3-5-sonnet-latest".chars() {
            wizard.handle_key(OnboardingKey::Char(character));
        }
        wizard.handle_key(OnboardingKey::Accept);

        assert_eq!(wizard.stage(), OnboardingStage::Success);
        assert_eq!(
            wizard.screen(100),
            vec!["Login successful. Press Enter to continue…".to_owned()]
        );
        let outcome = wizard.outcome().expect("completed wizard");
        assert_eq!(outcome.theme, "dark");
        assert_eq!(outcome.provider, CompatibleApiProvider::Anthropic);
        assert_eq!(outcome.openai_compat_mode, None);
        assert_eq!(
            outcome.draft,
            CustomConfigDraft {
                base_url: "http://127.0.0.1:9".to_owned(),
                api_key: "sk-ant-walk-key".to_owned(),
                model: "claude-3-5-sonnet-latest".to_owned(),
            }
        );
        assert_eq!(
            onboarding_runtime_env(&outcome),
            [
                ("ANTHROPIC_BASE_URL", "http://127.0.0.1:9".to_owned()),
                ("DOGE_API_KEY", "sk-ant-walk-key".to_owned()),
                ("ANTHROPIC_MODEL", "claude-3-5-sonnet-latest".to_owned()),
            ]
        );
    }

    #[test]
    fn onboarding_writes_match_the_captured_legacy_documents() {
        let outcome = OnboardingOutcome {
            theme: "light".to_owned(),
            provider: CompatibleApiProvider::Anthropic,
            openai_compat_mode: None,
            draft: CustomConfigDraft {
                base_url: "http://127.0.0.1:9".to_owned(),
                api_key: "sk-ant-walk-key".to_owned(),
                model: "claude-3-5-sonnet-latest".to_owned(),
            },
        };
        let current_global = serde_json::json!({
            "theme": "dark",
            "customApiKeyResponses": { "approved": [], "rejected": [] },
        });
        let writes = onboarding_writes(&outcome, &current_global, "0.1.0");
        // Captured `.claude.json` (onboard-walk.legacy.config.json), plus the
        // completion marker `completeOnboarding` writes.
        assert_eq!(writes.config_patch["theme"], serde_json::json!("light"));
        assert_eq!(
            writes.config_patch["hasCompletedOnboarding"],
            serde_json::json!(true)
        );
        assert_eq!(
            writes.config_patch["lastOnboardingVersion"],
            serde_json::json!("0.1.0")
        );
        assert_eq!(
            writes.config_patch["currentCustomApiProviderId"],
            serde_json::json!("provider-1-oauth")
        );
        assert_eq!(
            writes.config_patch["customApiProviders"],
            serde_json::json!([{
                "id": "provider-1-oauth",
                "name": "Provider 1",
                "provider": "anthropic",
                "baseURL": "http://127.0.0.1:9",
                "model": "claude-3-5-sonnet-latest",
                "savedModels": ["claude-3-5-sonnet-latest"],
            }])
        );
        assert_eq!(
            writes.config_patch["customApiKeyResponses"],
            serde_json::json!({ "approved": ["sk-ant-walk-key"], "rejected": [] }),
            "the secret stays OUT of the provider entry but its fingerprint is approved"
        );
        // Rust-native mirror so the resolver actually picks the new endpoint.
        assert_eq!(
            writes.config_patch["providers"],
            serde_json::json!([{
                "id": "provider-1-oauth",
                "name": "Provider 1",
                "api_format": "anthropic",
                "provider": "anthropic",
                "base_url": "http://127.0.0.1:9",
                "model": "claude-3-5-sonnet-latest",
                "saved_models": ["claude-3-5-sonnet-latest"],
            }])
        );
        assert_eq!(
            writes.config_patch["current_provider_id"],
            serde_json::json!("provider-1-oauth")
        );
        // Captured `.credentials.json` verbatim.
        assert_eq!(
            writes.credentials_document,
            serde_json::json!({
                "customApiEndpoint": {
                    "currentProviderId": "provider-1-oauth",
                    "providers": [{
                        "id": "provider-1-oauth",
                        "name": "Provider 1",
                        "provider": "anthropic",
                        "baseURL": "http://127.0.0.1:9",
                        "apiKey": "sk-ant-walk-key",
                        "model": "claude-3-5-sonnet-latest",
                        "savedModels": ["claude-3-5-sonnet-latest"],
                    }],
                },
            })
        );
    }

    #[test]
    fn onboarding_openai_rows_change_the_form_labels_and_suffix() {
        let mut wizard = onboarding();
        wizard.handle_key(OnboardingKey::Accept);
        assert!(wizard.handle_key(OnboardingKey::Next)); // OpenAI-like
        assert!(wizard.handle_key(OnboardingKey::Accept));
        let lines = wizard.screen(100);
        assert_eq!(
            lines[2],
            " Current selection: OpenAI Chat Completions compatible format"
        );
        assert_eq!(
            lines[4],
            " Enter the OpenAI Chat Completions compatible base URL:"
        );
        assert_eq!(
            lines[6],
            " http(s)://your-openai-compatible-endpoint.example.com/v1/chat/completions"
        );
        assert!(wizard.handle_key(OnboardingKey::Accept)); // reject empty
        assert!(wizard.handle_key(OnboardingKey::Accept)); // retry
        for character in "http://127.0.0.1:9/v1".chars() {
            wizard.handle_key(OnboardingKey::Char(character));
        }
        wizard.handle_key(OnboardingKey::Accept);
        assert_eq!(wizard.screen(100)[4], " Input OpenAI API Key:");
    }

    #[test]
    fn onboarding_cancels_on_interrupt() {
        let mut wizard = onboarding();
        assert!(wizard.handle_key(OnboardingKey::Interrupt));
        assert_eq!(wizard.stage(), OnboardingStage::Cancelled);
        assert!(wizard.outcome().is_none());
        assert!(wizard.screen(100).is_empty());
    }
}
