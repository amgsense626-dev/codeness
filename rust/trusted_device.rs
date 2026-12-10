//! `src/bridge/trustedDevice.ts` — trusted-device token source for bridge
//! (remote-control) sessions.
//!
//! ## Reachability verdict (re-measured 2026-11-14; the r98 "not wired" note
//! ## was stale and is corrected here)
//!
//! This module is the *policy* half of the port, and it **is now wired**:
//!
//! - `bridge_api.rs:760` declares `BridgeApiDeps::get_trusted_device_token`,
//!   `trusted_device_token_provider` (`bridge_api.rs:795-838`) builds the
//!   live-gate closure, and `get_headers` pushes `X-Trusted-Device-Token` when
//!   it yields a non-empty token — the port of `src/bridge/bridgeApi.ts:84-86`.
//! - The production construction at `main.rs:5155` sets the field to
//!   `bridge_init::trusted_device_token_provider()` (`main.rs:5161`), so the
//!   header is emitted on the live path whenever the session bridge is used.
//! - `trusted_device_token_provider` (`bridge_init.rs:1680-1713`) supplies the
//!   three production inputs: the gate read live from
//!   `~/.claude.json`'s `cachedGrowthBookFeatures`, `std::env::var` for the
//!   shadowing env token, and `~/.claude/.credentials.json` for the stored
//!   token. The gate is consulted on every request, matching
//!   `trustedDevice.ts:43-44`; only the token lookup is memoized.
//!
//! The feature still cannot *start* in this restored build: the session bridge
//! itself is gated on `feature('BRIDGE_MODE')`, which is statically false
//! (`bridge_init.rs:501`), and the token gate
//! `tengu_sessions_elevated_auth_enforcement` (`trustedDevice.ts:33`) defaults
//! **false** in the GrowthBook cache. That is a runtime-gate fact about the
//! host, not a missing caller in this module — the wiring chain above is
//! complete, and the two seams it connects (`token_for_request`,
//! `decide_enrollment`) are the ones exercised by this file's tests.
//!
//! ## Deliberate scope reduction
//!
//! The brief asked to port "the PURE, independently-testable part (token
//! parse/format/expiry)". There is no such code here to port. Measured against
//! all 210 lines of `src/bridge/trustedDevice.ts` (read in full): the token is
//! `string | undefined` end to end (`:45-59`), it is written to secure storage
//! verbatim (`:190`), and it is copied into a header verbatim
//! (`src/bridge/bridgeApi.ts:86`). The file never parses it, never reads an `exp`
//! claim, and never compares a timestamp; the 90-day rolling expiry (`:27`) is
//! entirely server-owned. Implementing a decoder here would be invented parity —
//! the "round-trip" of a token this module does not transform is a tautology.
//!
//! `lifecycle.rs:2751 decode_jwt_payload` and `lifecycle.rs:2587
//! decode_work_secret` were checked and are NOT used: the former is the
//! `header.payload.signature` + `session_ingress_` prefix decoder for JWTs
//! (`decodeJwtPayload`, `lifecycle.rs:2745-2764`), and a trusted-device token has
//! no established JWT shape. Feeding one through it would fabricate structure the
//! server never promised.
//!
//! What *is* genuinely pure and load-bearing — and therefore ported — is the
//! precedence order, the truthiness traps, the gate coupling, the enrollment
//! decision cascade, and the memoization contract.

use serde_json::Value;

/// `TRUSTED_DEVICE_GATE` (`trustedDevice.ts:33`).
pub const TRUSTED_DEVICE_GATE: &str = "tengu_sessions_elevated_auth_enforcement";

/// The env var that shadows any stored token (`trustedDevice.ts:47`, `:112`).
pub const TRUSTED_DEVICE_TOKEN_ENV_VAR: &str = "CLAUDE_TRUSTED_DEVICE_TOKEN";

/// The secure-storage key (`trustedDevice.ts:51`, `:79`, `:190`).
pub const TRUSTED_DEVICE_STORAGE_KEY: &str = "trustedDeviceToken";

/// JS truthiness for the two strings legacy tests with a bare `if (...)`.
///
/// Both `:48` (`if (envToken)`) and `:126` (`if (!accessToken)`) are truthiness
/// checks, so the empty string is unset. This is a real trap: an enterprise
/// wrapper exporting `CLAUDE_TRUSTED_DEVICE_TOKEN=""` does *not* shadow the
/// stored token, and does *not* suppress enrollment (`:112` is the same test).
fn js_truthy(value: Option<&str>) -> bool {
    matches!(value, Some(s) if !s.is_empty())
}

/// JS truthiness for a JSON value, for the `data?.trustedDeviceToken` test at
/// `:79`. `null`, `false`, `0`, `0n`, `""` and `undefined` (absent) are falsy;
/// every object and array is truthy, including `[]` and `{}`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_truthy_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Port of the `readStoredToken` *body* (`trustedDevice.ts:45-52`), without its
/// memoization (see [`MemoizedToken`]) and without its storage read (injected as
/// `stored`, the value `getSecureStorage().read()?.trustedDeviceToken` produced).
///
/// Env wins whenever it is set. Legacy reads the env var inside the memo, so a
/// token that arrives in storage later stays invisible for the lifetime of the
/// cache — that ordering lives in [`MemoizedToken::get`], not here.
pub fn read_stored_token(
    env: &dyn Fn(&str) -> Option<String>,
    stored: Option<&str>,
) -> Option<String> {
    let env_token = env(TRUSTED_DEVICE_TOKEN_ENV_VAR);
    if js_truthy(env_token.as_deref()) {
        env_token
    } else {
        stored.map(str::to_owned)
    }
}

/// Port of `getTrustedDeviceToken` (`trustedDevice.ts:54-59`).
///
/// Gate off → `None`, unconditionally, without consulting env or storage. The
/// gate is evaluated live by the caller on every request (`:43-44` says so
/// explicitly: only the storage read is memoized), which is why `gate_enabled` is
/// a parameter rather than part of the cache.
pub fn token_for_request(
    gate_enabled: bool,
    env: &dyn Fn(&str) -> Option<String>,
    stored: Option<&str>,
) -> Option<String> {
    if !gate_enabled {
        return None;
    }
    read_stored_token(env, stored)
}

/// Port of `clearTrustedDeviceTokenCache` (`trustedDevice.ts:61-63`).
///
/// Note what this does *not* check: the gate. `logout.tsx:2` calls it after
/// logout, and a cached token must be dropped whether or not enforcement is on —
/// contrast [`forget_credential`], which returns early when the gate is off.
/// That asymmetry is the whole of `LogoutOutcome.cache_cleared`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_token_cache(cache: &mut MemoizedToken) {
    cache.clear();
}

/// What `clearTrustedDeviceToken` (`trustedDevice.ts:72-87`) does to a storage
/// document.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ForgetOutcome {
    /// `Some(doc)` when `secureStorage.update(doc)` must be called, i.e. when
    /// `:79`'s `if (data?.trustedDeviceToken)` passed. `None` means no write.
    pub storage_write: Option<Value>,
    /// Whether `readStoredToken.cache?.clear?.()` at `:86` runs.
    pub cache_cleared: bool,
    /// Whether the storage read threw (`:83` catch) — best-effort, never
    /// propagated: "don't block login if storage is inaccessible" (`:84`).
    pub read_failed: bool,
}

/// Port of `clearTrustedDeviceToken` (`trustedDevice.ts:72-87`) with the storage
/// read/write injected.
///
/// Three independent behaviours, all pinned:
/// 1. Gate off (`:73-75`) → early return: nothing deleted, **and the memo cache
///    is not cleared either**. The `return` precedes `:86`.
/// 2. A *falsy* stored token (`""`) is not deleted and triggers no write, because
///    `:79` is a truthiness test, not a key-existence test. So a stored empty
///    string survives logout.
/// 3. The cache clear at `:86` is outside the `try`, so it runs even when the
///    read throws.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn forget_credential(gate_enabled: bool, storage: StorageRead) -> ForgetOutcome {
    if !gate_enabled {
        return ForgetOutcome {
            storage_write: None,
            cache_cleared: false,
            read_failed: false,
        };
    }
    match storage {
        StorageRead::Threw => ForgetOutcome {
            storage_write: None,
            cache_cleared: true,
            read_failed: true,
        },
        StorageRead::Value(None) => ForgetOutcome {
            storage_write: None,
            cache_cleared: true,
            read_failed: false,
        },
        StorageRead::Value(Some(mut doc)) => {
            let mut wrote = None;
            // `:79`'s `if (data?.trustedDeviceToken)` is JS truthiness over
            // whatever is stored, not a string check. Upstream the field is typed
            // `string | undefined`, but a corrupt document holding e.g. `0` is
            // falsy and survives, while `123` is truthy and is deleted — so the
            // arm follows the *value*, exactly as legacy does.
            let present = doc
                .get(TRUSTED_DEVICE_STORAGE_KEY)
                .is_some_and(js_truthy_value);
            if present {
                if let Some(map) = doc.as_object_mut() {
                    map.remove(TRUSTED_DEVICE_STORAGE_KEY);
                }
                wrote = Some(doc);
            }
            ForgetOutcome {
                storage_write: wrote,
                cache_cleared: true,
                read_failed: false,
            }
        }
    }
}

/// The shape of `getSecureStorage().read()` as the callers see it: a document,
/// nothing at all, or an exception.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum StorageRead {
    /// Read succeeded. `None` is a falsy result (`data?.` at `:79`, `!storageData`
    /// at `:184`).
    Value(Option<Value>),
    /// The read threw. Legacy swallows this at `:83` and catches it at `:202`.
    Threw,
}

/// Port of `enrollTrustedDevice` (`trustedDevice.ts:98-210`) as a pure decision.
///
/// Legacy is a linear cascade of `return`s, each logging a different reason
/// (`logForDebugging`, `:105`-`:208`). The order is load-bearing: an account with
/// no OAuth token *and* essential-traffic-only set reports "No OAuth token",
/// because `:126` precedes `:135`. A future host must map each arm to the legacy
/// log string verbatim; the arm is named here so the mapping cannot drift
/// silently.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum EnrollmentStep {
    /// `:103-108` — `checkGate_CACHED_OR_BLOCKING` resolved false.
    GateOff,
    /// `:112-117` — env var set, so any enrolled token would be shadowed.
    EnvTokenAlreadySet,
    /// `:126-129` — no OAuth access token.
    NoOauthToken,
    /// `:135-140` — `isEssentialTrafficOnly()` (`src/utils/privacyLevel.ts:34`).
    EssentialTrafficOnly,
    /// `:160-165` — the POST itself threw (timeout, DNS, ≥500 via
    /// `validateStatus: s => s < 500` at `:157`).
    RequestFailed,
    /// `:167-172` — resolved, but with a status `accept_enrollment_status`
    /// rejects. The 200-char response-body slice at `:169` is the host's problem.
    Rejected { status: u16 },
    /// `:175-180` — 200/201 with a missing, non-string, or empty `device_token`.
    MissingDeviceToken,
    /// `:184-189` — storage read returned falsy, so there is nothing to update.
    StorageUnreadable,
    /// `:202-206` — the read threw. Legacy logs "Storage write failed" for this
    /// too, since `:183` sits inside the `try` at `:182`.
    StorageReadThrew,
    /// `:192-197` — `secureStorage.update()` reported `success: false`.
    StorageWriteFailed,
    /// `:198-201` — token persisted and the memo cache invalidated. `token` is
    /// the value `:190` writes under [`TRUSTED_DEVICE_STORAGE_KEY`]; the host must
    /// perform that write, because this function has no storage handle.
    /// `device_id` is the log payload only (`:200`), never used for a decision.
    ///
    /// Warning: `#[derive(Debug)]` prints `token` verbatim. A host that logs this
    /// step for a successful enrollment is logging a credential.
    Enrolled {
        token: String,
        device_id: Option<String>,
    },
}

/// The parts of the HTTP response and storage round that a caller can observe.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EnrollmentResponse<'a> {
    /// `true` when `axios.post` threw (`:160`).
    pub request_failed: bool,
    /// HTTP status, meaningful only when `!request_failed`.
    pub status: u16,
    /// Parsed response body, i.e. `{ device_token?, device_id? }` (`:145-148`).
    /// `Value::Null` models an absent body.
    pub body: Value,
    /// What the second `secureStorage.read()` at `:183` produced.
    pub storage: StorageRead,
    /// `secureStorage.update(..).success` at `:191-192`. Ignored unless a token
    /// was actually persisted.
    pub write_success: bool,
    /// The OAuth access token from `getClaudeAIOAuthTokens()?.accessToken`
    /// (`:125`), as a borrow so the host never has to hand over ownership.
    pub oauth_access_token: Option<&'a str>,
}

impl<'a> EnrollmentResponse<'a> {
    /// A response that got as far as a `200` with a usable body and writable
    /// storage. Test shorthand; not a canned success — every arm stays reachable.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn enrolled(token: &str, device_id: Option<&str>) -> Self {
        Self {
            request_failed: false,
            status: 200,
            body: body_of(Some(token), device_id),
            storage: StorageRead::Value(Some(Value::Object(serde_json::Map::new()))),
            write_success: true,
            oauth_access_token: Some("synthetic-oauth-access-token"),
        }
    }
}

/// Synthesize the `{ device_token, device_id }` response shape (`:145-148`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn body_of(token: Option<&str>, device_id: Option<&str>) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(token) = token {
        map.insert("device_token".into(), Value::String(token.into()));
    }
    if let Some(device_id) = device_id {
        map.insert("device_id".into(), Value::String(device_id.into()));
    }
    Value::Object(map)
}

/// `response.status !== 200 && response.status !== 201` inverted
/// (`trustedDevice.ts:167`).
///
/// Exactly two accepted statuses — so a `204 No Content` from a future server is
/// a hard enrollment failure, not "close enough". Pinned separately from
/// `decide_enrollment` because it is the one predicate here worth reading on its
/// own.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn accept_enrollment_status(status: u16) -> bool {
    status == 200 || status == 201
}

/// The full enrollment decision, in legacy's evaluation order.
///
/// `env` and `essential_traffic_only` are the `:112` and `:135` reads; the gate at
/// `:103` is `checkGate_CACHED_OR_BLOCKING`, which (unlike `isGateEnabled`) also
/// consults the eval-harness overrides (`growthbook.ts:894-902`) — the caller
/// owns that and passes the resolved boolean.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn decide_enrollment(
    gate_enabled: bool,
    env: &dyn Fn(&str) -> Option<String>,
    essential_traffic_only: bool,
    response: &EnrollmentResponse<'_>,
) -> EnrollmentStep {
    if !gate_enabled {
        return EnrollmentStep::GateOff;
    }
    if js_truthy(env(TRUSTED_DEVICE_TOKEN_ENV_VAR).as_deref()) {
        return EnrollmentStep::EnvTokenAlreadySet;
    }
    if !js_truthy(response.oauth_access_token) {
        return EnrollmentStep::NoOauthToken;
    }
    if essential_traffic_only {
        return EnrollmentStep::EssentialTrafficOnly;
    }
    if response.request_failed {
        return EnrollmentStep::RequestFailed;
    }
    if !accept_enrollment_status(response.status) {
        return EnrollmentStep::Rejected {
            status: response.status,
        };
    }
    let Some(token) = response_body_token(&response.body) else {
        return EnrollmentStep::MissingDeviceToken;
    };
    let doc = match &response.storage {
        StorageRead::Threw => return EnrollmentStep::StorageReadThrew,
        // A JSON `null` document is falsy in JS, so `:184`'s `if (!storageData)`
        // catches it exactly like an absent one: unreadable, not a write failure.
        StorageRead::Value(None) | StorageRead::Value(Some(Value::Null)) => {
            return EnrollmentStep::StorageUnreadable;
        }
        StorageRead::Value(Some(doc)) => doc,
    };
    if !response.write_success {
        return EnrollmentStep::StorageWriteFailed;
    }
    // `:190` assigns onto whatever `:183` returned. Under strict mode
    // (`trustedDevice.ts` is an ES module) that assignment throws only on a
    // PRIMITIVE receiver — string, number, boolean — and lands in the `:202`
    // catch, whose log text is also "Storage write failed", so
    // `StorageWriteFailed` is the faithful arm for those, and `write_success`
    // is moot because `:191` never ran. An ARRAY does not throw: arrays are
    // objects, the expando assignment succeeds, and legacy proceeds to
    // `:191`'s update() exactly as it would for a plain object — so an array
    // document takes the same path. Measured under both bun and node
    // (string/number/boolean throw; array and object do not):
    // `.lane-probe/strict-assign-probe.mjs`, added by the r85 verification
    // fixture after its first draft rejected arrays. The write itself belongs
    // to the host: this function has no storage handle, so
    // [`EnrollmentStep::Enrolled`] hands back the exact token to persist.
    match doc {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => {
            return EnrollmentStep::StorageWriteFailed;
        }
        _ => {}
    }
    // `:200` — `response.data.device_id ?? 'unknown'`. `??` fires only on
    // `null`/`undefined`, NOT on other falsy or non-string values: a bun probe of
    // `({device_id: 7}).device_id ?? 'unknown'` returns `7`, not `'unknown'`. So a
    // corrupt non-string id would be logged verbatim by legacy. This port models
    // "absent or JSON null" as `device_id: None` (the host substitutes the log text
    // `'unknown'`); a numeric/stringified id is out of contract — `device_id` is
    // typed `string | undefined` upstream (`:147`) and never gates a decision.
    // See `a_numeric_device_id_diverges_from_the_log_text_legacy_would_print`.
    let device_id = response
        .body
        .get("device_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    EnrollmentStep::Enrolled { token, device_id }
}

/// `response.data?.device_token` plus the `!token || typeof token !== 'string'`
/// guard (`trustedDevice.ts:174-180`).
///
/// A non-string `device_token` (number, object, JSON null) and an empty string
/// both fail here, and an absent `data` body fails too. The wire field is named
/// `device_token` (`:146`) and is *different* from the storage key
/// [`TRUSTED_DEVICE_STORAGE_KEY`]; reading only the wire name is what `:174` does,
/// so a body keyed the storage way is `MissingDeviceToken` — pinned by
/// `response_body_token_reads_only_the_wire_name`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn response_body_token(body: &Value) -> Option<String> {
    body.get("device_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// The one pure expression of `:150` that carries real risk of drift: Node's
/// `process.platform` is *not* Rust's `std::env::consts::OS` spelling. `win32` vs
/// `windows`, `macos` vs `macos`, `linux` matches. The server only ever stores
/// this as a display label, but a host that passes `std::env::consts::OS` through
/// unchanged enrolls every Windows box as `"windows"`.
///
/// `home` is `hostname()` from `os` (`:3`); it is a parameter so this stays
/// testable and so no real machine name is baked into the tree.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn enrollment_display_name(node_platform: &str, home: &str) -> String {
    format!("Claude Code on {home} · {node_platform}")
}

/// Map a Rust `std::env::consts::OS` value onto Node's `process.platform`
/// spelling, for [`enrollment_display_name`]. Unknown platforms are passed
/// through rather than guessed at.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn node_platform_for(rust_os: &str) -> &str {
    match rust_os {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

/// The memoized half of `readStoredToken` (`trustedDevice.ts:45` + `:62`, `:86`,
/// `:198`).
///
/// `lodash-es/memoize` with no resolver keys on the first argument — always
/// `undefined` here — and, critically, **caches an `undefined` result**, because
/// `cache.has(key)` answers presence, not value. So the first call sticks for the
/// lifetime of the cache even if it found nothing, which is exactly why enrollment
/// completion clears it (`:198`) and why logout clears it (`:61`). Getting this
/// wrong in the other direction (not caching misses) would make a
/// storage-less machine spawn the macOS `security` subprocess on every bridge
/// poll — the ~40ms cost the comment at `:39` names.
#[derive(Debug, Default)]
pub struct MemoizedToken {
    slot: Option<Option<String>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl MemoizedToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// `readStoredToken()` — compute on miss, replay forever otherwise.
    pub fn get(&mut self, compute: &dyn Fn() -> Option<String>) -> Option<String> {
        if let Some(cached) = &self.slot {
            return cached.clone();
        }
        let value = compute();
        self.slot = Some(value.clone());
        value
    }

    /// `readStoredToken.cache?.clear?.()` — the optional-chained `?.` in legacy
    /// means the call can't throw; this one can't either.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn clear(&mut self) {
        self.slot = None;
    }

    /// Whether the next [`get`](Self::get) will call `compute`. Not a legacy
    /// concept; exists so the tests can pin "misses are cached" without a spy.
    pub fn is_populated(&self) -> bool {
        self.slot.is_some()
    }
}










































































































































































































































































































































































































































































































































































































































































 
