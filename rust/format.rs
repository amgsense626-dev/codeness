//! The pure display formatters of `src/utils/format.ts` (and the one function
//! of `src/utils/formatBriefTimestamp.ts`), gathered under one named owner.
//!
//! Before this module the tree had six private `format_file_size` copies —
//! `attachments.rs:209`, `image_resizer.rs:70`, `mcp.rs:1248`,
//! `tools/file_tools.rs:576`, `tools/web_fetch.rs:231` and
//! `tty/resume_task.rs:197` — and two independent relative-time ports
//! (`tty/log_selector.rs:189` short, `tty/resume_task.rs:157` narrow). They each
//! did their job for one consumer, but no module owned the legacy function, so
//! `utils/format.ts` could not be pointed at from the inventory. This is that
//! owner. The existing copies are deliberately left in place for now: moving
//! them is a call-site change in files this lane does not own, and the copies
//! are pinned by their own measured tests.
//!
//! `format.ts` also re-exports the width-aware truncators from
//! `src/utils/truncate.ts` (`truncate`, `truncatePathMiddle`, …). Those need
//! `ink`/`stringWidth` and belong to the truncation owner, not here; a path
//! helper (`truncatePathMiddle`) is therefore out of this module's scope. The
//! file contains no pluralization helper either — legacy's `plural()` lives in
//! `src/utils/stringUtils.ts:1-7` and is ported as
//! `commands::plural_with_count`.
//!
//! # Locale and timezone
//!
//! The legacy reset-time formatter hard-codes `en-US`, so [`format_reset_time`](crate::format::format_reset_time)
//! reproduces that string without ICU. [`format_brief_timestamp`](crate::format::format_brief_timestamp) is different:
//! legacy derives a BCP 47 tag from `LC_ALL`/`LC_TIME`/`LANG` and formats with
//! ICU. This build has no ICU date formatter, so a measured profile table
//! covers the locales probed from the legacy module (en-US, en-GB, de-DE,
//! fr-FR, es-ES, ja-JP, zh-CN, ru-RU); another tag, and the unset/`C`/`POSIX`
//! case, keep the en-US shape rather than inventing a pattern. Timezone
//! selection remains the process-local zone for [`format_brief_timestamp`](crate::format::format_brief_timestamp)
//! ([`format_brief_timestamp_at`](crate::format::format_brief_timestamp_at) takes an explicit zone); `TZ` is not parsed
//! because the crate carries no tzdata.
//!
//! Every written expectation in the test module below was produced by a bun run
//! of the real legacy modules (`.probe-format.ts` / `.probe-reset.ts`), not by
//! reading the source.

use chrono::{DateTime, Datelike, Local, NaiveDateTime, TimeZone, Timelike};
use std::fmt::Write as _;
use time::SignedDuration;

// ---------------------------------------------------------------------------
// Sizes, durations, counts — `src/utils/format.ts:9-135`
// ---------------------------------------------------------------------------

/// `Number#toString` for the byte counts `formatFileSize` prints below the
/// 1 KiB boundary. Integers are printed without a fractional part; other
/// values keep Rust's shortest round-trip form, which agrees with JS for the
/// magnitudes a byte count can have.
fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    // Rust already omits the fractional part of integers. JS also hides -0.
    if value == 0.0 {
        return "0".to_owned();
    }
    format!("{value}")
}

/// `value.toFixed(digits)` with JS rounding (half away from zero on the decimal
/// magnitude). The scaled integer is divided back out before printing:
/// `format!("{:.1}", 1024.0)` would print `"1024.0"`, and a naïve
/// `format!("{:.1}", value * 10.0)` prints `"10KB"` for 1024 because it never
/// undoes the multiply.
fn to_fixed(value: f64, digits: usize) -> String {
    let exponent = i32::try_from(digits).expect("decimal precision fits in i32");
    let factor = 10f64.powi(exponent);
    let scaled = (value * factor).abs();
    let floor = scaled.floor();
    let rounded = if scaled - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    };
    let rounded = rounded * (if value < 0.0 { -1.0 } else { 1.0 }) / factor;
    format!("{rounded:.digits$}")
}

fn trim_trailing_dot_zero(text: String) -> String {
    match text.strip_suffix(".0") {
        Some(head) => head.to_owned(),
        None => text,
    }
}

/// `formatFileSize` (`src/utils/format.ts:9-23`): `bytes` / `KB` / `MB` / `GB`,
/// with a `.0` suffix trimmed at each decade.
///
/// The KB switch is `kb < 1`, i.e. strictly below 1024 bytes, so 1023 prints
/// `"1023 bytes"` and 1024 prints `"1KB"`. A fractional size below 1 KiB keeps
/// its fraction (`500.5 bytes`) because that branch prints the raw number.
#[must_use]
pub fn format_file_size(size_in_bytes: f64) -> String {
    let kb = size_in_bytes / 1024.0;
    if kb < 1.0 {
        return format!("{} bytes", js_number_to_string(size_in_bytes));
    }
    if kb < 1024.0 {
        return format!("{}KB", trim_trailing_dot_zero(to_fixed(kb, 1)));
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return format!("{}MB", trim_trailing_dot_zero(to_fixed(mb, 1)));
    }
    let gb = mb / 1024.0;
    format!("{}GB", trim_trailing_dot_zero(to_fixed(gb, 1)))
}

/// `formatSecondsShort` (`src/utils/format.ts:30-32`): seconds with one
/// decimal, always — unlike [`format_duration`], which floors sub-minute
/// values. `1` ms is `"0.0s"`, not `"1s"`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_seconds_short(ms: f64) -> String {
    format!("{}s", to_fixed(ms / 1000.0, 1))
}

/// Options for [`format_duration_with`] (`src/utils/format.ts:34-95`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct DurationOptions {
    pub hide_trailing_zeros: bool,
    pub most_significant_only: bool,
}

/// `formatDuration` (`src/utils/format.ts:34-95`) with legacy's default options.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_duration(ms: f64) -> String {
    format_duration_with(ms, DurationOptions::default())
}

/// `formatDuration` (`src/utils/format.ts:34-95`).
///
/// Below a minute the value is **floored** to whole seconds (0–999 ms →
/// `"0s"`), except a sub-millisecond duration, which keeps one decimal through
/// `toFixed(1)`. At a minute and above, seconds are `Math.round`ed and the
/// carry propagates (`59.5 s` → `"1m 0s"`, `23:59:59.5` → `"1d 0h 0m"`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_duration_with(ms: f64, options: DurationOptions) -> String {
    if ms < 60_000.0 {
        if ms == 0.0 {
            return "0s".to_owned();
        }
        if ms < 1.0 {
            return format!("{}s", to_fixed(ms / 1000.0, 1));
        }
        return format!("{}s", (ms / 1000.0).floor());
    }

    // Floor before conversion to keep fractions near a unit boundary from
    // rounding up. Saturation maps NaN to zero and caps oversized counts.
    let whole_units =
        |units: f64| SignedDuration::saturating_seconds_f64(units.floor()).whole_seconds();
    let mut days = whole_units(ms / 86_400_000.0);
    let mut hours = whole_units((ms % 86_400_000.0) / 3_600_000.0);
    let mut minutes = whole_units((ms % 3_600_000.0) / 60_000.0);
    let mut seconds = whole_units((ms % 60_000.0) / 1000.0 + 0.5);

    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }

    let hide = options.hide_trailing_zeros;

    if options.most_significant_only {
        if days > 0 {
            return format!("{days}d");
        }
        if hours > 0 {
            return format!("{hours}h");
        }
        if minutes > 0 {
            return format!("{minutes}m");
        }
        return format!("{seconds}s");
    }

    if days > 0 {
        if hide && hours == 0 && minutes == 0 {
            return format!("{days}d");
        }
        if hide && minutes == 0 {
            return format!("{days}d {hours}h");
        }
        return format!("{days}d {hours}h {minutes}m");
    }
    if hours > 0 {
        if hide && minutes == 0 && seconds == 0 {
            return format!("{hours}h");
        }
        if hide && seconds == 0 {
            return format!("{hours}h {minutes}m");
        }
        return format!("{hours}h {minutes}m {seconds}s");
    }
    if minutes > 0 {
        if hide && seconds == 0 {
            return format!("{minutes}m");
        }
        return format!("{minutes}m {seconds}s");
    }
    format!("{seconds}s")
}

/// `Intl.NumberFormat('en-US', { notation: 'compact', maximumFractionDigits: 1,
/// minimumFractionDigits })` for the positive counts this tree formats.
///
/// The compact scales are K/M/B/T; a value whose scaled form rounds up to
/// 1000.0 promotes to the next scale (`999_950` → `1.0m`), which is what ICU
/// does and what a naive `format!("{:.1}", n/1000)` gets wrong.
fn format_compact(number: f64, minimum_fraction_digits: usize) -> String {
    let negative = number < 0.0;
    let magnitude = number.abs();
    let sign = if negative { "-" } else { "" };
    if magnitude < 1000.0 {
        let text = trim_trailing_dot_zero(to_fixed(magnitude, 1));
        return format!("{sign}{text}");
    }
    let mut scale = 1000.0;
    let mut unit = "k";
    for (next_scale, next_unit) in [
        (1_000.0, "k"),
        (1_000_000.0, "m"),
        (1_000_000_000.0, "b"),
        (1_000_000_000_000.0, "t"),
    ] {
        scale = next_scale;
        unit = next_unit;
        if magnitude < next_scale * 1000.0 {
            break;
        }
    }
    let scaled = magnitude / scale;
    let mut rounded = (scaled * 10.0 + 0.5).floor() / 10.0;
    if rounded >= 1000.0 {
        let (next_scale, next_unit) = match unit {
            "k" => (1_000_000.0, "m"),
            "m" => (1_000_000_000.0, "b"),
            "b" => (1_000_000_000_000.0, "t"),
            _ => (scale * 1000.0, "t"),
        };
        scale = next_scale;
        unit = next_unit;
        rounded = (magnitude / scale * 10.0 + 0.5).floor() / 10.0;
    }
    if minimum_fraction_digits == 0 {
        format!(
            "{sign}{}{unit}",
            trim_trailing_dot_zero(format!("{rounded:.1}"))
        )
    } else {
        format!("{sign}{rounded:.1}{unit}")
    }
}

/// `formatNumber` (`src/utils/format.ts:124-131`): compact notation, lowercased.
///
/// `minimumFractionDigits` is 1 only when the number itself is `>= 1000` (the
/// legacy `shouldUseConsistentDecimals` test, which is false for `-1000`), so
/// `1000` → `"1.0k"` and `900` → `"900"`.
#[must_use]
pub fn format_number(number: f64) -> String {
    let consistent = number >= 1000.0;
    format_compact(number, usize::from(consistent)).to_lowercase()
}

/// `formatTokens` (`src/utils/format.ts:133-135`): [`format_number`] with the
/// first `.0` removed, so `1000` → `"1k"` and `12345` → `"12.3k"`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_tokens(count: f64) -> String {
    format_number(count).replacen(".0", "", 1)
}

// ---------------------------------------------------------------------------
// Relative time — `src/utils/format.ts:137-236`
// ---------------------------------------------------------------------------

/// `RelativeTimeStyle` (`src/utils/format.ts:137`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum RelativeStyle {
    Long,
    Short,
    #[default]
    Narrow,
}

/// `numeric` (`src/utils/format.ts:141`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum RelativeNumeric {
    #[default]
    Always,
    Auto,
}

/// `RelativeTimeOptions` (`src/utils/format.ts:139-142`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RelativeTimeOptions {
    pub style: RelativeStyle,
    pub numeric: RelativeNumeric,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const RELATIVE_INTERVALS: [(i64, &str, &str); 7] = [
    (31_536_000, "year", "y"),
    (2_592_000, "month", "mo"),
    (604_800, "week", "w"),
    (86_400, "day", "d"),
    (3_600, "hour", "h"),
    (60, "minute", "m"),
    (1, "second", "s"),
];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn relative_long(value: i64, unit: &str, numeric: RelativeNumeric) -> String {
    if numeric == RelativeNumeric::Auto {
        if unit == "second" && value == 0 {
            return "now".to_owned();
        }
        if unit == "day" {
            if value == -1 {
                return "yesterday".to_owned();
            }
            if value == 1 {
                return "tomorrow".to_owned();
            }
        }
    }
    let plural = value.unsigned_abs() != 1;
    let noun = if plural {
        format!("{unit}s")
    } else {
        unit.to_owned()
    };
    if value < 0 || (value == 0 && unit == "second") {
        // `Intl.RelativeTimeFormat.format(0, 'second')` is "in 0 seconds",
        // while a negative value is "<n> seconds ago".
        if value == 0 {
            format!("in 0 {noun}")
        } else {
            format!("{} {noun} ago", value.abs())
        }
    } else {
        format!("in {value} {noun}")
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn relative_short(value: i64, unit: &str, numeric: RelativeNumeric) -> String {
    if numeric == RelativeNumeric::Auto {
        if unit == "second" && value == 0 {
            return "now".to_owned();
        }
        if unit == "day" {
            if value == -1 {
                return "yesterday".to_owned();
            }
            if value == 1 {
                return "tomorrow".to_owned();
            }
        }
    }
    let unit_name = match unit {
        "second" => "sec.",
        "minute" => "min.",
        "hour" => "hr.",
        "week" => "wk.",
        "month" => "mo.",
        "year" => "yr.",
        _ => "day",
    };
    if unit == "day" {
        if value == -1 {
            return "1 day ago".to_owned();
        }
        if value == 1 {
            return "in 1 day".to_owned();
        }
        let noun = if value.unsigned_abs() == 1 {
            "day"
        } else {
            "days"
        };
        return if value < 0 {
            format!("{} {noun} ago", value.abs())
        } else {
            format!("in {value} {noun}")
        };
    }
    if value == 0 {
        return format!("in 0 {unit_name}");
    }
    if value < 0 {
        format!("{} {unit_name} ago", value.abs())
    } else {
        format!("in {value} {unit_name}")
    }
}

/// `formatRelativeTime` (`src/utils/format.ts:144-184`) with legacy's defaults
/// (narrow style, numeric always) and a `now` of the caller's choosing.
///
/// `date_ms`/`now_ms` are epoch milliseconds; the difference is truncated
/// toward zero before the unit is chosen, exactly like `Math.trunc`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_relative_time(date_ms: i64, now_ms: i64) -> String {
    format_relative_time_with(date_ms, now_ms, RelativeTimeOptions::default())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_relative_time_with(
    date_ms: i64,
    now_ms: i64,
    options: RelativeTimeOptions,
) -> String {
    let diff_in_seconds = (date_ms - now_ms) / 1000;
    for (interval_seconds, unit, short_unit) in RELATIVE_INTERVALS {
        if diff_in_seconds.abs() >= interval_seconds {
            let value = diff_in_seconds / interval_seconds;
            return match options.style {
                RelativeStyle::Narrow => {
                    if diff_in_seconds < 0 {
                        format!("{}{short_unit} ago", value.abs())
                    } else {
                        format!("in {value}{short_unit}")
                    }
                }
                // `format.ts:174-175` hard-codes `'long'` for every value that
                // reaches the interval table — style only selects the
                // sub-second fallback below.
                RelativeStyle::Long | RelativeStyle::Short => {
                    relative_long(value, unit, options.numeric)
                }
            };
        }
    }
    match options.style {
        RelativeStyle::Narrow => {
            if diff_in_seconds <= 0 {
                "0s ago".to_owned()
            } else {
                "in 0s".to_owned()
            }
        }
        RelativeStyle::Long => relative_long(0, "second", options.numeric),
        RelativeStyle::Short => relative_short(0, "second", options.numeric),
    }
}

/// `formatRelativeTimeAgo` (`src/utils/format.ts:186-198`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_relative_time_ago(date_ms: i64, now_ms: i64) -> String {
    format_relative_time_ago_with(date_ms, now_ms, RelativeTimeOptions::default())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_relative_time_ago_with(
    date_ms: i64,
    now_ms: i64,
    options: RelativeTimeOptions,
) -> String {
    let options = if date_ms > now_ms {
        options
    } else {
        RelativeTimeOptions {
            numeric: RelativeNumeric::Always,
            ..options
        }
    };
    format_relative_time_with(date_ms, now_ms, options)
}

/// The fields `formatLogMetadata` reads (`src/utils/format.ts:203-212`).
#[derive(Clone, Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LogMetadata<'a> {
    pub modified_ms: i64,
    pub message_count: u64,
    pub file_size: Option<f64>,
    pub git_branch: Option<&'a str>,
    pub tag: Option<&'a str>,
    pub agent_setting: Option<&'a str>,
    pub pr_number: Option<i64>,
    pub pr_repository: Option<&'a str>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn push_truthy(parts: &mut Vec<String>, value: Option<&str>, prefix: &str) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        parts.push(format!("{prefix}{value}"));
    }
}

/// `formatLogMetadata` (`src/utils/format.ts:203-236`): metadata joined with
/// `" · "`. The relative time uses `style: 'short'`, which legacy then renders
/// through its hard-coded `'long'` table — so the first field reads
/// `"5 seconds ago"`, not the log selector's `"5 sec. ago"`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_log_metadata(log: &LogMetadata, now_ms: i64) -> String {
    let size_or_count = match log.file_size {
        Some(size) => format_file_size(size),
        None => format!("{} messages", log.message_count),
    };
    let mut parts = vec![format_relative_time_ago_with(
        log.modified_ms,
        now_ms,
        RelativeTimeOptions {
            style: RelativeStyle::Short,
            numeric: RelativeNumeric::Always,
        },
    )];
    push_truthy(&mut parts, log.git_branch, "");
    parts.push(size_or_count);
    push_truthy(&mut parts, log.tag, "#");
    push_truthy(&mut parts, log.agent_setting, "@");
    if let Some(pr_number) = log.pr_number.filter(|number| *number != 0) {
        match log
            .pr_repository
            .filter(|repository| !repository.is_empty())
        {
            Some(repository) => parts.push(format!("{repository}#{pr_number}")),
            None => parts.push(format!("#{pr_number}")),
        }
    }
    parts.join(" · ")
}

// ---------------------------------------------------------------------------
// Reset time — `src/utils/format.ts:238-298`
// ---------------------------------------------------------------------------

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn clock(hour: u32, minute: u32) -> String {
    let hour_12 = match hour % 12 {
        0 => 12,
        hour => hour,
    };
    let suffix = if hour < 12 { "am" } else { "pm" };
    if minute != 0 {
        format!("{hour_12}:{minute:02}{suffix}")
    } else {
        format!("{hour_12}{suffix}")
    }
}

/// `getTimeZone()` (`src/utils/intl.ts:75-80`) as far as this build can honour
/// it: the IANA name is available through ICU/`TZ` and not through chrono, so
/// only an explicitly exported `TZ` is returned. Callers that need the label
/// (the rate-limit UI does) pass it to [`format_reset_time_at`] instead.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn local_timezone_label() -> Option<String> {
    std::env::var("TZ")
        .ok()
        .map(|value| value.trim_start_matches(':').to_owned())
        .filter(|value| !value.is_empty())
}

/// `formatResetTime` (`src/utils/format.ts:238-289`) with the process clock.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_reset_time(
    timestamp_in_seconds: Option<i64>,
    show_timezone: bool,
    show_time: bool,
) -> Option<String> {
    format_reset_time_at(
        Local::now(),
        timestamp_in_seconds,
        show_timezone,
        show_time,
        local_timezone_label().as_deref(),
    )
}

/// `formatResetTime` (`src/utils/format.ts:238-289`) with an injected clock and
/// timezone label, so the expectation does not depend on the host timezone.
///
/// Resets more than 24 hours away print a date (`"Nov 13, 8:55pm"`); a minute of
/// `0` is omitted (`"Nov 13, 9pm"`). Within 24 hours only the time is printed,
/// and `show_time` is ignored in that branch — legacy behaves the same way.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_reset_time_at<Tz: TimeZone>(
    now: DateTime<Tz>,
    timestamp_in_seconds: Option<i64>,
    show_timezone: bool,
    show_time: bool,
    timezone_label: Option<&str>,
) -> Option<String> {
    let timestamp_in_seconds = timestamp_in_seconds.filter(|value| *value != 0)?;
    let date = now
        .timezone()
        .timestamp_opt(timestamp_in_seconds, 0)
        .earliest()?;
    let more_than_day_ahead = date.timestamp_millis() - now.timestamp_millis() > 86_400_000;
    let mut text = String::new();
    let local = date.naive_local();
    if more_than_day_ahead {
        write!(text, "{} {}", local.format("%b"), local.day()).ok()?;
        let [reset_year, current_year] = [date, now].map(|stamp| stamp.year());
        if reset_year != current_year {
            write!(text, ", {reset_year}").ok()?;
        }
        if show_time {
            text.push_str(", ");
        }
    }
    if !more_than_day_ahead || show_time {
        text.push_str(&clock(local.hour(), local.minute()));
    }
    if show_timezone && let Some(label) = timezone_label {
        write!(text, " ({label})").ok()?;
    }
    Some(text)
}

/// `formatResetText` (`src/utils/format.ts:291-298`).
///
/// `new Date(invalid)` is `Invalid Date`, whose timestamp is `NaN`; legacy's
/// falsy check then formats `undefined`, so the literal `"undefined"` is the
/// parity result rather than an empty string.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_reset_text(resets_at: &str, show_timezone: bool, show_time: bool) -> String {
    let timestamp = parse_local_date(resets_at).map(|date| date.timestamp());
    format_reset_time(timestamp, show_timezone, show_time).unwrap_or_else(|| "undefined".to_owned())
}

// ---------------------------------------------------------------------------
// Brief timestamps — `src/utils/formatBriefTimestamp.ts:16-51`
// ---------------------------------------------------------------------------

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_local_date(text: &str) -> Option<DateTime<Local>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&Local));
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| Local.from_local_datetime(&naive).single())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_date_at<Tz: TimeZone>(text: &str, now: &DateTime<Tz>) -> Option<DateTime<Tz>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&now.timezone()));
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()?;
    now.timezone().from_local_datetime(&naive).earliest()
}

#[derive(Clone, Copy)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum BriefClock {
    TwelveHour,
    TwentyFourHour,
}

#[derive(Clone, Copy)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum BriefWeekShape {
    WeekdaySpaceTime,
    WeekdayCommaTime,
    TimeSpaceParenWeekday,
    WeekdayTime,
}

#[derive(Clone, Copy)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum BriefDateShape {
    MonthDay,
    DayMonth,
    DayMonthDot,
    DayMonthComma,
    MonthDayWeekday,
}

/// One ICU locale resolved to the four choices that shape this formatter: the
/// clock, the names, the within-week layout and the older-date layout. Every
/// row below was read off the legacy module's `toLocaleString` output.
#[derive(Clone, Copy)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct BriefLocale {
    weekdays: [&'static str; 7],
    months: [&'static str; 12],
    clock: BriefClock,
    week: BriefWeekShape,
    date: BriefDateShape,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BRIEF_EN_US: BriefLocale = BriefLocale {
    weekdays: [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ],
    months: [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ],
    clock: BriefClock::TwelveHour,
    week: BriefWeekShape::WeekdaySpaceTime,
    date: BriefDateShape::MonthDay,
};

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BRIEF_EN_GB: BriefLocale = BriefLocale {
    months: [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sept", "Oct", "Nov", "Dec",
    ],
    clock: BriefClock::TwentyFourHour,
    date: BriefDateShape::DayMonth,
    ..BRIEF_EN_US
};

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BRIEF_DE: BriefLocale = BriefLocale {
    weekdays: [
        "Sonntag",
        "Montag",
        "Dienstag",
        "Mittwoch",
        "Donnerstag",
        "Freitag",
        "Samstag",
    ],
    months: [
        "Jan.", "Feb.", "März", "Apr.", "Mai", "Juni", "Juli", "Aug.", "Sept.", "Okt.", "Nov.",
        "Dez.",
    ],
    clock: BriefClock::TwentyFourHour,
    week: BriefWeekShape::WeekdayCommaTime,
    date: BriefDateShape::DayMonthDot,
};

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BRIEF_FR: BriefLocale = BriefLocale {
    weekdays: [
        "dimanche", "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi",
    ],
    months: [
        "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.",
        "déc.",
    ],
    clock: BriefClock::TwentyFourHour,
    week: BriefWeekShape::WeekdaySpaceTime,
    date: BriefDateShape::DayMonth,
};

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BRIEF_ES: BriefLocale = BriefLocale {
    weekdays: [
        "domingo",
        "lunes",
        "martes",
        "miércoles",
        "jueves",
        "viernes",
        "sábado",
    ],
    months: [
        "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sept", "oct", "nov", "dic",
    ],
    clock: BriefClock::TwentyFourHour,
    week: BriefWeekShape::WeekdayCommaTime,
    date: BriefDateShape::DayMonthComma,
};

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BRIEF_RU: BriefLocale = BriefLocale {
    weekdays: [
        "воскресенье",
        "понедельник",
        "вторник",
        "среда",
        "четверг",
        "пятница",
        "суббота",
    ],
    months: [
        "янв.",
        "февр.",
        "мар.",
        "апр.",
        "мая",
        "июн.",
        "июл.",
        "авг.",
        "сент.",
        "окт.",
        "нояб.",
        "дек.",
    ],
    clock: BriefClock::TwentyFourHour,
    week: BriefWeekShape::WeekdaySpaceTime,
    date: BriefDateShape::DayMonthComma,
};

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BRIEF_JA: BriefLocale = BriefLocale {
    weekdays: [
        "日曜日",
        "月曜日",
        "火曜日",
        "水曜日",
        "木曜日",
        "金曜日",
        "土曜日",
    ],
    months: [
        "1月", "2月", "3月", "4月", "5月", "6月", "7月", "8月", "9月", "10月", "11月", "12月",
    ],
    clock: BriefClock::TwentyFourHour,
    week: BriefWeekShape::TimeSpaceParenWeekday,
    date: BriefDateShape::MonthDayWeekday,
};

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const BRIEF_ZH_CN: BriefLocale = BriefLocale {
    weekdays: [
        "星期日",
        "星期一",
        "星期二",
        "星期三",
        "星期四",
        "星期五",
        "星期六",
    ],
    months: [
        "1月", "2月", "3月", "4月", "5月", "6月", "7月", "8月", "9月", "10月", "11月", "12月",
    ],
    clock: BriefClock::TwentyFourHour,
    week: BriefWeekShape::WeekdayTime,
    date: BriefDateShape::MonthDayWeekday,
};

/// Derive a BCP 47 tag from the POSIX env chain (`getLocale`,
/// `src/utils/formatBriefTimestamp.ts:57-78`): `LC_ALL` > `LC_TIME` > `LANG`,
/// the first non-empty value wins, `C`/`POSIX` and malformed values mean "no
/// explicit locale".
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn brief_locale_tag(
    lc_all: Option<&str>,
    lc_time: Option<&str>,
    lang: Option<&str>,
) -> Option<String> {
    let raw = lc_all
        .filter(|value| !value.is_empty())
        .or_else(|| lc_time.filter(|value| !value.is_empty()))
        .or_else(|| lang.filter(|value| !value.is_empty()))?;
    if raw == "C" || raw == "POSIX" {
        return None;
    }
    // Strip the codeset and modifier, then POSIX's `_` region separator.
    let base = raw
        .split('.')
        .next()
        .unwrap_or_default()
        .split('@')
        .next()?;
    if base.is_empty() {
        return None;
    }
    let tag = base.replace('_', "-");
    let mut parts = tag.split('-');
    let language = parts.next()?;
    if !(2..=8).contains(&language.len())
        || !language.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        return None;
    }
    if !parts.all(|part| {
        (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }) {
        return None;
    }
    Some(tag)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn brief_locale_from_env() -> Option<String> {
    brief_locale_tag(
        std::env::var("LC_ALL").ok().as_deref(),
        std::env::var("LC_TIME").ok().as_deref(),
        std::env::var("LANG").ok().as_deref(),
    )
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn brief_locale_profile(tag: Option<&str>) -> &'static BriefLocale {
    let Some(tag) = tag else {
        return &BRIEF_EN_US;
    };
    let tag = tag.to_ascii_lowercase().replace('_', "-");
    let mut parts = tag.split('-');
    let language = parts.next().unwrap_or_default();
    let region = parts.next().unwrap_or_default();
    match language {
        "en" if region.eq_ignore_ascii_case("gb") => &BRIEF_EN_GB,
        "de" => &BRIEF_DE,
        "fr" => &BRIEF_FR,
        "es" => &BRIEF_ES,
        "ja" => &BRIEF_JA,
        "zh" => &BRIEF_ZH_CN,
        "ru" => &BRIEF_RU,
        _ => &BRIEF_EN_US,
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn brief_time(hour: u32, minute: u32, clock: BriefClock) -> String {
    match clock {
        BriefClock::TwelveHour => {
            let suffix = if hour < 12 { "AM" } else { "PM" };
            let hour = match hour % 12 {
                0 => 12,
                hour => hour,
            };
            format!("{hour}:{minute:02} {suffix}")
        }
        BriefClock::TwentyFourHour => format!("{hour}:{minute:02}"),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn format_brief_at(local: NaiveDateTime, today: chrono::NaiveDate, locale: &BriefLocale) -> String {
    let days_ago = (today - local.date()).num_days();
    let time = brief_time(local.hour(), local.minute(), locale.clock);
    let weekday = locale.weekdays[local.weekday().num_days_from_sunday() as usize];
    if days_ago == 0 {
        return time;
    }
    if days_ago > 0 && days_ago < 7 {
        return match locale.week {
            BriefWeekShape::WeekdaySpaceTime => format!("{weekday} {time}"),
            BriefWeekShape::WeekdayCommaTime => format!("{weekday}, {time}"),
            BriefWeekShape::TimeSpaceParenWeekday => format!("{time} ({weekday})"),
            BriefWeekShape::WeekdayTime => format!("{weekday}{time}"),
        };
    }
    let month = locale.months[local.month0() as usize];
    let day = local.day();
    match locale.date {
        BriefDateShape::MonthDay => format!("{weekday}, {month} {day}, {time}"),
        BriefDateShape::DayMonth => format!("{weekday} {day} {month}, {time}"),
        BriefDateShape::DayMonthDot => format!("{weekday}, {day}. {month}, {time}"),
        BriefDateShape::DayMonthComma => format!("{weekday}, {day} {month}, {time}"),
        BriefDateShape::MonthDayWeekday => {
            format!("{}月{day}日{weekday} {time}", local.month())
        }
    }
}

/// `formatBriefTimestamp` (`src/utils/formatBriefTimestamp.ts:16-51`) at the
/// process's current time, using the POSIX locale env chain.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_brief_timestamp(iso_string: &str) -> String {
    format_brief_timestamp_with_locale(iso_string, Local::now(), brief_locale_from_env().as_deref())
}

/// `formatBriefTimestamp` with an injected `now`; the locale still comes from
/// the env chain.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_brief_timestamp_at<Tz: TimeZone>(iso_string: &str, now: DateTime<Tz>) -> String {
    format_brief_timestamp_with_locale(iso_string, now, brief_locale_from_env().as_deref())
}

/// `formatBriefTimestamp` with an explicit locale tag.
///
/// Display scales with age: same day → `"1:30 PM"`; within 6 days →
/// `"Sunday 4:15 PM"`; older → `"Friday, Feb 20, 4:30 PM"`. An invalid timestamp
/// returns `""` (`:21-23`). `None` (an unset/`C`/`POSIX`/unsupported locale)
/// keeps the en-US shape; see the module note.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
#[must_use]
pub fn format_brief_timestamp_with_locale<Tz: TimeZone>(
    iso_string: &str,
    now: DateTime<Tz>,
    locale: Option<&str>,
) -> String {
    let Some(date) = parse_date_at(iso_string, &now) else {
        return String::new();
    };
    let normalized = locale.and_then(|tag| brief_locale_tag(Some(tag), None, None));
    let [local, today] = [date, now].map(|time| time.naive_local());
    format_brief_at(
        local,
        today.date(),
        brief_locale_profile(normalized.as_deref()),
    )
}

#[cfg(test)]
mod focused_property_tests {
    use super::format_file_size;

    fn displayed_bytes(text: &str) -> f64 {
        let (number, scale) = if let Some(number) = text.strip_suffix("GB") {
            (number, 1024.0_f64.powi(3))
        } else if let Some(number) = text.strip_suffix("MB") {
            (number, 1024.0_f64.powi(2))
        } else if let Some(number) = text.strip_suffix("KB") {
            (number, 1024.0)
        } else if let Some(number) = text.strip_suffix(" bytes") {
            (number, 1.0)
        } else {
            panic!("unexpected file-size unit: {text:?}");
        };
        number.parse::<f64>().expect("formatted number") * scale
    }

    #[test]
    fn file_size_format_round_trips_within_its_display_precision() {
        let boundaries = [
            0.0,
            1.0,
            1023.0,
            1023.999,
            1024.0,
            1024.0_f64.powi(2) - 1.0,
            1024.0_f64.powi(2),
            1024.0_f64.powi(3) - 1.0,
            1024.0_f64.powi(3),
        ];
        let mut state = 0xA5A5_17C3_u64;
        let random_cases = (0..2_048).map(|case| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (
                case + boundaries.len(),
                (state % 1_000_000_000_000_000) as f64,
            )
        });

        for (case, bytes) in boundaries.into_iter().enumerate().chain(random_cases) {
            let formatted = format_file_size(bytes);
            let reconstructed = displayed_bytes(&formatted);
            let scale = if formatted.ends_with("GB") {
                1024.0_f64.powi(3)
            } else if formatted.ends_with("MB") {
                1024.0_f64.powi(2)
            } else if formatted.ends_with("KB") {
                1024.0
            } else {
                1.0
            };
            let tolerance = if scale == 1.0 { 0.5 } else { scale * 0.051 };
            assert!(
                (reconstructed - bytes).abs() <= tolerance,
                "seed 0xA5A517C3 case {case}: {bytes} -> {formatted:?} -> {reconstructed}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
