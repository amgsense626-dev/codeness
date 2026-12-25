//! Pure form-elicitation input validation and date/time parser helpers.
//!
//! Extracted from [`super::legacy`], mirroring:
//! * `src/utils/mcp/elicitationValidation.ts` — synchronous primitive validation,
//!   format hints, and async/parser-backed date/time validation seam.
//! * `src/utils/mcp/dateTimeParser.ts` — ISO-8601 shape detection, timezone
//!   offset formatting, prompt builders, and parser response validation.

use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// form elicitation input validation (`elicitationValidation.ts`)
// ---------------------------------------------------------------------------

/// Outcome of `validateElicitationInput`: the coerced primitive on success,
/// or the legacy error text on failure. Mirrors the `{value?, isValid, error?}`
/// shape exactly — `error` is `None` on success, and a failed validation
/// carries no `value`.
#[derive(Clone, Debug, PartialEq)]
pub struct ElicitationValidation {
    pub value: Option<Value>,
    pub is_valid: bool,
    pub error: Option<String>,
}

impl ElicitationValidation {
    fn ok(value: Value) -> Self {
        Self {
            value: Some(value),
            is_valid: true,
            error: None,
        }
    }
    fn err(message: impl Into<String>) -> Self {
        Self {
            value: None,
            is_valid: false,
            error: Some(message.into()),
        }
    }
}

/// Plural helper for the min/max-length error text (`"character"` vs
/// `"characters"`), matching `plural()` in `stringUtils.ts`.
fn length_unit(n: f64) -> &'static str {
    if n == 1.0 { "character" } else { "characters" }
}

/// Legacy's string branch interpolates the raw schema number
/// (`elicitationValidation.ts:147` for `minLength`, `:152` for `maxLength`), so an
/// integral length renders the way JS `${n}` does — `2`, never `2.0`. This is
/// deliberately NOT `format_num(n, false)`: the `.0` rule there belongs to the
/// number/integer branch (`:187-188`), which the string branch never calls.
fn length_literal(n: f64) -> String {
    if n.is_finite() && n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// `formatNum` from `getZodSchema`: integers render without a decimal point,
/// except non-integer-typed numbers with an integral value render as `N.0`.
/// Here `is_integer` says whether the schema type is `integer`.
fn format_num(n: f64, is_integer: bool) -> String {
    if n.is_finite() && n.fract() == 0.0 && !is_integer {
        format!("{n:.1}")
    } else {
        // `String(n)` in JS prints integers without `.0`; f64 `Display` does the
        // same for integral values.
        if n.fract() == 0.0 && n.is_finite() {
            format!("{}", n as i64)
        } else {
            format!("{n}")
        }
    }
}

/// Range message for number/integer schemas, matching `rangeMsg` in
/// `getZodSchema` byte for byte.
fn number_range_msg(schema: &Value) -> String {
    let is_integer = schema.get("type").and_then(Value::as_str) == Some("integer");
    let type_label = if is_integer { "an integer" } else { "a number" };
    let minimum = schema.get("minimum").and_then(Value::as_f64);
    let maximum = schema.get("maximum").and_then(Value::as_f64);
    match (minimum, maximum) {
        (Some(min), Some(max)) => format!(
            "Must be {type_label} between {} and {}",
            format_num(min, is_integer),
            format_num(max, is_integer)
        ),
        (Some(min), None) => {
            format!("Must be {type_label} >= {}", format_num(min, is_integer))
        }
        (None, Some(max)) => {
            format!("Must be {type_label} <= {}", format_num(max, is_integer))
        }
        (None, None) => format!("Must be {type_label}"),
    }
}

/// ECMAScript `Number()` coercion, which `z.coerce.number()` applies to the
/// raw string. `None` models the NaN result zod rejects with `rangeMsg`.
/// Observed edge cases (probed against the legacy TS): `""` → 0, `" 5 "` → 5,
/// `"0x10"` → 16, `"0b101"` → 5, `"0o17"` → 15, `"5."` → 5, `".5"` → 0.5,
/// `"1e3"` → 1000, `"Infinity"`/`"NaN"` → rejected.
fn js_number_coerce(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return Some(0.0);
    }
    // Hex / binary / octal integers (JS Number() grammar; a leading sign on
    // these is a syntax error, matching `-0x10` being rejected).
    let lower = s.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0b", 2), ("0o", 8)] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return u64::from_str_radix(rest, radix).ok().map(|v| v as f64);
        }
    }
    // Decimal / exponent form. Rust rejects a leading `+`, which JS accepts,
    // and rejects trailing dots — handle those; everything else defers to the
    // standard parser, then rejects non-finite results (zod rejects
    // NaN/Infinity with the generic range message).
    let cleaned = s.strip_prefix('+').unwrap_or(s);
    let parsed: f64 = cleaned.parse().ok()?;
    if !parsed.is_finite() {
        return None;
    }
    Some(parsed)
}

/// RFC-3339-ish date check matching zod v4's `z.date()` string format:
/// exactly `YYYY-MM-DD` with a real calendar date (incl. leap years).
fn is_valid_date_string(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let digit = |i: usize| bytes.get(i).is_some_and(|b| b.is_ascii_digit());
    if !(digit(0)
        && digit(1)
        && digit(2)
        && digit(3)
        && digit(5)
        && digit(6)
        && digit(8)
        && digit(9))
    {
        return false;
    }
    let month: u32 = s[5..7].parse().unwrap_or(0);
    let day: u32 = s[8..10].parse().unwrap_or(0);
    let year: i64 = s[0..4].parse().unwrap_or(0);
    if !(1..=12).contains(&month) {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    };
    day >= 1 && day <= days_in_month
}

/// zod v4 `z.datetime({ offset: true })`: ISO-8601 datetime with an explicit
/// offset (`Z` or `±HH:MM`) mandatory (`2024-03-15T14:30:00` without one is
/// rejected). Seconds are OPTIONAL, as `ZodISODateTime`'s
/// `(?:[0-5]\d(?::([0-5]\d)(\.\d+)?)?)?` allows `HH:MM` to stand alone —
/// measured, not read: `.tmp-vim-probe/r98-datetime-probe.ts` drives legacy's own
/// zod and reports `2024-03-15T14:30Z` → ok, `2024-03-15T14:30:00.000Z` → ok,
/// `2024-03-15T14:30:00` → rejected. Case-sensitive: lowercase `t`/`z` are rejected.
fn is_valid_datetime_string(s: &str) -> bool {
    // Split date and time on 'T'.
    let Some((date, time)) = s.split_once('T') else {
        return false;
    };
    if !is_valid_date_string(date) {
        return false;
    }
    // Offset: trailing 'Z' or '±HH:MM'.
    let (clock, offset_ok) = if let Some(clock) = time.strip_suffix('Z') {
        (clock, true)
    } else if time.len() >= 6 {
        let (clock, offset) = time.split_at(time.len() - 6);
        let sign_ok = offset.starts_with('+') || offset.starts_with('-');
        let offset_shape = offset.len() == 6
            && offset.as_bytes()[3] == b':'
            && offset[1..3].chars().all(|c| c.is_ascii_digit())
            && offset[4..6].chars().all(|c| c.is_ascii_digit());
        (clock, sign_ok && offset_shape)
    } else {
        (time, false)
    };
    if !offset_ok {
        return false;
    }
    // Clock: HH:MM or HH:MM:SS[.fraction] — seconds optional, per the probe above.
    let parts: Vec<&str> = clock.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return false;
    }
    let hh: u32 = match parts[0].parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let mm: u32 = match parts[1].parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    if parts[0].len() != 2 || parts[1].len() != 2 || hh > 23 || mm > 59 {
        return false;
    }
    if parts.len() == 2 {
        return true;
    }
    let (secs, _frac) = match parts[2].split_once('.') {
        Some((secs, frac)) => {
            if frac.is_empty() || !frac.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            (secs, Some(frac))
        }
        None => (parts[2], None),
    };
    if secs.len() != 2 {
        return false;
    }
    match secs.parse::<u32>() {
        Ok(ss) => ss <= 59,
        Err(_) => false,
    }
}

/// zod v4 `z.email()`-compatible check for the cases the legacy suite
/// exercises: exactly one `@`, a dotted domain whose labels are non-empty
/// alphanumeric/hyphen, and a TLD of at least two letters. (`a@b` and
/// `a@c.d` are both rejected; `a@b.co` is accepted.)
fn is_valid_email_string(s: &str) -> bool {
    let parts: Vec<&str> = s.split('@').collect();
    if parts.len() != 2 {
        return false;
    }
    let (local, domain) = (parts[0], parts[1]);
    if local.is_empty() || local.contains(char::is_whitespace) {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for (i, label) in labels.iter().enumerate() {
        if label.is_empty() {
            return false;
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return false;
        }
        if label.starts_with('-') || label.ends_with('-') {
            return false;
        }
        if i == labels.len() - 1
            && (label.len() < 2 || !label.chars().all(|c| c.is_ascii_alphabetic()))
        {
            return false;
        }
    }
    true
}

/// zod v4 `z.url()`-compatible check: an absolute URL with a scheme, a host,
/// and no whitespace.
fn is_valid_uri_string(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((scheme, rest)) = s.split_once("://") else {
        return false;
    };
    if scheme.is_empty()
        || !scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return false;
    }
    if rest.is_empty() {
        return false;
    }
    // Host is everything up to the first '/', '?' or '#'.
    let host = rest
        .split(|c| c == '/' || c == '?' || c == '#')
        .next()
        .unwrap_or("");
    if host.is_empty() {
        return false;
    }
    // Strip an optional :port.
    let host = host.rsplit_once(':').map_or(host, |(h, port)| {
        if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() {
            h
        } else {
            host
        }
    });
    if host.is_empty() {
        return false;
    }
    // Hostname labels, or an IPv4-ish dotted host, or `localhost`-style hosts
    // are all accepted; reject obvious junk characters.
    host.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '[' | ']' | ':'))
}

/// Enum values from a primitive schema, in legacy order: `oneOf[].const`
/// wins over `enum`. Returns `None` when the schema declares no enum at all.
fn enum_values(schema: &Value) -> Option<Vec<String>> {
    if let Some(one_of) = schema.get("oneOf").and_then(Value::as_array) {
        return Some(
            one_of
                .iter()
                .filter_map(|item| item.get("const").and_then(Value::as_str).map(str::to_owned))
                .collect(),
        );
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        return Some(
            values
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect(),
        );
    }
    None
}

fn invalid_option_error(values: &[String]) -> String {
    values
        .iter()
        .map(|v| format!("\"{v}\""))
        .collect::<Vec<_>>()
        .join("|")
}

/// Validate a form-elicitation string answer against its primitive schema,
/// mirroring `validateElicitationInput` (`src/utils/mcp/elicitationValidation.ts`)
/// including the zod coercion quirks probed on the legacy binary:
///
/// * `boolean` is `z.coerce.boolean()`: every non-empty string is `true`,
///   only `""` is `false`.
/// * `number`/`integer` is `z.coerce.number()`: JS `Number()` semantics
///   (see [`js_number_coerce`]), non-finite results rejected with the range
///   message, integers additionally rejected when non-integral.
/// * `string` enums (`enum` or `oneOf`) are checked before length/format;
///   an empty enum is `z.never()` and always fails.
/// * Unsupported schema types (`array`, `object`, …) are not a validation
///   result in legacy — `getZodSchema` throws `Unsupported schema: …`. This
///   function returns that same text as the error so the caller can surface
///   it the same way.
pub fn validate_elicitation_input(string_value: &str, schema: &Value) -> ElicitationValidation {
    let schema_type = schema.get("type").and_then(Value::as_str).unwrap_or("");

    // Enum check first — matches getZodSchema handling before the type switch.
    if schema_type == "string" {
        if let Some(values) = enum_values(schema) {
            if values.is_empty() {
                return ElicitationValidation::err(
                    "Invalid input: expected never, received string",
                );
            }
            if values.iter().any(|v| v == string_value) {
                return ElicitationValidation::ok(Value::String(string_value.to_owned()));
            }
            return ElicitationValidation::err(format!(
                "Invalid option: expected one of {}",
                invalid_option_error(&values)
            ));
        }
    }

    match schema_type {
        "string" => {
            // Zod's string length follows JavaScript `String.length`, which
            // counts UTF-16 code units rather than Unicode scalar values or
            // UTF-8 bytes. This matters for astral characters such as emoji.
            let len = string_value.encode_utf16().count() as f64;
            if let Some(min) = schema.get("minLength").and_then(Value::as_f64) {
                if len < min {
                    return ElicitationValidation::err(format!(
                        "Must be at least {} {}",
                        length_literal(min),
                        length_unit(min)
                    ));
                }
            }
            if let Some(max) = schema.get("maxLength").and_then(Value::as_f64) {
                if len > max {
                    return ElicitationValidation::err(format!(
                        "Must be at most {} {}",
                        length_literal(max),
                        length_unit(max)
                    ));
                }
            }
            match schema.get("format").and_then(Value::as_str) {
                Some("email") if !is_valid_email_string(string_value) => {
                    ElicitationValidation::err(
                        "Must be a valid email address, e.g. user@example.com",
                    )
                }
                Some("uri") if !is_valid_uri_string(string_value) => {
                    ElicitationValidation::err("Must be a valid URI, e.g. https://example.com")
                }
                Some("date") if !is_valid_date_string(string_value) => ElicitationValidation::err(
                    "Must be a valid date, e.g. 2024-03-15, today, next Monday",
                ),
                Some("date-time") if !is_valid_datetime_string(string_value) => {
                    ElicitationValidation::err(
                        "Must be a valid date-time, e.g. 2024-03-15T14:30:00Z, tomorrow at 3pm",
                    )
                }
                _ => ElicitationValidation::ok(Value::String(string_value.to_owned())),
            }
        }
        "number" | "integer" => {
            let is_integer = schema_type == "integer";
            let range_msg = number_range_msg(schema);
            let Some(n) = js_number_coerce(string_value) else {
                return ElicitationValidation::err(range_msg);
            };
            if is_integer && n.fract() != 0.0 {
                return ElicitationValidation::err(range_msg);
            }
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64) {
                if n < min {
                    return ElicitationValidation::err(range_msg);
                }
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_f64) {
                if n > max {
                    return ElicitationValidation::err(range_msg);
                }
            }
            if is_integer {
                ElicitationValidation::ok(json!(n as i64))
            } else if n.is_finite() && n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
                // JS has one number type: legacy's `z.coerce.number()` yields 16 for
                // "0x10", and a JS 16 serialises to `16`, never `16.0`. serde_json
                // keeps f64 and i64 distinct, so an integral value must be emitted as
                // an integer or the elicitation result reaches the wire with a
                // divergent spelling. The bound is 2^53, past which an f64 is no
                // longer exactly representable as an integer anyway.
                ElicitationValidation::ok(json!(n as i64))
            } else {
                ElicitationValidation::ok(json!(n))
            }
        }
        "boolean" => {
            // z.coerce.boolean(): only "" is falsy; every other string is true.
            ElicitationValidation::ok(json!(!string_value.is_empty()))
        }
        _ => ElicitationValidation::err(format!(
            "Unsupported schema: {}",
            crate::json::stringify_js(schema)
        )),
    }
}

/// Placeholder hint for a form field, mirroring `getFormatHint`:
/// `"<description>, e.g. <example>"` for known string formats,
/// `"(number between …)"` / `"(integer, e.g. 42)"` for numeric ranges,
/// and `None` for everything else.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn elicitation_format_hint(schema: &Value) -> Option<String> {
    let schema_type = schema.get("type").and_then(Value::as_str).unwrap_or("");
    if schema_type == "string" {
        let format = schema.get("format").and_then(Value::as_str)?;
        let (description, example) = match format {
            "email" => ("email address", "user@example.com"),
            "uri" => ("URI", "https://example.com"),
            "date" => ("date", "2024-03-15"),
            "date-time" => ("date-time", "2024-03-15T14:30:00Z"),
            _ => return None,
        };
        return Some(format!("{description}, e.g. {example}"));
    }
    if schema_type == "number" || schema_type == "integer" {
        let is_integer = schema_type == "integer";
        let minimum = schema.get("minimum").and_then(Value::as_f64);
        let maximum = schema.get("maximum").and_then(Value::as_f64);
        return Some(match (minimum, maximum) {
            (Some(min), Some(max)) => format!(
                "({schema_type} between {} and {})",
                format_num(min, is_integer),
                format_num(max, is_integer)
            ),
            (Some(min), None) => {
                format!("({schema_type} >= {})", format_num(min, is_integer))
            }
            (None, Some(max)) => {
                format!("({schema_type} <= {})", format_num(max, is_integer))
            }
            (None, None) => {
                if is_integer {
                    format!("({schema_type}, e.g. 42)")
                } else {
                    format!("({schema_type}, e.g. 3.14)")
                }
            }
        });
    }
    None
}

// ---------------------------------------------------------------------------
// elicitation date/time edges (`src/utils/mcp/dateTimeParser.ts`)
// ---------------------------------------------------------------------------

/// `looksLikeISO8601` (`dateTimeParser.ts:100-105`): `^\d{4}-\d{2}-\d{2}(T|$)`
/// after a trim. The date is not range-checked here — that is the sync
/// validator's job — so `9999-99-99T…` still looks ISO-shaped.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn looks_like_iso8601(input: &str) -> bool {
    let trimmed = input.trim();
    let bytes = trimmed.as_bytes();
    bytes.len() >= 10
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && (bytes.len() == 10 || bytes[10] == b'T')
}

/// `isDateTimeSchema` (`elicitationValidation.ts:270-278`): a string schema
/// whose `format` is `date` or `date-time`, returned as that format.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn elicitation_date_time_format(schema: &Value) -> Option<&'static str> {
    if schema.get("type").and_then(Value::as_str) != Some("string") {
        return None;
    }
    match schema.get("format").and_then(Value::as_str) {
        Some("date") => Some("date"),
        Some("date-time") => Some("date-time"),
        _ => None,
    }
}

/// The `+HH:MM` offset `parseNaturalLanguageDateTime` interpolates
/// (`dateTimeParser.ts:31-35`). The argument is legacy's
/// `-new Date().getTimezoneOffset()`: minutes east of UTC, so `-420` is
/// `-07:00` and `330` is `+05:30`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn iso_timezone_offset(offset_minutes: i32) -> String {
    let sign = if offset_minutes >= 0 { '+' } else { '-' };
    let magnitude = offset_minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", magnitude / 60, magnitude % 60)
}

/// The eight system-prompt lines of `parseNaturalLanguageDateTime`
/// (`dateTimeParser.ts:43-52`), in legacy order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn date_time_parser_system_prompt() -> [&'static str; 8] {
    [
        "You are a date/time parser that converts natural language into ISO 8601 format.",
        "You MUST respond with ONLY the ISO 8601 formatted string, with no explanation or additional text.",
        "If the input is ambiguous, prefer future dates over past dates.",
        "For times without dates, use today's date.",
        "For dates without times, do not include a time component.",
        "If the input is incomplete or you cannot confidently parse it into a valid date, respond with exactly \"INVALID\" (nothing else).",
        "Examples of INVALID input: partial dates like \"2025-01-\", lone numbers like \"13\", gibberish.",
        "Examples of valid natural language: \"tomorrow\", \"next Monday\", \"jan 1st 2025\", \"in 2 hours\", \"yesterday\".",
    ]
}

/// The user prompt of `parseNaturalLanguageDateTime` (`dateTimeParser.ts:54-81`).
/// `current_iso` is `new Date().toISOString()`, `timezone` is
/// [`iso_timezone_offset`], and `day_of_week` is legacy's long English weekday.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn date_time_parser_user_prompt(
    input: &str,
    format: &str,
    current_iso: &str,
    timezone: &str,
    day_of_week: &str,
) -> String {
    let format_description = if format == "date" {
        "YYYY-MM-DD (date only, no time)".to_string()
    } else {
        format!("YYYY-MM-DDTHH:MM:SS{timezone} (full date-time with timezone)")
    };
    format!(
        "Current context:\n\
         - Current date and time: {current_iso} (UTC)\n\
         - Local timezone: {timezone}\n\
         - Day of week: {day_of_week}\n\
         \n\
         User input: \"{input}\"\n\
         \n\
         Output format: {format_description}\n\
         \n\
         Parse the user's input into ISO 8601 format. Return ONLY the formatted string, or \"INVALID\" if the input is incomplete or unparseable."
    )
}

/// The Haiku response half of `parseNaturalLanguageDateTime`
/// (`dateTimeParser.ts:84-102`): the text is trimmed, `INVALID`/empty and a
/// missing four-digit year are the same failure, and the success value is the
/// trimmed text.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_date_time_response(parsed_text: &str) -> Result<String, String> {
    let trimmed = parsed_text.trim();
    if trimmed.is_empty() || trimmed == "INVALID" {
        return Err("Unable to parse date/time from input".to_string());
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() < 4 || !bytes[..4].iter().all(u8::is_ascii_digit) {
        return Err("Unable to parse date/time from input".to_string());
    }
    Ok(trimmed.to_string())
}

/// `validateElicitationInputAsync` (`elicitationValidation.ts:288-309`) over
/// the Haiku seam. The sync check runs first and is returned unchanged unless
/// the schema is `date`/`date-time`, the input is not already ISO-shaped, and
/// `parser` produces a value the sync check accepts. `parser` maps legacy's
/// failed parse (its `success: false` arm) to `None`; legacy never surfaces
/// that arm's error text, so the sync error is kept.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn validate_elicitation_input_with_parser(
    string_value: &str,
    schema: &Value,
    parser: &dyn Fn(&str, &str) -> Option<String>,
) -> ElicitationValidation {
    let sync_result = validate_elicitation_input(string_value, schema);
    if sync_result.is_valid {
        return sync_result;
    }
    if let Some(format) = elicitation_date_time_format(schema) {
        if !looks_like_iso8601(string_value) {
            if let Some(parsed) = parser(string_value, format) {
                let validated = validate_elicitation_input(&parsed, schema);
                if validated.is_valid {
                    return validated;
                }
            }
        }
    }
    sync_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn string_length_and_enum_validation() {
        let min1 = json!({ "type": "string", "minLength": 1 });
        assert_eq!(
            validate_elicitation_input("", &min1),
            ElicitationValidation {
                value: None,
                is_valid: false,
                error: Some("Must be at least 1 character".to_string()),
            }
        );
        assert_eq!(
            validate_elicitation_input("a", &min1),
            ElicitationValidation::ok(json!("a"))
        );

        let bounded = json!({ "type": "string", "minLength": 2.0, "maxLength": 3.0 });
        assert_eq!(
            validate_elicitation_input("x", &bounded).error.as_deref(),
            Some("Must be at least 2 characters")
        );
        assert_eq!(
            validate_elicitation_input("abcd", &bounded)
                .error
                .as_deref(),
            Some("Must be at most 3 characters")
        );
        // BMP characters each occupy one UTF-16 code unit.
        assert!(validate_elicitation_input("éé", &bounded).is_valid);

        // JavaScript/Zod count astral characters as two UTF-16 code units.
        let emoji_max_one = json!({ "type": "string", "maxLength": 1 });
        assert_eq!(
            validate_elicitation_input("😀", &emoji_max_one)
                .error
                .as_deref(),
            Some("Must be at most 1 character")
        );
        let emoji_min_two = json!({ "type": "string", "minLength": 2 });
        assert!(validate_elicitation_input("😀", &emoji_min_two).is_valid);

        let enum_schema = json!({ "type": "string", "enum": ["alpha", "beta"] });
        assert_eq!(
            validate_elicitation_input("alpha", &enum_schema),
            ElicitationValidation::ok(json!("alpha"))
        );
        assert_eq!(
            validate_elicitation_input("gamma", &enum_schema)
                .error
                .as_deref(),
            Some("Invalid option: expected one of \"alpha\"|\"beta\"")
        );

        // `oneOf[].const` wins over `enum`.
        let one_of_schema = json!({
            "type": "string",
            "enum": ["ignored"],
            "oneOf": [{ "const": "first" }, { "const": "second" }]
        });
        assert!(validate_elicitation_input("first", &one_of_schema).is_valid);
        assert!(!validate_elicitation_input("ignored", &one_of_schema).is_valid);

        let empty_enum = json!({ "type": "string", "enum": [] });
        assert_eq!(
            validate_elicitation_input("anything", &empty_enum)
                .error
                .as_deref(),
            Some("Invalid input: expected never, received string")
        );
    }

    #[test]
    fn string_format_email_and_uri() {
        let email = json!({ "type": "string", "format": "email" });
        for valid in ["user@example.com", "a@b.co", "first.last@sub-domain.org"] {
            assert!(
                validate_elicitation_input(valid, &email).is_valid,
                "expected valid email: {valid}"
            );
        }
        for invalid in [
            "a@b",
            "a@c.d",
            "missing-at",
            "a@b@c.com",
            "bad local@example.com",
            "a@-bad.com",
            "a@bad-.com",
        ] {
            assert_eq!(
                validate_elicitation_input(invalid, &email).error.as_deref(),
                Some("Must be a valid email address, e.g. user@example.com"),
                "expected invalid email: {invalid}"
            );
        }

        let uri = json!({ "type": "string", "format": "uri" });
        for valid in [
            "https://example.com",
            "http://localhost:8080/path?q=1#frag",
            "custom+v1://host.internal",
        ] {
            assert!(
                validate_elicitation_input(valid, &uri).is_valid,
                "expected valid uri: {valid}"
            );
        }
        for invalid in [
            "not-a-uri",
            "https://exa mple.com",
            "1http://example.com",
            "https://",
            "https://:8080",
        ] {
            assert_eq!(
                validate_elicitation_input(invalid, &uri).error.as_deref(),
                Some("Must be a valid URI, e.g. https://example.com"),
                "expected invalid uri: {invalid}"
            );
        }
    }

    #[test]
    fn string_format_date_and_datetime() {
        let date = json!({ "type": "string", "format": "date" });
        for valid in ["2024-03-15", "2024-02-29", "2000-02-29"] {
            assert!(
                validate_elicitation_input(valid, &date).is_valid,
                "expected valid date: {valid}"
            );
        }
        for invalid in [
            "2023-02-29",
            "1900-02-29",
            "2024-13-01",
            "2024-04-31",
            "2024-00-10",
            "24-03-15",
            "tomorrow",
        ] {
            assert_eq!(
                validate_elicitation_input(invalid, &date).error.as_deref(),
                Some("Must be a valid date, e.g. 2024-03-15, today, next Monday"),
                "expected invalid date: {invalid}"
            );
        }

        let datetime = json!({ "type": "string", "format": "date-time" });
        for valid in [
            "2024-03-15T14:30Z",
            "2024-03-15T14:30:00Z",
            "2024-03-15T14:30:00.000Z",
            "2024-03-15T14:30:59+05:30",
            "2024-03-15T00:00-07:00",
        ] {
            assert!(
                validate_elicitation_input(valid, &datetime).is_valid,
                "expected valid datetime: {valid}"
            );
        }
        for invalid in [
            "2024-03-15T14:30:00",
            "2024-03-15t14:30:00Z",
            "2024-03-15T14:30:00z",
            "2024-03-15T24:00:00Z",
            "2024-03-15T14:60:00Z",
            "2024-03-15T14:30:60Z",
            "2024-03-15T14:30:00.Z",
            "2023-02-29T14:30:00Z",
        ] {
            assert_eq!(
                validate_elicitation_input(invalid, &datetime)
                    .error
                    .as_deref(),
                Some("Must be a valid date-time, e.g. 2024-03-15T14:30:00Z, tomorrow at 3pm"),
                "expected invalid datetime: {invalid}"
            );
        }
    }

    #[test]
    fn number_integer_boolean_and_unsupported_schemas() {
        let num = json!({ "type": "number" });
        assert_eq!(validate_elicitation_input("", &num).value, Some(json!(0)));
        assert_eq!(
            validate_elicitation_input(" 5 ", &num).value,
            Some(json!(5))
        );
        assert_eq!(
            validate_elicitation_input("0x10", &num).value,
            Some(json!(16))
        );
        assert_eq!(
            validate_elicitation_input("0b101", &num).value,
            Some(json!(5))
        );
        assert_eq!(
            validate_elicitation_input("0o17", &num).value,
            Some(json!(15))
        );
        assert_eq!(
            validate_elicitation_input("+42", &num).value,
            Some(json!(42))
        );
        assert_eq!(validate_elicitation_input("5.", &num).value, Some(json!(5)));
        assert_eq!(
            validate_elicitation_input(".5", &num).value,
            Some(json!(0.5))
        );
        assert_eq!(
            validate_elicitation_input("1e3", &num).value,
            Some(json!(1000))
        );
        for bad in ["-0x10", "Infinity", "NaN", "abc"] {
            assert_eq!(
                validate_elicitation_input(bad, &num).error.as_deref(),
                Some("Must be a number"),
                "expected invalid number: {bad}"
            );
        }

        let bounded_num = json!({ "type": "number", "minimum": 1, "maximum": 10 });
        assert_eq!(
            validate_elicitation_input("11", &bounded_num)
                .error
                .as_deref(),
            Some("Must be a number between 1.0 and 10.0")
        );

        let bounded_int = json!({ "type": "integer", "minimum": 1, "maximum": 10 });
        assert_eq!(
            validate_elicitation_input("3.5", &bounded_int)
                .error
                .as_deref(),
            Some("Must be an integer between 1 and 10")
        );
        assert_eq!(
            validate_elicitation_input("7", &bounded_int).value,
            Some(json!(7))
        );

        let boolean = json!({ "type": "boolean" });
        assert_eq!(
            validate_elicitation_input("", &boolean).value,
            Some(json!(false))
        );
        assert_eq!(
            validate_elicitation_input("false", &boolean).value,
            Some(json!(true))
        );

        let unsupported = json!({ "type": "array" });
        let res = validate_elicitation_input("[]", &unsupported);
        assert!(!res.is_valid);
        assert!(
            res.error
                .as_deref()
                .is_some_and(|e| e.starts_with("Unsupported schema: "))
        );
    }

    #[test]
    fn format_hints_and_date_time_parser_helpers() {
        assert_eq!(
            elicitation_format_hint(&json!({ "type": "string", "format": "email" })).as_deref(),
            Some("email address, e.g. user@example.com")
        );
        assert_eq!(
            elicitation_format_hint(&json!({ "type": "integer", "minimum": 1, "maximum": 10 }))
                .as_deref(),
            Some("(integer between 1 and 10)")
        );
        assert_eq!(
            elicitation_format_hint(&json!({ "type": "number", "minimum": 2 })).as_deref(),
            Some("(number >= 2.0)")
        );
        assert_eq!(
            elicitation_format_hint(&json!({ "type": "number" })).as_deref(),
            Some("(number, e.g. 3.14)")
        );
        assert_eq!(elicitation_format_hint(&json!({ "type": "boolean" })), None);

        assert!(looks_like_iso8601("2024-03-15"));
        assert!(looks_like_iso8601("  2024-03-15T14:30:00Z  "));
        assert!(looks_like_iso8601("9999-99-99Tfoo"));
        assert!(!looks_like_iso8601("tomorrow"));
        assert!(!looks_like_iso8601("2024-03-15 14:30"));

        assert_eq!(
            elicitation_date_time_format(&json!({ "type": "string", "format": "date" })),
            Some("date")
        );
        assert_eq!(
            elicitation_date_time_format(&json!({ "type": "string", "format": "date-time" })),
            Some("date-time")
        );
        assert_eq!(
            elicitation_date_time_format(&json!({ "type": "string", "format": "email" })),
            None
        );

        assert_eq!(iso_timezone_offset(0), "+00:00");
        assert_eq!(iso_timezone_offset(330), "+05:30");
        assert_eq!(iso_timezone_offset(-420), "-07:00");

        assert_eq!(date_time_parser_system_prompt().len(), 8);
        let prompt = date_time_parser_user_prompt(
            "tomorrow",
            "date",
            "2024-03-15T10:00:00.000Z",
            "-07:00",
            "Friday",
        );
        assert!(prompt.contains("YYYY-MM-DD (date only, no time)"));
        assert!(prompt.contains("User input: \"tomorrow\""));

        let dt_prompt = date_time_parser_user_prompt(
            "tomorrow at 3pm",
            "date-time",
            "2024-03-15T10:00:00.000Z",
            "+05:30",
            "Friday",
        );
        assert!(dt_prompt.contains("YYYY-MM-DDTHH:MM:SS+05:30 (full date-time with timezone)"));

        assert_eq!(
            parse_date_time_response("  2024-03-16  "),
            Ok("2024-03-16".to_string())
        );
        assert!(parse_date_time_response("INVALID").is_err());
        assert!(parse_date_time_response("   ").is_err());
        assert!(parse_date_time_response("202").is_err());
        assert!(parse_date_time_response("next week").is_err());
    }

    #[test]
    fn validate_with_parser_seam() {
        let date_schema = json!({ "type": "string", "format": "date" });
        let calls = Cell::new(0usize);

        // Already valid sync input skips parser.
        let ok = validate_elicitation_input_with_parser("2024-03-15", &date_schema, &|_, _| {
            calls.set(calls.get() + 1);
            Some("2024-03-16".to_string())
        });
        assert_eq!(ok, ElicitationValidation::ok(json!("2024-03-15")));
        assert_eq!(calls.get(), 0);

        // ISO-shaped invalid date skips parser and keeps sync error.
        let bad_iso =
            validate_elicitation_input_with_parser("2023-02-29", &date_schema, &|_, _| {
                calls.set(calls.get() + 1);
                Some("2024-02-29".to_string())
            });
        assert!(!bad_iso.is_valid);
        assert_eq!(calls.get(), 0);

        // Natural language invokes parser; valid parsed date succeeds.
        let nl = validate_elicitation_input_with_parser("tomorrow", &date_schema, &|input, fmt| {
            calls.set(calls.get() + 1);
            assert_eq!(input, "tomorrow");
            assert_eq!(fmt, "date");
            Some("2024-03-16".to_string())
        });
        assert_eq!(nl, ElicitationValidation::ok(json!("2024-03-16")));
        assert_eq!(calls.get(), 1);

        // Parser returning an invalid date falls back to original sync error.
        let fallback = validate_elicitation_input_with_parser("someday", &date_schema, &|_, _| {
            Some("not-a-date".to_string())
        });
        assert_eq!(
            fallback.error.as_deref(),
            Some("Must be a valid date, e.g. 2024-03-15, today, next Monday")
        );
    }
}
