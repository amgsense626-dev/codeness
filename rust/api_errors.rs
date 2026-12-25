//! Pure provider error parsing used by live retries and covered by the root-binary `api_error_invariant_regressions` tests.

/// Legacy `parseMaxTokensContextOverflowError`'s return shape
/// (`withRetry.ts:550-595`, example message at `:569`:
/// ``input length and `max_tokens` exceed context limit: 188059 + 20000 > 200000``).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextOverflow {
    pub input_tokens: i64,
    /// The `max_tokens` the rejected request asked for.
    pub max_tokens: i64,
    pub context_limit: i64,
}

/// Minimum usable completion allowance after a context-overflow recovery.
pub const FLOOR_OUTPUT_TOKENS: i64 = 3000;

impl ContextOverflow {
    /// Legacy's adjustment (`withRetry.ts:393-416`), or `None` when the
    /// remaining window is below [`FLOOR_OUTPUT_TOKENS`] — legacy logs and
    /// rethrows the ORIGINAL 400 in that case rather than retrying into a
    /// guaranteed second failure.
    ///
    /// `thinking_budget` is legacy's
    /// `thinkingConfig.type === 'enabled' ? budgetTokens : 0` (`:407-410`):
    /// the adjusted ceiling must still leave room for the thinking block plus
    /// one visible output token.
    #[must_use]
    pub fn max_tokens_override_for(&self, thinking_budget: Option<u64>) -> Option<u32> {
        let safety_buffer = 1000;
        // Provider-controlled numbers: a hostile/overflowing `input length` sentence
        // must not panic (debug) or wrap (release) on the live retry path.
        let available_context = self
            .context_limit
            .saturating_sub(self.input_tokens)
            .saturating_sub(safety_buffer)
            .max(0);
        if available_context < FLOOR_OUTPUT_TOKENS {
            return None;
        }
        let min_required = thinking_budget.map_or(1, |budget| budget.saturating_add(1));
        // A retry is only useful when the provider's context window can fit
        // both the thinking block and at least one visible output token. Do
        // not raise the requested output limit above the remaining context.
        // `available_context` was clamped to zero or greater above, so this
        // conversion is an unsigned view of a proven nonnegative value.
        if min_required > available_context.cast_unsigned() {
            return None;
        }
        let adjusted = FLOOR_OUTPUT_TOKENS.max(available_context);
        u32::try_from(adjusted).ok()
    }
}

/// Legacy `PROMPT_TOO_LONG_ERROR_MESSAGE` (`src/services/api/errors.ts:63`):
/// the constant the API-error message is built from, the prefix the UI matches
/// on (`src/components/messages/AssistantTextMessage.tsx:80`) and the
/// case-folded needle both classifiers match against (`errors.ts:1025`).
pub const PROMPT_TOO_LONG_ERROR_MESSAGE: &str = "Prompt is too long";

/// Legacy `parsePromptTooLongTokenCounts` (`src/services/api/errors.ts:86-97`).
/// The actual/limit token counts a prompt-too-long rejection reports, so the
/// caller can compact past the overflow in one step instead of peeling one
/// API round at a time.
///
/// Rust field names are `snake_case` for the same two numbers legacy calls
/// `actualTokens`/`limitTokens`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromptTooLongTokens {
    pub actual_tokens: Option<u64>,
    pub limit_tokens: Option<u64>,
}

/// True when the provider text is a prompt-too-long rejection. Legacy uses the
/// same case-insensitive substring test in both classifiers —
/// `errors.ts:563-565` (`getAssistantMessageFromError`) and `errors.ts:1021-1028`
/// (`classifyAPIError`) — because Vertex capitalizes the message while the
/// first-party API does not (probe: `413 Prompt is too long` classifies as
/// `prompt_too_long`).
#[must_use]
pub fn is_prompt_too_long_text(text: &str) -> bool {
    text.to_lowercase()
        .contains(&PROMPT_TOO_LONG_ERROR_MESSAGE.to_lowercase())
}

/// One `[0-9]+` capture, converted the way JavaScript converts it: the digit run
/// becomes a `Number` and legacy only ever subtracts/compares that.
///
/// Every integer of at most 15 decimal digits fits exactly in a double.
/// For longer runs, preserve the rounding of `parseInt` (e.g. 2^53+1 becomes
/// 2^53). Fixed-point formatting recovers the rounded integer in full, with
/// overflow and infinity saturating at `u64::MAX`.
fn parse_js_int(digits: &str) -> Option<u64> {
    if digits.len() <= 15 {
        return digits.parse().ok();
    }
    let widened = digits.parse::<f64>().ok()?;
    Some(format!("{widened:.0}").parse().unwrap_or(u64::MAX))
}

/// Port of the legacy literal `/prompt is too long[^0-9]*(\d+)\s*tokens?\s*>\s*(\d+)/i`
/// (`src/services/api/errors.ts:91`), the only thing legacy uses to recover the
/// two numbers from a raw rejection. The rejection arrives wrapped in SDK status
/// prefixes and JSON envelopes, so the matcher is unanchored and lenient by
/// design; the captures are independent groups and each is only `Some` when the
/// whole pattern matched.
///
/// Two characters classes are spelled out rather than borrowed, because the Rust
/// crate's defaults do not mean what the JS ones do:
/// * `[0-9]` for JS `\d`. JS `\d` is the ten ASCII digits; the crate's `\d`
///   (its `unicode` feature is on, Cargo.toml) matches every Unicode `Nd`, so it
///   would accept Arabic-Indic or fullwidth digits legacy rejects. Measured:
///   all seven non-ASCII digit forms probe13 fed came back `nil` from legacy.
/// * `[\x09\x0A\x0B\x0C\x0D\x20\xA0\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]`
///   for JS `\s`, which is ECMAScript's `WhiteSpace ∪ LineTerminator` and is
///   neither ASCII-whitespace nor Unicode `White_Space`. Measured divergence
///   from the crate's `\s` in both directions: U+0085 NEL is `White_Space` but
///   not JS `\s` (legacy answers `nil`), and U+FEFF is JS `\s` but not
///   `White_Space` (legacy matches through it).
pub fn parse_prompt_too_long_token_counts(text: &str) -> PromptTooLongTokens {
    // Compiled once; `analytics.rs:397-402` already sets this precedent for a
    // `LazyLock<regex::Regex>` in the binary target.
    //
    // The needle's case alternation is written out per letter instead of using
    // `(?i)`, because the crate's `(?i)` performs full Unicode case folding and
    // JS's `/i` does not: under `(?i)` a LONG S (U+017F) matches the `s` and a
    // KELVIN SIGN (U+212A) matches the `k`, both of which legacy rejects
    // (measured: `.tmp-laneA-ptl-probe/probe18-out.txt`, `probe19-out.txt`).
    // ASCII-only alternation is what `/i` actually means here.
    static PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        const WS: &str = r"[\x09\x0A\x0B\x0C\x0D\x20\xA0\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";
        let pattern = format!(
            "[pP][rR][oO][mM][pP][tT] [iI][sS] [tT][oO][oO] [lL][oO][nN][gG][^0-9]*([0-9]+){WS}*{}{WS}*>{WS}*([0-9]+)",
            "[tT][oO][kK][eE][nN][sS]?"
        );
        regex::Regex::new(&pattern).unwrap_or_else(|e| {
            panic!("prompt-too-long regex pattern is invalid (this is a bug): {e}")
        })
    });
    let Some(captures) = PATTERN.captures(text) else {
        return PromptTooLongTokens::default();
    };
    let digit_group = |index: usize| captures.get(index).and_then(|m| parse_js_int(m.as_str()));
    PromptTooLongTokens {
        actual_tokens: digit_group(1),
        limit_tokens: digit_group(2),
    }
}

const CONTEXT_OVERFLOW_PREFIX: &str = "input length and `max_tokens` exceed context limit: ";

/// Whether the reported input alone exhausts the context window.
/// The live client also uses this verdict before learning an output cap.
#[must_use]
pub fn prompt_fills_context(body: &str) -> bool {
    // JSON encoders can escape the comparison sign or whitespace. Prefer
    // the same decoded message the client uses for reactive compaction.
    let counts = if body.contains('\\')
        && body.trim_start().starts_with('{')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(body)
        && let Some(message) = value
            .pointer("/error/message")
            .and_then(serde_json::Value::as_str)
            .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
    {
        parse_prompt_too_long_token_counts(message)
    } else {
        parse_prompt_too_long_token_counts(body)
    };
    matches!(
        (counts.actual_tokens, counts.limit_tokens),
        (Some(actual), Some(limit)) if actual >= limit
    )
}

/// Recognise the OpenAI-compatible spellings of a context overflow and recover
/// the two numbers that matter.
///
/// Anthropic answers a 400 with one exact sentence, which the legacy parser
/// below matches. Every OpenAI-compatible gateway instead reports the generic
/// error, and the shapes vary:
///
/// * `This model's maximum context length is 1000000 tokens. However, your
///   messages resulted in 1069037 tokens. Please reduce the length of the
///   messages.` (`OpenAI`, vLLM, `LiteLLM`)
/// * `{"error":{"code":"context_length_exceeded","message":"..."}}`
/// * `request too large` / `prompt is too long` with only the limit published
///
/// Before this branch existed, none of them classified as an overflow: the
/// request stayed non-retryable, the turn died, and the user had to start a new
/// session by hand. The recovery is the same one the Anthropic sentence gets —
/// re-send with a smaller `max_tokens` — so the parse feeds the same
/// [`ContextOverflow`] shape.
///
/// When the message publishes the limit but not the input size, `input_tokens`
/// is left at 0 and the caller's adjustment therefore offers the whole window;
/// the provider's own next error then narrows it, which is still better than a
/// dead turn.
#[must_use]
pub fn parse_openai_context_overflow(status: u16, body: &str) -> Option<ContextOverflow> {
    if !matches!(status, 400 | 413 | 422) || body.is_empty() {
        return None;
    }
    let lower = body.to_ascii_lowercase();
    let named = lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("exceeds the context window")
        || lower.contains("context window exceeded")
        || lower.contains("request too large")
        || lower.contains("reduce the length of the messages")
        || lower.contains("too many tokens")
        || (lower.contains("prompt is too long") && lower.contains("maximum"));
    if !named || prompt_fills_context(body) {
        return None;
    }
    let number_before = |haystack: &str, marker: &str| -> Option<i64> {
        let index = haystack.find(marker)?;
        let before = &haystack[..index];
        let digits: String = before
            .chars()
            .rev()
            .skip_while(|ch| ch.is_whitespace())
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        digits.parse::<i64>().ok()
    };
    let number_after = |haystack: &str, marker: &str| -> Option<i64> {
        let rest = haystack.split_once(marker)?.1;
        let digits: String = rest
            .trim_start()
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse::<i64>().ok()
    };
    let context_limit = number_after(&lower, "maximum context length is")
        .or_else(|| number_after(&lower, "context limit of"))
        .or_else(|| number_after(&lower, "maximum of"))
        .or_else(|| {
            // `limit: 1000000` / `limit 1000000` spellings.
            number_after(&lower, "limit:").or_else(|| number_after(&lower, "limit "))
        })
        // "… is 1000000 tokens": the first occurrence of ` tokens` is the
        // published ceiling in every OpenAI-shaped message seen so far.
        .or_else(|| number_before(&lower, " tokens"))
        .filter(|limit| *limit > 0)?;
    let max_tokens = number_before(&lower, " in the completion")
        .or_else(|| number_before(&lower, " for the completion"))
        .or_else(|| number_after(&lower, "completion tokens"))
        .or_else(|| number_after(&lower, "max_tokens"))
        .or_else(|| number_after(&lower, "max output tokens"))
        .filter(|tokens| *tokens > 0)
        .unwrap_or(0);
    let input_tokens = number_before(&lower, " in the messages")
        .or_else(|| number_before(&lower, " in your prompt"))
        .or_else(|| number_before(&lower, " in the prompt"))
        .or_else(|| number_after(&lower, "messages resulted in"))
        .or_else(|| number_after(&lower, "you sent"))
        .or_else(|| number_after(&lower, "input length"))
        .or_else(|| number_after(&lower, "requested").map(|total| total.saturating_sub(max_tokens)))
        .filter(|tokens| *tokens > 0)
        .unwrap_or(0);
    Some(ContextOverflow {
        input_tokens,
        max_tokens,
        context_limit,
    })
}

#[must_use]
pub fn parse_max_tokens_context_overflow(status: u16, body: &str) -> Option<ContextOverflow> {
    if status != 400 || !body.contains("input length and `max_tokens` exceed context limit") {
        return parse_openai_context_overflow(status, body);
    }
    if prompt_fills_context(body) {
        return None;
    }
    let rest = body.split_once(CONTEXT_OVERFLOW_PREFIX)?.1;
    let (input_tokens, rest) = take_digits(rest)?;
    let rest = rest.strip_prefix(" + ")?;
    let (max_tokens, rest) = take_digits(rest)?;
    let rest = rest.strip_prefix(" > ")?;
    let (context_limit, _) = take_digits(rest)?;
    Some(ContextOverflow {
        input_tokens,
        max_tokens,
        context_limit,
    })
}

/// Consume a leading run of ASCII digits, returning the value and the rest.
fn take_digits(raw: &str) -> Option<(i64, &str)> {
    let end = raw
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(raw.len());
    if end == 0 {
        return None;
    }
    let value = raw[..end].parse::<i64>().ok()?;
    Some((value, &raw[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_filling_the_window_skips_output_retries() {
        for status in [400, 413, 422] {
            for body in [
                r#"{"error":{"message":"Prompt is too long: 210000 tokens > 200000 maximum"}}"#,
                "prompt is too long: 200000 tokens > 200000 maximum",
                r#"{"error":{"message":"Prompt is too long: 210000 tokens \u003e 200000 maximum"}}"#,
                r#"{"message":"Prompt is too long: 200000 tokens\t> 200000 maximum"}"#,
            ] {
                assert_eq!(
                    parse_openai_context_overflow(status, body),
                    None,
                    "HTTP {status}: {body}"
                );
                assert_eq!(
                    parse_max_tokens_context_overflow(status, body),
                    None,
                    "HTTP {status}: {body}"
                );
            }
        }
    }

    #[test]
    fn combined_input_and_output_overflow_can_still_lower_the_output_limit() {
        let body = "This model's maximum context length is 20000 tokens. However, you requested \
                    23000 tokens (15000 in the messages, 8000 in the completion).";
        for status in [400, 413, 422] {
            let overflow = parse_max_tokens_context_overflow(status, body).unwrap();
            assert_eq!(overflow.max_tokens_override_for(None), Some(4000));
        }
    }

    #[test]
    fn thinking_budget_must_fit_the_remaining_context() {
        let overflow = ContextOverflow {
            input_tokens: 15_000,
            max_tokens: 20_000,
            context_limit: 20_000,
        };

        assert_eq!(overflow.max_tokens_override_for(Some(5_000)), None);
        assert_eq!(overflow.max_tokens_override_for(Some(3_999)), Some(4_000));
        assert_eq!(overflow.max_tokens_override_for(Some(4_000)), None);
    }

    #[test]
    fn generated_context_and_budget_cases_preserve_retry_bounds() {
        let contexts = [
            (0, 3_999),
            (0, 4_000),
            (0, 4_001),
            (15_000, 15_000),
            (i64::MIN, i64::MAX),
            (i64::MAX, i64::MIN),
            (i64::MAX, i64::MAX),
            (-1, 2_999),
            (-1, 3_000),
            (-1, 3_001),
        ];

        for (input_tokens, context_limit) in contexts {
            let available_context = context_limit
                .saturating_sub(input_tokens)
                .saturating_sub(1_000)
                .max(0);
            let available = available_context as u64;
            let budgets = [
                None,
                Some(0),
                Some(available.saturating_sub(1)),
                Some(available),
                Some(available.saturating_add(1)),
                Some(u64::from(u32::MAX)),
                Some(u64::MAX),
            ];
            let overflow = ContextOverflow {
                input_tokens,
                max_tokens: 8_192,
                context_limit,
            };

            for thinking_budget in budgets {
                if let Some(max_tokens) = overflow.max_tokens_override_for(thinking_budget) {
                    assert!(
                        available_context >= FLOOR_OUTPUT_TOKENS,
                        "unexpected retry below floor for input={input_tokens}, context={context_limit}, budget={thinking_budget:?}, result={max_tokens}"
                    );
                    assert!(
                        u64::from(max_tokens) <= available,
                        "retry exceeds remaining context for input={input_tokens}, context={context_limit}, budget={thinking_budget:?}, result={max_tokens}, available={available_context}"
                    );
                    assert!(max_tokens >= FLOOR_OUTPUT_TOKENS as u32);
                    if let Some(budget) = thinking_budget {
                        assert!(
                            u64::from(max_tokens) > budget,
                            "retry leaves no visible token for input={input_tokens}, context={context_limit}, budget={budget}, result={max_tokens}"
                        );
                    }
                }
            }
        }
    }
}
