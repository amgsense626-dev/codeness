//! `Sleep` tool executor (`src/tools/SleepTool/prompt.ts`).
//!
//! Legacy registers it only behind `feature('PROACTIVE') || feature('KAIROS')`
//! (`src/tools.ts:25-28`), compiled off in this build, so it is dispatch-capable
//! but never advertised — same shape as `cron`/`tungsten`. The restored legacy
//! tree keeps only `prompt.ts` (no `SleepTool.js` impl), so the duration
//! contract is pinned from the table test in `tools/mod.rs`:
//!
//! * `seconds` (float, wins over `ms`) or `ms` (integer): at least one present.
//! * The wait is real (interruptible by the executor's cancel check) and
//!   bounded by the 600_000 ms ceiling.
//! * Result text: `Slept for {ms} ms`.
//!
//! `REQUIRED_FIELDS`/`OPTIONAL_FIELDS` feed `tools/mod.rs::input_fields`:
//! neither spelling is strictly required there (the executor bails when
//! neither is present) and both stay optional so the strict-object check
//! accepts exactly `{seconds?, ms?}`.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::Value;

pub const SLEEP_TOOL_NAME: &str = "Sleep";

/// `DESCRIPTION` (`src/tools/SleepTool/prompt.ts`).
pub const DESCRIPTION: &str = "Wait for a specified duration";

/// `SLEEP_TOOL_PROMPT` (`src/tools/SleepTool/prompt.ts`), with `TICK_TAG`
/// expanded (`src/constants/xml.ts:25` = `'tick'`).
pub const PROMPT: &str = "Wait for a specified duration. The user can interrupt the sleep at any time.\n\nUse this when the user tells you to sleep or rest, when you have nothing to do, or when you're waiting for something.\n\nYou may receive <tick> prompts — these are periodic check-ins. Look for useful work to do before sleeping.\n\nYou can call this concurrently with other tools — it won't interfere with them.\n\nPrefer this over `Bash(sleep ...)` — it doesn't hold a shell process.\n\nEach wake-up costs an API call, but the prompt cache expires after 5 minutes of inactivity — balance accordingly.";

pub fn definition() -> crate::tools::ToolDefinition {
    crate::tools::ToolDefinition::new(
        SLEEP_TOOL_NAME,
        DESCRIPTION,
        serde_json::json!({
            "type": "object",
            "properties": {
                "seconds": {"type": "number", "description": "The number of seconds to sleep"},
                "ms": {"type": "integer", "description": "The number of milliseconds to sleep"}
            },
            "additionalProperties": false
        }),
    )
}

/// Legacy `isEnabled()` is gated off in this build (`src/tools.ts:25-28`), so
/// this predicate returns `false` and the tool is never advertised.
pub fn is_enabled() -> bool {
    false
}

/// Legacy `isReadOnly()` is a literal `true` for a pure wait.
pub fn is_read_only() -> bool {
    true
}

/// Legacy `isConcurrencySafe()` is a literal `true` (`prompt.ts`: "You can
/// call this concurrently with other tools").
pub fn is_concurrency_safe() -> bool {
    true
}

pub const REQUIRED_FIELDS: &[&str] = &[];

pub const OPTIONAL_FIELDS: &[&str] = &["seconds", "ms"];

/// The 600_000 ms ceiling (600 s) — the Bash/PowerShell timeout cap, shared
/// so the sleep cannot outlive a shell timeout by default.
pub const MAX_SLEEP_MS: u64 = 600_000;

/// Parse the requested duration in milliseconds.
///
/// `seconds` wins when both spellings are present (matching the table test:
/// `{seconds: 0.05, ms: 5000}` sleeps 50 ms). Both accept a JSON number;
/// `ms` truncates fractional values, `seconds` multiplies by 1000.
fn requested_ms(input: &Value) -> Result<u64> {
    let has_seconds = input.get("seconds").is_some_and(Value::is_number);
    let has_ms = input.get("ms").is_some_and(Value::is_number);
    if !has_seconds && !has_ms {
        bail!("Sleep requires `seconds` or `ms`");
    }
    if has_seconds {
        let seconds = input["seconds"].as_f64().expect("checked is_number");
        if !seconds.is_finite() || seconds < 0.0 {
            bail!("Sleep duration must be a finite, non-negative number");
        }
        let ms = (seconds * 1000.0).round();
        if ms > MAX_SLEEP_MS as f64 {
            bail!("Sleep duration exceeds the 600000 ms ceiling");
        }
        Ok(ms as u64)
    } else {
        let ms = input["ms"].as_f64().expect("checked is_number");
        if !ms.is_finite() || ms < 0.0 {
            bail!("Sleep duration must be a finite, non-negative number");
        }
        let ms = ms.trunc() as u64;
        if ms > MAX_SLEEP_MS {
            bail!("Sleep duration exceeds the 600000 ms ceiling");
        }
        Ok(ms)
    }
}

pub fn execute(input: &Value, cancelled: &impl Fn() -> bool) -> Result<String> {
    match input {
        Value::Object(object) => {
            for key in object.keys() {
                if key != "seconds" && key != "ms" {
                    bail!("unknown field `{key}` for Sleep");
                }
            }
        }
        _ => bail!("Sleep input must be an object"),
    }
    let ms = requested_ms(input)?;
    let duration = Duration::from_millis(ms);
    let started = Instant::now();
    loop {
        if cancelled() {
            bail!("tool execution cancelled");
        }
        let elapsed = started.elapsed();
        if elapsed >= duration {
            break;
        }
        let remaining = duration - elapsed;
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
    Ok(format!("Slept for {ms} ms"))
}










































 
